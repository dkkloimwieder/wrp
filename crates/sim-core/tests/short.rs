//! Short production: released orders run without the units that were lost below them.
//!
//! The names of the tests have the numbers of the list in the design.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::NaiveDate;
use common::losses::{finished, losing, rate, taken};
use common::random_plant::{DAYS, all_events, plant, whole_plant, with_capacity};
use common::{HOUR, Options, Plant, PlantBuilder, Run, hour, step, units};
use mrp_core::{ExtKey, LotSizingRule, OrderType, PlannedOrderId, PlanningMethod, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::SchedTime;
use sim_core::SimError;
use sim_core::assign::{NeedRow, NewPlan, PegRow, UNKNOWN_SALE};
use sim_core::engine::{Loss, PartUse, Planner, RandomEvents};
use sim_core::fixture::changes::{Change, Field, Reason, release_changes};
use sim_core::fixture::follow::{Followed, follow_short, follow_with};
use sim_core::fixture::plant::{PlantInputs, case_c};
use sim_core::fixture::{date, lot, midnight, need, node, part, peg, purchase, run, sale};
use sim_core::ids::{JobId, NeedKey, PegSupply, SaleId, SupplyKey, WorkRef};
use sim_core::planner::NoWatch;
use sim_core::random::Trial;
use sim_core::settings::{Events, LateVariant, Range};
use sim_core::stations::Schedule;
use sim_core::world::{Job, LossEffects, Opening, PartNeeds, QueuedOperation, World};

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn fixed(percent: i64) -> Range {
    Range::normal(units(percent), units(percent))
}

// ---- Single losses in a factory without a planner ----

/// Units of each part for one unit of its product. All items have whole units.
struct Ratios(BTreeMap<String, Decimal>);

impl PartNeeds for Ratios {
    fn need(
        &self,
        _: &ExtKey,
        _: &[Arc<str>],
        part: &PoolNodeKey,
        units: Decimal,
    ) -> Result<Decimal, SimError> {
        let part = PartUse {
            numerator: self.0[&part.item_id.0],
            denominator: Decimal::ONE,
            variable: false,
            yield_factor: Decimal::ONE,
        };
        part.need(units, true)
    }

    fn is_whole(&self, _: &ExtKey) -> bool {
        true
    }
}

fn at(item: &str) -> PoolNodeKey {
    node(item, "site")
}

/// A motor job with one running operation, and jobs above it that wait for its motors.
struct Bench {
    world: World,
    motor: JobId,
    above: Vec<JobId>,
    ratios: Ratios,
}

impl Bench {
    /// Give the units of each job, the motors of one product and the free motors.
    fn new(started: i64, planned: i64, pumps: &[i64], each: &str, free: i64) -> Self {
        Self::with_jobs(started, planned, pumps, pumps.len(), each, free)
    }

    /// Only the first lots of pumps become jobs.
    fn with_jobs(
        started: i64,
        planned: i64,
        pumps: &[i64],
        jobs: usize,
        each: &str,
        free: i64,
    ) -> Self {
        let mut world = World::new(Opening {
            stock: vec![(at("motor"), units(free))],
            sales: vec![
                sale("1", &at("pump"), pumps.iter().sum::<i64>(), 9),
                // Only one test has a need for it.
                sale("2", &at("motor"), 3, 9),
            ],
            stations: vec![sched_core::ExtKey("M".into())],
            ..Opening::default()
        })
        .unwrap();
        let ratios = Ratios(BTreeMap::from([("motor".to_owned(), decimal(each))]));
        let mut plan = NewPlan::default();
        let mut motor = lot(1, OrderType::Work, &at("motor"), planned);
        motor.start_qty = units(started);
        motor.operations = 1;
        plan.lots.push(motor);
        let made = PegSupply::Order(SupplyKey::Planned(PlannedOrderId(1)));
        let sold = NeedKey::Sale(SaleId(0), 0);
        plan.needs
            .push(need(sold, 9, &at("pump"), pumps.iter().sum::<i64>()));
        for (number, pumps) in (2..).zip(pumps) {
            let mut pump = lot(number, OrderType::Work, &at("pump"), *pumps);
            let source = pump.item_source_id.clone();
            let motors = ratios
                .need(&source, &[], &at("motor"), units(*pumps))
                .unwrap();
            let line = part(&mut pump, number, 0, &at("motor"), motors);
            plan.pegs.push(peg(line.key, made, motors));
            let pumps_made = PegSupply::Order(SupplyKey::Planned(pump.id));
            plan.pegs.push(peg(sold, pumps_made, *pumps));
            plan.needs.push(line);
            plan.lots.push(pump);
        }
        world.apply_plan(plan).unwrap();
        let first = QueuedOperation {
            work: WorkRef::Planned(PlannedOrderId(1)),
            operation: 0,
            start_at: midnight(0),
            end_at: midnight(1),
        };
        let queues = BTreeMap::from([(sched_core::ExtKey("M".into()), vec![first])]);
        world.set_queues(queues, Vec::new());
        let motor = world.create_job(PlannedOrderId(1));
        let above = (2..).zip(&pumps[..jobs]);
        let above = above.map(|(number, _)| world.create_job(PlannedOrderId(number)));
        let above = above.collect();
        world.start_operation(motor, 0, run(Some("M"), midnight(0), midnight(1)));
        Self {
            world,
            motor,
            above,
            ratios,
        }
    }

    fn lose(&mut self, lost: i64, short: bool) -> LossEffects {
        let effects = self
            .world
            .scrap(self.motor, 0, units(lost), short, &self.ratios)
            .unwrap();
        self.world.check();
        effects
    }

    fn job(&self, index: usize) -> &Job {
        &self.world.jobs()[&self.above[index]]
    }
}

#[test]
fn row_16_free_stock_replaces_the_lost_units() {
    let mut bench = Bench::new(100, 100, &[100], "1", 2);
    let effects = bench.lose(2, true);
    assert_eq!(effects.reduced, [SupplyKey::Job(bench.motor)]);
    assert_eq!(bench.job(0).quantity, units(100));
    let motors = bench.world.stock().balance(&at("motor"));
    assert_eq!((motors.reserved(), motors.free()), (units(0), units(2)));
    assert!(bench.world.lost().is_empty());
    // One more unit is lost, and both free units already cover losses.
    bench.lose(1, true);
    assert_eq!(bench.job(0).quantity, units(99));
    // Without the rule, the job keeps its quantity and takes nothing.
    let mut bench = Bench::new(100, 100, &[100], "1", 2);
    bench.lose(5, false);
    assert_eq!(bench.job(0).quantity, units(100));
    let motors = bench.world.stock().balance(&at("motor"));
    assert_eq!((motors.reserved(), motors.free()), (units(0), units(2)));
}

#[test]
fn row_20_the_planned_loss_changes_no_order_above() {
    let mut bench = Bench::new(106, 100, &[100], "1", 0);
    assert_eq!(bench.lose(6, true).reduced, []);
    assert_eq!(bench.job(0).quantity, units(100));
    bench.lose(2, true);
    assert_eq!(bench.job(0).quantity, units(98));
    let motor = &bench.world.jobs()[&bench.motor];
    assert_eq!((motor.start_qty, motor.quantity), (units(106), units(98)));
}

#[test]
fn row_21_and_22a_the_units_follow_the_ratio_of_the_parts() {
    // Pumps, motors for one pump, lost motors, pumps left, motors that they need.
    for (pumps, each, lost, left, needed) in [
        (100, "2", 1, 99, 198),
        (3, "0.5", 1, 2, 1),
        (95, "0.1", 1, 90, 9),
        (101, "0.01", 1, 100, 1),
        (100, "1", 100, 0, 0),
    ] {
        let ratios = Ratios(BTreeMap::from([("motor".to_owned(), decimal(each))]));
        let motors = ratios.need(&ExtKey(String::new()), &[], &at("motor"), units(pumps));
        let motors = i64::try_from(motors.unwrap()).unwrap();
        let mut bench = Bench::new(motors, motors, &[pumps], each, 0);
        let effects = bench.lose(lost, true);
        if left == 0 {
            // No unit can run, so the order ends before its start.
            assert_eq!(effects.canceled, [SupplyKey::Job(bench.above[0])]);
            assert!(!bench.world.jobs().contains_key(&bench.above[0]));
        } else {
            let job = bench.job(0);
            assert_eq!((job.quantity, job.start_qty), (units(left), units(left)));
            assert_eq!(job.lines[0].needed, units(needed));
            assert_eq!(job.planned_start_qty, units(pumps));
        }
        // The sale misses the pumps until the next plan.
        let lost = bench.world.lost()[&at("pump")];
        assert_eq!(lost, units(pumps - left), "{pumps} with {each}");
    }
}

#[test]
fn row_26_a_transfer_that_leaves_as_its_parts_follows_their_ratio() {
    // Ten kits leave as 20 bolts. Three of the bolts are lost, so eight kits can go.
    let far = PoolNodeKey {
        site_location_id: ExtKey("far".into()),
        ..at("kit")
    };
    let mut world = World::new(Opening {
        sales: vec![sale("1", &far, 10, 9)],
        stations: vec![sched_core::ExtKey("M".into())],
        ..Opening::default()
    })
    .unwrap();
    let mut bolts = lot(1, OrderType::Work, &at("bolt"), 20);
    bolts.operations = 1;
    let trip = lot(2, OrderType::Transfer, &far, 10);
    let sold = NeedKey::Sale(SaleId(0), 0);
    let sent = NeedKey::PlannedTransfer(trip.id, 0);
    let order = |id| PegSupply::Order(SupplyKey::Planned(id));
    let plan = NewPlan {
        links: sched_core::shared::SupplyLinks::Fixed,
        needs: vec![need(sold, 2, &far, 10), need(sent, 1, &at("bolt"), 20)],
        pegs: vec![
            peg(sold, order(trip.id), 10),
            peg(sent, order(bolts.id), 20),
        ],
        lots: vec![bolts, trip],
    };
    world.apply_plan(plan).unwrap();
    let first = QueuedOperation {
        work: WorkRef::Planned(PlannedOrderId(1)),
        operation: 0,
        start_at: midnight(0),
        end_at: midnight(1),
    };
    let queues = BTreeMap::from([(sched_core::ExtKey("M".into()), vec![first])]);
    world.set_queues(queues, Vec::new());
    let bolts = world.create_job(PlannedOrderId(1));
    let trip = world.order_transfer(PlannedOrderId(2));
    world.start_operation(bolts, 0, run(Some("M"), midnight(0), midnight(1)));
    let ratios = Ratios(BTreeMap::new());
    let effects = world.scrap(bolts, 0, units(3), true, &ratios).unwrap();
    world.check();
    let reduced = [SupplyKey::Job(bolts), SupplyKey::Transfer(trip)];
    assert_eq!(effects.reduced, reduced);
    assert_eq!(world.ordered()[&trip].quantity, units(8));
    let goods = world
        .assignments()
        .need(NeedKey::Transfer(trip, 0))
        .unwrap();
    assert_eq!(goods.open(), units(16));
    assert_eq!(world.lost()[&far], units(2));
}

/// Two lines of one part need five units each, and five are free.
#[test]
fn row_25_two_lines_of_one_part_do_not_use_the_same_free_units() {
    let mut world = World::new(Opening {
        stock: vec![(at("bolt"), units(5))],
        ..Opening::default()
    })
    .unwrap();
    let mut pump = lot(1, OrderType::Work, &at("pump"), 5);
    let lines = [1, 2].map(|number| part(&mut pump, number, 0, &at("bolt"), 5));
    let plan = NewPlan {
        links: sched_core::shared::SupplyLinks::Fixed,
        lots: vec![pump],
        needs: lines.to_vec(),
        pegs: Vec::new(),
    };
    world.apply_plan(plan).unwrap();
    let job = world.create_job(PlannedOrderId(1));
    let covers = |first, second| {
        let parts = [(0, units(first)), (1, units(second))];
        world.covers(job, &parts).unwrap()
    };
    assert!(covers(5, 0) && covers(3, 2));
    assert!(!covers(5, 5) && !covers(3, 3));
}

#[test]
fn row_22_the_order_with_the_later_need_gets_smaller() {
    let mut bench = Bench::new(100, 100, &[60, 40], "1", 0);
    bench.lose(2, true);
    let quantities = [0, 1].map(|index| bench.job(index).quantity);
    assert_eq!(quantities, [units(60), units(38)]);
    // A larger loss reaches the first one too, and the second one ends.
    let effects = bench.lose(50, true);
    assert_eq!(effects.canceled, [SupplyKey::Job(bench.above[1])]);
    assert_eq!(bench.job(0).quantity, units(48));
}

/// A loss below a job of 60 pumps and a planned lot of 40, and the plan after it.
///
/// The lot gets 38 old motors and two new ones. A later lot gets 40 new ones.
fn lot_behind_a_loss(new_motors: u32) -> (Bench, NewPlan) {
    let mut bench = Bench::with_jobs(100, 100, &[60, 40], 1, "1", 0);
    bench.lose(2, true);
    assert_eq!(bench.world.lost()[&at("motor")], units(2));
    let sold = NeedKey::Sale(SaleId(0), 0);
    let job = bench.above[0];
    let motors = PegSupply::Order(SupplyKey::Job(bench.motor));
    let new = lot(4, OrderType::Work, &at("motor"), 42);
    let made = PegSupply::Order(SupplyKey::Planned(new.id));
    let mut lots = vec![new];
    let mut needs = vec![
        need(sold, 9, &at("pump"), 100),
        need(NeedKey::JobLine(job, 0), 1, &at("motor"), 60),
    ];
    let mut pegs = vec![
        peg(NeedKey::JobLine(job, 0), motors, 60),
        peg(sold, PegSupply::Order(SupplyKey::Job(job)), 60),
        peg(
            sold,
            PegSupply::Order(SupplyKey::Planned(PlannedOrderId(2))),
            40,
        ),
    ];
    for number in [2, 3] {
        let mut pump = lot(number, OrderType::Work, &at("pump"), 40);
        let line = part(&mut pump, number, 0, &at("motor"), 40);
        let old = if number == 2 { 38 } else { 0 };
        let mut late = peg(line.key, made, 40 - old);
        late.ready = Some(date(new_motors));
        pegs.push(late);
        if old > 0 {
            pegs.push(peg(line.key, motors, old));
        }
        needs.push(line);
        lots.push(pump);
    }
    (
        bench,
        NewPlan {
            links: sched_core::shared::SupplyLinks::Fixed,
            lots,
            needs,
            pegs,
        },
    )
}

#[test]
fn row_23e_new_goods_in_time_end_the_count_of_the_lost_units() {
    let (mut bench, plan) = lot_behind_a_loss(0);
    bench.world.apply_plan(plan).unwrap();
    assert!(bench.world.lost().is_empty());
}

/// Each lost unit makes one order smaller, and only the order that misses it.
#[test]
fn row_24_each_lost_unit_is_used_up_once() {
    let (mut bench, plan) = lot_behind_a_loss(9);
    // While the lot is planned, each plan finds the same two units again.
    for _ in 0..3 {
        bench.world.apply_plan(plan.clone()).unwrap();
        assert_eq!(bench.world.lost()[&at("motor")], units(2));
    }
    let orders = bench.world.orders_behind_losses();
    assert_eq!(orders, [SupplyKey::Planned(PlannedOrderId(2))]);
    let jobs = [2, 3].map(|number| bench.world.create_job(PlannedOrderId(number)));
    for job in jobs {
        bench
            .world
            .leave_out_losses(SupplyKey::Job(job), &bench.ratios)
            .unwrap();
        bench.world.check();
    }
    let made = jobs.map(|job| bench.world.jobs()[&job].quantity);
    assert_eq!(made, [units(38), units(40)]);
    assert!(!bench.world.lost().contains_key(&at("motor")));
}

/// A sale that becomes known later is a need without a supply. It did not lose its units.
#[test]
fn row_24_a_sale_that_no_plan_knows_uses_up_no_lost_unit() {
    let (mut bench, mut plan) = lot_behind_a_loss(9);
    let unknown = NeedKey::Sale(SaleId(1), 0);
    plan.needs.push(NeedRow {
        rank: UNKNOWN_SALE,
        ..need(unknown, 0, &at("motor"), 3)
    });
    for _ in 0..2 {
        bench.world.apply_plan(plan.clone()).unwrap();
        assert_eq!(bench.world.lost()[&at("motor")], units(2));
        let orders = bench.world.orders_behind_losses();
        assert_eq!(orders, [SupplyKey::Planned(PlannedOrderId(2))]);
    }
    let job = bench.world.create_job(PlannedOrderId(2));
    let effects = bench
        .world
        .leave_out_losses(SupplyKey::Job(job), &bench.ratios);
    assert_eq!(effects.unwrap().reduced, [SupplyKey::Job(job)]);
    bench.world.check();
    assert_eq!(bench.world.jobs()[&job].quantity, units(38));
    // The sale keeps its need and has no unit.
    let need = bench.world.assignments().need(unknown).unwrap();
    assert_eq!((need.open(), need.reserved()), (units(3), units(0)));
}

// ---- Complete runs of a chain ----

const SHIFT: &[(i64, i64)] = &[(0, 8 * HOUR)];

/// Steel, wire, motor and pump, with one of each for the next one. A pump also needs a seal.
/// Steel and seals are bought. A gate can need one pump.
struct Chain {
    plant: Plant,
    steel: PoolNodeKey,
    wire: PoolNodeKey,
    motor: PoolNodeKey,
    pump: PoolNodeKey,
    seal: PoolNodeKey,
    gate: PoolNodeKey,
}

/// What a test changes about the chain.
struct ChainSpec {
    /// Units and days of the sales.
    sales: Vec<(i64, u32)>,
    sells_gates: bool,
    /// The motor takes its wire at a second operation.
    wire_later: bool,
    /// The pump takes its parts at a second operation.
    parts_later: bool,
    /// The station of the motors is closed before this day.
    motors_from: u32,
    motor_days: u32,
}

impl Default for ChainSpec {
    fn default() -> Self {
        Self {
            sales: vec![(100, 20)],
            sells_gates: false,
            wire_later: false,
            parts_later: false,
            motors_from: 0,
            motor_days: 1,
        }
    }
}

fn chain(spec: &ChainSpec) -> Chain {
    let mut b = PlantBuilder::new(120);
    let [steel, wire, motor, pump, seal, gate] =
        ["steel", "wire", "motor", "pump", "seal", "gate"].map(|name| b.item(name));
    let site = steel.site_location_id.clone();
    let closed: Vec<_> = (0..spec.motors_from).collect();
    for name in ["wires", "motors", "pumps", "gates"] {
        let closed = if name == "motors" { &closed[..] } else { &[] };
        b.station(name, &site, SHIFT, closed);
    }
    // 100 units take four hours at each operation.
    let steps = |station, count| (1..=count).map(|n| rate(10 * n, station, 25)).collect();
    let one = Decimal::ONE;
    b.make(&wire, 1, steps("wires", 1), &[(&steel, one, 0)]);
    let (count, at) = if spec.wire_later { (2, 1) } else { (1, 0) };
    b.make(
        &motor,
        spec.motor_days,
        steps("motors", count),
        &[(&wire, one, at)],
    );
    let (count, at) = if spec.parts_later { (2, 1) } else { (1, 0) };
    b.make(
        &pump,
        1,
        steps("pumps", count),
        &[(&motor, one, at), (&seal, one, at)],
    );
    b.make(&gate, 1, steps("gates", 1), &[(&pump, one, 0)]);
    b.catalog.buy(&steel, 2);
    b.catalog.buy(&seal, 2);
    let sold = if spec.sells_gates { &gate } else { &pump };
    let sales = spec.sales.iter().enumerate();
    let sales = sales.map(|(n, (quantity, day))| sale(&n.to_string(), sold, *quantity, *day));
    let mut plant = b.build(Opening {
        sales: sales.collect(),
        ..Opening::default()
    });
    for item in [&steel, &wire, &motor, &pump, &seal, &gate] {
        plant.make_whole(&item.item_id);
    }
    Chain {
        plant,
        steel,
        wire,
        motor,
        pump,
        seal,
        gate,
    }
}

impl Chain {
    fn run(&self, events: &RandomEvents, short: bool, release_days: u32) -> Run {
        let run = self.plant.run(&Options {
            days: 45,
            release_days,
            short_production: short,
            events: Some(events),
            ..Options::default()
        });
        assert!(
            run.world
                .sales()
                .iter()
                .all(|sale| sale.shipped_at.is_some())
        );
        run
    }

    /// New units of an item in the plan of a day.
    fn planned(&self, run: &Run, day: usize) -> [Decimal; 5] {
        let items = [&self.steel, &self.wire, &self.motor, &self.pump, &self.seal];
        items.map(|item| run.plan_of(day).ordered(item))
    }
}

/// Units of an item in stock, in real orders and in new orders at a plan.
fn all_units(run: &Run, day: usize, item: &PoolNodeKey) -> Decimal {
    let plan = run.plan_of(day);
    let stock = plan.input.opening_stock.iter();
    let stock = stock
        .filter(|row| row.node == *item)
        .map(|row| row.free_qty);
    let real = plan.input.supplies.iter();
    let real = real
        .filter(|row| row.node == *item)
        .map(|row| row.remaining_qty);
    stock.chain(real).sum::<Decimal>() + plan.ordered(item)
}

fn day_of(at: SchedTime) -> usize {
    usize::try_from(at.0 / sim_core::fixture::DAY_S).unwrap()
}

/// Jobs that ended before their start.
fn canceled(run: &Run) -> Vec<JobId> {
    let done: BTreeSet<_> = run.log.finished.iter().map(|row| row.1).collect();
    let created = run.log.created.iter().map(|row| row.1);
    created
        .filter(|id| !done.contains(id) && !run.world.jobs().contains_key(id))
        .collect()
}

/// Units of the jobs of an item in the order of their creation.
fn made(run: &Run, item: &PoolNodeKey) -> Vec<Decimal> {
    let mut rows: Vec<_> = run
        .log
        .finished
        .iter()
        .filter(|row| *row.2.node == *item)
        .collect();
    rows.sort_by_key(|row| row.1);
    rows.into_iter().map(|row| row.3).collect()
}

/// Test 4 of the order. The motor takes its wire after the loss.
#[test]
fn row_15_a_loss_below_a_released_job_makes_it_smaller_and_frees_its_parts() {
    let chain = chain(&ChainSpec {
        wire_later: true,
        motors_from: 10,
        ..ChainSpec::default()
    });
    let events = losing(&[(&chain.motor, 1, 0, 2)], &Events::default());
    let run = chain.run(&events, true, 14);
    let lost_at = run.log.scrapped[0].0;
    assert_eq!(lost_at, hour(10, 4));
    // Both orders get smaller in the same second.
    let reduced: Vec<_> = run.log.reduced.iter().map(|row| row.0).collect();
    assert_eq!(reduced, [lost_at; 2]);
    // Two wires are left for the two new motors, and each missing unit is planned once.
    let [_, wires, motors, pumps, _] = chain.planned(&run, 11);
    assert_eq!([wires, motors, pumps], [0, 2, 2].map(units));
    assert_eq!(made(&run, &chain.pump), [units(98), units(2)]);
    assert_eq!(made(&run, &chain.wire), [units(100)]);
    let job = finished(&run, &chain.pump)[0].0;
    assert_eq!(
        (job.start_qty, job.planned_start_qty),
        (units(98), units(100))
    );
    assert_eq!(
        (
            job.quantity,
            job.quantity < job.facts.promised - job.facts.built
        ),
        (units(98), true)
    );

    let run = chain.run(&events, false, 14);
    let [_, wires, motors, pumps, _] = chain.planned(&run, 11);
    assert_eq!([wires, motors, pumps], [0, 2, 0].map(units));
    assert_eq!(made(&run, &chain.pump), [units(100)]);
    assert_eq!(run.log.reduced.len(), 1);
}

/// Test 4 of the order. The lost motors have used their wires.
#[test]
fn row_15_the_missing_units_are_planned_once_on_each_level() {
    let chain = chain(&ChainSpec::default());
    let events = losing(&[(&chain.motor, 1, 0, 2)], &Events::default());
    let run = chain.run(&events, true, 7);
    let day = day_of(run.log.scrapped[0].0);
    let new = chain.planned(&run, day + 1);
    assert_eq!(new, [2, 2, 2, 2, 0].map(units));
    let shipped = day_of(run.shipped(0).unwrap());
    for day in 0..shipped {
        assert_eq!(all_units(&run, day, &chain.pump), units(100), "day {day}");
    }
    let first = &taken(&run, &chain.motor)[0];
    assert_eq!(first.1, units(98));
    assert_eq!(taken(&run, &chain.seal)[0], (first.0, units(98)));
    assert_eq!(made(&run, &chain.pump), [units(98), units(2)]);
    assert_eq!(canceled(&run), []);

    let run = chain.run(&events, false, 7);
    let new = chain.planned(&run, day + 1);
    assert_eq!(new, [2, 2, 2, 0, 0].map(units));
    assert_eq!(made(&run, &chain.pump), [units(100)]);
}

/// Test 6 of the order.
#[test]
fn row_17_two_released_levels_get_smaller_together() {
    let chain = chain(&ChainSpec {
        sells_gates: true,
        ..ChainSpec::default()
    });
    let events = losing(&[(&chain.motor, 1, 0, 3)], &Events::default());
    let run = chain.run(&events, true, 7);
    let (lost_at, _, _) = run.log.scrapped[0];
    let reduced: Vec<_> = run.log.reduced.iter().map(|row| row.0).collect();
    assert_eq!(reduced, [lost_at; 3]);
    let day = day_of(lost_at) + 1;
    assert_eq!(chain.planned(&run, day), [3, 3, 3, 3, 0].map(units));
    assert_eq!(run.plan_of(day).ordered(&chain.gate), units(3));
    assert_eq!(made(&run, &chain.pump), [units(97), units(3)]);
    assert_eq!(made(&run, &chain.gate), [units(97), units(3)]);
}

/// Test 9 of the order.
#[test]
fn row_13_a_loss_of_all_units_cancels_the_orders_above() {
    let chain = chain(&ChainSpec {
        sells_gates: true,
        wire_later: true,
        ..ChainSpec::default()
    });
    let events = losing(&[(&chain.motor, 1, 0, 100)], &Events::default());
    let run = chain.run(&events, true, 14);
    let lost = run.log.scrapped[0].0;
    // The job ends at once and leaves its wires.
    let (at, _, job, good) = &run.log.finished[0];
    assert_eq!((*at, *good, job.units()), (lost, units(0), units(0)));
    let day = day_of(lost) + 1;
    let [_, _, motors, pumps, _] = chain.planned(&run, day);
    assert_eq!([motors, pumps], [units(100); 2]);
    assert_eq!(run.plan_of(day).ordered(&chain.gate), units(100));
    assert_eq!(made(&run, &chain.pump), [units(100)]);
    assert_eq!(made(&run, &chain.gate), [units(100)]);
}

#[test]
fn row_19_an_order_waits_for_its_other_late_parts() {
    let chain = chain(&ChainSpec::default());
    let late = Events {
        late_purchases: Some(LateVariant {
            percent: Decimal::ONE_HUNDRED,
            days: Range::normal(units(4), units(4)),
        }),
        ..Events::default()
    };
    let events = losing(&[(&chain.motor, 1, 0, 2)], &late);
    let run = chain.run(&events, true, 7);
    let lost = run.log.scrapped[0].0;
    let (start, seals) = taken(&run, &chain.seal)[0];
    assert_eq!(seals, units(98));
    let arrived = run.log.arrived.iter().find(|row| row.3 == chain.seal);
    assert_eq!(start.max(lost), start);
    assert!(start >= arrived.unwrap().2);
    assert_eq!(made(&run, &chain.pump)[0], units(98));
}

/// The motors take eight days, so the new ones come after the start of the pumps.
fn late_motors(sales: &[(i64, u32)]) -> Chain {
    chain(&ChainSpec {
        sales: sales.to_vec(),
        wire_later: true,
        motors_from: 12,
        motor_days: 8,
        ..ChainSpec::default()
    })
}

#[test]
fn row_23_a_lot_is_released_without_the_units_that_come_too_late() {
    let chain = late_motors(&[(100, 20)]);
    let events = losing(&[(&chain.motor, 1, 0, 2)], &Events::default());
    let run = chain.run(&events, true, 7);
    assert_eq!(run.log.scrapped[0].0, hour(12, 4));
    let pumps = run.log.reduced.iter().map(|row| row.0).collect::<Vec<_>>();
    // The lot of pumps becomes real on day 13.
    assert_eq!(pumps, [hour(12, 4), hour(13, 0)]);
    assert_eq!(made(&run, &chain.pump), [units(98), units(2)]);
    // Test 24: the new lot is released once and waits for its motors.
    assert_eq!(canceled(&run), []);
    assert_eq!(made(&run, &chain.motor), [units(98), units(2)]);
    let run = chain.run(&events, false, 7);
    assert_eq!(made(&run, &chain.pump), [units(100)]);

    // A loss after release reduces the real pump order at once.
    let chain = crate::chain(&ChainSpec {
        wire_later: true,
        ..ChainSpec::default()
    });
    let events = losing(&[(&chain.motor, 1, 0, 2)], &Events::default());
    let run = chain.run(&events, true, 7);
    assert_eq!(run.log.scrapped[0].0, hour(13, 4));
    assert_eq!(made(&run, &chain.pump), [98, 2].map(units));

    // One day earlier the pumps are still planned. New motors arrive in time.
    let chain = crate::chain(&ChainSpec {
        wire_later: true,
        motor_days: 2,
        ..ChainSpec::default()
    });
    let events = losing(&[(&chain.motor, 1, 0, 2)], &Events::default());
    let run = chain.run(&events, true, 7);
    assert_eq!(run.log.scrapped[0].0, hour(12, 4));
    assert_eq!(made(&run, &chain.pump), [units(100)]);
    assert_eq!(run.log.reduced.len(), 1);
}

#[test]
fn row_23a_only_the_first_lot_uses_up_the_loss() {
    // Motors take ten days. The pumps start on day 12 and on day 14.
    let chain = chain(&ChainSpec {
        sales: vec![(100, 13), (100, 15)],
        wire_later: true,
        motors_from: 5,
        motor_days: 10,
        ..ChainSpec::default()
    });
    let events = losing(&[(&chain.motor, 1, 0, 2)], &Events::default());
    let run = chain.run(&events, true, 7);
    let pumps = made(&run, &chain.pump);
    println!("{pumps:?} {:?}", run.log.reduced);
    assert_eq!(pumps.iter().sum::<Decimal>(), units(200));
    assert!(
        pumps.contains(&units(98)) && pumps.contains(&units(100)),
        "{pumps:?}"
    );
    assert_eq!(pumps.len(), 3);
    assert_eq!(canceled(&run), []);
}

#[test]
fn row_23b_a_sale_that_is_late_from_the_start_gets_no_exception() {
    let chain = chain(&ChainSpec {
        sales: vec![(100, 3)],
        wire_later: true,
        motors_from: 1,
        motor_days: 8,
        ..ChainSpec::default()
    });
    let events = losing(&[(&chain.motor, 1, 0, 2)], &Events::default());
    let run = chain.run(&events, true, 7);
    assert_eq!(made(&run, &chain.pump), [units(98), units(2)]);
    assert_eq!(canceled(&run), []);
}

#[test]
fn row_23c_without_a_release_ahead_the_lot_starts_smaller_on_its_day() {
    // The motors rest for a week between their operations, so new ones come much later.
    let mut chain = chain(&ChainSpec {
        wire_later: true,
        motor_days: 8,
        ..ChainSpec::default()
    });
    let motors = chain.plant.schedule.operations.values_mut();
    for steps in motors.filter(|steps| steps.len() == 2) {
        steps[1].queue_s = 6 * 86_400;
    }
    let events = losing(&[(&chain.motor, 1, 1, 2)], &Events::default());
    let run = chain.run(&events, true, 0);
    let pumps = run.work(&chain.pump);
    assert_eq!(day_of(pumps[0].1), 19, "{pumps:?}");
    assert_eq!(made(&run, &chain.pump), [units(98), units(2)]);
    // The scheduler alone gives the lot no place before the last motors come.
    let run = chain.run(&events, false, 0);
    let pumps = run.work(&chain.pump);
    assert!(day_of(pumps[0].1) > 19, "{pumps:?}");
    assert_eq!(made(&run, &chain.pump), [units(100)]);

    // Test 23d: the seals are late too, so the lot waits and stays planned.
    let source = chain.plant.catalog.sources.iter_mut();
    for source in source.filter(|row| row.item_id == chain.seal.item_id) {
        source.lead_time_days = 25;
    }
    let run = chain.run(&events, true, 0);
    let pumps = run.log.created.iter().filter(|(_, id)| {
        let done = run.log.finished.iter().find(|row| row.1 == *id);
        *done.unwrap().2.node == chain.pump
    });
    let first = pumps.map(|row| day_of(row.0)).min();
    assert!(first > Some(19), "{first:?}");
    assert_eq!(made(&run, &chain.pump)[0], units(100));
}

#[test]
fn row_24_no_order_is_canceled_again_and_again() {
    // A safety stock and a reorder point give the new pumps another trigger than the sale.
    for (stock, point) in [(10, None), (0, Some(5))] {
        let mut chain = late_motors(&[(100, 20)]);
        let policies = chain.plant.catalog.policies.iter_mut();
        for row in policies.filter(|row| row.item_id == chain.pump.item_id) {
            row.safety_stock_qty = units(stock);
            if let Some(point) = point {
                row.planning_method = PlanningMethod::Rop;
                row.lot_sizing_rule = LotSizingRule::MinMax;
                row.reorder_point_qty = Some(units(point));
                row.max_stock_qty = Some(units(100));
            }
        }
        let events = losing(&[(&chain.motor, 1, 0, 2)], &Events::default());
        let run = chain.run(&events, true, 7);
        assert_eq!(canceled(&run), [], "{stock} {point:?}");
        let short = made(&run, &chain.pump);
        println!("{short:?}");
        let plain = chain.run(&losing(&[], &Events::default()), true, 7);
        let all: Decimal = made(&plain, &chain.pump).iter().sum();
        assert_eq!(short.iter().sum::<Decimal>(), all);
        assert_eq!(run.log.reduced.len(), 2);
    }
}

#[test]
fn row_24_an_order_without_parts_is_canceled_once_and_planned_again() {
    let chain = late_motors(&[(2, 20)]);
    let events = losing(&[(&chain.motor, 1, 0, 2)], &Events::default());
    let run = chain.run(&events, true, 7);
    assert_eq!(canceled(&run).len(), 1);
    assert_eq!(made(&run, &chain.pump), [units(2)]);
    assert_eq!(made(&run, &chain.motor), [units(0), units(2)]);
}

/// A hundred units of A need one P each, with an allowance of 2 percent. The real use is 3
/// percent above the BOM.
fn more_use(
    steps: Vec<sched_core::SchedOperation>,
    at: usize,
    parts: Opening,
) -> (Plant, [PoolNodeKey; 2]) {
    let mut b = PlantBuilder::new(60);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, SHIFT, &[]);
    b.make(&a, 0, steps, &[(&p, units(1), at)]);
    b.catalog.buy(&p, 2);
    let mut plant = b.build(parts);
    for item in [&a, &p] {
        plant.make_whole(&item.item_id);
    }
    plant.catalog.boms[0].components[0].variable_consumption = true;
    plant.catalog.boms[0].components[0].component_yield_pct = decimal("98.039216");
    (plant, [a, p])
}

