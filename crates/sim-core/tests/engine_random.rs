//! Random plants with the real MRP and the real scheduler.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::BTreeMap;

use common::{HOUR, Options, Plant, PlantBuilder, Run, SmallPlanner, step, units};
use cost_core::{CostInput, Rate, RawOperation, standard_costs};
use mrp_core::{ExtKey, OrderType, PlannedOrderId, PoolNodeKey, SourceType};
use proptest::test_runner::Config;
use proptest::{prelude::any, proptest};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sched_core::{RunDuration, SchedTime};
use sim_core::basis::{CostBasis, Period, StationCalendar};
use sim_core::engine::RandomEvents;
use sim_core::fixture::{DAY_S, purchase, sale, settings as run_settings};
use sim_core::ids::WorkRef;
use sim_core::ledger::{Ledger, Totals};
use sim_core::random::{Generator, Trial};
use sim_core::settings::{EventRange, Events, LateEvents, StationStopEvents};
use sim_core::world::{Job, Opening, OperationStatus, WorkSegment};

const DAYS: u32 = 12;

struct Choices(Generator);

impl Choices {
    fn below(&mut self, limit: u32) -> u32 {
        u32::try_from(self.0.next_u64() % u64::from(limit)).unwrap()
    }

    fn one_in(&mut self, limit: u32) -> bool {
        self.below(limit) == 0
    }

    fn some_days(&mut self) -> Vec<u32> {
        (0..70).filter(|_| self.one_in(5)).collect()
    }

    fn hours(&mut self, limit: u32) -> i64 {
        i64::from(self.below(limit)) * HOUR
    }
}

/// Two sites, three stations and three levels. Everything else is random.
fn plant(seed: u64) -> (Plant, Options<'static>) {
    let mut c = Choices(Generator::new(seed));
    // The clock moves on some day in half of the cases.
    let change = [None, None, Some(1), Some(-1)][c.below(4) as usize];
    let change = change.map(|step| (1 + c.below(8), step));
    let mut b = PlantBuilder::with_clock_change(80, change);
    let (closed, cutoff) = (c.some_days(), c.hours(20));
    b.first_site(&closed, cutoff);
    let west = b.item("A").site_location_id;
    let (closed, cutoff) = (c.some_days(), c.hours(20));
    let east = b.site(&closed, cutoff);
    let shifts: [&[(i64, i64)]; 4] = [
        &[(0, DAY_S)],
        &[(6 * HOUR, 14 * HOUR)],
        &[(7 * HOUR, 11 * HOUR), (12 * HOUR, 18 * HOUR)],
        // A night shift touches the next day without a gap.
        &[(0, 5 * HOUR), (20 * HOUR, 26 * HOUR)],
    ];
    for name in ["M1", "M2", "M3"] {
        let shift = shifts[c.below(4) as usize];
        let closed = if c.one_in(2) {
            c.some_days()
        } else {
            Vec::new()
        };
        b.station(name, &west, shift, &closed);
    }

    let mut parts = Vec::new();
    for name in ["P", "Q"] {
        let here = b.item(name);
        let there = b.catalog.item_at(name, &east);
        if c.one_in(2) {
            b.catalog.transfer(&here, &east, c.below(4));
        } else {
            b.catalog.buy(&here, c.below(5));
        }
        b.catalog.buy(&there, c.below(4));
        parts.push(here);
    }
    let mut made = parts.clone();
    let mut goods = Vec::new();
    for name in ["A", "B", "C", "D"] {
        let node = if name == "A" {
            sim_core::fixture::node("A", "site")
        } else {
            b.item(name)
        };
        let count = 1 + c.below(3);
        let steps = (0..count)
            .map(|index| {
                let station = ["M1", "M2", "M3"][c.below(3) as usize];
                let mut row = step(10 * (1 + i32::try_from(index).unwrap()), station, 0, 0);
                // Some operations have no work and some have odd seconds.
                if !c.one_in(5) {
                    row.base_setup_s = u64::from(c.below(3)) * 1_801;
                    row.run_duration =
                        RunDuration::RatePerHour(Decimal::new(i64::from(3 + c.below(60)), 1));
                }
                row.queue_s = u64::from(c.below(3)) * 1_800;
                row.move_s = u64::from(c.below(3)) * 1_800;
                row.wait_s = u64::from(c.below(2)) * 7_200;
                row.setup_interruptible = c.one_in(2);
                row.run_interruptible = !c.one_in(4);
                row
            })
            .collect();
        let mut lines = Vec::new();
        for part in &made {
            if c.one_in(2) {
                let quantity = Decimal::new(i64::from(5 + c.below(30)), 1);
                lines.push((part, quantity, c.below(count) as usize));
            }
        }
        b.make(&node, c.below(3), steps, &lines);
        made.push(node.clone());
        goods.push(node);
    }
    // One finished item goes to the other site.
    let far = b.catalog.item_at("D", &east);
    b.catalog.transfer(&far, &west, c.below(3));
    goods.push(far);
    for node in goods.iter().chain(&parts) {
        b.processing(node, c.below(3));
    }

    let mut opening = Opening::default();
    for (index, node) in goods.iter().chain(&parts).enumerate() {
        if c.one_in(2) {
            opening
                .stock
                .push((node.clone(), units(i64::from(c.below(12)))));
        }
        for number in 0..c.below(4) {
            let key = format!("{index}{number}");
            let day = c.below(DAYS + 6);
            let mut row = sale(&key, node, units(i64::from(1 + c.below(6))), day);
            row.priority = i32::try_from(c.below(2)).unwrap();
            opening.sales.push(row);
        }
    }
    for (number, node) in parts.iter().enumerate() {
        if c.one_in(2) {
            let quantity = units(i64::from(1 + c.below(9)));
            opening
                .purchases
                .push(purchase(&number.to_string(), node, quantity, c.below(5)));
        }
    }
    let options = Options {
        days: DAYS,
        replan_days: 1 + c.below(4),
        scope: [MaterialScope::Operation, MaterialScope::Order][c.below(2) as usize],
        max_days_early: [0, 2, -1][c.below(3) as usize],
        events: None,
    };
    (b.build(opening), options)
}

