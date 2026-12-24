//! A small plant with a planner of its own, for tests of the main loop.
//!
//! The planner calls the real MRP and the real scheduler. It gives them the
//! state of the factory in the simplest correct form. The planner input for
//! data from the database is another part of the crate.

#![expect(dead_code, reason = "each test file uses another part of the plant")]
#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{Days, NaiveDate};
use mrp_core::fixture::SnapshotBuilder;
use mrp_core::schedule::add_gr_days;
use mrp_core::{
    Calendar, DemandOccurrence, DemandRef, EnabledSupply, ExtKey, NodeKey, OpeningStock, OrderType,
    PlannedOrderId, PlanningSnapshot, PoolNodeKey, SupplyOccurrence, SupplyRef, SupplyType,
    plan_compact,
};
use rust_decimal::Decimal;
use sched_core::keys::{PlannedKey, number_duplicates, planned_key, quantity_text};
use sched_core::material::{
    Consumer, MaterialContext, MaterialRow, MaterialScope, Supply, add_edges, resolve,
};
use sched_core::{
    CapacityMode, Direction, EdgeLag, LocalDay, MaterialConstraintMode, MaterialStatus, OrderRef,
    PreExpandedCalendar, PriorityPolicy, Resource, ResourceSelector, ResourceType, RunDuration,
    SchedOperation, SchedOrder, SchedTime, SchedTransfer, ScheduleConfig, SchedulingSnapshot,
    SiteDayTable, SiteWorkingDay, StaticSchedule, TimeInterval, TransferRef, Trip, ready_after,
    schedule, verify_schedule,
};
use sim_core::SimError;
use sim_core::assign::{NewPlan, RouteLine, Routes, read_plan};
use sim_core::calendar::{ClockDay, Horizon, SimClock};
use sim_core::engine::{
    Factory, Names, NoObserver, Observer, Planner, RandomEvents, TrialPlan, simulate,
};
use sim_core::fixture::{DAY_S, date};
use sim_core::ids::{JobId, PegSupply, PurchaseId, SaleId, SupplyKey, TransferId, WorkRef};
use sim_core::stations::Schedule;
use sim_core::world::{
    Job, JobLine, Opening, OperationRun, OperationStatus, ProcessingLot, Purchase, Transfer, World,
};

pub const HOUR: i64 = 3_600;

pub fn units(number: i64) -> Decimal {
    number.into()
}

/// Seconds of an hour of a day of the run, for a clock without changes.
pub fn hour(day: u32, hour: i64) -> SchedTime {
    SchedTime(i64::from(day) * DAY_S + hour * HOUR)
}

fn sched_key(id: &ExtKey) -> sched_core::ExtKey {
    sched_core::ExtKey(id.0.clone())
}

fn item_site(node: &PoolNodeKey) -> NodeKey {
    NodeKey {
        item_id: node.item_id.clone(),
        site_location_id: node.site_location_id.clone(),
    }
}

/// An operation on a station with fixed times in seconds.
pub fn step(line_number: i32, station: &str, setup_s: u64, run_s: u64) -> SchedOperation {
    let mut step = sched_core::fixture::operation(
        &format!("op {line_number}"),
        line_number,
        ResourceSelector::Specific(sched_core::ExtKey(station.to_owned())),
        RunDuration::FixedSeconds(run_s),
    );
    step.base_setup_s = setup_s;
    step
}

struct Site {
    id: ExtKey,
    closed: BTreeSet<u32>,
    cutoff_s: i64,
}

/// Builds a plant. The first site has the name `site` and is open every day.
pub struct PlantBuilder {
    pub catalog: SnapshotBuilder,
    days: Vec<LocalDay>,
    sites: Vec<Site>,
    schedule: StaticSchedule,
    lines: HashMap<ExtKey, RouteLine>,
    processing_days: BTreeMap<NodeKey, u32>,
}

impl PlantBuilder {
    /// Covers this many days of 24 hours.
    pub fn new(days: u32) -> Self {
        Self::with_clock_change(days, None)
    }

    /// Covers this many days. The clock moves by some hours at 03:00 of one of them.
    pub fn with_clock_change(days: u32, change: Option<(u32, i64)>) -> Self {
        let mut start = 0;
        let days = (0..days)
            .map(|day| {
                let step = change.filter(|(on, _)| *on == day).map(|(_, step)| step);
                let start_at = SchedTime(start);
                start += DAY_S - step.unwrap_or(0) * HOUR;
                LocalDay {
                    start_at,
                    end_at: SchedTime(start),
                    clock_change_at: step.map(|_| SchedTime(start_at.0 + 3 * HOUR)),
                }
            })
            .collect();
        Self {
            catalog: SnapshotBuilder::default(),
            days,
            sites: vec![Site {
                id: ExtKey("site".into()),
                closed: BTreeSet::new(),
                cutoff_s: 0,
            }],
            schedule: StaticSchedule::default(),
            lines: HashMap::new(),
            processing_days: BTreeMap::new(),
        }
    }

    /// Changes the closed days and the receiving cutoff of the first site.
    pub fn first_site(&mut self, closed: &[u32], cutoff_s: i64) {
        self.sites[0].closed = closed.iter().copied().collect();
        self.sites[0].cutoff_s = cutoff_s;
    }