fn three_percent_more() -> Events {
    Events {
        variable_consumption_pct: Some(fixed(3)),
        random_scrap_pct: Some(fixed(-100)),
        ..Events::default()
    }
}

#[test]
fn row_25_a_job_starts_the_units_that_its_parts_allow() {
    let random = |events: &Events| RandomEvents::new(Trial { seed: 1, number: 1 }, events).unwrap();
    for operations in [1, 2, 3] {
        let steps: Vec<_> = (1..=operations).map(|n| rate(10 * n, "M1", 50)).collect();
        let last = steps.len() - 1;
        let (plant, [a, p]) = more_use(
            steps,
            last,
            Opening {
                stock: vec![(node("P", "site"), units(102))],
                sales: vec![sale("1", &node("A", "site"), 100, 0)],
                ..Opening::default()
            },
        );
        let events = random(&three_percent_more());
        let options = Options {
            days: 12,
            release_days: 7,
            events: Some(&events),
            ..Options::default()
        };
        let run = plant.run(&Options {
            short_production: true,
            ..options
        });
        let (job, good) = finished(&run, &a)[0];
        assert_eq!((good, job.quantity), (units(99), units(99)));
        assert!(job.lines[0].needed <= units(102));
        assert_eq!(run.plan_of(1).ordered(&a), units(1));
        if operations == 1 {
            // Fewer units start, and nothing is scrapped.
            assert_eq!((job.start_qty, job.scrapped()), (units(99), units(0)));
            assert_eq!(run.log.scrapped, []);
            // 99 units at 50 for one hour.
            assert_eq!(run.log.started[0].run.run_s, 7_128);
        } else {
            // One unit passed the operations before the last one for nothing.
            assert_eq!((job.start_qty, job.scrapped()), (units(100), units(1)));
            let lost: Vec<_> = job.operations.iter().map(|row| row.scrapped).collect();
            let expected = if operations == 2 {
                &[1, 0][..]
            } else {
                &[0, 1, 0]
            };
            assert!(
                lost.iter()
                    .eq(&expected.iter().copied().map(units).collect::<Vec<_>>())
            );
            let work = run.work(&a);
            let start = work.iter().find(|row| row.0 == last).unwrap().1;
            assert_eq!(run.log.scrapped[0].0, start);
        }

        let run = plant.run(&options);
        assert_eq!(finished(&run, &a)[0].1, units(100));
        let needs = run
            .plan_of(1)
            .input
            .demands
            .iter()
            .filter(|row| row.node == p);
        assert_eq!(
            needs.map(|row| row.quantity).collect::<Vec<_>>(),
            [units(103)]
        );
        assert_eq!(run.plan_of(1).ordered(&p), units(1));
        assert_eq!(run.log.reduced, []);
    }
}

