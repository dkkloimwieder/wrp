//! Small plants with all work on time: no plan may differ from the one before it.
//!
//! A new plan takes the released work as given, so it must find the same orders on the same
//! days for the rest. `crates/wamn-sim/tests/plan_changes.rs` runs the cases on a database.
//! The check itself is in `sim_core::fixture::changes`.

use mrp_core::horizon::calculation_horizon;
use rust_decimal::Decimal;
use sim_core::engine::RandomEvents;
use sim_core::fixture::follow::{follow_short, follow_with};
use sim_core::random::Trial;
use sim_core::settings::{Events, PriorityRule, Range};
use std::collections::BTreeMap;

use sim_core::fixture::changes::{Field, PlanView, Progress, all_changes, changes, table};
use sim_core::fixture::follow::{Followed, follow};
use sim_core::fixture::plant::{PlantInputs, PlantSpec, case_a, case_b, case_c, case_d};
use sim_core::fixture::{DAY_S, date, midnight};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Days between two plans and between two schedules, and the release window.
#[derive(Debug, Clone, Copy)]
struct Days {
    replan: u32,
    schedule: u32,
    release: u32,
}

/// A plan and a schedule on each day.
const fn daily(release: u32) -> Days {
    Days {
        replan: 1,
        schedule: 1,
        release,
    }
}

impl Days {
    fn set(self, inputs: &mut PlantInputs) {
        let policy = &mut inputs.settings.policies[0];
        policy.replan_days = self.replan;
        policy.schedule_days = Some(self.schedule);
        policy.release_days = Some(self.release);
    }
}

fn run(plant: &PlantSpec, days: Days) -> TestResult<Followed> {
    let mut inputs = plant.inputs()?;
    days.set(&mut inputs);
    Ok(follow(&inputs, &plant.sale_names())?)
}

