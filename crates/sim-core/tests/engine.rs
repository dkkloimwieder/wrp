//! Rules of the main loop on small plants with known times.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::NaiveDate;
use common::{HOUR, Options, Plant, PlantBuilder, Run, hour, step, units};
use mrp_core::{ExtKey, OrderType, PlannedOrderId, PoolNodeKey, SupplyType};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sched_core::{BookingPhase, SchedTime};
use sim_core::SimError;
use sim_core::assign::{NeedRow, NewPlan, PegRow, PlannedLot};
use sim_core::engine::{PartUse, Planner, RandomEvents};
use sim_core::fixture::{DAY_S, date, lot, need, node, part, peg, purchase, sale};
use sim_core::ids::{
    JobId, NeedKey, PegSupply, PurchaseId, SaleId, SupplyKey, TransferId, WorkRef,
};
use sim_core::random::Trial;
use sim_core::settings::{Events, LateVariant, PriorityRule, Range, StopVariant};
use sim_core::stations::{Schedule, ScheduledDispatch, ScheduledWork};
use sim_core::world::{Opening, OperationStatus, World};

const ALL_DAY: &[(i64, i64)] = &[(0, DAY_S)];

/// One part for one unit, without an allowance.
const ONE_PART: PartUse = PartUse {
    numerator: Decimal::ONE,
    denominator: Decimal::ONE,
    variable: true,
    yield_factor: Decimal::ONE,
};

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// A range with one value.
fn fixed(text: &str) -> Range {
    let value = decimal(text);
    Range::normal(value, value)
}

/// The percent change that multiplies the planned value by this factor.
fn times(factor: &str) -> Range {
    let change = (decimal(factor) - Decimal::ONE) * Decimal::ONE_HUNDRED;
    Range::normal(change, change)
}

fn random(events: &Events) -> RandomEvents {
    RandomEvents::new(Trial { seed: 1, number: 0 }, events).unwrap()
}

fn always_late(days: &str) -> LateVariant {
    LateVariant {
        percent: Decimal::ONE_HUNDRED,
        days: fixed(days),
    }
}

fn station(name: &str) -> sched_core::ExtKey {
    sched_core::ExtKey(name.into())
}

// ---- Plants with the real planners ----

#[test]
fn row_26_a_sale_waits_for_its_own_receipt() {
    for replan_days in [3, 5] {
        for scope in [MaterialScope::Operation, MaterialScope::Order] {
            let mut b = PlantBuilder::new(60);
            let [a, p, q] = ["A", "P", "Q"].map(|name| b.item(name));
            b.station("M1", &a.site_location_id, ALL_DAY, &[]);
            let parts = [(&p, units(1), 0), (&q, units(1), 0)];
            b.make(&a, 0, vec![step(10, "M1", 0, 3_600)], &parts);
            b.catalog.buy(&p, 5);
            b.catalog.buy(&q, 5);
            let plant = b.build(Opening {
                stock: vec![(p.clone(), units(1))],
                purchases: vec![purchase("1", &q, 1, 2), purchase("2", &p, 1, 3)],
                sales: vec![sale("1", &a, 1, 0), sale("2", &p, 1, 1)],
                ..Opening::default()
            });
            let run = plant.run(&Options {
                days: 5,
                supply_links: sched_core::shared::SupplyLinks::Fixed,
                replan_days,
                scope,
                ..Options::default()
            });
            assert_eq!(run.work(&a), [(0, hour(2, 0), hour(2, 1))]);
            assert_eq!(run.shipped(0), Some(hour(2, 1)));
            assert_eq!(run.shipped(1), Some(hour(3, 0)));
        }
    }
}

#[test]
fn row_27_work_and_a_transfer_across_two_plans_count_once() {
    let mut b = PlantBuilder::new(60);
    let west = b.item("A");
    let calendar = b.site(&[], 0);
    let east = b.catalog.item_at("A", &calendar);
    let p = b.item("P");
    b.station("M1", &west.site_location_id, ALL_DAY, &[]);
    // 58 hours of work, so two plans see it run.
    let work = vec![step(10, "M1", 4 * 3_600, 54 * 3_600)];
    b.make(&west, 2, work, &[(&p, units(3), 0)]);
    b.catalog.buy(&p, 9);
    b.catalog.transfer(&east, &west.site_location_id, 3);
    let plant = b.build(Opening {
        stock: vec![(west.clone(), units(2)), (p.clone(), units(5))],
        sales: vec![sale("1", &east, 2, 3), sale("2", &west, 1, 2)],
        ..Opening::default()
    });
    let options = Options {
        days: 6,
        ..Options::default()
    };
    // The transfer and the long job come before the sale at the west site.
    let mut prepared = plant.prepare(&options);
    prepared.policy.priority_policy = PriorityRule::LatestStart;
    let run = plant.run_prepared(&prepared, &options);
    assert_eq!(run.plans.len(), 6);
    assert_eq!(run.work(&west), [(0, hour(0, 0), hour(2, 10))]);
    let [started] = &run.log.started[..] else {
        unreachable!("one operation")
    };
    assert_eq!(
        (started.run.setup_s, started.run.run_s),
        (4 * 3_600, 54 * 3_600)
    );
    assert_eq!(
        run.log.taken,
        [(
            hour(0, 0),
            JobId(started.job.0),
            vec![(p.clone(), units(3))]
        )]
    );
    assert_eq!(run.world.stock().balance(&p).usable(), units(2));

    let [(at, id, trip)] = &run.log.dispatched[..] else {
        unreachable!("one transfer, got {:?}", run.log.dispatched)
    };
    assert_eq!((*at, trip.arrival_at), (hour(0, 0), hour(3, 0)));
    let arrival = (
        hour(3, 0),
        SupplyKey::Transfer(*id),
        hour(3, 0),
        east.clone(),
        units(2),
    );
    assert_eq!(run.log.arrived, [arrival]);
    let flows = *run.world.stock().balance(&west).flows();
    assert_eq!((flows.sent, flows.made), (units(2), units(1)));
    assert_eq!(
        [run.shipped(0), run.shipped(1)],
        [Some(hour(3, 0)), Some(hour(2, 10))]
    );
    // No plan ordered the goods a second time.
    assert!(run.plans[1..].iter().all(|plan| plan.plan.lots.is_empty()));
}