/// Compares each period with its schedule and returns the number of operations and transfers.
fn check_schedule(run: &Run) -> (usize, usize) {
    let end = SchedTime(i64::MAX);
    let mut done = (0, 0);
    for (index, planned) in run.plans.iter().enumerate() {
        let until = run.plans.get(index + 1).map_or(end, |next| next.at);
        // The first differences explain the later ones.
        let mut expected = Vec::new();
        for row in &planned.schedule.operations {
            if row.start_at < until {
                expected.push((
                    row.start_at,
                    row.end_at,
                    row.work,
                    row.operation,
                    row.station.clone(),
                ));
            }
        }
        let last = run.log.last_time();
        expected.retain(|row| row.0 < last || index + 1 < run.plans.len());
        let real = run
            .log
            .started
            .iter()
            .filter(|row| planned.at <= row.at && row.at < until);
        let mut real: Vec<_> = real
            .map(|row| {
                let work = row.lot.map_or(WorkRef::Job(row.job), WorkRef::Planned);
                (
                    row.at,
                    row.end_at,
                    work,
                    row.operation,
                    row.run.station.clone(),
                )
            })
            .collect();
        // A lot that became a job in this period keeps its name in the schedule.
        expected.sort();
        real.sort();
        let first = expected.iter().zip(&real).position(|(a, b)| a != b);
        let first = first.unwrap_or(expected.len().min(real.len()));
        assert_eq!(
            expected.get(first),
            real.get(first),
            "plan at {:?}, needs {:?}",
            planned.at,
            expected.get(first).map(|row| {
                let lots = &planned.plan.lots;
                lots.iter().find(|lot| WorkRef::Planned(lot.id) == row.2)
            })
        );
        done.0 += real.len();

        let trips = &planned.schedule.transfers;
        let mut expected: Vec<(SchedTime, PlannedOrderId)> = trips
            .iter()
            .filter(|row| row.dispatch_at < until.min(last))
            .map(|row| (row.dispatch_at, row.lot))
            .collect();
        expected.sort();
        let real = run.log.dispatched.iter();
        let mut real: Vec<_> = real
            .filter(|row| planned.at <= row.0 && row.0 < until)
            .map(|row| (row.0, row.1))
            .collect();
        real.sort();
        assert_eq!(expected, real, "transfers of the plan at {:?}", planned.at);
        done.1 += real.len();
    }
    done
}

