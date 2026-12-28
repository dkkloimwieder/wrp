//! The factory and its plan as the scheduler sees them at one instant.

use std::collections::{BTreeMap, BTreeSet};

use mrp_core::{OrderType, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::keys::{PlannedKey, number_duplicates, planned_key, quantity_text};
use sched_core::material::{MaterialContext, add_edges, resolve};
use sched_core::{
    CapacityMode, Direction, EdgeLag, ExtKey, MaterialConstraintMode, MaterialStatus, NodeKey,
    ResourceCapabilityWindow, SchedOperation, SchedOrder, SchedTime, SchedTransfer, ScheduleConfig,
    SchedulingSnapshot, TransferRef, ready_after,
};

use crate::assign::PlannedLot;
use crate::calendar::Horizon;
use crate::ids::{SupplyKey, TransferId, WorkRef};
use crate::input::FactoryData;
use crate::pegs::{cutoff, known_end, material_rows, transfer_ref};
use crate::plan_input::PlanInput;
use crate::settings::Policy;
use crate::shop::{Shop, job_route};
use crate::world::{Job, OperationStatus, World};
use crate::{SimError, error};

/// Which times of running work and moving goods the schedule uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Times {
    /// Exact times of the factory.
    Exact,
    /// Only the dates that the database has. Tests compare them with a scheduling run.
    #[cfg(feature = "test-util")]
    Dates,
}

/// Everything that one scheduler input needs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SchedInput<'a, 'b> {
    pub(crate) factory: &'a FactoryData,
    pub(crate) policy: &'a Policy,
    pub(crate) input: &'b PlanInput<'a>,
    pub(crate) shop: &'b Shop<'a>,
    pub(crate) world: &'b World,
    pub(crate) horizon: Horizon,
    pub(crate) times: Times,
}

fn key(id: &mrp_core::ExtKey) -> ExtKey {
    ExtKey(id.0.clone())
}

impl SchedInput<'_, '_> {
    /// Builds the input of the scheduler for the factory at this instant.
    pub(crate) fn build(&self) -> Result<SchedulingSnapshot, SimError> {
        let schedule = &self.factory.schedule;
        let transfers = self.transfers()?;
        let mut snapshot = SchedulingSnapshot {
            pools: Vec::new(),
            config: ScheduleConfig {
                capacity_mode: CapacityMode::Finite,
                direction: Direction::Forward,
                material_mode: MaterialConstraintMode::On,
                priority_policy: self.policy.priority_policy.into(),
                horizon_end_at: self.relative(self.horizon.end_at())?,
            },
            calendars: Vec::with_capacity(schedule.calendars.len()),
            site_day_tables: schedule
                .site_day_tables
                .iter()
                .map(|table| self.horizon.site_days(table))
                .collect::<Result<_, _>>()?,
            // The simulation counts its own hours, so the schedule needs no load report.
            load_buckets: Vec::new(),
            capabilities: schedule.capabilities.clone(),
            resources: schedule.resources.clone(),
            resource_groups: schedule.resource_groups.clone(),
            capability_windows: schedule
                .capability_windows
                .iter()
                .map(|window| self.window(window))
                .collect::<Result<_, _>>()?,
            setup_matrix: schedule.setup_matrix.clone(),
            initial_setup_families: BTreeMap::new(),
            orders: self.jobs()?,
            precedence_edges: Vec::new(),
            local_days: if transfers.is_empty() {
                Vec::new()
            } else {
                self.horizon.local_days(&self.factory.clock)?
            },
            transfers,
        };
        self.calendars(&mut snapshot)?;
        self.lots(&mut snapshot.orders)?;
        self.material(&mut snapshot)?;
        Ok(snapshot)
    }

    /// Returns the due time of an order with this receipt date in seconds of the run.
    pub(crate) fn due_at(&self, date: chrono::NaiveDate) -> Result<SchedTime, SimError> {
        self.horizon.absolute(self.midnight(date)?)
    }

