//! What MRP and the scheduler see of the factory at a replan.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use common::random_plant::{all_events, plant};
use common::{HOUR, Options, Plant, PlantBuilder, Run, hour, step, units};
use mrp_core::{
    CapacityDay, CapacityInput, CapacityOperation, DemandOccurrence, DemandRef, ExpiringStock,
    ExtKey, OrderType, PoolNodeKey, SupplyOccurrence, SupplyType, WorkCenterCapacity,
};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sched_core::{ResourceGroup, ResourceSelector, RunDuration};
use sim_core::assign::NewPlan;
use sim_core::engine::{NoObserver, Planner, RandomEvents};
use sim_core::fixture::{DAY_S, date, lot, part, peg, purchase, sale};
use sim_core::ids::{JobId, PegSupply, PurchaseId, SupplyKey};
use sim_core::input::{PlanningInputs, SalesDetails};
use sim_core::planner::NoWatch;
use sim_core::random::Trial;
use sim_core::settings::{Events, LateVariant, Range, ReleasedWorkDates};
use sim_core::world::{Opening, OperationStatus};

const ALL_DAY: &[(i64, i64)] = &[(0, DAY_S)];

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// The percent change that multiplies the planned value by this factor.
fn times(factor: &str) -> Range {
    let change = (decimal(factor) - Decimal::ONE) * Decimal::ONE_HUNDRED;
    Range::normal(change, change)
}

fn random(events: &Events) -> RandomEvents {
    RandomEvents::new(Trial { seed: 1, number: 1 }, events).unwrap()
}

fn supply_of<'a>(run: &'a Run, day: usize, node: &PoolNodeKey) -> &'a SupplyOccurrence {
    let rows = run.plan_of(day).input.supplies.iter();
    let rows: Vec<_> = rows.filter(|row| row.node == *node).collect();
    let [row] = rows[..] else {
        unreachable!("one supply of {node:?} on day {day}, got {rows:?}")
    };
    row
}

/// A lot of ten that takes 24 hours from day 1 and is planned for day 2.
fn one_job(parts: i64) -> (Plant, [PoolNodeKey; 2]) {
    let mut b = PlantBuilder::new(60);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    let steps = vec![step(10, "M1", 0, 12 * 3_600), step(20, "M1", 0, 12 * 3_600)];
    b.make(&a, 1, steps, &[(&p, units(1), 0)]);
    b.catalog.buy(&p, 4);
    let plant = b.build(Opening {
        stock: vec![(p.clone(), units(parts))],
        sales: vec![sale("1", &a, 10, 2)],
        ..Opening::default()
    });
    (plant, [a, p])
}

#[test]
fn an_open_job_past_its_date_keeps_it_with_the_time_that_it_needs() {
    let events = random(&Events {
        run_time_pct: Some(times("5")),
        ..Events::default()
    });
    let (plant, [a, _]) = one_job(10);
    let run = plant.run(&Options {
        days: 8,
        events: Some(&events),
        ..Options::default()
    });
    // Two operations of 60 hours from day 1 to day 6.
    assert_eq!(
        run.work(&a),
        [(0, hour(1, 0), hour(3, 12)), (1, hour(3, 12), hour(6, 0))]
    );
    let row = |day| {
        let row = supply_of(&run, day, &a);
        assert!(row.started);
        assert_eq!(row.start_date, Some(date(1)));
        assert_eq!(row.fixed_receipt_date, row.available_date);
        (row.fixed_receipt_date.unwrap(), row.remaining_run_days)
    };
    // Until its date, the job keeps the planned interval.
    assert_eq!(row(2), (date(2), Some(0)));
    // The first operation ends on day 3 at 12:00. The second needs 12 hours.
    // MRP itself expects a job past its date on the day of the plan.
    assert_eq!(row(3), (date(2), Some(1)));
    // The second operation runs until day 6.
    assert_eq!(row(4), (date(2), Some(2)));
    assert_eq!(row(5), (date(2), Some(1)));
    for plan in &run.plans[2..] {
        assert_eq!(plan.ordered(&a), units(0), "plan at {:?}", plan.at);
    }
    assert_eq!(run.shipped(0), Some(hour(6, 0)));
}

#[test]
fn a_job_that_did_not_start_does_not_get_a_second_lot() {
    let events = random(&Events {
        variable_consumption_pct: Some(times("1.5")),
        ..Events::default()
    });
    for scope in [MaterialScope::Operation, MaterialScope::Order] {
        let (mut plant, [a, p]) = one_job(10);
        plant.catalog.boms[0].components[0].variable_consumption = true;
        let run = plant.run(&Options {
            days: 9,
            scope,
            events: Some(&events),
            ..Options::default()
        });
        // The job is real on day 1, but it needs 15 parts and gets them on day 6.
        assert_eq!(run.log.created.len(), 1);
        assert_eq!(run.work(&a)[0].1, hour(6, 0));
        for day in 2..=6 {
            let row = supply_of(&run, day, &a);
            assert!(!row.started);
            assert_eq!(row.fixed_receipt_date, Some(date(2)));
            assert_eq!(run.plan_of(day).ordered(&a), units(0), "day {day}");
            let parts = run.plan_of(day).input.demands.iter();
            let parts: Vec<_> = parts.filter(|row| row.node == p).collect();
            assert_eq!(parts[0].quantity, units(15));
            // The lot was released on day 1. No later schedule moves this date.
            assert_eq!(parts[0].need_date, date(1), "day {day}");
        }
        assert_eq!(run.plan_of(2).ordered(&p), units(5));
        for day in 3..9 {
            assert_eq!(run.plan_of(day).ordered(&p), units(0), "day {day}");
        }
    }
}