/// Counts every unit again from the events alone.
fn check_balances(plant: &Plant, run: &Run) {
    let mut units = BTreeMap::<PoolNodeKey, Decimal>::new();
    for (node, quantity) in &plant.opening.stock {
        *units.entry(node.clone()).or_default() += quantity;
    }
    for (_, _, parts) in &run.log.taken {
        for (node, quantity) in parts {
            *units.entry(node.clone()).or_default() -= quantity;
        }
    }
    for (_, _, job, good) in &run.log.finished {
        *units.entry(PoolNodeKey::clone(&job.node)).or_default() += good;
    }
    for sale in run.world.sales().iter().filter(|s| s.shipped_at.is_some()) {
        *units.entry(sale.order.node.clone()).or_default() -= sale.order.quantity;
    }
    for (_, _, _, node, quantity) in &run.log.arrived {
        *units.entry(node.clone()).or_default() += quantity;
    }
    for (node, quantity) in &run.log.sent {
        *units.entry(node.clone()).or_default() -= quantity;
    }
    for (node, balance) in run.world.stock().iter() {
        let expected = units.remove(node).unwrap_or_default();
        assert_eq!(
            expected,
            balance.usable() + balance.processing(),
            "{node:?}"
        );
        assert!(balance.usable() >= Decimal::ZERO);
    }
    assert!(units.values().all(Decimal::is_zero), "{units:?}");
}

/// Each operation runs once, in route order, and each job takes each part once.
fn check_work(run: &Run) {
    let mut seen = BTreeMap::new();
    for row in &run.log.started {
        let next = seen.entry(row.job).or_insert(0);
        assert_eq!(row.operation, *next, "{:?}", row.job);
        *next += 1;
        // The log does not see how a stop changes work that still runs.
        let status = |jobs: &BTreeMap<_, Job>| {
            let job = jobs.get(&row.job)?;
            match &job.operations[row.operation].status {
                OperationStatus::Running(work) => Some(work.clone()),
                _ => None,
            }
        };
        let work = status(run.world.jobs()).unwrap_or(row.run.clone());
        let worked: i64 = work
            .segments
            .iter()
            .map(|s| s.interval.end_at.0 - s.interval.start_at.0)
            .sum();
        let known = i64::try_from(work.setup_s + work.run_s).unwrap();
        assert_eq!(worked, known);
        for (station, from, to) in &run.log.stops {
            let overlaps = |s: &WorkSegment| s.interval.start_at < *to && *from < s.interval.end_at;
            let same = row.run.station.as_ref() == Some(station);
            assert!(
                !same || !work.segments.iter().any(overlaps),
                "{:?}",
                row.job
            );
        }
    }
    for (_, id, job, _) in &run.log.finished {
        assert_eq!(seen[id], job.operations.len());
        let taken: usize = run
            .log
            .taken
            .iter()
            .filter(|row| row.1 == *id)
            .map(|row| row.2.len())
            .sum();
        let used = job.lines.iter().filter(|line| line.needed > Decimal::ZERO);
        assert_eq!(taken, used.count());
        assert!(run.log.created.iter().filter(|row| row.1 == *id).count() == 1);
    }
    for (id, station) in run.world.stations() {
        let mut busy: Vec<_> = run
            .log
            .started
            .iter()
            .filter(|row| row.run.station.as_ref() == Some(id))
            .map(|row| (row.at, row.ended_at.unwrap_or(row.run.end_at)))
            .collect();
        busy.sort();
        assert!(
            busy.array_windows().all(|[a, b]| a.1 <= b.0),
            "{id:?} runs two jobs"
        );
        if let Some((job, operation)) = station.running {
            let status = &run.world.jobs()[&job].operations[operation].status;
            assert!(matches!(status, OperationStatus::Running(_)));
        }
    }
}

fn events(seed: u64) -> RandomEvents {
    RandomEvents::new(Trial { seed, number: 1 }, &settings()).unwrap()
}

fn settings() -> Events {
    let range = |low, likely, high| EventRange {
        low: Decimal::new(low, 2),
        likely: Decimal::new(likely, 2),
        high: Decimal::new(high, 2),
    };
    let late = |percent| LateEvents {
        percent: units(percent),
        days: range(100, 200, 500),
    };
    Events {
        station_stops: Some(StationStopEvents {
            mean_open_hours: units(12),
            repair_hours: range(50, 300, 2_000),
        }),
        setup_time_factor: Some(range(50, 100, 200)),
        run_time_factor: Some(range(50, 100, 150)),
        late_purchases: Some(late(30)),
        late_transfers: Some(late(30)),
        part_use_factor: Some(range(90, 100, 120)),
        assembly_scrap_pct: Some(range(0, 200, 4_000)),
    }
}