#[test]
fn row_28_the_forecast_of_a_shipped_sale_does_not_come_back() {
    let plant = |sales| {
        let mut b = PlantBuilder::new(60);
        let p = b.item("P");
        b.catalog.buy(&p, 1);
        b.catalog.forecast(&p, 5, 5);
        b.build(Opening {
            stock: vec![(p.clone(), units(5))],
            sales,
            ..Opening::default()
        })
    };
    let p = node("P", "site");
    let options = Options {
        days: 5,
        ..Options::default()
    };
    let run = plant(vec![sale("1", &p, 5, 2)]).run(&options);
    assert_eq!(run.shipped(0), Some(hour(2, 0)));
    assert!(run.plans.iter().all(|plan| plan.ordered(&p) == units(0)));
    // A sale outside the days of this forecast leaves all of it.
    let run = plant(vec![sale("1", &p, 5, 20)]).run(&options);
    assert_eq!(run.plan_of(3).ordered(&p), units(5));
}

#[test]
fn row_35_two_policies_see_the_same_stops() {
    let events = random(&Events {
        station_stops: Some(StopVariant {
            mean_open_hours: units(20),
            repair_hours: fixed("5"),
        }),
        ..Events::default()
    });
    let mut b = PlantBuilder::new(60);
    let a = b.item("A");
    let site = a.site_location_id.clone();
    // M2 never has work. The same code exists at two sites.
    for name in ["site/M1", "site/M2", "other/M1"] {
        b.station(name, &site, &[(0, 16 * HOUR)], &[2]);
    }
    b.make(&a, 1, vec![step(10, "site/M1", 1_800, 20_000)], &[]);
    let sales = (0..20).map(|number| sale(&format!("{number:02}"), &a, 1, number / 2));
    let plant = b.build(Opening {
        sales: sales.collect(),
        ..Opening::default()
    });
    let run = |replan_days, max_days_early, events| {
        plant.run(&Options {
            days: 20,
            replan_days,
            max_days_early,
            events,
            ..Options::default()
        })
    };
    let (daily, weekly) = (run(1, 0, Some(&events)), run(7, -1, Some(&events)));
    assert_eq!(daily.log.stops, weekly.log.stops);
    assert_ne!(daily.log.started, weekly.log.started);
    let of = |name| {
        let stops = daily
            .log
            .stops
            .iter()
            .filter(move |row| row.0 == station(name));
        stops.map(|row| (row.1, row.2)).collect::<Vec<_>>()
    };
    for name in ["site/M1", "site/M2", "other/M1"] {
        assert!(of(name).len() > 5, "{name}");
    }
    assert_ne!(of("site/M1"), of("other/M1"));
    assert_eq!(run(1, 0, None).log.stops, []);
}

/// Date of the first receipt that MRP sees, and the ready time of the first operation.
fn known(run: &Run, day: usize) -> (NaiveDate, SchedTime) {
    let plan = run.plan_of(day);
    let supplies: Vec<_> = plan.input.supplies.iter().collect();
    let [supply] = supplies[..] else {
        unreachable!("one supply on day {day}, got {supplies:?}")
    };
    let input = plan.sched_input();
    let receipts: Vec<_> = input.pools.iter().flat_map(|p| &p.receipts).collect();
    assert_eq!(receipts.len(), 1);
    let ready_at = receipts[0].at;
    (
        supply
            .revised_eta_date
            .or(supply.fixed_receipt_date)
            .unwrap(),
        ready_at,
    )
}

fn ready(day: i64, from: i64) -> SchedTime {
    SchedTime((day - from) * DAY_S)
}

#[test]
fn row_37_a_late_purchase_keeps_its_date_until_that_date() {
    let events = random(&Events {
        late_purchases: Some(always_late("3")),
        ..Events::default()
    });
    let mut b = PlantBuilder::new(60);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(&a, 0, vec![step(10, "M1", 0, 3_600)], &[(&p, units(1), 0)]);
    b.catalog.buy(&p, 9);
    let plant = b.build(Opening {
        purchases: vec![purchase("1", &p, 1, 2)],
        sales: vec![sale("1", &a, 1, 1)],
        ..Opening::default()
    });
    let options = Options {
        days: 8,
        ..Options::default()
    };
    let run = plant.run(&Options {
        events: Some(&events),
        ..options
    });
    assert_eq!(known(&run, 0), (date(2), ready(2, 0)));
    assert_eq!(known(&run, 1), (date(2), ready(2, 1)));
    // The plan of the promised date sees the new one.
    assert_eq!(known(&run, 2), (date(5), ready(5, 2)));
    assert_eq!(known(&run, 4), (date(5), ready(5, 4)));
    assert_eq!(run.log.arrived.len(), 1);
    assert_eq!(run.log.arrived[0].0, hour(5, 0));
    assert_eq!(run.work(&a), [(0, hour(5, 0), hour(5, 1))]);
    assert!(run.plans.iter().all(|plan| plan.ordered(&p) == units(0)));
    assert_eq!(plant.run(&options).work(&a), [(0, hour(2, 0), hour(2, 1))]);
}

#[test]
fn row_37_a_late_transfer_keeps_its_date_until_that_date() {
    let events = random(&Events {
        late_transfers: Some(always_late("2")),
        ..Events::default()
    });
    let mut b = PlantBuilder::new(60);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    // The destination is closed on day 5, so the goods come on day 6.
    b.first_site(&[5], 0);
    let origin = b.site(&[], 0);
    let there = b.catalog.item_at("P", &origin);
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(&a, 0, vec![step(10, "M1", 0, 3_600)], &[(&p, units(1), 0)]);
    b.catalog.transfer(&p, &origin, 3);
    b.catalog.buy(&there, 9);
    let plant = b.build(Opening {
        stock: vec![(there.clone(), units(1))],
        sales: vec![sale("1", &a, 1, 1)],
        ..Opening::default()
    });
    let run = plant.run(&Options {
        days: 8,
        events: Some(&events),
        ..Options::default()
    });
    assert_eq!(run.log.dispatched[0].0, hour(0, 0));
    assert_eq!(known(&run, 1), (date(3), ready(3, 1)));
    assert_eq!(known(&run, 2), (date(3), ready(3, 2)));
    assert_eq!(known(&run, 3), (date(6), ready(6, 3)));
    assert_eq!(run.log.arrived[0].0, hour(6, 0));
    assert_eq!(run.work(&a), [(0, hour(6, 0), hour(6, 1))]);
    assert!(
        run.plans[1..]
            .iter()
            .all(|plan| plan.ordered(&p) == units(0))
    );
}

