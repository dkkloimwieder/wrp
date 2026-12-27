//! Random plants with the real MRP and the real scheduler.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::NaiveDate;

use common::random_plant::{CLOCK_DAYS, DAYS, all_events, plant, whole_plant, with_capacity};
use common::{Options, Plant, Run, units};
use mrp_core::{ExtKey, OrderType, PoolNodeKey, SourceType};
use proptest::test_runner::Config;
use proptest::{prelude::any, proptest};
use rust_decimal::Decimal;
use sched_core::SchedTime;
use sim_core::SimError;
use sim_core::assign::NewPlan;
use sim_core::engine::{Observer, PartUse, Planner, RandomEvents};
use sim_core::fixture::settings as run_settings;
use sim_core::ids::{TransferId, WorkRef};
use sim_core::ledger::{Ledger, Totals};
use sim_core::planner::NoWatch;
use sim_core::random::Trial;
use sim_core::settings::{Events, LateVariant, Range};
use sim_core::stations::Schedule;
use sim_core::world::{Job, OperationStatus, WorkSegment, World};

/// Compares each period with its schedule and returns the number of operations and transfers.
fn check_schedule(run: &Run) -> (usize, usize) {
    let end = SchedTime(i64::MAX);
    let mut done = (0, 0);
    // A lot that became a job has the name of the job.
    let jobs: BTreeMap<_, _> = run.log.lots.iter().map(|(id, lot)| (*lot, *id)).collect();
    for (index, planned) in run.schedules.iter().enumerate() {
        let until = run.schedules.get(index + 1).map_or(end, |next| next.at);
        let real_name = |work| match work {
            WorkRef::Planned(lot) => {
                let job = jobs.get(&(planned.plan_at, lot)).copied();
                job.map_or(work, WorkRef::Job)
            }
            WorkRef::Job(_) => work,
        };
        let plan = run.plans.iter().find(|p| p.at == planned.plan_at).unwrap();
        // A preview without a slot for the last operation cannot become a job.
        let rows = &planned.schedule.operations;
        let mut expected = Vec::new();
        for row in rows {
            if let WorkRef::Planned(id) = row.work {
                let lot = plan.plan.lots.iter().find(|lot| lot.id == id).unwrap();
                if !rows
                    .iter()
                    .any(|op| op.work == row.work && op.operation + 1 == lot.operations)
                {
                    if let Some(job) = jobs.get(&(plan.at, id)) {
                        assert!(
                            run.log
                                .created
                                .iter()
                                .any(|(at, j)| j == job && *at >= until)
                        );
                    }
                    continue;
                }
            }
            if row.start_at < until {
                expected.push((
                    row.start_at,
                    row.end_at,
                    real_name(row.work),
                    row.operation,
                    row.station.clone(),
                ));
            }
        }
        let last = run.log.last_time();
        expected.retain(|row| row.0 < last || index + 1 < run.schedules.len());
        let real = run
            .log
            .started
            .iter()
            .filter(|row| planned.at <= row.at && row.at < until);
        let mut real: Vec<_> = real
            .map(|row| {
                let work = WorkRef::Job(row.job);
                (
                    row.at,
                    row.end_at,
                    work,
                    row.operation,
                    row.run.station.clone(),
                )
            })
            .collect();
        expected.sort();
        real.sort();
        let first = expected.iter().zip(&real).position(|(a, b)| a != b);
        let first = first.unwrap_or(expected.len().min(real.len()));
        assert_eq!(
            expected.get(first),
            real.get(first),
            "schedule at {:?}",
            planned.at,
        );
        done.0 += real.len();

        let trips = &planned.schedule.transfers;
        let mut expected: Vec<(SchedTime, TransferId)> = trips
            .iter()
            .filter(|row| row.dispatch_at < until.min(last))
            .map(|row| (row.dispatch_at, row.transfer))
            .collect();
        expected.sort();
        let real = run.log.dispatched.iter();
        let mut real: Vec<_> = real
            .filter(|row| planned.at <= row.0 && row.0 < until)
            .map(|row| (row.0, row.1))
            .collect();
        real.sort();
        assert_eq!(
            expected, real,
            "transfers of the schedule at {:?}",
            planned.at
        );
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
        // A job without units closes, and its other operations never run.
        let ran = job.operations.iter();
        let ran = ran.filter(|row| matches!(row.status, OperationStatus::Done(_)));
        assert_eq!(seen[id], ran.count());
        assert!(seen[id] == job.operations.len() || job.units().is_zero());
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
    RandomEvents::new(Trial { seed, number: 1 }, &all_events()).unwrap()
}

#[test]
fn row_25_without_events_every_operation_follows_its_schedule() {
    let (mut operations, mut transfers, mut across, mut ships) = (0, 0, 0, 0);
    let seeds = (0..250).flat_map(|seed| [(seed, false), (seed, true)]);
    for (seed, capacity) in seeds {
        let (mut plant, options) = plant(seed);
        if capacity {
            with_capacity(&mut plant);
        }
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

/// The factory before a schedule, without the times of the schedule.
#[derive(Default)]
struct Before(RefCell<Option<World>>);

struct Watched<'a, P> {
    planner: P,
    before: &'a Before,
}

impl<P: Planner> Planner for Watched<'_, P> {
    fn plan(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<NewPlan, SimError> {
        self.planner.plan(date, now, world)
    }

    fn schedule(
        &mut self,
        date: NaiveDate,
        now: SchedTime,
        world: &World,
    ) -> Result<Schedule, SimError> {
        *self.before.0.borrow_mut() = Some(world.clone());
        self.planner.schedule(date, now, world)
    }

    fn part_use(&self, source: &ExtKey, path: &[Arc<str>]) -> Result<PartUse, SimError> {
        self.planner.part_use(source, path)
    }
}

/// Compares the factory directly before and after each schedule.
struct Unchanged<'a> {
    before: &'a Before,
    plans: usize,
    schedules: usize,
}

impl Observer for Unchanged<'_> {
    fn planned(&mut self, _: &World) {
        self.plans += 1;
    }

    fn scheduled(&mut self, world: &World) {
        self.schedules += 1;
        let before = self.before.0.take().unwrap();
        let without_times = |world: &World| {
            let mut jobs = world.jobs().clone();
            for step in jobs.values_mut().flat_map(|job| &mut job.operations) {
                (step.scheduled_start_at, step.scheduled_end_at) = (None, None);
                step.scheduled.clear();
            }
            jobs
        };
        assert_eq!(without_times(&before), without_times(world));
        assert_eq!(before.lots(), world.lots());
        assert_eq!(before.purchases(), world.purchases());
        assert_eq!(before.ordered(), world.ordered());
        assert_eq!(before.transfers(), world.transfers());
        assert_eq!(before.processing(), world.processing());
        assert_eq!(before.sales(), world.sales());
        assert_eq!(before.stock(), world.stock());
        assert_eq!(before.assignments(), world.assignments());
    }
}

