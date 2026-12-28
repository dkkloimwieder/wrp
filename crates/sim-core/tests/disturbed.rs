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
    for mut plant in [case_a(), case_b(), case_c(), case_d()] {
        plant.days *= 2;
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