    pub fn site(&mut self, closed: &[u32], cutoff_s: i64) -> ExtKey {
        let calendar = self.catalog.calendar(127);
        let id = self.catalog.site(&calendar);
        self.sites.push(Site {
            id: id.clone(),
            closed: closed.iter().copied().collect(),
            cutoff_s,
        });
        id
    }

    /// Adds a station that is open in these seconds of each day, except on some days.
    pub fn station(&mut self, name: &str, site: &ExtKey, shifts: &[(i64, i64)], closed: &[u32]) {
        let key = sched_core::ExtKey(name.to_owned());
        let mut intervals: Vec<TimeInterval> = Vec::new();
        for (day, bounds) in (0..).zip(&self.days) {
            for &(from, to) in shifts.iter().filter(|_| !closed.contains(&day)) {
                let start_at = SchedTime(bounds.start_at.0 + from);
                let end_at = SchedTime((bounds.start_at.0 + to).min(bounds.end_at.0));
                if start_at < end_at {
                    intervals.push(TimeInterval { start_at, end_at });
                }
            }
        }
        self.schedule.calendars.push(PreExpandedCalendar {
            calendar_id: key.clone(),
            intervals,
        });
        self.schedule.resources.push(Resource {
            id: key.clone(),
            durable_key: name.to_owned(),
            resource_type: ResourceType::WorkCenter,
            site_location_id: sched_key(site),
            calendar_id: key,
            efficiency_factor: Decimal::ONE,
        });
    }

    pub fn item(&mut self, name: &str) -> PoolNodeKey {
        self.catalog.item(name)
    }

    pub fn processing(&mut self, node: &PoolNodeKey, days: u32) {
        self.processing_days.insert(item_site(node), days);
    }

    /// Adds a route and its parts: node, units for one unit, position of the operation.
    pub fn make(
        &mut self,
        node: &PoolNodeKey,
        lead_days: u32,
        operations: Vec<SchedOperation>,
        parts: &[(&PoolNodeKey, Decimal, usize)],
    ) {
        let revision = self.catalog.bom(node);
        for (part, quantity, operation) in parts {
            let line = self.catalog.component(&revision, part, *quantity);
            let row = RouteLine {
                bom_revision_id: revision.clone(),
                operation: *operation,
                durable_key: format!("{}/{}", node.item_id.0, part.item_id.0).into(),
            };
            self.lines.insert(line, row);
        }
        self.catalog.make(node, &revision, lead_days);
        self.schedule
            .operations
            .insert(sched_key(&revision), operations);
    }

    pub fn build(self, opening: Opening) -> Plant {
        let mut catalog = self.catalog.build();
        let mut cutoffs = BTreeMap::new();
        let mut schedule = self.schedule;
        for site in &self.sites {
            let row = catalog
                .sites
                .iter()
                .find(|row| row.site_location_id == site.id);
            let calendar = &row.unwrap().calendar_id;
            let calendar = catalog.calendars.iter_mut().find(|c| c.id == *calendar);
            let exceptions = &mut calendar.unwrap().exceptions;
            let mut table = Vec::new();
            for (day, bounds) in (0..).zip(&self.days) {
                let cutoff_at = SchedTime(bounds.start_at.0 + site.cutoff_s);
                cutoffs
                    .entry(site.id.clone())
                    .or_insert_with(Vec::new)
                    .push(cutoff_at);
                if site.closed.contains(&day) {
                    exceptions.insert(date(day), false);
                } else {
                    table.push(SiteWorkingDay {
                        day_start_at: bounds.start_at,
                        day_end_at: bounds.end_at,
                        cutoff_at,
                    });
                }
            }
            schedule.site_day_tables.push(SiteDayTable {
                id: sched_key(&site.id),
                working_days: table,
            });
        }
        for policy in &mut catalog.policies {
            let key = NodeKey {
                item_id: policy.item_id.clone(),
                site_location_id: policy.site_location_id.clone(),
            };
            policy.gr_processing_days = self.processing_days.get(&key).copied().unwrap_or(0);
        }
        schedule.local_days = self.days;
        let days = schedule.local_days.iter().map(|day| ClockDay {
            first_midnight_at: day.start_at,
            local: *day,
        });
        let clock = SimClock::new(date(0), days.collect(), cutoffs).unwrap();
        let name = |id: &ExtKey| (id.clone(), format!("number {}", id.0));
        Plant {
            routes: Routes {
                operations: schedule
                    .operations
                    .iter()
                    .map(|(id, route)| (ExtKey(id.0.clone()), route.len()))
                    .collect(),
                lines: self.lines,
            },
            names: Names {
                items: catalog.policies.iter().map(|p| name(&p.item_id)).collect(),
                sites: self.sites.iter().map(|s| name(&s.id)).collect(),
            },
            catalog,
            schedule,
            clock,
            processing_days: self.processing_days,
            opening,
        }
    }
}

/// Everything about the plant that does not change.
#[derive(Clone)]
pub struct Plant {
    pub catalog: PlanningSnapshot,
    pub routes: Routes,
    pub schedule: StaticSchedule,
    pub clock: SimClock,
    pub processing_days: BTreeMap<NodeKey, u32>,
    pub names: Names,
    pub opening: Opening,
}

/// What a test changes about a run.
#[derive(Debug, Clone, Copy)]
pub struct Options<'a> {
    pub days: u32,
    pub replan_days: u32,
    pub scope: MaterialScope,
    pub max_days_early: i32,
    pub events: Option<&'a RandomEvents>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Self {
            days: 10,
            replan_days: 1,
            scope: MaterialScope::Operation,
            max_days_early: 0,
            events: None,
        }
    }
}