#[test]
fn a_daily_plan_does_not_make_the_same_goods_twice() {
    let mut made = 0;
    for seed in 0..60 {
        let (plant, options) = plant(seed);
        let run = plant.run(&Options {
            replan_days: 1,
            max_days_early: -1,
            ..options
        });
        let finished = run.log.finished.iter().map(|(_, _, job, _)| job);
        let mut jobs = BTreeMap::<_, Decimal>::new();
        for job in finished.chain(run.world.jobs().values()) {
            *jobs.entry(&*job.node).or_default() += job.quantity;
        }
        for (node, quantity) in jobs {
            let shipped = run.world.sales().iter();
            let shipped = shipped.filter(|sale| sale.shipped_at.is_some());
            let shipped = shipped.map(|sale| (&sale.order.node, sale.order.quantity));
            let taken = run.log.taken.iter().flat_map(|(_, _, parts)| parts);
            let used = taken.chain(&run.log.sent).map(|(node, q)| (node, *q));
            let open = run.world.assignments().needs();
            let open = open.map(|(_, need)| (need.node(), need.open()));
            let needs = shipped.chain(used).chain(open);
            let needed: Decimal = needs.filter(|row| row.0 == node).map(|row| row.1).sum();
            let stock = plant.opening.stock.iter().filter(|row| row.0 == *node);
            let stock: Decimal = stock.map(|row| row.1).sum();
            let most = (needed - stock).max(units(0));
            assert!(
                quantity <= most,
                "plant {seed}: {quantity} of {node:?} for a need of {most}"
            );
            made += 1;
        }
    }
    assert!(made > 100, "only {made} made items");
}

#[test]
fn a_late_job_gets_its_parts_before_the_end_of_the_run() {
    // Late operations wait for parts that MRP must not plan for a later day.
    let (mut plant, options) = plant(236);
    for step in plant.schedule.operations.values_mut().flatten() {
        step.run_interruptible = true;
    }
    let run = plant.run(&Options {
        days: 35,
        replan_days: 1,
        ..options
    });
    let late = run.world.sales().iter().filter(|s| s.shipped_at.is_none());
    let late: Vec<_> = late.map(|sale| &sale.order.durable_key).collect();
    assert!(late.is_empty(), "never shipped: {late:?}");
}

#[test]
fn goods_in_processing_stay_a_supply_until_they_are_usable() {
    let mut b = PlantBuilder::new(60);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.first_site(&[], 9 * HOUR);
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(&a, 0, vec![step(10, "M1", 0, 3_600)], &[(&p, units(1), 0)]);
    b.catalog.buy(&p, 20);
    b.processing(&p, 3);
    b.processing(&a, 2);
    let plant = b.build(Opening {
        purchases: vec![purchase("1", &p, 4, 1)],
        sales: vec![sale("1", &a, 4, 7)],
        ..Opening::default()
    });
    let run = plant.run(&Options {
        days: 9,
        ..Options::default()
    });
    // Received on day 1 at 9:00 and usable on day 4 at 9:00.
    assert_eq!(run.log.arrived[0].0, hour(1, 9));
    for day in 2..=4 {
        let row = supply_of(&run, day, &p);
        assert_eq!(row.supply_type, SupplyType::PurchaseOrderLine);
        assert_eq!(row.remaining_qty, units(4));
        assert_eq!(row.fixed_receipt_date, Some(date(4)));
        assert_eq!(row.available_date, Some(date(4)));
        assert_eq!(row.gr_processing_days, 0);
        assert_eq!(run.plan_of(day).ordered(&p), units(0));
        // The scheduler knows the second.
        let pools = &run.plan_of(day).sched_input().pools;
        let ready = hour(4 - u32::try_from(day).unwrap(), 9);
        assert!(
            pools
                .iter()
                .filter(|pool| pool.item_id.0 == p.item_id.0)
                .flat_map(|pool| &pool.receipts)
                .any(|r| r.qty == units(4) && r.at == ready)
        );
    }
    assert_eq!(run.work(&a)[0].1, hour(5, 0));
    // The made units are in processing on day 6.
    let row = supply_of(&run, 6, &a);
    assert_eq!(
        (row.supply_type, row.available_date, row.remaining_run_days),
        (SupplyType::WorkOrder, Some(date(7)), None)
    );
    assert_eq!(run.plan_of(6).ordered(&a), units(0));
    assert_eq!(run.shipped(0), Some(hour(7, 9)));
}

#[test]
fn only_a_job_or_an_ordered_transfer_of_a_random_plant_has_a_receipt_in_the_past() {
    let mut open = 0;
    for seed in 0..60 {
        let (plant, mut options) = plant(seed);
        let events = all_events();
        let events = RandomEvents::new(Trial { seed, number: 1 }, &events).unwrap();
        options.events = Some(&events);
        for plan in &plant.run(&options).plans {
            for row in &plan.input.supplies {
                // Work and goods at the origin can be late without a new promise.
                let job = row.supply_type == SupplyType::WorkOrder;
                let waits = row.supply_type == SupplyType::TransferAwaitingDispatch;
                assert!(
                    job || waits
                        || row.revised_eta_date.or(row.fixed_receipt_date)
                            >= Some(plan.input.snapshot_date),
                    "plant {seed}: {row:?}"
                );
                assert!(row.available_date >= row.fixed_receipt_date);
                open += usize::from(job);
            }
        }
    }
    assert!(open > 200, "only {open} open jobs");
}

