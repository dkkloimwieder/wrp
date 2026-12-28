//! Conditions: lead times, setup times and sales that differ from the stored data.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use chrono::NaiveDate;
use common::losses::{self, losing, rate};
use common::random_plant::{self, DAYS, all_variants, plant};
use common::{HOUR, Options, Planned, Plant, PlantBuilder, Prepared, Run, hour, step, units};
use mrp_core::{
    CapacityDay, CapacityInput, CapacityOperation, DemandRef, ExtKey, PlanningSnapshot,
    PoolNodeKey, SourceType, WorkCenterCapacity,
};
use rust_decimal::Decimal;
use sched_core::{SchedTime, SetupFrom, SetupMatrixEntry};
use sim_core::conditions::{apply, factory, warnings};
use sim_core::engine::RandomEvents;
use sim_core::fixture::changes::release_changes;
use sim_core::fixture::follow::{follow_short, follow_with};
use sim_core::fixture::plant::{case_a, case_b, case_c, case_d};
use sim_core::fixture::{DAY_S, date, purchase, sale, settings};
use sim_core::input::{PlanningInputs, StartData};
use sim_core::matrix::matrix;
use sim_core::planner::Stage;
use sim_core::random::Trial;
use sim_core::report::report;
use sim_core::result::{SimulationResult, validate};
use sim_core::runner::{NoRunWatch, RunWatch, TrialId, run};
use sim_core::settings::{
    Change, Condition, Events, ItemSettings, Range, RunSettings, STORED_DATA,
};
use sim_core::world::Opening;

const ALL_DAY: &[(i64, i64)] = &[(0, DAY_S)];

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn percent<T>(text: &str) -> Option<Change<T>> {
    Some(Change::Percent(decimal(text)))
}

fn stored() -> Condition {
    Condition::new(STORED_DATA)
}

fn sales(text: &str) -> Condition {
    Condition {
        sales_qty: percent(text),
        ..stored()
    }
}

/// The inputs of a plant with the changes of a condition.
fn changed(plant: &Plant, condition: &Condition, seed: u64) -> PlanningInputs {
    let mut inputs = plant.prepare(&Options::default()).inputs;
    apply(&mut inputs, condition, seed).unwrap();
    inputs
}

/// The plant as one condition sees it, with all changes of its data.
fn prepared(plant: &Plant, condition: &Condition, options: &Options<'_>) -> Prepared {
    let mut prepared = plant.prepare(options);
    apply(&mut prepared.inputs, condition, 1).unwrap();
    let data = Arc::new(prepared.factory);
    prepared.factory = (*factory(&data, condition).unwrap()).clone();
    prepared.known_days = condition.known_days();
    prepared
}

/// A plan each day, unless the options say something else.
fn run_in(plant: &Plant, condition: &Condition, options: &Options<'_>) -> Run {
    let prepared = prepared(plant, condition, options);
    // The factory of the test has its own copy of the routes and the sales.
    let mut plant = plant.clone();
    plant.opening.clone_from(&prepared.inputs.opening);
    plant.schedule = prepared.factory.schedule.clone();
    plant.run_prepared(&prepared, options)
}

fn days(days: u32) -> Options<'static> {
    Options {
        days,
        ..Options::default()
    }
}

/// The lead times of the sources of one type.
fn leads(inputs: &PlanningInputs, source_type: SourceType) -> Vec<u32> {
    let rows = inputs.snapshot.sources.iter();
    let rows = rows.filter(|row| row.source_type == source_type);
    rows.map(|row| row.lead_time_days).collect()
}

/// Two bought parts, one transfer and one made item.
fn sources() -> Plant {
    let mut b = PlantBuilder::new(90);
    let [a, p, q] = ["A", "P", "Q"].map(|name| b.item(name));
    let far = b.site(&[], 0);
    let far = b.catalog.item_at("Q", &far);
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(
        &a,
        2,
        vec![step(10, "M1", 100, HOUR as u64)],
        &[(&p, units(1), 0), (&q, units(1), 0)],
    );
    b.catalog.buy(&p, 10);
    b.catalog.buy(&far, 0);
    b.catalog.transfer(&q, &far.site_location_id, 5);
    b.build(Opening {
        purchases: vec![purchase("1", &p, 4, 3)],
        ..Opening::default()
    })
}

#[test]
fn lead_times_change_by_set_and_by_percent_only_for_their_sources() {
    let plant = sources();
    let of = |condition: &Condition| {
        let inputs = changed(&plant, condition, 1);
        // Open purchases keep their dates.
        assert_eq!(inputs.opening, plant.prepare(&days(1)).inputs.opening);
        [SourceType::Buy, SourceType::Transfer, SourceType::Make].map(|of| leads(&inputs, of))
    };
    let supplier = |change| Condition {
        supplier_lead_time_days: change,
        ..stored()
    };
    let transfer = |change| Condition {
        transfer_days: change,
        ..stored()
    };
    let (transfers, makes) = (vec![5], vec![2]);
    for (change, expected) in [
        (None, [10, 0]),
        (Some(Change::Set(21)), [21, 21]),
        // 12.5 days are rounded half up, and zero stays zero.
        (percent("25"), [13, 0]),
        (percent("-25"), [8, 0]),
        (percent("-100"), [0, 0]),
    ] {
        let expected = [expected.to_vec(), transfers.clone(), makes.clone()];
        assert_eq!(of(&supplier(change)), expected, "{change:?}");
    }
    for (change, expected) in [
        (None, 5),
        (Some(Change::Set(0)), 0),
        (percent("50"), 8),
        (percent("-50"), 3),
    ] {
        let expected = [vec![10, 0], vec![expected], makes.clone()];
        assert_eq!(of(&transfer(change)), expected, "{change:?}");
    }
}

/// Seconds of setup in the hours of MRP, with one center of ten hours a day.
fn capacity(revision: &ExtKey, setup_s: &str) -> CapacityInput {
    let day = CapacityDay {
        station_s: 36_000,
        bucket_s: 36_000,
    };
    let center = WorkCenterCapacity {
        number: "M1".into(),
        unlimited: false,
        weekly: [day; 7],
        dates: BTreeMap::new(),
    };
    let step = CapacityOperation {
        bom_operation_id: ExtKey("op M1".into()),
        work_center_id: ExtKey("M1".into()),
        setup_s: decimal(setup_s),
        run_rate: units(2),
    };
    CapacityInput {
        work_centers: BTreeMap::from([(ExtKey("M1".into()), center)]),
        routes: BTreeMap::from([(revision.clone(), vec![step])]),
        ..CapacityInput::default()
    }
}