impl Plant {
    pub fn world(&self) -> World {
        let mut opening = self.opening.clone();
        let resources = &self.schedule.resources;
        opening.stations = resources.iter().map(|row| row.id.clone()).collect();
        World::new(opening).unwrap()
    }

    pub fn midnight(&self, date: NaiveDate) -> SchedTime {
        self.clock.day(date).unwrap().local.start_at
    }

    /// Runs the plant with any planner.
    pub fn run_with(
        &self,
        options: &Options<'_>,
        planner: &mut impl Planner,
        observer: &mut impl Observer,
    ) -> Result<World, SimError> {
        let step = usize::try_from(options.replan_days).unwrap();
        let replan_dates: Vec<_> = (0..options.days).step_by(step).map(date).collect();
        simulate(
            &Factory {
                clock: &self.clock,
                schedule: &self.schedule,
                processing_days: &self.processing_days,
                names: &self.names,
            },
            &TrialPlan {
                scope: options.scope,
                replan_dates: &replan_dates,
                end_date: date(options.days),
                events: options.events,
            },
            self.world(),
            planner,
            observer,
        )
    }

    /// Runs the plant with its own planner and keeps all plans and events.
    pub fn run(&self, options: &Options<'_>) -> Run {
        let mut planner = SmallPlanner::new(self, *options);
        let mut log = Log::default();
        let world = self.run_with(options, &mut planner, &mut log).unwrap();
        world.check();
        Run {
            world,
            plans: planner.plans,
            log,
        }
    }

    fn days_of(&self, site: &ExtKey) -> &[SiteWorkingDay] {
        let table = |table: &&SiteDayTable| table.id.0 == site.0;
        let found = self.schedule.site_day_tables.iter().find(table);
        &found.unwrap().working_days
    }

    fn lag(&self, node: &PoolNodeKey) -> EdgeLag {
        let days = self.processing_days.get(&item_site(node));
        EdgeLag::WorkingDays {
            site_day_table_id: sched_key(&node.site_location_id),
            days: days.copied().unwrap_or(0),
        }
    }

    /// Time at which made or transferred goods are usable, at most the end of the clock.
    pub fn usable_after(&self, node: &PoolNodeKey, finish: SchedTime) -> SchedTime {
        let days = self.days_of(&node.site_location_id);
        let end_at = self.clock.end_at();
        ready_after(finish, &self.lag(node), days, end_at).unwrap_or(end_at)
    }

    /// Date of a time, or the first date after the clock.
    fn date_at(&self, at: SchedTime) -> NaiveDate {
        let days = u64::try_from(self.clock.days().len()).unwrap();
        let after = self.clock.start_date() + Days::new(days);
        self.clock.date_at(at).unwrap_or(after)
    }

    fn available(&self, node: &PoolNodeKey, receipt: NaiveDate) -> NaiveDate {
        let site = |row: &&mrp_core::SiteDef| row.site_location_id == node.site_location_id;
        let calendar = &self.catalog.sites.iter().find(site).unwrap().calendar_id;
        let calendar = self.catalog.calendars.iter().find(|c| c.id == *calendar);
        let days = self.processing_days.get(&item_site(node));
        let calendar = Calendar::new(calendar.unwrap());
        add_gr_days(&calendar, receipt, days.copied().unwrap_or(0)).unwrap()
    }
}

/// One plan with its MRP input.
pub struct Planned {
    pub at: SchedTime,
    pub input: PlanningSnapshot,
    pub sched_input: SchedulingSnapshot,
    pub plan: NewPlan,
    pub schedule: Schedule,
}

impl Planned {
    /// Units of an item in the new orders of this plan.
    pub fn ordered(&self, node: &PoolNodeKey) -> Decimal {
        let lots = self.plan.lots.iter().filter(|lot| *lot.node == *node);
        lots.map(|lot| lot.quantity).sum()
    }
}

/// Plans with the real MRP and the real scheduler.
pub struct SmallPlanner<'a> {
    plant: &'a Plant,
    options: Options<'a>,
    pub plans: Vec<Planned>,
}

fn supply_row(
    supply_type: SupplyType,
    id: ExtKey,
    durable_key: String,
    node: &PoolNodeKey,
    quantity: Decimal,
    receipt: NaiveDate,
    available: NaiveDate,
) -> SupplyOccurrence {
    SupplyOccurrence {
        durable_key,
        supply_type,
        id,
        node: node.clone(),
        remaining_qty: quantity,
        received_qty: Decimal::ZERO,
        withheld_qty: Decimal::ZERO,
        start_qty: None,
        started: false,
        fixed_receipt_date: Some(receipt),
        revised_eta_date: None,
        available_date: Some(available),
        start_date: None,
        remaining_run_days: None,
        gr_processing_days: 0,
        firm_planned_order_type: None,
        src_site_location_id: None,
        item_source_id: None,
        vendor_id: Some(ExtKey("vendor".into())),
        bom_id: None,
        vendor_calendar_id: None,
    }
}