    fn relative(&self, at: SchedTime) -> Result<SchedTime, SimError> {
        self.horizon.relative(at)
    }

    // A date before or after the clock keeps its order among these dates.
    fn midnight(&self, date: chrono::NaiveDate) -> Result<SchedTime, SimError> {
        self.relative(self.factory.clock.midnight(date))
    }

    // A station with running work or a repair is closed until its known end.
    fn calendars(&self, snapshot: &mut SchedulingSnapshot) -> Result<(), SimError> {
        let schedule = &self.factory.schedule;
        for calendar in &schedule.calendars {
            snapshot
                .calendars
                .push(self.horizon.calendar(calendar, None)?);
        }
        if self.times != Times::Exact {
            return Ok(());
        }
        for resource in &mut snapshot.resources {
            let Some(station) = self.world.stations().get(&resource.id) else {
                continue;
            };
            let running = station.running.and_then(|(id, operation)| {
                match &self.world.jobs().get(&id)?.operations[operation].status {
                    OperationStatus::Running(run) => Some(run.end_at),
                    _ => None,
                }
            });
            let closed = running.max(station.down_until);
            if closed.is_none_or(|end| end <= self.horizon.now()) {
                continue;
            }
            let calendar = schedule
                .calendars
                .iter()
                .find(|row| row.calendar_id == resource.calendar_id)
                .ok_or_else(|| {
                    error::invalid_start(format!(
                        "station {} has no calendar",
                        resource.durable_key
                    ))
                })?;
            let mut calendar = self.horizon.calendar(calendar, closed)?;
            calendar.calendar_id = ExtKey(format!("busy {}", resource.id.0));
            resource.calendar_id = calendar.calendar_id.clone();
            snapshot.calendars.push(calendar);
        }
        Ok(())
    }

    fn window(
        &self,
        window: &ResourceCapabilityWindow,
    ) -> Result<ResourceCapabilityWindow, SimError> {
        let shift = |at: Option<SchedTime>| at.map(|at| self.relative(at)).transpose();
        Ok(ResourceCapabilityWindow {
            effective_at: shift(window.effective_at)?,
            expiration_at: shift(window.expiration_at)?,
            ..window.clone()
        })
    }

    // Open work of the jobs. A running operation stays outside, as in the database.
    fn jobs(&self) -> Result<Vec<SchedOrder>, SimError> {
        let mut orders = Vec::new();
        for (id, job) in self.world.jobs() {
            let waits = |row: &crate::world::JobOperation| row.status == OperationStatus::Waiting;
            // A job without units ends with its running operation.
            let first = job.operations.iter().position(waits);
            let Some(first) = first.filter(|_| !job.units().is_zero()) else {
                continue;
            };
            let earliest = match self.times {
                Times::Exact => self.shop.after_predecessor(job, first)?,
                #[cfg(feature = "test-util")]
                Times::Dates => None,
            };
            let durable_key = id.work_key();
            let route = job_route(self.shop.route(&job.bom_revision_id)?, job);
            let mut operations = operations(&route[first..], job.units());
            for (step, own) in operations.iter_mut().zip(&job.operations[first..]) {
                step.remaining_qty = own.open_units(job.units());
            }
            let (node, date) = (&job.node, job.receipt_date);
            let shop = self.shop;
            let order = shop.order_text(&durable_key, "work order", node, job.quantity, date);
            for step in &operations {
                shop.check_run(&order, step, self.horizon.now())?;
            }
            orders.push(SchedOrder {
                order_ref: WorkRef::Job(*id).order_ref(),
                durable_key,
                site_location_id: key(&job.node.site_location_id),
                item_id: key(&job.node.item_id),
                quantity: job.quantity,
                priority: 0,
                earliest_start_at: earliest
                    .filter(|at| *at > self.horizon.now())
                    .map(|at| self.relative(at))
                    .transpose()?,
                due_at: self.relative(job.due_at)?,
                without_due_time: false,
                operations,
            });
        }
        Ok(orders)
    }