#[test]
fn the_setup_time_changes_in_mrp_in_the_scheduler_and_on_the_shop_floor() {
    let mut plant = sources();
    let revision = plant.catalog.boms[0].id.clone();
    plant.catalog.capacity = Some(capacity(&revision, "100.5"));
    let make = plant.catalog.sources.iter_mut();
    let make = make.filter(|row| row.source_type == SourceType::Make);
    for source in make {
        source.lead_time_fixed_days = Some(decimal("0.3"));
        source.lead_time_per_unit_days = Some(decimal("0.1"));
    }
    plant.schedule.setup_matrix.push(SetupMatrixEntry {
        resource_id: sched_core::ExtKey("M1".into()),
        from: SetupFrom::Any,
        to_family_id: sched_core::ExtKey("family".into()),
        setup_s: 11,
    });
    let data = Arc::new(plant.prepare(&days(1)).factory);
    // The scheduler has whole seconds, and it rounds up as the extraction does.
    for (change, hours, estimate, seconds, matrix_s) in [
        ("0", "100.5", "0.3", 100, 11),
        ("50", "150.75", "0.45", 150, 17),
        ("-25", "75.375", "0.225", 75, 9),
        ("-100", "0", "0", 0, 0),
        ("0.5", "101.0025", "0.3015", 101, 12),
    ] {
        let condition = Condition {
            setup_time: percent(change),
            ..stored()
        };
        let inputs = changed(&plant, &condition, 1);
        let route = &inputs.snapshot.capacity.as_ref().unwrap().routes[&revision];
        assert_eq!(route[0].setup_s, decimal(hours), "{change}");
        assert_eq!(route[0].run_rate, units(2));
        let make = inputs.snapshot.sources.iter();
        let mut make = make.filter(|row| row.source_type == SourceType::Make);
        let make = make.next().unwrap();
        assert_eq!(make.lead_time_fixed_days, Some(decimal(estimate)));
        assert_eq!(make.lead_time_per_unit_days, Some(decimal("0.1")));
        let new = factory(&data, &condition).unwrap();
        let route = new.schedule.operations.values().flatten();
        let setups: Vec<_> = route.map(|row| row.base_setup_s).collect();
        assert_eq!(setups, [seconds], "{change}");
        assert_eq!(new.schedule.setup_matrix[0].setup_s, matrix_s, "{change}");
    }
    // Nobody copies the calendars of a condition with the same factory.
    let same = Condition {
        supplier_lead_time_days: Some(Change::Set(1)),
        ..sales("10")
    };
    assert!(Arc::ptr_eq(&factory(&data, &same).unwrap(), &data));
}

/// A plant with these sales of one item.
fn sold(quantities: impl IntoIterator<Item = Decimal>) -> Plant {
    let mut b = PlantBuilder::new(90);
    let p = b.item("P");
    b.catalog.buy(&p, 3);
    let sales = quantities.into_iter().enumerate();
    let sales = sales.map(|(index, quantity)| sale(&format!("{index:04}"), &p, quantity, 5));
    b.build(Opening {
        sales: sales.collect(),
        ..Opening::default()
    })
}

fn quantities(inputs: &PlanningInputs) -> Vec<Decimal> {
    let opening = inputs.opening.sales.iter().map(|row| row.quantity);
    let opening: Vec<_> = opening.collect();
    // The planner and the factory have the same sales.
    let planned = inputs.sales.iter().map(|row| row.quantity);
    assert_eq!(opening, planned.collect::<Vec<_>>());
    opening
}

// Test 6 of the order.
#[test]
fn ten_percent_more_sales_are_whole_units_and_about_ten_percent_more() {
    let plant = sold([units(6); 1_000]);
    let of = |text: &str, seed| quantities(&changed(&plant, &sales(text), seed));
    let more = of("10", 7);
    assert_eq!(more.len(), 1_000);
    assert!(more.iter().all(|q| [units(6), units(7)].contains(q)));
    let total: Decimal = more.iter().sum();
    // The standard deviation of the total is 15.5 units.
    assert!((units(6_550)..=units(6_650)).contains(&total), "{total}");
    // The same line gets the same quantity again, and another seed chooses other lines.
    assert_eq!(more, of("10", 7));
    assert_ne!(more, of("10", 8));

    let (less, most) = (of("-10", 7), of("20", 7));
    let total: Decimal = less.iter().sum();
    assert!((units(5_350)..=units(5_450)).contains(&total), "{total}");
    // A higher percent never gives a line less.
    let rows = less.iter().zip(&more).zip(&most);
    assert!(
        rows.clone()
            .all(|((less, more), most)| less <= more && more <= most)
    );
    assert!(rows.clone().any(|((_, more), most)| more < most));
    assert_eq!(of("0", 7), [units(6); 1_000]);
    assert_eq!(of("50", 7), [units(9); 1_000]);
}

#[test]
fn a_sale_keeps_at_least_one_unit_and_its_places() {
    let of = |quantity: &str, text: &str| {
        let plant = sold([decimal(quantity)]);
        quantities(&changed(&plant, &sales(text), 1))[0]
    };
    assert_eq!(of("1", "-99.9999"), units(1));
    assert_eq!(of("5000000", "-99.9999"), units(5));
    // A fraction was never whole, so it only has its six places.
    assert_eq!(of("2.5", "10"), decimal("2.75"));
    assert_eq!(of("0.000005", "10"), decimal("0.000006"));
    assert_eq!(of("0.5", "-99.9999"), decimal("0.000001"));
    let plant = sold([decimal("70000000000000000000000000000")]);
    let mut inputs = plant.prepare(&days(1)).inputs;
    assert!(apply(&mut inputs, &sales("1000"), 1).is_err());
}

#[test]
fn the_unit_type_decides_whether_a_changed_sale_is_whole() {
    let quantity = |whole: bool, stored: &str, text: &str, seed| {
        let mut plant = sold([decimal(stored)]);
        if whole {
            plant.make_whole(&ExtKey("P".into()));
        }
        quantities(&changed(&plant, &sales(text), seed))[0]
    };
    // Pieces: 2.75 units are two or three, in three of four cases three.
    let pieces: Vec<_> = (0..400)
        .map(|seed| quantity(true, "2.5", "10", seed))
        .collect();
    assert!(pieces.iter().all(|q| [units(2), units(3)].contains(q)));
    let more = pieces.iter().filter(|q| **q == units(3)).count();
    assert!((270..330).contains(&more), "{more} of 400");
    // Kilograms: a fraction stays a fraction, and a whole number stays whole.
    assert_eq!(quantity(false, "2.5", "10", 1), decimal("2.75"));
    assert!(quantity(false, "5", "10", 1).is_integer());
    assert_eq!(quantity(true, "0.2", "-50", 1), units(1));
}

#[test]
fn whole_items_stay_whole_with_more_sales_losses_and_a_notice() {
    let condition = Condition {
        sales_qty: percent("33"),
        ..known(4)
    };
    let mut changed = 0;
    for seed in 0..40 {
        let (plant, options) = random_plant::whole_plant(seed);
        let events = RandomEvents::new(Trial { seed, number: 1 }, &random_plant::all_events());
        let events = events.unwrap();
        // The log of the run checks each quantity of these items at each step.
        let run = run_in(
            &plant,
            &condition,
            &Options {
                events: Some(&events),
                short_production: true,
                ..options
            },
        );
        for (new, old) in run.world.sales().iter().zip(plant.world().sales()) {
            let whole = run.log.whole_items.contains(&new.order.node.item_id);
            assert!(!whole || new.order.quantity.is_integer());
            changed += usize::from(new.order.quantity != old.order.quantity);
        }
    }
    assert!(changed > 40, "only {changed} changed sales");
}

#[test]
fn only_the_open_quantity_of_a_sale_changes() {
    let mut plant = sold([units(10), units(10)]);
    plant.opening.sales[1].fulfilled_qty = units(4);
    let mut inputs = plant.prepare(&days(1)).inputs;
    // A line that shipped before the start only consumes its forecast.
    let mut shipped = inputs.sales[0].clone();
    shipped.durable_key = "sale:closed".into();
    shipped.demand = DemandRef::SalesOrderLine(ExtKey("closed".into()));
    (shipped.quantity, shipped.fulfilled_qty) = (units(0), units(3));
    inputs.sales.push(shipped.clone());
    apply(&mut inputs, &sales("50"), 1).unwrap();
    assert_eq!(inputs.opening.sales[1].quantity, units(15));
    assert_eq!(inputs.opening.sales[1].fulfilled_qty, units(4));
    assert_eq!(inputs.sales[1].fulfilled_qty, units(4));
    assert_eq!(inputs.sales[2], shipped);
}