// The operation that runs or comes next, and whether it runs.
fn progress(job: &Job) -> (usize, Option<&OperationRun>) {
    let open =
        |row: &sim_core::world::JobOperation| !matches!(row.status, OperationStatus::Done(_));
    let next = job.operations.iter().position(open).unwrap();
    match &job.operations[next].status {
        OperationStatus::Running(run) => (next, Some(run)),
        _ => (next, None),
    }
}

impl<'a> SmallPlanner<'a> {
    pub fn new(plant: &'a Plant, options: Options<'a>) -> Self {
        Self {
            plant,
            options,
            plans: Vec::new(),
        }
    }

    fn route(&self, revision: &ExtKey) -> &'a [SchedOperation] {
        &self.plant.schedule.operations[&sched_key(revision)]
    }

    /// The dates and units that MRP knows today.
    fn mrp_input(&self, today: NaiveDate, world: &World) -> PlanningSnapshot {
        let plant = self.plant;
        let mut input = plant.catalog.clone();
        input.snapshot_date = today;
        input.display_horizon_date = today + Days::new(30);
        input.calc_horizon_date = today + Days::new(40);
        let last = input.calc_horizon_date;
        for (node, balance) in world.stock().iter() {
            input.opening_stock.push(OpeningStock {
                node: node.clone(),
                free_qty: balance.usable(),
                expiring: BTreeMap::new(),
                hard_inventory: BTreeMap::new(),
            });
        }
        for (id, row) in world.purchases() {
            input.supplies.push(supply_row(
                SupplyType::PurchaseOrderLine,
                id.key(),
                id.durable_key(),
                &row.node,
                row.quantity,
                row.promised_date,
                plant.available(&row.node, row.promised_date),
            ));
        }
        for (id, row) in world.transfers() {
            let arrival = plant.date_at(row.promised_arrival_at);
            let usable = plant.usable_after(&row.node, row.promised_arrival_at);
            let mut supply = supply_row(
                SupplyType::TransferInTransit,
                id.key(),
                id.durable_key(),
                &row.node,
                row.quantity,
                arrival,
                plant.date_at(usable),
            );
            supply.src_site_location_id = Some(row.origin_site_location_id.clone());
            input.supplies.push(supply);
        }
        for (key, row) in world.processing() {
            let usable = plant.clock.date_at(row.usable_at).unwrap();
            let SupplyRef::External { supply_type, id } = SupplyRef::from(*key) else {
                unreachable!("goods in processing belong to a real order")
            };
            let mut supply = supply_row(
                supply_type,
                id.clone(),
                format!("order:{}", id.0),
                &row.node,
                row.quantity,
                usable,
                usable,
            );
            if supply_type == SupplyType::WorkOrder {
                supply.start_date = Some(today);
                supply.remaining_run_days = Some(0);
            }
            if supply_type == SupplyType::TransferInTransit {
                supply.src_site_location_id = Some(row.node.site_location_id.clone());
            }
            input.supplies.push(supply);
        }
        for (id, job) in world.jobs() {
            // A job that is late must not look like a job that never comes.
            let receipt = job.receipt_date.max(today);
            let mut supply = supply_row(
                SupplyType::WorkOrder,
                id.key(),
                id.durable_key(),
                &job.node,
                job.quantity,
                receipt,
                plant.available(&job.node, receipt),
            );
            supply.start_qty = Some(job.start_qty).filter(|start| *start != job.quantity);
            supply.start_date = Some(today);
            supply.remaining_run_days = Some(0);
            input.supplies.push(supply);
            for (index, line) in job.lines.iter().enumerate().filter(|(_, line)| !line.taken) {
                let start = job.operations[line.operation].scheduled_start_at;
                let need = start.map(|at| plant.clock.date_at(at).unwrap());
                input.demands.push(DemandOccurrence {
                    durable_key: id.line_durable_key(10, index),
                    demand: DemandRef::WorkOrderOperationLine(id.line_key(index)),
                    node: PoolNodeKey::clone(&line.node),
                    need_date: need.unwrap_or(today).max(today),
                    quantity: line.needed,
                    fulfilled_qty: Decimal::ZERO,
                    priority: 0,
                    enables_supply: Some(EnabledSupply::WorkOrder(id.key())),
                    parent: None,
                    bom_operation_line_id: None,
                });
            }
        }
        for sale in world.sales() {
            let row = &sale.order;
            // A shipped sale still uses up its forecast.
            let (open, shipped) = match sale.shipped_at {
                Some(_) => (Decimal::ZERO, row.quantity),
                None => (row.quantity, Decimal::ZERO),
            };
            if row.need_date <= last {
                input.demands.push(DemandOccurrence {
                    durable_key: row.durable_key.clone(),
                    demand: row.demand.clone(),
                    node: row.node.clone(),
                    need_date: row.need_date,
                    quantity: open,
                    fulfilled_qty: row.fulfilled_qty + shipped,
                    priority: row.priority,
                    enables_supply: None,
                    parent: None,
                    bom_operation_line_id: None,
                });
            }
        }
        input
    }

    /// Orders of the scheduler: open jobs first, then planned lots.
    fn orders(&self, world: &World, horizon: Horizon, plan: &NewPlan) -> Vec<SchedOrder> {
        let relative = |at| horizon.relative(at).unwrap();
        let mut orders = Vec::new();
        for (id, job) in world.jobs() {
            let (next, running) = progress(job);
            let first = if running.is_some() { next + 1 } else { next };
            let route = self.route(&job.bom_revision_id);
            if first == route.len() {
                continue;
            }
            let end = first
                .checked_sub(1)
                .map(|before| match &job.operations[before].status {
                    OperationStatus::Running(run) | OperationStatus::Done(run) => {
                        let step = &route[before];
                        let lag = step.move_s + step.wait_s + route[first].queue_s;
                        SchedTime(run.end_at.0.checked_add_unsigned(lag).unwrap())
                    }
                    OperationStatus::Waiting => unreachable!("operations run in order"),
                });
            orders.push(self.order(
                WorkRef::Job(*id),
                id.work_key(),
                &job.node,
                job.start_qty,
                end.filter(|at| *at > horizon.now()).map(relative),
                relative(job.due_at),
                &route[first..],
            ));
        }
        for (lot, key) in planned(plan, OrderType::Work, None) {
            let earliest = u64::try_from(self.options.max_days_early).ok().map(|days| {
                let start = self.plant.clock.start_date();
                let date = (lot.release_date - Days::new(days)).max(start);
                relative(self.plant.midnight(date))
            });
            orders.push(self.order(
                WorkRef::Planned(lot.id),
                key,
                &lot.node,
                lot.start_qty,
                earliest,
                relative(lot.due_at.unwrap()),
                self.route(lot.bom_revision_id.as_ref().unwrap()),
            ));
        }
        orders
    }

    #[expect(clippy::too_many_arguments, reason = "one argument for each field")]
    fn order(
        &self,
        work: WorkRef,
        durable_key: String,
        node: &PoolNodeKey,
        quantity: Decimal,
        earliest_start_at: Option<SchedTime>,
        due_at: SchedTime,
        route: &[SchedOperation],
    ) -> SchedOrder {
        let mut operations = route.to_vec();
        for step in &mut operations {
            step.remaining_qty = quantity;
        }
        SchedOrder {
            order_ref: work.order_ref(),
            durable_key,
            site_location_id: sched_key(&node.site_location_id),
            item_id: sched_key(&node.item_id),
            quantity,
            priority: 0,
            earliest_start_at,
            due_at,
            operations,
        }
    }

    fn sched_input(
        &self,
        world: &World,
        horizon: Horizon,
        plan: &NewPlan,
        rows: Vec<MaterialRow>,
    ) -> SchedulingSnapshot {
        let plant = self.plant;
        let relative = |at| horizon.relative(at).unwrap();
        let mut calendars = Vec::new();
        let mut resources = plant.schedule.resources.clone();
        for resource in &mut resources {
            let station = &world.stations()[&resource.id];
            let end = station.running.map(|(id, _)| {
                let (_, run) = progress(&world.jobs()[&id]);
                run.unwrap().end_at
            });
            let calendar = plant
                .schedule
                .calendars
                .iter()
                .find(|row| row.calendar_id == resource.calendar_id);
            let closed = end.max(station.down_until);
            let mut calendar = horizon.calendar(calendar.unwrap(), closed).unwrap();
            calendar.calendar_id = resource.id.clone();
            resource.calendar_id = resource.id.clone();
            calendars.push(calendar);
        }
        let source = |id: &ExtKey| {
            let sources = &plant.catalog.sources;
            sources.iter().find(|source| source.id == *id).unwrap()
        };
        let transfers: Vec<_> = planned(plan, OrderType::Transfer, Some(&plant.catalog))
            .into_iter()
            .map(|(lot, durable_key)| SchedTransfer {
                transfer_ref: transfer_ref(lot.id),
                durable_key,
                item_id: sched_key(&lot.node.item_id),
                quantity: lot.quantity,
                src_site_location_id: sched_key(
                    source(&lot.item_source_id)
                        .src_site_location_id
                        .as_ref()
                        .unwrap(),
                ),
                dst_site_location_id: sched_key(&lot.node.site_location_id),
                planned_dispatch_at: Some(relative(plant.midnight(lot.release_date))),
                transit_days: source(&lot.item_source_id).lead_time_days,
                due_at: relative(plant.midnight(lot.receipt_date)),
                material_status: MaterialStatus::NotRequired,
            })
            .collect();
        let days = |table| horizon.site_days(table).unwrap();
        let mut snapshot = SchedulingSnapshot {
            config: ScheduleConfig {
                capacity_mode: CapacityMode::Finite,
                direction: Direction::Forward,
                material_mode: MaterialConstraintMode::On,
                priority_policy: PriorityPolicy::DueDate,
                horizon_end_at: relative(horizon.end_at()),
            },
            calendars,
            site_day_tables: plant.schedule.site_day_tables.iter().map(days).collect(),
            load_buckets: Vec::new(),
            capabilities: Vec::new(),
            resources,
            resource_groups: Vec::new(),
            capability_windows: Vec::new(),
            setup_matrix: Vec::new(),
            initial_setup_families: BTreeMap::new(),
            orders: self.orders(world, horizon, plan),
            precedence_edges: Vec::new(),
            local_days: if transfers.is_empty() {
                Vec::new()
            } else {
                horizon.local_days(&plant.clock).unwrap()
            },
            transfers,
        };
        let started: BTreeSet<_> = world
            .jobs()
            .iter()
            .filter(|(_, job)| job.operations[0].status != OperationStatus::Waiting)
            .map(|(id, _)| WorkRef::Job(*id).order_ref())
            .collect();
        let context = MaterialContext {
            scope: self.options.scope,
            started: &started,
            ejected: &BTreeMap::new(),
        };
        let links = resolve(&mut snapshot, rows, &context);
        assert!(links.issues.is_empty(), "{:?}", links.issues);
        let nodes: BTreeMap<_, _> = plan.lots.iter().map(|lot| (lot.id, &lot.node)).collect();
        add_edges(&mut snapshot, links.edges, |supplier| {
            let node = match supplier {
                sched_core::NodeKey::Operation(key) => {
                    match WorkRef::from_order_ref(&key.order_ref).unwrap() {
                        WorkRef::Job(id) => &world.jobs()[&id].node,
                        WorkRef::Planned(id) => nodes[&id],
                    }
                }
                sched_core::NodeKey::Transfer(id) => {
                    let lot = |lot: &&sim_core::assign::PlannedLot| transfer_ref(lot.id) == *id;
                    &plan.lots.iter().find(lot).unwrap().node
                }
            };
            plant.lag(node)
        });
        snapshot
    }

    /// One row for each peg, with the exact times that the factory knows.
    fn material_rows(
        &self,
        world: &World,
        horizon: Horizon,
        result: &mrp_core::CompactPlanningResult<'_>,
        plan: &NewPlan,
    ) -> Vec<MaterialRow> {
        let plant = self.plant;
        let types: BTreeMap<_, _> = plan.lots.iter().map(|l| (l.id, l.order_type)).collect();
        let mut pegs = BTreeMap::<_, Vec<_>>::new();
        for peg in result.peggings() {
            pegs.entry(peg.requirement_id).or_default().push(peg);
        }
        let parents: BTreeSet<_> = result
            .requirements()
            .filter_map(|row| row.parent_requirement_id)
            .collect();
        let mut rows = Vec::new();
        for need in result.requirements() {
            if parents.contains(&need.id) {
                continue;
            }
            let consumer = match &*need.demand {
                DemandRef::PlannedWorkOrder(id) => {
                    let lot = plan.lots.iter().find(|lot| lot.id == *id).unwrap();
                    let route = self.route(lot.bom_revision_id.as_ref().unwrap());
                    let line = lot.lines.iter().find(|line| line.requirement == need.id);
                    let step = &route[line.unwrap().operation];
                    Consumer::Order(WorkRef::Planned(*id).order_ref(), Some(step.op_id.clone()))
                }
                DemandRef::WorkOrderOperationLine(key) => {
                    let (id, line) = JobId::from_line_key(key).unwrap();
                    let job = &world.jobs()[&id];
                    let step = &self.route(&job.bom_revision_id)[job.lines[line].operation];
                    Consumer::Order(WorkRef::Job(id).order_ref(), Some(step.op_id.clone()))
                }
                DemandRef::PlannedTransferOrder(id) => Consumer::Transfer(transfer_ref(*id)),
                _ => continue,
            };
            let mut row = MaterialRow {
                consumer,
                line: String::new(),
                part: None,
                growth: None,
                lot: None,
                lot_operation: None,
                has_unassigned: Some(false),
                supply: Supply::External,
                uncertain: false,
                ready_at: None,
            };
            let pegs = pegs.remove(&need.id).unwrap_or_default();
            let pegged: Decimal = pegs.iter().map(|peg| peg.pegged_qty).sum();
            row.has_unassigned = Some(need.required_qty > pegged);
            if pegs.is_empty() {
                rows.push(row);
                continue;
            }
            for peg in pegs {
                let mut row = row.clone();
                row.uncertain = peg.supply_uncertain;
                let at_cutoff = peg.effective_avail_date.map(|date| {
                    let site = &need.node.site_location_id;
                    plant.clock.cutoff(site, date).unwrap()
                });
                let mut exact = at_cutoff;
                match PegSupply::from_ref(&peg.supply).unwrap() {
                    PegSupply::Stock => row.supply = Supply::Inventory,
                    PegSupply::Order(key) => {
                        if let Some(lot) = world.processing().get(&key) {
                            exact = Some(lot.usable_at);
                        } else {
                            match key {
                                SupplyKey::Planned(id) => match types[&id] {
                                    OrderType::Purchase => {}
                                    OrderType::Work => {
                                        let order = WorkRef::Planned(id).order_ref();
                                        row.supply = Supply::Order(order);
                                    }
                                    OrderType::Transfer => {
                                        row.supply = Supply::Transfer(transfer_ref(id));
                                    }
                                },
                                SupplyKey::Purchase(_) => {}
                                SupplyKey::Job(id) => {
                                    let job = &world.jobs()[&id];
                                    let (next, running) = progress(job);
                                    if next + 1 == job.operations.len()
                                        && let Some(run) = running
                                    {
                                        let end = run.end_at;
                                        exact = Some(plant.usable_after(&job.node, end));
                                    } else {
                                        row.supply = Supply::Order(WorkRef::Job(id).order_ref());
                                    }
                                }
                                SupplyKey::Transfer(id) => {
                                    let transfer = &world.transfers()[&id];
                                    let arrival = transfer.promised_arrival_at;
                                    exact = Some(plant.usable_after(&transfer.node, arrival));
                                }
                            }
                        }
                    }
                }
                row.ready_at = exact.map(|at| horizon.relative(at).unwrap());
                rows.push(row);
            }
        }
        rows
    }
}