    fn lag(&self, node: &PoolNodeKey) -> EdgeLag {
        EdgeLag::WorkingDays {
            site_day_table_id: key(&node.site_location_id),
            days: self.input.processing_days(node),
        }
    }

    // Goods that nobody can use within the clock are usable at its end.
    fn usable_after(&self, node: &PoolNodeKey, arrival: SchedTime) -> Result<SchedTime, SimError> {
        let end_at = self.factory.clock.end_at();
        let days = self.shop.working_days(&node.site_location_id)?;
        Ok(ready_after(arrival, &self.lag(node), days, end_at).unwrap_or(end_at))
    }

    // Planned orders of one type with their sort keys, in the order of the plan.
    fn planned(&self, order_type: OrderType) -> Result<Vec<(&PlannedLot, String)>, SimError> {
        let mut lots = Vec::new();
        let mut keys = Vec::new();
        let of_type = self.world.lots().values();
        for lot in of_type.filter(|lot| lot.order_type == order_type) {
            keys.push(((lot.split_index, lot.id), self.durable_key(lot)?));
            lots.push(lot);
        }
        Ok(lots.into_iter().zip(number_duplicates(keys)).collect())
    }

    fn durable_key(&self, lot: &PlannedLot) -> Result<String, SimError> {
        let names = &self.factory.names;
        let name = |names: &'_ BTreeMap<mrp_core::ExtKey, String>, id: &mrp_core::ExtKey| {
            let name = names.get(id).cloned();
            name.ok_or_else(|| error::invalid_start(format!("{} has no business key", id.0)))
        };
        let origin = match lot.order_type {
            OrderType::Transfer => {
                let source = self.input.source(&lot.item_source_id)?;
                let site = source.src_site_location_id.as_ref();
                site.map(|site| name(&names.sites, site)).transpose()?
            }
            OrderType::Work | OrderType::Purchase => None,
        };
        let node = &lot.node;
        Ok(planned_key(&PlannedKey {
            firm: false,
            item: &name(&names.items, &node.item_id)?,
            origin: origin.as_deref(),
            site: &name(&names.sites, &node.site_location_id)?,
            pool: &name(&self.factory.pools, &node.demand_pool_id)?,
            release_date: &lot.release_date.to_string(),
            receipt_date: &lot.receipt_date.to_string(),
            quantity: &quantity_text(lot.quantity),
        }))
    }

    fn lots(&self, orders: &mut Vec<SchedOrder>) -> Result<(), SimError> {
        for (lot, durable_key) in self.planned(OrderType::Work)? {
            let (Some(revision), Some(due_at)) = (&lot.bom_revision_id, lot.due_at) else {
                return Err(error::invalid_plan(format!("{durable_key} has no route")));
            };
            let operations = operations(self.shop.route(revision)?, lot.start_qty);
            let (node, date) = (&lot.node, lot.receipt_date);
            let shop = self.shop;
            let order = shop.order_text(&durable_key, "planned order", node, lot.quantity, date);
            for step in &operations {
                shop.check_run(&order, step, self.horizon.now())?;
            }
            // A negative number removes the limit.
            let days = u64::try_from(self.policy.max_days_early).ok();
            let earliest = days
                .map(|days| {
                    let date = lot.release_date.checked_sub_days(chrono::Days::new(days));
                    self.midnight(date.unwrap_or(chrono::NaiveDate::MIN))
                })
                .transpose()?;
            orders.push(SchedOrder {
                order_ref: WorkRef::Planned(lot.id).order_ref(),
                durable_key,
                site_location_id: key(&lot.node.site_location_id),
                item_id: key(&lot.node.item_id),
                quantity: lot.quantity,
                priority: 0,
                earliest_start_at: earliest,
                due_at: self.relative(due_at)?,
                without_due_time: false,
                operations,
            });
        }
        Ok(())
    }

    // The ordered transfers, then the planned ones.
    fn transfers(&self) -> Result<Vec<SchedTransfer>, SimError> {
        let mut rows = Vec::new();
        for (id, row) in self.world.ordered() {
            let trip = Trip {
                transfer_ref: id.transfer_ref(),
                durable_key: id.work_key(),
                node: &row.node,
                quantity: row.quantity,
                origin: &row.origin_site_location_id,
                release_date: row.release_date,
                receipt_date: row.receipt_date,
            };
            rows.push(self.transfer(trip)?);
        }
        // Planned transfers keep their projected date with a release window.
        if self.policy.effective_release_days() > 0 {
            return Ok(rows);
        }
        for (lot, durable_key) in self.planned(OrderType::Transfer)? {
            let source = self.input.source(&lot.item_source_id)?;
            let origin = source.src_site_location_id.as_ref();
            let trip = Trip {
                transfer_ref: transfer_ref(lot.id),
                node: &lot.node,
                quantity: lot.quantity,
                origin: origin.ok_or_else(|| no_trip(&durable_key))?,
                release_date: lot.release_date,
                receipt_date: lot.receipt_date,
                durable_key,
            };
            rows.push(self.transfer(trip)?);
        }
        Ok(rows)
    }

    fn transfer(&self, trip: Trip<'_>) -> Result<SchedTransfer, SimError> {
        let transit = (trip.receipt_date - trip.release_date).num_days();
        Ok(SchedTransfer {
            item_id: key(&trip.node.item_id),
            quantity: trip.quantity,
            src_site_location_id: key(trip.origin),
            dst_site_location_id: key(&trip.node.site_location_id),
            planned_dispatch_at: Some(self.midnight(trip.release_date)?),
            transit_days: u32::try_from(transit).map_err(|_| no_trip(&trip.durable_key))?,
            due_at: self.midnight(trip.receipt_date)?,
            material_status: MaterialStatus::NotRequired,
            transfer_ref: trip.transfer_ref,
            durable_key: trip.durable_key,
        })
    }

    // The time at which the units of a coming order are usable, as far as the planner knows.
    // It uses promised arrivals, never the real ones.
    fn ready_at(&self, supply: SupplyKey) -> Result<Option<SchedTime>, SimError> {
        let unknown = || error::invalid_plan(format!("the factory has no {supply:?}"));
        let exact = self.times == Times::Exact;
        if let Some(lot) = self.world.processing().get(&supply) {
            if exact {
                return Ok(Some(lot.usable_at));
            }
            return self.cutoff(&lot.node, self.input.date_at(lot.usable_at)?);
        }
        let (node, arrival, date) = match supply {
            SupplyKey::Planned(id) => {
                let lot = self.world.lots().get(&id).ok_or_else(unknown)?;
                return match lot.projected_date {
                    Some(date) => self.cutoff(&lot.node, date),
                    None => Ok(None),
                };
            }
            SupplyKey::Purchase(id) => {
                let row = self.world.purchases().get(&id).ok_or_else(unknown)?;
                (&row.node, None, row.promised_date)
            }
            SupplyKey::Transfer(id) if self.world.ordered().contains_key(&id) => {
                let row = &self.world.ordered()[&id];
                (&row.node, None, row.receipt_date.max(self.today()?))
            }
            SupplyKey::Transfer(id) => {
                let row = self.world.transfers().get(&id).ok_or_else(unknown)?;
                let at = row.promised_arrival_at;
                (&row.node, Some(at), self.input.date_at(at)?)
            }
            SupplyKey::Job(id) => {
                let job = self.world.jobs().get(&id).ok_or_else(unknown)?;
                let date = job.receipt_date.max(self.today()?);
                (&job.node, known_end(job), date)
            }
        };
        match arrival {
            Some(at) if exact => self.usable_after(node, at).map(Some),
            _ => self.cutoff(node, self.input.usable_date(node, date)?),
        }
    }

    fn today(&self) -> Result<chrono::NaiveDate, SimError> {
        self.factory.clock.date_at(self.horizon.now())
    }

    fn cutoff(
        &self,
        node: &PoolNodeKey,
        date: chrono::NaiveDate,
    ) -> Result<Option<SchedTime>, SimError> {
        cutoff(&self.factory.clock, node, date).map(Some)
    }

    fn material(&self, snapshot: &mut SchedulingSnapshot) -> Result<(), SimError> {
        let jobs = self.world.jobs().iter();
        let started: BTreeSet<_> = jobs
            .filter(|(_, job)| has_progress(job))
            .map(|(id, _)| WorkRef::Job(*id).order_ref())
            .collect();
        let context = MaterialContext {
            scope: self.policy.material_scope,
            started: &started,
            ejected: &BTreeMap::new(),
        };
        if self.policy.supply_links == sched_core::shared::SupplyLinks::Shared {
            return self.shared(snapshot, &context);
        }
        let mut rows = material_rows(self.world, self.shop, |supply| self.ready_at(supply))?;
        for row in &mut rows {
            row.ready_at = row.ready_at.map(|at| self.relative(at)).transpose()?;
        }
        let links = resolve(snapshot, rows, &context);
        assert!(
            links.issues.is_empty(),
            "every need comes from the plan itself: {:?}",
            links.issues
        );
        let mut lags = BTreeMap::new();
        for (supplier, _) in &links.edges {
            if !lags.contains_key(supplier) {
                lags.insert(supplier.clone(), self.supplier_lag(supplier)?);
            }
        }
        add_edges(snapshot, links.edges, |supplier| lags[supplier].clone());
        Ok(())
    }

    fn supplier_lag(&self, supplier: &NodeKey) -> Result<EdgeLag, SimError> {
        let work = match supplier {
            NodeKey::Operation(operation) => WorkRef::from_order_ref(&operation.order_ref),
            NodeKey::Transfer(TransferRef::PlannedOrder(id)) => {
                WorkRef::from_order_ref(&sched_core::OrderRef::PlannedOrder(id.clone()))
            }
            NodeKey::Transfer(transfer) => {
                let id = TransferId::from_transfer_ref(transfer);
                let row = id.and_then(|id| self.world.ordered().get(&id));
                return row.map(|row| self.lag(&row.node)).ok_or_else(|| {
                    error::invalid_plan(format!("the factory has no {supplier:?}"))
                });
            }
        };
        let node = match work {
            Some(WorkRef::Job(id)) => self.world.jobs().get(&id).map(|job| &job.node),
            Some(WorkRef::Planned(id)) => self.world.lots().get(&id).map(|lot| &lot.node),
            None => None,
        };
        node.map(|node| self.lag(node))
            .ok_or_else(|| error::invalid_plan(format!("the factory has no {supplier:?}")))
    }
}

