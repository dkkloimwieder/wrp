//! The factory and its plan as the scheduler sees them at one instant.

use std::collections::{BTreeMap, BTreeSet};

use mrp_core::{CompactPlanningResult, OrderType, PlannedOrderView, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::keys::{PlannedKey, number_duplicates, planned_key, quantity_text};
use sched_core::material::{MaterialContext, add_edges, resolve};
use sched_core::{
    CapacityMode, Direction, EdgeLag, ExtKey, MaterialConstraintMode, MaterialStatus, NodeKey,
    ResourceCapabilityWindow, SchedOperation, SchedOrder, SchedTime, SchedTransfer, ScheduleConfig,
    SchedulingSnapshot, ready_after,
};

use crate::assign::{NewPlan, PlannedLot};
use crate::calendar::Horizon;
use crate::ids::WorkRef;
use crate::input::FactoryData;
use crate::pegs::{plain_rows, transfer_ref, with_exact_times};
use crate::plan_input::PlanInput;
use crate::settings::Policy;
use crate::shop::Shop;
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
    /// Builds the input of the scheduler for a plan of this instant.
    ///
    /// The lots of `plan` have the order of the planned orders of `result`.
    pub(crate) fn build(
        &self,
        result: &CompactPlanningResult<'_>,
        plan: &NewPlan,
    ) -> Result<SchedulingSnapshot, SimError> {
        let schedule = &self.factory.schedule;
        let transfers = self.transfers(result, plan)?;
        let mut snapshot = SchedulingSnapshot {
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
        self.lots(result, plan, &mut snapshot.orders)?;
        self.material(result, plan, &mut snapshot)?;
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
        let clock = &self.factory.clock;
        let days = clock.days();
        let index = date.signed_duration_since(clock.start_date()).num_days();
        let at = match usize::try_from(index).map(|index| days.get(index)) {
            Ok(Some(day)) => day.local.start_at,
            Ok(None) => {
                let last = i64::try_from(days.len()).unwrap_or(i64::MAX);
                let later = index.saturating_sub(last).saturating_mul(86_400);
                SchedTime(clock.end_at().0.saturating_add(later))
            }
            // The due time of an old need keeps its order among other old needs.
            // An earlier clock change moves it by one hour, but never past another date.
            Err(_) => {
                let start = days.first().map_or(0, |day| day.local.start_at.0);
                SchedTime(start.saturating_add(index.saturating_mul(86_400)))
            }
        };
        self.relative(at)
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
            let Some(first) = job.operations.iter().position(waits) else {
                continue;
            };
            let earliest = match self.times {
                Times::Exact => self.shop.after_predecessor(job, first)?,
                #[cfg(feature = "test-util")]
                Times::Dates => None,
            };
            let durable_key = id.work_key();
            let route = self.shop.route(&job.bom_revision_id)?;
            let operations = operations(&route[first..], job.start_qty);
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
                operations,
            });
        }
        Ok(orders)
    }

    // Planned orders of one type with their sort keys, in the order of the plan.
    fn planned<'p>(
        &self,
        result: &'p CompactPlanningResult<'_>,
        plan: &'p NewPlan,
        order_type: OrderType,
    ) -> Result<Vec<(&'p PlannedLot, String)>, SimError> {
        let mut lots = Vec::new();
        let mut keys = Vec::new();
        for (order, lot) in result.planned_orders().zip(&plan.lots) {
            if order.order_type == order_type {
                keys.push(((order.split_index, order.id), self.durable_key(&order)?));
                lots.push(lot);
            }
        }
        Ok(lots.into_iter().zip(number_duplicates(keys)).collect())
    }

    fn durable_key(&self, order: &PlannedOrderView<'_>) -> Result<String, SimError> {
        let names = &self.factory.names;
        let name = |names: &'_ BTreeMap<mrp_core::ExtKey, String>, id: &mrp_core::ExtKey| {
            let name = names.get(id).cloned();
            name.ok_or_else(|| error::invalid_start(format!("{} has no business key", id.0)))
        };
        let origin = match order.order_type {
            OrderType::Transfer => {
                let source = self.input.source(order.item_source_id)?;
                let site = source.src_site_location_id.as_ref();
                site.map(|site| name(&names.sites, site)).transpose()?
            }
            OrderType::Work | OrderType::Purchase => None,
        };
        let node = order.node;
        Ok(planned_key(&PlannedKey {
            firm: false,
            item: &name(&names.items, &node.item_id)?,
            origin: origin.as_deref(),
            site: &name(&names.sites, &node.site_location_id)?,
            pool: &name(&self.factory.pools, &node.demand_pool_id)?,
            release_date: &order.release_date.to_string(),
            receipt_date: &order.receipt_date.to_string(),
            quantity: &quantity_text(order.quantity),
        }))
    }

    fn lots(
        &self,
        result: &CompactPlanningResult<'_>,
        plan: &NewPlan,
        orders: &mut Vec<SchedOrder>,
    ) -> Result<(), SimError> {
        for (lot, durable_key) in self.planned(result, plan, OrderType::Work)? {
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
                operations,
            });
        }
        Ok(())
    }

    fn transfers(
        &self,
        result: &CompactPlanningResult<'_>,
        plan: &NewPlan,
    ) -> Result<Vec<SchedTransfer>, SimError> {
        let mut rows = Vec::new();
        for (lot, durable_key) in self.planned(result, plan, OrderType::Transfer)? {
            let transit = (lot.receipt_date - lot.release_date).num_days();
            let origin = &self.input.source(&lot.item_source_id)?.src_site_location_id;
            let (Ok(transit_days), Some(origin)) = (u32::try_from(transit), origin) else {
                return Err(error::invalid_plan(format!("{durable_key} has no trip")));
            };
            rows.push(SchedTransfer {
                transfer_ref: transfer_ref(lot.id),
                durable_key,
                item_id: key(&lot.node.item_id),
                quantity: lot.quantity,
                src_site_location_id: key(origin),
                dst_site_location_id: key(&lot.node.site_location_id),
                planned_dispatch_at: Some(self.midnight(lot.release_date)?),
                transit_days,
                due_at: self.midnight(lot.receipt_date)?,
                material_status: MaterialStatus::NotRequired,
            });
        }
        Ok(rows)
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

    fn material(
        &self,
        result: &CompactPlanningResult<'_>,
        plan: &NewPlan,
        snapshot: &mut SchedulingSnapshot,
    ) -> Result<(), SimError> {
        let clock = &self.factory.clock;
        let mut rows = plain_rows(result, plan, self.world, self.shop, clock)?;
        if self.times == Times::Exact {
            with_exact_times(&mut rows, self.world, |node, at| {
                self.usable_after(node, at)
            })?;
        }
        let mut material = Vec::with_capacity(rows.len());
        for assigned in rows {
            let mut row = assigned.row;
            row.ready_at = row.ready_at.map(|at| self.relative(at)).transpose()?;
            material.push(row);
        }
        let started: BTreeSet<_> = self
            .world
            .jobs()
            .iter()
            .filter(|(_, job)| has_progress(job))
            .map(|(id, _)| WorkRef::Job(*id).order_ref())
            .collect();
        let context = MaterialContext {
            scope: self.policy.material_scope,
            started: &started,
            ejected: &BTreeMap::new(),
        };
        let links = resolve(snapshot, material, &context);
        assert!(
            links.issues.is_empty(),
            "every need comes from the plan itself: {:?}",
            links.issues
        );
        let mut lags = BTreeMap::new();
        for (supplier, _) in &links.edges {
            if !lags.contains_key(supplier) {
                lags.insert(supplier.clone(), self.supplier_lag(supplier, plan)?);
            }
        }
        add_edges(snapshot, links.edges, |supplier| lags[supplier].clone());
        Ok(())
    }

    fn supplier_lag(&self, supplier: &NodeKey, plan: &NewPlan) -> Result<EdgeLag, SimError> {
        let work = match supplier {
            NodeKey::Operation(operation) => WorkRef::from_order_ref(&operation.order_ref),
            NodeKey::Transfer(sched_core::TransferRef::PlannedOrder(id)) => {
                WorkRef::from_order_ref(&sched_core::OrderRef::PlannedOrder(id.clone()))
            }
            NodeKey::Transfer(_) => None,
        };
        let node = match work {
            Some(WorkRef::Job(id)) => self.world.jobs().get(&id).map(|job| &job.node),
            Some(WorkRef::Planned(id)) => {
                let index = usize::try_from(id.0).ok().and_then(|id| id.checked_sub(1));
                index
                    .and_then(|index| plan.lots.get(index))
                    .map(|lot| &lot.node)
            }
            None => None,
        };
        node.map(|node| self.lag(node))
            .ok_or_else(|| error::invalid_plan(format!("the factory has no {supplier:?}")))
    }
}

fn has_progress(job: &Job) -> bool {
    job.operations
        .iter()
        .any(|row| row.status != OperationStatus::Waiting)
}

fn operations(route: &[SchedOperation], start_qty: Decimal) -> Vec<SchedOperation> {
    let mut operations = route.to_vec();
    for step in &mut operations {
        step.remaining_qty = start_qty;
    }
    operations
}
