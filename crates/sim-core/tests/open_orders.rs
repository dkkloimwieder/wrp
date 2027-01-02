//! Work orders from before the start: what is done, what is left and what cannot start.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::BTreeMap;

use common::losses::{losing, rate};
use common::{HOUR, Options, Plant, PlantBuilder, units};
use mrp_core::{ExtKey, PoolNodeKey, SourceType, SupplyOccurrence};
use rust_decimal::Decimal;
use sched_core::SchedTime;
use sim_core::fixture::{date, sale, settings};
use sim_core::ledger::Ledger;
use sim_core::open_orders::{OperationProgress, PartProgress, WorkProgress};
use sim_core::planner::NoWatch;
use sim_core::settings::Events;
use sim_core::world::{Job, Opening};

const SHIFT: &[(i64, i64)] = &[(0, 8 * HOUR)];

/// A motor of steel, and a pump of a motor and a seal. Each item has one open work order.
struct Orders {
    plant: Plant,
    motor: PoolNodeKey,
    pump: PoolNodeKey,
    rows: Vec<SupplyOccurrence>,
    progress: Vec<WorkProgress>,
}

impl Orders {
    /// Both orders have five units and nothing done. The pump has two operations.
    fn new() -> Self {
        let mut b = PlantBuilder::new(120);
        let [steel, seal, motor, pump] =
            ["steel", "seal", "motor", "pump"].map(|name| b.item(name));
        for name in ["motors", "pumps"] {
            b.station(name, &steel.site_location_id.clone(), SHIFT, &[]);
        }
        let one = Decimal::ONE;
        b.make(&motor, 1, vec![rate(10, "motors", 5)], &[(&steel, one, 0)]);
        let mut steps = vec![rate(10, "pumps", 5), rate(20, "pumps", 5)];
        steps[0].move_s = 3_600;
        steps[1].base_setup_s = 1_800;
        b.make(&pump, 1, steps, &[(&seal, one, 0), (&motor, one, 0)]);
        b.catalog.buy(&steel, 2);
        b.catalog.buy(&seal, 2);
        b.catalog.work_order(&motor, 5, 0, 1, None);
        b.catalog.work_order(&pump, 5, 1, 3, None);
        let mut plant = b.build(Opening {
            stock: vec![(steel.clone(), units(50)), (seal.clone(), units(50))],
            sales: vec![sale("1", &pump, 5, 9)],
            ..Opening::default()
        });
        for item in [&steel, &seal, &motor, &pump] {
            plant.make_whole(&item.item_id);
        }
        let mut rows = std::mem::take(&mut plant.catalog.supplies);
        for (row, id) in rows.iter_mut().zip(["W1", "W2"]) {
            row.id = ExtKey(id.into());
            row.durable_key = id.into();
        }
        let progress = [&motor, &pump].map(|node| untouched(&plant, node));
        Self {
            plant,
            motor,
            pump,
            rows,
            progress: progress.into(),
        }
    }

    /// Loads the orders and returns the reasons of those that cannot start.
    fn load(&mut self) -> Vec<String> {
        let basis = self.plant.costs(&settings(10, &["base"]));
        let mut prepared = self.plant.prepare(&Options::default());
        prepared.inputs.open_orders.clone_from(&self.rows);
        let ids = self.rows.iter().map(|row| row.id.clone());
        let progress: BTreeMap<_, _> = ids.zip(self.progress.iter().cloned()).collect();
        let left = prepared
            .inputs
            .load_open_orders(&prepared.factory, &basis, &progress)
            .unwrap();
        self.plant.opening = prepared.inputs.opening;
        left.faults.into_iter().map(|fault| fault.reason).collect()
    }

    /// Loads both orders, which must be possible, and returns the pumps.
    fn pumps(&mut self) -> Job {
        assert_eq!(self.load(), Vec::<String>::new());
        self.plant.opening.jobs[1].1.clone()
    }

    /// Runs the plant and compares the books with the factory after each event.
    fn check_books(&self, options: &Options<'_>) {
        let basis = self.plant.costs(&settings(options.days, &["base"]));
        let mut ledger = Ledger::new(&basis, &self.plant.world()).unwrap();
        let prepared = self.plant.prepare(options);
        let mut planner = prepared.planner(NoWatch);
        let world = self.plant.run_with(options, &mut planner, &mut ledger);
        ledger.check(&world.unwrap()).unwrap();
    }
}

