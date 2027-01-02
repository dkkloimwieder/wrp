//! Scrap at each operation, and what a smaller order does to its parts and to its neighbors.
//!
//! The names of the tests have the numbers of the list in the design.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::BTreeSet;

use common::losses::{finished, losing, rate, taken};
use common::random_plant::{plant, stress, whole_plant, with_capacity};
use common::{HOUR, Options, Plant, PlantBuilder, hour, units};
use mrp_core::{PoolNodeKey, SupplyType};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sim_core::engine::{PartUse, Planner, RandomEvents};
use sim_core::fixture::{purchase, sale};
use sim_core::planner::NoWatch;
use sim_core::random::Trial;
use sim_core::settings::{Events, Range};
use sim_core::world::{Opening, OperationStatus};

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// The use of parts is random, but it has no change.
fn part_use_of_zero() -> Events {
    Events {
        variable_consumption_pct: Some(Range::normal(units(0), units(0))),
        ..Events::default()
    }
}

/// Ten hours a day, two operations of ten hours, and two parts for each unit at the second one.
fn two_operations() -> (Plant, [PoolNodeKey; 2]) {
    gear(false)
}

fn gear(plate: bool) -> (Plant, [PoolNodeKey; 2]) {
    let mut b = PlantBuilder::new(60);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, &[(0, 10 * HOUR)], &[]);
    let steps = vec![rate(10, "M1", 10), rate(20, "M1", 10)];
    let mut parts = vec![(&p, units(2), 1)];
    if plate {
        parts.push((&p, units(1), 0));
    }
    b.make(&a, 1, steps, &parts);
    b.catalog.buy(&p, 2);
    let mut plant = b.build(Opening {
        stock: vec![(p.clone(), units(200))],
        sales: vec![sale("1", &a, 100, 1)],
        ..Opening::default()
    });
    for item in [&a, &p] {
        plant.make_whole(&item.item_id);
    }
    plant.catalog.boms[0].components[0].variable_consumption = true;
    (plant, [a, p])
}

#[test]
fn row_11_later_operations_work_on_fewer_units_and_take_fewer_parts() {
    let (plant, [a, p]) = two_operations();
    for events in [Events::default(), part_use_of_zero()] {
        let events = losing(&[(&a, 1, 0, 8)], &events);
        let run = plant.run(&Options {
            days: 3,
            events: Some(&events),
            ..Options::default()
        });
        let id = run.log.started[0].job;
        let first = run.log.started.iter().filter(|row| row.job == id);
        let run_s: Vec<_> = first.map(|row| row.run.run_s).collect();
        assert_eq!(run_s, [36_000, 33_120]);
        // The plan and the schedule of the next day know the loss.
        let next = run.plan_of(1);
        let supplies = next.input.supplies.iter();
        let jobs: Vec<_> = supplies
            .filter(|row| row.supply_type == SupplyType::WorkOrder)
            .map(|row| (row.remaining_qty, row.start_qty))
            .collect();
        assert_eq!(jobs, [(units(92), None)]);
        let needs = next.input.demands.iter().filter(|row| row.node == p);
        let needs: Vec<_> = needs.map(|row| row.quantity).collect();
        assert_eq!(needs, [units(184)]);
        let work = &next.sched_input().orders[0];
        assert_eq!(work.quantity, units(92));
        assert_eq!(work.operations[0].remaining_qty, units(92));
        // MRP makes the missing units one time. The free parts are enough for them.
        assert_eq!(next.ordered(&a), units(8));
        assert_eq!(next.ordered(&p), units(0));

        let mut used: Vec<_> = taken(&run, &p).iter().map(|row| row.1).collect();
        used.sort();
        assert_eq!(used, [units(16), units(184)]);
        let done = run.log.finished.iter().find(|row| row.1 == id);
        let (_, _, job, good) = done.unwrap();
        assert_eq!(*good, units(92));
        assert_eq!(
            (job.start_qty, job.planned_start_qty),
            (units(100), units(100))
        );
        assert_eq!(
            (
                job.quantity,
                job.quantity < job.facts.promised - job.facts.built,
                job.units()
            ),
            (units(92), true, units(92))
        );
        assert_eq!([0, 1, 2].map(|k| job.units_at(k)), [100, 92, 92].map(units));
        assert_eq!(
            (job.lines[0].needed, job.lines[0].units),
            (units(184), units(92))
        );
        assert_eq!(run.log.scrapped, [(hour(0, 10), id, units(8))]);
        assert_eq!(run.log.reduced.len(), 1);
    }
}

