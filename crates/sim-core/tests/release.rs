//! Which orders become real at a plan, and what the factory remembers of them.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Days, NaiveDate};
use common::random_plant::{all_events, plant, with_capacity};
use common::{Options, Planned, Plant, PlantBuilder, Run, hour, step, units};
use mrp_core::{
    DemandRef, LotGroup, LotOrigin, OrderType, PlannedOrderId, SupplyRef, SupplyType, TriggerType,
};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sched_core::{ExtKey, OrderRef, ResourceSelector, SchedTime, run_s};
use sim_core::SimError;
use sim_core::assign::{NewPlan, PlannedLot};
use sim_core::engine::RandomEvents;
use sim_core::fixture::{DAY_S, date, lot, midnight, node, part, peg, run as work, sale};
use sim_core::history::{BookedOperation, LotMemory};
use sim_core::ids::{JobId, PegSupply, SupplyKey, WorkRef};
use sim_core::random::Trial;
use sim_core::settings::PriorityRule;
use sim_core::world::{Opening, QueuedOperation, World};

/// The lots that the rule makes real at the plan, with whole groups.
fn expected(lots: &[PlannedLot], today: NaiveDate, days: u32) -> BTreeSet<PlannedOrderId> {
    let end = today + Days::new(days.into());
    let jobs = || lots.iter().filter(|lot| lot.order_type == OrderType::Work);
    let groups: BTreeSet<_> = jobs()
        .filter(|lot| lot.release_date < end)
        .map(|lot| lot.group.unwrap())
        .collect();
    let chosen = jobs().filter(|lot| groups.contains(&lot.group.unwrap()));
    chosen.map(|lot| lot.id).collect()
}

/// Date of an instant of a random plant.
fn day_of(plant: &Plant, at: SchedTime) -> NaiveDate {
    plant.clock.date_at(at).unwrap()
}