#[test]
fn without_release_a_schedule_changes_only_scheduled_times() {
    let (mut plans, mut schedules) = (0, 0);
    for seed in 0..60 {
        let (mut plant, mut options) = plant(seed);
        if seed % 2 == 0 {
            with_capacity(&mut plant);
        }
        let events = events(seed);
        options.events = Some(&events);
        (options.replan_days, options.schedule_days) = (4, Some(1));
        options.release_days = 0;
        let before = Before::default();
        let prepared = plant.prepare(&options);
        let mut planner = Watched {
            planner: prepared.planner(NoWatch),
            before: &before,
        };
        let mut observer = Unchanged {
            before: &before,
            plans: 0,
            schedules: 0,
        };
        plant
            .run_with(&options, &mut planner, &mut observer)
            .unwrap();
        plans += observer.plans;
        schedules += observer.schedules;
    }
    // Each run has twelve days.
    assert_eq!((plans, schedules), (60 * 3, 60 * 12));
}

fn check_random_events(seed: u64) {
    let (mut plant, mut options) = plant(seed);
    let events = events(seed);
    options.events = Some(&events);
    for capacity in [false, true] {
        if capacity {
            with_capacity(&mut plant);
        }
        options.short_production = capacity == seed.is_multiple_of(2);
        let run = plant.run(&options);
        check_balances(&plant, &run);
        check_work(&run);
    }
}