/// A late job needs days and hours only for the units that are left.
#[test]
fn row_11_a_late_job_counts_the_work_of_its_units() {
    for capacity in [false, true] {
        let mut b = PlantBuilder::new(120);
        let [a, p] = ["A", "P"].map(|name| b.item(name));
        b.station("M1", &a.site_location_id, &[(0, 10 * HOUR)], &[]);
        // With capacity, the lot must fit before its sale. Then its booked days are over.
        let (per_hour, day) = if capacity { (10, 2) } else { (1, 1) };
        let steps = vec![rate(10, "M1", 10), rate(20, "M1", per_hour)];
        b.make(&a, 1, steps, &[(&p, units(1), 1)]);
        b.catalog.buy(&p, 9);
        let mut plant = b.build(Opening {
            // The second operation waits for its parts until day 6.
            purchases: vec![purchase("1", &p, 100, 6)],
            sales: vec![sale("1", &a, 100, day)],
            ..Opening::default()
        });
        for item in [&a, &p] {
            plant.make_whole(&item.item_id);
        }
        if capacity {
            with_capacity(&mut plant);
        }
        let events = losing(&[(&a, 1, 0, 60)], &Events::default());
        let run = plant.run(&Options {
            days: 5,
            events: Some(&events),
            ..Options::default()
        });
        assert_eq!(run.log.scrapped.len(), 1);
        for day in 2..5 {
            let input = &run.plan_of(day).input;
            let supplies = input.supplies.iter();
            let mut jobs = supplies.filter(|row| row.supply_type == SupplyType::WorkOrder);
            let job = jobs
                .find(|row| row.id == run.log.started[0].job.key())
                .unwrap();
            assert_eq!(job.remaining_qty, units(40));
            if !capacity {
                // 40 units take 40 hours, which end three days after the present one.
                assert_eq!(job.remaining_run_days, Some(3), "day {day}");
            }
            if let Some(capacity) = &input.capacity {
                // 40 units need four hours. The late lot for the lost units books none.
                let work = capacity
                    .existing_orders
                    .iter()
                    .flat_map(|row| &row.operations);
                let work: i64 = work.map(|row| row.remaining_s).sum();
                let past: i64 = capacity.past_open_s.values().sum();
                assert_eq!((work, past), (0, 4 * HOUR), "day {day}");
            }
        }
    }
}

#[test]
fn row_11_the_planned_loss_is_used_first() {
    // 106 units start for 100 good ones.
    for (lost, quantity, reduced) in [(3, 100, false), (6, 100, false), (8, 98, true)] {
        let (mut plant, [a, p]) = two_operations();
        plant.opening.stock = vec![(p.clone(), units(400))];
        let makes = plant.catalog.sources.iter_mut();
        for source in makes.filter(|row| row.item_id == a.item_id) {
            source.operation_yields = vec![units(100), units(95)];
        }
        let events = losing(&[(&a, 1, 0, lost)], &Events::default());
        let run = plant.run(&Options {
            days: 3,
            events: Some(&events),
            ..Options::default()
        });
        let (job, good) = finished(&run, &a)[0];
        assert_eq!((job.start_qty, good), (units(106), units(106 - lost)));
        assert_eq!(
            (
                job.quantity,
                job.quantity < job.facts.promised - job.facts.built
            ),
            (units(quantity), reduced)
        );
        // The parts follow the units in work and not the good units.
        assert_eq!(taken(&run, &p)[0].1, units(2 * (106 - lost)));
        assert_eq!(run.log.reduced.len(), usize::from(reduced));
    }
}

