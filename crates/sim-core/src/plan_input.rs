//! The factory as MRP sees it on one planning day.
//!
//! The rows are those that an MRP run reads from the database, with two
//! differences. Goods in processing stay a supply until they are usable. An open
//! job after its receipt date has the working days that its real work still
//! needs. The database has only the rates of the open operations for this, or
//! the planned interval of the job.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use chrono::{Days, NaiveDate};
use mrp_core::horizon::calculation_horizon;
use mrp_core::schedule::{CalendarIndex, add_gr_days, due_date, working_days};
use mrp_core::{
    CapacityOperation, CompactPlanningResult, DemandOccurrence, DemandRef, EnabledSupply,
    ExistingOrder, ExtKey, ItemPlanningPolicy, ItemSource, OpeningStock, PlannedOrderView,
    PlanningSnapshot, PoolNodeKey, ReleasedOperation, RemainingOperation, SupplyOccurrence,
    SupplyRef, SupplyType, window,
};
use rust_decimal::Decimal;
use sched_core::{SchedTime, TimeInterval};

use crate::assign::{NeedRow, PlannedLot, UNKNOWN_SALE};
use crate::calendar::SimClock;
use crate::ids::{JobId, NeedKey, SaleId, SupplyKey, TransferId};
use crate::input::{FactoryData, PlanningInputs};
use crate::settings::{Policy, ReleasedWorkDates};
use crate::shop::Shop;
use crate::world::BookedOperation;
use crate::world::{Job, JobLine, JobOperation, OperationStatus, OrderedTransfer, World};
use crate::{SimError, error};

/// Input of MRP for one trial. Each planning day replaces only the moving rows.
#[derive(Debug)]
pub(crate) struct PlanInput<'a> {
    factory: &'a FactoryData,
    inputs: &'a PlanningInputs,
    horizons: &'a BTreeMap<NaiveDate, NaiveDate>,
    sales_known_days: Option<u32>,
    display_days: u64,
    calendars: CalendarIndex<'a>,
    sources: HashMap<&'a str, &'a ItemSource>,
    processing_days: HashMap<(&'a str, &'a str), u32>,
    policies: HashMap<(&'a str, &'a str), &'a ItemPlanningPolicy>,
    work_dates: ReleasedWorkDates,
    snapshot: PlanningSnapshot,
    // Quantities of today. The place of each sale of the world follows.
    sales: Vec<DemandOccurrence>,
    places: Vec<usize>,
    shipped: Vec<bool>,
}

impl<'a> PlanInput<'a> {
    pub(crate) fn new(
        factory: &'a FactoryData,
        inputs: &'a PlanningInputs,
        horizons: &'a BTreeMap<NaiveDate, NaiveDate>,
        sales_known_days: Option<u32>,
        policy: &Policy,
    ) -> Result<Self, SimError> {
        let days = factory.processing_days.iter();
        let mut snapshot = inputs.snapshot.clone();
        snapshot.round_up_small_needs = true;
        if let Some(days) = policy.open_order_tolerance_days {
            snapshot.open_order_tolerance_days = days;
        }
        if let (Some(days), Some(capacity)) = (policy.capacity_period_days, &mut snapshot.capacity)
        {
            capacity.period_days = days;
        }
        if let Some(start) = policy.combine_start {
            snapshot.combine_start = start;
        }
        Ok(Self {
            factory,
            inputs,
            horizons,
            sales_known_days,
            display_days: policy.display_horizon_days.into(),
            calendars: CalendarIndex::new(&inputs.snapshot)?,
            sources: inputs
                .snapshot
                .sources
                .iter()
                .map(|source| (source.id.0.as_str(), source))
                .collect(),
            processing_days: days
                .map(|(node, days)| {
                    let key = (node.item_id.0.as_str(), node.site_location_id.0.as_str());
                    (key, *days)
                })
                .collect(),
            policies: inputs
                .snapshot
                .policies
                .iter()
                .map(|row| {
                    let key = (row.item_id.0.as_str(), row.site_location_id.0.as_str());
                    (key, row)
                })
                .collect(),
            work_dates: policy.effective_released_work_dates(),
            snapshot,
            sales: inputs.sales.clone(),
            places: Vec::new(),
            shipped: Vec::new(),
        })
    }

    pub(crate) fn snapshot(&self) -> &PlanningSnapshot {
        &self.snapshot
    }

