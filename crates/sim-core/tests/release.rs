//! Which orders become real at a plan, and what the factory remembers of them.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Days, NaiveDate};
use common::random_plant::{all_events, plant, with_capacity};
use common::{Options, Planned, Plant, PlantBuilder, Run, hour, step, units};
use mrp_core::PlannedOrderId;
use rust_decimal::Decimal;
use sched_core::{ExtKey, OrderRef, ResourceSelector, SchedTime, run_s};

use sim_core::engine::RandomEvents;
use sim_core::fixture::{DAY_S, date, sale};
use sim_core::ids::WorkRef;
use sim_core::random::Trial;
use sim_core::settings::PriorityRule;
use sim_core::world::Opening;

/// Work starts in the published schedule determine which lots become jobs.
fn expected(run: &Run, plant: &Plant, at: SchedTime, days: u32) -> BTreeSet<PlannedOrderId> {
    let end = day_of(plant, at) + Days::new(days.into());
    let schedule = &run.schedules.iter().find(|s| s.at == at).unwrap().schedule;
    schedule
        .operations
        .iter()
        .filter_map(|op| match op.work {
            WorkRef::Planned(id) if op.operation == 0 && day_of(plant, op.start_at) < end => {
                Some(id)
            }
            _ => None,
        })
        .collect()
}

/// Date of an instant of a random plant.
fn day_of(plant: &Plant, at: SchedTime) -> NaiveDate {
    plant.clock.date_at(at).unwrap()
}

#[test]
fn row_11_the_window_releases_scheduled_starts() {
    let (mut released, mut outside) = (0, 0);
    for seed in 0..60 {
        let (mut plant, options) = plant(seed);
        if seed % 2 == 0 {
            with_capacity(&mut plant);
        }
        for release_days in [0, 7, 14] {
            let run = plant.run(&Options {
                replan_days: 2,
                schedule_days: Some(1),
                release_days,
                ..options
            });
            if release_days == 0 {
                for (at, id) in &run.log.created {
                    assert!(
                        run.log
                            .started
                            .iter()
                            .any(|row| row.job == *id && row.at == *at)
                    );
                }
                continue;
            }
            for schedule in &run.schedules {
                let real: BTreeSet<_> = run
                    .log
                    .created
                    .iter()
                    .filter(|(at, _)| *at == schedule.at)
                    .map(|(_, id)| run.log.lots[id].1)
                    .collect();
                let rule = expected(&run, &plant, schedule.at, release_days);
                assert_eq!(
                    real, rule,
                    "plant {seed}, {release_days} days, {:?}",
                    schedule.at
                );
                released += real.len();
                let end = day_of(&plant, schedule.at) + Days::new(release_days.into());
                let plan = run.plans.iter().find(|p| p.at == schedule.plan_at).unwrap();
                outside += plan
                    .plan
                    .lots
                    .iter()
                    .filter(|lot| real.contains(&lot.id) && lot.release_date >= end)
                    .count();
            }
            assert!(
                run.log
                    .created
                    .iter()
                    .all(|(at, _)| run.schedules.iter().any(|s| s.at == *at))
            );
        }
    }
    println!("{released} released, {outside} of them after the window");
    assert!(released > 1_000);
}

#[test]
fn row_11_a_time_fence_makes_the_window_longer() {
    let mut b = PlantBuilder::new(60);
    let a = b.item("A");
    b.station("M1", &a.site_location_id, &[(0, DAY_S)], &[]);
    b.make(&a, 1, vec![step(10, "M1", 0, 3_600)], &[]);
    let sales = [4, 6, 8, 10, 12].map(|day| sale(&format!("{day:02}"), &a, 1, day));
    let mut plant = b.build(Opening {
        sales: sales.into(),
        ..Opening::default()
    });
    // Release dates of the new jobs, and the number that a window of these days contains.
    let created = |plant: &Plant, release_days, window| {
        let run = plant.run(&Options {
            days: 1,
            release_days,
            ..Options::default()
        });
        assert!(run.log.created.iter().all(|(at, _)| *at == hour(0, 0)));
        let real: BTreeSet<_> = run.log.lots.values().map(|(_, lot)| *lot).collect();
        let lots = &run.plans[0].plan.lots;
        assert_eq!(real, expected(&run, plant, hour(0, 0), window));
        let lots = lots.iter().filter(|lot| real.contains(&lot.id));
        lots.map(|lot| lot.release_date).collect::<Vec<_>>()
    };
    assert_eq!(created(&plant, 5, 5), [date(3)]);
    plant.catalog.policies[0].planning_time_fence_days = 7;
    // A new order can begin on day 7. The window has one day until the next plan and the
    // fence, so these orders become real before the next plan can move them.
    let dates = created(&plant, 5, 8);
    assert!(
        dates.len() >= 3 && dates.iter().all(|day| *day == date(7)),
        "{dates:?}"
    );
    // Without a release ahead, the fence makes no job real.
    assert_eq!(created(&plant, 0, 0), []);
}