fn untouched(plant: &Plant, node: &PoolNodeKey) -> WorkProgress {
    let source = plant
        .catalog
        .sources
        .iter()
        .find(|row| row.item_id == node.item_id);
    let revision = source.unwrap().bom_revision_id.as_ref().unwrap();
    let bom = plant.catalog.boms.iter().find(|bom| bom.id == *revision);
    let route = &plant.schedule.operations[&sched_core::ExtKey(revision.0.clone())];
    let operations = route.iter().map(|step| OperationProgress {
        operation_yield_pct: units(100),
        posted_loss: Decimal::ZERO,
        line_number: step.line_number,
        bom_operation_id: Some(ExtKey(step.op_id.0.clone())),
        completed: Decimal::ZERO,
        finished: false,
        skipped: false,
        difference: None,
    });
    let parts = bom.unwrap().components.iter().map(|line| PartProgress {
        id: line.bom_operation_line_id.clone(),
        stored: None,
        factors: Some(sim_core::engine::PartUse {
            numerator: Decimal::ONE,
            denominator: Decimal::ONE,
            variable: line.variable_consumption,
            yield_factor: Decimal::ONE,
        }),
        node: PoolNodeKey {
            item_id: line.component_item_id.clone(),
            ..node.clone()
        },
        operation: Some(ExtKey(route[0].op_id.0.clone())),
        need_date: date(0),
        open_qty: units(5),
        used_qty: Decimal::ZERO,
        total_qty: units(5),
    });
    WorkProgress {
        facts: None,
        started: false,
        bom_revision_id: None,
        due_date: None,
        start_qty: units(5),
        from_bom: None,
        frozen_ids: Vec::new(),
        frozen: Vec::new(),
        operations: operations.collect(),
        parts: parts.collect(),
        stored: BTreeMap::new(),
        scheduled: BTreeMap::new(),
    }
}

/// M1 of the review: the parts of an order that loses all its units are a loss.
#[test]
fn an_order_with_old_parts_and_no_units_books_its_loss() {
    let mut orders = Orders::new();
    let seals = &mut orders.progress[1].parts[0];
    (seals.open_qty, seals.used_qty) = (Decimal::ZERO, units(5));
    assert_eq!(orders.pumps().lines[0].before, units(5));
    let events = losing(&[(&orders.motor, 1, 0, 5)], &Events::default());
    let options = Options {
        days: 20,
        release_days: 7,
        events: Some(&events),
        short_production: true,
        ..Options::default()
    };
    let run = orders.plant.run(&options);
    let empty = run
        .log
        .finished
        .iter()
        .find(|row| *row.2.node == orders.pump);
    assert_eq!(empty.unwrap().2.scrapped(), units(5));
    orders.check_books(&options);
}

/// M2 of the review: an expired source is no choice.
#[test]
fn an_expired_source_is_not_the_source_of_an_open_order() {
    let mut orders = Orders::new();
    let sources = &mut orders.plant.catalog.sources;
    let made = |row: &&mut mrp_core::ItemSource| {
        row.source_type == SourceType::Make && row.item_id == orders.pump.item_id
    };
    let valid = sources.iter_mut().find(made).unwrap();
    valid.priority = 2;
    let mut old = valid.clone();
    let id = valid.id.clone();
    old.id = ExtKey("old".into());
    old.priority = 1;
    old.expiration_date = Some(date(0).pred_opt().unwrap());
    sources.push(old);
    assert_eq!(orders.pumps().item_source_id, id);
}

/// M3, M4 and M5 of the review: the job has the values of the BOM, so other ones are a fault.
#[test]
fn an_order_with_other_values_than_the_bom_has_a_reason() {
    let mut orders = Orders::new();
    orders.progress[1].operations[1].difference = Some("another run rate".into());
    assert_eq!(
        orders.load(),
        ["its operation 20 has another run rate than the BOM"]
    );
    let mut orders = Orders::new();
    orders.progress[1].operations.clear();
    assert_eq!(orders.load(), ["it has no operations"]);
    let mut orders = Orders::new();
    let motors = &mut orders.progress[1].parts[1];
    (motors.open_qty, motors.total_qty) = (units(1), units(1));
    let reasons = orders.load();
    assert_eq!(reasons.len(), 1);
    assert!(
        reasons[0].ends_with("has another need than in the BOM"),
        "{reasons:?}"
    );
}