#[test]
fn a_longer_lead_time_moves_the_order_and_the_arrival_but_not_an_open_purchase() {
    let mut b = PlantBuilder::new(90);
    let p = b.item("P");
    b.catalog.buy(&p, 5);
    let plant = b.build(Opening {
        purchases: vec![purchase("1", &p, 4, 6)],
        sales: vec![sale("1", &p, 4, 6), sale("2", &p, 3, 12)],
        ..Opening::default()
    });
    // The planner knows the longer time and orders earlier, if there is time.
    for (lead, placed, arrives) in [(None, 7, 12), (Some(10), 2, 12), (Some(15), 0, 15)] {
        let condition = Condition {
            supplier_lead_time_days: lead.map(Change::Set),
            ..stored()
        };
        let run = run_in(&plant, &condition, &days(20));
        let orders: Vec<_> = run.log.placed.iter().map(|(at, _)| *at).collect();
        assert_eq!(orders, [hour(placed, 0)], "{lead:?}");
        let arrivals: Vec<_> = run.log.arrived.iter().map(|row| row.0).collect();
        assert_eq!(arrivals, [hour(6, 0), hour(arrives, 0)], "{lead:?}");
        let shipped = [run.shipped(0), run.shipped(1)];
        assert_eq!(shipped, [Some(hour(6, 0)), Some(hour(arrives, 0))]);
    }
}

#[test]
fn a_longer_transfer_leaves_earlier_and_takes_longer() {
    let mut b = PlantBuilder::new(90);
    let q = b.item("Q");
    let far = b.site(&[], 0);
    let far = b.catalog.item_at("Q", &far);
    b.catalog.buy(&far, 0);
    b.catalog.transfer(&q, &far.site_location_id, 2);
    let plant = b.build(Opening {
        stock: vec![(far, units(5))],
        sales: vec![sale("1", &q, 5, 10)],
        ..Opening::default()
    });
    for (change, leaves, arrives) in [
        (None, 8, 10),
        (percent("150"), 5, 10),
        (percent("550"), 0, 13),
    ] {
        let condition = Condition {
            transfer_days: change,
            ..stored()
        };
        let run = run_in(&plant, &condition, &days(20));
        let [(at, _, trip)] = &run.log.dispatched[..] else {
            unreachable!("one transfer")
        };
        assert_eq!((*at, trip.arrival_at), (hour(leaves, 0), hour(arrives, 0)));
        assert_eq!(run.shipped(0), Some(hour(arrives, 0)), "{change:?}");
    }
}

#[test]
fn a_longer_setup_is_known_to_the_planner_and_takes_longer_on_the_station() {
    let mut b = PlantBuilder::new(90);
    let a = b.item("A");
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(&a, 1, vec![step(10, "M1", 2 * 3_600, 3_600)], &[]);
    let plant = b.build(Opening {
        sales: vec![sale("1", &a, 1, 3)],
        ..Opening::default()
    });
    for (text, hours) in [("0", 3), ("100", 5), ("-50", 2)] {
        let condition = Condition {
            setup_time: percent(text),
            ..stored()
        };
        let run = run_in(&plant, &condition, &days(6));
        let [(_, start, end)] = run.work(&a)[..] else {
            unreachable!("one operation")
        };
        assert_eq!(end.0 - start.0, hours * HOUR, "{text}");
        let scheduled = run.schedules[0].schedule.operations[0].clone();
        assert_eq!(scheduled.end_at.0 - scheduled.start_at.0, hours * HOUR);
    }
}

// ---- Sales that become known later ----

fn known(days: u32) -> Condition {
    Condition {
        sales_known_days: Some(Change::Set(days)),
        ..stored()
    }
}

/// The sales in the input of MRP.
fn seen(input: &PlanningSnapshot) -> BTreeSet<&str> {
    let rows = input.demands.iter();
    let rows = rows.filter(|row| matches!(row.demand, DemandRef::SalesOrderLine(_)));
    rows.map(|row| row.durable_key.as_str()).collect()
}

fn bought(lead_days: u32) -> (PlantBuilder, PoolNodeKey) {
    let mut b = PlantBuilder::new(120);
    let p = b.item("P");
    b.catalog.buy(&p, lead_days);
    (b, p)
}

// Test 7 of the order.
#[test]
fn a_sale_that_is_not_known_yet_is_not_in_the_input_and_does_not_ship() {
    let (b, p) = bought(10);
    let plant = b.build(Opening {
        sales: vec![sale("1", &p, 4, 8), sale("2", &p, 2, 1)],
        ..Opening::default()
    });
    let run = run_in(&plant, &known(3), &days(20));
    for (day, plan) in (0..).zip(&run.plans) {
        let expected = [("sale:1", 8, 15), ("sale:2", 1, 10)];
        let expected = expected.into_iter().filter(|(_, need, shipped)| {
            // Sale 1 becomes known on day 5. The plan comes before a shipment of its day.
            day + 3 >= *need && day <= *shipped
        });
        let expected: BTreeSet<_> = expected.map(|row| row.0).collect();
        assert_eq!(seen(&plan.input), expected, "day {day}");
    }
    let orders: Vec<_> = run.log.placed.iter().map(|(at, _)| *at).collect();
    assert_eq!(orders, [hour(0, 0), hour(5, 0)]);
    let shipped = [run.shipped(0), run.shipped(1)];
    assert_eq!(shipped, [Some(hour(15, 0)), Some(hour(10, 0))]);

    // With all sales known, the first plan orders for both.
    let run = run_in(&plant, &stored(), &days(20));
    assert_eq!(run.shipped(0), Some(hour(10, 0)));
}

#[test]
fn a_known_sale_ships_on_its_date_and_not_before() {
    let (b, p) = bought(2);
    let plant = b.build(Opening {
        stock: vec![(p.clone(), units(9))],
        sales: vec![sale("1", &p, 4, 8)],
        ..Opening::default()
    });
    for (notice, replan_days, ship) in [
        (0, 1, Some(8)),
        (2, 1, Some(8)),
        (0, 5, Some(10)),
        (1, 3, Some(9)),
        (0, 30, None),
    ] {
        let options = Options {
            replan_days,
            ..days(12)
        };
        let run = run_in(&plant, &known(notice), &options);
        assert_eq!(
            run.shipped(0),
            ship.map(|day| hour(day, 0)),
            "{notice}, {replan_days}"
        );
    }
}