fn transfer_ref(id: PlannedOrderId) -> TransferRef {
    match WorkRef::Planned(id).order_ref() {
        OrderRef::PlannedOrder(key) => TransferRef::PlannedOrder(key),
        other => unreachable!("{other:?} is not planned"),
    }
}

/// Planned orders of one type with their keys, in the order of the plan.
fn planned<'p>(
    plan: &'p NewPlan,
    order_type: OrderType,
    origins: Option<&PlanningSnapshot>,
) -> Vec<(&'p sim_core::assign::PlannedLot, String)> {
    let mut lots: Vec<_> = plan
        .lots
        .iter()
        .filter(|lot| lot.order_type == order_type)
        .collect();
    lots.sort_by_key(|lot| lot.id);
    let keys = lots.iter().map(|lot| {
        let origin = origins.and_then(|catalog| {
            let source = catalog.sources.iter().find(|s| s.id == lot.item_source_id);
            source.unwrap().src_site_location_id.as_ref()
        });
        let key = planned_key(&PlannedKey {
            firm: false,
            item: &lot.node.item_id.0,
            origin: origin.map(|site| site.0.as_str()),
            site: &lot.node.site_location_id.0,
            pool: &lot.node.demand_pool_id.0,
            release_date: &lot.release_date.to_string(),
            receipt_date: &lot.receipt_date.to_string(),
            quantity: &quantity_text(lot.quantity),
        });
        (lot.id, key)
    });
    let keys = number_duplicates(keys);
    lots.into_iter().zip(keys).collect()
}