/// M5 of the review: the parts of a closed line that nobody took have no value.
#[test]
fn only_the_used_parts_are_in_the_opening_value() {
    let mut orders = Orders::new();
    let seals = &mut orders.progress[1].parts[0];
    (seals.open_qty, seals.used_qty) = (Decimal::ZERO, units(2));
    let job = orders.pumps();
    assert_eq!((job.lines[0].before, job.lines[0].taken), (units(2), true));
    orders.check_books(&Options::default());
}

/// M6 of the review: nobody worked on a bypassed operation, and the order goes on without it.
#[test]
fn a_bypassed_operation_has_no_work_and_no_value() {
    for skipped in [0, 1] {
        let mut orders = Orders::new();
        let step = &mut orders.progress[1].operations[skipped];
        step.skipped = true;
        let job = orders.pumps();
        assert!(job.operations.iter().all(|row| row.before_s == (0, 0)));
        let run = orders.plant.run(&Options::default());
        let work = run.work(&orders.pump);
        let hours: Vec<_> = work
            .iter()
            .map(|(n, from, to)| (*n, to.0 - from.0))
            .collect();
        if skipped == 0 {
            assert_eq!(hours, [(1, HOUR + 1_800)]);
        } else {
            // The order ends with its last work, as in the scheduler of the database.
            assert_eq!(hours, [(0, HOUR), (1, 0)]);
            assert_eq!(work[1].1, work[0].2);
        }
        orders.check_books(&Options::default());
    }
}

/// S1 of the review: the rest of a rounded unit is no finished work.
#[test]
fn a_unit_that_is_rounded_up_has_no_finished_work() {
    let mut orders = Orders::new();
    let row = &mut orders.rows[1];
    (row.remaining_qty, row.received_qty) = (units(1), units(3));
    row.start_qty = Some(units(5));
    let open = Decimal::new(125, 2);

    let job = orders.pumps();
    assert_eq!(job.start_qty, units(2));
    for (i, row) in job.operations.iter().enumerate() {
        assert_eq!((job.step(i).open, row.before_s), (open, (0, 0)));
    }
}

/// S2 of the review: MRP says whether somebody worked on the order.
#[test]
fn a_job_is_started_if_the_order_was_started() {
    let mut orders = Orders::new();
    orders.rows[1].started = true;
    let job = orders.pumps();
    assert!(job.lines.iter().all(|line| line.before.is_zero()));
    assert!(job.started_before);
    let run = orders.plant.run(&Options::default());
    let supplies = &run.plans[0].input.supplies;
    let started: Vec<_> = supplies.iter().map(|row| row.started).collect();
    assert_eq!(started, [false, true]);
}

/// S3 of the review: an operation without open units needs no setup.
#[test]
fn a_loss_of_all_open_units_leaves_no_setup() {
    let mut orders = Orders::new();
    for step in &mut orders.progress[1].operations {
        step.completed = units(3);
    }
    orders.load();
    let events = losing(&[(&orders.pump, 1, 0, 2)], &Events::default());
    let options = Options {
        events: Some(&events),
        ..Options::default()
    };
    let run = orders.plant.run(&options);
    let work = run.work(&orders.pump);
    let (operation, from, to) = work[1];
    assert_eq!((operation, to.0 - from.0), (1, 0));
    assert!(from > SchedTime(0));
    orders.check_books(&options);
}

/// The rule for a work order of a CSV file: the units that are neither built nor lost start at
/// the first operation, with the yield of a new order.
#[test]
fn an_order_with_only_its_units_starts_the_rest_at_the_first_operation() {
    // Good units, built, lost, yield, and the good units and the units that start.
    for (total, built, lost, yield_pct, good, start) in [
        (20, 8, 0, 100, 12, 12),
        (20, 8, 1, 100, 11, 11),
        // 25 units start for 20 good ones.
        (20, 0, 0, 80, 20, 25),
        (20, 10, 5, 80, 10, 10),
        (20, 10, 1, 80, 10, 12),
        (20, 10, 9, 80, 6, 6),
    ] {
        let mut orders = Orders::new();
        for source in &mut orders.plant.catalog.sources {
            if source.item_id == orders.pump.item_id {
                source.operation_yields = vec![units(yield_pct)];
            }
        }
        let row = &mut orders.rows[1];
        (row.remaining_qty, row.received_qty) = (units(total - built), units(built));
        orders.progress[1] = WorkProgress {
            from_bom: Some(units(lost)),
            ..WorkProgress::default()
        };
        let job = orders.pumps();
        assert_eq!((job.quantity, job.start_qty), (units(good), units(start)));
        for line in &job.lines {
            assert_eq!((line.needed, line.before), (units(start), Decimal::ZERO));
        }
        assert!(job.operations.iter().all(|row| row.done_qty.is_zero()));
    }
}

