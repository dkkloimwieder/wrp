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
        line_number: step.line_number,
        bom_operation_id: Some(ExtKey(step.op_id.0.clone())),
        open_qty: units(5),
        skipped: false,
        difference: None,
    });
    let parts = bom.unwrap().components.iter().map(|line| PartProgress {
        item: line.component_item_id.0.clone(),
        node: PoolNodeKey {
            item_id: line.component_item_id.clone(),
            ..node.clone()
        },
        operation: 0,
        bom_operation_line_id: Some(line.bom_operation_line_id.clone()),
        need_date: date(0),
        open_qty: units(5),
        used_qty: Decimal::ZERO,
        total_qty: units(5),
    });
    WorkProgress {
        started: false,
        bom_revision_id: None,
        due_date: None,
        start_qty: units(5),
        from_bom: None,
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
        (step.open_qty, step.skipped) = (Decimal::ZERO, true);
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
    for step in &mut orders.progress[1].operations {
        step.open_qty = open;
    }
    let job = orders.pumps();
    assert_eq!(job.start_qty, units(2));
    for row in &job.operations {
        assert_eq!((row.open_units(units(2)), row.before_s), (open, (0, 0)));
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
        step.open_qty = units(2);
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
                source.yield_pct = units(yield_pct);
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