impl Planner for SmallPlanner<'_> {
    fn plan(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<(NewPlan, Schedule), SimError> {
        let plant = self.plant;
        let input = self.mrp_input(date, world);
        let result = plan_compact(&input)?;
        let plan = read_plan(&result, world, &plant.routes, |order| {
            Ok(plant.midnight(order.receipt_date))
        })?;
        let horizon = Horizon::new(now, 30 * 86_400)?;
        let rows = self.material_rows(world, horizon, &result, &plan);
        let sched_input = self.sched_input(world, horizon, &plan, rows);
        let answer = schedule(&sched_input)?;
        verify_schedule(&sched_input, &answer)?;
        let schedule = Schedule::read(
            &sched_input,
            &answer,
            horizon,
            &plan,
            world,
            &plant.schedule.operations,
        )?;
        drop(result);
        self.plans.push(Planned {
            at: now,
            input,
            sched_input,
            plan: plan.clone(),
            schedule: schedule.clone(),
        });
        Ok((plan, schedule))
    }

    fn part_use(&self, job: &Job, line: &JobLine) -> Result<(Decimal, Decimal), SimError> {
        // The plants of the tests have no phantoms, so the path has one line.
        let boms = &self.plant.catalog.boms;
        let bom = boms.iter().find(|bom| bom.id == job.bom_revision_id);
        let part = bom.unwrap().components.iter();
        let part = part
            .filter(|part| part.component_item_id == line.node.item_id)
            .find(|part| {
                *self.plant.routes.lines[&part.bom_operation_line_id].durable_key == *line.path[0]
            });
        Ok((part.unwrap().quantity_per_unit, Decimal::ONE))
    }
}