#[test]
fn opening_work_keeps_the_published_slot() {
    let mut orders = Orders::new();
    orders.progress[1].scheduled.insert(
        20,
        sim_core::open_orders::PublishedSlot {
            start_date: date(1),
            start: SchedTime(86400),
            end: SchedTime(90000),
            days: BTreeMap::from([(date(1), 3600)]),
        },
    );
    let job = orders.pumps();
    assert_eq!(job.operations[0].scheduled_start_at, None);
    assert_eq!(job.operations[1].scheduled_end_at, Some(SchedTime(90000)));
    assert_eq!(job.operations[1].scheduled[&date(1)], 3600);
}

#[test]
fn expected_loss_does_not_finish_work() {
    let mut orders = Orders::new();
    orders.rows[1].remaining_qty = units(171);
    orders.rows[1].start_qty = Some(units(200));
    let progress = &mut orders.progress[1];
    progress.start_qty = units(200);
    for part in &mut progress.parts {
        part.total_qty = units(200);
        part.open_qty = units(200);
    }
    progress.operations[0].operation_yield_pct = units(95);
    progress.operations[1].operation_yield_pct = units(90);
    orders.plant.catalog.sources[1].operation_yields = vec![units(95), units(90)];
    let job = orders.pumps();
    assert_eq!(job.operations[1].done_qty, Decimal::ZERO);
}

#[test]
fn copies_drive_waiting_work_and_posted_loss() {
    let mut orders = Orders::new();
    orders.plant.catalog.sources[1].operation_yields = vec![units(80), units(100)];
    orders.progress[1].operations[0].operation_yield_pct = units(95);
    let mut facts = orders.pumps().facts;
    facts.started = units(100);
    assert_eq!(facts.forecast().unwrap().steps[1].units, units(95));
    facts.steps[0].yield_pct = units(90);
    facts.steps[0].scrap = units(5);
    assert_eq!(facts.forecast().unwrap().steps[1].units, units(90));
    facts.started = units(200);
    facts.steps[0].scrap = Decimal::ZERO;
    facts.steps[0].yield_pct = units(95);
    assert_eq!(
        facts.forecast().unwrap().steps[1].units * units(360),
        units(68400)
    );
}

#[test]
fn firm_bench_needs_two_hundred_covers() {
    let mut orders = Orders::new();
    let row = &mut orders.rows[1];
    row.supply_type = mrp_core::SupplyType::FirmPlannedOrder;
    row.firm_planned_order_type = Some(mrp_core::OrderType::Work);
    row.remaining_qty = units(171);
    row.start_qty = Some(units(200));
    let id = orders.progress[1].parts[1].id.clone();
    orders.plant.routes.lines.get_mut(&id).unwrap().operation = 1;
    let line = orders
        .plant
        .catalog
        .boms
        .iter_mut()
        .flat_map(|b| &mut b.components)
        .find(|l| l.bom_operation_line_id == id)
        .unwrap();
    line.component_yield_pct = units(80);
    orders.progress[1] = WorkProgress {
        frozen: vec![units(95), units(90)],
        parts: orders.progress[1]
            .parts
            .iter()
            .enumerate()
            .map(|(i, p)| PartProgress {
                id: p.id.clone(),
                operation: orders.progress[1].operations[i].bom_operation_id.clone(),
                node: p.node.clone(),
                need_date: p.need_date,
                open_qty: units(200),
                total_qty: units(200),
                used_qty: Decimal::ZERO,
                stored: None,
                factors: Some(sim_core::engine::PartUse {
                    numerator: units(1),
                    denominator: units(1),
                    variable: false,
                    yield_factor: if i == 1 {
                        units(95) / units(100)
                    } else {
                        units(1)
                    },
                }),
            })
            .collect(),
        ..Default::default()
    };
    let job = orders.pumps();
    let cover = &job.lines[1];
    assert_eq!(cover.needed, units(200));
    let factors = cover.factors.as_ref().unwrap();
    assert_eq!(factors.need(units(190), true).unwrap(), units(200));
    assert_eq!(factors.need(units(171), true).unwrap(), units(180));
}