#[test]
fn row_11_the_need_of_fewer_units_rounds_once() {
    let part = |numerator: &str, denominator: i64, survival: &str| PartUse {
        numerator: decimal(numerator),
        denominator: units(denominator),
        variable: false,
        yield_factor: decimal(survival),
    };
    for (part, started, whole, need) in [
        (part("0.5", 1, "1"), 3, true, "2"),
        (part("0.5", 1, "1"), 2, true, "1"),
        (part("0.1", 1, "1"), 95, true, "10"),
        (part("0.1", 1, "1"), 91, true, "10"),
        (part("0.1", 1, "1"), 90, true, "9"),
        (part("0.01", 1, "1"), 101, true, "2"),
        (part("0.01", 1, "1"), 100, true, "1"),
        (part("2", 1, "1"), 99, true, "198"),
        (part("1.632", 1, "0.8"), 92, true, "188"),
        (part("1.632", 1, "0.8"), 92, false, "187.68"),
        (part("1", 3, "1"), 1, false, "0.333333"),
        (part("1", 1, "1"), 0, true, "0"),
        // Six decimal places cannot show this need, so it is the smallest quantity.
        (part("0.0000001", 1, "1"), 1, false, "0.000001"),
        (part("0.0000001", 1, "1"), 1, true, "1"),
    ] {
        let found = part.need(units(started), whole).unwrap();
        assert_eq!(found, decimal(need), "{part:?} for {started}");
    }
}

#[test]
fn row_11_the_need_of_all_units_is_the_planned_one() {
    let (mut lines, mut below, mut whole) = (0, 0, 0);
    for seed in 0..40 {
        let (mut plant, options) = if seed % 2 == 0 {
            whole_plant(seed)
        } else {
            plant(seed)
        };
        // Its parts then belong to the jobs that use it.
        let policies = plant.catalog.policies.iter_mut();
        for policy in policies.filter(|row| row.item_id.0 == "B") {
            policy.phantom = true;
        }
        let sources = plant.catalog.sources.iter_mut();
        for source in sources.filter(|row| row.item_id.0 == "B") {
            source.operation_yields = vec![units(100)];
        }
        let run = plant.run(&options);
        let prepared = plant.prepare(&options);
        let planner = prepared.planner(NoWatch);
        let whole_items = plant.whole_items();
        for lot in run.plans.iter().flat_map(|plan| &plan.plan.lots) {
            for line in &lot.lines {
                let part = planner.part_use(&lot.item_source_id, &line.path).unwrap();
                let is_whole = whole_items.contains(&line.node.item_id);
                let need = part.need(lot.start_qty, is_whole).unwrap();
                assert_eq!(need, line.quantity, "{line:?}");
                lines += 1;
                below += usize::from(line.path.len() > 1);
                whole += usize::from(is_whole);
            }
        }
    }
    println!("{lines} parts, {below} below a phantom, {whole} whole");
    assert!(lines > 1_000 && below > 100 && whole > 300);
}

#[test]
fn row_14_with_order_scope_a_later_loss_frees_no_part() {
    let (plant, [a, p]) = two_operations();
    let events = losing(&[(&a, 1, 0, 8)], &Events::default());
    let run = plant.run(&Options {
        days: 3,
        scope: MaterialScope::Order,
        events: Some(&events),
        ..Options::default()
    });
    assert_eq!(taken(&run, &p)[0], (hour(0, 0), units(200)));
    let (job, good) = finished(&run, &a)[0];
    assert_eq!(good, units(92));
    assert_eq!(job.lines[0].units, units(100));
    // The new units need new parts.
    assert_eq!(run.plan_of(1).ordered(&p), units(16));
}