/// Work left and latest start of each waiting operation, by the rule latest_start.
///
/// The latest start counts from the start of the run and not from the schedule. The work
/// left of an operation has its own quantity and that of all later ones.
fn latest_starts(plan: &Planned) -> BTreeMap<(OrderRef, ExtKey), (Vec<Decimal>, i128)> {
    let input = plan.sched_input();
    let mut result = BTreeMap::new();
    for order in &input.orders {
        if !matches!(
            WorkRef::from_order_ref(&order.order_ref),
            Some(WorkRef::Job(_))
        ) {
            continue;
        }
        let mut latest = i128::from(plan.at.0) + i128::from(order.due_at.0);
        let mut left = Vec::new();
        for op in order.operations.iter().rev() {
            let ResourceSelector::Specific(id) = &op.requirements[0].selector else {
                unreachable!("the random plants have no groups");
            };
            let station = input.resources.iter().find(|r| r.id == *id).unwrap();
            let mut calendars = input.calendars.iter();
            let calendar = calendars.find(|c| c.calendar_id == station.calendar_id);
            let open_s = u128::from(calendar.unwrap().weekly_open_s);
            assert!(open_s > 0);
            let run_s = run_s(&order.durable_key, op, station.efficiency_factor).unwrap();
            let work = u128::from(op.base_setup_s + run_s) * 604_800;
            latest -= i128::try_from(work.div_ceil(open_s)).unwrap();
            left.push(op.remaining_qty);
            let key = (order.order_ref.clone(), op.op_id.clone());
            result.insert(key, (left.clone(), latest));
        }
    }
    result
}

/// The scheduler sorts waiting work by priority, due time, latest start and key. A job
/// keeps all four. Only lost units change the latest start.
#[test]
fn row_09_waiting_jobs_never_change_their_order() {
    let (mut compared, mut waiting, mut closed) = (0, 0, 0);
    for seed in 0..60 {
        let (plant, mut options) = plant(seed);
        let events = RandomEvents::new(Trial { seed, number: 1 }, &all_events()).unwrap();
        options.events = Some(&events);
        options.release_days = 7;
        for rule in [
            PriorityRule::DueDate,
            PriorityRule::PriorityDueDate,
            PriorityRule::LatestStart,
        ] {
            let mut prepared = plant.prepare(&options);
            prepared.policy.priority_policy = rule;
            let run = plant.run_prepared(&prepared, &options);
            let mut known = BTreeMap::new();
            let mut starts = BTreeMap::new();
            for plan in &run.plans {
                for (key, (left, latest)) in latest_starts(plan) {
                    let first = starts.insert((key, left), latest);
                    waiting += usize::from(first.is_some());
                    assert_eq!(first.unwrap_or(latest), latest, "plant {seed}");
                }
                let calendars = plan.sched_input().calendars.iter();
                closed += calendars
                    .filter(|c| c.calendar_id.0.starts_with("busy "))
                    .count();
                for order in &plan.sched_input().orders {
                    if !matches!(
                        WorkRef::from_order_ref(&order.order_ref),
                        Some(WorkRef::Job(_))
                    ) {
                        continue;
                    }
                    // The times of the scheduler begin with its own start.
                    let due_at = plan.at.0 + order.due_at.0;
                    let place = (order.priority, due_at, order.durable_key.clone());
                    let first = known
                        .entry(order.order_ref.clone())
                        .or_insert(place.clone());
                    compared += usize::from(*first == place);
                    assert_eq!(*first, place, "plant {seed}");
                }
            }
        }
    }
    assert!(compared > 1_000, "{compared}");
    // The calendars of stations with running work or a repair keep their normal week.
    assert!(waiting > 1_000 && closed > 100, "{waiting} {closed}");
}

