//! A small plant with the planner of a simulation, for tests of the main loop.

#![expect(dead_code, reason = "each test file uses another part of the plant")]
#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use chrono::NaiveDate;
use cost_core::{CostInput, Rate, RawOperation, standard_costs};
use mrp_core::fixture::SnapshotBuilder;
use mrp_core::{
    DemandOccurrence, ExtKey, NodeKey, PlannedOrderId, PlanningSnapshot, PoolNodeKey, SourceType,
};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sched_core::{
    LocalDay, PreExpandedCalendar, Resource, ResourceSelector, ResourceType, RunDuration,
    SchedOperation, SchedTime, SchedulingSnapshot, SiteDayTable, SiteWorkingDay, StaticSchedule,
    TimeInterval, Trip,
};
use sim_core::SimError;
use sim_core::assign::{NewPlan, RouteLine, Routes};
use sim_core::basis::{CostBasis, Period, StationCalendar};
use sim_core::calendar::{ClockDay, SimClock};
use sim_core::charts::SalesLineOwner;
use sim_core::demand::AverageDemand;
use sim_core::engine::{
    Ended, Factory, Names, NoObserver, Observer, PartUse, Planner, RandomEvents, TrialPlan,
    simulate,
};
use sim_core::fixture::{DAY_S, date};
use sim_core::ids::{JobId, PurchaseId, SaleId, SupplyKey, TransferId};
use sim_core::input::{Case, CaseStart, ConditionStart, FactoryData, PlanningInputs, StartData};
use sim_core::item_settings::{ItemContext, made_items};
use sim_core::late_days::LateLine;
use sim_core::planner::{PlanWatch, PolicyPlanner, Stage};
use sim_core::release::ReleaseRule;
use sim_core::settings::{Policy, ReleasedWorkDates, RunSettings};
use sim_core::stations::Schedule;
use sim_core::waits::Waits;
use sim_core::world::{
    Job, Opening, OperationRun, OperationStatus, ProcessingLot, Purchase, Transfer, World,
};

