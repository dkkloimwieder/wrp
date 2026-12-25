//! Four small plants with all work on time: which orders change between two MRP runs.
//!
//! The plants run in the simulation with one MRP run and one schedule for each day.
//! `crates/wamn-sim/tests/plan_changes.rs` runs cases A to C on a database.
//!
//! The plan must stay the same from day to day. Today it does not. The tests with the name
//! `known_fault_*` expect the differences of the present code, so they fail as soon as a
//! difference disappears. Part 4 of wrp-66c turns each of them into a check for zero.

use std::collections::BTreeMap;

use mrp_core::{DemandOccurrence, DemandRef, ExtKey, OpeningStock, PlanningSnapshot, plan_compact};
use rust_decimal::Decimal;
use sim_core::fixture::changes::{
    Change, Field, PlanView, Progress, Reason, all_changes, changes, table,
};
use sim_core::fixture::follow::{Followed, follow, view_alone};
use sim_core::fixture::plant::{PlantSpec, Row, case_a, case_b, case_c, case_d, id};
use sim_core::fixture::{date, midnight};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Runs a plant with this many days between two plans.
fn run_every(plant: &PlantSpec, replan_days: u32) -> TestResult<Followed> {
    let mut inputs = plant.inputs()?;
    inputs.settings.policies[0].replan_days = replan_days;
    Ok(follow(&inputs, &plant.sale_names())?)
}

/// Prints the differences and returns their number for each plan with differences.
fn differences(plant: &PlantSpec, run: &Followed) -> Vec<(String, usize)> {
    println!("Case {}\n{}", plant.name, table(&run.days));
    let found = all_changes(&run.days);
    let mut counts = BTreeMap::<String, usize>::new();
    for change in &found {
        println!("{change}");
        *counts.entry(change.date.to_string()).or_default() += 1;
    }
    counts.into_iter().collect()
}

fn counts(expected: &[(&str, usize)]) -> Vec<(String, usize)> {
    let rows = expected.iter();
    rows.map(|(date, count)| ((*date).to_owned(), *count))
        .collect()
}

/// Days after the need date on which each late sale ships.
fn late_sales(plant: &PlantSpec, run: &Followed) -> Vec<(usize, i64)> {
    let mut late = Vec::new();
    let rows = run.world.sales().iter().zip(&plant.sales);
    for (number, (sale, spec)) in (1..).zip(rows) {
        let shipped = sale.shipped_at.map_or(i64::MAX, |at| at.0);
        let seconds = shipped - midnight(spec.day).0;
        if seconds > 0 {
            late.push((number, seconds / 3_600));
        }
    }
    late
}

/// Percent of the open hours of each station, from the first work of the plant to the last sale.
fn load(plant: &PlantSpec, plan: &PlanView) -> BTreeMap<String, i64> {
    let slots = || plan.planned.iter().flat_map(|order| &order.hours);
    let first = slots().map(|((_, day), _)| *day).min();
    let last = plant.sales.iter().map(|sale| sale.day).max().unwrap_or(0);
    let days = (0..last).filter(|day| plant.works(*day) && Some(date(*day)) >= first);
    let days = i64::try_from(days.count()).unwrap_or(i64::MAX);
    let open = days * i64::from(plant.shift.1 - plant.shift.0) * 3_600;
    let mut work = BTreeMap::<_, i64>::new();
    for ((station, _), seconds) in slots() {
        *work.entry(station.clone()).or_default() += seconds;
    }
    let rows = work.into_iter();
    rows.map(|(station, seconds)| (station, seconds * 100 / open))
        .collect()
}

#[test]
fn one_plan_can_be_done_in_time() -> TestResult {
    for plant in [case_a(), case_b(), case_c(), case_d()] {
        let run = run_every(&plant, plant.days)?;
        assert_eq!(run.days.len(), 1);
        // The goods are there at the first second of the need date.
        assert_eq!(late_sales(&plant, &run), [], "case {}", plant.name);
        let plan = &run.days[0].view;
        for order in &plan.planned {
            assert!(order.need_date >= Some(order.receipt_date), "{order}");
        }
    }
    Ok(())
}