/// One finished run with its plans and events.
pub struct Run {
    pub world: World,
    pub plans: Vec<Planned>,
    pub log: Log,
}

impl Run {
    /// Start and end of each operation of the jobs of one item.
    pub fn work(&self, node: &PoolNodeKey) -> Vec<(usize, SchedTime, SchedTime)> {
        let of_node = |row: &&Started| row.node == *node;
        let rows = self.log.started.iter().filter(of_node);
        rows.map(|row| (row.operation, row.at, row.ended_at.unwrap_or(row.end_at)))
            .collect()
    }

    pub fn shipped(&self, sale: usize) -> Option<SchedTime> {
        self.world.sales()[sale].shipped_at
    }

    /// Plan of a day, if there is a plan on each day.
    pub fn plan_of(&self, day: usize) -> &Planned {
        &self.plans[day]
    }
}

/// One start of an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub at: SchedTime,
    pub job: JobId,
    pub lot: Option<PlannedOrderId>,
    pub node: PoolNodeKey,
    pub operation: usize,
    pub run: OperationRun,
    /// End known at the start.
    pub end_at: SchedTime,
    /// Real end.
    pub ended_at: Option<SchedTime>,
}

/// Nodes and units.
pub type Parts = Vec<(PoolNodeKey, Decimal)>;

/// Keeps every event with its time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Log {
    now: Option<SchedTime>,
    lots: BTreeMap<JobId, (SchedTime, PlannedOrderId)>,
    pub plans: Vec<SchedTime>,
    pub started: Vec<Started>,
    pub dispatched: Vec<(SchedTime, PlannedOrderId, TransferId, Trip)>,
    /// Time, order, usable time, node and units of each receipt.
    pub arrived: Vec<(SchedTime, SupplyKey, SchedTime, PoolNodeKey, Decimal)>,
    /// Units that left their site.
    pub sent: Parts,
    pub placed: Vec<(SchedTime, PurchaseId)>,
    pub created: Vec<(SchedTime, JobId)>,
    pub taken: Vec<(SchedTime, JobId, Parts)>,
    pub finished: Vec<(SchedTime, JobId, Job, Decimal)>,
    pub stops: Vec<(sched_core::ExtKey, SchedTime, SchedTime)>,
}