#[test]
fn row_25_without_events_every_operation_follows_its_schedule() {
    let (mut operations, mut transfers, mut across, mut ships) = (0, 0, 0, 0);
    for seed in 0..250 {
        let (plant, options) = plant(seed);
        let run = plant.run(&options);
        let done = check_schedule(&run);
        check_balances(&plant, &run);
        check_work(&run);
        operations += done.0;
        transfers += done.1;
        let plans = &run.log.plans;
        let crosses =
            |row: &&common::Started| plans.iter().any(|at| row.at < *at && *at < row.end_at);
        across += run.log.started.iter().filter(crosses).count();
        ships += run
            .world
            .sales()
            .iter()
            .filter(|s| s.shipped_at.is_some())
            .count();
    }
    // The plants must cover the cases that the test is for.
    println!(
        "{operations} operations, {transfers} transfers, {across} across a plan, {ships} sales"
    );
    assert!(operations > 2_000 && transfers > 200 && across > 100 && ships > 500);
}

proptest! {
    #![proptest_config(Config::with_cases(150))]

    #[test]
    fn row_29_random_events_keep_the_balance_of_every_run(seed in any::<u64>()) {
        let (plant, mut options) = plant(seed);
        let events = events(seed);
        options.events = Some(&events);
        let run = plant.run(&options);
        check_balances(&plant, &run);
        check_work(&run);
    }
}

/// Invented costs for every source, operation and station of a plant.
fn costs(plant: &Plant) -> CostBasis {
    let mut input = CostInput::default();
    for policy in &plant.catalog.policies {
        input.unit_costs.insert(policy.item_id.clone(), units(3));
    }
    let rate = Rate {
        labor: Some(units(30)),
        overhead: Some(Decimal::new(475, 1)),
    };
    let mut stations = Vec::new();
    for calendar in &plant.schedule.calendars {
        let work_center_id = ExtKey(calendar.calendar_id.0.clone());
        input.rates.insert(work_center_id.clone(), rate);
        stations.push(StationCalendar {
            station: calendar.calendar_id.clone(),
            work_center_id,
            open: calendar.intervals.clone(),
        });
    }
    for (revision, route) in &plant.schedule.operations {
        let rows = route.iter().map(|step| RawOperation {
            id: ExtKey(format!("{} {}", revision.0, step.line_number)),
            number: step.line_number.to_string(),
            work_center_id: stations[0].work_center_id.clone(),
            setup_s: Some(step.base_setup_s.into()),
            run_rate: Some(match step.run_duration {
                RunDuration::RatePerHour(rate) => rate,
                RunDuration::FixedSeconds(_) => units(1_000),
            }),
        });
        input
            .operations
            .insert(ExtKey(revision.0.clone()), rows.collect());
    }
    let makes = plant.catalog.sources.iter();
    for source in makes.filter(|s| s.source_type == SourceType::Make) {
        input.standard_lots.insert(source.id.clone(), units(7));
    }
    let costs = standard_costs(&plant.catalog, &input).unwrap();
    let period = Period::new(&plant.clock, &run_settings(DAYS, &["base"])).unwrap();
    CostBasis::new(&plant.catalog, &input.unit_costs, &costs, &stations, period).unwrap()
}

#[test]
fn the_ledger_books_every_event_of_the_engine_without_a_loss_of_money() {
    let mut sums = Totals::default();
    let (mut scrapped, mut delivered) = (Decimal::ZERO, 0);
    for seed in 0..60 {
        let (mut plant, mut options) = plant(seed);
        if seed % 2 == 0 {
            let makes = plant.catalog.sources.iter_mut();
            for source in makes.filter(|s| s.source_type == SourceType::Make) {
                source.yield_pct = units(80);
            }
        }
        // A third of the runs has no events.
        let events = events(seed);
        options.events = (seed % 3 > 0).then_some(&events);
        let run = plant.run(&options);

        let basis = costs(&plant);
        let mut ledger = Ledger::new(&basis, &plant.world()).unwrap();
        let mut planner = SmallPlanner::new(&plant, options);
        let world = plant.run_with(&options, &mut planner, &mut ledger).unwrap();
        world.check();
        ledger.check(&world).unwrap();
        let totals = *ledger.totals();
        // The values change no event.
        assert_eq!(world.sales(), run.world.sales(), "{seed}");
        assert_eq!(world.stations(), run.world.stations(), "{seed}");
        assert!(world.jobs().keys().eq(run.world.jobs().keys()), "{seed}");

        for (_, _, job, good) in &run.log.finished {
            scrapped += job.start_qty - good;
        }
        let shipped = world.sales().iter().filter(|s| s.shipped_at.is_some());
        let shipped = u32::try_from(shipped.count()).unwrap();
        let result = ledger.finish(&world, &plant.clock).unwrap();
        let lines = &result.values;
        assert_eq!(
            lines.lines_due,
            lines.lines_on_time + lines.lines_late + lines.lines_not_shipped
        );
        assert!(lines.lines_on_time + lines.lines_late <= shipped, "{seed}");
        delivered += lines.lines_on_time + lines.lines_late;
        sums.purchased += totals.purchased;
        sums.labor += totals.labor;
        sums.overhead += totals.overhead;
        sums.shipped += totals.shipped;
    }
    // The plants must cover every way of the money.
    let paid = [sums.purchased, sums.labor, sums.overhead, sums.shipped];
    assert!(paid.iter().all(|sum| *sum > units(1_000)), "{sums:?}");
    assert!(
        scrapped > units(100) && delivered > 100,
        "{scrapped}, {delivered}"
    );
}