#[test]
fn row_11_the_window_releases_its_orders_and_the_rest_of_their_groups() {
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
            // Jobs that became real directly at their plan, before any work.
            for plan in &run.plans {
                let at_plan = run.log.lots.iter().filter(|(_, (at, _))| *at == plan.at);
                let real: BTreeSet<_> = at_plan.map(|(_, (_, lot))| *lot).collect();
                let today = day_of(&plant, plan.at);
                if release_days == 0 {
                    // Each job starts in the second in which it becomes real.
                    let started = |id: &JobId| run.log.started.iter().any(|row| row.job == *id);
                    assert!(run.log.lots.keys().all(started));
                    continue;
                }
                let rule = expected(&plan.plan.lots, today, release_days);
                assert_eq!(real, rule, "plant {seed}, {release_days} days, {today}");
                released += real.len();
                let end = today + Days::new(release_days.into());
                let lots = plan.plan.lots.iter().filter(|lot| real.contains(&lot.id));
                outside += lots.filter(|lot| lot.release_date >= end).count();
            }
            for (created, id) in &run.log.created {
                let plan = run.log.lots[id].0;
                assert!(release_days == 0 || *created == plan);
            }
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
        assert_eq!(real, expected(lots, date(0), window));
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

/// The only known reason for a changed plan without an event: a need is over before its
/// order can become real. All needs up to today are then one group.
#[test]
fn needs_that_are_over_join_the_needs_of_today() {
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
    // The site is closed on day 0, so nothing can go out before the next plan.
    assert_eq!(ordered(&[0]), (vec![row(1, 1), row(2, 1)], vec![row(3, 1)]));
}

fn origin(plan_date: u32, plan_release: u32, trigger_type: TriggerType) -> LotOrigin {
    LotOrigin {
        plan_date: date(plan_date),
        plan_release: date(plan_release),
        group: LotGroup {
            first_day: date(plan_date),
            end: Some(date(plan_date + 3)),
            trigger_type,
        },
        number: 1,
        priority: 0,
        refill_rank: false,
        available_date: None,
    }
}

fn no_value(_: &mrp_core::PoolNodeKey, _: Decimal) -> Result<Decimal, SimError> {
    Ok(Decimal::ZERO)
}

/// Makes ten units of A on day 1 that MRP planned for day 6, with a part for day 5.
fn early_job(units_end: u32) -> (World, SupplyKey) {
    let [a, p] = ["A", "P"].map(|name| node(name, "site"));
    let mut world = World::new(Opening {
        stock: vec![(p.clone(), units(20))],
        stations: vec![sched_core::ExtKey("M1".into())],
        ..Opening::default()
    })
    .unwrap();
    let mut row = lot(1, OrderType::Work, &a, 10);
    row.release_date = date(5);
    row.memory = Some(LotMemory {
        origin: origin(6, 5, TriggerType::MrpShortage),
        units_end: date(units_end),
        group_end: date(9),
    });
    row.booked = Some(vec![BookedOperation {
        work_center_id: mrp_core::ExtKey("M1".into()),
        days: BTreeMap::from([(date(5), 3_600)]),
    }]);
    let need = part(&mut row, 1, 0, &p, 20);
    world
        .apply_plan(NewPlan {
            lots: vec![row],
            pegs: vec![peg(need.key, PegSupply::Stock, 20)],
            needs: vec![need],
        })
        .unwrap();
    let id = world.create_job(PlannedOrderId(1));
    let station = sched_core::ExtKey("M1".into());
    let entry = QueuedOperation {
        work: WorkRef::Job(id),
        operation: 0,
        start_at: midnight(1),
        end_at: hour(1, 1),
    };
    world.set_queues(BTreeMap::from([(station, vec![entry])]), Vec::new());
    world
        .take_parts(id, 0, MaterialScope::Operation, no_value)
        .unwrap();
    world.start_operation(id, 0, work(Some("M1"), midnight(1), hour(1, 1)));
    world.end_operation(id, 0);
    world
        .finish_job(id, units(9), hour(1, 1), Decimal::ZERO)
        .unwrap();
    let key = SupplyKey::Job(id);
    assert_eq!(world.history().orders()[&key].units, units(0));
    world.release(key).unwrap();
    (world, key)
}

#[test]
fn a_closed_order_is_remembered_until_all_its_values_end() {
    // The units of a refill count for the days that it covers.
    for units_end in [6, 8] {
        let (mut world, key) = early_job(units_end);
        for day in 2..12 {
            world.forget(date(day));
            let order = world.history().orders().get(&key);
            assert_eq!(order.is_some(), day < units_end.max(6), "day {day}");
            if let Some(order) = order {
                // Only good units count, and all parts that the job took.
                assert_eq!(order.units, units(9));
                assert_eq!(order.parts[0].quantity, units(20));
                assert_eq!(&*order.parts[0].path[0], "P");
            }
            assert_eq!(world.history().groups().count(), usize::from(day < 9));
            // The day of its hours is over on day 6.
            assert_eq!(world.history().hours().len(), usize::from(day <= 5));
        }
    }
}

#[test]
fn an_open_order_is_remembered_after_all_its_dates() {
    let a = node("A", "site");
    let mut world = World::new(Opening::default()).unwrap();
    let mut row = lot(1, OrderType::Purchase, &a, 10);
    row.memory = Some(LotMemory {
        origin: origin(2, 1, TriggerType::MrpShortage),
        units_end: date(2),
        group_end: date(5),
    });
    world
        .apply_plan(NewPlan {
            lots: vec![row],
            ..NewPlan::default()
        })
        .unwrap();
    let id = world.place_purchase(PlannedOrderId(1), date(1));
    world.forget(date(30));
    assert_eq!(world.history().orders().len(), 1);
    // Goods in processing are still open.
    world
        .receive_purchase(id, midnight(31), Decimal::ZERO)
        .unwrap();
    world.forget(date(31));
    assert_eq!(world.history().orders().len(), 1);
    world.release(SupplyKey::Purchase(id)).unwrap();
    world.forget(date(31));
    assert!(world.history().orders().is_empty());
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
fn mrp_gets_the_history_of_every_real_order() {
    let (_, run) = small_chain();
    assert_eq!(run.shipped(0), Some(hour(10, 0)));
    let mut seen = BTreeSet::new();
    for plan in &run.plans {
        let today = plan.input.snapshot_date;
        let history = plan.input.history.as_ref().unwrap();
        let lines = plan
            .input
            .demands
            .iter()
            .filter_map(|row| match &row.demand {
                demand @ DemandRef::WorkOrderOperationLine(_) => Some(demand),
                _ => None,
            });
        // Each open part has its row, with one key for each level.
        let open = history.orders.iter().flat_map(|row| &row.open_parts);
        let open: Vec<_> = open.collect();
        assert!(open.iter().map(|row| &row.demand).eq(lines));
        assert!(open.iter().all(|row| row.line_path.len() == 2));
        for order in &history.orders {
            let SupplyRef::External { supply_type, id } = &order.supply else {
                unreachable!("a planned order has no history")
            };
            seen.insert(*supply_type);
            let supply = plan.input.supplies.iter();
            let supply = supply.filter(|row| (row.supply_type, &row.id) == (*supply_type, id));
            let early = !order.early_units.is_zero();
            // The order is open, or its goods are in stock too early.
            assert!(supply.count() == 1 || early || today < order.origin.plan_release);
            assert!(!early || today < order.origin.plan_date);
            assert!(order.early_parts.is_empty() || today < order.origin.plan_release);
        }
        // Every group of these orders has a row until its end.
        for order in &history.orders {
            let row = history.groups.iter();
            let mut row =
                row.filter(|row| (&row.node, row.group) == (&order.node, order.origin.group));
            assert_eq!(row.next().is_some(), order.origin.group.end > Some(today));
        }
    }
    let types = [
        SupplyType::PurchaseOrderLine,
        SupplyType::WorkOrder,
        SupplyType::TransferInTransit,
    ];
    assert!(types.iter().all(|row| seen.contains(row)), "{seen:?}");
}

#[test]
fn with_a_release_ahead_the_schedule_has_only_real_orders() {
    let (_, run) = small_chain();
    let mut planned = 0;
    for plan in &run.plans {
        let input = plan.sched_input();
        let refs = input
            .orders
            .iter()
            .map(|row| WorkRef::from_order_ref(&row.order_ref));
        assert!(refs.flatten().all(|work| matches!(work, WorkRef::Job(_))));
        // A released job has no earliest start.
        assert!(
            input
                .orders
                .iter()
                .all(|row| row.earliest_start_at.is_none())
        );
        planned += plan.plan.lots.len();
    }
    assert!(planned > 3);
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