#[test]
fn a_transfer_that_is_later_than_the_clock_does_not_stop_the_run() {
    // The clock has 60 days. Limit of the settings: 100,000 days.
    for days_late in ["57", "400", "100000"] {
        let events = random(&Events {
            late_transfers: Some(always_late(days_late)),
            ..Events::default()
        });
        let mut b = PlantBuilder::new(60);
        let p = b.item("P");
        let origin = b.site(&[], 0);
        let there = b.catalog.item_at("P", &origin);
        b.catalog.transfer(&p, &origin, 3);
        b.catalog.buy(&there, 9);
        b.processing(&p, 1);
        let plant = b.build(Opening {
            stock: vec![(there, units(1))],
            sales: vec![sale("1", &p, 1, 1)],
            ..Opening::default()
        });
        let run = plant.run(&Options {
            days: 6,
            events: Some(&events),
            ..Options::default()
        });
        assert_eq!(run.log.dispatched[0].0, hour(0, 0));
        assert_eq!(run.log.arrived, []);
        assert_eq!(run.shipped(0), None);
        // The planner keeps the promise until its date. Then it knows that the goods come too late.
        for day in 1..6 {
            let supplies = &run.plan_of(day).input.supplies;
            let mut sent = supplies
                .iter()
                .filter(|row| row.supply_type == SupplyType::TransferInTransit);
            let first = sent.next();
            let sent = first.unwrap();
            assert_eq!(sent.fixed_receipt_date, Some(date(3)));
            let receipt = sent.revised_eta_date.or(sent.fixed_receipt_date);
            let expected = if day < 3 { date(3) } else { date(60) };
            assert_eq!(
                receipt,
                Some(expected),
                "{days_late} days, plan of day {day}"
            );
        }
        let sent = run.world.transfers().values().next().unwrap();
        assert_eq!(sent.arrival_at, hour(60, 0));
        // The transfer still covers its need, so MRP orders nothing for it.
        for day in 1..6 {
            assert_eq!(run.plan_of(day).ordered(&p), units(0));
        }
    }
}

#[test]
fn row_37_an_order_that_is_due_today_shows_its_delay_at_once() {
    let events = random(&Events {
        late_purchases: Some(always_late("3")),
        late_transfers: Some(always_late("3")),
        ..Events::default()
    });
    let mut b = PlantBuilder::new(60);
    let p = b.item("P");
    let q = b.item("Q");
    let origin = b.site(&[], 0);
    let there = b.catalog.item_at("Q", &origin);
    b.catalog.buy(&p, 0);
    b.catalog.transfer(&q, &origin, 0);
    b.catalog.buy(&there, 9);
    let plant = b.build(Opening {
        stock: vec![(there, units(1))],
        sales: vec![sale("1", &p, 1, 0), sale("2", &q, 1, 0)],
        ..Opening::default()
    });
    let run = plant.run(&Options {
        days: 6,
        events: Some(&events),
        ..Options::default()
    });
    assert_eq!(run.plan_of(0).plan.lots.len(), 2);
    // The next plan knows the real dates. A promise in the past would not count.
    let supplies = &run.plan_of(1).input.supplies;
    let dates: Vec<_> = supplies
        .iter()
        .map(|row| row.revised_eta_date.or(row.fixed_receipt_date))
        .collect();
    assert_eq!(dates, [Some(date(3)); 2]);
    assert_eq!([run.shipped(0), run.shipped(1)], [Some(hour(3, 0)); 2]);
}

/// Ten units of A need 10 P in the first and 10 Q in the second operation.
fn two_steps(stock_of_p: i64) -> (Plant, [PoolNodeKey; 3]) {
    two_steps_of(3_600, stock_of_p)
}

