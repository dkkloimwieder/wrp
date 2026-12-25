//! Work that is early or late, new and canceled sales: what the next plan may change.
//!
//! The names of the tests have the numbers of the list in the release order.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use std::collections::{BTreeMap, BTreeSet};

use mrp_core::{
    ActionTarget, ActionType, CompactPlanningResult, DemandOccurrence, DemandRef, ExtKey,
    OrderType, PlanningSnapshot, plan_compact,
};
use rust_decimal::Decimal;
use sched_core::SchedTime;
use sim_core::engine::RandomEvents;
use sim_core::fixture::changes::{Change, Field, Progress, all_changes, changes};
use sim_core::fixture::follow::{Followed, follow_with, view_alone};
use sim_core::fixture::plant::{PlantSpec, Row, case_a, case_b, case_c, case_d, id};
use sim_core::fixture::{DAY_S, date, midnight};
use sim_core::random::Trial;
use sim_core::settings::{Events, LateVariant, Range, ReleasedWorkDates};

const BOTH: [ReleasedWorkDates; 2] = [ReleasedWorkDates::Planned, ReleasedWorkDates::Schedule];

/// A plan each day with a release seven days ahead.
struct Case {
    plant: PlantSpec,
    dates: ReleasedWorkDates,
    capacity: bool,
    events: Events,
}

impl Case {
    fn new(plant: PlantSpec) -> Self {
        Self {
            plant,
            dates: ReleasedWorkDates::Planned,
            capacity: true,
            events: Events::default(),
        }
    }

    fn run(&self) -> Followed {
        let mut inputs = self.plant.inputs().unwrap();
        let policy = &mut inputs.settings.policies[0];
        policy.release_days = Some(7);
        policy.schedule_days = Some(1);
        policy.released_work_dates = Some(self.dates);
        if !self.capacity {
            policy.plan_capacity = Some(false);
            inputs.inputs.snapshot.capacity = None;
        }
        let trial = Trial { seed: 1, number: 1 };
        let events = RandomEvents::new(trial, &self.events).unwrap();
        follow_with(&inputs, &self.plant.sale_names(), Some(&events)).unwrap()
    }
}

/// The same change for every value.
fn always(value: i64) -> Range {
    Range::normal(value.into(), value.into())
}

fn slower(percent: i64) -> Events {
    Events {
        run_time_pct: Some(always(percent)),
        ..Events::default()
    }
}

fn late_purchases(days: i64) -> Events {
    Events {
        late_purchases: Some(LateVariant {
            percent: Decimal::ONE_HUNDRED,
            days: always(days),
        }),
        ..Events::default()
    }
}

/// Changes of more than a date: another number of orders or units.
fn of_units(found: &[Change]) -> Vec<&Change> {
    let dates = [Field::Release, Field::Receipt, Field::Priority];
    found
        .iter()
        .filter(|row| !dates.contains(&row.field))
        .collect()
}

/// Item, type and quantity of each order that became real, with their number.
fn released(run: &Followed) -> BTreeMap<(String, OrderType, Decimal), u32> {
    let mut orders = BTreeMap::new();
    for [before, after] in run.days.array_windows() {
        for id in after.progress.released.keys() {
            let order = before
                .view
                .planned
                .iter()
                .find(|row| row.id == *id)
                .unwrap();
            let key = (order.place.0.clone(), order.order_type, order.quantity);
            *orders.entry(key).or_default() += 1;
        }
    }
    orders
}

#[test]
fn row_03_a_job_that_ends_early_or_late_changes_no_other_order() {
    for plant in [case_a(), case_b(), case_c(), case_d()] {
        let normal = Case::new(plant.clone()).run();
        // Half of the time, and twice the time: a lot of a day ends a day late.
        for percent in [-50, 100] {
            for dates in BOTH {
                let run = Case {
                    dates,
                    events: slower(percent),
                    ..Case::new(plant.clone())
                }
                .run();
                let name = format!("{} {percent} {dates:?}", plant.name);
                let found = all_changes(&run.days);
                assert_eq!(of_units(&found), Vec::<&Change>::new(), "{name}");
                assert_eq!(released(&run), released(&normal), "{name}");
                // With the planned dates, no date changes either.
                if dates == ReleasedWorkDates::Planned {
                    assert_eq!(found, [], "{name}");
                }
            }
        }
    }
}