#[test]
fn overdue_needs_stay_separate_from_todays_needs() {
    let ordered = |closed: &[u32]| {
        let mut b = PlantBuilder::new(60);
        b.first_site(closed, 0);
        let p = b.item("P");
        b.catalog.buy(&p, 0);
        let plant = b.build(Opening {
            sales: vec![sale("1", &p, 1, 0), sale("2", &p, 2, 1)],
            ..Opening::default()
        });
        let run = plant.run(&Options {
            days: 2,
            release_days: 7,
            ..Options::default()
        });
        let lots = |day: usize| -> Vec<_> {
            let lots = run.plan_of(day).plan.lots.iter();
            lots.map(|lot| (lot.quantity, lot.release_date)).collect()
        };
        (lots(0), lots(1))
    };
    let row = |quantity, day| (units(quantity), date(day));
    // The first purchase goes out on day 0, so the second one stays alone.
    assert_eq!(ordered(&[]), (vec![row(1, 0), row(2, 1)], vec![row(2, 1)]));
    // Closing day 0 moves both releases to day 1. The original need dates still differ.
    assert_eq!(
        ordered(&[0]),
        (vec![row(1, 1), row(2, 1)], vec![row(1, 1), row(2, 1)])
    );
}

/// Two levels: a product with a made part and a bought part, and a transfer of the product.
fn small_chain() -> (Plant, Run) {
    let mut b = PlantBuilder::new(60);
    let [a, kit, p] = ["A", "K", "P"].map(|name| b.item(name));
    let east = b.site(&[], 0);
    let far = b.catalog.item_at("A", &east);
    b.catalog.transfer(&far, &a.site_location_id, 2);
    b.station("M1", &a.site_location_id, &[(0, DAY_S)], &[]);
    b.make(
        &a,
        1,
        vec![step(10, "M1", 0, 3_600)],
        &[(&kit, units(2), 0)],
    );
    b.make(
        &kit,
        0,
        vec![step(10, "M1", 0, 3_600)],
        &[(&p, units(3), 0)],
    );
    b.catalog.buy(&p, 3);
    let mut plant = b.build(Opening {
        sales: vec![sale("1", &far, 5, 10)],
        ..Opening::default()
    });
    // The kit is a phantom, so A takes the bought part directly.
    let policies = plant.catalog.policies.iter_mut();
    for policy in policies.filter(|row| row.item_id == kit.item_id) {
        policy.phantom = true;
    }
    let run = plant.run(&Options {
        days: 12,
        release_days: 7,
        ..Options::default()
    });
    (plant, run)
}

#[test]
fn the_schedule_has_previews_before_release() {
    let (_, run) = small_chain();
    let mut planned = 0;
    let mut previews = 0;
    for plan in &run.plans {
        let input = plan.sched_input();
        planned += plan.plan.lots.len();
        for row in &input.orders {
            match WorkRef::from_order_ref(&row.order_ref) {
                Some(WorkRef::Planned(id)) => {
                    assert!(plan.plan.lots.iter().any(|lot| lot.id == id));
                    previews += 1;
                }
                Some(WorkRef::Job(_)) => assert!(row.earliest_start_at.is_none()),
                None => unreachable!("the order has a reference"),
            }
        }
    }
    assert!(planned > 3);
    assert!(previews > 0);
    let (created, _) = run.log.created[0];
    let started = run.log.started[0].at;
    // The job is real at the plan and starts as soon as its part is there.
    assert!(created < started, "{created:?} {started:?}");
}

#[test]
fn overdue_sales_ship_while_more_sales_arrive_without_a_release_window() {
    let mut b = PlantBuilder::new(60);
    let a = b.item("A");
    let p = b.item("P");
    b.catalog.buy(&p, 4);
    b.station("M1", &a.site_location_id, &[(0, DAY_S)], &[]);
    b.make(
        &a,
        1,
        vec![step(10, "M1", 0, 3600)],
        &[(&p, Decimal::ONE, 0)],
    );
    let sales = (1..=15)
        .map(|day| sale(&format!("{day:02}"), &a, 1, day))
        .collect();
    let plant = b.build(Opening {
        sales,
        ..Opening::default()
    });
    let options = Options {
        days: 14,
        release_days: 0,
        ..Options::default()
    };
    let mut prepared = plant.prepare(&options);
    prepared.known_days = Some(1);
    let run = plant.run_prepared(&prepared, &options);
    for i in 0..8 {
        assert!(run.shipped(i).is_some(), "sale {i}");
    }
}