#[test]
fn part_use_follows_both_component_yields_below_a_phantom() {
    let mut b = PlantBuilder::new(60);
    let [a, kit, p] = ["A", "K", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    let steps = vec![step(10, "M1", 0, 60), step(20, "M1", 0, 60)];
    b.make(&a, 0, steps, &[(&kit, units(5), 1)]);
    b.make(&kit, 0, vec![step(10, "M1", 0, 60)], &[(&p, units(2), 0)]);
    b.catalog.buy(&p, 1);
    let mut plant = b.build(Opening {
        stock: vec![(p.clone(), units(1_000))],
        sales: vec![sale("1", &a, 12, 0)],
        ..Opening::default()
    });
    let policies = plant.catalog.policies.iter_mut();
    for policy in policies.filter(|row| row.item_id == kit.item_id) {
        policy.phantom = true;
    }
    for bom in &mut plant.catalog.boms {
        bom.components[0].variable_consumption = true;
        bom.components[0].component_yield_pct = decimal("90.909091");
        // The parts are counted in packs of four.
        bom.components[0].comp_rate = units(4);
    }
    for source in &mut plant.catalog.sources {
        if source.parent_stock_rate.is_some() {
            // A is stored in dozens and the kit in pairs.
            let pair = source.item_id == kit.item_id;
            source.parent_stock_rate = Some(units(if pair { 2 } else { 12 }));
        }
    }
    // 12 pieces are one dozen: 5 * 4 kits, which are 10 pairs with 2 * 4 parts each.
    for (factor, used) in [(None, "96.8"), (Some("1"), "96.8"), (Some("1.25"), "121")] {
        let events = factor.map(|text| {
            random(&Events {
                variable_consumption_pct: Some(times(text)),
                ..Events::default()
            })
        });
        let run = plant.run(&Options {
            days: 1,
            events: events.as_ref(),
            ..Options::default()
        });
        let [(_, _, parts)] = &run.log.taken[1..] else {
            unreachable!("two operations, got {:?}", run.log.taken)
        };
        // Without a random use, the plan with both allowances counts.
        let all: Decimal = run.log.taken.iter().flat_map(|t| &t.2).map(|t| t.1).sum();
        assert_eq!(all, decimal(used), "{factor:?} {parts:?}");
    }
}

#[test]
fn row_04_a_late_purchase_from_before_the_start_causes_no_second_one() {
    for (days_late, processing, wanted) in [
        (1, 0, None),
        (5, 2, None),
        (10, 0, None),
        (10, 2, None),
        (0, 0, Some(2)),
        (5, 2, Some(2)),
    ] {
        let mut b = PlantBuilder::new(60);
        let p = b.item("P");
        b.catalog.buy(&p, 1);
        b.processing(&p, processing);
        let mut open = purchase("1", &p, 4, 3);
        // Somebody ordered the goods for an earlier day than the vendor promised.
        open.wanted_date = wanted.map(date);
        let first = open.wanted_date.unwrap_or(date(3));
        let plant = b.build(Opening {
            purchases: vec![open],
            sales: vec![sale("1", &p, 4, wanted.unwrap_or(3) + processing)],
            ..Opening::default()
        });
        let events = (days_late > 0).then(|| {
            random(&Events {
                late_purchases: Some(LateVariant {
                    percent: Decimal::ONE_HUNDRED,
                    days: Range::normal(units(days_late), units(days_late)),
                }),
                ..Events::default()
            })
        });
        let run = plant.run(&Options {
            days: 20,
            events: events.as_ref(),
            ..Options::default()
        });
        let name = format!("{days_late} {processing} {wanted:?}");
        for plan in &run.plans {
            assert_eq!(plan.ordered(&p), units(0), "{name} at {:?}", plan.at);
            // The first date is in the row as soon as another date is expected.
            for row in &plan.input.supplies {
                let expected = Some(first)
                    .filter(|date| Some(*date) < row.revised_eta_date.or(row.fixed_receipt_date));
                assert_eq!(row.wanted_date, expected, "{name}: {row:?}");
            }
        }
        let arrival = 3 + u32::try_from(days_late).unwrap() + processing;
        assert_eq!(run.shipped(0), Some(hour(arrival, 0)), "{name}");
    }
}

#[test]
fn row_04_a_purchase_past_its_date_arrives_from_the_start_on_and_causes_no_second_one() {
    let before = |days| date(0).checked_sub_days(chrono::Days::new(days));
    for (days_late, processing, wanted) in [
        (0, 0, None),
        // Another purchase is faster than these goods, but the need already has them.
        (4, 2, None),
        (0, 2, before(5)),
        (4, 2, before(5)),
    ] {
        let buyer = || {
            let mut b = PlantBuilder::new(60);
            let p = b.item("P");
            b.catalog.buy(&p, 1);
            b.processing(&p, processing);
            (b, p)
        };
        let (mut b, p) = buyer();
        b.catalog.po(&p, 4, 0);
        let mut snapshot = b.catalog.build();
        let row = &mut snapshot.supplies[0];
        (row.fixed_receipt_date, row.wanted_date) = (before(3), wanted);
        let first = wanted.or(before(3)).unwrap();
        let inputs = PlanningInputs::new(snapshot, &SalesDetails::default(), vec![]);
        let mut opening = inputs.unwrap().opening;
        let purchase = &opening.purchases[0];
        let dates = (purchase.promised_date, purchase.wanted_date);
        assert_eq!(dates, (date(0), Some(first)));

        opening.sales = vec![sale("1", &p, 4, 0)];
        let events = (days_late > 0).then(|| {
            random(&Events {
                late_purchases: Some(LateVariant {
                    percent: Decimal::ONE_HUNDRED,
                    days: Range::normal(units(days_late), units(days_late)),
                }),
                ..Events::default()
            })
        });
        let run = buyer().0.build(opening).run(&Options {
            days: 10,
            events: events.as_ref(),
            ..Options::default()
        });
        let name = format!("{days_late} {processing} {wanted:?}");
        for plan in &run.plans {
            assert_eq!(plan.ordered(&p), units(0), "{name} at {:?}", plan.at);
        }
        // The days of the event count from the start date and not from the old date.
        let usable = u32::try_from(days_late).unwrap() + processing;
        assert_eq!(run.shipped(0), Some(hour(usable, 0)), "{name}");
    }
}

#[test]
fn an_ordered_transfer_keeps_its_identifier_and_its_dates_until_its_goods_come() {
    let mut b = PlantBuilder::new(60);
    let west = b.item("P");
    let site = b.site(&[], 0);
    let east = b.catalog.item_at("P", &site);
    b.catalog.transfer(&west, &site, 2);
    b.catalog.buy(&east, 1);
    let plant = b.build(Opening {
        sales: vec![sale("1", &west, 6, 4)],
        ..Opening::default()
    });
    // The goods arrive at the origin on day 5 and not on day 2.
    let events = random(&Events {
        late_purchases: Some(LateVariant {
            percent: Decimal::ONE_HUNDRED,
            days: Range::normal(units(3), units(3)),
        }),
        ..Events::default()
    });
    let run = plant.run(&Options {
        days: 10,
        events: Some(&events),
        ..Options::default()
    });
    let (ordered, id) = run.log.ordered[0];
    assert_eq!(ordered, hour(2, 0));
    for day in 3..=6 {
        let input = &run.plan_of(day).input;
        let row = input.supplies.iter().find(|row| row.id == id.key());
        let row = row.unwrap();
        assert_eq!((&row.node, row.remaining_qty), (&west, units(6)));
        let line = DemandRef::TransferOrderLine(id.key());
        let goods = input.demands.iter().find(|row| row.demand == line);
        if day <= 5 {
            let goods = goods.unwrap();
            assert_eq!(row.supply_type, SupplyType::TransferAwaitingDispatch);
            assert_eq!(row.start_date, Some(date(2)));
            assert_eq!(goods.node, east);
            // The planned departure never changes.
            assert_eq!((goods.need_date, goods.quantity), (date(2), units(6)));
        } else {
            assert_eq!(row.supply_type, SupplyType::TransferInTransit);
            assert_eq!(goods, None);
        }
    }
    assert_eq!(run.log.dispatched[0].0, hour(5, 0));
    assert_eq!(run.shipped(0), Some(hour(7, 0)));
}

#[test]
fn free_units_give_a_job_its_place_in_the_schedule() {
    // The job needs ten parts and its supply brings eight. The plan says nothing
    // about the units in stock, as after a delivery with too few units.
    for (stock, planned) in [(4, true), (2, true), (1, false)] {
        let mut b = PlantBuilder::new(60);
        let [a, p] = ["A", "P"].map(|name| b.item(name));
        b.station("M1", &a.site_location_id, ALL_DAY, &[]);
        b.make(&a, 1, vec![step(10, "M1", 0, 3_600)], &[(&p, units(1), 0)]);
        b.catalog.buy(&p, 4);
        let plant = b.build(Opening {
            stock: vec![(p.clone(), units(stock))],
            purchases: vec![purchase("1", &p, 8, 1)],
            ..Opening::default()
        });
        let mut world = plant.world();
        let mut job = lot(1, OrderType::Work, &a, 10);
        job.bom_revision_id = Some(plant.catalog.boms[0].id.clone());
        let need = part(&mut job, 1, 0, &p, 10);
        let supply = PegSupply::Order(SupplyKey::Purchase(PurchaseId(1)));
        world
            .apply_plan(NewPlan {
                links: sched_core::shared::SupplyLinks::Fixed,
                lots: vec![job],
                pegs: vec![peg(need.key, supply, 8)],
                needs: vec![need],
            })
            .unwrap();
        let prepared = plant.prepare(&Options::default());
        let mut planner = prepared.planner(NoWatch);
        let schedule = planner.schedule(date(0), hour(0, 0), &world).unwrap();
        let starts: Vec<_> = schedule.operations.iter().map(|row| row.start_at).collect();
        // The purchase arrives at the first second of day 1.
        assert_eq!(starts, if planned { vec![hour(1, 0)] } else { vec![] });
        // The input gives no units away.
        assert_eq!(world.stock().balance(&p).free(), units(stock));
    }
}

fn with_capacity(plant: &mut Plant, rates: &[(&str, i64, i64)]) {
    let day = CapacityDay {
        station_s: DAY_S,
        bucket_s: DAY_S,
    };
    let center = |name: &str| WorkCenterCapacity {
        number: name.to_owned(),
        unlimited: false,
        weekly: [day; 7],
        dates: BTreeMap::new(),
    };
    let revision = plant.catalog.boms[0].id.clone();
    let route = rates.iter().map(|(name, setup_s, rate)| CapacityOperation {
        bom_operation_id: ExtKey(format!("op {name}")),
        work_center_id: ExtKey((*name).to_owned()),
        setup_s: units(*setup_s),
        run_rate: units(*rate),
    });
    plant.catalog.capacity = Some(CapacityInput {
        work_centers: rates
            .iter()
            .map(|(name, ..)| (ExtKey((*name).to_owned()), center(name)))
            .collect(),
        routes: BTreeMap::from([(revision, route.collect())]),
        ..CapacityInput::default()
    });
}

/// Ten units of A with one operation on each of three stations, which MRP plans with hours.
fn three_stations() -> (Plant, PoolNodeKey) {
    let mut b = PlantBuilder::new(60);
    let a = b.item("A");
    for name in ["M1", "M2", "M3"] {
        b.station(name, &a.site_location_id, ALL_DAY, &[]);
    }
    let steps = [("M1", 6), ("M2", 30), ("M3", 5)];
    let steps = steps.iter().zip([10, 20, 30]);
    let steps = steps.map(|((name, hours), line)| step(line, name, 0, hours * 3_600));
    b.make(&a, 3, steps.collect(), &[]);
    let mut plant = b.build(Opening {
        sales: vec![sale("1", &a, 10, 9)],
        ..Opening::default()
    });
    // One hour for ten units and the rest as setup, so MRP and the stations agree.
    let rates = [("M1", 5), ("M2", 29), ("M3", 4)];
    with_capacity(
        &mut plant,
        &rates.map(|(name, setup)| (name, setup * HOUR, 10)),
    );
    (plant, a)
}

/// Seconds of real work by work center and day in the input of MRP.
fn booked(run: &Run, day: usize) -> BTreeMap<(String, NaiveDate), i64> {
    let capacity = run.plan_of(day).input.capacity.as_ref().unwrap();
    assert_eq!(capacity.existing_orders, []);
    let mut booked = BTreeMap::new();
    for row in &capacity.stored_operations {
        for (date, seconds) in &row.days {
            *booked
                .entry((row.work_center_id.0.clone(), *date))
                .or_default() += seconds;
        }
    }
    booked
}

#[test]
fn a_job_keeps_the_days_that_mrp_booked_until_they_are_over() {
    let (plant, a) = three_stations();
    let run = plant.run(&Options {
        work_dates: ReleasedWorkDates::Planned,
        days: 12,
        release_days: 7,
        ..Options::default()
    });
    // The work begins at once, so the job ends long before the days of MRP.
    let [(created, _)] = run.log.created[..] else {
        unreachable!("one job, got {:?}", run.log.created)
    };
    let release = usize::try_from(created.0 / DAY_S).unwrap();
    let finished = run.log.finished[0].0;
    let lot = &run.plan_of(release).plan.lots[0];
    assert_eq!(*lot.node, a);
    let planned: BTreeMap<_, _> = lot
        .booked
        .iter()
        .flatten()
        .flat_map(|row| {
            let center = row.work_center_id.0.clone();
            let days = row.days.iter();
            days.map(move |(date, seconds)| ((center.clone(), *date), *seconds))
        })
        .collect();
    let last = planned.keys().map(|(_, date)| *date).max().unwrap();
    assert!(plant.midnight(last) > finished, "{last} {finished:?}");
    assert_eq!(planned.values().sum::<i64>(), (6 + 30 + 5) * HOUR);
    for day in release + 1..12 {
        let today = date(u32::try_from(day).unwrap());
        let mut open = planned.clone();
        open.retain(|(_, date), _| *date >= today);
        assert_eq!(booked(&run, day), open, "day {day}");
        // Nobody works on a day that is over, so nothing is late.
        let capacity = run.plan_of(day).input.capacity.as_ref().unwrap();
        assert!(capacity.past_open_s.is_empty());
    }
    assert!(booked(&run, 11).is_empty());
}

#[test]
fn work_that_the_schedule_places_in_fewer_hours_leaves_no_open_hours() {
    let (mut plant, a) = three_stations();
    // The stations need less than half of the time that MRP books.
    for station in &mut plant.schedule.resources {
        station.efficiency_factor = units(2);
    }
    for route in plant.schedule.operations.values_mut() {
        for (step, hours) in route.iter_mut().zip([5, 25, 4]) {
            step.run_duration = RunDuration::RatePerHour(units(10) / units(hours));
        }
    }
    // The other jobs wait behind the first one.
    for (number, day) in [("2", 10), ("3", 11)] {
        plant.opening.sales.push(sale(number, &a, 10, day));
    }
    let run = plant.run(&Options {
        days: 8,
        release_days: 14,
        work_dates: ReleasedWorkDates::Schedule,
        ..Options::default()
    });
    assert_eq!(run.log.created.len(), 3);
    assert!(!booked(&run, 1).is_empty());
    for plan in &run.plans {
        let capacity = plan.input.capacity.as_ref().unwrap();
        assert!(
            capacity.past_open_s.is_empty(),
            "{:?}",
            capacity.past_open_s
        );
    }
}

#[test]
fn hours_of_past_days_that_are_still_open_have_their_own_place() {
    let (plant, _) = three_stations();
    // The second operation takes ten times as long as planned.
    let events = random(&Events {
        run_time_pct: Some(times("10")),
        ..Events::default()
    });
    let run = plant.run(&Options {
        days: 14,
        events: Some(&events),
        release_days: 7,
        ..Options::default()
    });
    let past = |day: usize| {
        let capacity = run.plan_of(day).input.capacity.as_ref().unwrap();
        capacity.past_open_s.clone()
    };
    // All booked days are over on day 12, and the work of the last station is still open.
    assert!(booked(&run, 12).is_empty());
    assert_eq!(past(12)[&ExtKey("M3".into())], 5 * HOUR);
    assert!(run.log.finished.is_empty());
}

#[test]
fn mrp_can_use_the_dates_of_the_last_schedule() {
    let (plant, a) = three_stations();
    let run = plant.run(&Options {
        days: 12,
        release_days: 14,
        work_dates: ReleasedWorkDates::Schedule,
        ..Options::default()
    });
    // The preview reserves day 7 and day 8. The next schedule can start the real job earlier.
    assert_eq!(run.log.created, [(hour(0, 0), JobId(1))]);
    let row = |station: &str, day, hours| ((station.to_owned(), date(day)), hours * HOUR);
    assert_eq!(
        booked(&run, 1),
        BTreeMap::from([
            row("M1", 7, 6),
            row("M2", 7, 18),
            row("M2", 8, 12),
            row("M3", 8, 5)
        ])
    );
    let supply = supply_of(&run, 1, &a);
    assert_eq!(supply.revised_eta_date, Some(date(8)));
    // The planned date stays in the row.
    assert_eq!(
        supply.fixed_receipt_date,
        Some(run.plans[0].plan.lots[0].receipt_date)
    );
    assert_eq!(run.log.finished[0].0, hour(2, 17));
    // Finished work uses no hours.
    assert!(booked(&run, 3).is_empty());
}

#[test]
fn a_shipped_sale_without_a_date_consumes_no_forecast() {
    let mut b = PlantBuilder::new(60);
    let p = b.item("P");
    b.catalog.buy(&p, 1);
    b.catalog.forecast(&p, 8, 5);
    let plant = b.build(Opening {
        stock: vec![(p.clone(), units(5))],
        sales: vec![sale("1", &p, 5, 0)],
        ..Opening::default()
    });
    let options = Options {
        days: 3,
        ..Options::default()
    };
    let ordered = |undated: bool| {
        let mut prepared = plant.prepare(&options);
        if undated {
            let demand = prepared.inputs.sales[0].demand.clone();
            prepared.inputs.undated.insert(demand);
        }
        let run = plant.run_prepared(&prepared, &options);
        assert_eq!(run.shipped(0), Some(hour(0, 0)));
        [0, 1, 2].map(|day| run.plan_of(day).ordered(&p))
    };
    // The sale of the first day takes five of the eight units of the forecast.
    assert_eq!(ordered(false), [units(3); 3]);
    assert_eq!(ordered(true), [units(3), units(8), units(8)]);
}

/// The text of the error that ends a run of this plant.
fn failure(plant: &Plant, days: u32) -> Option<String> {
    let options = Options {
        days,
        ..Options::default()
    };
    let prepared = plant.prepare(&options);
    let mut planner = prepared.planner(NoWatch);
    let result = plant.run_with(&options, &mut planner, &mut NoObserver);
    let error = result.err()?;
    assert!(error.is_invalid_plan(), "{error}");
    Some(error.to_string())
}

#[test]
fn a_lot_that_works_longer_than_a_schedule_can_store_is_an_error() {
    let limit = u64::try_from(i32::MAX).unwrap();
    for (seconds, reason) in [
        (limit, "needs 596523.3 hours, but station M1 has 1440 hours"),
        (limit + 1, "2147483648 seconds, and 2147483647 is the limit"),
    ] {
        let mut b = PlantBuilder::new(60);
        let a = b.item("A");
        b.station("M1", &a.site_location_id, ALL_DAY, &[]);
        b.make(&a, 0, vec![step(10, "M1", 0, seconds)], &[]);
        let plant = b.build(Opening {
            sales: vec![sale("1", &a, 1, 0)],
            ..Opening::default()
        });
        let text = failure(&plant, 1).unwrap();
        assert!(text.contains(reason), "{text}");
    }
}

#[test]
fn work_that_must_not_pause_and_is_longer_than_every_shift_is_an_error() {
    // The shifts have 21,600 seconds. Five units need 18,750 and six need 22,500.
    for (quantity, interruptible, fails) in [(5, false, false), (6, false, true), (6, true, false)]
    {
        let mut b = PlantBuilder::new(60);
        let a = b.item("A");
        b.station("M1", &a.site_location_id, &[(6 * HOUR, 12 * HOUR)], &[]);
        b.station("M2", &a.site_location_id, ALL_DAY, &[]);
        let mut long = step(20, "M1", 1_800, 0);
        long.run_duration = RunDuration::RatePerHour(decimal("0.96"));
        long.run_interruptible = interruptible;
        b.make(&a, 1, vec![step(10, "M2", 0, 60), long], &[]);
        let plant = b.build(Opening {
            sales: vec![sale("1", &a, quantity, 3)],
            ..Opening::default()
        });
        let text = failure(&plant, 4);
        assert_eq!(text.is_some(), fails, "{quantity} units: {text:?}");
        if let Some(text) = text {
            // The order, the operation and the time of its work. There are enough hours in all.
            for part in ["number A", "operation op 20"] {
                assert!(text.contains(part), "{part}: {text}");
            }
            let reason = "needs 1800 seconds of setup and 22500 seconds of run, \
                          but no shift of its stations is long enough from now on";
            assert!(text.ends_with(reason), "{text}");
        }
    }
}

#[test]
fn work_that_can_pause_and_is_longer_than_all_shifts_is_an_error() {
    // 188 units need 2,256,000 seconds. These are 79 shifts of 28,800 seconds.
    for (days, fails) in [(78, true), (79, false)] {
        let mut b = PlantBuilder::new(days);
        let a = b.item("A");
        b.station("M1", &a.site_location_id, &[(6 * HOUR, 14 * HOUR)], &[]);
        let mut long = step(10, "M1", 0, 0);
        long.run_duration = RunDuration::RatePerHour(decimal("0.3"));
        b.make(&a, 0, vec![long], &[]);
        let plant = b.build(Opening {
            sales: vec![sale("1", &a, 188, 0)],
            ..Opening::default()
        });
        let text = failure(&plant, 1);
        assert_eq!(text.is_some(), fails, "{days} days: {text:?}");
        if let Some(text) = text {
            assert_eq!(
                text,
                "the plan does not fit the factory: operation op 10 of the planned order for 188 \
                 of item number A at site number site, planned for 2026-01-05, needs 626.7 hours, \
                 but station M1 has 624 hours of shifts from 2026-01-05 until the calendars end \
                 on 2026-03-23"
            );
        }
    }
}

#[test]
fn work_that_is_too_long_names_the_best_station_of_a_group() {
    // The shifts of M1 have 80 hours, those of M2 have 160 and those of M3 have 40.
    let shifts = [("M1", 8), ("M2", 16), ("M3", 4)];
    let text = |members: usize, setup_s, setup_pauses, run_s, run_pauses| {
        let mut b = PlantBuilder::new(10);
        let a = b.item("A");
        for (name, hours) in shifts {
            b.station(name, &a.site_location_id, &[(0, hours * HOUR)], &[]);
        }
        let mut long = step(10, "M1", setup_s, run_s);
        long.setup_interruptible = setup_pauses;
        long.run_interruptible = run_pauses;
        long.requirements[0].selector = ResourceSelector::Group {
            group_id: sched_core::ExtKey("G".into()),
            required_capabilities: Vec::new(),
        };
        b.make(&a, 0, vec![long], &[]);
        let mut plant = b.build(Opening {
            sales: vec![sale("1", &a, 1, 0)],
            ..Opening::default()
        });
        let stations = plant.schedule.resources.iter().take(members);
        plant.schedule.resource_groups.push(ResourceGroup {
            id: sched_core::ExtKey("G".into()),
            durable_key: "G".into(),
            site_location_id: sched_core::ExtKey(a.site_location_id.0.clone()),
            member_resource_ids: stations.map(|row| row.id.clone()).collect(),
        });
        failure(&plant, 1).unwrap()
    };
    let hour_s = 3_600;
    let two = text(2, hour_s, false, 160 * hour_s, true);
    assert!(
        two.contains("needs 161 hours, but station M2 has 160 hours"),
        "{two}"
    );
    assert!(
        two.ends_with(", and its other station has too few hours too"),
        "{two}"
    );
    let three = text(3, hour_s, false, 160 * hour_s, true);
    assert!(
        three.ends_with(", and its other 2 stations have too few hours too"),
        "{three}"
    );

    // More shifts do not help if a part that must not pause is longer than each of them.
    let shift = "no shift of its stations is long enough";
    for text in [
        text(3, 17 * hour_s, false, 160 * hour_s, true),
        text(3, hour_s, false, 200 * hour_s, false),
    ] {
        assert!(text.contains(shift), "{text}");
    }
}

#[test]
fn a_job_whose_station_never_opens_again_is_an_error() {
    let mut b = PlantBuilder::new(60);
    let a = b.item("A");
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    let closed: Vec<_> = (3..60).collect();
    b.station("M2", &a.site_location_id, ALL_DAY, &closed);
    // The first operation takes three days, so the second one comes too late.
    let steps = vec![step(10, "M1", 0, 72 * 3_600), step(20, "M2", 0, 3_600)];
    b.make(&a, 1, steps, &[]);
    let plant = b.build(Opening {
        sales: vec![sale("1", &a, 1, 1)],
        ..Opening::default()
    });
    assert_eq!(failure(&plant, 3), None);
    let text = failure(&plant, 6).unwrap();
    assert!(
        text.contains(
            "operation op 20 of the work order for 1 of item number A at site number site, planned \
             for 2026-01-06, needs 1 hour, but station M2 has 0 hours of shifts from 2026-01-08"
        ),
        "{text}"
    );
}

#[test]
fn a_running_operation_closes_its_station_and_bounds_the_next_one() {
    let (plant, [a, _]) = one_job(10);
    let events = random(&Events {
        run_time_pct: Some(times("3")),
        ..Events::default()
    });
    let run = plant.run(&Options {
        days: 3,
        events: Some(&events),
        ..Options::default()
    });
    assert_eq!(run.work(&a)[0], (0, hour(1, 0), hour(2, 12)));
    let input = run.plan_of(2).sched_input();
    // The scheduler gets only the second operation, not before the end of the first.
    assert_eq!(input.orders.len(), 1);
    assert_eq!(input.orders[0].operations.len(), 1);
    assert_eq!(input.orders[0].earliest_start_at, Some(hour(0, 12)));
    let resource = &input.resources[0];
    let calendar = input
        .calendars
        .iter()
        .find(|row| row.calendar_id == resource.calendar_id);
    assert_eq!(calendar.unwrap().intervals[0].start_at, hour(0, 12));
    let job = run.world.jobs().values().next().unwrap();
    assert!(matches!(
        job.operations[1].status,
        OperationStatus::Running(_)
    ));
}

fn demand(
    demand: DemandRef,
    node: &PoolNodeKey,
    quantity: i64,
    fulfilled: i64,
) -> DemandOccurrence {
    DemandOccurrence {
        durable_key: format!("{demand:?}"),
        demand,
        node: node.clone(),
        need_date: date(3),
        quantity: units(quantity),
        fulfilled_qty: units(fulfilled),
        priority: 0,
        enables_supply: None,
        parent: None,
        bom_operation_line_id: None,
    }
}

#[test]
fn the_start_splits_master_data_and_the_state_of_the_factory() {
    let mut b = PlantBuilder::new(10);
    let p = b.item("P");
    b.catalog.buy(&p, 1);
    b.catalog.free_stock(&p, 7);
    b.catalog.po_release(&p, 4, 2);
    let key = |text: &str| ExtKey(text.to_owned());
    let mut snapshot = b.catalog.build();
    snapshot.demands = vec![
        demand(DemandRef::SalesOrderLine(key("line 1")), &p, 5, 2),
        demand(DemandRef::SalesOrderLineRelease(key("release 1")), &p, 6, 0),
        demand(DemandRef::SalesOrderLine(key("line 3")), &p, 0, 9),
        demand(DemandRef::Forecast(key("bucket")), &p, 8, 0),
    ];
    let details = SalesDetails {
        release_lines: BTreeMap::from([(key("release 1"), key("line 2"))]),
        undated: BTreeSet::new(),
    };
    let new = |snapshot, details| PlanningInputs::new(snapshot, details, vec![]);
    let inputs = new(snapshot.clone(), &details).unwrap();
    assert_eq!((inputs.sales.len(), inputs.forecasts.len()), (3, 1));
    let empty = &inputs.snapshot;
    assert!(
        empty.demands.is_empty() && empty.supplies.is_empty() && empty.opening_stock.is_empty()
    );
    let opening = &inputs.opening;
    assert_eq!(opening.stock, [(p.clone(), units(7))]);
    assert_eq!(opening.purchases[0].promised_date, date(2));
    // The shipped line only consumes its forecast.
    let lines: Vec<_> = opening
        .sales
        .iter()
        .map(|s| (&*s.line.0, s.quantity))
        .collect();
    assert_eq!(lines, [("line 1", units(5)), ("line 2", units(6))]);

    // An open work order waits for the facts that the snapshot does not have.
    let mut other = snapshot.clone();
    other.supplies[0].supply_type = SupplyType::WorkOrder;
    let other = new(other, &details).unwrap();
    assert_eq!(
        (other.open_orders.len(), other.opening.purchases.len()),
        (1, 0)
    );

    // Everything that the loop cannot treat is an error.
    let refused = |change: &dyn Fn(&mut mrp_core::PlanningSnapshot)| {
        let mut snapshot = snapshot.clone();
        change(&mut snapshot);
        let error = new(snapshot, &details).unwrap_err();
        assert!(error.is_invalid_start(), "{error}");
    };
    refused(&|s| s.supplies[0].fixed_receipt_date = None);
    refused(&|s| {
        s.opening_stock[0]
            .hard_inventory
            .insert(key("box"), units(1));
    });
    refused(&|s| {
        let lot = ExpiringStock {
            last_usable_date: date(9),
            free_qty: units(1),
        };
        s.opening_stock[0].expiring.insert(key("lot"), lot);
    });
    refused(&|s| s.demands[1].demand = DemandRef::SalesOrderLineRelease(key("unknown")));
}

#[test]
fn a_long_slot_reserves_more_than_the_nominal_hours() {
    let (mut plant, _) = three_stations();
    plant
        .catalog
        .capacity
        .as_mut()
        .unwrap()
        .routes
        .values_mut()
        .next()
        .unwrap()[0]
        .setup_s = Decimal::ZERO;
    let run = plant.run(&Options {
        days: 12,
        release_days: 14,
        work_dates: ReleasedWorkDates::Schedule,
        ..Options::default()
    });
    assert_eq!(booked(&run, 1)[&("M1".into(), date(7))], 6 * HOUR);
}

#[test]
fn booked_station_hours() {
    let mut b = PlantBuilder::new(60);
    let pump = b.item("pump");
    for (name, start) in [("A", 8), ("B", 12)] {
        b.station(
            name,
            &pump.site_location_id,
            &[(start * HOUR, (start + 4) * HOUR)],
            &[],
        );
    }
    let center = sched_core::ExtKey("press".into());
    let mut op = step(10, "A", 0, 8 * 3600);
    op.requirements[0].selector = ResourceSelector::Group {
        group_id: center.clone(),
        required_capabilities: vec![],
    };
    b.make(&pump, 2, vec![op], &[]);
    let mut plant = b.build(Opening {
        sales: vec![sale("1", &pump, 8, 2)],
        ..Opening::default()
    });
    plant.schedule.resource_groups.push(ResourceGroup {
        id: center,
        durable_key: "press".into(),
        site_location_id: sched_core::ExtKey(pump.site_location_id.0.clone()),
        member_resource_ids: plant
            .schedule
            .resources
            .iter()
            .map(|r| r.id.clone())
            .collect(),
    });
    with_capacity(&mut plant, &[("press", 0, 1)]);
    let capacity = plant.catalog.capacity.as_mut().unwrap();
    let press = capacity
        .work_centers
        .get_mut(&ExtKey("press".into()))
        .unwrap();
    press.weekly = [CapacityDay {
        station_s: 4 * HOUR,
        bucket_s: 8 * HOUR,
    }; 7];
    let run = plant.run(&Options {
        days: 4,
        release_days: 1,
        work_dates: ReleasedWorkDates::Schedule,
        ..Options::default()
    });
    assert_eq!(run.log.started.len(), 1);
    let start = &run.log.started[0];
    assert_eq!(start.run.station, Some(sched_core::ExtKey("A".into())));
    assert_eq!(start.at, hour(0, 8));
    // The daily plan runs at midnight. A has no more open hours after noon.
    assert_eq!(run.plan_of(1).at, hour(1, 0));
    assert_eq!(
        booked(&run, 1),
        BTreeMap::from([(("press".into(), date(1)), 4 * HOUR)])
    );
}

#[test]
fn m4_running_press_keeps_the_bench_at_nineteen_hours() {
    let mut b = PlantBuilder::new(60);
    let a = b.item("A");
    for name in ["M1", "M2"] {
        b.station(name, &a.site_location_id, ALL_DAY, &[]);
    }
    b.make(
        &a,
        1,
        vec![step(10, "M1", 0, 72000), step(20, "M2", 0, 68400)],
        &[],
    );
    let mut plant = b.build(Opening {
        sales: vec![sale("1", &a, 171, 2)],
        ..Opening::default()
    });
    plant.catalog.sources[0].operation_yields = vec![units(95), units(90)];
    with_capacity(&mut plant, &[("M1", 0, 10), ("M2", 0, 10)]);
    let events = random(&Events {
        run_time_pct: Some(times("3")),
        ..Events::default()
    });
    let run = plant.run(&Options {
        days: 4,
        events: Some(&events),
        ..Options::default()
    });
    let plan = run
        .plans
        .iter()
        .find(|p| {
            p.sched_input()
                .orders
                .iter()
                .any(|o| o.operations.len() == 1)
        })
        .unwrap();
    let order = plan
        .sched_input()
        .orders
        .iter()
        .find(|o| o.operations.len() == 1)
        .unwrap();
    assert_eq!(order.operations[0].remaining_qty, units(190));
    let cap = plan.input.capacity.as_ref().unwrap();
    assert!(
        cap.existing_orders
            .iter()
            .flat_map(|o| &o.operations)
            .any(|op| op.remaining_s == 68400)
            || cap
                .stored_operations
                .iter()
                .any(|op| op.days.values().sum::<i64>() == 68400)
    );
}