#[test]
fn a_new_sale_between_two_plans_takes_only_free_units() {
    let (b, p) = bought(20);
    // The plan of day 0 knows only the large sale and reserves the whole stock for it.
    let plant = b.build(Opening {
        stock: vec![(p.clone(), units(10))],
        purchases: vec![purchase("1", &p, 6, 6)],
        sales: vec![sale("large", &p, 12, 3), sale("new", &p, 4, 5)],
        ..Opening::default()
    });
    let weekly = Options {
        supply_links: sched_core::shared::SupplyLinks::Fixed,
        replan_days: 14,
        ..days(10)
    };
    let run = run_in(&plant, &known(3), &weekly);
    assert_eq!(seen(&run.plans[0].input), BTreeSet::from(["sale:large"]));
    // On day 5 all ten units belong to the large sale. Six units come on day 6. The
    // large sale needs two of them, and the others are free.
    let shipped = [run.shipped(0), run.shipped(1)];
    assert_eq!(shipped, [Some(hour(6, 0)), Some(hour(6, 0))]);

    // The shared schedule never sees the smaller sale before the trial ends.
    let shared = Options {
        supply_links: sched_core::shared::SupplyLinks::Shared,
        ..weekly
    };
    let run = run_in(&plant, &known(3), &shared);
    assert_eq!([run.shipped(0), run.shipped(1)], [Some(hour(6, 0)), None]);
    let mut less = plant;
    less.opening.purchases[0].quantity = units(5);
    let run = run_in(&less, &known(3), &weekly);
    let shipped = [run.shipped(0), run.shipped(1)];
    assert_eq!(shipped, [Some(hour(6, 0)), None]);
    let run = run_in(&less, &known(3), &shared);
    assert_eq!([run.shipped(0), run.shipped(1)], [Some(hour(6, 0)), None]);
}

#[test]
fn a_new_sale_of_a_phantom_waits_for_the_next_plan() {
    let (mut b, p) = bought(1);
    let kit = b.item("K");
    b.make(&kit, 0, vec![step(10, "M1", 0, 60)], &[(&p, units(2), 0)]);
    b.station("M1", &kit.site_location_id, ALL_DAY, &[]);
    let mut plant = b.build(Opening {
        stock: vec![(p, units(20))],
        sales: vec![sale("1", &kit, 3, 4)],
        ..Opening::default()
    });
    let policies = plant.catalog.policies.iter_mut();
    for policy in policies.filter(|row| row.item_id == kit.item_id) {
        policy.phantom = true;
    }
    let weekly = Options {
        replan_days: 7,
        ..days(10)
    };
    let run = run_in(&plant, &known(1), &weekly);
    assert_eq!(run.shipped(0), Some(hour(7, 0)));
    let run = run_in(&plant, &stored(), &weekly);
    assert_eq!(run.shipped(0), Some(hour(4, 0)));
}

#[test]
fn a_sale_consumes_its_forecast_only_when_a_plan_knows_it() {
    let (mut b, p) = bought(6);
    b.catalog.forecast(&p, 10, 8);
    let plant = b.build(Opening {
        sales: vec![sale("1", &p, 4, 8)],
        ..Opening::default()
    });
    let run = run_in(&plant, &known(3), &days(12));
    let needed = |day: usize| {
        let needs = &run.plan_of(day).plan.needs;
        let mut needs: Vec<_> = needs.iter().map(|need| need.quantity).collect();
        needs.sort_unstable();
        needs
    };
    // The forecast stays complete until day 5. Then the sale takes its part of it.
    for day in 0..5 {
        assert_eq!(needed(day), [units(10)], "day {day}");
    }
    assert_eq!(needed(5), [units(4), units(6)]);
    // So the forecast ordered early enough, and nothing was ordered twice.
    assert_eq!(run.log.placed.len(), 1);
    assert_eq!(run.shipped(0), Some(hour(8, 0)));
}

#[test]
fn a_line_that_shipped_before_the_start_keeps_its_part_of_the_forecast() {
    let (mut b, p) = bought(1);
    b.catalog.forecast(&p, 10, 8);
    let plant = b.build(Opening {
        sales: vec![sale("1", &p, 1, 8)],
        ..Opening::default()
    });
    let mut prepared = prepared(&plant, &known(3), &days(2));
    let mut shipped = prepared.inputs.sales[0].clone();
    shipped.durable_key = "sale:closed".into();
    shipped.demand = DemandRef::SalesOrderLine(ExtKey("closed".into()));
    (shipped.quantity, shipped.fulfilled_qty) = (units(0), units(4));
    prepared.inputs.sales.push(shipped);
    let run = plant.run_prepared(&prepared, &days(2));
    let first = &run.plans[0];
    assert_eq!(seen(&first.input), BTreeSet::from(["sale:closed"]));
    assert_eq!(first.ordered(&p), units(6));
}

#[test]
fn no_random_plant_sees_or_ships_a_sale_too_early() {
    let mut unknown = 0;
    for seed in 0..40 {
        let (plant, options) = plant(seed);
        let notice = u32::try_from(seed % 5).unwrap();
        let run = run_in(&plant, &known(notice), &options);
        for plan in &run.plans {
            let today = plan.input.snapshot_date;
            let rows = seen(&plan.input);
            for sale in run.world.sales() {
                let days = (sale.order.need_date - today).num_days();
                let is_known = days <= i64::from(notice);
                let at = plan.at;
                let open = sale.shipped_at.is_none_or(|shipped| shipped >= at);
                let is_seen = rows.contains(sale.order.durable_key.as_str());
                assert!(is_known || !is_seen, "plant {seed}: {sale:?} on {today}");
                assert!(
                    !(is_known && open) || is_seen,
                    "plant {seed}: {sale:?} on {today}"
                );
                unknown += u32::from(!is_known);
            }
        }
        for sale in run.world.sales() {
            let due = plant
                .clock
                .day(sale.order.need_date)
                .unwrap()
                .first_midnight_at;
            assert!(sale.shipped_at.is_none_or(|at| at >= due), "plant {seed}");
        }
    }
    assert!(unknown > 500, "only {unknown} unknown sales");
}

/// The values of each real order that MRP sees, which must never change.
fn real_orders(plan: &Planned) -> BTreeMap<&str, String> {
    let rows = plan.input.supplies.iter();
    let rows = rows.filter(|row| row.start_date.is_some());
    rows.map(|row| {
        let values = (&row.node, row.remaining_qty, row.start_qty);
        // The schedule can replace the start in the snapshot. Check the
        // immutable release and receipt on the job itself.
        let start = if row.supply_type == mrp_core::SupplyType::WorkOrder {
            let (release, receipt) = plan.fixed_jobs[&row.durable_key];
            assert_eq!(row.fixed_receipt_date, Some(receipt));
            Some(release)
        } else {
            row.start_date
        };
        let dates = (
            start,
            row.fixed_receipt_date,
            row.mrp_dates,
            &row.item_source_id,
        );
        (row.durable_key.as_str(), format!("{values:?} {dates:?}"))
    })
    .collect()
}

#[test]
fn a_sale_that_becomes_known_changes_no_released_order() {
    let mut b = PlantBuilder::new(120);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(&a, 2, vec![step(10, "M1", 0, 3_600)], &[(&p, units(1), 0)]);
    b.catalog.buy(&p, 4);
    let mut plant = b.build(Opening {
        sales: vec![sale("early", &a, 5, 12), sale("late", &a, 3, 18)],
        ..Opening::default()
    });
    let policies = plant.catalog.policies.iter_mut();
    for policy in policies.filter(|row| row.item_id == a.item_id) {
        policy.combine_days = 7;
    }
    let options = Options {
        release_days: 7,
        ..days(30)
    };
    let without = run_in(&plant, &known(10), &options);
    // This sale becomes known one day after the release of the first lot, and its need
    // lies in the seven days of this lot.
    plant.opening.sales.push(sale("new", &a, 4, 15));
    let with = run_in(&plant, &known(10), &options);
    // Until day 5 nobody knows the sale, so nothing differs.
    for (day, (one, other)) in without.plans.iter().zip(&with.plans).enumerate().take(5) {
        assert_eq!(one.plan, other.plan, "day {day}");
        assert_eq!(one.input, other.input, "day {day}");
    }
    let released = real_orders(&with.plans[5]);
    assert!(!released.is_empty(), "no order was real before the sale");
    assert_eq!(released, real_orders(&without.plans[5]));
    assert!(seen(&with.plans[5].input).contains("sale:new"));
    // The real orders keep their values until they are closed.
    for plan in &with.plans[5..] {
        for (key, values) in real_orders(plan) {
            if let Some(before) = released.get(key) {
                assert_eq!(*before, values, "{key} at {:?}", plan.at);
            }
        }
    }
    // The new sale gets its own units, and every sale ships.
    let made = |run: &Run| -> Decimal {
        let jobs = run.log.finished.iter().map(|(_, _, job, _)| job);
        jobs.filter(|job| *job.node == a)
            .map(|job| job.quantity)
            .sum()
    };
    assert_eq!((made(&without), made(&with)), (units(8), units(12)));
    assert!((0..3).all(|sale| with.shipped(sale).is_some()));
}

