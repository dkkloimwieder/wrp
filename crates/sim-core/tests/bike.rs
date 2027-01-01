//! The bike of the owner in the simulation, with MRP and a schedule on each day.
//!
//! The press and the bench are open from 08:00 to 16:00 on every day. A wheel takes one hour and a
//! bike two hours. Capacity planning in MRP is off.

mod common;

use std::sync::Arc;

use chrono::NaiveDate;
use common::losses::losing;
use common::{HOUR, Options, Plant, PlantBuilder, Run, hour, step, units};
use mrp_core::{ExtKey, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::{RunDuration, SchedOperation, SchedTime};
use sim_core::SimError;
use sim_core::assign::{NeedRow, NewPlan};
use sim_core::engine::{NoObserver, PartUse, Planner, RandomEvents};
use sim_core::fixture::{need, sale};
use sim_core::ids::{NeedKey, SaleId};
use sim_core::planner::NoWatch;
use sim_core::settings::{Events, ReleasedWorkDates};
use sim_core::stations::Schedule;
use sim_core::world::{OpenSale, Opening, World};

type Nodes = [PoolNodeKey; 4];

fn work(station: &str, hours: i64) -> Vec<SchedOperation> {
    let mut row = step(10, station, 0, 0);
    row.run_duration = RunDuration::RatePerHour(Decimal::ONE / units(hours));
    vec![row]
}

/// A bike has 2 wheels and 1 frame, a wheel has 3 spokes.
fn bike_builder() -> (PlantBuilder, Nodes) {
    let mut b = PlantBuilder::new(200);
    let nodes = ["bike", "wheel", "frame", "spoke"].map(|name| b.item(name));
    let [bike, wheel, frame, spoke] = &nodes;
    for station in ["press", "bench"] {
        b.station(
            station,
            &bike.site_location_id,
            &[(8 * HOUR, 16 * HOUR)],
            &[],
        );
    }
    b.make(
        bike,
        1,
        work("bench", 2),
        &[(wheel, units(2), 0), (frame, units(1), 0)],
    );
    b.make(wheel, 1, work("press", 1), &[(spoke, units(3), 0)]);
    b.catalog.buy(frame, 3);
    b.catalog.buy(spoke, 2);
    (b, nodes)
}

fn shop() -> (Plant, Nodes) {
    let (b, nodes) = bike_builder();
    let bike = &nodes[0];
    let mut plant = b.build(Opening {
        sales: vec![sale("1", bike, 4, 10)],
        ..Opening::default()
    });
    for node in &nodes {
        plant.make_whole(&node.item_id);
    }
    (plant, nodes)
}

fn run(plant: &Plant, days: u32, events: Option<&RandomEvents>) -> Run {
    plant.run(&Options {
        days,
        events,
        ..Options::default()
    })
}

/// Units of an item that came from a vendor.
fn bought(run: &Run, node: &PoolNodeKey) -> Decimal {
    let rows = run.log.arrived.iter().filter(|row| row.3 == *node);
    rows.map(|row| row.4).sum()
}

/// Started, good and lost units of all jobs of an item.
fn made(run: &Run, node: &PoolNodeKey) -> [Decimal; 3] {
    let mut sum = [Decimal::ZERO; 3];
    for (_, _, job, good) in run.log.finished.iter().filter(|row| *row.2.node == *node) {
        for (total, units) in sum.iter_mut().zip([job.start_qty, *good, job.scrapped()]) {
            *total += units;
        }
    }
    sum
}

/// Prints every event, for a comparison with the table.
fn show(run: &Run, nodes: &Nodes) {
    let text = |at: SchedTime| {
        format!(
            "day {} {:02}:{:02}",
            at.0 / 86_400,
            at.0 % 86_400 / 3_600,
            at.0 % 3_600 / 60
        )
    };
    for (at, _, usable, node, units) in &run.log.arrived {
        println!(
            "{} arrived {units} {}, usable {}",
            text(*at),
            node.item_id.0,
            text(*usable)
        );
    }
    for node in nodes {
        for (_, from, to) in run.work(node) {
            println!("{} to {} work on {}", text(from), text(to), node.item_id.0);
        }
    }
    println!("shipped {:?}", run.shipped(0).map(text));
}

/// Nothing is left in stock, on order or in work.
fn check_empty(run: &Run, nodes: &Nodes) {
    for node in nodes {
        let balance = run.world.stock().balance(node);
        assert_eq!(
            balance.usable() + balance.processing(),
            Decimal::ZERO,
            "{node:?}"
        );
    }
    assert!(run.world.purchases().is_empty() && run.world.jobs().is_empty());
}

#[test]
fn step_12_the_base_in_twelve_days() {
    let (plant, nodes) = shop();
    let run = run(&plant, 12, None);
    show(&run, &nodes);
    let [bike, wheel, frame, spoke] = &nodes;
    assert_eq!(
        [bought(&run, spoke), bought(&run, frame)],
        [24, 4].map(units)
    );
    assert_eq!(made(&run, wheel), [8, 8, 0].map(units));
    assert_eq!(made(&run, bike), [4, 4, 0].map(units));
    assert_eq!(run.shipped(0), Some(hour(10, 0)));
    check_empty(&run, &nodes);
}

#[test]
fn step_13_the_wheel_job_loses_one_wheel() {
    let (plant, nodes) = shop();
    let [bike, wheel, frame, spoke] = &nodes;
    let events = losing(&[(wheel, 1, 0, 1)], &Events::default());
    let run = run(&plant, 16, Some(&events));
    show(&run, &nodes);
    assert_eq!(
        [bought(&run, spoke), bought(&run, frame)],
        [27, 4].map(units)
    );
    assert_eq!(made(&run, wheel), [9, 8, 1].map(units));
    assert_eq!(made(&run, bike), [4, 4, 0].map(units));
    assert!(run.shipped(0).unwrap() > hour(10, 0));
    check_empty(&run, &nodes);
}

/// The planner knows only the first sale of the factory. It plans one time, on day 0.
struct OneSale<P> {
    planner: P,
    known: World,
    new: NeedRow,
}

impl<P: Planner> Planner for OneSale<P> {
    fn plan(&mut self, date: NaiveDate, now: SchedTime, _: &World) -> Result<NewPlan, SimError> {
        let mut plan = self.planner.plan(date, now, &self.known)?;
        self.known.apply_plan(plan.clone())?;
        plan.needs.push(self.new.clone());
        Ok(plan)
    }

    fn schedule(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        _: &World,
    ) -> Result<Schedule, SimError> {
        self.planner.schedule(date, now, &self.known)
    }

    fn knows_sale(&self, sale: &OpenSale, date: NaiveDate) -> bool {
        sale.durable_key == "sale:known" && self.planner.knows_sale(sale, date)
    }

    fn operation_yield(&self, source: &ExtKey, operation: usize) -> rust_decimal::Decimal {
        self.planner.operation_yield(source, operation)
    }

    fn part_use(&self, source: &ExtKey, path: &[Arc<str>]) -> Result<PartUse, SimError> {
        self.planner.part_use(source, path)
    }
}

#[test]
fn step_17_a_new_sale_takes_only_free_units() {
    let (mut plant, [bike, ..]) = shop();
    plant.opening.stock = vec![(bike.clone(), units(9))];
    plant.opening.sales = vec![sale("new", &bike, 4, 8)];
    let once = Options {
        days: 12,
        replan_days: 12,
        ..Options::default()
    };
    // a) The sale is known only on its day.
    let mut prepared = plant.prepare(&once);
    prepared.known_days = Some(0);
    let run = plant.run_prepared(&prepared, &once);
    assert_eq!(run.shipped(0), Some(hour(8, 0)));

    // b) A known sale on day 9 takes 6 units, so only 3 are free.
    plant.opening.sales = vec![sale("known", &bike, 6, 9)];
    let prepared = plant.prepare(&once);
    let mut planner = OneSale {
        planner: prepared.planner(NoWatch),
        known: plant.world(),
        new: need(NeedKey::Sale(SaleId(1), 0), 2, &bike, 4),
    };
    let new = sale("new", &bike, 4, 8);
    plant.opening.sales.push(new);
    let world = plant
        .run_with(&once, &mut planner, &mut NoObserver)
        .unwrap();
    let shipped: Vec<_> = world.sales().iter().map(|row| row.shipped_at).collect();
    assert_eq!(shipped, [Some(hour(9, 0)), None]);
}

#[test]
fn step_20_the_press_can_start_a_job_without_a_date_for_its_second_part() {
    let mut builder = PlantBuilder::new(30);
    let [a, b, part] = ["A", "B", "part"].map(|name| builder.item(name));
    builder.station("press", &a.site_location_id, &[(8 * HOUR, 16 * HOUR)], &[]);
    let press = step(10, "press", 0, 14400);
    builder.make(
        &a,
        1,
        vec![press.clone(), step(20, "press", 0, 3600)],
        &[(&part, units(1), 1)],
    );
    builder.make(&b, 1, vec![press], &[]);
    builder.station(
        "closed",
        &a.site_location_id,
        &[(8 * HOUR, 16 * HOUR)],
        &[0, 1, 2, 3, 4],
    );
    builder.make(&part, 1, work("closed", 1), &[]);
    let plant = builder.build(Opening {
        sales: vec![sale("A", &a, 1, 1), sale("B", &b, 1, 2)],
        ..Opening::default()
    });
    let options = Options {
        days: 2,
        release_days: 7,
        work_dates: ReleasedWorkDates::Schedule,
        max_days_early: -1,
        ..Options::default()
    };
    let mut prepared = plant.prepare(&options);
    prepared.policy.display_horizon_days = 3;
    let run = plant.run_prepared(&prepared, &options);
    assert_eq!(run.work(&a), [(0, hour(0, 8), hour(0, 12))]);
    assert_eq!(run.work(&b), [(0, hour(0, 12), hour(0, 16))]);
}

/// Check all real orders, including the sizes of individual lots.
fn orders(run: &Run, nodes: &Nodes, wheels: &[i64], bikes: &[i64], lost: i64, transfers: usize) {
    let [bike, wheel, frame, spoke] = nodes;
    let log = &run.log;
    assert_eq!(log.created.len(), wheels.len() + bikes.len());
    assert_eq!(log.placed.len(), wheels.len() + bikes.len());
    assert_eq!(log.ordered.len(), transfers);
    assert!(
        run.world.jobs().is_empty()
            && run.world.purchases().is_empty()
            && run.world.transfers().is_empty()
    );
    for (product, part, lots, per, scrap) in
        [(wheel, spoke, wheels, 3, lost), (bike, frame, bikes, 1, 0)]
    {
        let starts: Vec<_> = log
            .finished
            .iter()
            .filter(|row| *row.2.node == *product)
            .map(|row| row.2.start_qty)
            .collect();
        assert_eq!(starts, lots.iter().copied().map(units).collect::<Vec<_>>());
        let total = lots.iter().sum::<i64>();
        assert_eq!(made(run, product), [total, total - scrap, scrap].map(units));
        assert_eq!(bought(run, part), units(total * per));
    }
}

fn shifts(run: &Run, node: &PoolNodeKey, expected: &[(u32, i64, i64)]) {
    let segments = run
        .log
        .started
        .iter()
        .filter(|row| row.node == *node)
        .flat_map(|row| &row.run.segments);
    let actual: Vec<_> = segments
        .map(|s| (s.interval.start_at, s.interval.end_at))
        .collect();
    let times: Vec<_> = expected
        .iter()
        .map(|&(day, start, end)| (hour(day, start), hour(day, end)))
        .collect();
    assert_eq!(actual, times, "{node:?}");
}

#[test]
fn step_21_frames_arrive_two_days_late() {
    let (plant, nodes) = shop();
    let [bike, wheel, frame, _] = &nodes;
    let mut events = losing(&[], &Events::default());
    events.late_purchase = Some((format!("number {}", frame.item_id.0), 2));
    let run = run(&plant, 12, Some(&events));
    show(&run, &nodes);
    orders(&run, &nodes, &[8], &[4], 0, 0);
    assert!(
        run.log
            .arrived
            .iter()
            .any(|row| row.3 == *frame && row.0 == hour(11, 0) && row.4 == units(4))
    );
    shifts(&run, wheel, &[(8, 8, 16)]);
    shifts(&run, bike, &[(11, 8, 16)]);
    assert_eq!(run.shipped(0), Some(hour(11, 16)));
    check_empty(&run, &nodes);
}

fn two_sales() -> (Plant, Nodes) {
    let (mut plant, nodes) = shop();
    plant.opening.sales.push(sale("2", &nodes[0], 2, 12));
    (plant, nodes)
}

#[test]
fn step_22_two_separate_sales() {
    let (plant, nodes) = two_sales();
    let run = run(&plant, 14, None);
    show(&run, &nodes);
    orders(&run, &nodes, &[8, 4], &[4, 2], 0, 0);
    shifts(&run, &nodes[1], &[(8, 8, 16), (10, 8, 12)]);
    shifts(&run, &nodes[0], &[(9, 8, 16), (11, 8, 12)]);
    assert_eq!(run.shipped(0), Some(hour(10, 0)));
    assert_eq!(run.shipped(1), Some(hour(12, 0)));
    check_empty(&run, &nodes);
}

#[test]
fn step_23_safety_stock_covers_a_scrapped_wheel() {
    let (mut plant, nodes) = shop();
    let [bike, wheel, ..] = &nodes;
    plant.opening.stock.push((wheel.clone(), units(2)));
    for policy in &mut plant.catalog.policies {
        if policy.item_id == wheel.item_id {
            policy.safety_stock_qty = units(2);
        }
    }
    let events = losing(&[(wheel, 1, 0, 1)], &Events::default());
    let run = run(&plant, 16, Some(&events));
    show(&run, &nodes);
    orders(&run, &nodes, &[8, 1], &[4], 1, 0);
    shifts(&run, wheel, &[(8, 8, 16), (11, 8, 9)]);
    shifts(&run, bike, &[(9, 8, 16)]);
    assert_eq!(run.shipped(0), Some(hour(10, 0)));
    for node in &nodes {
        let balance = run.world.stock().balance(node);
        assert_eq!(
            balance.usable(),
            if node == wheel { units(2) } else { units(0) }
        );
        assert_eq!(balance.processing(), units(0));
    }
}

#[test]
fn step_24_press_stops_at_noon() {
    let (plant, nodes) = shop();
    let mut events = losing(&[], &Events::default());
    let press = sched_core::ExtKey("press".into());
    let stop = sched_core::TimeInterval {
        start_at: hour(8, 12),
        end_at: hour(8, 16),
    };
    events.station_failure = Some((press.clone(), stop));
    let run = run(&plant, 12, Some(&events));
    show(&run, &nodes);
    assert_eq!(run.log.stops, [(press, hour(8, 12), hour(8, 16))]);
    orders(&run, &nodes, &[8], &[4], 0, 0);
    shifts(&run, &nodes[1], &[(8, 8, 12), (9, 8, 12)]);
    shifts(&run, &nodes[0], &[(9, 12, 16), (10, 8, 12)]);
    assert_eq!(run.shipped(0), Some(hour(10, 12)));
    check_empty(&run, &nodes);
}

#[test]
fn step_25_weekly_mrp_and_daily_schedules() {
    let (plant, nodes) = shop();
    let run = plant.run(&Options {
        days: 12,
        replan_days: 7,
        schedule_days: Some(1),
        ..Options::default()
    });
    show(&run, &nodes);
    assert_eq!(run.log.plans, [hour(0, 0), hour(7, 0)]);
    assert_eq!(
        run.schedules.iter().map(|s| s.at).collect::<Vec<_>>(),
        (0..12).map(|day| hour(day, 0)).collect::<Vec<_>>()
    );
    orders(&run, &nodes, &[8], &[4], 0, 0);
    shifts(&run, &nodes[1], &[(8, 8, 16)]);
    shifts(&run, &nodes[0], &[(9, 8, 16)]);
    assert_eq!(run.shipped(0), Some(hour(10, 0)));
    check_empty(&run, &nodes);
}

#[test]
fn step_26_two_days_to_the_second_site() {
    let (mut b, nodes) = bike_builder();
    let [bike, wheel, ..] = &nodes;
    let site = b.site(&[], 0);
    let destination = b.catalog.item_at("bike", &site);
    b.catalog.transfer(&destination, &bike.site_location_id, 2);
    let mut plant = b.build(Opening {
        sales: vec![sale("1", &destination, 4, 10)],
        ..Opening::default()
    });
    for node in &nodes {
        plant.make_whole(&node.item_id);
    }
    let run = run(&plant, 12, None);
    show(&run, &nodes);
    orders(&run, &nodes, &[8], &[4], 0, 1);
    shifts(&run, wheel, &[(6, 8, 16)]);
    shifts(&run, bike, &[(7, 8, 16)]);
    assert_eq!(run.log.sent, [(bike.clone(), units(4))]);
    assert_eq!(run.log.dispatched.len(), 1);
    let (at, id, trip) = &run.log.dispatched[0];
    assert_eq!((*at, trip.arrival_at), (hour(8, 0), hour(10, 0)));
    assert!(run.log.arrived.contains(&(
        hour(10, 0),
        sim_core::ids::SupplyKey::Transfer(*id),
        hour(10, 0),
        destination.clone(),
        units(4)
    )));
    assert_eq!(run.shipped(0), Some(hour(10, 0)));
    check_empty(&run, &nodes);
    let stock = run.world.stock().balance(&destination);
    assert_eq!(stock.usable() + stock.processing(), units(0));
}

#[test]
fn step_27_combined_sales_with_and_without_capacity() {
    use sim_core::fixture::date;
    for capacity in [false, true] {
        let (mut plant, nodes) = two_sales();
        plant.catalog.combine_start = mrp_core::CombineStart::FirstNeed;
        for policy in &mut plant.catalog.policies {
            policy.combine_days = 7;
        }
        if capacity {
            common::random_plant::with_capacity(&mut plant);
        }
        let run = run(&plant, 14, None);
        show(&run, &nodes);
        let lots = &run.plan_of(0).plan.lots;
        let expected = if capacity {
            [(6, 8, 10), (12, 6, 8), (6, 5, 8), (36, 4, 6)]
        } else {
            [(6, 9, 10), (12, 8, 9), (6, 6, 9), (36, 6, 8)]
        };
        assert_eq!(lots.len(), 4);
        for (node, (qty, start, due)) in nodes.iter().zip(expected) {
            assert!(
                lots.iter().any(|lot| *lot.node == *node
                    && lot.quantity == units(qty)
                    && lot.release_date == date(start)
                    && lot.receipt_date == date(due)),
                "{} {qty} ({start}>{due}), capacity {capacity}",
                node.item_id.0
            );
        }
        orders(&run, &nodes, &[12], &[6], 0, 0);
        if capacity {
            shifts(&run, &nodes[1], &[(6, 8, 16), (7, 8, 12)]);
            shifts(&run, &nodes[0], &[(8, 8, 16), (9, 8, 12)]);
            assert_eq!(run.shipped(0), Some(hour(10, 0)));
        } else {
            shifts(&run, &nodes[1], &[(8, 8, 16), (9, 8, 12)]);
            shifts(&run, &nodes[0], &[(9, 12, 16), (10, 8, 16)]);
            assert_eq!(run.shipped(0), Some(hour(10, 16)));
        }
        assert_eq!(run.shipped(1), Some(hour(12, 0)));
        check_empty(&run, &nodes);
    }
}

#[test]
fn step_28_sale_before_remaining_forecast() {
    let (mut b, [bike, _, frame, _]) = bike_builder();
    b.catalog.forecast(&bike, 8, 10);
    let plant = b.build(Opening {
        sales: vec![sale("1", &bike, 4, 10)],
        stock: vec![(bike.clone(), units(4))],
        ..Opening::default()
    });
    let mut events = losing(&[], &Events::default());
    events.late_purchase = Some((format!("number {}", frame.item_id.0), 2));
    let run = plant.run(&Options {
        days: 14,
        replan_days: 14,
        supply_links: sched_core::shared::SupplyLinks::Fixed,
        events: Some(&events),
        ..Options::default()
    });
    assert_eq!(run.shipped(0), Some(hour(10, 0)));
    assert_eq!(made(&run, &bike), [4, 4, 0].map(units));
    assert!(
        run.plan_of(0)
            .plan
            .pegs
            .iter()
            .any(|peg| peg.need == NeedKey::Sale(SaleId(0), 0)
                && peg.supply == sim_core::ids::PegSupply::Stock
                && peg.quantity == units(4))
    );
    shifts(&run, &bike, &[(11, 8, 16)]);
}

#[test]
fn step_29_early_job_leaves_wheels_for_the_earlier_slot() {
    let (b, [bike, wheel, frame, spoke]) = bike_builder();
    let plant = b.build(Opening {
        sales: vec![sale("1", &bike, 2, 1), sale("2", &bike, 1, 2)],
        stock: vec![
            (wheel.clone(), units(2)),
            (frame, units(3)),
            (spoke, units(12)),
        ],
        ..Opening::default()
    });
    let mut events = losing(&[], &Events::default());
    events.station_failure = Some((
        sched_core::ExtKey("press".into()),
        sched_core::TimeInterval {
            start_at: hour(0, 8),
            end_at: hour(0, 10),
        },
    ));
    let run = plant.run(&Options {
        days: 3,
        replan_days: 3,
        max_days_early: 1,
        events: Some(&events),
        ..Options::default()
    });
    shifts(&run, &wheel, &[(0, 10, 12), (0, 12, 14)]);
    shifts(&run, &bike, &[(0, 12, 16), (1, 8, 10)]);
    assert_eq!(run.shipped(0), Some(hour(1, 0)));
    assert_eq!(run.shipped(1), Some(hour(2, 0)));
}

#[test]
fn step_32_bikes_and_trikes_share_wheels_after_one_loss() {
    let (mut b, nodes) = bike_builder();
    let [bike, wheel, frame, spoke] = &nodes;
    let trike = b.item("trike");
    b.make(
        &trike,
        1,
        work("bench", 2),
        &[(wheel, units(3), 0), (frame, units(1), 0)],
    );
    let mut plant = b.build(Opening {
        sales: vec![sale("1", bike, 2, 10), sale("2", &trike, 2, 11)],
        ..Opening::default()
    });
    for node in nodes.iter().chain([&trike]) {
        plant.make_whole(&node.item_id);
    }
    let events = losing(&[(wheel, 1, 0, 1)], &Events::default());
    let run = run(&plant, 16, Some(&events));
    let log = &run.log;
    assert_eq!(log.created.len(), 5);
    assert_eq!(log.finished.len(), 5);
    assert_eq!(log.placed.len(), 5);
    assert!(log.ordered.is_empty() && run.world.transfers().is_empty());
    assert!(run.world.lots().is_empty());
    assert!(run.world.ordered().is_empty());
    let wheels: Vec<_> = log
        .finished
        .iter()
        .filter(|r| *r.2.node == *wheel)
        .map(|r| [r.2.start_qty, r.3, r.2.scrapped()])
        .collect();
    assert_eq!(
        wheels,
        [[4, 3, 1], [1, 1, 0], [6, 6, 0]].map(|row| row.map(units))
    );
    assert_eq!(made(&run, wheel), [11, 10, 1].map(units));
    shifts(&run, wheel, &[(8, 8, 12), (9, 8, 9), (11, 8, 14)]);
    shifts(&run, bike, &[(9, 9, 13)]);
    shifts(&run, &trike, &[(11, 14, 16), (12, 8, 10)]);
    for node in [bike, &trike] {
        assert_eq!(made(&run, node), [2, 2, 0].map(units));
    }
    assert_eq!(run.shipped(0), Some(hour(10, 0)));
    assert_eq!(run.shipped(1), Some(hour(12, 10)));
    let spokes: Vec<_> = log
        .arrived
        .iter()
        .filter(|r| r.3 == *spoke)
        .map(|r| (r.2, r.4))
        .collect();
    assert_eq!(
        spokes,
        [
            (hour(8, 0), units(12)),
            (hour(9, 0), units(18)),
            (hour(11, 0), units(3))
        ]
    );
    assert_eq!(
        [bought(&run, spoke), bought(&run, frame)],
        [33, 4].map(units)
    );
    check_empty(&run, &nodes);
    let stock = run.world.stock().balance(&trike);
    assert_eq!(stock.usable() + stock.processing(), units(0));
}

#[test]
fn step_29_retry_at_slot_without_a_stock_event() {
    let (b, [bike, wheel, frame, spoke]) = bike_builder();
    let plant = b.build(Opening {
        sales: vec![sale("1", &bike, 2, 1), sale("2", &bike, 1, 2)],
        stock: vec![(wheel, units(2)), (frame, units(3)), (spoke, units(12))],
        ..Opening::default()
    });
    let mut events = losing(&[], &Events::default());
    events.station_failure = Some((
        sched_core::ExtKey("press".into()),
        sched_core::TimeInterval {
            start_at: hour(0, 8),
            end_at: hour(1, 8),
        },
    ));
    let run = plant.run(&Options {
        days: 3,
        replan_days: 3,
        max_days_early: 1,
        events: Some(&events),
        ..Options::default()
    });
    let bench: Vec<_> = run.schedules[0]
        .schedule
        .operations
        .iter()
        .filter(|o| o.station.as_ref().is_some_and(|s| s.0 == "bench"))
        .map(|o| o.start_at)
        .collect();
    assert_eq!(bench, [hour(0, 10), hour(0, 14)]);
    assert_eq!(run.work(&bike)[0], (0, hour(0, 14), hour(0, 16)));
}