    pub(crate) fn processing_days(&self, node: &PoolNodeKey) -> u32 {
        let key = (node.item_id.0.as_str(), node.site_location_id.0.as_str());
        self.processing_days.get(&key).copied().unwrap_or(0)
    }

    /// Returns the date on which units of a node are usable if they arrive on this date.
    pub(crate) fn usable_date(
        &self,
        node: &PoolNodeKey,
        receipt_date: NaiveDate,
    ) -> Result<NaiveDate, SimError> {
        let site = self.calendars.site(&node.site_location_id)?;
        let days = self.processing_days(node);
        Ok(add_gr_days(&site, receipt_date, days)?)
    }

    /// Returns the due date of a planned order, as the extraction of the scheduler does.
    pub(crate) fn due_date(
        &self,
        order: &PlannedOrderView<'_>,
        first_need: Option<NaiveDate>,
    ) -> Result<NaiveDate, SimError> {
        let site = self.calendars.site(&order.node.site_location_id)?;
        let days = self.processing_days(order.node);
        Ok(due_date(&site, order.receipt_date, first_need, days)?)
    }

    /// Adds the hours and the values for the next plans to the lots of a plan.
    ///
    /// The lots have the order of the planned orders of `result`.
    pub(crate) fn complete(
        &self,
        result: &CompactPlanningResult<'_>,
        lots: &mut [PlannedLot],
    ) -> Result<(), SimError> {
        for lot in &mut *lots {
            // Only a completely rated revision has a route here.
            let capacity = self.snapshot.capacity.as_ref();
            let revision = lot.bom_revision_id.as_ref();
            let route = capacity.zip(revision).and_then(|(c, id)| c.routes.get(id));
            lot.booked = route.map(|route| {
                let steps = route.iter().map(|step| BookedOperation {
                    work_center_id: step.work_center_id.clone(),
                    days: BTreeMap::new(),
                });
                steps.collect()
            });
        }
        let Some(capacity) = &self.snapshot.capacity else {
            return Ok(());
        };
        for row in result.planned_order_loads() {
            let unknown = || error::invalid_plan(format!("hours of an unknown lot: {row:?}"));
            let slot = usize::try_from(row.planned_order_id.0).ok();
            let slot = slot.and_then(|id| id.checked_sub(1)).ok_or_else(unknown)?;
            let lot = lots.get_mut(slot).ok_or_else(unknown)?;
            let revision = lot.bom_revision_id.as_ref();
            let route = revision.and_then(|id| capacity.routes.get(id));
            let step = route.and_then(|route| {
                let mut steps = route.iter();
                steps.position(|step| step.bom_operation_id == row.bom_operation_id)
            });
            let booked = lot.booked.as_mut().zip(step);
            let (booked, step) = booked.ok_or_else(unknown)?;
            *booked[step].days.entry(row.load_date).or_default() += row.load_s;
        }
        Ok(())
    }