#[test]
fn row_13_a_job_without_units_ends_at_once() {
    // A gate needs one A, and its job is real before A is made.
    for scope in [MaterialScope::Operation, MaterialScope::Order] {
        let mut b = PlantBuilder::new(60);
        let [gate, a, p] = ["G", "A", "P"].map(|name| b.item(name));
        b.station("M1", &a.site_location_id, &[(0, 10 * HOUR)], &[]);
        b.station("M2", &a.site_location_id, &[(0, 10 * HOUR)], &[]);
        let steps = vec![rate(10, "M1", 10), rate(20, "M1", 10)];
        b.make(&a, 1, steps, &[(&p, units(2), 1)]);
        b.make(&gate, 1, vec![rate(10, "M2", 10)], &[(&a, units(1), 0)]);
        b.catalog.buy(&p, 2);
        let plant = b.build(Opening {
            stock: vec![(p.clone(), units(200))],
            sales: vec![sale("1", &gate, 100, 2)],
            ..Opening::default()
        });
        let events = losing(&[(&a, 1, 0, 100)], &Events::default());
        let run = plant.run(&Options {
            days: 8,
            release_days: 7,
            scope,
            events: Some(&events),
            ..Options::default()
        });
        let (job, good) = finished(&run, &a)[0];
        assert_eq!(
            (good, job.quantity, job.units()),
            (units(0), units(0), units(0))
        );
        assert_eq!(run.log.finished[0].0, hour(0, 10));
        assert_eq!(job.operations[1].status, OperationStatus::Waiting);
        // The second operation never ran and took nothing.
        let next = run.plan_of(1);
        let used = if scope == MaterialScope::Order {
            200
        } else {
            0
        };
        assert_eq!(next.ordered(&p), units(used));
        // The gate waits with all its units until the others are made again.
        assert_eq!(next.ordered(&a), units(100));
        assert_eq!(next.ordered(&gate), units(0));
        let made = finished(&run, &gate);
        assert_eq!(made.len(), 1);
        assert_eq!((made[0].0.quantity, made[0].1), (units(100), units(100)));
        assert!(made[0].0.quantity == made[0].0.facts.promised);
        assert!(run.shipped(0).is_some());
    }
}

#[test]
fn row_28_the_switch_applies_to_bought_and_made_parts() {
    // Ten units of A need ten made M and ten bought P. Both lines lose one part in six.
    let mut b = PlantBuilder::new(60);
    let [a, m, p] = ["A", "M", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, &[(0, 10 * HOUR)], &[]);
    let parts = [(&m, units(1), 0), (&p, units(1), 0)];
    b.make(&a, 0, vec![rate(10, "M1", 100)], &parts);
    b.make(&m, 0, vec![rate(10, "M1", 100)], &[]);
    b.catalog.buy(&p, 2);
    let mut plant = b.build(Opening {
        stock: vec![(m.clone(), units(100)), (p.clone(), units(100))],
        sales: vec![sale("1", &a, 10, 0)],
        ..Opening::default()
    });
    for bom in &mut plant.catalog.boms {
        for line in &mut bom.components {
            line.component_yield_pct = decimal("83.333333");
        }
    }
    let more = Events {
        variable_consumption_pct: Some(Range::normal(units(50), units(50))),
        ..Events::default()
    };
    for (events, enabled, of_made, of_bought) in [
        (None, true, 12, 12),
        (Some(more.clone()), false, 12, 18),
        (Some(more), true, 18, 18),
    ] {
        for line in &mut plant.catalog.boms[0].components {
            line.variable_consumption = enabled || line.component_item_id == p.item_id;
        }
        let events =
            events.map(|events| RandomEvents::new(Trial { seed: 1, number: 1 }, &events).unwrap());
        let run = plant.run(&Options {
            days: 1,
            events: events.as_ref(),
            ..Options::default()
        });
        assert_eq!(taken(&run, &m), [(hour(0, 0), units(of_made))]);
        assert_eq!(taken(&run, &p), [(hour(0, 0), units(of_bought))]);
    }
}