/// Runs a plant with one plan at the start that releases everything.
fn run_once(plant: &PlantSpec) -> TestResult<Followed> {
    run(
        plant,
        Days {
            replan: plant.days,
            schedule: 1,
            release: plant.days,
        },
    )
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

/// Percent of the open hours of each station, from this day to the last sale.
fn load(plant: &PlantSpec, plan: &PlanView, first: u32) -> BTreeMap<String, i64> {
    let slots = || plan.planned.iter().flat_map(|order| &order.hours);
    let last = plant.sales.iter().map(|sale| sale.day).max().unwrap_or(0);
    let days = (0..last).filter(|day| plant.works(*day) && *day >= first);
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
/// Days on which the sales ship.
fn shipping_days(run: &Followed) -> Vec<Option<i64>> {
    let sales = run.world.sales().iter();
    sales
        .map(|sale| Some(sale.shipped_at?.0.div_euclid(DAY_S)))
        .collect()
}

#[test]
fn one_plan_can_be_done_in_time() -> TestResult {
    for plant in [case_a(), case_b(), case_c(), case_d()] {
        let run = run_once(&plant)?;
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

/// The machine has no free hour in the days before the need of the later pumps, so the lots
/// of four items need a fixed order there. A plant with more room would prove less.
#[test]
fn case_b_has_at_least_twelve_full_days_in_a_row() -> TestResult {
    let plant = case_b();
    let run = run_once(&plant)?;
    let mut work = BTreeMap::<_, i64>::new();
    for order in &run.days[0].view.planned {
        for ((_, day), seconds) in &order.hours {
            *work.entry(*day).or_default() += seconds;
        }
    }
    let shift = i64::from(plant.shift.1 - plant.shift.0) * 3_600;
    let (mut row, mut longest) = (0, 0);
    for day in 0..plant.days {
        let full = work.get(&date(day)) == Some(&shift);
        row = if full { row + 1 } else { 0 };
        longest = longest.max(row);
    }
    assert!(longest >= 12, "{longest}: {work:?}");
    Ok(())
}

#[test]
fn case_c_uses_64_percent_of_its_hours() -> TestResult {
    let plant = case_c();
    assert_eq!((plant.stations.len(), plant.sales.len()), (3, 10));
    let run = run_once(&plant)?;
    // The steel comes after ten working days, so no work can begin before day 14. The count
    // began on the first day with work before. MRP now works later, so this day is later and
    // the same work gives 82 percent. The new count does not depend on the plan.
    let load = load(&plant, &run.days[0].view, 14);
    assert_eq!(load.len(), 3);
    assert!(load.values().all(|pct| *pct == 64), "{load:?}");
    Ok(())
}

/// Runs a plant with several intervals and windows, and expects no difference.
fn keeps_its_plan(plant: &PlantSpec) -> TestResult {
    let once = shipping_days(&run_once(plant)?);
    let weekly = |schedule, release| Days {
        replan: 7,
        schedule,
        release,
    };
    for days in [
        daily(7),
        daily(14),
        weekly(7, 7),
        weekly(1, 7),
        weekly(1, 14),
    ] {
        let run = run(plant, days)?;
        assert_eq!(differences(plant, &run), [], "{days:?}");
        assert_eq!(late_sales(plant, &run), [], "{days:?}");
        // The same days as with one plan at the start.
        assert_eq!(shipping_days(&run), once, "{days:?}");
        // The check had something to compare: orders that waited and orders that became real.
        let released: usize = run.days.iter().map(|day| day.progress.released.len()).sum();
        let kept = run.days.iter().skip(1).map(|day| day.view.planned.len());
        assert!(released > 3 && kept.sum::<usize>() > 0, "{days:?}");
    }
    Ok(())
}

#[test]
fn row_01_case_a_keeps_its_plan() -> TestResult {
    keeps_its_plan(&case_a())
}

#[test]
fn row_01_case_b_keeps_its_plan() -> TestResult {
    keeps_its_plan(&case_b())
}

/// Test 25 of the whole units. All quantities of the cases are whole and nothing is lost, so
/// the flag changes nothing. The tests above run the same cases with the flag.
#[test]
fn whole_units_do_not_change_a_plant_with_whole_quantities() -> TestResult {
    for plant in [case_a(), case_b(), case_c(), case_d()] {
        assert!(plant.whole_units);
        let other = PlantSpec {
            whole_units: false,
            ..plant.clone()
        };
        assert_eq!(other.inputs()?.factory.whole_items.len(), 0);
        assert!(plant.inputs()?.factory.whole_items.len() > 2);
        let weekly = Days {
            replan: 7,
            ..daily(7)
        };
        for days in [daily(0), daily(7), weekly] {
            let (whole, plain) = (run(&plant, days)?, run(&other, days)?);
            let name = &plant.name;
            assert!(whole.inputs[0].policies.iter().all(|row| row.whole_units));
            assert_eq!(whole.days, plain.days, "case {name}, {days:?}");
            assert_eq!(whole.world, plain.world, "case {name}, {days:?}");
        }
    }
    Ok(())
}

#[test]
fn a_group_keeps_its_plan_with_a_release_seven_days_ahead() -> TestResult {
    keeps_its_plan(&group())
}

/// The first pump starts on day 11. After that, the motor has its next need after the ring.
#[test]
fn row_02_the_motor_of_case_b_keeps_its_later_lots_on_the_same_days() -> TestResult {
    let run = run(&case_b(), daily(7))?;
    let motors = |day: usize| -> Vec<_> {
        let orders = run.days[day].view.planned.iter();
        let motors = orders.filter(|order| order.place.0 == "motor");
        let motors = motors.filter(|order| order.release_date > date(20));
        motors
            .map(|order| (order.release_date, order.receipt_date))
            .collect()
    };
    let before = motors(9);
    assert_eq!(before.len(), 4);
    for day in 10..=16 {
        assert_eq!(motors(day), before, "day {day}");
    }
    Ok(())
}

#[test]
fn a_second_look_at_the_same_plan_finds_nothing() -> TestResult {
    let plant = case_d();
    let run = run(
        &plant,
        Days {
            replan: 7,
            schedule: 7,
            release: 7,
        },
    )?;
    for day in &run.days {
        assert_eq!(changes(&day.view, &day.view, &Progress::default()), []);
    }
    Ok(())
}

#[test]
fn a_canceled_order_frees_part_of_a_shared_day() -> TestResult {
    use sim_core::fixture::changes::Reason;
    let mut plant = PlantSpec::new("shared", 14);
    plant.station("machine", "main");
    plant.make("gate", "main", 1, &[("machine", 4)], &[]);
    plant.make("pump", "main", 1, &[("machine", 8)], &[]);
    plant.sale("pump", 1, 10);
    plant.sale("gate", 1, 10);
    let first = |plant: &PlantSpec| -> TestResult<PlanView> {
        let mut inputs = plant.inputs()?;
        daily(0).set(&mut inputs);
        Ok(follow(&inputs, &plant.sale_names())?.days.remove(0).view)
    };
    let before = first(&plant)?;
    plant.sales.pop();
    let after = first(&plant)?;
    let found = changes(&before, &after, &Progress::default());
    let change = found
        .iter()
        .find(|c| c.place.0 == "pump" && c.field == Field::Release)
        .ok_or("missing pump release")?;
    assert_eq!(change.reason, Reason::OtherOrder, "{change}");
    assert!(change.detail.contains("gate"));
    Ok(())
}
#[test]
fn row_13_nothing_changes_without_a_lost_unit() -> TestResult {
    let zero = || Some(Range::normal(Decimal::ZERO, Decimal::ZERO));
    let events = Events {
        part_use_pct: zero(),
        assembly_scrap_pct: zero(),
        ..Events::default()
    };
    let events = RandomEvents::new(Trial { seed: 1, number: 1 }, &events)?;
    let weekly = Days {
        replan: 7,
        ..daily(7)
    };
    for plant in [case_a(), case_b(), case_c(), case_d()] {
        for days in [daily(7), weekly] {
            let plain = run(&plant, days)?;
            let mut inputs = plant.inputs()?;
            days.set(&mut inputs);
            let names = plant.sale_names();
            for other in [
                follow_with(&inputs, &names, Some(&events))?,
                follow_short(&inputs, &names, Some(&events))?,
            ] {
                assert_eq!(other.days, plain.days, "case {}, {days:?}", plant.name);
                assert_eq!(other.world, plain.world, "case {}, {days:?}", plant.name);
            }
        }
    }
    Ok(())
}

/// Test 13 of the order for another priority rule: work on time never changes a plan.
#[test]
fn row_13_nothing_changes_with_the_rule_latest_start() -> TestResult {
    let weekly = Days {
        replan: 7,
        ..daily(7)
    };
    for plant in [case_a(), case_b(), case_c(), case_d()] {
        for days in [daily(7), weekly] {
            let mut inputs = plant.inputs()?;
            days.set(&mut inputs);
            inputs.settings.policies[0].priority_policy = PriorityRule::LatestStart;
            let run = follow(&inputs, &plant.sale_names())?;
            let expected: &[(usize, i64)] = if plant.name == "D" && days.replan == 1 {
                &[(7, 10)]
            } else {
                &[]
            };
            assert_eq!(late_sales(&plant, &run), expected, "case {}", plant.name);
        }
    }
    Ok(())
}

#[test]
fn early_purchases_keep_the_plan_and_the_shipping_days() -> TestResult {
    for plant in [case_a(), case_b(), case_c(), case_d()] {
        let once = shipping_days(&run_once(&plant)?);
        let mut moved = 0;
        for days in [
            daily(7),
            Days {
                replan: 7,
                ..daily(7)
            },
        ] {
            let purchases = |early: u32| -> TestResult<_> {
                let mut inputs = plant.inputs()?;
                days.set(&mut inputs);
                let snapshot = &mut inputs.inputs.snapshot;
                for row in &mut snapshot.policies {
                    row.order_early_days = early;
                }
                let display = chrono::Days::new(plant.days.into());
                for (day, horizon) in &mut inputs.horizons {
                    *horizon = calculation_horizon(snapshot, *day, *day + display)?;
                }
                let last = inputs.horizons.values().copied().max();
                snapshot.calc_horizon_date = last.ok_or("a plan")?;
                let run = follow(&inputs, &plant.sale_names())?;
                assert_eq!(shipping_days(&run), once, "{} {early}", plant.name);
                let first = run.days[0].view.planned.iter();
                let bought = first.filter(|order| order.hours.is_empty());
                let dates = bought.map(|order| (order.place.clone(), order.receipt_date));
                let mut dates: Vec<_> = dates.collect();
                dates.sort();
                Ok(dates)
            };
            let (late, early) = (purchases(0)?, purchases(3)?);
            assert_eq!(late.len(), early.len());
            for (late, early) in late.iter().zip(&early) {
                assert!(early.0 == late.0 && early.1 <= late.1, "{early:?} {late:?}");
                moved += usize::from(early.1 < late.1);
            }
        }
        assert!(moved > 0, "case {}", plant.name);
    }
    Ok(())
}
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
        for release in [0, 7] {
            let run = run(&plant, daily(release))?;
            for [before, after] in run.days.array_windows() {
                let found = changes(&before.view, &after.view, &after.progress);
                let planned = found.iter().any(|row| row.field != Field::Priority);
                let old = values(&before.view, &after.progress.released);
                let new = values(&after.view, &BTreeMap::new());
                assert_eq!(planned, old != new, "{}", after.view.date);
                if release != 0 {
                    assert_eq!(
                        planned,
                        plant.name == "D"
                            && [date(40), date(43), date(44)].contains(&after.view.date),
                        "{}",
                        after.view.date
                    );
                }
                // The release window now follows the schedule. Exercise a
                // positive comparison even when consecutive plans agree.
                if release == 0 && !after.view.planned.is_empty() {
                    let mut edited = after.view.clone();
                    edited.planned[0].quantity += Decimal::ONE;
                    let found = changes(&before.view, &edited, &after.progress);
                    let counted = values(&edited, &BTreeMap::new());
                    assert_ne!(old, counted);
                    assert!(found.iter().any(|row| row.field == Field::Quantity));
                    different += 1;
                }
            }
        }
    }
    assert!(different > 5, "{different}");
    Ok(())
}