    pub(crate) fn source(&self, id: &ExtKey) -> Result<&'a ItemSource, SimError> {
        let source = self.sources.get(id.0.as_str()).copied();
        source.ok_or_else(|| error::invalid_plan(format!("source {} is unknown", id.0)))
    }

    /// Replaces the dates, the stock, the orders and the demand by those of today.
    pub(crate) fn update(
        &mut self,
        shop: &Shop<'_>,
        today: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<(), SimError> {
        let display = today.checked_add_days(Days::new(self.display_days));
        let display = display.ok_or_else(|| error::outside_clock("the display horizon"))?;
        let horizon = match self.horizons.get(&today) {
            Some(date) => Some(*date),
            None if self.inputs.later_horizons => {
                let data = &self.inputs.snapshot;
                let date = calculation_horizon(data, today, display)?;
                Some(date).filter(|date| *date <= data.calc_horizon_date)
            }
            None => None,
        };
        let horizon = horizon
            .ok_or_else(|| error::invalid_start(format!("{today} has no calculation horizon")))?;
        self.update_material(shop, today, now, world)?;
        self.snapshot.display_horizon_date = display;
        self.snapshot.calc_horizon_date = horizon;
        self.ship(world);
        let sales = self.sales.iter();
        #[cfg(feature = "test-util")]
        let sales =
            sales.filter(|row| row.quantity.is_zero() || world.sale_id(&row.demand).is_some());
        let sales: Vec<_> = sales
            // A line that shipped before the start only consumes its forecast.
            .filter(|row| row.quantity.is_zero() || self.knows(row.need_date, today))
            .collect();
        let mut demands = window::demands(
            &sales,
            &self.inputs.forecasts,
            &self.snapshot.policies,
            horizon,
        );
        let first_input = demands.len();
        demands.append(&mut self.snapshot.demands);
        // The world has no reservations. Only retained receipts bring their
        // future parts or dispatches into this day's plan.
        let missing: BTreeSet<_> = demands[first_input..]
            .iter()
            .filter(|d| d.need_date > horizon)
            .filter_map(|d| d.enables_supply.as_ref())
            .collect();
        for row in &self.snapshot.supplies {
            if row.available_date <= Some(horizon) {
                continue;
            }
            let Some(order) = row.dependent_order() else {
                continue;
            };
            let key = (
                row.node.item_id.0.as_str(),
                row.node.site_location_id.0.as_str(),
            );
            let grouped = self.policies.get(&key).is_some_and(|p| p.combines_needs());
            if let Some((_, true)) =
                self.snapshot
                    .future_receipt(row, grouped, missing.contains(&order))
            {
                self.snapshot.retained_orders.insert(order);
            }
        }
        if !missing.is_empty() {
            demands.retain(|d| {
                d.need_date <= horizon
                    || d.enables_supply
                        .as_ref()
                        .is_none_or(|order| self.snapshot.retained_orders.contains(order))
            });
        }
        self.snapshot.demands = demands;
        self.book_hours(today, now, world)
    }

    // A schedule between plans needs all open inputs, even beyond the last plan.
    pub(crate) fn update_material(
        &mut self,
        shop: &Shop<'_>,
        today: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<(), SimError> {
        self.snapshot.snapshot_date = today;
        self.snapshot.calc_horizon_date = self.inputs.snapshot.calc_horizon_date;
        self.snapshot.retained_orders.clear();
        let stock = world.stock().iter();
        self.snapshot.opening_stock = stock
            .filter(|(_, balance)| !balance.usable().is_zero())
            .map(|(node, balance)| OpeningStock {
                node: node.clone(),
                free_qty: balance.usable(),
                expiring: BTreeMap::new(),
                hard_inventory: BTreeMap::new(),
            })
            .collect();
        // Small test plants can mark their opening units as one expiring lot.
        // They issue these units first and consume them before the last usable day.
        #[cfg(feature = "test-util")]
        for opening in &self.inputs.snapshot.opening_stock {
            let Some((id, lot)) = opening.expiring.first_key_value() else {
                continue;
            };
            let balance = world.stock().balance(&opening.node);
            let f = balance.flows();
            let left = lot.free_qty - f.used - f.sent - f.shipped;
            if left > Decimal::ZERO
                && let Some(row) = self
                    .snapshot
                    .opening_stock
                    .iter_mut()
                    .find(|r| r.node == opening.node)
            {
                row.free_qty -= left;
                row.expiring.insert(
                    id.clone(),
                    mrp_core::ExpiringStock {
                        free_qty: left,
                        ..*lot
                    },
                );
            }
        }
        self.snapshot.supplies = self.supplies(shop, today, now, world)?;

        let demands = &mut self.snapshot.demands;
        demands.clear();
        for (id, job) in world.jobs() {
            job_parts(shop, *id, job, demands)?;
        }
        for (id, transfer) in world.ordered() {
            demands.push(transfer_goods(*id, transfer));
        }
        Ok(())
    }

    // Replaces the hours of the real work by those of today.
    fn book_hours(
        &mut self,
        today: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<(), SimError> {
        let Some(capacity) = &mut self.snapshot.capacity else {
            return Ok(());
        };
        capacity.existing_orders.clear();
        capacity.stored_operations.clear();
        capacity.past_open_s.clear();
        for (id, job) in world.jobs() {
            let Some(route) = capacity.routes.get(&job.bom_revision_id) else {
                continue;
            };
            if route.len() != job.operations.len() {
                return Err(error::invalid_plan(format!(
                    "{id:?} has {} operations, but its capacity route has {}",
                    job.operations.len(),
                    route.len()
                )));
            }
            let use_dates = match self.work_dates {
                ReleasedWorkDates::Planned => job.booked.is_none(),
                ReleasedWorkDates::Schedule => job.operations.iter().any(|op| {
                    matches!(op.status, OperationStatus::Waiting) && op.scheduled_start_at.is_none()
                }),
            };
            if use_dates {
                // Progress consumes the earliest booked seconds first. Missing or
                // insufficient bookings fall back to the job's own receipt date.
                let mut days = Vec::new();
                let order = existing_order(*id, job, route, now, &mut days)?;
                capacity.add_started_order(order, days);
                continue;
            }
            let mut rows = Vec::with_capacity(route.len());
            let empty = BTreeMap::new();
            for (index, (operation, step)) in job.operations.iter().zip(route).enumerate() {
                let booked = job
                    .booked
                    .as_ref()
                    .and_then(|rows| rows.get(index))
                    .map_or(&empty, |b| &b.days);
                let open_s = open_s(operation, step, operation.open_units(job.units()), now)?;
                let (open_s, days) = match self.work_dates {
                    ReleasedWorkDates::Planned => (open_s, Cow::Borrowed(booked)),
                    ReleasedWorkDates::Schedule => {
                        let clock = &self.factory.clock;
                        let days = scheduled_days(clock, operation, now, open_s)?;
                        // A station can finish the job in fewer hours than MRP planned.
                        (open_s.min(days.values().sum()), Cow::Owned(days))
                    }
                };
                rows.push((step.work_center_id.clone(), open_s, days));
            }
            let rows: Vec<_> = rows
                .iter()
                .map(|(work_center_id, open_s, days)| ReleasedOperation {
                    work_center_id,
                    open_s: *open_s,
                    booked: days,
                })
                .collect();
            capacity.add_released_order(rows, today)?;
        }
        if self.work_dates == ReleasedWorkDates::Planned {
            let finished = world.finished_bookings.iter().map(|op| ReleasedOperation {
                work_center_id: &op.work_center_id,
                open_s: 0,
                booked: &op.days,
            });
            capacity.add_released_order(finished, today)?;
        }
        Ok(())
    }

    /// Returns whether a plan of this day sees a sale with this need date.
    pub(crate) fn knows(&self, need_date: NaiveDate, today: NaiveDate) -> bool {
        self.sales_known_days
            .is_none_or(|days| (need_date - today).num_days() <= i64::from(days))
    }

    /// Returns the last day on which a plan of this date shows every order. Absent if it does
    /// not know all sales.
    pub(crate) fn shows_until(&self, date: NaiveDate) -> Option<NaiveDate> {
        let days = self.display_days.saturating_sub(1);
        let last = date.checked_add_days(Days::new(days)).unwrap_or(date);
        self.sales_known_days.is_none().then_some(last)
    }

    /// Includes sales that a shared schedule can see before the next plan.
    ///
    /// The plan gives them no units, so they can take only free ones. The parts of a
    /// phantom are unknown without a plan, so its sale waits for the next one.
    pub(crate) fn unknown_sales(
        &self,
        today: NaiveDate,
        policy: &Policy,
        world: &World,
    ) -> Vec<NeedRow> {
        let Some(notice) = self.sales_known_days else {
            return Vec::new();
        };
        let horizon = i64::from(policy.replan_days)
            + if policy.supply_links.fixed(false) {
                0
            } else {
                i64::from(notice.saturating_sub(1))
            };
        let is_phantom = |node: &PoolNodeKey| {
            let key = (node.item_id.0.as_str(), node.site_location_id.0.as_str());
            self.policies.get(&key).is_some_and(|policy| policy.phantom)
        };
        let sales = world.sales().iter().enumerate();
        let sales = sales.filter(|(_, sale)| {
            let need_date = sale.order.need_date;
            sale.shipped_at.is_none()
                && !self.knows(need_date, today)
                && (need_date - today).num_days() <= horizon
                && !is_phantom(&sale.order.node)
        });
        let rows = sales.map(|(index, sale)| NeedRow {
            key: NeedKey::Sale(SaleId(index), 0),
            node: Arc::new(sale.order.node.clone()),
            rank: UNKNOWN_SALE,
            need_date: sale.order.need_date,
            quantity: sale.order.quantity,
        });
        rows.collect()
    }

    // Moves the units of new shipments from open to fulfilled.
    fn ship(&mut self, world: &World) {
        if self.places.len() != world.sales().len() {
            let rows = self.sales.iter().zip(0..);
            let known: BTreeMap<_, usize> = rows.map(|(row, place)| (&row.demand, place)).collect();
            let sales = world.sales().iter();
            self.places = sales.map(|sale| known[&sale.order.demand]).collect();
            self.shipped = vec![false; self.places.len()];
        }
        for ((sale, place), shipped) in world
            .sales()
            .iter()
            .zip(&self.places)
            .zip(&mut self.shipped)
        {
            if sale.shipped_at.is_none() || *shipped {
                continue;
            }
            *shipped = true;
            let row = &mut self.sales[*place];
            row.fulfilled_qty = if self.inputs.undated.contains(&row.demand) {
                // A closed line without a date has no window. This drops the row.
                Decimal::ZERO
            } else {
                sale.order.fulfilled_qty + sale.order.quantity
            };
            row.quantity = Decimal::ZERO;
        }
    }

    // The first date after the clock stands for every later one.
    pub(crate) fn date_at(&self, at: SchedTime) -> Result<NaiveDate, SimError> {
        let clock = &self.factory.clock;
        if at < clock.end_at() {
            return clock.date_at(at);
        }
        u64::try_from(clock.days().len())
            .ok()
            .and_then(|days| clock.start_date().checked_add_days(Days::new(days)))
            .ok_or_else(|| error::outside_clock("the day after the clock"))
    }

    // The same dates as in an extraction for an order with this receipt date.
    fn receipt(
        &self,
        supply: SupplyKey,
        durable_key: String,
        node: &PoolNodeKey,
        remaining_qty: Decimal,
        receipt_date: NaiveDate,
        gr_processing_days: u32,
    ) -> Result<SupplyOccurrence, SimError> {
        let SupplyRef::External { supply_type, id } = SupplyRef::from(supply) else {
            return Err(error::invalid_plan(format!("{supply:?} is not real")));
        };
        let site = self.calendars.site(&node.site_location_id)?;
        let available_date = add_gr_days(&site, receipt_date, gr_processing_days)?;
        Ok(SupplyOccurrence {
            mrp_dates: None,
            durable_key,
            supply_type,
            id,
            node: node.clone(),
            remaining_qty,
            received_qty: Decimal::ZERO,
            withheld_qty: Decimal::ZERO,
            start_qty: None,
            started: false,
            fixed_receipt_date: Some(receipt_date),
            wanted_date: None,
            revised_eta_date: None,
            available_date: Some(available_date),
            start_date: None,
            remaining_run_days: None,
            gr_processing_days,
            firm_planned_order_type: None,
            src_site_location_id: None,
            item_source_id: None,
            vendor_id: None,
            bom_id: None,
            vendor_calendar_id: None,
        })
    }

    fn supplies(
        &self,
        shop: &Shop<'_>,
        today: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<Vec<SupplyOccurrence>, SimError> {
        let count = world.purchases().len()
            + world.ordered().len()
            + world.transfers().len()
            + world.processing().len()
            + world.jobs().len();
        let mut rows = Vec::with_capacity(count);
        for (id, purchase) in world.purchases() {
            let mut row = self.receipt(
                SupplyKey::Purchase(*id),
                id.durable_key(),
                &purchase.node,
                purchase.quantity,
                purchase.receipt_date,
                self.processing_days(&purchase.node),
            )?;
            row.mrp_dates = purchase.mrp_dates;
            row.revised_eta_date =
                (purchase.promised_date != purchase.receipt_date).then_some(purchase.promised_date);
            row.received_qty = purchase.received_qty;
            row.wanted_date =
                Some(purchase.first_date).filter(|date| *date < purchase.promised_date);
            row.start_date = purchase.planned_release.or(purchase.issue_date);
            let vendor = purchase.vendor_id.as_ref();
            row.vendor_calendar_id = vendor
                .and_then(|id| self.inputs.vendor_calendars.get(id))
                .cloned();
            row.vendor_id = vendor.cloned();
            rows.push(row);
        }
        for (id, transfer) in world.ordered() {
            // Late goods at the origin delay the departure. MRP then expects it today.
            let mut row = self.receipt(
                SupplyKey::Transfer(*id),
                id.durable_key(),
                &transfer.node,
                transfer.quantity,
                transfer.receipt_date,
                self.processing_days(&transfer.node),
            )?;
            row.supply_type = SupplyType::TransferAwaitingDispatch;
            row.mrp_dates = transfer.mrp_dates;
            row.src_site_location_id = Some(transfer.origin_site_location_id.clone());
            row.start_date = Some(transfer.release_date);
            let transit = (transfer.receipt_date - transfer.release_date).num_days();
            row.remaining_run_days = u32::try_from(transit).ok();
            rows.push(row);
        }
        for (id, transfer) in world.transfers() {
            let mut row = self.receipt(
                SupplyKey::Transfer(*id),
                id.durable_key(),
                &transfer.node,
                transfer.quantity,
                self.date_at(transfer.promised_arrival_at)?,
                self.processing_days(&transfer.node),
            )?;
            row.mrp_dates = transfer.mrp_dates;
            if let Some((release, receipt)) = transfer.scheduled
                && row.mrp_dates.is_some()
            {
                row.start_date = Some(release);
                row.revised_eta_date = row.fixed_receipt_date.filter(|date| *date != receipt);
                row.fixed_receipt_date = Some(receipt);
            }
            row.src_site_location_id = Some(transfer.origin_site_location_id.clone());
            rows.push(row);
        }
        for (key, lot) in world.processing() {
            let durable_key = match key {
                SupplyKey::Purchase(id) => id.durable_key(),
                SupplyKey::Transfer(id) => id.durable_key(),
                SupplyKey::Job(id) => id.durable_key(),
                SupplyKey::Planned(_) => {
                    unreachable!("only a real order brings goods, not {key:?}")
                }
            };
            // The date is already the usable one, so no processing days follow.
            let usable = self.date_at(lot.usable_at)?;
            let mut row = self.receipt(*key, durable_key, &lot.node, lot.quantity, usable, 0)?;
            row.mrp_dates = lot.mrp_dates;
            row.available_date = Some(usable);
            row.wanted_date = lot.first_date.filter(|date| *date < usable);
            if row.supply_type == SupplyType::TransferInTransit {
                // The origin has no meaning after the arrival, but MRP asks for one.
                row.src_site_location_id = Some(lot.node.site_location_id.clone());
            }
            rows.push(row);
        }
        // A job without units only waits for the end of its running operation.
        for (id, job) in world
            .jobs()
            .iter()
            .filter(|(_, job)| !job.units().is_zero())
        {
            rows.push(self.job(shop, today, now, *id, job)?);
        }
        Ok(rows)
    }

    fn job(
        &self,
        shop: &Shop<'_>,
        today: NaiveDate,
        now: SchedTime,
        id: JobId,
        job: &Job,
    ) -> Result<SupplyOccurrence, SimError> {
        // MRP expects a job past its date today, so this date can be in the past.
        let mut row = self.receipt(
            SupplyKey::Job(id),
            id.durable_key(),
            &job.node,
            job.quantity,
            job.receipt_date,
            self.processing_days(&job.node),
        )?;
        row.mrp_dates = job.mrp_dates;
        row.start_qty = Some(job.units()).filter(|units| *units != job.quantity);
        row.started = job.started_before || job.lines.iter().any(has_units);
        row.wanted_date = job.wanted_date;
        row.start_date = Some(job.release_date);
        row.bom_id = self.source(&job.item_source_id)?.bom_id.clone();
        let calendar = self.calendars.site(&job.node.site_location_id)?;
        let (from, to) = if job.receipt_date < today {
            // The planned interval is over, so the real work gives the duration.
            (today, self.date_at(shop.earliest_end(job, now)?)?)
        } else if row.started {
            (job.release_date.max(today), job.receipt_date)
        } else {
            (job.release_date, job.receipt_date)
        };
        row.remaining_run_days = Some(working_days(&calendar, from, to)?);
        if self.work_dates == ReleasedWorkDates::Schedule {
            // Without a place in the schedule, the planned date counts.
            let open = job
                .operations
                .iter()
                .filter(|op| !matches!(op.status, OperationStatus::Done(_)));
            if open
                .clone()
                .all(|op| op.scheduled_start_at.is_some() && op.scheduled_end_at.is_some())
                && let Some(start) = open.clone().filter_map(|op| op.scheduled_start_at).min()
                && let Some(end) = open.clone().filter_map(|op| op.scheduled_end_at).max()
            {
                let start = self.date_at(start)?;
                row.start_date = Some(
                    open.filter_map(|op| op.published_start)
                        .min()
                        .map_or(start, |date| date.min(start)),
                );
                row.revised_eta_date = Some(self.date_at(end)?.max(today));
            }
        }
        Ok(row)
    }
}

// Open parts of a job. As after a conversion, a schedule does not move their
// need date. A moving date would let the parts of a late job wait without end.
fn job_parts(
    shop: &Shop<'_>,
    id: JobId,
    job: &Job,
    demands: &mut Vec<DemandOccurrence>,
) -> Result<(), SimError> {
    for (index, line) in job.lines.iter().enumerate().filter(|(_, line)| !line.taken) {
        let step = shop.step(&job.bom_revision_id, line.operation)?;
        let number = u32::try_from(step.line_number).map_err(|_| {
            error::invalid_plan(format!(
                "operation {} has a negative number",
                step.durable_key
            ))
        })?;
        demands.push(DemandOccurrence {
            durable_key: if job.mrp_dates.is_some() {
                let mut key = id.line_durable_key(number, index);
                for part in &line.path {
                    key.push_str("\0component:");
                    key.push_str(part);
                }
                key
            } else {
                id.line_durable_key(number, index)
            },
            demand: DemandRef::WorkOrderOperationLine(id.line_key(index)),
            node: PoolNodeKey::clone(&line.node),
            need_date: job.mrp_dates.map_or(line.need_date, |d| d.start),
            quantity: line.needed,
            fulfilled_qty: Decimal::ZERO,
            priority: 0,
            enables_supply: Some(EnabledSupply::WorkOrder(id.key())),
            parent: None,
            // As in a conversion, the part of a phantom has no line of its own route.
            bom_operation_line_id: match line.path.as_slice() {
                [key] => shop.line_id(key).cloned(),
                _ => None,
            },
        });
    }
    Ok(())
}

// Goods that an ordered transfer still needs at its origin. MRP finds the parts of a
// phantom, as for a planned transfer.
fn transfer_goods(id: TransferId, transfer: &OrderedTransfer) -> DemandOccurrence {
    DemandOccurrence {
        durable_key: id.durable_key(),
        demand: DemandRef::TransferOrderLine(id.key()),
        node: PoolNodeKey {
            site_location_id: transfer.origin_site_location_id.clone(),
            ..PoolNodeKey::clone(&transfer.node)
        },
        need_date: transfer
            .mrp_dates
            .map_or(transfer.release_date, |d| d.start),
        quantity: transfer.quantity,
        fulfilled_qty: Decimal::ZERO,
        priority: 0,
        enables_supply: Some(EnabledSupply::TransferAwaitingDispatch(id.key())),
        parent: None,
        bom_operation_line_id: None,
    }
}

fn has_units(line: &JobLine) -> bool {
    !line.before.is_zero() || line.taken && !line.needed.is_zero()
}

// Seconds that one operation of a job still needs for its units, at the rates of MRP.
fn open_s(
    operation: &JobOperation,
    step: &CapacityOperation,
    units: Decimal,
    now: SchedTime,
) -> Result<i64, SimError> {
    Ok(match &operation.status {
        OperationStatus::Done(_) => 0,
        OperationStatus::Running(run) => {
            let spans = run.segments.iter().map(|segment| segment.interval);
            spans
                .map(|span| (span.end_at.0 - span.start_at.0.max(now.0)).max(0))
                .sum()
        }
        // The job closes without this work.
        OperationStatus::Waiting if units.is_zero() => 0,
        OperationStatus::Waiting => step.required_s(units)?,
    })
}

// Days of one operation in the last schedule.
fn scheduled_days(
    clock: &SimClock,
    operation: &JobOperation,
    now: SchedTime,
    open_s: i64,
) -> Result<BTreeMap<NaiveDate, i64>, SimError> {
    Ok(match &operation.status {
        OperationStatus::Done(_) => BTreeMap::new(),
        OperationStatus::Running(run) if !operation.scheduled.is_empty() => {
            // The schedule already excludes progress posted before the run.
            // No more units are posted until this operation ends. Consume
            // only worked seconds from the earliest booked day first.
            let today = clock.date_at(now)?;
            let mut elapsed = run
                .segments
                .iter()
                .map(|segment| {
                    let span = segment.interval;
                    (span.end_at.min(now).0 - span.start_at.0).max(0)
                })
                .sum::<i64>();
            let mut days = BTreeMap::new();
            for (&day, &seconds) in &operation.scheduled {
                let used = elapsed.min(seconds);
                elapsed -= used;
                if seconds > used {
                    *days.entry(day.max(today)).or_default() += seconds - used;
                }
            }
            days
        }
        OperationStatus::Running(run) => {
            let mut days = BTreeMap::new();
            for segment in &run.segments {
                let start_at = segment.interval.start_at.max(now);
                let span = TimeInterval {
                    start_at,
                    ..segment.interval
                };
                clock.add_seconds(span, &mut days)?;
            }
            days
        }
        OperationStatus::Waiting => {
            let today = clock.date_at(now)?;
            let mut past = operation.scheduled.clone();
            let mut days = past.split_off(&today);
            let missing = open_s - days.values().sum::<i64>();
            if missing > 0 && !past.is_empty() {
                *days.entry(today).or_default() += missing.min(past.values().sum());
            }
            days
        }
    })
}

// Unscheduled work and its booked days in the same operation order.
fn existing_order(
    id: JobId,
    job: &Job,
    route: &[CapacityOperation],
    now: SchedTime,
    days: &mut Vec<BTreeMap<NaiveDate, i64>>,
) -> Result<ExistingOrder, SimError> {
    let mut operations = Vec::new();
    for (index, (operation, step)) in job.operations.iter().zip(route).enumerate() {
        let remaining_s = open_s(operation, step, operation.open_units(job.units()), now)?;
        if remaining_s > 0 {
            if let Some(op) = job.booked.as_ref().and_then(|booked| booked.get(index)) {
                days.push(op.days.clone());
            }
            operations.push(RemainingOperation {
                work_center_id: step.work_center_id.clone(),
                remaining_s,
            });
        }
    }
    let order = ExistingOrder {
        id: ExtKey(format!("work:{id}")),
        receipt_date: job.receipt_date,
        operations,
    };
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{clock, date, run};

    #[test]
    fn running_hours_follow_the_slot_and_the_real_start() {
        let clock = clock(3, &[]);
        let hour = |h: i64| SchedTime(h * 3600);
        let mut op = JobOperation {
            scheduled: BTreeMap::from([(date(0), 14400)]),
            scheduled_start_at: Some(hour(8)),
            scheduled_end_at: Some(hour(12)),
            status: OperationStatus::Running(run(None, hour(10), hour(12))),
            ..JobOperation::default()
        };
        let days = |op: &JobOperation| scheduled_days(&clock, op, hour(11), 3600).unwrap();
        assert_eq!(days(&op), BTreeMap::from([(date(0), 10800)]));
        op.scheduled = BTreeMap::from([(date(0), 7200), (date(1), 7200)]);
        op.scheduled_end_at = Some(hour(34));
        assert_eq!(
            days(&op),
            BTreeMap::from([(date(0), 3600), (date(1), 7200)])
        );
    }

    #[test]
    fn step_19_an_early_start_uses_the_open_shift_before_the_slot() {
        use sched_core::{ResourceSelector, RunDuration, fixture::operation};
        let hour = |h: i64| SchedTime(h * 3600);
        let station = sched_core::ExtKey("machine".into());
        let step = operation(
            "pump",
            1,
            ResourceSelector::Specific(station.clone()),
            RunDuration::FixedSeconds(14400),
        );
        let shift = TimeInterval {
            start_at: hour(6),
            end_at: hour(16),
        };
        let work = crate::stations::begin(&station, &[shift], &step, 14400, hour(7)).unwrap();
        assert_eq!(work.start_at, hour(7));
        let op = JobOperation {
            scheduled: BTreeMap::from([(date(0), 14400)]),
            scheduled_start_at: Some(hour(8)),
            scheduled_end_at: Some(hour(12)),
            status: OperationStatus::Running(work),
            ..JobOperation::default()
        };
        let days = scheduled_days(&clock(3, &[]), &op, hour(9), 7200).unwrap();
        assert_eq!(days, BTreeMap::from([(date(0), 7200)]));
    }

    #[test]
    fn booked_station_hours() {
        use sched_core::{ResourceSelector, RunDuration, fixture::operation};
        let hour = |h: i64| SchedTime(h * 3600);
        let shifts = |start| {
            [start, start + 24].map(|h| TimeInterval {
                start_at: hour(h),
                end_at: hour(h + 4),
            })
        };
        let calendars = BTreeMap::from([("A", shifts(8)), ("B", shifts(12))]);
        let station = sched_core::ExtKey("A".into());
        let step = operation(
            "pump",
            1,
            ResourceSelector::Specific(station.clone()),
            RunDuration::FixedSeconds(28800),
        );
        let work = crate::stations::begin(
            &station,
            &calendars[station.0.as_str()],
            &step,
            28800,
            hour(8),
        )
        .unwrap();
        assert_eq!(work.start_at, hour(8));
        let op = JobOperation {
            scheduled: BTreeMap::from([(date(0), 14400), (date(1), 14400)]),
            scheduled_start_at: Some(hour(8)),
            scheduled_end_at: Some(hour(36)),
            status: OperationStatus::Running(work),
            ..JobOperation::default()
        };
        let days = scheduled_days(&clock(3, &[]), &op, hour(16), 28800).unwrap();
        assert_eq!(days, BTreeMap::from([(date(1), 14400)]));
    }
}