#[test]
fn row_04_a_late_purchase_causes_no_second_one() {
    for plant in [case_a(), case_c(), case_d()] {
        for capacity in [true, false] {
            let bought = |run: &Followed| -> BTreeMap<String, Decimal> {
                let mut units = BTreeMap::<_, Decimal>::new();
                for ((item, order_type, quantity), count) in released(run) {
                    if order_type == OrderType::Purchase {
                        *units.entry(item).or_default() += quantity * Decimal::from(count);
                    }
                }
                units
            };
            let normal = Case {
                capacity,
                ..Case::new(plant.clone())
            }
            .run();
            for days in [1, 5, 10] {
                let run = Case {
                    capacity,
                    events: late_purchases(days),
                    ..Case::new(plant.clone())
                }
                .run();
                let name = format!("{}, {days} days, capacity {capacity}", plant.name);
                assert_eq!(bought(&run), bought(&normal), "{name}");
            }
        }
    }
}

#[test]
fn row_05_a_job_that_is_ten_days_late_causes_no_second_one() {
    // The sale of day 9 has two pumps with a motor each, and the plant has time after it.
    let mut plant = case_a();
    plant.sales.truncate(1);
    plant.days = 90;
    for dates in BOTH {
        let run = Case {
            dates,
            events: slower(1_000),
            ..Case::new(plant.clone())
        }
        .run();
        let made: Vec<_> = released(&run)
            .into_iter()
            .filter(|((_, order_type, _), _)| *order_type == OrderType::Work)
            .map(|((item, ..), count)| (item, count))
            .collect();
        assert_eq!(made, [("motor".to_owned(), 2), ("pump".to_owned(), 2)]);
        let shipped = run.world.sales()[0].shipped_at.unwrap();
        assert!(
            shipped > SchedTime(midnight(9).0 + 10 * DAY_S),
            "{shipped:?}"
        );
    }
}