/// Test 30 of the design for scrap at each operation: no unit is lost or counted twice.
#[test]
fn row_30_started_units_are_good_or_scrapped() {
    let (mut middle, mut empty) = (Decimal::ZERO, 0);
    for seed in 0..60 {
        let (mut plant, mut options) = if seed % 2 == 0 {
            whole_plant(seed)
        } else {
            plant(seed)
        };
        if seed % 3 == 0 {
            with_capacity(&mut plant);
        }
        let mut losses = stress(&mut plant);
        losses.random_scrap_pct = Some(Range::normal(units(50), units(500)));
        for source in &mut plant.catalog.sources {
            source.operation_yields.reverse();
        }
        let events = RandomEvents::new(Trial { seed, number: 1 }, &losses).unwrap();
        options.events = Some(&events);
        let run = plant.run(&options);
        for (_, id, job, good) in &run.log.finished {
            assert_eq!(job.start_qty, *good + job.scrapped(), "{id:?}");
            assert!(job.quantity <= *good, "{id:?}: {job:?}");
            let told = run.log.scrapped.iter().filter(|row| row.1 == *id);
            assert_eq!(told.map(|row| row.2).sum::<Decimal>(), job.scrapped());
            let last = job.operations.last().unwrap();
            middle += job.scrapped() - last.scrapped;
            empty += usize::from(last.status == OperationStatus::Waiting);
        }
        // Each order tells one time that it got smaller.
        let told: BTreeSet<_> = run.log.reduced.iter().map(|row| row.1).collect();
        assert_eq!(told.len(), run.log.reduced.len());
        // The units of open jobs are the ones that MRP and the scheduler see.
        for plan in &run.plans {
            for row in &plan.input.supplies {
                if let Some(start) = row.start_qty {
                    assert!(start > row.remaining_qty, "{row:?}");
                }
            }
        }
    }
    println!("{middle} units lost before the last operation, {empty} jobs without the last one");
    assert!(middle > units(100) && empty > 0);
}

#[test]
fn s1_each_operation_loses_its_planned_units() {
    let (mut plant, [a, p]) = two_operations();
    plant.opening.sales = vec![sale("1", &a, 171, 6)];
    plant.opening.stock = vec![(p, units(380))];
    plant.catalog.sources[0].operation_yields = vec![units(95), units(90)];
    plant.catalog.boms[0].components[0].operation_index = 1;
    let run = plant.run(&Options {
        days: 9,
        ..Options::default()
    });
    let losses: Vec<_> = run.log.scrapped.iter().map(|row| row.2).collect();
    assert_eq!(losses, [units(10), units(19)]);
    assert_eq!(run.log.finished[0].3, units(171));
}

#[test]
fn a_plan_without_loss_does_not_change_stored_yields() {
    let (mut plant, [a, p]) = two_operations();
    plant.opening.sales = vec![sale("1", &a, 100, 6)];
    plant.opening.stock = vec![(p.clone(), units(400))];
    plant.catalog.sources[0].operation_yields = vec![units(90), units(80)];
    plant.catalog.boms[0].components[0].component_yield_pct = units(75);
    let options = Options {
        days: 9,
        replan_days: 9,
        ..Options::default()
    };
    let mut prepared = plant.prepare(&options);
    let snapshot = &mut prepared.inputs.snapshot;
    snapshot.sources[0].operation_yields = vec![units(100); 2];
    snapshot.boms[0].components[0].component_yield_pct = units(100);
    let run = plant.run_prepared(&prepared, &options);
    let job = &run.log.finished[0].2;
    assert_eq!(job.start_qty, units(100));
    assert_eq!(job.operations[0].scrapped, units(10));
    assert_eq!(job.operations[1].scrapped, units(18));
    assert_eq!(run.log.finished[0].3, units(72));
    assert_eq!(taken(&run, &p)[0].1, units(240));
}