#[test]
fn delays_past_the_clock_do_not_stop_a_run() {
    let up_to = |high| EventRange {
        low: Decimal::ONE,
        likely: Decimal::ONE,
        high: units(high),
    };
    // The clock has 80 days. The second case has the limits of the settings.
    let mut endless = 0;
    for (days, hours) in [(150, 4_000), (100_000, 100_000)] {
        let mut settings = settings();
        for late in [&mut settings.late_purchases, &mut settings.late_transfers] {
            late.as_mut().unwrap().days = up_to(days);
        }
        settings.station_stops.as_mut().unwrap().repair_hours = up_to(hours);
        for seed in 0..50 {
            let (plant, mut options) = plant(seed);
            let events = RandomEvents::new(Trial { seed, number: 1 }, &settings).unwrap();
            options.events = Some(&events);
            let run = plant.run(&options);
            check_balances(&plant, &run);
            check_work(&run);
            let end_at = plant.clock.end_at();
            let mut steps = run.world.jobs().values().flat_map(|job| &job.operations);
            endless += usize::from(steps.any(|step| {
                matches!(&step.status, OperationStatus::Running(work) if work.end_at >= end_at)
            }));
        }
    }
    assert!(endless > 10, "only {endless} runs have work without an end");
}

#[test]
fn row_36_the_same_seed_gives_the_same_run() {
    let mut different = 0;
    for seed in 0..20 {
        let (plant, mut options) = plant(seed);
        let (first, other) = (events(1), events(2));
        options.events = Some(&first);
        let (a, b) = (plant.run(&options), plant.run(&options));
        assert_eq!((&a.log, &a.world), (&b.log, &b.world));
        options.events = Some(&other);
        different += usize::from(plant.run(&options).log != a.log);
    }
    assert!(
        different > 15,
        "another seed changed {different} of 20 runs"
    );
}

#[test]
fn row_34_events_that_are_off_change_nothing() {
    let one = Decimal::ONE;
    let fixed = |value| EventRange {
        low: value,
        likely: value,
        high: value,
    };
    let none = LateEvents {
        percent: Decimal::ZERO,
        days: fixed(one),
    };
    // Nothing is set, or every value is without an effect.
    let off = Events::default();
    let neutral = Events {
        setup_time_factor: Some(fixed(one)),
        run_time_factor: Some(fixed(one)),
        late_purchases: Some(none.clone()),
        late_transfers: Some(none),
        // These plants have no scrap allowance and a yield of 100 percent.
        part_use_factor: Some(fixed(one)),
        assembly_scrap_pct: Some(fixed(Decimal::ZERO)),
        ..Events::default()
    };
    for seed in 0..40 {
        let (plant, options) = plant(seed);
        let plain = plant.run(&options);
        for settings in [&off, &neutral] {
            let events = RandomEvents::new(Trial { seed, number: 0 }, settings).unwrap();
            let run = plant.run(&Options {
                events: Some(&events),
                ..options
            });
            assert_eq!((&run.log, &run.world), (&plain.log, &plain.world));
        }
    }
}

#[test]
fn work_orders_exist_only_from_their_first_try() {
    for seed in 0..40 {
        let (plant, options) = plant(seed);
        let run = plant.run(&options);
        // Without events a job starts in the second in which it becomes real.
        for (at, id) in &run.log.created {
            assert!(
                run.log
                    .started
                    .iter()
                    .any(|row| (row.at, row.job) == (*at, *id))
            );
        }
        let placed = run.log.placed.len();
        let released: usize = run
            .plans
            .iter()
            .map(|plan| {
                plan.plan
                    .lots
                    .iter()
                    .filter(|lot| lot.order_type == OrderType::Purchase)
                    .count()
            })
            .sum();
        assert!(placed <= released);
    }
}