/// The plan of a day with other sales, and its differences to the real plan of that day.
fn replanned(
    plant: &PlantSpec,
    run: &Followed,
    day: usize,
    change: impl Fn(&mut Vec<DemandOccurrence>),
    read: impl Fn(&PlanningSnapshot, &CompactPlanningResult<'_>, &[Change]),
) {
    let mut input = run.inputs[day].clone();
    change(&mut input.demands);
    let mut names = plant.sale_names();
    names.insert("new".into(), "new sale".into());
    let result = plan_compact(&input).unwrap();
    let inputs = plant.inputs().unwrap();
    let mut view = view_alone(&inputs, &names, input.snapshot_date, &result).unwrap();
    let old = &run.days[day].view;
    view.released.clone_from(&old.released);
    read(&input, &result, &changes(old, &view, &Progress::default()));
}

fn is_sale(row: &DemandOccurrence, number: usize) -> bool {
    let key = id(Row::SalesLine, number - 1);
    matches!(&row.demand, DemandRef::SalesOrderLine(line) if line.0 == key)
}

#[test]
fn row_06_a_new_sale_moves_no_lot_with_a_later_need() {
    let plant = case_c();
    let run = Case::new(plant.clone()).run();
    let day = 10;
    // One more lot of pumps for day 49. Sale 7 already begins a group on this day.
    let add = |demands: &mut Vec<DemandOccurrence>| {
        let mut new = demands.iter().find(|row| is_sale(row, 7)).unwrap().clone();
        assert_eq!(new.need_date, date(49));
        new.durable_key = "sale:new".into();
        new.demand = DemandRef::SalesOrderLine(ExtKey("new".into()));
        new.quantity = Decimal::from(4);
        demands.push(new);
    };
    replanned(&plant, &run, day, add, |input, result, found| {
        let moved: BTreeSet<_> = found
            .iter()
            .filter(|row| row.field != Field::Priority)
            .map(|row| row.order.as_str())
            .collect();
        let old = &run.days[day].view.planned;
        let later = old.iter().filter(|row| row.need_date > Some(date(49)));
        let later: Vec<_> = later.map(ToString::to_string).collect();
        assert!(later.len() > 10);
        for order in &later {
            assert!(!moved.contains(order.as_str()), "{order}: {found:?}");
        }
        assert!(found.iter().any(|row| row.field == Field::New));
        assert!(found.iter().all(|row| row.field != Field::Vanished));
        // One lot more of each made item of the pump, and nothing else is made.
        assert_eq!(result.planned_orders().len(), old.len() + 3);
        assert_eq!(input.supplies.len(), run.inputs[day].supplies.len());
    });
}

#[test]
fn row_07_fewer_good_units_need_only_the_missing_ones() {
    let mut plant = PlantSpec::new("scrap", 40);
    plant.combine_days = 7;
    plant.station("machine", "main");
    plant.buy("wire", "main", 3);
    plant.make("pump", "main", 10, &[("machine", 4)], &[("wire", 1, 0)]);
    // One group with two lots, and the next group.
    plant.sale("pump", 10, 15);
    plant.sale("pump", 10, 18);
    plant.sale("pump", 10, 25);
    let mut inputs = plant.inputs().unwrap();
    inputs.settings.policies[0].release_days = Some(7);
    // Any quantity can be made.
    for source in &mut inputs.inputs.snapshot.sources {
        source.order_multiple = None;
    }
    let events = Events {
        assembly_scrap_pct: Some(always(20)),
        ..Events::default()
    };
    let events = RandomEvents::new(Trial { seed: 1, number: 1 }, &events).unwrap();
    let run = follow_with(&inputs, &plant.sale_names(), Some(&events)).unwrap();
    let pumps = |day: usize| -> Vec<_> {
        let orders = run.days[day].view.planned.iter();
        let orders = orders.filter(|row| row.place.0 == "pump");
        orders.map(|row| (row.quantity, row.release_date)).collect()
    };
    // Both lots of the first group are real on the same day, and they bring eight units each.
    let ended = (1..run.days.len()).find(|day| {
        let ended = &run.days[*day].progress.finished;
        ended.iter().filter(|id| id.starts_with("WO-")).count() > 0
    });
    let ended = ended.unwrap();
    println!("{ended} {:?} {:?}", pumps(ended - 1), pumps(ended));
    let next = pumps(ended - 1);
    let [(ten, release)] = next[..] else {
        unreachable!("the next group, got {next:?}")
    };
    assert_eq!(ten, Decimal::TEN);
    let missing: Decimal = pumps(ended).iter().map(|row| row.0).sum::<Decimal>() - ten;
    let finished = run.days[ended].progress.finished.iter();
    let finished = finished.filter(|id| id.starts_with("WO-")).count();
    assert_eq!(missing, Decimal::from(2 * finished));
    // The next group keeps its lot.
    assert!(pumps(ended).contains(&(ten, release)));
}

#[test]
fn row_08_a_canceled_sale_leaves_its_released_orders_with_a_message() {
    let plant = case_c();
    let run = Case::new(plant.clone()).run();
    // The last pumps for sale 10 are jobs, and no later sale needs a pump.
    let pump = |id: &&String| {
        let views = run.days.iter().flat_map(|day| &day.view.released);
        let mut views = views.filter(|row| row.id == **id);
        views.next().is_some_and(|row| row.place.0 == "pump")
    };
    let day = (0..run.days.len()).rfind(|day| {
        let real: Vec<_> = run.days[*day]
            .view
            .released
            .iter()
            .map(|row| &row.id)
            .collect();
        real.into_iter().filter(pump).count() == 5
    });
    let day = day.unwrap();
    let cancel = |demands: &mut Vec<DemandOccurrence>| demands.retain(|row| !is_sale(row, 10));
    replanned(&plant, &run, day, cancel, |input, result, _| {
        let node = &run.inputs[day]
            .demands
            .iter()
            .find(|row| is_sale(row, 10))
            .unwrap()
            .node;
        let jobs: Vec<_> = input
            .supplies
            .iter()
            .filter(|row| row.node == *node)
            .collect();
        assert_eq!(jobs.len(), 5);
        for job in jobs {
            let messages = result.actions().iter();
            let messages =
                messages.filter(|row| row.target == ActionTarget::WorkOrder(job.id.clone()));
            let types: Vec<_> = messages.map(|row| row.action_type).collect();
            println!("{:?} {types:?}", job.id);
            let excess = [ActionType::Cancel, ActionType::ExcessWithinHorizon];
            assert!(types.iter().any(|row| excess.contains(row)), "{types:?}");
        }
        // Nobody makes a pump for nothing.
        assert!(result.planned_orders().all(|row| row.node != node));
    });
}

#[test]
fn row_10_a_weekly_plan_releases_all_work_until_the_next_one() {
    for plant in [case_a(), case_b(), case_c(), case_d()] {
        let mut inputs = plant.inputs().unwrap();
        let policy = &mut inputs.settings.policies[0];
        (
            policy.replan_days,
            policy.schedule_days,
            policy.release_days,
        ) = (7, Some(1), Some(7));
        let run = follow_with(&inputs, &plant.sale_names(), None).unwrap();
        for [plan, next] in run.days.array_windows() {
            let planned = plan.view.planned.iter();
            for order in planned.filter(|row| !next.progress.released.contains_key(&row.id)) {
                assert!(
                    order.release_date >= next.view.date,
                    "{}: {order}",
                    plant.name
                );
            }
        }
        for (sale, spec) in run.world.sales().iter().zip(&plant.sales) {
            assert_eq!(sale.shipped_at, Some(midnight(spec.day)), "{}", plant.name);
        }
    }
}

/// A sale whose pump cannot be ready in time, on a station that is full before it.
#[test]
fn a_late_lot_books_no_hours_before_and_after_its_release() {
    let mut plant = PlantSpec::new("late", 40);
    plant.station("machine", "main");
    plant.buy("wire", "main", 1);
    plant.make("pump", "main", 1, &[("machine", 8)], &[("wire", 1, 0)]);
    plant.make("gate", "main", 1, &[("machine", 8)], &[("wire", 1, 0)]);
    plant.sale("gate", 9, 11);
    plant.sale("pump", 3, 11);
    plant.sale("gate", 2, 25);
    let run = Case::new(plant.clone()).run();
    let first = &run.days[0].view;
    let late: Vec<_> = first
        .planned
        .iter()
        .filter(|row| row.order_type == OrderType::Work && row.hours.is_empty())
        .collect();
    println!(
        "{:?}",
        late.iter()
            .map(|row| (
                row.to_string(),
                row.release_date,
                row.receipt_date,
                row.due_at
            ))
            .collect::<Vec<_>>()
    );
    assert!(!late.is_empty());
    for order in &late {
        // The due time comes from the need and not from the late receipt.
        assert!(order.receipt_date > date(11), "{order}");
        assert_eq!(order.due_at, date(11).into(), "{order}");
    }
    assert_eq!(all_changes(&run.days), []);
    // The jobs of late lots have no hours in the next plans.
    let work = 14 * 8 * 3_600;
    let booked = |day: usize| -> i64 {
        let capacity = run.inputs[day].capacity.as_ref().unwrap();
        let rows = capacity.stored_operations.iter();
        rows.flat_map(|row| row.days.values()).sum()
    };
    assert!(booked(1) > 0 && booked(1) < work);
    let real = run.days[1].view.released.iter();
    let jobs = real.filter(|row| row.order_type == OrderType::Work).count();
    let with_hours = first.planned.iter().filter(|row| !row.hours.is_empty());
    let with_hours = with_hours.filter(|row| run.days[1].progress.released.contains_key(&row.id));
    assert!(jobs > with_hours.count(), "a late lot is real");
}