#[test]
fn case_c_uses_about_70_percent_of_its_hours() -> TestResult {
    let plant = case_c();
    assert_eq!((plant.stations.len(), plant.sales.len()), (3, 10));
    let run = run_every(&plant, plant.days)?;
    let load = load(&plant, &run.days[0].view);
    assert_eq!(load.len(), 3);
    assert!(load.values().all(|pct| (65..=75).contains(pct)), "{load:?}");
    Ok(())
}

#[test]
fn case_a_keeps_its_plan() -> TestResult {
    let plant = case_a();
    let run = run_every(&plant, 1)?;
    assert_eq!(run.days.len(), 26);
    assert_eq!(differences(&plant, &run), []);
    assert_eq!(late_sales(&plant, &run), []);
    Ok(())
}

/// The run after the start of the first pump on day 11.
const JUMP: usize = 12;

fn item_order(plan: &PlanView) -> Vec<&str> {
    let made = ["pump", "motor", "gate", "ring"];
    let order = plan.item_order.iter().map(|(item, _)| item.as_str());
    order.filter(|item| made.contains(item)).collect()
}

#[test]
fn known_fault_case_b_jumps_when_the_first_pump_starts() -> TestResult {
    let plant = case_b();
    let run = run_every(&plant, 1)?;
    assert_eq!(differences(&plant, &run), counts(&[("2026-01-17", 27)]));
    assert_eq!(run.days[JUMP].view.date, date(12));
    let found = all_changes(&run.days);
    assert!(found.iter().all(|row| row.root == Reason::ItemOrder));

    // The motors for February had the last free days before the pumps. Now the gate and the
    // ring have them, because MRP handles the motor last.
    assert_eq!(
        item_order(&run.days[JUMP - 1].view),
        ["pump", "motor", "gate", "ring"]
    );
    assert_eq!(
        item_order(&run.days[JUMP].view),
        ["pump", "gate", "ring", "motor"]
    );
    let releases = |item: &str| -> Vec<_> {
        let rows = found.iter();
        rows.filter(|row| row.place.0 == item && row.field == Field::Release)
            .map(|row| (row.old.as_str(), row.new.as_str()))
            .collect()
    };
    assert_eq!(
        releases("motor"),
        [
            ("2026-02-06", "2026-02-02"),
            ("2026-02-07", "2026-02-03"),
            ("2026-02-08", "2026-02-04"),
        ]
    );
    assert_eq!(
        releases("gate"),
        [("2026-02-04", "2026-02-07"), ("2026-02-05", "2026-02-08")]
    );
    Ok(())
}

/// Adds a sale of one motor for today and one motor in stock for it.
///
/// No order and no hour depends on it. It only gives the motor its old place in the order
/// of the items, because `net/ready.rs` does not look at the stock.
fn with_an_early_motor(input: &PlanningSnapshot, plant: &PlantSpec) -> PlanningSnapshot {
    let mut input = input.clone();
    let mut node = input.demands[0].node.clone();
    node.item_id = ExtKey(id(Row::Item, plant.item("motor")));
    input.opening_stock.push(OpeningStock {
        node: node.clone(),
        free_qty: Decimal::ONE,
        expiring: BTreeMap::new(),
        hard_inventory: BTreeMap::new(),
    });
    input.demands.push(DemandOccurrence {
        durable_key: "sale:early".into(),
        demand: DemandRef::SalesOrderLine(ExtKey("early".into())),
        node,
        need_date: input.snapshot_date,
        quantity: Decimal::ONE,
        fulfilled_qty: Decimal::ZERO,
        priority: 0,
        enables_supply: None,
        parent: None,
        bom_operation_line_id: None,
    });
    input
}