fn two_steps_of(run_s: u64, stock_of_p: i64) -> (Plant, [PoolNodeKey; 3]) {
    let mut b = PlantBuilder::new(60);
    let [a, p, q] = ["A", "P", "Q"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    let steps = vec![step(10, "M1", 0, run_s), step(20, "M1", 0, run_s)];
    b.make(&a, 0, steps, &[(&p, units(1), 0), (&q, units(1), 1)]);
    b.catalog.buy(&p, 2);
    b.catalog.buy(&q, 2);
    let plant = b.build(Opening {
        stock: vec![(p.clone(), units(stock_of_p)), (q.clone(), units(100))],
        sales: vec![sale("1", &a, 10, 0)],
        ..Opening::default()
    });
    let mut plant = plant;
    for line in &mut plant.catalog.boms[0].components {
        line.variable_consumption = true;
    }
    (plant, [a, p, q])
}

#[test]
fn row_38_a_job_waits_for_the_parts_that_it_really_needs() {
    let events = random(&Events {
        variable_consumption_pct: Some(times("1.1")),
        ..Events::default()
    });
    for scope in [MaterialScope::Operation, MaterialScope::Order] {
        let (plant, [a, p, q]) = two_steps(10);
        let run = plant.run(&Options {
            days: 6,
            scope,
            events: Some(&events),
            ..Options::default()
        });
        // The first plan has enough. The job is real but takes nothing.
        assert_eq!(run.plan_of(0).ordered(&p), units(0));
        assert_eq!(run.log.created, [(hour(0, 0), JobId(1))]);
        let need = run.plan_of(1).input.demands.iter();
        let need: Vec<_> = need
            .filter(|row| row.node == p)
            .map(|row| row.quantity)
            .collect();
        assert_eq!(need, [units(11)]);
        assert_eq!(run.plan_of(1).ordered(&p), units(1));
        // One unit is on its way, so nobody orders it or a second lot again.
        for plan in &run.plans[1..] {
            assert_eq!(plan.ordered(&a), units(0));
        }
        assert_eq!(run.plan_of(2).ordered(&p), units(0));
        assert_eq!(run.log.placed.len(), 1);
        assert_eq!(run.work(&a)[0], (0, hour(3, 0), hour(3, 1)));
        let mut taken: Vec<_> = run.log.taken.iter().flat_map(|row| row.2.clone()).collect();
        taken.sort();
        assert_eq!(taken, [(p, units(11)), (q, units(11))]);
        assert_eq!(run.shipped(0), Some(hour(3, 2)));
    }
}

#[test]
fn a_job_that_needs_fewer_parts_gives_the_others_back() {
    let events = random(&Events {
        variable_consumption_pct: Some(times("0.8")),
        ..Events::default()
    });
    let (mut plant, [a, p, _]) = two_steps(10);
    // The sale takes two units first. The schedule waits for ten even though the job uses eight.
    plant.opening.sales.push(sale("2", &p, 2, 0));
    let run = plant.run(&Options {
        days: 3,
        replan_days: 3,
        events: Some(&events),
        ..Options::default()
    });
    assert_eq!(run.work(&a)[0].1, hour(2, 0));
    assert_eq!(
        [run.shipped(0), run.shipped(1)],
        [Some(hour(2, 2)), Some(hour(0, 0))]
    );
}

#[test]
fn row_39_the_next_plan_orders_the_missing_good_units() {
    let (plant, [a, ..]) = two_steps(20);
    let events = common::losses::losing(&[(&a, 1, 1, 3)], &Events::default());
    let run = plant.run(&Options {
        days: 6,
        events: Some(&events),
        ..Options::default()
    });
    let (at, _, _, good) = &run.log.finished[0];
    assert_eq!((*at, *good), (hour(0, 2), units(7)));
    assert_eq!(run.plan_of(1).ordered(&a), units(3));
    // The lots go on until 10 good units exist.
    let made: Decimal = run.log.finished.iter().map(|row| row.3).sum();
    assert_eq!(made, units(10));
    assert!(run.shipped(0) > Some(hour(1, 0)));
}

#[test]
fn row_40_a_lot_without_good_units_is_planned_again() {
    let (plant, [a, ..]) = two_steps(100);
    let events = common::losses::losing(
        &[
            (&a, 1, 1, 10),
            (&a, 2, 1, 10),
            (&a, 3, 1, 10),
            (&a, 4, 1, 10),
        ],
        &Events::default(),
    );
    let run = plant.run(&Options {
        days: 4,
        events: Some(&events),
        ..Options::default()
    });
    // Each finished job reports zero good units, and nothing arrives.
    assert_eq!(run.log.finished.len(), 4);
    assert!(run.log.finished.iter().all(|row| row.3 == units(0)));
    for plan in &run.plans {
        assert_eq!(plan.ordered(&a), units(10));
    }
    assert_eq!(run.world.stock().balance(&a).flows().made, units(0));
    assert_eq!(run.shipped(0), None);
}

#[test]
fn a_late_job_does_not_get_a_second_lot() {
    let events = random(&Events {
        run_time_pct: Some(times("10")),
        ..Events::default()
    });
    let (plant, [a, ..]) = two_steps_of(6 * 3_600, 10);
    let run = plant.run(&Options {
        days: 7,
        events: Some(&events),
        ..Options::default()
    });
    // Two operations of 60 hours instead of six hours.
    assert_eq!(
        run.work(&a),
        [(0, hour(0, 0), hour(2, 12)), (1, hour(2, 12), hour(5, 0))]
    );
    assert!(
        run.plans[1..]
            .iter()
            .all(|plan| plan.ordered(&a) == units(0))
    );
    assert_eq!(run.shipped(0), Some(hour(5, 0)));
}

// ---- Plants with a fixed plan ----

struct Script<F> {
    answer: F,
    schedule: Schedule,
}

fn script<F: FnMut(SchedTime, &World) -> (NewPlan, Schedule)>(answer: F) -> Script<F> {
    Script {
        answer,
        schedule: Schedule::default(),
    }
}

impl<F: FnMut(SchedTime, &World) -> (NewPlan, Schedule)> Planner for Script<F> {
    fn plan(&mut self, _: NaiveDate, now: SchedTime, world: &World) -> Result<NewPlan, SimError> {
        let (plan, schedule) = (self.answer)(now, world);
        self.schedule = schedule;
        Ok(plan)
    }

    fn schedule(&mut self, _: NaiveDate, _: SchedTime, _: &World) -> Result<Schedule, SimError> {
        Ok(self.schedule.clone())
    }

    fn operation_yield(&self, _: &ExtKey, _: usize) -> rust_decimal::Decimal {
        rust_decimal::Decimal::ONE_HUNDRED
    }

    fn part_use(&self, _: &ExtKey, _: &[Arc<str>]) -> Result<PartUse, SimError> {
        Ok(ONE_PART)
    }
}

/// A plan of lots on stations that the test writes itself.
#[derive(Clone, Default)]
struct Bench {
    routes: BTreeMap<sched_core::ExtKey, Vec<sched_core::SchedOperation>>,
    lots: Vec<PlannedLot>,
    needs: Vec<NeedRow>,
    pegs: Vec<PegRow>,
    schedule: Schedule,
    opening: Opening,
}

impl Bench {
    /// Adds a lot of one unit whose operations have these scheduled hours.
    fn lot(
        &mut self,
        steps: Vec<(sched_core::SchedOperation, Option<&str>, i64, i64)>,
    ) -> PlannedOrderId {
        let number = u64::try_from(self.lots.len()).unwrap() + 1;
        let mut row = lot(
            number,
            OrderType::Work,
            &node(&format!("A{number}"), "site"),
            1,
        );
        let revision = format!("revision {number}");
        row.bom_revision_id = Some(ExtKey(revision.clone()));
        row.operations = steps.len();
        let mut route = Vec::new();
        for (operation, (step, name, from, to)) in steps.into_iter().enumerate() {
            route.push(step);
            self.schedule.operations.push(ScheduledWork {
                work: WorkRef::Planned(row.id),
                operation,
                station: name.map(station),
                start_at: hour(0, from),
                end_at: hour(0, to),
            });
        }
        self.routes.insert(sched_core::ExtKey(revision), route);
        self.lots.push(row);
        PlannedOrderId(number)
    }

    /// Gives an operation of a lot one unit of a part from a supply.
    fn part(&mut self, lot: PlannedOrderId, operation: usize, of: &PoolNodeKey, from: PegSupply) {
        let rank = u64::try_from(self.needs.len()).unwrap() + 1;
        let row = self.lots.iter_mut().find(|row| row.id == lot).unwrap();
        let operations = row.operations;
        let need = part(row, rank, operation, of, 1);
        row.operations = operations;
        self.pegs.push(peg(need.key, from, 1));
        self.needs.push(need);
    }

    fn run(&self, events: Option<&Events>) -> common::Log {
        let mut b = PlantBuilder::new(60);
        for name in 1..=9 {
            b.item(&format!("A{name}"));
        }
        b.item("P");
        for name in ["M1", "M2"] {
            b.station(name, &ExtKey("site".into()), ALL_DAY, &[]);
        }
        let mut plant = b.build(self.opening.clone());
        plant.schedule.operations = self.routes.clone();
        self.run_on(&plant, 3, events)
    }

    fn run_on(&self, plant: &Plant, days: u32, events: Option<&Events>) -> common::Log {
        let events = events.map(random);
        let mut log = common::Log::default();
        let mut script = script(|_, _: &World| {
            let plan = NewPlan {
                links: sched_core::shared::SupplyLinks::Fixed,
                lots: self.lots.clone(),
                needs: self.needs.clone(),
                pegs: self.pegs.clone(),
            };
            (plan, self.schedule.clone())
        });
        let options = Options {
            days,
            replan_days: days,
            events: events.as_ref(),
            ..Options::default()
        };
        plant.run_with(&options, &mut script, &mut log).unwrap();
        log
    }
}

/// Item, start and end hour of each operation in the order of the starts.
fn starts(log: &common::Log) -> Vec<(String, usize, i64, i64)> {
    log.started
        .iter()
        .map(|row| {
            let hours = |at: SchedTime| {
                assert_eq!(at.0 % HOUR, 0);
                at.0 / HOUR
            };
            let end = row.ended_at.unwrap_or(row.end_at);
            (
                row.node.item_id.0.clone(),
                row.operation,
                hours(row.at),
                hours(end),
            )
        })
        .collect()
}

fn work(hours: u64) -> sched_core::SchedOperation {
    step(10, "M1", 0, hours * 3_600)
}

fn half_time() -> Events {
    Events {
        run_time_pct: Some(times("0.5")),
        ..Events::default()
    }
}

fn row(item: &str, operation: usize, from: i64, to: i64) -> (String, usize, i64, i64) {
    (item.to_owned(), operation, from, to)
}

#[test]
fn an_incomplete_schedule_starts_the_first_operation() {
    let mut bench = Bench::default();
    bench.lot(vec![
        (work(4), Some("M1"), 0, 4),
        (work(4), Some("M1"), 4, 8),
    ]);
    bench.schedule.operations.pop();
    assert_eq!(starts(&bench.run(None)), [row("A1", 0, 0, 4)]);
}

#[test]
fn an_early_end_lets_only_the_next_operation_start_early() {
    let mut bench = Bench::default();
    bench.lot(vec![(work(4), Some("M1"), 0, 4)]);
    let second = bench.lot(vec![(work(4), Some("M1"), 6, 10)]);
    // As scheduled, the gap before the second lot stays.
    assert_eq!(
        starts(&bench.run(None)),
        [row("A1", 0, 0, 4), row("A2", 0, 6, 10)]
    );
    let events = half_time();
    assert_eq!(
        starts(&bench.run(Some(&events))),
        [row("A1", 0, 0, 2), row("A2", 0, 2, 4)]
    );

    // Never before its earliest start, not even if a third lot could start.
    bench.lot(vec![(work(4), Some("M1"), 10, 14)]);
    bench.schedule.earliest_starts.insert(second, hour(0, 3));
    let expected = [row("A1", 0, 0, 2), row("A2", 0, 3, 5), row("A3", 0, 5, 7)];
    assert_eq!(starts(&bench.run(Some(&events))), expected);

    // Never without its parts. They come at hour 5 of a promise of day 0.
    let p = node("P", "site");
    let supply = PegSupply::Order(SupplyKey::Purchase(PurchaseId(1)));
    bench.opening.purchases = vec![purchase("1", &p, 1, 0)];
    bench.part(second, 0, &p, supply);
    let mut b = PlantBuilder::new(60);
    b.first_site(&[], 5 * HOUR);
    for name in ["A1", "A2", "A3", "P"] {
        b.item(name);
    }
    b.station("M1", &ExtKey("site".into()), ALL_DAY, &[]);
    let mut plant = b.build(bench.opening.clone());
    plant.schedule.operations = bench.routes.clone();
    let expected = [row("A1", 0, 0, 2), row("A2", 0, 5, 7), row("A3", 0, 7, 9)];
    assert_eq!(starts(&bench.run_on(&plant, 3, Some(&events))), expected);
}

#[test]
fn a_station_takes_the_next_operation_that_can_start() {
    let p = node("P", "site");
    let mut bench = Bench::default();
    let first = bench.lot(vec![(work(2), Some("M1"), 0, 2)]);
    let second = bench.lot(vec![(work(3), Some("M1"), 2, 5)]);
    bench.lot(vec![(work(4), Some("M1"), 5, 9)]);
    // The part of the first lot is one day late.
    let supply = PegSupply::Order(SupplyKey::Purchase(PurchaseId(1)));
    bench.opening.purchases = vec![purchase("1", &p, 1, 0)];
    bench.part(first, 0, &p, supply);
    let events = Events {
        late_purchases: Some(always_late("1")),
        ..Events::default()
    };
    let expected = [row("A2", 0, 0, 3), row("A3", 0, 3, 7), row("A1", 0, 24, 26)];
    assert_eq!(starts(&bench.run(Some(&events))), expected);

    // The second lot must not start yet, so the third one goes first.
    bench.schedule.earliest_starts.insert(second, hour(0, 1));
    let expected = [row("A3", 0, 0, 4), row("A2", 0, 4, 7), row("A1", 0, 24, 26)];
    assert_eq!(starts(&bench.run(Some(&events))), expected);
}

#[test]
fn a_station_waits_for_work_that_ends_in_the_same_second() {
    let mut bench = Bench::default();
    // The first operation has no work. It ends in the second pass of hour 1.
    let nothing = step(10, "M2", 0, 0);
    let after = step(20, "M1", 0, 2 * 3_600);
    bench.lot(vec![(nothing, None, 1, 1), (after, Some("M1"), 1, 3)]);
    bench.lot(vec![(work(4), Some("M1"), 3, 7)]);
    let expected = [row("A1", 0, 1, 1), row("A1", 1, 1, 3), row("A2", 0, 3, 7)];
    assert_eq!(starts(&bench.run(None)), expected);
}

#[test]
fn an_operation_starts_in_the_second_in_which_its_passive_time_ends() {
    let mut bench = Bench::default();
    let mut first = work(2);
    (first.move_s, first.wait_s) = (3_600, 7_200);
    let mut second = step(20, "M2", 0, 3_600);
    second.queue_s = 3_600;
    bench.lot(vec![(first, Some("M1"), 0, 2), (second, Some("M2"), 6, 7)]);
    assert_eq!(
        starts(&bench.run(None)),
        [row("A1", 0, 0, 2), row("A1", 1, 6, 7)]
    );
    // The first operation takes six hours. No other event happens at hour 10.
    let events = Events {
        run_time_pct: Some(times("3")),
        ..Events::default()
    };
    let log = bench.run(Some(&events));
    assert_eq!(starts(&log), [row("A1", 0, 0, 6), row("A1", 1, 10, 13)]);
}

#[test]
fn an_operation_waits_for_the_later_of_two_parts() {
    // One part comes from a running job at hour 2, the other from a purchase at hour 3.
    let p = node("P", "site");
    for (cutoff, start) in [(3, 3), (1, 2)] {
        let mut bench = Bench::default();
        let first = bench.lot(vec![(work(2), Some("M1"), 0, 2)]);
        let second = bench.lot(vec![(
            step(10, "M2", 0, 3_600),
            Some("M2"),
            start,
            start + 1,
        )]);
        let bought = PegSupply::Order(SupplyKey::Purchase(PurchaseId(1)));
        bench.opening.purchases = vec![purchase("1", &p, 1, 0)];
        bench.part(second, 0, &p, bought);
        let made = PegSupply::Order(SupplyKey::Planned(first));
        bench.part(second, 0, &node("A1", "site"), made);
        let mut b = PlantBuilder::new(60);
        b.first_site(&[], cutoff * HOUR);
        for name in ["A1", "A2", "P"] {
            b.item(name);
        }
        for name in ["M1", "M2"] {
            b.station(name, &ExtKey("site".into()), ALL_DAY, &[]);
        }
        let mut plant = b.build(bench.opening.clone());
        plant.schedule.operations = bench.routes.clone();
        // The schedule is too early on purpose. Only the parts decide.
        bench.schedule.operations[1].start_at = hour(0, 1);
        let log = bench.run_on(&plant, 1, None);
        assert_eq!(
            starts(&log),
            [row("A1", 0, 0, 2), row("A2", 0, start, start + 1)]
        );
    }
}

#[test]
fn work_that_does_not_fit_into_the_rest_of_the_shift_waits() {
    let mut bench = Bench::default();
    bench.lot(vec![(work(2), Some("M1"), 8, 10)]);
    // Setup must not pause. After a long first lot only the short setup fits.
    bench.lot(vec![(step(10, "M1", 4 * 3_600, 3_600), Some("M1"), 10, 15)]);
    bench.lot(vec![(step(10, "M1", 0, 3_600), Some("M1"), 15, 16)]);
    let mut b = PlantBuilder::new(60);
    for name in ["A1", "A2", "A3"] {
        b.item(name);
    }
    b.station("M1", &ExtKey("site".into()), &[(8 * HOUR, 16 * HOUR)], &[]);
    let mut plant = b.build(Opening::default());
    plant.schedule.operations = bench.routes.clone();
    let events = Events {
        run_time_pct: Some(times("3")),
        ..Events::default()
    };
    let log = bench.run_on(&plant, 3, Some(&events));
    // The third lot runs until 16:00 and one hour of the next day.
    let expected = [
        row("A1", 0, 8, 14),
        row("A3", 0, 14, 33),
        row("A2", 0, 33, 40),
    ];
    assert_eq!(starts(&log), expected);
}

#[test]
fn a_stopped_operation_continues_without_a_new_setup() {
    // Stops of 5 hours after some open hours. The list is known from the calendar.
    let events = Events {
        station_stops: Some(StopVariant {
            mean_open_hours: units(6),
            repair_hours: fixed("5"),
        }),
        ..Events::default()
    };
    let mut bench = Bench::default();
    bench.lot(vec![(
        step(10, "M1", 10 * 3_600, 20 * 3_600),
        Some("M1"),
        0,
        30,
    )]);
    let log = bench.run(Some(&events));
    let [started] = &log.started[..] else {
        unreachable!("one operation")
    };
    let end = started.ended_at.unwrap();
    let stops: Vec<_> = log
        .stops
        .iter()
        .filter(|(id, from, _)| *id == station("M1") && *from < end)
        .collect();
    assert!(stops.len() >= 3, "{stops:?}");
    // Each stop adds exactly its repair time, and the setup is not repeated.
    let repairs = i64::try_from(stops.len()).unwrap() * 5;
    assert_eq!(end, hour(0, 30 + repairs));
    let seconds = |phase| {
        let segments = started.run.segments.iter().filter(|s| s.phase == phase);
        segments
            .map(|s| s.interval.end_at.0 - s.interval.start_at.0)
            .sum::<i64>()
    };
    assert_eq!(seconds(BookingPhase::Setup), 10 * HOUR);
    assert_eq!(seconds(BookingPhase::Run), 20 * HOUR);
    for (_, from, to) in stops {
        for segment in &started.run.segments {
            let interval = segment.interval;
            assert!(interval.end_at <= *from || *to <= interval.start_at);
        }
    }
}

#[test]
fn work_that_finds_no_open_time_after_a_stop_stays_on_its_station() {
    // The longest repair of the settings takes 100,000 hours.
    for repair_hours in ["5", "100000"] {
        let events = random(&Events {
            station_stops: Some(StopVariant {
                mean_open_hours: units(6),
                repair_hours: fixed(repair_hours),
            }),
            ..Events::default()
        });
        let mut b = PlantBuilder::new(60);
        let a = b.item("A");
        // The station is open on day 0 only.
        let closed: Vec<_> = (1..60).collect();
        b.station("M1", &a.site_location_id, ALL_DAY, &closed);
        b.make(&a, 0, vec![step(10, "M1", 0, 23 * 3_600)], &[]);
        let plant = b.build(Opening {
            sales: vec![sale("1", &a, 1, 0)],
            ..Opening::default()
        });
        let options = Options {
            days: 3,
            ..Options::default()
        };
        assert_eq!(plant.run(&options).shipped(0), Some(hour(0, 23)));

        // Three plans see the work that never ends.
        let run = plant.run(&Options {
            events: Some(&events),
            ..options
        });
        assert_eq!(run.plans.len(), 3);
        assert_eq!(run.shipped(0), None);
        let [started] = &run.log.started[..] else {
            unreachable!("one operation")
        };
        assert_eq!((started.at, started.ended_at), (hour(0, 0), None));
        let job = &run.world.jobs()[&started.job];
        let OperationStatus::Running(work) = &job.operations[0].status else {
            unreachable!("the work still runs")
        };
        assert!(work.end_at >= hour(60, 0));
        // The station works in all open hours that the stops leave.
        let open_s = |from: SchedTime, to: SchedTime| (to.0.min(DAY_S) - from.0).max(0);
        let stopped: i64 = run.log.stops.iter().map(|row| open_s(row.1, row.2)).sum();
        let in_run = work.segments.iter().map(|s| s.interval);
        let worked: i64 = in_run.map(|i| open_s(i.start_at, i.end_at)).sum();
        assert!(stopped > 0);
        assert_eq!(worked, DAY_S - stopped);
        assert_eq!(
            run.world.stations()[&station("M1")].running,
            Some((started.job, 0))
        );
    }
}

#[test]
fn a_station_takes_up_its_work_at_the_end_of_a_repair() {
    let events = Events {
        station_stops: Some(StopVariant {
            mean_open_hours: units(6),
            repair_hours: fixed("5"),
        }),
        ..Events::default()
    };
    // Without work the log shows the stops of the calendar.
    let mut bench = Bench::default();
    let stops = bench.run(Some(&events)).stops;
    let (_, from, to) = stops.iter().find(|row| row.0 == station("M1")).unwrap();
    bench.lot(vec![(step(10, "M1", 0, 60), Some("M1"), 0, 1)]);
    bench.schedule.operations[0].start_at = SchedTime(from.0 + 1);
    let log = bench.run(Some(&events));
    assert_eq!(log.stops, stops);
    assert_eq!(log.started[0].at, *to);
}

#[test]
fn work_that_random_events_make_longer_than_a_shift_pauses() {
    let mut bench = Bench::default();
    let mut long = step(10, "M1", 0, 7 * 3_600);
    long.run_interruptible = false;
    bench.lot(vec![(long, Some("M1"), 8, 15)]);
    let mut b = PlantBuilder::new(60);
    b.item("A1");
    b.station("M1", &ExtKey("site".into()), &[(8 * HOUR, 16 * HOUR)], &[]);
    let mut plant = b.build(Opening::default());
    plant.schedule.operations = bench.routes.clone();
    let events = Events {
        run_time_pct: Some(times("2")),
        ..Events::default()
    };
    let log = bench.run_on(&plant, 3, Some(&events));
    // 8 hours on the first day and 6 on the second one.
    assert_eq!(starts(&log), [row("A1", 0, 8, 38)]);
}

#[test]
fn a_transfer_without_transit_days_supplies_work_in_the_same_second() {
    let mut b = PlantBuilder::new(60);
    let here = b.item("P");
    b.item("A1");
    let origin = b.site(&[], 0);
    let there = b.catalog.item_at("P", &origin);
    b.station("M1", &here.site_location_id, ALL_DAY, &[]);
    let mut bench = Bench::default();
    let first = bench.lot(vec![(work(1), Some("M1"), 4, 5)]);
    let trip = lot(2, OrderType::Transfer, &here, 1);
    let sent = NeedKey::PlannedTransfer(trip.id, 0);
    bench.part(
        first,
        0,
        &here,
        PegSupply::Order(SupplyKey::Planned(trip.id)),
    );
    bench.needs.push(need(sent, 9, &there, 1));
    bench.pegs.push(peg(sent, PegSupply::Stock, 1));
    bench.schedule.transfers.push(ScheduledDispatch {
        // The transfer is the only real order until then.
        transfer: TransferId(1),
        origin: station(&origin.0),
        transit_days: 0,
        dispatch_at: hour(0, 4),
    });
    bench.lots.push(trip);
    let mut plant = b.build(Opening {
        stock: vec![(there, units(1))],
        ..Opening::default()
    });
    plant.schedule.operations = bench.routes.clone();
    let log = bench.run_on(&plant, 1, None);
    assert_eq!(log.dispatched[0].0, hour(0, 4));
    assert_eq!(log.arrived[0].0, hour(0, 4));
    assert_eq!(starts(&log), [row("A1", 0, 4, 5)]);
}

/// Plans the orders of [group_of_two] until they are real. Each transfer has its planned
/// departure in the schedule.
struct TwoOrders {
    order_type: OrderType,
    here: PoolNodeKey,
    there: PoolNodeKey,
}

impl Planner for TwoOrders {
    fn plan(&mut self, _: NaiveDate, _: SchedTime, world: &World) -> Result<NewPlan, SimError> {
        let mut plan = NewPlan::default();
        for id in world.ordered().keys() {
            let goods = NeedKey::Transfer(*id, 0);
            plan.needs.push(need(goods, id.0, &self.there, 10));
            plan.pegs.push(peg(goods, PegSupply::Stock, 10));
        }
        let ordered = world.purchases().len() + world.ordered().len() + world.transfers().len();
        if ordered > 0 || !world.stock().balance(&self.here).usable().is_zero() {
            return Ok(plan);
        }
        for (id, day) in [(1, 8), (2, 11)] {
            let mut row = lot(id, self.order_type, &self.here, 10);
            row.release_date = date(day);
            row.receipt_date = date(day + 2);
            row.group = PlannedOrderId(1);
            if self.order_type == OrderType::Transfer {
                let goods = NeedKey::PlannedTransfer(row.id, 0);
                plan.needs.push(need(goods, id, &self.there, 10));
                plan.pegs.push(peg(goods, PegSupply::Stock, 10));
            }
            plan.lots.push(row);
        }
        Ok(plan)
    }

    fn schedule(
        &mut self,
        _: NaiveDate,
        _: SchedTime,
        world: &World,
    ) -> Result<Schedule, SimError> {
        let rows = world.ordered().iter().map(|(id, row)| {
            let day = (row.release_date - date(0)).num_days();
            ScheduledDispatch {
                transfer: *id,
                origin: station(&self.there.site_location_id.0),
                transit_days: 2,
                dispatch_at: hour(u32::try_from(day).unwrap(), 0),
            }
        });
        Ok(Schedule {
            transfers: rows.collect(),
            ..Schedule::default()
        })
    }

    fn operation_yield(&self, _: &ExtKey, _: usize) -> rust_decimal::Decimal {
        rust_decimal::Decimal::ONE_HUNDRED
    }

    fn part_use(&self, _: &ExtKey, _: &[Arc<str>]) -> Result<PartUse, SimError> {
        Ok(ONE_PART)
    }
}

/// Two orders of ten units for days 10 and 13 that take two days and belong to one group.
///
/// The planner makes a plan on each day and repeats an order until it is real.
fn group_of_two(order_type: OrderType, fence: u32) -> (Run, PoolNodeKey) {
    let mut b = PlantBuilder::new(60);
    let here = b.item("P");
    let origin = b.site(&[], 0);
    let there = b.catalog.item_at("P", &origin);
    let mut plant = b.build(Opening {
        stock: vec![(there.clone(), units(20))],
        ..Opening::default()
    });
    let mut fenced = plant.catalog.policies.iter_mut();
    let policy = fenced.find(|row| row.site_location_id == here.site_location_id);
    policy.unwrap().planning_time_fence_days = fence;

    let mut planner = TwoOrders {
        order_type,
        here: here.clone(),
        there,
    };
    let options = Options {
        days: 15,
        ..Options::default()
    };
    let mut log = common::Log::default();
    let ended = plant.run_to_end(&options, &mut planner, &mut log).unwrap();
    let run = Run {
        world: ended.world,
        waits: ended.waits,
        late_lines: ended.late_lines,
        plans: Vec::new(),
        schedules: Vec::new(),
        log,
    };
    (run, here)
}

fn arrivals(run: &Run) -> Vec<SchedTime> {
    run.log.arrived.iter().map(|row| row.0).collect()
}

#[test]
fn all_purchases_of_a_group_go_out_on_its_first_release_date() {
    // The planning time fence of two days makes both purchases real on day 6.
    for (fence, placed) in [(0, 8), (2, 6)] {
        let (run, here) = group_of_two(OrderType::Purchase, fence);
        let days: Vec<_> = run.log.placed.iter().map(|row| row.0).collect();
        assert_eq!(days, [hour(placed, 0); 2]);
        // Each one keeps its own promised date, so no goods come early.
        assert_eq!(arrivals(&run), [hour(10, 0), hour(13, 0)]);
        assert_eq!(run.world.stock().balance(&here).usable(), units(20));
    }
}

#[test]
fn all_transfers_of_a_group_are_ordered_together_and_leave_on_their_dates() {
    for (fence, ordered) in [(0, 8), (2, 6)] {
        let (run, here) = group_of_two(OrderType::Transfer, fence);
        let days: Vec<_> = run.log.ordered.iter().map(|row| row.0).collect();
        assert_eq!(days, [hour(ordered, 0); 2]);
        let left: Vec<_> = run
            .log
            .dispatched
            .iter()
            .map(|row| (row.0, row.1))
            .collect();
        // The transfers keep their identifiers.
        assert_eq!(
            left,
            [(hour(8, 0), TransferId(1)), (hour(11, 0), TransferId(2))]
        );
        assert_eq!(arrivals(&run), [hour(10, 0), hour(13, 0)]);
        assert_eq!(run.world.stock().balance(&here).usable(), units(20));
    }
}

#[test]
fn the_last_second_ships_sales_but_starts_nothing() {
    let p = node("P", "site");
    let mut bench = Bench::default();
    bench.lot(vec![(work(24), Some("M1"), 0, 24)]);
    bench.lot(vec![(work(1), Some("M1"), 24, 25)]);
    bench.opening.sales = vec![sale("1", &node("A1", "site"), 1, 0), sale("2", &p, 1, 1)];
    bench.opening.stock = vec![(p.clone(), units(1))];
    let made = NeedKey::Sale(SaleId(0), 0);
    let stocked = NeedKey::Sale(SaleId(1), 0);
    bench.needs = vec![
        need(made, 1, &node("A1", "site"), 1),
        need(stocked, 2, &p, 1),
    ];
    bench.pegs = vec![
        peg(
            made,
            PegSupply::Order(SupplyKey::Planned(PlannedOrderId(1))),
            1,
        ),
        peg(stocked, PegSupply::Stock, 1),
    ];
    let mut b = PlantBuilder::new(60);
    for name in ["A1", "A2", "P"] {
        b.item(name);
    }
    b.station("M1", &p.site_location_id, ALL_DAY, &[]);
    let mut plant = b.build(bench.opening.clone());
    plant.schedule.operations = bench.routes.clone();
    let mut script = script(|_, _: &World| {
        let plan = NewPlan {
            links: sched_core::shared::SupplyLinks::Fixed,
            lots: bench.lots.clone(),
            needs: bench.needs.clone(),
            pegs: bench.pegs.clone(),
        };
        (plan, bench.schedule.clone())
    });
    let mut log = common::Log::default();
    let options = Options {
        days: 1,
        ..Options::default()
    };
    let world = plant.run_with(&options, &mut script, &mut log).unwrap();
    assert_eq!(log.last_time(), hour(1, 0));
    assert_eq!(starts(&log), [row("A1", 0, 0, 24)]);
    let shipped: Vec<_> = world.sales().iter().map(|sale| sale.shipped_at).collect();
    assert_eq!(shipped, [Some(hour(1, 0)); 2]);
}

#[test]
fn a_schedule_that_does_not_fit_the_plan_is_an_error() {
    let mut b = PlantBuilder::new(60);
    b.item("A1");
    b.station("M1", &ExtKey("site".into()), ALL_DAY, &[]);
    let plant = b.build(Opening::default());
    let row = |work, operation, name: Option<&str>| ScheduledWork {
        work,
        operation,
        station: name.map(station),
        start_at: hour(0, 0),
        end_at: hour(0, 1),
    };
    let lot_1 = WorkRef::Planned(PlannedOrderId(1));
    for operations in [
        vec![row(WorkRef::Planned(PlannedOrderId(2)), 0, Some("M1"))],
        vec![row(WorkRef::Job(JobId(1)), 0, Some("M1"))],
        vec![row(lot_1, 1, Some("M1"))],
        vec![row(lot_1, 0, Some("M9"))],
        vec![row(lot_1, 0, Some("M1")), row(lot_1, 0, None)],
    ] {
        let mut script = script(|_, _: &World| {
            let mut made = lot(1, OrderType::Work, &node("A1", "site"), 1);
            made.operations = 1;
            let plan = NewPlan {
                lots: vec![made],
                ..NewPlan::default()
            };
            let schedule = Schedule {
                operations: operations.clone(),
                ..Schedule::default()
            };
            (plan, schedule)
        });
        let mut log = common::Log::default();
        let result = plant.run_with(&Options::default(), &mut script, &mut log);
        assert!(result.unwrap_err().is_invalid_plan(), "{operations:?}");
    }
}

#[test]
fn work_that_random_events_make_longer_than_the_calendar_starts() {
    // The station has three shifts of 8 hours, and the work needs 35 hours.
    let closed: Vec<_> = (3..60).collect();
    let events = random(&Events {
        run_time_pct: Some(times("5")),
        ..Events::default()
    });
    for interruptible in [true, false] {
        let mut b = PlantBuilder::new(60);
        let a = b.item("A");
        b.station("M1", &a.site_location_id, &[(8 * HOUR, 16 * HOUR)], &closed);
        let mut long = step(10, "M1", 0, 7 * 3_600);
        long.run_interruptible = interruptible;
        b.make(&a, 0, vec![long], &[]);
        let plant = b.build(Opening {
            sales: vec![sale("1", &a, 1, 0)],
            ..Opening::default()
        });
        let run = plant.run(&Options {
            days: 5,
            events: Some(&events),
            ..Options::default()
        });
        assert_eq!(run.shipped(0), None);
        let [started] = &run.log.started[..] else {
            unreachable!("one operation, got {:?}", run.log.started)
        };
        assert_eq!((started.at, started.ended_at), (hour(0, 8), None));
        // The rest ends after the clock, because nobody knows the shifts there.
        assert!(started.end_at >= hour(60, 0));
        let worked = started.run.segments.iter().map(|s| s.interval);
        let worked = worked.filter(|i| i.start_at < hour(60, 0));
        let worked: i64 = worked.map(|i| i.end_at.0 - i.start_at.0).sum();
        assert_eq!(worked, 24 * HOUR, "interruptible {interruptible}");
    }
}

#[test]
fn work_that_fits_a_shift_does_not_pause_at_the_end_of_the_calendar() {
    let mut bench = Bench::default();
    let mut whole = step(10, "M1", 0, 3_600);
    whole.run_interruptible = false;
    bench.lot(vec![(whole, Some("M1"), 15, 16)]);
    let mut b = PlantBuilder::new(60);
    b.item("A1");
    let closed: Vec<_> = (1..60).collect();
    let site = ExtKey("site".into());
    b.station("M1", &site, &[(8 * HOUR, 16 * HOUR)], &closed);
    let mut plant = b.build(Opening::default());
    plant.schedule.operations = bench.routes.clone();
    let events = Events {
        run_time_pct: Some(times("2")),
        ..Events::default()
    };
    // Two hours do not fit into the last hour. A later shift could take them.
    let log = bench.run_on(&plant, 3, Some(&events));
    assert_eq!(starts(&log), []);
}