/// Keeps the jobs and the stock at each check of the main loop.
#[test]
fn row_25a_a_try_that_does_not_start_changes_nothing() {
    // The first lot takes two of eight hours. The second one plans five hours and really
    // needs six and a half. So it fits by plan, but it can begin only on the next day.
    let mut b = PlantBuilder::new(60);
    let [c, a, p] = ["C", "A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, SHIFT, &[]);
    let whole = |per_hour| {
        let mut step = rate(10, "M1", per_hour);
        step.run_interruptible = false;
        step
    };
    b.make(&c, 0, vec![whole(50)], &[]);
    b.make(&a, 0, vec![whole(20)], &[(&p, units(1), 0)]);
    b.catalog.buy(&p, 20);
    let mut plant = b.build(Opening {
        stock: vec![(p.clone(), units(102))],
        purchases: vec![purchase("1", &p, 5, 1)],
        sales: vec![sale("1", &c, 100, 0), sale("2", &a, 100, 1)],
        ..Opening::default()
    });
    for item in [&a, &c, &p] {
        plant.make_whole(&item.item_id);
    }
    plant.catalog.boms[1].components[0].variable_consumption = true;
    plant.catalog.boms[1].components[0].component_yield_pct = decimal("98.039216");
    let events = Events {
        run_time_pct: Some(fixed(30)),
        ..three_percent_more()
    };
    let events = RandomEvents::new(Trial { seed: 1, number: 1 }, &events).unwrap();
    let run = plant.run(&Options {
        days: 4,
        release_days: 7,
        short_production: true,
        events: Some(&events),
        ..Options::default()
    });
    println!("{:?} {:?}", run.work(&c), run.work(&a));
    assert_eq!(day_of(run.work(&c)[0].1), 0);
    assert_eq!(run.work(&a)[0].1, hour(1, 0));
    // The next plan sees the planned need of all units.
    let next = &run.plan_of(1).input;
    let needs = next.demands.iter().filter(|row| row.node == p);
    assert_eq!(
        needs.map(|row| row.quantity).collect::<Vec<_>>(),
        [units(102)]
    );
    // The other parts came in the night, so all units start.
    assert_eq!(taken(&run, &p), [(hour(1, 0), units(103))]);
    assert_eq!(finished(&run, &a)[0].1, units(100));
    assert_eq!((run.log.reduced.len(), run.log.scrapped.len()), (0, 0));
}

/// The smallest case against the rule of the design. A new order in place of a canceled one
/// would need more parts than planned again, and nobody would ever make the pump.
#[test]
fn row_25_a_job_that_can_run_no_unit_waits_for_its_parts() {
    let (mut plant, [a, p]) = more_use(
        vec![rate(10, "M1", 50)],
        0,
        Opening {
            sales: vec![sale("1", &node("A", "site"), 1, 3)],
            ..Opening::default()
        },
    );
    plant.catalog.boms[0].components[0].component_yield_pct = Decimal::ONE_HUNDRED;
    for row in &mut plant.catalog.policies {
        row.whole_units = row.item_id == a.item_id;
    }
    for row in &mut plant.catalog.sources {
        row.whole_units = row.item_id == a.item_id;
    }
    let events = RandomEvents::new(Trial { seed: 1, number: 1 }, &three_percent_more()).unwrap();
    let run = plant.run(&Options {
        days: 12,
        release_days: 7,
        short_production: true,
        events: Some(&events),
        ..Options::default()
    });
    assert_eq!(run.log.created.len(), 1);
    assert_eq!(
        taken(&run, &p).iter().map(|row| row.1).sum::<Decimal>(),
        decimal("1.03")
    );
    assert!(run.shipped(0).is_some());
}

#[test]
fn row_25a_a_start_can_cancel_another_order_that_is_due() {
    // Two units of A have no work and need more P than planned, so one unit starts. The gate
    // above needs two A for its only unit. It is due in the same second, and it is behind A in
    // the queue, as both become real on day two. P is one day late.
    let mut b = PlantBuilder::new(60);
    let [gate, a, p] = ["G", "A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, SHIFT, &[]);
    let steps = vec![step(10, "M1", 0, 0), step(20, "M1", 0, 0)];
    b.make(&gate, 0, steps, &[(&a, units(2), 0)]);
    b.make(&a, 1, vec![step(10, "M1", 0, 0)], &[(&p, units(1), 0)]);
    b.catalog.buy(&p, 9);
    let mut plant = b.build(Opening {
        purchases: vec![purchase("1", &p, 2, 1)],
        sales: vec![sale("1", &gate, 1, 2)],
        ..Opening::default()
    });
    for item in [&gate, &a, &p] {
        plant.make_whole(&item.item_id);
    }
    plant.catalog.boms[1].components[0].variable_consumption = true;
    let events = Events {
        variable_consumption_pct: Some(fixed(100)),
        late_purchases: Some(LateVariant {
            percent: Decimal::ONE_HUNDRED,
            days: fixed(1),
        }),
        ..Events::default()
    };
    let events = RandomEvents::new(Trial { seed: 1, number: 1 }, &events).unwrap();
    let run = plant.run(&Options {
        days: 5,
        release_days: 1,
        short_production: true,
        events: Some(&events),
        ..Options::default()
    });
    assert_eq!(canceled(&run).len(), 1);
    assert_eq!(made(&run, &a)[0], units(1));
    assert_eq!(run.log.created[0].0, hour(2, 0));
    assert_eq!(run.plan_of(3).ordered(&gate), units(1));
}

/// A motor from the other site goes into the pump.
fn two_sites() -> (Plant, [PoolNodeKey; 3]) {
    let mut b = PlantBuilder::new(60);
    let [pump, motor] = ["pump", "motor"].map(|name| b.item(name));
    let east = b.site(&[], 0);
    let far = b.catalog.item_at("motor", &east);
    b.station("pumps", &pump.site_location_id, SHIFT, &[]);
    b.station("motors", &east, SHIFT, &[]);
    b.make(
        &pump,
        1,
        vec![rate(10, "pumps", 25)],
        &[(&motor, units(1), 0)],
    );
    b.make(&far, 1, vec![rate(10, "motors", 25)], &[]);
    b.catalog.transfer(&motor, &east, 2);
    let mut plant = b.build(Opening {
        sales: vec![sale("1", &pump, 100, 6)],
        ..Opening::default()
    });
    for item in [&pump, &motor] {
        plant.make_whole(&item.item_id);
    }
    (plant, [pump, motor, far])
}

#[test]
fn row_26_an_ordered_transfer_follows_the_loss_at_its_origin() {
    let (plant, [pump, motor, far]) = two_sites();
    for (lost, sent, jobs) in [(2, vec![98, 2], vec![98, 2]), (100, vec![100], vec![100])] {
        let events = losing(&[(&far, 1, 0, lost)], &Events::default());
        let options = Options {
            days: 20,
            // The transfer is real before the motors are ready.
            release_days: 7,
            replan_days: 4,
            short_production: true,
            events: Some(&events),
            ..Options::default()
        };
        let run = plant.run(&options);
        let quantities = |rows: Vec<Decimal>| {
            let mut rows = rows;
            rows.sort();
            rows.reverse();
            rows
        };
        let left = run.log.sent.iter().map(|row| row.1).collect();
        let expect = |rows: &[i64]| rows.iter().copied().map(units).collect::<Vec<_>>();
        assert_eq!(quantities(left), expect(&sent), "{lost}");
        assert_eq!(quantities(made(&run, &pump)), expect(&jobs), "{lost}");
        let transfer = run.log.ordered[0].1;
        let reduced: Vec<_> = run.log.reduced.iter().map(|row| row.1).collect();
        assert!(
            reduced.contains(&SupplyKey::Transfer(transfer)),
            "{reduced:?}"
        );
        let arrived: Decimal = run
            .log
            .arrived
            .iter()
            .filter(|row| row.3 == motor)
            .map(|row| row.4)
            .sum();
        assert_eq!(arrived, units(100));
        assert!(run.shipped(0).is_some());
    }
}

#[test]
fn row_27_a_running_job_scraps_the_units_without_parts() {
    // The pumps already run their first operation when two motors are lost.
    let chain = chain(&ChainSpec {
        parts_later: true,
        motors_from: 8,
        wire_later: true,
        ..ChainSpec::default()
    });
    let mut chain = chain;
    let steps = chain.plant.schedule.operations.values_mut();
    for step in steps.flatten() {
        if step.line_number == 10
            && let sched_core::RunDuration::RatePerHour(rate) = &mut step.run_duration
        {
            let pumps = sched_core::ExtKey("pumps".into());
            let selector = &step.requirements[0].selector;
            if *selector == sched_core::ResourceSelector::Specific(pumps) {
                // This operation takes 25 hours, so it still runs at the time of the loss.
                *rate = units(4);
            }
        }
    }
    let events = losing(&[(&chain.motor, 1, 0, 2)], &Events::default());
    let run = chain.run(&events, true, 14);
    let pumps: Vec<_> = run
        .log
        .started
        .iter()
        .filter(|row| row.node == chain.pump)
        .collect();
    let lost = run
        .log
        .scrapped
        .iter()
        .map(|row| (row.0, row.2))
        .collect::<Vec<_>>();
    let at = lost[0].0;
    assert_eq!(lost, [(at, units(2)); 2]);
    assert!(pumps[0].at < at && at < pumps[0].end_at, "{at:?} {pumps:?}");
    assert_eq!(pumps[0].ended_at, Some(pumps[0].end_at));
    let (job, good) = finished(&run, &chain.pump)[0];
    assert_eq!(
        (job.start_qty, good, job.quantity),
        (units(100), units(98), units(98))
    );
    assert_eq!([0, 1].map(|k| job.units_at(k)), [units(100), units(98)]);
    assert_eq!(job.lines[0].units, units(98));
}

#[test]
fn row_33_a_chain_of_twenty_levels_ends() {
    let mut b = PlantBuilder::new(200);
    let items: Vec<_> = (0..=20).map(|n| b.item(&format!("L{n:02}"))).collect();
    b.catalog.buy(&items[0], 1);
    for (level, pair) in items.windows(2).enumerate() {
        let station = format!("S{level:02}");
        b.station(&station, &pair[1].site_location_id, SHIFT, &[]);
        b.make(
            &pair[1],
            1,
            vec![rate(10, &station, 50)],
            &[(&pair[0], units(1), 0)],
        );
    }
    let top = items.last().unwrap();
    let mut plant = b.build(Opening {
        sales: vec![sale("1", top, 100, 24)],
        ..Opening::default()
    });
    for item in &items {
        plant.make_whole(&item.item_id);
    }
    let events = losing(&[(&items[1], 1, 0, 2)], &Events::default());
    let run = plant.run(&Options {
        days: 60,
        release_days: 30,
        short_production: true,
        events: Some(&events),
        ..Options::default()
    });
    let (at, _, _) = run.log.scrapped[0];
    let reduced: Vec<_> = run.log.reduced.iter().map(|row| row.0).collect();
    assert_eq!(reduced, [at; 20]);
    for item in &items[1..] {
        assert_eq!(made(&run, item), [units(98), units(2)], "{item:?}");
    }
    assert_eq!(canceled(&run), []);
    assert!(run.shipped(0).is_some());
}

/// The check between two plans explains each smaller order with a loss.
#[test]
fn row_31_without_losses_case_c_keeps_every_order() {
    check_case_c(false);
}

#[test]
fn row_31_only_a_loss_changes_the_released_orders_of_case_c() {
    check_case_c(true);
}

fn check_case_c(with_loss: bool) {
    let plant = case_c();
    let mut inputs = plant.inputs().unwrap();
    let policy = &mut inputs.settings.policies[0];
    (policy.release_days, policy.schedule_days) = (Some(7), Some(1));
    let loss = |job, units| Loss {
        item: "motor".into(),
        site: "main".into(),
        job,
        operation: 0,
        units,
    };
    let trial = Trial { seed: 1, number: 1 };
    let events = RandomEvents::new(trial, &Events::default()).unwrap();
    let names = plant.sale_names();
    let of_released = |run: &Followed| -> Vec<Change> {
        let found = release_changes(&run.days).into_iter();
        found
            .filter(|row| row.order.ends_with("(released)"))
            .collect()
    };
    // Without a lost unit, both values keep each plan.
    if !with_loss {
        let none = events.with_losses(Vec::new());
        for run in [follow_with as Follow, follow_short] {
            let run = run(&inputs, &names, Some(&none)).unwrap();
            assert_eq!(release_changes(&run.days), []);
        }
        return;
    }
    let lost = events.with_losses(vec![loss(2, units(1)), loss(5, units(4))]);
    for (run, only_motors) in [(follow_with as Follow, true), (follow_short, false)] {
        let run = run(&inputs, &names, Some(&lost)).unwrap();
        let found = of_released(&run);
        for row in &found {
            assert_eq!(
                (row.field, row.reason),
                (Field::Quantity, Reason::Loss),
                "{row}"
            );
            assert!(!only_motors || row.place.0 == "motor", "{row}");
        }
        assert!(only_motors || found.iter().any(|row| row.place.0 != "motor"));
    }
}

type Follow = fn(
    &PlantInputs,
    &BTreeMap<String, String>,
    Option<&RandomEvents>,
) -> Result<Followed, SimError>;

// ---- Random plants ----

/// Reorder points and safety stock for some items of a random plant.
fn with_stock_rules(plant: &mut Plant, seed: u64) {
    for (index, row) in (seed..).zip(&mut plant.catalog.policies) {
        match index % 4 {
            0 => row.safety_stock_qty = units(3),
            1 => {
                row.planning_method = PlanningMethod::Rop;
                row.lot_sizing_rule = LotSizingRule::MinMax;
                row.reorder_point_qty = Some(units(2));
                row.max_stock_qty = Some(units(6));
            }
            _ => {}
        }
    }
}

/// Tests 18 and 31 of the design, and test 7 of the order: an order gets smaller only because
/// of a lost unit. Everything else can be late here.
#[test]
fn row_18_late_goods_never_make_an_order_smaller() {
    let nothing_lost = Events {
        random_scrap_pct: Some(fixed(-100)),
        variable_consumption_pct: None,
        ..all_events()
    };
    let mut late = 0;
    for seed in 0..60 {
        let (mut plant, mut options) = if seed % 2 == 0 {
            whole_plant(seed)
        } else {
            plant(seed)
        };
        if seed % 3 > 0 {
            with_stock_rules(&mut plant, seed);
        }
        if seed % 4 == 0 {
            with_capacity(&mut plant);
        }
        let trial = Trial { seed, number: 1 };
        let events = RandomEvents::new(trial, &nothing_lost).unwrap();
        options.events = Some(&events);
        let [short, wait] = [true, false].map(|short_production| {
            plant.run(&Options {
                short_production,
                ..options
            })
        });
        assert_eq!(short.log, wait.log, "seed {seed}");
        assert_eq!(short.world, wait.world, "seed {seed}");
        assert_eq!((short.log.reduced.len(), short.log.scrapped.len()), (0, 0));
        assert!(short.world.lost().is_empty());
        for plan in short.plans.iter().map(|plan| &plan.plan) {
            let dates = plan.needs.iter().map(|need| (need.key, need.need_date));
            let dates: BTreeMap<_, _> = dates.collect();
            let is_late = |peg: &&PegRow| peg.ready > Some(dates[&peg.need]);
            late += plan.pegs.iter().filter(is_late).count();
        }
    }
    println!("{late} late assignments");
    assert!(late > 500);
}

/// Each run with losses, for both values of the setting.
fn runs_with_losses(seeds: u64, mut check: impl FnMut(u64, bool, &Plant, &Run)) {
    for seed in 0..seeds {
        let (mut plant, mut options) = if seed % 2 == 0 {
            whole_plant(seed)
        } else {
            plant(seed)
        };
        if seed % 4 > 1 {
            with_capacity(&mut plant);
        }
        let events = RandomEvents::new(
            Trial { seed, number: 1 },
            &common::random_plant::stress(&mut plant),
        )
        .unwrap();
        options.events = Some(&events);
        for short_production in [false, true] {
            let run = plant.run(&Options {
                short_production,
                ..options
            });
            check(seed, short_production, &plant, &run);
        }
    }
}

/// Test 32 of the design: no plan orders a missing unit twice, and none forgets it.
#[test]
fn row_32_each_missing_unit_is_planned_exactly_once() {
    let (mut exact, mut orders) = (0, 0);
    runs_with_losses(120, |seed, short, plant, run| {
        // Only an item without a yield and without limits orders exactly its need.
        let free: BTreeSet<_> = plant
            .catalog
            .sources
            .iter()
            .filter(|row| row.item_yield() == units(100) && row.order_multiple.is_none())
            .map(|row| (&row.item_id, &row.site_location_id))
            .collect();
        // MRP can order again for a purchase from before the start that comes too late.
        if !plant.opening.purchases.is_empty() {
            return;
        }
        for planned in &run.plans {
            let mut open = BTreeMap::<&PoolNodeKey, [Decimal; 2]>::new();
            for row in &planned.plan.needs {
                open.entry(&row.node).or_default()[0] += row.quantity;
            }
            for row in &planned.input.opening_stock {
                open.entry(&row.node).or_default()[1] += row.free_qty;
            }
            for row in &planned.input.supplies {
                open.entry(&row.node).or_default()[1] += row.remaining_qty;
            }
            for (node, [needs, there]) in open {
                let new = planned.ordered(node);
                let missing = (needs - there).max(units(0));
                assert!(
                    new >= missing,
                    "{seed} {short} {node:?}: {new} for {missing}"
                );
                if free.contains(&(&node.item_id, &node.site_location_id)) {
                    assert_eq!(new, missing, "{seed} {short} {node:?} at {:?}", planned.at);
                    exact += usize::from(new > units(0));
                }
                orders += usize::from(new > units(0));
            }
        }
    });
    println!("{exact} exact of {orders}");
    assert!(exact > 300);
}

/// Started units are good or scrapped, and only short production starts fewer units. The tests in
/// lost_units.rs compare each smaller order with the lost units below it.
#[test]
fn row_30_the_units_of_each_order_balance_with_short_production() {
    let (mut smaller, mut ended, mut transfers) = (0, 0, 0);
    runs_with_losses(80, |seed, short, _, run| {
        for (_, id, job, good) in &run.log.finished {
            assert_eq!(job.start_qty, *good + job.scrapped(), "{seed} {id:?}");
            assert!(job.quantity <= *good, "{seed} {id:?}");
            assert!(job.start_qty <= job.planned_start_qty);
            assert!(short || job.start_qty == job.planned_start_qty);
            for line in &job.lines {
                assert!(line.units <= job.start_qty);
            }
            smaller += usize::from(job.start_qty < job.planned_start_qty);
        }
        let first = run.log.reduced.first().map(|row| row.0);
        let lost = run.log.scrapped.first().map(|row| row.0);
        let started = run
            .log
            .finished
            .iter()
            .map(|row| &row.2)
            .chain(run.world.jobs().values());
        let mut started = started.filter(|job| job.start_qty < job.planned_start_qty);
        assert!(first.is_none() || lost <= first && lost.is_some() || started.next().is_some());
        if !short {
            assert_eq!(canceled(run), []);
        }
        ended += canceled(run).len();
        let sent = run.log.reduced.iter();
        transfers += sent
            .filter(|row| matches!(row.1, SupplyKey::Transfer(_)))
            .count();
    });
    println!("{smaller} jobs start fewer units, {ended} are canceled, {transfers} transfers");
    assert!(smaller > 50 && ended >= 1 && transfers > 3);
}

/// Gives the factory the rows of each plan in the other order.
struct Backward<P>(P);

impl<P: Planner> Planner for Backward<P> {
    fn plan(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<NewPlan, SimError> {
        let mut plan = self.0.plan(date, now, world)?;
        plan.lots.reverse();
        for lot in &mut plan.lots {
            lot.lines.reverse();
        }
        plan.needs.reverse();
        plan.pegs.reverse();
        Ok(plan)
    }

    fn schedule(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<Schedule, SimError> {
        self.0.schedule(date, now, world)
    }

    fn operation_yield(&self, source: &ExtKey, operation: usize) -> rust_decimal::Decimal {
        self.0.operation_yield(source, operation)
    }

    fn part_use(&self, source: &ExtKey, path: &[Arc<str>]) -> Result<PartUse, SimError> {
        self.0.part_use(source, path)
    }

    fn knows_sale(&self, sale: &sim_core::world::OpenSale, date: NaiveDate) -> bool {
        self.0.knows_sale(sale, date)
    }
}

#[test]
fn row_34_the_order_of_the_rows_changes_no_run() {
    let mut reduced = 0;
    for seed in 0..20 {
        let (mut plant, mut options) = whole_plant(seed);
        let events = RandomEvents::new(
            Trial { seed, number: 1 },
            &common::random_plant::stress(&mut plant),
        )
        .unwrap();
        options.events = Some(&events);
        options.short_production = true;
        assert_eq!(options.days, DAYS);
        let first = plant.run(&options);
        let mut other = plant.clone();
        other.opening.sales.reverse();
        other.opening.stock.reverse();
        other.opening.purchases.reverse();
        let prepared = other.prepare(&options);
        let mut planner = Backward(prepared.planner(NoWatch));
        let mut log = common::Log::default();
        log.whole_items = plant.whole_items();
        let world = other.run_with(&options, &mut planner, &mut log).unwrap();
        assert_eq!(log, first.log, "seed {seed}");
        assert_eq!(world, first.world, "seed {seed}");
        reduced += log.reduced.len();
    }
    assert!(reduced > 20, "{reduced}");
}

#[test]
fn cancellation_returns_the_days_of_a_waiting_job() {
    let mut chain = chain(&ChainSpec {
        sells_gates: true,
        wire_later: true,
        ..ChainSpec::default()
    });
    with_capacity(&mut chain.plant);
    let events = losing(&[(&chain.motor, 1, 0, 100)], &Events::default());
    let run = chain.run(&events, true, 14);
    let day = day_of(run.log.scrapped[0].0) + 1;
    let next = run.plan_of(day).input.capacity.as_ref().unwrap();
    let canceled = canceled(&run);
    assert_eq!(canceled.len(), 1);
    for job in canceled {
        let (at, lot) = run.log.lots[&job];
        let plan = run.plans.iter().find(|p| p.at == at).unwrap();
        let order = plan.plan.lots.iter().find(|l| l.id == lot).unwrap();
        let bookings = order.booked.as_ref().unwrap();
        assert!(bookings.iter().any(|op| {
            op.days
                .keys()
                .any(|d| *d >= run.plan_of(day).input.snapshot_date)
        }));
        for op in bookings {
            assert!(
                next.stored_operations
                    .iter()
                    .all(|other| other.work_center_id != op.work_center_id)
            );
        }
    }
}
