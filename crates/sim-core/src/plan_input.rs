//! The factory as MRP sees it on one planning day.
//!
//! The rows are those that an MRP run reads from the database, with two
//! differences. Goods in processing stay a supply until they are usable. An open
//! job after its receipt date has the working days that its real work still
//! needs. The database has only the rates of the open operations for this, or
//! the planned interval of the job.

use std::collections::{BTreeMap, HashMap};

use chrono::{Days, NaiveDate};
use mrp_core::horizon::calculation_horizon;
use mrp_core::schedule::{CalendarIndex, add_gr_days, working_days};
use mrp_core::{
    DemandOccurrence, DemandRef, EnabledSupply, ExistingOrder, ExtKey, ItemSource, OpeningStock,
    PlanHistory, PlannedOrderView, PlanningSnapshot, PoolNodeKey, RemainingOperation,
    SupplyOccurrence, SupplyRef, SupplyType, window,
};
use rust_decimal::Decimal;
use sched_core::SchedTime;

use crate::ids::{JobId, SupplyKey, TransferId};
use crate::input::{FactoryData, PlanningInputs};
use crate::settings::Policy;
use crate::shop::Shop;
use crate::world::{Job, JobLine, OperationStatus, OrderedTransfer, World};
use crate::{SimError, error};

/// Input of MRP for one trial. Each planning day replaces only the moving rows.
#[derive(Debug)]
pub(crate) struct PlanInput<'a> {
    factory: &'a FactoryData,
    inputs: &'a PlanningInputs,
    horizons: &'a BTreeMap<NaiveDate, NaiveDate>,
    #[expect(dead_code, reason = "sales that become known later are not built yet")]
    sales_known_days: Option<u32>,
    display_days: u64,
    calendars: CalendarIndex<'a>,
    sources: HashMap<&'a str, &'a ItemSource>,
    processing_days: HashMap<(&'a str, &'a str), u32>,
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
            snapshot: PlanningSnapshot {
                // MRP then returns the group of each lot.
                history: Some(PlanHistory::default()),
                ..inputs.snapshot.clone()
            },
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
    pub(crate) fn due_date(&self, order: &PlannedOrderView<'_>) -> Result<NaiveDate, SimError> {
        let site = self.calendars.site(&order.node.site_location_id)?;
        Ok(order.schedule().due_date(&site)?)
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
        self.snapshot.snapshot_date = today;
        self.snapshot.display_horizon_date = display;
        self.snapshot.calc_horizon_date = horizon;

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
        self.snapshot.supplies = self.supplies(shop, today, now, world)?;

        self.ship(world);
        let mut demands = window::demands(
            &self.sales,
            &self.inputs.forecasts,
            &self.snapshot.policies,
            horizon,
        );
        for (id, job) in world.jobs() {
            job_parts(shop, *id, job, &mut demands)?;
        }
        for (id, transfer) in world.ordered() {
            demands.push(transfer_goods(*id, transfer));
        }
        self.snapshot.demands = demands;
        if let Some(capacity) = &mut self.snapshot.capacity {
            capacity.existing_orders.clear();
            for (id, job) in world.jobs() {
                if let Some(route) = capacity.routes.get(&job.bom_revision_id) {
                    capacity
                        .existing_orders
                        .push(existing_order(*id, job, route, now)?);
                }
            }
        }
        Ok(())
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
                purchase.promised_date,
                self.processing_days(&purchase.node),
            )?;
            row.received_qty = purchase.received_qty;
            row.start_date = purchase.issue_date;
            let vendor = purchase.vendor_id.as_ref();
            row.vendor_calendar_id = vendor
                .and_then(|id| self.inputs.vendor_calendars.get(id))
                .cloned();
            row.vendor_id = vendor.cloned();
            rows.push(row);
        }
        for (id, transfer) in world.ordered() {
            // Late goods at the origin delay the departure. MRP must not order again.
            let receipt_date = transfer.receipt_date.max(today);
            let mut row = self.receipt(
                SupplyKey::Transfer(*id),
                id.durable_key(),
                &transfer.node,
                transfer.quantity,
                receipt_date,
                self.processing_days(&transfer.node),
            )?;
            row.supply_type = SupplyType::TransferAwaitingDispatch;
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
            row.available_date = Some(usable);
            if row.supply_type == SupplyType::TransferInTransit {
                // The origin has no meaning after the arrival, but MRP asks for one.
                row.src_site_location_id = Some(lot.node.site_location_id.clone());
            }
            rows.push(row);
        }
        for (id, job) in world.jobs() {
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
        row.start_qty = Some(job.start_qty).filter(|start| *start != job.quantity);
        row.started = job.lines.iter().any(has_units);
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
            durable_key: id.line_durable_key(number, index),
            demand: DemandRef::WorkOrderOperationLine(id.line_key(index)),
            node: PoolNodeKey::clone(&line.node),
            need_date: line.need_date,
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
        need_date: transfer.release_date,
        quantity: transfer.quantity,
        fulfilled_qty: Decimal::ZERO,
        priority: 0,
        enables_supply: Some(EnabledSupply::TransferAwaitingDispatch(id.key())),
        parent: None,
        bom_operation_line_id: None,
    }
}

fn has_units(line: &JobLine) -> bool {
    line.taken && !line.needed.is_zero()
}

// Work that a job still needs from each work center.
fn existing_order(
    id: JobId,
    job: &Job,
    route: &[mrp_core::CapacityOperation],
    now: SchedTime,
) -> Result<ExistingOrder, SimError> {
    if route.len() != job.operations.len() {
        return Err(error::invalid_plan(format!(
            "{id:?} has {} operations, but its capacity route has {}",
            job.operations.len(),
            route.len()
        )));
    }
    let mut operations = Vec::new();
    for (operation, step) in job.operations.iter().zip(route) {
        let remaining_s = match &operation.status {
            OperationStatus::Done(_) => continue,
            OperationStatus::Running(run) => {
                let spans = run.segments.iter().map(|segment| segment.interval);
                spans
                    .map(|span| (span.end_at.0 - span.start_at.0.max(now.0)).max(0))
                    .sum()
            }
            OperationStatus::Waiting => step.required_s(job.start_qty)?,
        };
        if remaining_s > 0 {
            operations.push(RemainingOperation {
                work_center_id: step.work_center_id.clone(),
                remaining_s,
            });
        }
    }
    Ok(ExistingOrder {
        id: ExtKey(format!("work:{id}")),
        // As in the extraction, a job from a past due lot searches forward.
        receipt_date: job.past_due_release.unwrap_or(job.receipt_date),
        operations,
    })
}