#[test]
fn open_bench_uses_the_units_expected_at_the_bench() {
    let mut orders = Orders::new();
    orders.rows[1].remaining_qty = units(171);
    orders.rows[1].start_qty = Some(units(200));
    let order = &mut orders.progress[1];
    order.start_qty = units(200);
    for line in &mut order.parts {
        line.open_qty = units(200);
        line.total_qty = units(200);
    }
    let line = &mut order.parts[1];
    line.factors.as_mut().unwrap().yield_factor = Decimal::new(95, 2);
    line.operation = order.operations[1].bom_operation_id.clone();
    orders
        .plant
        .routes
        .lines
        .get_mut(&line.id)
        .unwrap()
        .operation = 1;
    order.operations[0].operation_yield_pct = units(95);
    order.operations[1].operation_yield_pct = units(90);
    assert_eq!(orders.pumps().lines[1].planned, units(200));
}

#[test]
fn factory_finishes_with_copied_loss_and_credits_posted_scrap() {
    for (pct, posted, good) in [(95, 0, 95), (90, 5, 90)] {
        let mut orders = Orders::new();
        orders.plant.catalog.sources[1].operation_yields = vec![units(80), units(100)];

        let starts = units(100 - posted);
        let good = units(good);
        orders.rows[1].start_qty = Some(starts);
        orders.rows[1].remaining_qty = good;
        let progress = &mut orders.progress[1];
        progress.start_qty = units(100);
        progress.started = posted > 0;
        progress.operations[0].operation_yield_pct = units(pct);
        progress.operations[0].posted_loss = units(posted);
        for part in &mut progress.parts {
            part.total_qty = units(100);
            part.open_qty = units(100);
            orders
                .plant
                .opening
                .stock
                .push((part.node.clone(), units(100)));
        }
        orders.pumps();
        let run = orders.plant.run(&Options {
            days: 12,
            ..Options::default()
        });
        let (_, _, job, output) = run
            .log
            .finished
            .iter()
            .find(|(_, _, job, _)| *job.node == orders.pump)
            .unwrap();
        assert_eq!((job.units_at(1), *output), (good, good));
        assert_eq!(job.scrapped(), units(5));
    }
}

#[test]
fn partial_output_scales_posted_scrap() {
    let mut orders = Orders::new();
    for row in &mut orders.plant.catalog.policies {
        row.whole_units = false;
    }
    for row in &mut orders.plant.catalog.sources {
        row.whole_units = false;
    }
    let row = &mut orders.rows[1];
    row.remaining_qty = units(45);
    row.received_qty = units(45);
    row.start_qty = Some(units(95));
    let progress = &mut orders.progress[1];
    progress.started = true;
    progress.start_qty = units(100);
    for part in &mut progress.parts {
        part.total_qty = units(100);
        part.open_qty = units(100);
    }
    progress.operations[0].posted_loss = units(5);
    progress.operations[0].operation_yield_pct = units(90);
    let job = orders.pumps();
    assert_eq!(job.step(1).units, units(45));
    assert_eq!(job.operations[1].done_qty, Decimal::ZERO);
}

#[test]
fn issued_job_keeps_rounded_product() {
    let mut orders = Orders::new();
    orders.rows[1].remaining_qty = units(30);
    orders.rows[1].start_qty = Some(units(100));
    let progress = &mut orders.progress[1];
    progress.started = true;
    progress.start_qty = units(100);
    for part in &mut progress.parts {
        part.total_qty = units(100);
        part.open_qty = Decimal::ZERO;
        part.used_qty = units(100);
    }
    progress.operations[0].operation_yield_pct = units(90);
    progress.operations[1].operation_yield_pct = Decimal::new(33333333, 6);
    orders.pumps();
    let run = orders.plant.run(&Options {
        days: 12,
        ..Options::default()
    });
    assert_eq!(
        run.log
            .finished
            .iter()
            .find(|r| *r.2.node == orders.pump)
            .unwrap()
            .3,
        units(30)
    );
}

