//! Averages, hours and sales lines of small factories, calculated by hand.

#![expect(clippy::expect_used, reason = "a failed step stops the test")]

#[expect(dead_code, reason = "the tests of the ledger use the other helpers")]
mod ledger_support;

use ledger_support::{Catalog, Factory, HOUR, Work, chart_plan, d, key, span, station};
use mrp_core::{DemandRef, ExtKey, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::{LocalDay, SchedTime, TimeInterval};
use sim_core::basis::{CostBasis, Period};
use sim_core::calendar::{ClockDay, SimClock};
use sim_core::charts::{
    CenterValues, ChartInput, ChartPlan, Charts, DayValues, LineResult, StockValues,
};
use sim_core::fixture::{DAY_S, clock, date, sale, settings};
use sim_core::ids::{JobId, SupplyKey};
use sim_core::input::Case;
use sim_core::ledger::TrialResult;
use sim_core::result::{
    CaseTrials, SimulationResult, TrialValues, WorkCenterHours, validate, work_center_hours,
};
use sim_core::world::{OpenSale, OperationRun, OperationStatus, World};

/// A report accepts these values.
#[track_caller]
fn assert_valid(values: &TrialValues) {
    let result = SimulationResult {
        cases: vec![CaseTrials {
            case: Case::default(),
            policy: "base".into(),
            condition: "stored data".into(),
            outcome: Ok(vec![values.clone()]),
            item_changes: Vec::new(),
        }],
        item_costs: Vec::new(),
        charts: Charts::default(),
        warnings: Vec::new(),
    };
    assert_eq!(validate(&result).map_err(|e| e.to_string()), Ok(()));
}

#[test]
fn averages_cover_only_the_counted_days() {
    let mut c = Catalog::new();
    let p = c.plan.item("P");
    let source = c.plan.buy(&p, 1);
    c.price(&p, "10");
    let calendar = c.plan.calendar(127);
    let west = c.plan.site(&calendar);
    let there = c.plan.item_at("P", &west);
    let send = c.plan.transfer(&there, &c.site.clone(), 1);
    // Day 0 is the warm-up. Days 1 and 2 count.
    let (basis, clock) = c.basis(1, 2);
    let sales = [("1", 40), ("2", 20), ("3", 5), ("4", 100)].map(|(name, n)| sale(name, &p, n, 0));
    let plan = chart_plan(&basis, &clock, &sales);
    let stock = [(&p, "100")];
    let mut factory =
        Factory::with_charts(&basis, Some(&plan), &stock, Vec::new(), sales.into(), &[]);
    factory.at(12 * HOUR);
    // The highest value 1000 lies before the counted days.
    factory.ship(0);
    factory.at(DAY_S + 6 * HOUR);
    // 600 for 6 hours after the warm-up.
    factory.ship(1);
    factory.at(DAY_S + 12 * HOUR);
    // 400 for 6 hours. These goods come and leave in the same second.
    let goods = factory.buy(&p, &source, "100");
    factory.release(goods);
    factory.ship(3);
    factory.ship(2);
    let goods = factory.buy(&p, &source, "30");
    // 350 for 12 hours, and 300 in processing.
    factory.at(2 * DAY_S);
    factory.release(goods);
    // 650 for 12 hours.
    factory.at(2 * DAY_S + 12 * HOUR);
    let transfer = factory.send(&p, &there, &send, "24");
    // 410 until the end, and 240 in transit for 6 hours, then in processing.
    factory.at(2 * DAY_S + 18 * HOUR);
    factory.arrive(transfer);
    // An event at the end of the run changes no average.
    factory.at(3 * DAY_S);
    factory.release(SupplyKey::Transfer(transfer));
    let TrialResult { values, charts, .. } = factory.finish(&clock);
    let area = 600 * 6 + 400 * 6 + 350 * 12 + 650 * 12 + 410 * 12;
    assert_eq!(values.stock_value_avg, Decimal::from(area) / d("48"));
    // (600 * 6 + 400 * 6 + 350 * 12) / 24 and (650 * 12 + 410 * 12) / 24.
    let days = |read: fn(&DayValues) -> Decimal| charts.days.iter().map(read).collect::<Vec<_>>();
    assert_eq!(days(|day| day.stock_value), [d("425"), d("530")]);
    assert_eq!(days(|day| day.purchased_value), [d("425"), d("530")]);
    assert_eq!(days(|day| day.processing_value), [d("150"), d("60")]);
    assert_eq!(days(|day| day.transit_value), [d("0"), d("60")]);
    // One unit costs 10, and the other site gets its goods only at the end.
    let stock = |unit_hours: i64, empty_seconds| StockValues {
        unit_seconds: (unit_hours * HOUR).into(),
        empty_seconds,
    };
    assert_eq!(
        charts.item_stock,
        [
            stock(60 * 6 + 40 * 6 + 35 * 12, 0),
            stock(65 * 12 + 41 * 12, 0),
            stock(0, 86_400),
            stock(0, 86_400),
        ]
    );
    assert_eq!(values.stock_value_max, d("650"));
    assert_eq!(values.purchased_value_avg, values.stock_value_avg);
    assert_eq!(values.purchased_value_max, d("650"));
    assert_eq!(
        values.processing_value_avg,
        Decimal::from(300 * 12 + 240 * 6) / d("48")
    );
    assert_eq!(values.processing_value_max, d("300"));
    assert_eq!(values.transit_value_avg, d("30"));
    assert_eq!(values.transit_value_max, d("240"));
    assert_eq!(values.wip_value_max, Decimal::ZERO);
    assert_eq!(values.finished_value_max, Decimal::ZERO);
    assert_valid(&values);
}

#[test]
fn stock_groups_follow_the_preferred_source() {
    let mut c = Catalog::new();
    c.center("W", "0", "0", Vec::new());
    let calendar = c.plan.calendar(127);
    let west = c.plan.site(&calendar);
    let p = c.bought("P", "1");
    let [a, b, e, f] = ["A", "B", "E", "F"].map(|name| c.plan.item(name));
    let route = [("W", "0", "1")];
    // A is sold and also used in B. F is used only by the second source of B.
    c.made(&a, &[(&p, "10", "100")], &route, "1", "100", 1);
    c.made(&f, &[(&p, "100", "100")], &route, "1", "100", 1);
    c.made(&b, &[(&a, "100", "100")], &route, "1", "100", 1);
    c.made(&b, &[(&f, "1", "100")], &route, "1", "100", 2);
    // E can be made, but it is normally bought.
    c.made(&e, &[(&p, "1", "100")], &route, "1", "100", 2);
    c.plan.buy(&e, 1);
    c.price(&e, "10000");
    let site = c.site.clone();
    let mut there = |name: &str| {
        let node = c.plan.item_at(name, &west);
        c.plan.transfer(&node, &site, 1);
        node
    };
    let (p_west, a_west, b_west) = (there("P"), there("A"), there("B"));
    let (basis, clock) = c.basis(0, 1);
    let stock = [
        (&p, "1"),
        (&p_west, "2"),
        (&e, "1"),
        (&a, "1"),
        (&a_west, "2"),
        (&f, "3"),
        (&b, "1"),
        (&b_west, "2"),
    ];
    let factory = Factory::new(&basis, &stock, Vec::new(), Vec::new(), &[]);
    factory.check();
    let values = factory.finish(&clock).values;
    // 1 + 2 + 10000
    assert_eq!(values.purchased_value_avg, d("10003"));
    // A costs 10 and F costs 100.
    assert_eq!(values.assembly_value_avg, d("330"));
    // B costs 1000.
    assert_eq!(values.finished_value_avg, d("3000"));
    assert_eq!(values.stock_value_avg, d("13333"));
    assert_eq!(values.stock_value_max, d("13333"));
}

/// Two orders for 2 units of A, on day 1 and on day 5, from stock of 4 P.
struct TwoOrders {
    basis: CostBasis,
    clock: SimClock,
    p: PoolNodeKey,
    a: PoolNodeKey,
    source: ExtKey,
}

impl TwoOrders {
    fn new() -> Self {
        let mut c = Catalog::new();
        let open = (0..6).map(|day| span(day * DAY_S + 8 * HOUR, day * DAY_S + 16 * HOUR));
        c.center("W", "30", "50", open.collect());
        let p = c.bought("P", "4");
        let a = c.plan.item("A");
        // 1 P for 4, half a setup for 40 and an hour of run for 80 make 124.
        let source = c.made(&a, &[(&p, "1", "100")], &[("W", "1", "1")], "2", "100", 1);
        let (basis, clock) = c.basis(0, 6);
        Self {
            basis,
            clock,
            p,
            a,
            source,
        }
    }

    /// Makes one lot at 8 o'clock of each day, and ships both orders at midnight.
    fn run(&self, lots: &[(i64, u32)]) -> TrialValues {
        let sales = vec![sale("1", &self.a, 2, 1), sale("2", &self.a, 2, 5)];
        let mut factory = Factory::new(&self.basis, &[(&self.p, "4")], Vec::new(), sales, &["W"]);
        let mut lots = lots.iter().peekable();
        for (order, day) in [1, 5].into_iter().enumerate() {
            while let Some((start, size)) = lots.next_if(|(start, _)| *start < day) {
                factory.at(start * DAY_S + 8 * HOUR);
                let size_text = size.to_string();
                let work = Work {
                    item: &self.a,
                    source: &self.source,
                    started: &size_text,
                    parts: &[(&self.p, &size_text, &size_text)],
                    operations: &[("W", 3600, u64::from(*size) * 3600)],
                };
                factory.make(&work, &size_text);
            }
            factory.at(day * DAY_S);
            factory.ship(order);
        }
        factory.finish(&self.clock).values
    }
}

#[test]
fn row_33_a_pooled_lot_saves_a_setup_and_costs_stock() {
    let orders = TwoOrders::new();
    let hours = Decimal::from(6 * 24);

    let separate = orders.run(&[(0, 2), (4, 2)]);
    // 4 P for 8 hours, then 2 P until 8 o'clock of day 4.
    let parts = Decimal::from(16 * 8 + 8 * 96);
    // Each lot of 2 A waits from 11 o'clock until midnight.
    let goods = Decimal::from(2 * 248 * 13);
    assert_eq!((separate.setup_hours, separate.run_hours), (d("2"), d("4")));
    assert_eq!(separate.purchased_value_avg, parts / hours);
    assert_eq!(separate.finished_value_avg, goods / hours);
    assert_eq!(separate.stock_value_avg, d("51"));
    assert_eq!(separate.stock_value_max, d("256"));
    // Parts for 8 lie 3 hours at the station. The work joins only at its end.
    assert_eq!(separate.wip_value_avg, Decimal::from(2 * 8 * 3) / hours);
    assert_eq!(separate.wip_value_max, d("8"));
    assert_eq!(separate.cause_lot_size, Decimal::ZERO);

    let pooled = orders.run(&[(0, 4)]);
    let parts = Decimal::from(16 * 8);
    // 4 A from 13 o'clock until midnight, then 2 A for four days.
    let goods = Decimal::from(496 * 11 + 248 * 96);
    assert_eq!((pooled.setup_hours, pooled.run_hours), (d("1"), d("4")));
    assert_eq!(pooled.stock_value_avg, (parts + goods) / hours);
    assert_eq!(pooled.stock_value_max, d("496"));
    // One setup less than two standard lots have.
    assert_eq!(pooled.cause_lot_size, d("-80"));
    assert_eq!(
        pooled.job_cost_at_standard,
        separate.job_cost_at_standard - d("80")
    );

    assert!(pooled.setup_hours < separate.setup_hours);
    assert!(pooled.stock_value_avg > separate.stock_value_avg);
    for values in [separate, pooled] {
        assert_eq!((values.lines_due, values.lines_on_time), (2, 2));
        assert_eq!(values.work_centers[0].open_hours, d("48"));
        assert_valid(&values);
    }
}

/// Sets the seconds that a running operation needs at the planned speed.
fn plan_run(world: &mut World, job: JobId, operation: usize, standard_run_s: u64) {
    let status = &world.jobs()[&job].operations[operation].status;
    let OperationStatus::Running(run) = status else {
        unreachable!("operation {operation} runs")
    };
    let run = OperationRun {
        standard_run_s,
        ..run.clone()
    };
    world.change_run(job, operation, run);
}

#[test]
fn hours_and_load_stop_at_both_ends() {
    let mut c = Catalog::new();
    let shifts = |from: i64, to: i64| -> Vec<TimeInterval> {
        (0..4)
            .map(|day| span(day * DAY_S + from * HOUR, day * DAY_S + to * HOUR))
            .collect()
    };
    c.center("Cut", "30", "50", shifts(8, 16));
    c.center("Weld", "30", "50", shifts(0, 24));
    c.center("Idle", "30", "50", Vec::new());
    // A second station for cutting. It also works for welding.
    let mut second = c.stations[0].clone();
    second.station = station("Cut 2");
    c.stations.push(second.clone());
    second.work_center_id = key("Weld");
    c.stations.push(second);
    let p = c.bought("P", "4");
    let a = c.plan.item("A");
    let route = [("Cut", "1", "1"), ("Weld", "1", "1")];
    let source = c.made(&a, &[(&p, "1", "100")], &route, "1", "100", 1);
    // Days 1 and 2 count.
    let (basis, clock) = c.basis(1, 2);
    let stations = ["Cut", "Cut 2", "Weld", "Idle"];
    let mut plan = chart_plan(&basis, &clock, &[]);
    let stock = [(&p, "9")];
    let mut factory = Factory::with_charts(
        &basis,
        Some(&plan),
        &stock,
        Vec::new(),
        Vec::new(),
        &stations,
    );
    let work = |setup: u64, run: u64| [("Cut", setup, run), ("Weld", 0, 48 * 3600)];
    // Setup from 21 to 25 o'clock and run until 30 o'clock.
    factory.at(21 * HOUR);
    let first = work(4 * 3600, 5 * 3600);
    let job = Work {
        item: &a,
        source: &source,
        started: "1",
        parts: &[(&p, "1", "1")],
        operations: &first,
    };
    let id = factory.open_job(&job, "1");
    let end = factory.start(id, 0, first[0]);
    // At the planned speed, the first operation needs 10 hours and the second one 24.
    plan_run(&mut factory.world, id, 0, 10 * 3600);
    factory.at(end);
    factory.end(id, 0);
    // The second operation still runs at the end.
    factory.at(DAY_S + 12 * HOUR);
    factory.start(id, 1, first[1]);
    plan_run(&mut factory.world, id, 1, 24 * 3600);
    // The repair ends after the run.
    factory.at(2 * DAY_S + 22 * HOUR);
    let until = SchedTime(3 * DAY_S + HOUR);
    factory
        .ledger
        .stop_station(&mut factory.world, &station("Cut 2"), until);
    let down = factory.world.stations()[&station("Cut 2")].down_until;
    assert_eq!(down, Some(until));
    let TrialResult { values, charts, .. } = factory.finish(&clock);
    let day = |setup: u64, run: u64, standard: i64, stop: u64, once: u64| CenterValues {
        setup_seconds: setup * 3600,
        run_seconds: run * 3600,
        standard_seconds: (standard * HOUR).into(),
        stop_seconds: stop * 3600,
        stop_once_seconds: once * 3600,
    };
    // Cut, Idle and Weld, two days each. The second operation has 12 hours of its 48 on the
    // first day and 24 on the second one, so these days have 6 and 12 of its 24 planned hours.
    let expected = [
        day(1, 5, 10, 0, 0),
        day(0, 0, 0, 2, 2),
        day(0, 0, 0, 0, 0),
        day(0, 0, 0, 0, 0),
        day(0, 12, 6, 0, 0),
        day(0, 24, 12, 2, 0),
    ];
    assert_eq!(charts.centers, expected);
    let rows = plan.take_rows(&basis).remove(0).centers;
    let open: Vec<_> = rows.iter().map(|row| &*row.open_seconds).collect();
    assert_eq!(open, [[16 * 3600; 2], [0; 2], [32 * 3600; 2]]);
    assert!(rows.iter().all(|row| row.first_day == date(1)));
    assert_eq!((values.setup_hours, values.run_hours), (d("1"), d("41")));
    // Both work centers of the station lose the time, but it stops only once.
    assert_eq!(values.stop_hours, d("2"));
    // The station is closed during the repair.
    let expected = [
        work_center_hours(key("Cut"), d("1"), d("5"), d("2"), d("32")),
        work_center_hours(key("Idle"), d("0"), d("0"), d("0"), d("0")),
        work_center_hours(key("Weld"), d("0"), d("36"), d("2"), d("64")),
    ]
    .map(|hours| WorkCenterHours {
        stop_open_hours: Some(Decimal::ZERO),
        ..hours
    });
    assert_eq!(values.work_centers, expected);
    assert_eq!(values.work_centers[0].load_pct, Some(d("18.75")));
    assert_eq!(values.work_centers[1].load_pct, None);
    // Parts for 4 since the warm-up, and 9 hours of cutting from 30 o'clock.
    assert_eq!(
        values.wip_value_avg,
        Decimal::from(4 * 48 + 720 * 42) / d("48")
    );
    assert_eq!(values.wip_value_max, d("724"));
    assert_valid(&values);
}

#[test]
fn a_repair_before_the_counted_days_counts_only_its_rest() {
    let mut c = Catalog::new();
    c.center("W", "30", "50", Vec::new());
    let (basis, clock) = c.basis(1, 1);
    let mut factory = Factory::new(&basis, &[], Vec::new(), Vec::new(), &["W"]);
    for (start, end) in [(1, 5), (22, 27)] {
        factory.at(start * HOUR);
        let until = SchedTime(end * HOUR);
        factory
            .ledger
            .stop_station(&mut factory.world, &station("W"), until);
        factory.at(end * HOUR);
        factory.world.set_down(&station("W"), None);
    }
    let values = factory.finish(&clock).values;
    assert_eq!(values.stop_hours, d("3"));
    assert_eq!(values.work_centers[0].stop_hours, d("3"));
    // The station is never open.
    assert_eq!(values.stop_open_hours, Some(Decimal::ZERO));
}

// Test 1 of the analysis of late sales.
#[test]
fn a_stop_over_a_weekend_counts_only_its_open_hours() {
    let mut c = Catalog::new();
    // Days 5 and 6 are the weekend. The other days are open from 6 to 22 o'clock.
    let open = (0..8).filter(|day| ![5, 6].contains(day));
    let open = open.map(|day| span(day * DAY_S + 6 * HOUR, day * DAY_S + 22 * HOUR));
    c.center("W", "30", "50", open.collect());
    // A second work center uses the same station.
    let mut other = c.stations[0].clone();
    other.work_center_id = key("X");
    c.center("X", "30", "50", Vec::new());
    c.stations.push(other);
    let (basis, clock) = c.basis(1, 7);
    let mut factory = Factory::new(&basis, &[], Vec::new(), Vec::new(), &["W"]);
    // From 20 o'clock on Friday, day 4, to 8 o'clock on Monday, day 7.
    let (start, end) = (4 * DAY_S + 20 * HOUR, 7 * DAY_S + 8 * HOUR);
    factory.at(start);
    let until = SchedTime(end);
    factory
        .ledger
        .stop_station(&mut factory.world, &station("W"), until);
    factory.at(end);
    factory.world.set_down(&station("W"), None);
    let values = factory.finish(&clock).values;
    assert_eq!(values.stop_hours, d("60"));
    assert_eq!(values.stop_open_hours, Some(d("4")));
    for center in &values.work_centers {
        assert_eq!(center.stop_open_hours, Some(d("4")));
        assert_eq!(center.open_hours, d("80"));
    }
}

/// A release of a line, or the line itself. The time of the shipment is a day with a fraction.
fn row(name: &str, line: &str, item: &PoolNodeKey, need_day: u32) -> OpenSale {
    let mut row = sale(name, item, 1, need_day);
    row.line = key(line);
    if name != line {
        row.demand = DemandRef::SalesOrderLineRelease(key(name));
    }
    row
}

#[test]
fn a_line_is_on_time_when_every_counted_release_is() {
    let mut c = Catalog::new();
    let p = c.bought("P", "1");
    // Days 2 to 6 count. The run ends at midnight before day 7.
    let (basis, clock) = c.basis(2, 5);
    let midnight = |day: i64| Some(day * DAY_S);
    let noon = |day: i64| Some(day * DAY_S + 12 * HOUR);
    let rows = [
        ("on the day", "01", 2, midnight(2)),
        ("at the last second", "02", 3, midnight(4)),
        ("one second too late", "03", 3, Some(4 * DAY_S + 1)),
        ("four days late", "04", 2, noon(6)),
        ("open for three days", "05", 3, None),
        ("open since today", "06", 6, None),
        ("due in the warm-up", "07", 1, noon(5)),
        ("releases, first", "08", 2, noon(2)),
        ("releases, two days late", "08", 3, noon(5)),
        ("releases, late", "09", 2, noon(4)),
        ("releases, open for a day", "09", 5, None),
        ("releases, late in the warm-up", "10", 1, noon(3)),
        ("releases, on time later", "10", 4, noon(4)),
        ("releases, on time", "11", 4, noon(4)),
        ("releases, due after the run", "11", 8, None),
        ("due after the run", "12", 7, None),
        ("at the end of the run", "13", 6, midnight(7)),
    ];
    let mut sales = Vec::new();
    let mut shipments = Vec::new();
    // Rows sort by name, so the number is the place in the world.
    for (number, (_, line, need_day, shipped_at)) in rows.into_iter().enumerate() {
        sales.push(row(&format!("{number:02}"), line, &p, need_day));
        shipments.extend(shipped_at.map(|at| (at, number)));
    }
    shipments.sort_unstable();
    let mut plan = chart_plan(&basis, &clock, &sales);
    let stock = [(&p, "99")];
    let mut factory = Factory::with_charts(&basis, Some(&plan), &stock, Vec::new(), sales, &[]);
    for (at, number) in shipments {
        factory.at(at);
        factory.ship(number);
    }
    let TrialResult { values, charts, .. } = factory.finish(&clock);
    // The last number is lines_not_shipped.
    let open: Vec<_> = charts.days.iter().map(|day| day.open_late_lines).collect();
    assert_eq!(open, [2, 5, 3, 3, 3]);
    let shipped = |days_late| LineResult::Shipped { days_late };
    let open = |open_days| LineResult::NotShipped { open_days };
    // The lines 01 to 13 without 07 and 12, which are not due in the counted days.
    let expected = [
        shipped(0),
        shipped(0),
        shipped(1),
        shipped(4),
        open(3),
        open(0),
        shipped(2),
        open(1),
        shipped(0),
        shipped(0),
        shipped(0),
    ];
    assert_eq!(charts.lines, expected);
    let rows = plan.take_rows(&basis).remove(0).lines;
    let row = |line: &str| {
        let row = rows.iter().find(|row| row.sales_order_line_id == key(line));
        row.map(|row| (row.need_date, row.quantity))
    };
    // Only the counted releases of a line give its first need date and its units.
    assert_eq!(row("08"), Some((date(2), d("2"))));
    assert_eq!(row("10"), Some((date(4), d("1"))));
    assert_eq!(row("12"), None);
    assert_eq!(values.lines_due, 11);
    assert_eq!(values.lines_on_time, 5);
    assert_eq!((values.lines_late, values.max_days_late), (3, Some(4)));
    assert_eq!(
        values.average_days_late,
        Some(Decimal::from(1 + 4 + 2) / d("3"))
    );
    assert_eq!(values.lines_not_shipped, 3);
    assert_eq!(
        values.average_age_not_shipped,
        Some(Decimal::from(3 + 1) / d("3"))
    );
    assert_valid(&values);
}

#[test]
fn a_period_needs_a_counted_day_inside_the_clock() {
    let mut run = settings(3, &["base"]);
    run.warm_up_days = 2;
    let period = Period::new(&clock(6, &[]), &run);
    let bounds = period.map(|p| (p.counted_from().0, p.end_at().0)).ok();
    assert_eq!(bounds, Some((2 * DAY_S, 5 * DAY_S)));
    assert_eq!(run.end_date(), Some(date(5)));
    // The clock ends before the first date after the run.
    let error = Period::new(&clock(5, &[]), &run).err();
    assert!(error.is_some_and(|e| e.is_outside_clock()));
    run.days = 0;
    let error = Period::new(&clock(6, &[]), &run).err();
    assert!(error.is_some_and(|e| e.is_invalid_clock()));
}

/// Builds a clock from the first midnight and the length of each day in hours.
fn uneven_clock(days: &[(i64, i64)]) -> SimClock {
    let mut start = 0;
    let days = days.iter().map(|(earlier, hours)| {
        let start_at = SchedTime(start);
        start += hours * HOUR;
        ClockDay {
            first_midnight_at: SchedTime(start_at.0 - earlier * HOUR),
            local: LocalDay {
                start_at,
                end_at: SchedTime(start),
                clock_change_at: None,
            },
        }
    });
    SimClock::new(date(0), days.collect(), Default::default()).expect("consecutive days")
}

#[test]
fn days_and_weeks_have_their_real_length() {
    let mut c = Catalog::new();
    let p = c.bought("P", "10");
    let calendar = c.plan.calendar(127);
    let west = c.plan.site(&calendar);
    let there = c.plan.item_at("P", &west);
    c.plan.transfer(&there, &c.site.clone(), 1);
    // Monday to Thursday are the warm-up. The clock moves on Saturday.
    let mut days = [(0, 24); 9];
    days[5] = (0, 23);
    let clock = uneven_clock(&days);
    let basis = c.basis_with(&clock, 4, 4);
    let sales = vec![sale("1", &p, 40, 5)];
    let mut plan = chart_plan(&basis, &clock, &sales);
    let stock = [(&p, "100"), (&there, "2")];
    let mut factory = Factory::with_charts(&basis, Some(&plan), &stock, Vec::new(), sales, &[]);
    factory.at(5 * DAY_S + 11 * HOUR + HOUR / 2);
    factory.ship(0);
    let TrialResult { values, charts, .. } = factory.finish(&clock);
    let rows = plan.take_rows(&basis).remove(0);
    let hours: Vec<_> = rows.days.iter().map(|row| row.seconds / 3600).collect();
    assert_eq!(hours, [24, 23, 24, 24]);
    let stock: Vec<_> = charts.days.iter().map(|day| day.stock_value).collect();
    // 100 units until the middle of Saturday, then 60, and always 2 at the other site.
    assert_eq!(stock, [d("1020"), d("820"), d("620"), d("620")]);
    assert_eq!(
        values.stock_value_avg,
        Decimal::from(1020 * 24 + 820 * 23 + 620 * 48) / d("95")
    );
    // (100 * 24 + 80 * 23 + 60 * 24) / 71 = 80 in the week of the warm-up. The last day is a
    // Monday.
    assert_eq!(rows.item_stock.len(), 2);
    for (row, values) in rows.item_stock.iter().zip(charts.item_stock.chunks(4)) {
        let average = |days: std::ops::Range<usize>| {
            let area: Decimal = values[days.clone()]
                .iter()
                .map(|day| day.unit_seconds)
                .sum();
            area / Decimal::from(row.seconds[days].iter().sum::<u32>())
        };
        let expected = if row.site_location_id.0 == "site" {
            ["100", "80", "60", "60", "80"]
        } else {
            ["2"; 5]
        };
        let found = [0..1, 1..2, 2..3, 3..4, 0..3].map(average);
        assert_eq!(found, expected.map(d), "{row:?}");
        assert_eq!((row.first_day, row.standard_cost), (date(4), d("10")));
        let hours: Vec<_> = row.seconds.iter().map(|seconds| seconds / 3600).collect();
        assert_eq!(hours, [24, 23, 24, 24]);
    }
}

#[test]
fn a_run_starts_at_time_zero_when_its_first_date_has_two_midnights() {
    let mut run = settings(2, &["base"]);
    run.warm_up_days = 0;
    let clock = uneven_clock(&[(1, 24), (0, 24), (0, 24)]);
    let period = Period::new(&clock, &run);
    assert_eq!(period.map(|p| p.counted_from().0).ok(), Some(0));
}

/// Hours of each day without a unit.
fn empty_hours(charts: &sim_core::charts::TrialCharts) -> Vec<u32> {
    let days = charts.item_stock.iter();
    days.map(|day| day.empty_seconds / 3_600).collect()
}

#[test]
fn an_item_without_units_is_empty_until_its_next_receipt() {
    let mut c = Catalog::new();
    let p = c.plan.item("P");
    let buy = c.plan.buy(&p, 1);
    c.price(&p, "10");
    // Monday to Thursday are the warm-up. Friday to Wednesday count.
    let (basis, clock) = c.basis(4, 6);
    let sales = vec![sale("1", &p, 4, 1), sale("2", &p, 6, 5)];
    let plan = chart_plan(&basis, &clock, &sales);
    let stock = [(&p, "4")];
    let mut factory = Factory::with_charts(&basis, Some(&plan), &stock, Vec::new(), sales, &[]);
    // The empty time of the warm-up does not count.
    factory.at(DAY_S);
    factory.ship(0);
    factory.at(5 * DAY_S);
    let received = factory.buy(&p, &buy, "6");
    // Goods in processing are not usable yet.
    factory.at(5 * DAY_S + 2 * HOUR);
    factory.release(received);
    factory.at(6 * DAY_S);
    factory.ship(1);
    // From Sunday to 05:00 on Tuesday.
    factory.at(8 * DAY_S + 5 * HOUR);
    let received = factory.buy(&p, &buy, "0.5");
    factory.release(received);
    let charts = factory.finish(&clock).charts;
    assert_eq!(empty_hours(&charts), [24, 2, 24, 24, 5, 0]);
}

#[test]
fn many_sites_have_no_values_but_the_days_stay() {
    let mut c = Catalog::new();
    c.bought("P", "10");
    let calendar = c.plan.calendar(127);
    let west = c.plan.site(&calendar);
    let there = c.plan.item_at("P", &west);
    c.plan.transfer(&there, &c.site.clone(), 1);
    let (basis, clock) = c.basis(0, 7);
    let rows = |policies: usize| {
        let mut plan = ChartPlan::new(&ChartInput {
            clock: &clock,
            basis: &basis,
            trials: 1_000,
            cases: (0..policies)
                .map(|policy| {
                    let case = Case {
                        policy,
                        condition: 0,
                    };
                    (case, &[][..])
                })
                .collect(),
            owners: &Default::default(),
        })
        .expect("a plan of the charts");
        let warnings = plan.warnings().to_vec();
        let first = plan.take_rows(&basis).remove(0);
        (first.days.len(), first.site_days.len(), warnings)
    };
    assert_eq!(rows(21), (7, 14, Vec::new()));
    let warning = "The charts have no values by site, because they need 308000 values for all \
                   trials and the limit is 300000.";
    assert_eq!(rows(22), (7, 0, vec![warning.to_owned()]));
}

#[test]
fn a_line_has_the_cost_of_its_item_at_its_site() {
    let mut c = Catalog::new();
    let p = c.bought("P", "10");
    let (basis, clock) = c.basis(0, 3);
    let unknown = PoolNodeKey {
        item_id: key("Q"),
        ..p.clone()
    };
    let sales = [
        sale("1", &p, 4, 0),
        sale("2", &unknown, 4, 0),
        // This line is not due in the counted days.
        sale("3", &unknown, 4, 3),
    ];
    let mut plan = chart_plan(&basis, &clock, &sales);
    assert_eq!(plan.lines_without_cost(), [&key("2")].into());
    let lines = plan.take_rows(&basis).remove(0).lines;
    let costs: Vec<_> = lines.iter().map(|line| line.standard_cost).collect();
    assert_eq!(costs, [Some(d("10")), None]);
}