#[test]
fn m5_keeps_fractional_work_until_output() {
    let (mut plant, [a, p]) = two_operations();
    plant.opening.sales = vec![sale("1", &a, 10, 3)];
    plant.opening.stock = vec![(p, units(12))];
    let cover = &mut plant.catalog.boms[0].components[0];
    cover.operation_index = 1;
    cover.quantity_per_unit = units(1);
    cover.component_yield_pct = units(95);
    plant.catalog.sources[0].operation_yields = vec![units(95), units(90)];
    let run = plant.run(&Options {
        days: 6,
        ..Options::default()
    });
    let (_, _, job, good) = &run.log.finished[0];
    assert_eq!(job.units_at(1), decimal("11.4"));
    assert_eq!(job.lines[0].needed, units(12));
    let seconds = match &job.operations[1].status {
        OperationStatus::Done(step) => Some(step.run_s),
        _ => None,
    };
    assert_eq!((seconds, *good), (Some(4104), units(10)));
}

#[test]
fn fractional_promise_survives_intermediate_work() {
    let (mut plant, [a, _]) = two_operations();
    for row in &mut plant.catalog.policies {
        row.whole_units = false;
    }
    for row in &mut plant.catalog.sources {
        row.whole_units = false;
    }
    plant.opening.sales = vec![sale("1", &a, 10, 3)];
    plant.catalog.sources[0].operation_yields = vec![units(95), units(100)];
    let run = plant.run(&Options {
        days: 6,
        ..Options::default()
    });
    let (_, _, job, good) = &run.log.finished[0];
    assert_eq!(job.start_qty, decimal("10.526316"));
    assert_eq!(job.units_at(1), decimal("10.0000002"));
    assert_eq!(*good, decimal("10.000001"));
}

#[test]
fn extra_parts_come_from_free_stock_or_wait_for_a_delivery() {
    for scope in [MaterialScope::Operation, MaterialScope::Order] {
        for late in [false, true] {
            let (mut plant, [a, p]) = two_operations();
            plant.opening.sales = vec![sale("1", &a, 80, 1)];
            for source in plant
                .catalog
                .sources
                .iter_mut()
                .filter(|s| s.item_id == a.item_id)
            {
                source.operation_yields = vec![units(80), units(100)];
            }
            if late {
                plant.opening.stock = vec![(p.clone(), units(160))];
                plant.opening.purchases = vec![purchase("rest", &p, 38, 3)];
            }
            let events = losing(&[(&a, 1, 0, 1)], &Events::default());
            let run = plant.run(&Options {
                days: 6,
                replan_days: 6,
                scope,
                events: Some(&events),
                ..Options::default()
            });
            let issues = taken(&run, &p);
            let day = if late { 3 } else { 1 };
            let expected = if scope == MaterialScope::Order {
                vec![(hour(0, 0), units(160)), (hour(day, 0), units(38))]
            } else {
                vec![(hour(day, 0), units(198))]
            };
            assert_eq!(issues, expected);
            assert_eq!(finished(&run, &a)[0].1, units(99));
        }
    }
}