#[test]
fn one_built() {
    let mut orders = Orders::new();
    for row in &mut orders.plant.catalog.policies {
        row.whole_units = false;
    }
    for row in &mut orders.plant.catalog.sources {
        row.whole_units = false;
    }
    let row = &mut orders.rows[1];
    row.remaining_qty = units(89);
    row.received_qty = units(1);
    row.start_qty = Some(units(100));
    let progress = &mut orders.progress[1];
    progress.started = true;
    progress.start_qty = units(100);
    for part in &mut progress.parts {
        part.total_qty = units(100);
        part.open_qty = units(100);
    }
    progress.operations[0].posted_loss = units(0);
    progress.operations[0].operation_yield_pct = units(90);
    let job = orders.pumps();
    assert_eq!(job.step(1).units, units(89));
    assert_eq!(job.operations[1].done_qty, Decimal::ZERO);
}

#[test]
fn bench_loss() {
    let mut orders = Orders::new();
    for row in &mut orders.plant.catalog.policies {
        row.whole_units = false;
    }
    for row in &mut orders.plant.catalog.sources {
        row.whole_units = false;
    }
    let row = &mut orders.rows[1];
    row.remaining_qty = units(85);
    row.received_qty = units(0);
    row.start_qty = Some(units(95));
    let progress = &mut orders.progress[1];
    progress.started = true;
    progress.start_qty = units(100);
    for part in &mut progress.parts {
        part.total_qty = units(100);
        part.open_qty = units(100);
    }
    progress.operations[1].posted_loss = units(5);
    progress.operations[0].operation_yield_pct = units(90);
    let job = orders.pumps();
    assert_eq!(job.step(1).units, units(85));
    assert_eq!(job.operations[1].done_qty, Decimal::ZERO);
}

#[test]
fn complete_press() {
    let mut orders = Orders::new();
    for row in &mut orders.plant.catalog.policies {
        row.whole_units = false;
    }
    for row in &mut orders.plant.catalog.sources {
        row.whole_units = false;
    }
    let row = &mut orders.rows[1];
    row.remaining_qty = units(90);
    row.received_qty = units(0);
    row.start_qty = Some(units(100));
    let progress = &mut orders.progress[1];
    progress.started = true;
    progress.start_qty = units(100);
    for part in &mut progress.parts {
        part.total_qty = units(100);
        part.open_qty = units(100);
    }
    progress.operations[0].posted_loss = units(0);
    progress.operations[0].operation_yield_pct = units(90);
    progress.operations[0].finished = true;
    let mut facts = orders.pumps().facts;
    facts.steps.push(facts.steps[1].clone());
    facts.steps[1].yield_pct = Decimal::new(66_666667, 6);
    facts.steps[0].finished = false;
    let planned = facts.forecast().unwrap();
    assert_eq!((planned.steps[2].units * units(360)).ceil(), units(21600));
    facts.steps[0].finished = true;
    facts.steps[0].scrap = units(10);
    let work = facts.forecast().unwrap();
    assert_eq!(work.steps[0].input, units(100));
    assert_eq!(work.steps[1].units, units(90));
    assert_eq!((work.steps[2].units * units(360)).ceil(), units(21601));
}

#[test]
fn exact_bench_delivers_surplus() {
    let mut orders = Orders::new();
    orders.plant.opening.sales = vec![sale("1", &orders.pump, 90, 9)];
    orders.rows[1].remaining_qty = units(90);
    orders.rows[1].start_qty = Some(units(100));
    let progress = &mut orders.progress[1];
    progress.start_qty = units(100);
    progress.operations[0].finished = true;
    progress.operations[0].operation_yield_pct = units(90);
    for line in &mut progress.parts {
        line.open_qty = Decimal::ZERO;
        line.total_qty = units(100);
        line.used_qty = units(100);
    }
    orders.pumps();
    let result = orders.plant.run(&Options {
        days: 12,
        ..Options::default()
    });
    let (_, _, job, good) = result
        .log
        .finished
        .iter()
        .find(|r| *r.2.node == orders.pump)
        .unwrap();
    assert_eq!(
        (job.operations[1].scrapped, *good),
        (Decimal::ZERO, units(100))
    );
    // Ninety went to the sale. The ten extra are free.
    assert_eq!(result.world.stock().balance(&orders.pump).free(), units(10));
}