impl Log {
    fn now(&self) -> SchedTime {
        self.now.unwrap()
    }

    /// End of the run.
    pub fn last_time(&self) -> SchedTime {
        self.now()
    }
}

impl Observer for Log {
    fn advance(&mut self, now: SchedTime) -> Result<(), SimError> {
        assert!(self.now < Some(now), "the time runs back to {now:?}");
        self.now = Some(now);
        Ok(())
    }

    fn planned(&mut self, _: &World) {
        self.plans.push(self.now());
    }

    fn place_purchase(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
    ) -> Result<PurchaseId, SimError> {
        let id = NoObserver.place_purchase(world, lot)?;
        self.placed.push((self.now(), id));
        Ok(id)
    }

    fn receive_purchase(
        &mut self,
        world: &mut World,
        id: PurchaseId,
        usable_at: SchedTime,
    ) -> Result<Purchase, SimError> {
        let row = NoObserver.receive_purchase(world, id, usable_at)?;
        let node = PoolNodeKey::clone(&row.node);
        let key = SupplyKey::Purchase(id);
        self.arrived
            .push((self.now(), key, usable_at, node, row.quantity));
        Ok(row)
    }

    fn dispatch(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
        trip: Trip,
    ) -> Result<TransferId, SimError> {
        let id = NoObserver.dispatch(world, lot, trip)?;
        let row = &world.transfers()[&id];
        let origin = PoolNodeKey {
            site_location_id: row.origin_site_location_id.clone(),
            ..PoolNodeKey::clone(&row.node)
        };
        self.sent.push((origin, row.quantity));
        self.dispatched.push((self.now(), lot, id, trip));
        Ok(id)
    }

    fn receive_transfer(
        &mut self,
        world: &mut World,
        id: TransferId,
        usable_at: SchedTime,
    ) -> Result<Transfer, SimError> {
        let row = NoObserver.receive_transfer(world, id, usable_at)?;
        let node = PoolNodeKey::clone(&row.node);
        let key = SupplyKey::Transfer(id);
        self.arrived
            .push((self.now(), key, usable_at, node, row.quantity));
        Ok(row)
    }

    fn release(&mut self, world: &mut World, supply: SupplyKey) -> Result<ProcessingLot, SimError> {
        assert_eq!(world.processing()[&supply].usable_at, self.now());
        NoObserver.release(world, supply)
    }

    fn create_job(&mut self, world: &mut World, lot: PlannedOrderId) -> Result<JobId, SimError> {
        let id = NoObserver.create_job(world, lot)?;
        let plan = *self.plans.last().unwrap();
        self.lots.insert(id, (plan, lot));
        self.created.push((self.now(), id));
        Ok(id)
    }

    fn take_parts(
        &mut self,
        world: &mut World,
        job: JobId,
        operation: usize,
        scope: MaterialScope,
    ) -> Result<Vec<usize>, SimError> {
        let lines = NoObserver.take_parts(world, job, operation, scope)?;
        let of = |index: &usize| {
            let line = &world.jobs()[&job].lines[*index];
            (PoolNodeKey::clone(&line.node), line.needed)
        };
        let parts = lines.iter().map(of).collect();
        self.taken.push((self.now(), job, parts));
        Ok(lines)
    }

    fn start_operation(
        &mut self,
        world: &mut World,
        job: JobId,
        operation: usize,
        run: OperationRun,
    ) -> Result<(), SimError> {
        let plan = self.plans.last().copied();
        let lot = self.lots.get(&job).filter(|(at, _)| Some(*at) == plan);
        self.started.push(Started {
            at: self.now(),
            job,
            lot: lot.map(|(_, lot)| *lot),
            node: PoolNodeKey::clone(&world.jobs()[&job].node),
            operation,
            end_at: run.end_at,
            run: run.clone(),
            ended_at: None,
        });
        NoObserver.start_operation(world, job, operation, run)
    }

    fn end_operation(
        &mut self,
        world: &mut World,
        job: JobId,
        operation: usize,
    ) -> Result<(), SimError> {
        let now = self.now();
        let OperationStatus::Running(run) = &world.jobs()[&job].operations[operation].status else {
            unreachable!("operation {operation} of {job:?} runs")
        };
        assert_eq!(run.end_at, now);
        let same = |row: &&mut Started| (row.job, row.operation) == (job, operation);
        let row = self.started.iter_mut().find(same).unwrap();
        row.ended_at = Some(now);
        row.run = run.clone();
        NoObserver.end_operation(world, job, operation)
    }

    fn finish_job(
        &mut self,
        world: &mut World,
        job: JobId,
        good: Decimal,
        usable_at: SchedTime,
    ) -> Result<Job, SimError> {
        let done = NoObserver.finish_job(world, job, good, usable_at)?;
        self.finished.push((self.now(), job, done.clone(), good));
        Ok(done)
    }

    fn ship(
        &mut self,
        world: &mut World,
        sale: SaleId,
        at: SchedTime,
    ) -> Result<Decimal, SimError> {
        assert_eq!(at, self.now());
        NoObserver.ship(world, sale, at)
    }

    fn stop_station(
        &mut self,
        world: &mut World,
        station: &sched_core::ExtKey,
        until: SchedTime,
    ) -> Result<(), SimError> {
        self.stops.push((station.clone(), self.now(), until));
        NoObserver.stop_station(world, station, until)
    }
}