#[test]
fn known_fault_only_the_item_order_makes_case_b_jump() -> TestResult {
    let plant = case_b();
    let run = run_every(&plant, 1)?;
    let inputs = plant.inputs()?;
    let mut sales = plant.sale_names();
    sales.insert("early".into(), "early sale".into());
    let (before, after) = (&run.days[JUMP - 1], &run.days[JUMP]);
    let compare = |input: &PlanningSnapshot| -> TestResult<(PlanView, Vec<Change>)> {
        let result = plan_compact(input)?;
        let mut view = view_alone(&inputs, &sales, input.snapshot_date, &result)?;
        view.released = after.view.released.clone();
        let found = changes(&before.view, &view, &after.progress);
        Ok((view, found))
    };

    // The same input as in the run gives the same jump. No schedule means no priority.
    let input = &run.inputs[JUMP];
    let (view, found) = compare(input)?;
    assert_eq!(item_order(&view), ["pump", "gate", "ring", "motor"]);
    assert_eq!(found.len(), 24);

    // The only change of the input is an early need that stock covers. The jump is gone.
    let (view, found) = compare(&with_an_early_motor(input, &plant))?;
    assert_eq!(item_order(&view), ["pump", "motor", "gate", "ring"]);
    assert_eq!(found, []);
    Ok(())
}

/// Returns how many differences have each first reason.
fn first_reasons(run: &Followed) -> BTreeMap<Reason, usize> {
    let mut counts = BTreeMap::new();
    for change in all_changes(&run.days) {
        *counts.entry(change.root).or_default() += 1;
    }
    counts
}

#[test]
fn known_fault_case_c_changes_its_plan_on_most_days() -> TestResult {
    let plant = case_c();
    let run = run_every(&plant, 1)?;
    let expected = [
        ("2026-01-23", 38),
        ("2026-01-24", 28),
        ("2026-01-27", 57),
        ("2026-01-28", 75),
        ("2026-01-30", 74),
        ("2026-01-31", 61),
        ("2026-02-03", 26),
        ("2026-02-04", 37),
        ("2026-02-05", 39),
        ("2026-02-06", 59),
        ("2026-02-07", 106),
        ("2026-02-10", 98),
        ("2026-02-11", 18),
        ("2026-02-13", 29),
        ("2026-02-14", 62),
        ("2026-02-17", 66),
        ("2026-02-18", 44),
        ("2026-02-19", 50),
        ("2026-02-20", 35),
        ("2026-02-21", 1),
        ("2026-02-24", 18),
        ("2026-02-25", 6),
        ("2026-02-27", 7),
    ];
    assert_eq!(differences(&plant, &run), counts(&expected));
    // MRP starts with groups that lose their first need. The item order comes later.
    let reasons = first_reasons(&run);
    println!("{reasons:?}");
    // One plan ships all sales in time.
    assert_eq!(late_sales(&plant, &run), [(7, 10), (10, 10)]);
    Ok(())
}

#[test]
fn known_fault_case_d_changes_its_plan_on_most_days() -> TestResult {
    let plant = case_d();
    let run = run_every(&plant, 1)?;
    let expected = [
        ("2026-01-21", 29),
        ("2026-01-23", 26),
        ("2026-01-24", 88),
        ("2026-01-28", 93),
        ("2026-01-29", 51),
        ("2026-01-30", 123),
        ("2026-01-31", 15),
        ("2026-02-03", 27),
        ("2026-02-04", 12),
        ("2026-02-05", 59),
        ("2026-02-06", 87),
        ("2026-02-07", 91),
        ("2026-02-10", 88),
        ("2026-02-11", 30),
        ("2026-02-12", 9),
        ("2026-02-13", 26),
        ("2026-02-14", 32),
        ("2026-02-17", 50),
        ("2026-02-18", 6),
        ("2026-02-19", 18),
        ("2026-02-20", 28),
        ("2026-02-21", 19),
        ("2026-02-24", 10),
    ];
    assert_eq!(differences(&plant, &run), counts(&expected));
    println!("{:?}", first_reasons(&run));
    assert_eq!(late_sales(&plant, &run), [(7, 10), (10, 10)]);
    Ok(())
}

/// One group with two sales and one lot for each day.
fn group() -> PlantSpec {
    let mut plant = PlantSpec::new("group", 16);
    plant.combine_days = 7;
    plant.station("machine", "main");
    plant.buy("wire", "main", 3);
    plant.make("pump", "main", 1, &[("machine", 8)], &[("wire", 2, 0)]);
    plant.sale("pump", 1, 10);
    plant.sale("pump", 1, 13);
    plant
}