pub mod changed;
pub mod losses;
pub mod random_plant;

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
        // The closed days are exceptions of the normal week.
        let daily: i64 = shifts.iter().map(|(from, to)| to - from).sum();
        self.schedule.calendars.push(PreExpandedCalendar {
            calendar_id: key.clone(),
            intervals,
            weekly_open_s: u32::try_from(7 * daily).unwrap(),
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
        for (index, (part, quantity, operation)) in parts.iter().enumerate() {
            let line = self.catalog.component(&revision, part, *quantity);
            // A route can have several lines with one part.
            let before = parts[..index].iter().filter(|row| row.0 == *part).count();
            let again = if before > 0 {
                format!("/{before}")
            } else {
                String::new()
            };
            let row = RouteLine {
                bom_revision_id: revision.clone(),
                operation: *operation,
                durable_key: format!("{}/{}{again}", revision.0, part.item_id.0).into(),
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
        for line in catalog.boms.iter_mut().flat_map(|bom| &mut bom.components) {
            line.operation_index = self.lines[&line.bom_operation_line_id].operation;
        }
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
    pub supply_links: sched_core::shared::SupplyLinks,
    pub days: u32,
    pub replan_days: u32,
    /// Absent means only a schedule with each plan.
    pub schedule_days: Option<u32>,
    pub release_days: u32,
    pub work_dates: ReleasedWorkDates,
    pub scope: MaterialScope,
    pub max_days_early: i32,
    pub events: Option<&'a RandomEvents>,
    pub short_production: bool,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Self {
            supply_links: Default::default(),
            days: 10,
            replan_days: 1,
            schedule_days: None,
            release_days: 0,
            work_dates: ReleasedWorkDates::Planned,
            scope: MaterialScope::Operation,
            max_days_early: 0,
            events: None,
            short_production: false,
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

    /// Gives an item whole units at every site.
    pub fn make_whole(&mut self, item: &ExtKey) {
        let policies = self.catalog.policies.iter_mut();
        for row in policies.filter(|row| row.item_id == *item) {
            row.whole_units = true;
        }
        let sources = self.catalog.sources.iter_mut();
        for row in sources.filter(|row| row.item_id == *item) {
            row.whole_units = true;
        }
    }

    pub fn whole_items(&self) -> BTreeSet<ExtKey> {
        self.catalog.whole_items().into_iter().cloned().collect()
    }

    /// Items that a site makes, by the rule of the start data.
    pub fn made_items(&self) -> BTreeSet<NodeKey> {
        let input = self.with_operations(self.prices());
        let costs = standard_costs(&self.catalog, &input).unwrap();
        made_items(&self.catalog, &costs).unwrap()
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
        let ended = self.run_to_end(options, planner, observer);
        ended.map(|ended| ended.world)
    }

    /// Runs the plant with any planner and keeps what each order waited for.
    pub fn run_to_end(
        &self,
        options: &Options<'_>,
        planner: &mut impl Planner,
        observer: &mut impl Observer,
    ) -> Result<Ended, SimError> {
        let step = usize::try_from(options.replan_days).unwrap();
        let replan_dates: Vec<_> = (0..options.days).step_by(step).map(date).collect();
        // The schedules count again from each plan.
        let schedule_days = options.schedule_days.unwrap_or(options.replan_days);
        let schedule_dates = (0..options.days)
            .filter(|day| (day % options.replan_days).is_multiple_of(schedule_days))
            .map(date);
        let schedule_dates: Vec<_> = schedule_dates.collect();
        let release = ReleaseRule::new(&policy_of(options), &self.catalog);
        let (whole_items, made_items) = (self.whole_items(), self.made_items());
        simulate(
            &Factory {
                clock: &self.clock,
                schedule: &self.schedule,
                processing_days: &self.processing_days,
                names: &self.names,
                whole_items: &whole_items,
                made_items: &made_items,
            },
            &TrialPlan {
                scope: options.scope,
                release: &release,
                replan_dates: &replan_dates,
                schedule_dates: &schedule_dates,
                counted_from: date(0),
                end_date: date(options.days),
                last_date: date(options.days),
                events: options.events,
                short_production: options.short_production,
            },
            self.world(),
            planner,
            observer,
        )
    }

    /// Returns the inputs of the planner for these options.
    pub fn prepare(&self, options: &Options<'_>) -> Prepared {
        let mut snapshot = self.catalog.clone();
        let sales = self.opening.sales.iter().map(|row| DemandOccurrence {
            durable_key: row.durable_key.clone(),
            demand: row.demand.clone(),
            node: row.node.clone(),
            need_date: row.need_date,
            quantity: row.quantity,
            fulfilled_qty: row.fulfilled_qty,
            priority: row.priority,
            enables_supply: None,
            parent: None,
            bom_operation_line_id: None,
        });
        let days = options.days;
        let horizons = (0..days).map(|day| (date(day), date(day + CALC_DAYS)));
        Prepared {
            inputs: PlanningInputs {
                sales: sales.collect(),
                forecasts: std::mem::take(&mut snapshot.demands),
                snapshot,
                undated: BTreeSet::new(),
                later_horizons: false,
                vendor_calendars: BTreeMap::new(),
                opening: self.opening.clone(),
                open_orders: Vec::new(),
            },
            horizons: horizons.collect(),
            factory: FactoryData {
                component_yields: self
                    .catalog
                    .boms
                    .iter()
                    .flat_map(|b| &b.components)
                    .map(|l| (l.bom_operation_line_id.clone(), l.component_yield_pct))
                    .collect(),
                operation_yields: self
                    .catalog
                    .sources
                    .iter()
                    .map(|s| (s.id.clone(), s.operation_yields.clone()))
                    .collect(),
                clock: self.clock.clone(),
                schedule: self.schedule.clone(),
                routes: self.routes.clone(),
                processing_days: self.processing_days.clone(),
                names: self.names.clone(),
                pools: BTreeMap::from([(ExtKey("common".into()), "COMMON".into())]),
                whole_items: self.whole_items(),
                made_items: self.made_items(),
            },
            policy: policy_of(options),
            known_days: None,
        }
    }

    /// Runs the plant with the planner of a simulation and keeps all plans and events.
    pub fn run(&self, options: &Options<'_>) -> Run {
        self.run_prepared(&self.prepare(options), options)
    }

    /// Runs the plant with changed inputs of the planner.
    pub fn run_prepared(&self, prepared: &Prepared, options: &Options<'_>) -> Run {
        let inputs = Inputs::default();
        let mut planner = Keeper {
            planner: prepared.planner(&inputs),
            inputs: &inputs,
            plans: Vec::new(),
            schedules: Vec::new(),
        };
        let mut log = Log {
            whole_items: self.whole_items(),
            ..Log::default()
        };
        let ended = self.run_to_end(options, &mut planner, &mut log).unwrap();
        let world = ended.world;
        world.check();
        let Keeper {
            plans, schedules, ..
        } = planner;
        Run {
            waits: ended.waits,
            late_lines: ended.late_lines,
            world,
            plans,
            schedules,
            log,
        }
    }
}

impl Plant {
    /// Invented costs for every source, operation and station.
    pub fn costs(&self, settings: &RunSettings) -> CostBasis {
        self.costs_from(settings, self.prices())
    }

    /// Invented costs with these prices of the purchase sources.
    pub fn costs_with_prices(
        &self,
        settings: &RunSettings,
        source_costs: BTreeMap<ExtKey, Decimal>,
    ) -> CostBasis {
        let input = CostInput {
            source_costs,
            ..self.prices()
        };
        self.costs_from(settings, input)
    }

    /// Invented prices, rates and standard lots.
    fn prices(&self) -> CostInput {
        let mut input = CostInput::default();
        for policy in &self.catalog.policies {
            input.unit_costs.insert(policy.item_id.clone(), units(3));
        }
        let rate = Rate {
            labor: Some(units(30)),
            overhead: Some(Decimal::new(475, 1)),
        };
        for calendar in &self.schedule.calendars {
            let work_center_id = ExtKey(calendar.calendar_id.0.clone());
            input.rates.insert(work_center_id, rate);
        }
        let makes = self.catalog.sources.iter();
        for source in makes.filter(|s| s.source_type == SourceType::Make) {
            input.standard_lots.insert(source.id.clone(), units(7));
        }
        input
    }

    /// Costs from these prices, rates and standard lots. Each station is a work center.
    pub fn costs_from(&self, settings: &RunSettings, input: CostInput) -> CostBasis {
        let calendars = self.schedule.calendars.iter();
        let stations: Vec<_> = calendars
            .map(|calendar| StationCalendar {
                station: calendar.calendar_id.clone(),
                work_center_id: ExtKey(calendar.calendar_id.0.clone()),
                open: calendar.intervals.clone(),
            })
            .collect();
        let input = self.with_operations(input);
        let costs = standard_costs(&self.catalog, &input).unwrap();
        let period = Period::new(&self.clock, settings).unwrap();
        CostBasis::new(&self.catalog, &input.unit_costs, &costs, &stations, period).unwrap()
    }

    /// Adds the operations of every route to the inputs of the costs.
    fn with_operations(&self, mut input: CostInput) -> CostInput {
        for (revision, route) in &self.schedule.operations {
            let rows = route.iter().map(|step| RawOperation {
                id: ExtKey(format!("{} {}", revision.0, step.line_number)),
                number: step.line_number.to_string(),
                work_center_id: match &step.requirements[0].selector {
                    ResourceSelector::Specific(id) => ExtKey(id.0.clone()),
                    ResourceSelector::Group { .. } => {
                        ExtKey(self.schedule.calendars[0].calendar_id.0.clone())
                    }
                },
                setup_s: Some(step.base_setup_s.into()),
                run_rate: Some(match step.run_duration {
                    RunDuration::RatePerHour(rate) | RunDuration::ConvertedRate { rate, .. } => {
                        rate
                    }
                    RunDuration::FixedSeconds(_) => units(1_000),
                }),
            });
            input
                .operations
                .insert(ExtKey(revision.0.clone()), rows.collect());
        }
        input
    }

    /// Start data of a complete run in which every case has the same inputs.
    pub fn start(&self, mut settings: RunSettings, basis: CostBasis) -> StartData {
        for policy in &mut settings.policies {
            policy.display_horizon_days = DISPLAY_DAYS;
        }
        let days = u32::try_from(settings.simulated_days()).unwrap() + settings.max_extra_days;
        let mut prepared = self.prepare(&Options {
            days,
            ..Options::default()
        });
        let resources = self.schedule.resources.iter();
        prepared.inputs.opening.stations = resources.map(|row| row.id.clone()).collect();
        let owners = self.opening.sales.iter().map(|sale| {
            let owner = SalesLineOwner {
                sales_order_id: ExtKey(format!("order of {}", sale.line.0)),
                customer_id: ExtKey("customer".into()),
                numbers: None,
            };
            (sale.line.clone(), owner)
        });
        let owners = owners.collect();
        let factory = Arc::new(prepared.factory);
        let horizons = Arc::new(prepared.horizons);
        let conditions = 0..settings.conditions.len();
        let cases = (0..settings.policies.len())
            .flat_map(|policy| conditions.clone().map(move |c| (policy, c)))
            .map(|(policy, condition)| CaseStart {
                case: Case { policy, condition },
                base: 0,
                horizons: horizons.clone(),
                item_changes: Vec::new(),
                fault: None,
                longer: None,
            });
        StartData {
            owners,
            cases: cases.collect(),
            bases: vec![Arc::new(prepared.inputs)],
            conditions: conditions
                .map(|_| ConditionStart {
                    factory: factory.clone(),
                    demand: AverageDemand::default(),
                })
                .collect(),
            settings,
            basis,
            context: ItemContext::default(),
            vendors: Arc::default(),
            warnings: Vec::new(),
        }
    }
}

fn policy_of(options: &Options<'_>) -> Policy {
    Policy {
        display_horizon_days: DISPLAY_DAYS,
        replan_days: options.replan_days,
        schedule_days: options.schedule_days,
        release_days: Some(options.release_days),
        released_work_dates: Some(options.work_dates),
        supply_links: options.supply_links,
        material_scope: options.scope,
        max_days_early: options.max_days_early,
        ..Policy::new("base")
    }
}

/// Calendar days of each plan and of its calculation horizon.
const DISPLAY_DAYS: u32 = 30;
const CALC_DAYS: u32 = 40;

/// What one policy needs for its planner.
pub struct Prepared {
    pub factory: FactoryData,
    pub inputs: PlanningInputs,
    pub horizons: BTreeMap<NaiveDate, NaiveDate>,
    pub policy: Policy,
    /// Days before its need date on which a plan sees a sale.
    pub known_days: Option<u32>,
}

impl Prepared {
    pub fn planner<W: PlanWatch>(&self, watch: W) -> PolicyPlanner<'_, W> {
        let Self {
            factory,
            inputs,
            horizons,
            policy,
            known_days,
        } = self;
        PolicyPlanner::new(factory, inputs, horizons, *known_days, policy, watch).unwrap()
    }
}

/// Keeps the inputs of the last plan.
#[derive(Default)]
struct Inputs {
    mrp: RefCell<Option<PlanningSnapshot>>,
    schedule: RefCell<Option<SchedulingSnapshot>>,
}

impl PlanWatch for &Inputs {
    fn stage(&self, _: NaiveDate, stage: Stage<'_>) {
        match stage {
            Stage::Mrp(input) => *self.mrp.borrow_mut() = Some(input.clone()),
            Stage::Schedule(input) => *self.schedule.borrow_mut() = Some(input.clone()),
            _ => {}
        }
    }
}

/// The planner of a simulation that keeps every plan.
struct Keeper<'a> {
    planner: PolicyPlanner<'a, &'a Inputs>,
    inputs: &'a Inputs,
    plans: Vec<Planned>,
    schedules: Vec<Scheduled>,
}

impl Planner for Keeper<'_> {
    fn plan(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<NewPlan, SimError> {
        let plan = self.planner.plan(date, now, world)?;
        self.plans.push(Planned {
            at: now,
            input: self.inputs.mrp.take().unwrap(),
            fixed_jobs: world
                .jobs()
                .iter()
                .map(|(id, job)| (id.durable_key(), (job.release_date, job.receipt_date)))
                .collect(),
            sched_input: None,
            plan: plan.clone(),
        });
        Ok(plan)
    }

    fn schedule(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<Schedule, SimError> {
        let schedule = self.planner.schedule(date, now, world)?;
        let input = self.inputs.schedule.take();
        let plan = self.plans.last_mut().unwrap();
        self.schedules.push(Scheduled {
            at: now,
            plan_at: plan.at,
            schedule: schedule.clone(),
        });
        if plan.at == now {
            plan.sched_input = input;
        }
        Ok(schedule)
    }

    fn knows_sale(&self, sale: &sim_core::world::OpenSale, date: NaiveDate) -> bool {
        self.planner.knows_sale(sale, date)
    }

    fn operation_yield(&self, source: &ExtKey, operation: usize) -> Decimal {
        self.planner.operation_yield(source, operation)
    }

    fn part_use(&self, source: &ExtKey, path: &[Arc<str>]) -> Result<PartUse, SimError> {
        self.planner.part_use(source, path)
    }
}

/// One plan with its MRP input.
pub struct Planned {
    pub at: SchedTime,
    pub input: PlanningSnapshot,
    pub fixed_jobs: BTreeMap<String, (NaiveDate, NaiveDate)>,
    sched_input: Option<SchedulingSnapshot>,
    pub plan: NewPlan,
}

/// One schedule, with a plan or alone.
pub struct Scheduled {
    pub at: SchedTime,
    /// Time of the plan whose lots it has.
    pub plan_at: SchedTime,
    pub schedule: Schedule,
}

impl Planned {
    /// The input of the schedule that follows the plan at once.
    pub fn sched_input(&self) -> &SchedulingSnapshot {
        self.sched_input.as_ref().unwrap()
    }

    /// Units of an item in the new orders of this plan.
    pub fn ordered(&self, node: &PoolNodeKey) -> Decimal {
        let lots = self.plan.lots.iter().filter(|lot| *lot.node == *node);
        lots.map(|lot| lot.quantity).sum()
    }
}

/// One finished run with its plans and events.
pub struct Run {
    pub world: World,
    pub waits: Waits,
    pub late_lines: Vec<LateLine>,
    pub plans: Vec<Planned>,
    pub schedules: Vec<Scheduled>,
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
    /// Time of the plan and lot of each job.
    pub lots: BTreeMap<JobId, (SchedTime, PlannedOrderId)>,
    pub plans: Vec<SchedTime>,
    pub started: Vec<Started>,
    pub ordered: Vec<(SchedTime, TransferId)>,
    pub dispatched: Vec<(SchedTime, TransferId, Trip)>,
    /// Time, order, usable time, node and units of each receipt.
    pub arrived: Vec<(SchedTime, SupplyKey, SchedTime, PoolNodeKey, Decimal)>,
    /// Units that left their site.
    pub sent: Parts,
    pub placed: Vec<(SchedTime, PurchaseId)>,
    pub created: Vec<(SchedTime, JobId)>,
    pub taken: Vec<(SchedTime, JobId, Parts)>,
    pub finished: Vec<(SchedTime, JobId, Job, Decimal)>,
    /// Time, job and lost units.
    pub scrapped: Vec<(SchedTime, JobId, Decimal)>,
    /// Time and order of each first loss of good units.
    pub reduced: Vec<(SchedTime, SupplyKey)>,
    pub stops: Vec<(sched_core::ExtKey, SchedTime, SchedTime)>,
    /// Items that must never have a part of a unit.
    pub whole_items: BTreeSet<ExtKey>,
}

/// Checks that these items have only whole units everywhere in the factory.
fn check_whole(world: &World, items: &BTreeSet<ExtKey>) {
    let mut rows: Vec<(&str, &PoolNodeKey, Decimal)> = Vec::new();
    for (node, balance) in world.stock().iter() {
        rows.push(("stock", node, balance.usable()));
        rows.push(("stock in processing", node, balance.processing()));
    }
    let lots = world.processing().values();
    rows.extend(lots.map(|lot| ("processing", &*lot.node, lot.quantity)));
    for lot in world.lots().values() {
        rows.push(("started units of a lot", &lot.node, lot.start_qty));
        rows.push(("lot", &lot.node, lot.quantity));
        let lines = lot.lines.iter();
        rows.extend(lines.map(|line| ("part of a lot", &*line.node, line.quantity)));
    }
    let purchases = world.purchases().values();
    rows.extend(purchases.map(|row| ("purchase", &*row.node, row.quantity)));
    let ordered = world.ordered().values();
    rows.extend(ordered.map(|row| ("ordered transfer", &*row.node, row.quantity)));
    let transfers = world.transfers().values();
    rows.extend(transfers.map(|row| ("transfer", &*row.node, row.quantity)));
    for job in world.jobs().values() {
        rows.push(("started units of a job", &job.node, job.start_qty));
        rows.push(("job", &job.node, job.quantity));
        // Operation inputs may be fractional until the final receipt.
        if job
            .operations
            .iter()
            .all(|op| op.scrapped.fract().is_zero())
        {
            rows.push(("units in work", &job.node, job.units()));
        }
        for line in &job.lines {
            rows.push(("planned part of a job", &line.node, line.planned));
            rows.push(("part of a job", &line.node, line.needed));
        }
    }
    for (_, need) in world.assignments().needs() {
        rows.push(("need", need.node(), need.open()));
        rows.push(("reserved units", need.node(), need.reserved()));
    }
    for (what, node, units) in rows {
        let whole = units.fract().is_zero() || !items.contains(&node.item_id);
        assert!(whole, "{what} of {node:?}: {units}");
    }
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

    fn planned(&mut self, world: &World) {
        self.plans.push(self.now());
        check_whole(world, &self.whole_items);
    }

    fn check(&self, world: &World) -> Result<(), SimError> {
        check_whole(world, &self.whole_items);
        Ok(())
    }

    fn place_purchase(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
        issue_date: NaiveDate,
    ) -> Result<PurchaseId, SimError> {
        let id = NoObserver.place_purchase(world, lot, issue_date)?;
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

    fn order_transfer(
        &mut self,
        world: &mut World,
        lot: PlannedOrderId,
    ) -> Result<TransferId, SimError> {
        let id = NoObserver.order_transfer(world, lot)?;
        self.ordered.push((self.now(), id));
        Ok(id)
    }

    fn dispatch(&mut self, world: &mut World, id: TransferId, trip: Trip) -> Result<(), SimError> {
        NoObserver.dispatch(world, id, trip)?;
        let row = &world.transfers()[&id];
        let origin = PoolNodeKey {
            site_location_id: row.origin_site_location_id.clone(),
            ..PoolNodeKey::clone(&row.node)
        };
        self.sent.push((origin, row.quantity));
        self.dispatched.push((self.now(), id, trip));
        Ok(())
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
        self.started.push(Started {
            at: self.now(),
            job,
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

    fn scrapped(&mut self, world: &World, job: JobId, quantity: Decimal) -> Result<(), SimError> {
        let row = &world.jobs()[&job];
        assert!(quantity > Decimal::ZERO && quantity <= row.scrapped());
        self.scrapped.push((self.now(), job, quantity));
        Ok(())
    }

    fn reduced(&mut self, order: SupplyKey) {
        self.reduced.push((self.now(), order));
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