/// A transfer that has not left, with its planned dates.
struct Trip<'a> {
    transfer_ref: TransferRef,
    durable_key: String,
    node: &'a PoolNodeKey,
    quantity: Decimal,
    origin: &'a mrp_core::ExtKey,
    release_date: chrono::NaiveDate,
    receipt_date: chrono::NaiveDate,
}

fn no_trip(durable_key: &str) -> SimError {
    error::invalid_plan(format!("{durable_key} has no trip"))
}

fn has_progress(job: &Job) -> bool {
    job.operations
        .iter()
        .any(|row| row.status != OperationStatus::Waiting)
}

fn operations(route: &[SchedOperation], units: Decimal) -> Vec<SchedOperation> {
    let mut operations = route.to_vec();
    for step in &mut operations {
        step.remaining_qty = units;
    }
    operations
}

impl SchedInput<'_, '_> {
    fn shared(
        &self,
        s: &mut SchedulingSnapshot,
        context: &MaterialContext<'_>,
    ) -> Result<(), SimError> {
        use crate::ids::{NeedKey, PegSupply};
        use crate::pegs::{consumer_of, supply_of};
        use sched_core::shared::{Nodes, Pool};
        let nodes = Nodes::new(s, context);
        let mut pools = BTreeMap::new();
        let mut dates = BTreeMap::new();
        for p in mrp_core::shared::pools(self.input.snapshot())? {
            let mut pool = Pool::new(&p.node.item_id.0);
            for (r, _) in p.needs {
                dates.insert(r.demand, r.need_date);
            }
            for row in p.supplies {
                match PegSupply::from_ref(&row.source) {
                    Some(PegSupply::Stock) => {
                        let last = row
                            .last
                            .and_then(|d| d.succ_opt())
                            .map(|d| self.midnight(d))
                            .transpose()?
                            .map(|t| SchedTime(t.0.saturating_sub(1)));
                        pool.receipt("stock", row.quantity, SchedTime(0), last);
                    }
                    Some(PegSupply::Order(k)) => {
                        if let Some(key) = nodes.maker(&supply_of(k, self.world)) {
                            pool.output(key, row.quantity, Some(self.lag(&p.node)));
                        } else if !row.uncertain {
                            let timed = self.world.processing().contains_key(&k)
                                || !matches!(k, SupplyKey::Purchase(_));
                            let ready = if self.times == Times::Exact && timed {
                                self.ready_at(k)?
                            } else {
                                row.ready
                                    .map(|d| cutoff(&self.factory.clock, &p.node, d))
                                    .transpose()?
                            };
                            if let Some(t) = ready {
                                pool.receipt(&row.name, row.quantity, self.relative(t)?, None);
                            }
                        }
                    }
                    None => {
                        return Err(error::invalid_plan(format!(
                            "unknown supply {:?}",
                            row.source
                        )));
                    }
                }
            }
            pools.insert(p.node, pool);
        }
        for (id, lot) in self.world.lots() {
            let pool = pools
                .entry((*lot.node).clone())
                .or_insert_with(|| Pool::new(&lot.node.item_id.0));
            let supply = SupplyKey::Planned(*id);
            if let Some(key) = nodes.maker(&supply_of(supply, self.world)) {
                pool.output(key, lot.quantity, Some(self.lag(&lot.node)));
            } else if let Some(t) = self.ready_at(supply)? {
                pool.receipt(
                    &format!("order {}", id.0),
                    lot.quantity,
                    self.relative(t)?,
                    None,
                );
            }
        }
        for (key, need) in self.world.assignments().needs() {
            if need.open().is_zero() {
                continue;
            }
            let Some(c) = consumer_of(key, self.world, self.shop, Some(&self.factory.routes))?
                .and_then(|c| nodes.consumer(c))
            else {
                continue;
            };
            let date = match key {
                NeedKey::PlannedLine(id, r) => self.world.lots()[&id].line(r).map(|l| l.need_date),
                NeedKey::PlannedTransfer(id, _) => Some(self.world.lots()[&id].release_date),
                NeedKey::JobLine(id, line) => dates
                    .get(&mrp_core::DemandRef::WorkOrderOperationLine(
                        id.line_key(line),
                    ))
                    .copied(),
                NeedKey::Transfer(id, _) => dates
                    .get(&mrp_core::DemandRef::TransferOrderLine(id.key()))
                    .copied(),
                _ => None,
            }
            .ok_or_else(|| error::invalid_plan(format!("missing date for {key:?}")))?;
            let pool = pools
                .entry(need.node().clone())
                .or_insert_with(|| Pool::new(&need.node().item_id.0));
            nodes.need(pool, c, need.open(), self.midnight(date)?);
        }
        s.pools = pools
            .into_values()
            .filter(|p| !p.needs.is_empty())
            .collect();
        Ok(())
    }
}