/// These plants have an order or an open job with more work than 80 days of shifts.
#[test]
fn row_29_random_events_keep_the_balance_with_very_long_orders() {
    for seed in [
        5_579_031_812_311_897_217,
        14_796_582_288_819_141_993,
        685_251_639_490_393_795,
    ] {
        check_random_events(seed);
    }
}

proptest! {
    #![proptest_config(Config::with_cases(150))]

    #[test]
    fn row_29_random_events_keep_the_balance_of_every_run(seed in any::<u64>()) {
        check_random_events(seed);
    }
}

// Changes the digest with the text of some rows.
fn add_rows(digest: &mut u64, rows: &[String]) {
    for byte in rows.iter().flat_map(|row| row.bytes()) {
        *digest = (*digest ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
}

// First recorded on b28538a to check runs without scrap or random part use.
// Separating overdue needs from later dates creates more lots even without losses.
#[test]
fn runs_without_a_loss_keep_their_digest() {
    let no_loss = Events {
        part_use_pct: None,
        assembly_scrap_pct: None,
        ..all_events()
    };
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    let mut counts = [0; 4];
    for seed in 0..40 {
        for of_seed in [plant, whole_plant] {
            let (mut plant, mut options) = of_seed(seed);
            if seed % 2 == 0 {
                with_capacity(&mut plant);
            }
            let events = RandomEvents::new(Trial { seed, number: 1 }, &no_loss).unwrap();
            options.events = (seed % 4 > 0).then_some(&events);
            let run = plant.run(&options);
            let log = &run.log;
            let started = log.started.iter();
            let started = started.map(|row| (row.job, row.operation, row.at, row.ended_at));
            let finished = log.finished.iter();
            let finished =
                finished.map(|(at, id, job, good)| (at, id, job.start_qty, job.quantity, good));
            let lots = run.plans.iter().flat_map(|plan| &plan.plan.lots);
            let lots = lots.map(|lot| {
                let dates = (lot.release_date, lot.receipt_date, lot.projected_date);
                (&lot.node, lot.start_qty, lot.quantity, dates)
            });
            let shipped = run.world.sales().iter().map(|sale| sale.shipped_at);
            let lists = [
                started.map(|row| format!("{row:?}")).collect::<Vec<_>>(),
                finished.map(|row| format!("{row:?}")).collect(),
                lots.map(|row| format!("{row:?}")).collect(),
                shipped.map(|row| format!("{row:?}")).collect(),
            ];
            for (count, rows) in counts.iter_mut().zip(&lists) {
                *count += rows.len();
                add_rows(&mut digest, rows);
            }
            let others = [
                format!("{:?}", log.taken),
                format!("{:?}", log.dispatched),
                format!("{:?}", log.placed),
            ];
            add_rows(&mut digest, &others);
        }
    }
    assert_eq!(
        (counts, digest),
        ([1_278, 559, 8_282, 874], 15_139_515_815_749_409_737)
    );
}

// No unit type of these plants has whole units, so whole units must not change their runs.
// Recorded again when a job began to lose its units at each operation. Such a loss gives the
// later operations less time and fewer parts. Recorded again when only bought parts kept
// their random use. Recorded again when the scrap of a lot with a fraction got three decimal
// places. Separating overdue needs from later dates also changed which jobs
// finished, which parts they took and which sales shipped.
#[test]
fn runs_with_all_events_keep_their_digest() {
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    let mut counts = [0; 3];
    for seed in 0..60 {
        let (mut plant, mut options) = plant(seed);
        if seed % 2 == 0 {
            with_capacity(&mut plant);
        }
        let events = events(seed);
        options.events = Some(&events);
        let run = plant.run(&options);
        let mut rows = Vec::new();
        for (at, id, job, good) in &run.log.finished {
            let quantities = (job.quantity, job.start_qty, good);
            rows.push(format!("{at:?} {id:?} {:?} {quantities:?}", job.node));
        }
        for (at, id, parts) in &run.log.taken {
            rows.push(format!("{at:?} {id:?} {parts:?}"));
        }
        let shipped = run.world.sales().iter().filter(|s| s.shipped_at.is_some());
        for sale in shipped.clone() {
            let (order, at) = (&sale.order, sale.shipped_at);
            rows.push(format!("{} {:?} {at:?}", order.durable_key, order.quantity));
        }
        let lists = [run.log.finished.len(), run.log.taken.len(), shipped.count()];
        for (sum, rows) in counts.iter_mut().zip(lists) {
            *sum += rows;
        }
        for byte in rows.iter().flat_map(|row| row.bytes()) {
            digest = (digest ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    assert_eq!(
        (counts, digest),
        ([450, 1_142, 257], 13_149_978_407_900_708_360)
    );
}

/// Repeats a run with the ledger and checks that no money is lost.
///
/// Returns the sums of the money and the number of delivered lines.
fn check_money(plant: &Plant, options: &Options, run: &Run) -> (Totals, u32) {
    let basis = plant.costs(&run_settings(DAYS, &["base"]));
    let mut ledger = Ledger::new(&basis, &plant.world()).unwrap();
    let prepared = plant.prepare(options);
    let mut planner = prepared.planner(NoWatch);
    let world = plant.run_with(options, &mut planner, &mut ledger).unwrap();
    world.check();
    ledger.check(&world).unwrap();
    let totals = *ledger.totals();
    // The values change no event.
    assert_eq!(world.sales(), run.world.sales());
    assert_eq!(world.stations(), run.world.stations());
    assert!(world.jobs().keys().eq(run.world.jobs().keys()));

    let shipped = world.sales().iter().filter(|s| s.shipped_at.is_some());
    let shipped = u32::try_from(shipped.count()).unwrap();
    let result = ledger.finish(&world, &plant.clock).unwrap();
    let lines = &result.values;
    assert_eq!(
        lines.lines_due,
        lines.lines_on_time + lines.lines_late + lines.lines_not_shipped
    );
    let delivered = lines.lines_on_time + lines.lines_late;
    assert!(delivered <= shipped);
    (totals, delivered)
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
        options.short_production = seed % 4 > 1;
        let run = plant.run(&options);
        let (totals, lines) = check_money(&plant, &options, &run);
        for (_, _, job, good) in &run.log.finished {
            scrapped += job.start_qty - good;
        }
        delivered += lines;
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

/// Test 14 of the order: units and money balance with scrap and extra use of parts, for both
/// values of short production.
#[test]
fn row_14_units_and_costs_balance_with_scrap_and_extra_use() {
    let losses = Events {
        part_use_pct: Some(Range::normal(units(0), units(30))),
        assembly_scrap_pct: Some(Range::normal(units(0), units(40))),
        ..Events::default()
    };
    let (mut scrapped, mut extra, mut reduced) = (Decimal::ZERO, 0, [0; 2]);
    for seed in 0..12 {
        let events = RandomEvents::new(Trial { seed, number: 1 }, &losses).unwrap();
        for (mut plant, mut options) in [plant(seed), whole_plant(seed)] {
            options.events = Some(&events);
            if seed % 3 == 0 {
                with_capacity(&mut plant);
            }
            for short_production in [false, true] {
                options.short_production = short_production;
                let run = plant.run(&options);
                check_balances(&plant, &run);
                check_work(&run);
                check_money(&plant, &options, &run);
                for (_, id, job, good) in &run.log.finished {
                    assert_eq!(job.start_qty, *good + job.scrapped(), "{seed} {id:?}");
                    assert!(job.quantity <= *good, "{seed} {id:?}");
                    scrapped += job.scrapped();
                    let more = job.lines.iter().filter(|line| line.needed > line.planned);
                    extra += more.count();
                }
                reduced[usize::from(short_production)] += run.log.reduced.len();
            }
        }
    }
    println!("{scrapped} units, {extra} times more parts, {reduced:?} smaller orders");
    assert!(scrapped > units(100) && extra > 100);
    assert!(reduced[0] > 50 && reduced[1] > reduced[0]);
}

/// Test 22 of the whole units, which is test 2 of the order. The log of each run checks that
/// all orders, stocks and parts are whole after each plan and each event.
#[test]
fn whole_items_stay_whole_in_random_plants_with_losses() {
    let (mut planned_loss, mut scrapped, mut splits) = (Decimal::ZERO, Decimal::ZERO, 0);
    let (mut extra, mut fewer, mut fractions, mut delivered) = (0, 0, 0, 0);
    // Each rule without its rounding fails in at least 8 of 10 plants.
    for seed in 0..15 {
        let (mut plant, mut options) = whole_plant(seed);
        let events = events(seed);
        for capacity in [false, true] {
            if capacity {
                with_capacity(&mut plant);
            }
            options.short_production = capacity == (seed % 2 == 0);
            for random in [None, Some(&events)] {
                options.events = random;
                let run = plant.run(&options);
                check_balances(&plant, &run);
                check_work(&run);
                delivered += check_money(&plant, &options, &run).1;

                for (_, _, job, good) in &run.log.finished {
                    planned_loss += job.start_qty - job.quantity;
                    scrapped += job.start_qty - good;
                    for line in &job.lines {
                        extra += usize::from(line.needed > line.planned);
                        fewer += usize::from(line.needed < line.planned);
                        fractions += usize::from(!line.needed.fract().is_zero());
                    }
                }
                let lots = run.plans.iter().flat_map(|plan| &plan.plan.lots);
                splits += lots.filter(|lot| lot.split_index > 1).count();
            }
        }
    }
    // The plants must have every case that can give a part of a unit.
    println!("{planned_loss} units of planned loss, {scrapped} scrapped, {splits} splits");
    println!("{extra} times more parts, {fewer} times fewer, {fractions} parts of kilograms");
    println!("{delivered} lines");
    assert!(planned_loss > units(100) && scrapped > units(100) && splits > 100);
    assert!(extra > 20 && fewer > 20 && fractions > 50 && delivered > 100);
}

#[test]
fn delays_past_the_clock_do_not_stop_a_run() {
    let up_to = |high| Range::normal(Decimal::ONE, units(high));
    // About twice the days of the clock, and the limits of the settings.
    let days = i64::from(CLOCK_DAYS);
    let mut endless = 0;
    for (days, hours) in [(2 * days, 48 * days), (100_000, 100_000)] {
        let mut settings = all_events();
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
    let fixed = |value| Range::normal(value, value);
    let none = LateVariant {
        percent: Decimal::ZERO,
        days: fixed(one),
    };
    // Nothing is set, or every value is without an effect.
    let off = Events::default();
    let neutral = Events {
        setup_time_pct: Some(fixed(Decimal::ZERO)),
        run_time_pct: Some(fixed(Decimal::ZERO)),
        late_purchases: Some(none),
        late_transfers: Some(none),
        // These plants have no scrap allowance and a yield of 100 percent.
        part_use_pct: Some(fixed(Decimal::ZERO)),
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
        let (plant, mut options) = plant(seed);
        options.release_days = 0;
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