/// Runs a plant with daily plans that release each lot this many days ahead.
fn run_release(plant: &PlantSpec, release_days: u32) -> TestResult<Followed> {
    let mut inputs = plant.inputs()?;
    // The setting does not exist yet, so its name is only known as text.
    let policy = &mut inputs.settings.policies[0];
    let mut text = serde_json::to_value(&*policy)?;
    text["release_days"] = release_days.into();
    *policy = serde_json::from_value(text)?;
    Ok(follow(&inputs, &plant.sale_names())?)
}

/// The first lot is in the window and the second one is not. Both belong to one group, so
/// both become jobs together, and the next plan has nothing to change.
#[test]
#[ignore = "needs the release of whole groups and the final planner of wrp-66c"]
fn a_group_keeps_its_plan_with_a_release_seven_days_ahead() -> TestResult {
    let plant = group();
    let run = run_release(&plant, 7)?;
    assert_eq!(differences(&plant, &run), []);
    assert_eq!(late_sales(&plant, &run), []);
    Ok(())
}

/// A smaller case of the second fault: the group of needs instead of the order of the items.
///
/// Two sales of one pump lie three days apart, and MRP joins the needs of seven days. So it
/// plans both lots for the first sale. As soon as the first lot is done, the other one is
/// alone, and MRP plans it for the second sale.
#[test]
fn known_fault_the_rest_of_a_group_gets_a_later_day() -> TestResult {
    let mut plant = group();
    let run = run_every(&plant, 1)?;
    assert_eq!(differences(&plant, &run), counts(&[("2026-01-14", 2)]));
    let found = all_changes(&run.days);
    let release = &found[0];
    assert_eq!(release.field, Field::Release);
    assert_eq!(
        (release.old.as_str(), release.new.as_str()),
        ("2026-01-14", "2026-01-17")
    );
    assert_eq!(release.reason, Reason::Group);

    // Without groups the plan stays the same.
    plant.combine_days = 0;
    let run = run_every(&plant, 1)?;
    assert_eq!(differences(&plant, &run), []);
    Ok(())
}

#[test]
fn known_fault_case_c_without_groups_still_has_the_item_order() -> TestResult {
    let mut plant = case_c();
    plant.combine_days = 0;
    let run = run_every(&plant, 1)?;
    let expected = [
        ("2026-02-06", 38),
        ("2026-02-07", 41),
        ("2026-02-10", 49),
        ("2026-02-13", 14),
        ("2026-02-17", 34),
        ("2026-02-20", 29),
        ("2026-02-21", 5),
        ("2026-02-24", 22),
    ];
    assert_eq!(differences(&plant, &run), counts(&expected));
    println!("{:?}", first_reasons(&run));
    // Every later difference follows this first one.
    let found = all_changes(&run.days);
    let first = found.iter().find(|row| row.field == Field::Release);
    assert_eq!(first.map(|row| row.root), Some(Reason::ItemOrder));
    Ok(())
}

/// Counts the planned orders of a plan with their values, whatever they are for.
fn values(plan: &PlanView, gone: &BTreeMap<String, String>) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let orders = plan.planned.iter();
    for order in orders.filter(|order| !gone.contains_key(&order.id)) {
        let (quantity, dates) = (order.quantity, (order.release_date, order.receipt_date));
        let text = format!("{:?} {} {quantity} {dates:?}", order.place, order.source);
        *counts.entry(text).or_default() += 1;
    }
    counts
}

#[test]
fn the_check_agrees_with_a_plain_count_of_all_orders() -> TestResult {
    let mut different = 0;
    for plant in [case_c(), case_d()] {
        let run = run_every(&plant, 1)?;
        for [before, after] in run.days.array_windows() {
            let found = changes(&before.view, &after.view, &after.progress);
            let planned = found.iter().any(|row| row.field != Field::Priority);
            let old = values(&before.view, &after.progress.released);
            let new = values(&after.view, &BTreeMap::new());
            assert_eq!(planned, old != new, "{}", after.view.date);
            different += usize::from(planned);
        }
    }
    assert!(different > 20);
    Ok(())
}

#[test]
fn a_second_look_at_the_same_plan_finds_nothing() -> TestResult {
    let plant = case_d();
    let run = run_every(&plant, 7)?;
    for day in &run.days {
        assert_eq!(changes(&day.view, &day.view, &Progress::default()), []);
    }
    Ok(())
}