#[test]
fn real_orders_of_random_plants_never_change_after_new_sales() {
    let mut compared = 0;
    for seed in 0..40 {
        let (plant, options) = plant(seed);
        let notice = u32::try_from(seed % 4).unwrap();
        let options = Options {
            replan_days: 1,
            schedule_days: None,
            release_days: 7,
            ..options
        };
        let run = run_in(&plant, &known(notice), &options);
        let mut known = BTreeMap::<String, String>::new();
        for plan in &run.plans {
            for (key, values) in real_orders(plan) {
                let before = known
                    .entry(key.to_owned())
                    .or_insert_with(|| values.clone());
                assert_eq!(*before, values, "plant {seed}: {key} at {:?}", plan.at);
                compared += 1;
            }
        }
    }
    assert!(compared > 500, "only {compared} orders");
}

#[test]
fn a_new_sale_takes_free_units_also_between_two_mrp_runs_with_daily_schedules() {
    let (b, p) = bought(20);
    let plant = b.build(Opening {
        stock: vec![(p.clone(), units(9))],
        sales: vec![sale("1", &p, 4, 5), sale("2", &p, 6, 6)],
        ..Opening::default()
    });
    let options = Options {
        replan_days: 7,
        schedule_days: Some(1),
        release_days: 7,
        ..days(10)
    };
    let run = run_in(&plant, &known(0), &options);
    // The second sale finds only five free units.
    assert_eq!(run.shipped(0), Some(hour(5, 0)));
    assert_eq!(run.shipped(1), None);
}