#[test]
fn s2_to_s7_factory_draws() {
    use sim_core::random::Distribution::{Even, Normal};
    for (name, press, scrap, variable, low, high, mean) in [
        ("S2", 95, Some((-40, 40)), None, 6, 14, "10"),
        ("S3", 95, Some((0, 80)), None, 10, 18, "14"),
        ("S4", 100, Some((-100, 200)), None, 0, 0, "0"),
        ("S5", 100, Some((-40, 40)), None, 196, 204, "200"),
        ("S6", 100, None, Some((10, 10)), 220, 220, "220"),
        ("S7", 100, Some((40, 40)), Some((10, 10)), 224, 225, "224.4"),
        ("both", 95, Some((-40, 40)), Some((-10, 10)), 0, 0, "0"),
    ] {
        let both = name == "both";
        let cover = low >= 196;
        let (mut plant, [a, p]) = gear(both);
        plant.opening.sales = vec![sale(
            "1",
            &a,
            if both {
                171
            } else if press == 95 || cover {
                190
            } else {
                200
            },
            6,
        )];
        plant.opening.stock = vec![(p.clone(), units(400))];
        plant.catalog.sources[0].operation_yields =
            vec![units(press), units(if both { 90 } else { 100 })];
        let line = &mut plant.catalog.boms[0].components[0];
        line.operation_index = 1;
        line.quantity_per_unit = units(1);
        line.component_yield_pct = units(95);
        line.variable_consumption = variable.is_some();
        if both {
            let plate = &mut plant.catalog.boms[0].components[1];
            plate.operation_index = 0;
            plate.variable_consumption = false;
            plate.component_yield_pct = units(80);
            plant.opening.stock = vec![(p.clone(), units(600))];
        }
        for distribution in [Even, Normal] {
            let range = |(l, h)| Range {
                low: units(l),
                high: units(h),
                distribution,
            };
            let events = Events {
                random_scrap_pct: scrap.map(range),
                variable_consumption_pct: variable.map(range),
                ..Events::default()
            };
            let mut min = units(500);
            let mut max = units(0);
            let mut sum = units(0);
            let mut losses = units(0);
            let mut bench = units(0);
            let mut plates = units(0);
            let draws = if low == high && !both { 32 } else { 1024 };
            for number in 1..=draws {
                let draws = RandomEvents::new(Trial { seed: 6631, number }, &events).unwrap();
                let run = plant.run(&Options {
                    days: 9,
                    replan_days: 9,
                    events: Some(&draws),
                    ..Options::default()
                });
                let job = &run.log.finished[0].2;
                let loss = job.operations[0].scrapped;
                let issues = taken(&run, &p);
                let used = issues.last().unwrap().1;
                assert!(loss.is_integer() && used.is_integer());
                let second = job.operations[1].scrapped;
                if both {
                    let plate = issues[0].1;
                    assert!(plate.is_integer() && (units(230)..=units(270)).contains(&plate));
                    let input = units(200) - loss;
                    assert!(
                        second.is_integer()
                            && ((input * decimal("0.06")).floor()
                                ..=(input * decimal("0.14")).ceil())
                                .contains(&second)
                    );
                    plates += plate;
                    bench += second;
                } else {
                    assert_eq!(second, Decimal::ZERO);
                }
                let value = if both {
                    assert!((units(6)..=units(14)).contains(&loss));
                    let input = units(200) - loss;
                    assert!(
                        used >= (input
                            * decimal("0.9")
                            * (Decimal::ONE + decimal("0.6") / units(19)))
                        .floor()
                    );
                    assert!(
                        used <= (input
                            * decimal("1.1")
                            * (Decimal::ONE + decimal("1.4") / units(19)))
                        .ceil()
                    );
                    losses += loss;
                    used
                } else if cover {
                    used
                } else {
                    loss
                };
                if !both {
                    assert!(
                        (units(low)..=units(high)).contains(&value),
                        "{name} {value}"
                    );
                }
                min = min.min(value);
                max = max.max(value);
                sum += value;
            }
            let avg = sum / Decimal::from(draws);
            let lost = losses / Decimal::from(draws);
            eprintln!("{name} {distribution:?} {draws} {min} {max} {avg} press {lost}");
            if both {
                assert!((bench / Decimal::from(draws) - units(19)).abs() < decimal("0.5"));
                assert!((plates / Decimal::from(draws) - units(250)).abs() < units(2));
                assert!((lost - units(10)).abs() < decimal("0.3"));
                assert!((avg - units(200)).abs() < units(2));
            } else {
                assert!((avg - decimal(mean)).abs() < decimal("0.3"));
            }
        }
    }
}