#[test]
fn a_job_gets_its_place_although_an_unknown_sale_can_take_the_same_free_units() {
    let mut b = PlantBuilder::new(60);
    let [a, p, q] = ["A", "P", "Q"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(
        &a,
        1,
        vec![step(10, "M1", 0, 3_600)],
        &[(&p, units(1), 0), (&q, units(1), 0)],
    );
    b.catalog.buy(&p, 20);
    b.catalog.buy(&q, 20);
    let plant = b.build(Opening {
        stock: vec![(p.clone(), units(12)), (q.clone(), units(10))],
        purchases: vec![purchase("1", &q, 2, 3)],
        sales: vec![sale("a", &a, 10, 4), sale("new", &p, 2, 6)],
        ..Opening::default()
    });
    // The job needs 12 units of each part and not 10. Two units of P are free from the
    // start, and two units of Q arrive on day 3.
    let more = Range::normal(units(20), units(20));
    let events = Events {
        part_use_pct: Some(more),
        ..Events::default()
    };
    let events = RandomEvents::new(Trial { seed: 1, number: 1 }, &events).unwrap();
    let run = run_in(
        &plant,
        &known(5),
        &Options {
            replan_days: 7,
            schedule_days: Some(1),
            release_days: 7,
            events: Some(&events),
            ..days(7)
        },
    );
    let placed: Vec<_> = run
        .schedules
        .iter()
        .map(|row| row.schedule.operations.len())
        .collect();
    assert_eq!(placed[1..4], [1, 1, 1]);
    assert_eq!(run.work(&a), [(0, hour(3, 0), hour(3, 1))]);
    // Nothing is left for the sale.
    assert_eq!((run.shipped(0), run.shipped(1)), (Some(hour(4, 0)), None));
}

#[test]
fn no_schedule_sees_a_sale_that_is_not_known() {
    let events = random_plant::all_events();
    let mut compared = 0;
    for seed in 0..60 {
        let (mut plant, options) = plant(seed);
        let events = RandomEvents::new(Trial { seed, number: 1 }, &events).unwrap();
        let options = Options {
            replan_days: 7,
            schedule_days: Some(1),
            release_days: 7,
            events: Some(&events),
            ..options
        };
        let without = run_in(&plant, &known(5), &options);
        // Parts are the items for which jobs lack units, because their use is random.
        for (index, item) in ["P", "Q"].iter().enumerate() {
            let node = sim_core::fixture::node(item, "site");
            let key = format!("new {index}");
            plant.opening.sales.push(sale(&key, &node, 2, 6));
        }
        let with = run_in(&plant, &known(5), &options);
        for day in 0..=6 {
            let [one, other] = [&without, &with].map(|run| &run.schedules[day].schedule);
            assert_eq!(one, other, "plant {seed}, day {day}");
            compared += usize::from(!one.operations.is_empty());
        }
    }
    assert!(compared > 100, "only {compared} schedules with work");
}

// ---- Later sales and lost units ----

/// A motor and a pump with one motor. The pump is due on day 5.
fn pumps() -> (Plant, [PoolNodeKey; 2]) {
    let mut b = PlantBuilder::new(60);
    let [pump, motor] = ["pump", "motor"].map(|name| b.item(name));
    for name in ["M1", "M2"] {
        b.station(name, &pump.site_location_id, ALL_DAY, &[]);
    }
    b.make(&motor, 1, vec![rate(10, "M1", 1)], &[]);
    b.make(&pump, 1, vec![rate(10, "M2", 1)], &[(&motor, units(1), 0)]);
    let mut plant = b.build(Opening {
        sales: vec![sale("pumps", &pump, 10, 5)],
        ..Opening::default()
    });
    for item in ["pump", "motor"] {
        plant.make_whole(&ExtKey(item.into()));
    }
    (plant, [pump, motor])
}

#[test]
fn an_unknown_sale_is_no_loss_and_makes_no_order_smaller() {
    let (mut plant, [pump, motor]) = pumps();
    let events = losing(&[(&motor, 1, 0, 2)], &Events::default());
    let options = Options {
        replan_days: 7,
        schedule_days: Some(1),
        release_days: 7,
        events: Some(&events),
        short_production: true,
        ..days(14)
    };
    let without = run_in(&plant, &known(5), &options);
    // Two motors are lost, so the released pump job runs eight pumps.
    let orders: Vec<_> = without.log.reduced.iter().map(|row| row.1).collect();
    assert_eq!(orders.len(), 2, "{orders:?}");
    let good = |run: &Run, item: &PoolNodeKey| -> Vec<Decimal> {
        let jobs = losses::finished(run, item).into_iter();
        jobs.map(|(_, good)| good).collect()
    };
    assert_eq!(good(&without, &pump)[0], units(8));

    // The plan of day 0 does not know the sale of day 6. It has no motors for it.
    plant.opening.sales.push(sale("spare", &motor, 3, 6));
    let with = run_in(&plant, &known(5), &options);
    let before = |run: &Run| {
        let reduced = run.log.reduced.iter().filter(|row| row.0 < hour(7, 0));
        reduced.copied().collect::<Vec<_>>()
    };
    assert_eq!(before(&with), before(&without));
    assert_eq!(good(&with, &pump)[0], units(8));
    // The plan of day 7 makes the missing pumps and the motors of both, each unit once.
    let motors = good(&with, &motor).into_iter().sum::<Decimal>();
    assert_eq!(
        motors - good(&without, &motor).into_iter().sum::<Decimal>(),
        units(3)
    );
    assert_eq!(with.log.reduced.len(), without.log.reduced.len());
    assert!((0..2).all(|sale| with.shipped(sale).is_some()));
    assert_eq!(good(&with, &pump).into_iter().sum::<Decimal>(), units(10));
}

/// Everything that a run did until a time.
fn done_until(run: &Run, end: SchedTime) -> String {
    let log = &run.log;
    let started = log.started.iter().filter(|row| row.at < end);
    let started: Vec<_> = started
        .map(|row| (row.at, row.job, row.operation, &row.run))
        .collect();
    macro_rules! until {
        ($($rows:ident),+) => {
            ($(log.$rows.iter().filter(|row| row.0 < end).collect::<Vec<_>>()),+)
        };
    }
    let rows = until!(
        created, placed, ordered, dispatched, scrapped, reduced, finished
    );
    format!("{started:?} {rows:?}")
}

#[test]
fn an_unknown_sale_changes_nothing_before_its_need_date_also_with_losses() {
    let (mut reduced, mut taken) = (0, 0);
    for seed in 0..100 {
        let (mut plant, options) = random_plant::whole_plant(seed);
        let events = RandomEvents::new(Trial { seed, number: 1 }, &random_plant::all_events());
        let events = events.unwrap();
        let options = Options {
            replan_days: 7,
            schedule_days: Some(1),
            release_days: 7,
            events: Some(&events),
            short_production: true,
            ..options
        };
        let without = run_in(&plant, &known(5), &options);
        for item in ["A", "B", "P"] {
            let node = sim_core::fixture::node(item, "site");
            let row = sale(&format!("zz {item}"), &node, 1, 6);
            plant.opening.sales.push(row);
        }
        let with = run_in(&plant, &known(5), &options);
        let due = plant.clock.day(date(6)).unwrap().first_midnight_at;
        assert_eq!(
            done_until(&with, due),
            done_until(&without, due),
            "plant {seed}"
        );
        reduced += without.log.reduced.iter().filter(|row| row.0 < due).count();
        // Between its need date and the next plan, such a sale takes only free units.
        let next = plant.clock.day(date(7)).unwrap().local.start_at;
        let mut shipped = with.world.sales().iter().filter_map(|row| row.shipped_at);
        taken += usize::from(shipped.any(|at| at >= due && at < next));
    }
    assert!(reduced > 20, "only {reduced} smaller orders");
    assert!(taken > 5, "only {taken} plants with free units");
}

#[test]
fn a_sale_that_becomes_known_makes_no_order_smaller_without_a_loss() {
    // Late goods and stops move the work, but no unit is lost.
    let events = Events {
        assembly_scrap_pct: None,
        part_use_pct: None,
        ..random_plant::all_events()
    };
    let mut orders = 0;
    for seed in 0..60 {
        let (plant, options) = random_plant::whole_plant(seed);
        let events = RandomEvents::new(Trial { seed, number: 1 }, &events).unwrap();
        let notice = u32::try_from(seed % 5).unwrap();
        let run = run_in(
            &plant,
            &known(notice),
            &Options {
                replan_days: 1,
                schedule_days: None,
                release_days: 7,
                events: Some(&events),
                short_production: true,
                ..options
            },
        );
        assert_eq!(run.log.reduced, [], "plant {seed}");
        orders += run.log.created.len();
    }
    assert!(orders > 100, "only {orders} jobs");
}

/// The cases A to D of the release order, with one MRP run on each day.
#[test]
fn a_notice_changes_no_released_order_in_the_cases_a_to_d() {
    for (name, plant) in [
        ("A", case_a()),
        ("B", case_b()),
        ("C", case_c()),
        ("D", case_d()),
    ] {
        let mut inputs = plant.inputs().unwrap();
        let policy = &mut inputs.settings.policies[0];
        (policy.release_days, policy.schedule_days) = (Some(7), Some(1));
        let names = plant.sale_names();
        let mut changes = |notice: Option<u32>, short: bool| {
            inputs.settings.conditions[0].sales_known_days = notice.map(Change::Set);
            let follow = if short { follow_short } else { follow_with };
            release_changes(&follow(&inputs, &names, None).unwrap().days)
        };
        // A notice that hides nothing is the same as no notice.
        for notice in [None, Some(3_650)] {
            let expected = if name == "D" {
                include_str!("common/case_d_changes.txt").trim_end()
            } else {
                ""
            };
            let found = changes(notice, true);
            let rows = found.iter().map(ToString::to_string).collect::<Vec<_>>();
            assert_eq!(rows.join("\n"), expected, "{name}, {notice:?}");
        }
        let mut planned = 0;
        for notice in [5, 10, 20] {
            let found = changes(Some(notice), true);
            let released = found.iter().filter(|row| row.order.ends_with("(released)"));
            let released: Vec<_> = released.map(ToString::to_string).collect();
            assert_eq!(released, Vec::<String>::new(), "{name}, {notice}");
            planned += found.len();
        }
        // New sales bring new orders.
        assert!(planned > 0, "{name}");
    }
}

// ---- Complete runs ----

/// Start data in which each condition has its own data, as the start of a run makes it.
fn start(plant: &Plant, mut settings: RunSettings, conditions: Vec<Condition>) -> StartData {
    settings.conditions = matrix(&conditions, &settings.event_variants);
    let basis = plant.costs(&settings);
    let mut data = plant.start(settings, basis);
    for (start, condition) in data.conditions.iter_mut().zip(&data.settings.conditions) {
        start.factory = factory(&start.factory, condition).unwrap();
    }
    data
}

fn finished(data: &StartData) -> SimulationResult {
    let result = run(data, &NoRunWatch).unwrap();
    validate(&result).unwrap();
    result
}

fn named(name: &str, condition: Condition) -> Condition {
    Condition {
        name: name.into(),
        ..condition
    }
}

/// Two policies with some warm-up and extra days, with events for every second seed.
fn random_settings(seed: u64) -> RunSettings {
    let mut settings = settings(DAYS - 2, &["daily", "every third day"]);
    settings.warm_up_days = 2;
    settings.max_extra_days = 15;
    settings.trials = 2;
    settings.seed = seed;
    if seed.is_multiple_of(2) {
        settings.event_variants = all_variants();
    }
    settings.policies[1].replan_days = 3;
    settings
}

#[test]
fn a_change_of_zero_gives_the_results_of_the_stored_data() {
    let zero = Condition {
        supplier_lead_time_days: percent("0"),
        transfer_days: percent("0"),
        setup_time: percent("0"),
        sales_qty: percent("0"),
        // No sale has its need date so late.
        sales_known_days: Some(Change::Set(3_650)),
        ..Condition::new("zero")
    };
    for seed in 0..12 {
        let plant = plant(seed).0;
        let plain = finished(&start(&plant, random_settings(seed), vec![stored()]));
        let data = start(&plant, random_settings(seed), vec![stored(), zero.clone()]);
        let both = finished(&data);
        for row in &both.cases {
            let expected = &plain.cases[row.case.policy].outcome;
            assert_eq!(&row.outcome, expected, "plant {seed}, {:?}", row.case);
        }
        for number in [1, 2] {
            let rows = both.item_costs.iter().cloned();
            let mut rows: Vec<_> = rows
                .filter(|cost| cost.condition_number == number)
                .collect();
            for row in &mut rows {
                row.condition_number = 1;
            }
            assert_eq!(rows, plain.item_costs, "plant {seed}, condition {number}");
        }
    }
}

/// The world outside with a change in every setting.
fn hard_times() -> Condition {
    Condition {
        supplier_lead_time_days: percent("50"),
        transfer_days: Some(Change::Set(3)),
        setup_time: percent("30"),
        sales_qty: percent("20"),
        sales_known_days: Some(Change::Set(4)),
        ..Condition::new("hard times")
    }
}

#[test]
fn each_condition_has_the_results_and_the_comparison_of_a_run_with_only_this_condition() {
    let mut different = 0;
    for seed in 0..8 {
        let plant = plant(seed).0;
        let both = [named("today", stored()), hard_times()];
        let data = start(&plant, random_settings(seed), both.to_vec());
        let all = finished(&data);
        let statistics = report(&all.cases);
        for (place, condition) in both.into_iter().enumerate() {
            let one = finished(&start(&plant, random_settings(seed), vec![condition]));
            let expected = report(&one.cases);
            let of_place = all.cases.iter().zip(&statistics);
            let of_place = of_place.filter(|(row, _)| row.case.condition == place);
            for ((row, found), (single, expected)) in of_place.zip(one.cases.iter().zip(&expected))
            {
                assert_eq!(row.outcome, single.outcome, "plant {seed}, {:?}", row.case);
                // The base of the comparison is the first policy in the same condition.
                assert_eq!(
                    found.outcome, expected.outcome,
                    "plant {seed}, {:?}",
                    row.case
                );
                let statistics = found.outcome.as_ref().unwrap();
                let compared = statistics.compared_with_first.is_some();
                assert_eq!(compared, row.case.policy > 0);
            }
            let number = u32::try_from(place).unwrap() + 1;
            // The rows of a condition are those of its own run. Only their number differs.
            macro_rules! same_rows {
                ($($rows:ident),+) => {$(
                    let mut rows = all.charts.$rows.clone();
                    rows.retain(|row| row.condition_number == number);
                    for row in &mut rows {
                        row.condition_number = 1;
                    }
                    let name = stringify!($rows);
                    assert!(rows == one.charts.$rows, "plant {seed}, condition {number}: {name}");
                )+};
            }
            same_rows!(days, site_days, lines, item_stock, centers);
        }
        different += u32::from(all.cases[0].outcome != all.cases[1].outcome);
    }
    assert!(
        different >= 7,
        "the condition changed only {different} runs"
    );
}

#[test]
fn a_condition_changes_neither_the_stored_data_nor_the_opening_stock_value() {
    let plant = plant(5).0;
    let data = start(&plant, random_settings(5), vec![stored(), hard_times()]);
    let before = PlanningInputs::clone(&data.bases[0]);
    let result = finished(&data);
    assert_eq!(format!("{:?}", data.bases[0]), format!("{before:?}"));
    let costs = result.item_costs.iter();
    let costs = costs.map(|row| {
        let place = (&row.item_id, &row.site_location_id, row.policy_number);
        ((place, row.condition_number), row.standard_cost)
    });
    let costs: BTreeMap<_, _> = costs.collect();
    for ((place, condition), cost) in &costs {
        if *condition == 2 {
            assert_eq!(Some(cost), costs.get(&(*place, 1)));
        }
    }
}

/// Keeps the sales that MRP saw on each day.
#[derive(Default)]
struct Seen(Mutex<BTreeMap<NaiveDate, BTreeSet<String>>>);

impl RunWatch for Seen {
    fn stage(&self, _: TrialId, date: NaiveDate, stage: Stage<'_>) {
        if let Stage::Mrp(input) = stage {
            let rows = seen(input).into_iter().map(str::to_owned).collect();
            self.0.lock().unwrap().insert(date, rows);
        }
    }
}

#[test]
fn an_unknown_sale_keeps_the_trial_open_and_stays_hidden_in_the_extra_days() {
    let (b, p) = bought(9);
    let plant = b.build(Opening {
        sales: vec![sale("counted", &p, 1, 5), sale("later", &p, 1, 12)],
        ..Opening::default()
    });
    let mut settings = settings(6, &["base"]);
    settings.max_extra_days = 30;
    let watch = Seen::default();
    let result = run(&start(&plant, settings, vec![known(0)]), &watch).unwrap();
    let trial = &result.cases[0].trials()[0];
    // The first plan that knows it is the one of its need date. The units arrive on day 14,
    // which is eight days after the last midnight that is on time.
    assert_eq!((trial.lines_due, trial.lines_late), (1, 1));
    assert_eq!(trial.max_days_late, Some(8));
    let days = watch.0.into_inner().unwrap();
    for (day, rows) in (0..).map(|day| (day, days.get(&date(day)))).take(15) {
        let rows = rows.unwrap();
        assert_eq!(rows.contains("sale:counted"), day >= 5, "day {day}");
        assert_eq!(rows.contains("sale:later"), day >= 12, "day {day}");
    }
}

#[test]
fn a_plan_that_mrp_refuses_only_in_the_extra_days_does_not_fail_the_changed_case() {
    let (b, p) = bought(12);
    let mut plant = b.build(Opening {
        sales: vec![sale("counted", &p, 1, 5), sale("huge", &p, 2_000, 12)],
        ..Opening::default()
    });
    // MRP splits a need into at most 10,000 lots.
    plant.catalog.sources[0].max_order_qty = Some(units(1));
    let more = Condition {
        sales_known_days: Some(Change::Set(2)),
        ..named("more", sales("1000"))
    };
    let two = vec![named("today", known(2)), more];
    let run = |extra| {
        let mut settings = settings(6, &["base"]);
        settings.max_extra_days = extra;
        finished(&start(&plant, settings, two.clone()))
    };
    let result = run(30);
    let trials = |case: usize| result.cases[case].trials()[0].clone();
    assert_eq!((trials(0).lines_late, trials(0).lines_not_shipped), (1, 0));
    // The counted sale arrives later than day 10, on which MRP refuses the large sale.
    assert_eq!((trials(1).lines_late, trials(1).lines_not_shipped), (0, 1));
    let [warning] = &result.warnings[..] else {
        unreachable!("one warning, got {:?}", result.warnings)
    };
    assert!(warning.contains("more"), "{warning}");
    assert!(
        warning.contains("extra days end before 2026-01-15"),
        "{warning}"
    );
    assert!(warning.contains("10000"), "{warning}");
    let without = run(0);
    assert_eq!(
        without.cases[1].trials()[0].stock_value_avg,
        trials(1).stock_value_avg
    );
}

// ---- Warnings ----

fn warned(plant: &Plant, condition: Condition) -> Vec<String> {
    let data = start(plant, settings(5, &["base"]), vec![stored(), condition]);
    warnings_of(&data)
}

fn warnings_of(data: &StartData) -> Vec<String> {
    let stored = &data.conditions[0].factory;
    warnings(
        &data.settings,
        &data.cases,
        &data.bases,
        &data.context,
        stored,
    )
}

const NO_FORECAST: &str = "At least one policy has no forecast. With Notice of sales, MRP then \
                           orders too late for each lead time that is longer than the notice.";
const ALL_KNOWN: &str = "Notice of sales changes nothing in at least one condition, because every \
                         open sale is known from the start.";

#[test]
fn a_change_without_an_effect_gives_a_warning() {
    let nothing = sold([]);
    let all = Condition {
        supplier_lead_time_days: Some(Change::Set(3)),
        sales_known_days: None,
        ..hard_times()
    };
    assert_eq!(
        warned(&nothing, all.clone()),
        [
            "Supplier lead time changes nothing in at least one condition, because no purchase \
             source gets another value.",
            "Transfer time changes nothing in at least one condition, because no transfer source \
             gets another value.",
            "Setup time changes nothing in at least one condition, because no operation gets \
             another value.",
            "Sales quantity changes nothing in at least one condition, because no open sale gets \
             another value.",
        ]
    );
    // The user knows that a change of zero has no effect.
    let zero = Condition {
        setup_time: percent("0"),
        ..stored()
    };
    assert_eq!(warned(&nothing, zero), Vec::<String>::new());
    let mut plant = sources();
    plant.opening.sales = vec![sale("1", &plant.opening.purchases[0].node, 100, 4)];
    assert_eq!(warned(&plant, all), Vec::<String>::new());
}

#[test]
fn a_notice_that_hides_no_sale_gives_its_own_warning() {
    let (mut b, p) = bought(3);
    b.catalog.forecast(&p, 5, 4);
    let mut plant = b.build(Opening {
        sales: vec![sale("1", &p, 1, 2), sale("2", &p, 1, 9)],
        ..Opening::default()
    });
    // The plan of day 0 sees a sale of day 9 with a notice of nine days.
    assert_eq!(warned(&plant, known(9)), [ALL_KNOWN]);
    assert_eq!(warned(&plant, known(8)), Vec::<String>::new());
    // Without a forecast, only a notice that hides a sale makes MRP order too late.
    plant.catalog.demands.clear();
    assert_eq!(warned(&plant, known(3_650)), [ALL_KNOWN]);
    assert_eq!(warned(&plant, known(8)), [NO_FORECAST]);
    let both = vec![named("a", known(9)), named("b", known(8))];
    let data = start(&plant, settings(5, &["base"]), both);
    assert_eq!(warnings_of(&data), [ALL_KNOWN, NO_FORECAST]);
    plant.opening.sales.clear();
    assert_eq!(warned(&plant, known(0)), [ALL_KNOWN]);
}

#[test]
fn late_known_sales_without_a_forecast_give_a_warning() {
    let (b, p) = bought(3);
    let opening = Opening {
        sales: vec![sale("1", &p, 1, 4)],
        ..Opening::default()
    };
    let plant = b.build(opening.clone());
    assert_eq!(warned(&plant, known(2)), [NO_FORECAST]);
    assert_eq!(warned(&plant, stored()), Vec::<String>::new());
    for (quantity, expected) in [(0, 1), (5, 0)] {
        let (mut b, p) = bought(3);
        b.catalog.forecast(&p, quantity, 4);
        let plant = b.build(opening.clone());
        assert_eq!(warned(&plant, known(2)).len(), expected);
    }
}

#[test]
fn each_policy_counts_only_the_forecast_that_its_plans_use() {
    // A is made from P. Only P has a forecast, or only A.
    let plant = |forecast: &str| {
        let mut b = PlantBuilder::new(120);
        let [a, p] = ["A", "P"].map(|name| b.item(name));
        b.station("M1", &a.site_location_id, ALL_DAY, &[]);
        b.make(&a, 0, vec![step(10, "M1", 0, 60)], &[(&p, units(1), 0)]);
        b.catalog.buy(&p, 3);
        b.catalog
            .forecast(if forecast == "A" { &a } else { &p }, 5, 4);
        b.build(Opening {
            sales: vec![sale("1", &a, 1, 4)],
            ..Opening::default()
        })
    };
    let less = |group: &str, text: &str| -> ItemSettings {
        let change = serde_json::json!({"percent": text});
        let change = if group.is_empty() {
            change
        } else {
            serde_json::json!({group: change})
        };
        serde_json::from_value(serde_json::json!({"forecast_qty": change})).unwrap()
    };
    let found = |forecast: &str, group: &str, text: &str| {
        let mut settings = settings(5, &["base", "less"]);
        settings.conditions = vec![known(2)];
        settings.policies[1].item_settings = less(group, text);
        warnings_of(&plant(forecast).changed(settings))
    };
    let none = Vec::<String>::new();
    assert_eq!(found("A", "", "-100"), [NO_FORECAST]);
    assert_eq!(found("A", "finished", "-100"), [NO_FORECAST]);
    assert_eq!(found("P", "purchased", "-100"), [NO_FORECAST]);
    // Another group keeps its forecast, and one unit is left of a whole forecast.
    assert_eq!(found("A", "purchased", "-100"), none);
    assert_eq!(found("A", "", "-99"), none);
}

#[test]
fn a_forecast_long_before_the_start_does_not_count() {
    // MRP uses a bucket from the date of the plan minus the consumption days back.
    for (day, back, expected) in [(-300, 0, 1), (-1, 0, 1), (-1, 1, 0), (-8, 7, 1), (-7, 7, 0)] {
        let (mut b, p) = bought(3);
        b.catalog.forecast(&p, 5, day);
        let mut plant = b.build(Opening {
            sales: vec![sale("1", &p, 1, 4)],
            ..Opening::default()
        });
        plant.catalog.policies[0].forecast_consume_back_days = back;
        let found = warned(&plant, known(2));
        assert_eq!(found.len(), expected, "day {day} with {back} days back");
    }
}

#[test]
fn a_schedule_sees_a_sale_from_its_notice_day() {
    let (b, p) = bought(1);
    let plant = b.build(Opening {
        stock: vec![(p.clone(), units(2))],
        sales: vec![sale("1", &p, 2, 3)],
        ..Opening::default()
    });
    let run = run_in(
        &plant,
        &known(2),
        &Options {
            replan_days: 7,
            schedule_days: Some(1),
            ..days(5)
        },
    );
    assert!(run.schedules[0].schedule.sale_times.is_empty());
    assert_eq!(
        run.schedules[1]
            .schedule
            .sale_times
            .values()
            .copied()
            .collect::<Vec<_>>(),
        [hour(3, 0)]
    );
}

#[test]
fn a_phantom_sale_ships_when_both_parts_arrive() {
    let (mut b, p) = bought(10);
    let q = b.item("Q");
    b.catalog.buy(&q, 10);
    let kit = b.item("K");
    b.station("M1", &kit.site_location_id, ALL_DAY, &[]);
    b.make(
        &kit,
        0,
        vec![step(10, "M1", 0, 60)],
        &[(&p, units(1), 0), (&q, units(1), 0)],
    );
    let mut plant = b.build(Opening {
        purchases: vec![purchase("1", &p, 1, 2), purchase("2", &q, 1, 4)],
        sales: vec![sale("1", &kit, 1, 1)],
        ..Opening::default()
    });
    for policy in plant
        .catalog
        .policies
        .iter_mut()
        .filter(|row| row.item_id == kit.item_id)
    {
        policy.phantom = true;
    }
    let run = plant.run(&Options {
        replan_days: 7,
        ..days(6)
    });
    assert_eq!(run.shipped(0), Some(hour(4, 0)));
}
