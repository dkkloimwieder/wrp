//! Values for charts agree with the values of the report.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::random_plant::{DAYS, all_events, all_variants, plant};
use common::{HOUR, Plant, units};
use mrp_core::ExtKey;
use rust_decimal::Decimal;
use sched_core::SchedTime;
use sim_core::calendar::SimClock;
use sim_core::charts::{
    CenterRow, Charts, DayRow, LineResult, LineRow, MAX_DAILY_VALUES, SiteDayRow, StockRow,
};
use sim_core::engine::RandomEvents;
use sim_core::fixture::{date, sale, settings};
use sim_core::input::{Case, CaseStart, StartData};
use sim_core::ledger::Ledger;
use sim_core::matrix::matrix;
use sim_core::planner::NoWatch;
use sim_core::random::Trial;
use sim_core::result::{
    SimulationResult, TrialValues, WorkCenterHours, round_stored, validate, work_center_hours,
};
use sim_core::runner::{NoRunWatch, run};
use sim_core::settings::{Condition, FaultCode};
use sim_core::world::{OpenSale, Opening, Sale};

const WARM_UP: u32 = 2;

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// Two policies and four trials with all events.
fn start(plant: &Plant) -> StartData {
    with_conditions(plant, &["today"])
}

fn with_conditions(plant: &Plant, names: &[&str]) -> StartData {
    let mut settings = settings(DAYS - WARM_UP, &["daily", "every third day"]);
    settings.warm_up_days = WARM_UP;
    settings.trials = 4;
    settings.seed = 3;
    settings.threads = Some(4);
    settings.event_variants = all_variants();
    settings.conditions = names.iter().map(|name| Condition::new(*name)).collect();
    settings.conditions = matrix(&settings.conditions, &settings.event_variants);
    settings.policies[1].replan_days = 3;
    let basis = plant.costs(&settings);
    plant.start(settings, basis)
}

fn checked(data: &StartData) -> SimulationResult {
    let result = run(data, &NoRunWatch).unwrap();
    validate(&result).unwrap();
    result
}

fn sum(values: impl Iterator<Item = Decimal>) -> Decimal {
    values.sum()
}

#[track_caller]
fn assert_close(one: Decimal, other: Decimal, limit: Decimal, name: &str) {
    assert!((one - other).abs() <= limit, "{name}: {one} and {other}");
}

fn check_days(days: &[&DayRow], trial: usize, values: &TrialValues) {
    type Column = (
        &'static str,
        fn(&DayRow) -> &[Decimal],
        fn(&TrialValues) -> (Decimal, Decimal),
    );
    let columns: [Column; 7] = [
        (
            "purchased",
            |d| &d.purchased_value,
            |v| (v.purchased_value_avg, v.purchased_value_max),
        ),
        (
            "assembly",
            |d| &d.assembly_value,
            |v| (v.assembly_value_avg, v.assembly_value_max),
        ),
        (
            "finished",
            |d| &d.finished_value,
            |v| (v.finished_value_avg, v.finished_value_max),
        ),
        (
            "stock",
            |d| &d.stock_value,
            |v| (v.stock_value_avg, v.stock_value_max),
        ),
        (
            "wip",
            |d| &d.wip_value,
            |v| (v.wip_value_avg, v.wip_value_max),
        ),
        (
            "transit",
            |d| &d.transit_value,
            |v| (v.transit_value_avg, v.transit_value_max),
        ),
        (
            "processing",
            |d| &d.processing_value,
            |v| (v.processing_value_avg, v.processing_value_max),
        ),
    ];
    let seconds = sum(days.iter().map(|day| day.seconds.into()));
    let limit = decimal("0.000001");
    for (name, read, total) in columns {
        let area = sum(days
            .iter()
            .map(|day| read(day)[trial] * Decimal::from(day.seconds)));
        let (average, highest) = total(values);
        assert_close(area / seconds, average, limit, name);
        assert!(
            days.iter()
                .all(|day| read(day)[trial] <= round_stored(highest))
        );
    }
    for day in days {
        let groups =
            day.purchased_value[trial] + day.assembly_value[trial] + day.finished_value[trial];
        assert_close(groups, day.stock_value[trial], limit + limit, "groups");
    }
    // A line that is open at the end of the last counted day can ship in the extra days.
    let last = days.last().unwrap().open_late_lines[trial];
    if values.extra_days == Some(0) {
        assert_eq!(last, values.lines_not_shipped);
    } else {
        assert!(last >= values.lines_not_shipped);
    }
}

/// The sites explain the stock of each day and the costs of the completed jobs.
fn check_sites(sites: &[&SiteDayRow], days: &[&DayRow], trial: usize, values: &TrialValues) {
    let half = decimal("0.0000005");
    for day in days {
        let sites: Vec<_> = sites.iter().filter(|row| row.day == day.day).collect();
        assert!(sites.iter().all(|row| row.seconds == day.seconds));
        let stock = sum(sites.iter().map(|row| row.stock_value[trial]));
        let limit = half * Decimal::from(sites.len() + 1);
        assert_close(stock, day.stock_value[trial], limit, "stock of the sites");
    }
    let total = |read: fn(&SiteDayRow) -> &[Decimal]| sum(sites.iter().map(|row| read(row)[trial]));
    let limit = half * Decimal::from(sites.len() + 1);
    for (name, sites, trial) in [
        (
            "output",
            total(|row| &row.output_standard_cost),
            values.output_standard_cost,
        ),
        (
            "cost",
            total(|row| &row.job_cost_at_standard),
            values.job_cost_at_standard,
        ),
        ("scrap", total(|row| &row.cause_scrap), values.cause_scrap),
    ] {
        assert_close(sites, trial, limit, name);
    }
}

fn check_lines(lines: &[&LineRow], trial: usize, values: &TrialValues) {
    let (mut on_time, mut late, mut open) = (0, Vec::new(), Vec::new());
    for line in lines {
        match line.results[trial] {
            LineResult::Shipped { days_late: 0 } => on_time += 1,
            LineResult::Shipped { days_late } => late.push(u32::from(days_late)),
            LineResult::NotShipped { open_days } => open.push(u32::from(open_days)),
        }
    }
    let count = |days: &[u32]| u32::try_from(days.len()).unwrap();
    let average = |days: &[u32]| {
        let sum = Decimal::from(days.iter().sum::<u32>());
        sum.checked_div(days.len().into())
    };
    assert_eq!(count(&late) + count(&open) + on_time, values.lines_due);
    assert_eq!(on_time, values.lines_on_time);
    assert_eq!(count(&late), values.lines_late);
    assert_eq!(count(&open), values.lines_not_shipped);
    assert_eq!(average(&late), values.average_days_late);
    assert_eq!(late.iter().max().copied(), values.max_days_late);
    assert_eq!(average(&open), values.average_age_not_shipped);
}

/// The items at a site explain its stock on each day.
fn check_items(items: &[&StockRow], sites: &[&SiteDayRow], trials: usize, trial: usize) {
    let mut days = BTreeMap::<_, (u32, Decimal)>::new();
    for row in items {
        assert_eq!(row.unit_seconds.len(), row.seconds.len() * trials);
        let dates = row.first_day.iter_days().zip(&row.seconds).enumerate();
        for (index, (date, seconds)) in dates {
            let place = index * trials + trial;
            let (units, empty) = (row.unit_seconds[place], row.empty_seconds[place]);
            assert!(empty <= *seconds);
            assert_eq!(units.is_zero(), empty == *seconds);
            let day = (&row.site_location_id, date);
            let day = days.entry(day).or_insert((*seconds, Decimal::ZERO));
            assert_eq!(day.0, *seconds);
            day.1 += units * row.standard_cost;
        }
    }
    assert_eq!(days.len(), sites.len());
    for site in sites {
        let (seconds, area) = days[&(&site.site_location_id, site.day)];
        assert_eq!(seconds, site.seconds);
        // Both sides have the same units. But the ledger rounds each change of a stock value
        // to ten places, and the value of the site is rounded to six places.
        let limit = decimal("0.00000051");
        let value = area / Decimal::from(seconds);
        assert_close(value, site.stock_value[trial], limit, "stock of the items");
    }
}

/// The days of the work centers add up to the hours and the load of the report.
fn check_centers(centers: &[&CenterRow], trials: usize, trial: usize, values: &TrialValues) {
    assert_eq!(centers.len(), values.work_centers.len());
    let hours = |seconds: u64| Decimal::from(seconds) / Decimal::from(3_600);
    let of_trial = |list: &[u64]| hours(list.iter().skip(trial).step_by(trials).sum());
    let mut stops = Decimal::ZERO;
    for (row, stored) in centers.iter().zip(&values.work_centers) {
        let sums = work_center_hours(
            row.work_center_id.clone(),
            of_trial(&row.setup_seconds),
            of_trial(&row.run_seconds),
            of_trial(&row.stop_seconds),
            hours(row.open_seconds.iter().sum()),
        );
        let stop_open = stored.stop_open_hours.unwrap();
        let sums = WorkCenterHours {
            stop_open_hours: Some(stop_open),
            ..sums
        };
        assert_eq!(sums, *stored);
        let used = stored.setup_hours + stored.run_hours + stop_open;
        assert!(used <= stored.open_hours + decimal("0.000002"));
        assert!(stop_open <= stored.stop_hours);
        stops += of_trial(&row.stop_once_seconds);
        for (standard, run) in row.standard_seconds.iter().zip(&row.run_seconds) {
            assert_eq!(standard.is_zero(), *run == 0);
        }
    }
    let run: Decimal = centers.iter().map(|row| of_trial(&row.run_seconds)).sum();
    let limit = decimal("0.0000000001");
    assert_close(run, values.run_hours, limit, "run hours");
    // A station of two work centers stops only once.
    assert_close(stops, values.stop_hours, limit, "stop hours");
}

fn check(result: &SimulationResult) {
    let Charts {
        days,
        site_days,
        lines,
        item_stock,
        centers,
        late_reasons,
        item_checks: _,
        center_weeks: _,
        late_lines,
        vendors,
    } = &result.charts;
    for row in &result.cases {
        let case = row.case.numbers();
        let of_case = |policy, condition| (policy, condition) == case;
        let days = days
            .iter()
            .filter(|r| of_case(r.policy_number, r.condition_number));
        let days: Vec<_> = days.collect();
        let lines = lines
            .iter()
            .filter(|r| of_case(r.policy_number, r.condition_number));
        let lines: Vec<_> = lines.collect();
        let items = item_stock
            .iter()
            .filter(|r| of_case(r.policy_number, r.condition_number));
        let items: Vec<_> = items.collect();
        let sites = site_days
            .iter()
            .filter(|r| of_case(r.policy_number, r.condition_number));
        let sites: Vec<_> = sites.collect();
        let centers = centers
            .iter()
            .filter(|r| of_case(r.policy_number, r.condition_number));
        let centers: Vec<_> = centers.collect();
        let days_of = |result: &LineResult| match result {
            LineResult::Shipped { days_late: days }
            | LineResult::NotShipped { open_days: days } => *days,
        };
        let late = late_reasons
            .iter()
            .filter(|r| of_case(r.policy_number, r.condition_number));
        let all = lines.iter().flat_map(|line| &line.results);
        let all = all.map(|result| Decimal::from(days_of(result)));
        assert_eq!(sum(late.map(|r| r.late_days)), sum(all));
        // The worst trial of a line has its most late days.
        for line in &lines {
            let worst = line.results.iter().map(days_of).max().unwrap();
            let row = late_lines.iter().find(|r| {
                of_case(r.policy_number, r.condition_number)
                    && r.line.line == line.sales_order_line_id
            });
            assert_eq!(row.map_or(0, |row| row.line.late_days), worst.into());
            if let Some(row) = row {
                let trial = usize::try_from(row.trial).unwrap() - 1;
                assert_eq!(days_of(&line.results[trial]), worst);
                let steps = row.line.steps.iter();
                let mut steps = steps.filter(|step| step.operation.is_some());
                assert!(steps.all(|step| step.work_center_id.is_some()));
            }
        }
        let vendors = vendors
            .iter()
            .filter(|r| of_case(r.policy_number, r.condition_number));
        for (trial, values) in row.trials().iter().enumerate() {
            // Only stock that another site bought belongs to no vendor.
            let stock = sum(vendors.clone().map(|row| row.stock_value[trial]));
            assert!(stock <= values.purchased_value_avg + decimal("0.00001"));
            for row in vendors.clone() {
                assert!(row.on_time[trial] <= row.deliveries[trial]);
                assert!(row.price_difference[trial] <= row.purchase_value[trial]);
            }
            check_centers(&centers, row.trials().len(), trial, values);
            check_days(&days, trial, values);
            check_sites(&sites, &days, trial, values);
            check_lines(&lines, trial, values);
            check_items(&items, &sites, row.trials().len(), trial);
        }
    }
}

#[test]
fn days_lines_and_items_agree_with_the_report() {
    let (mut late, mut open, mut stock) = (0, 0, Decimal::ZERO);
    let (mut setup, mut stops, mut slower, mut faster) = (Decimal::ZERO, Decimal::ZERO, 0, 0);
    let mut scrap = Decimal::ZERO;
    let (mut output, mut shipped, mut most_sites) = (Decimal::ZERO, Decimal::ZERO, 0);
    for seed in 0..12 {
        let mut plant = plant(seed).0;
        // A yield of 100 cannot give a scrap value.
        for source in &mut plant.catalog.sources {
            if let Some(id) = &source.bom_revision_id {
                source.operation_yields = vec![units(95); plant.routes.operations[id]];
            }
        }
        let data = start(&plant);
        assert_eq!(data.chart_plan().unwrap().warnings(), [] as [String; 0]);
        let result = checked(&data);
        assert_eq!(result.charts.days.len(), 20);
        check(&result);
        let sites = &result.charts.site_days;
        most_sites = most_sites.max(sites.len() / 20);
        shipped += sum(sites.iter().flat_map(|row| &row.shipped_value).copied());
        for trial in result.cases.iter().flat_map(|case| case.trials()) {
            late += trial.lines_late;
            open += trial.lines_not_shipped;
            stock += trial.stock_value_avg;
            output += trial.output_standard_cost;
            setup += trial.setup_hours;
            stops += trial.stop_hours;
            scrap += trial.scrapped_value.unwrap();
        }
        for row in &result.charts.centers {
            for (standard, run) in row.standard_seconds.iter().zip(&row.run_seconds) {
                slower += u32::from(*standard < Decimal::from(*run));
                faster += u32::from(*standard > Decimal::from(*run));
            }
        }
    }
    assert!(most_sites > 1 && output > units(1_000) && shipped > units(1_000));
    assert!(late > 20 && open > 20 && stock > units(1_000));
    assert!(setup > units(100) && stops > units(100) && scrap > units(100));
    assert!(slower > 100 && faster > 100, "{slower} {faster}");
}

#[test]
fn without_random_run_times_the_work_has_the_planned_speed() {
    let mut runs = 0;
    for seed in 0..6 {
        let plant = plant(seed).0;
        let mut data = start(&plant);
        let settings = &mut data.settings;
        // Stops, setup times, scrap and missing parts stay.
        settings.event_variants.run_time_pct.clear();
        settings.conditions = matrix(&[Condition::new("today")], &settings.event_variants);
        let data = plant.start(settings.clone(), plant.costs(settings));
        let result = checked(&data);
        check(&result);
        for row in &result.charts.centers {
            let run = row.run_seconds.iter().copied().map(Decimal::from);
            assert_eq!(row.standard_seconds, run.collect::<Vec<_>>());
            runs += row.run_seconds.iter().filter(|run| **run > 0).count();
        }
    }
    assert!(runs > 100, "{runs}");
}

#[test]
fn the_shipped_value_of_a_day_has_the_shipments_with_its_date() {
    let (mut before, mut at_midnight) = (0, 0);
    for seed in 0..12 {
        let (plant, mut options) = plant(seed);
        let events = RandomEvents::new(Trial { seed, number: 1 }, &all_events()).unwrap();
        options.events = Some(&events);
        let data = start(&plant);
        let mut plan = data.chart_plan().unwrap();
        let rows = plan.take_rows(&data.basis).remove(0);
        let mut ledger = Ledger::recording(&data.basis, &plant.world(), &plan).unwrap();
        let prepared = plant.prepare(&options);
        let mut planner = prepared.planner(NoWatch);
        let world = plant.run_with(&options, &mut planner, &mut ledger).unwrap();
        let days = ledger.finish(&world, &plant.clock).unwrap().charts;

        // The run has the stock of every item, so these rows have all costs.
        let costs = rows.item_stock.iter();
        let costs: BTreeMap<_, _> = costs
            .map(|row| ((&row.item_id, &row.site_location_id), row.standard_cost))
            .collect();
        let value = |sale: &Sale| {
            let node = &sale.order.node;
            sale.order.quantity * costs[&(&node.item_id, &node.site_location_id)]
        };
        let shipped = |site: &ExtKey, day| {
            let sales = world.sales().iter().filter(|sale| {
                sale.order.node.site_location_id == *site
                    && sale
                        .shipped_at
                        .is_some_and(|at| plant.clock.date_at(at).unwrap() == day)
            });
            sum(sales.map(value))
        };
        for (row, values) in rows.site_days.iter().zip(&days.site_days) {
            assert_close(
                values.shipped_value,
                shipped(&row.site_location_id, row.day),
                decimal("0.0000005"),
                "shipped",
            );
        }

        // The same sum from the lines. It needs the sales from outside of the counted days.
        let period = data.basis.period();
        let counted = |sale: &Sale| sale.order.need_date >= date(WARM_UP);
        let ends = world
            .sales()
            .iter()
            .filter_map(|sale| Some((sale, sale.shipped_at?)));
        let (mut late, mut early) = (Decimal::ZERO, Decimal::ZERO);
        for (sale, at) in ends {
            if counted(sale)
                && sale.order.need_date < plant.clock.date_at(period.end_at()).unwrap()
                && at >= period.end_at()
            {
                late += value(sale);
            } else if !counted(sale) && at >= period.counted_from() {
                early += value(sale);
                before += 1;
            }
            at_midnight += usize::from(
                plant
                    .clock
                    .days()
                    .iter()
                    .any(|day| day.first_midnight_at == at),
            );
        }
        let lines = rows.lines.iter().zip(&days.lines);
        let lines = lines.filter(|(_, result)| matches!(result, LineResult::Shipped { .. }));
        let lines = sum(lines.map(|(row, _)| row.quantity * row.standard_cost.unwrap()));
        let total = sum(days.site_days.iter().map(|day| day.shipped_value));
        assert_close(total, lines + early - late, decimal("0.00001"), "total");
    }
    assert!(before > 0 && at_midnight > 0, "{before} {at_midnight}");
}

#[test]
fn extra_days_change_only_the_results_of_the_lines() {
    let mut late = 0;
    for seed in 0..12 {
        let mut data = start(&plant(seed).0);
        let without = checked(&data);
        data.settings.max_extra_days = 20;
        let plant = plant(seed).0;
        let mut data = plant.start(data.settings.clone(), plant.costs(&data.settings));
        let with = checked(&data);
        check(&with);
        data.settings.threads = Some(1);
        assert_eq!(checked(&data), with, "plant {seed}");
        // No day, site or stock value sees a shipment after the counted days.
        assert_eq!(with.charts.days, without.charts.days, "plant {seed}");
        assert_eq!(with.charts.site_days, without.charts.site_days);
        assert_eq!(with.charts.item_stock, without.charts.item_stock);
        assert_eq!(with.charts.centers, without.charts.centers);

        assert_eq!(with.charts.lines.len(), without.charts.lines.len());
        for (after, before) in with.charts.lines.iter().zip(&without.charts.lines) {
            assert_eq!(after.sales_order_line_id, before.sales_order_line_id);
            for pair in after.results.iter().zip(&before.results) {
                match pair {
                    (LineResult::Shipped { days_late }, LineResult::NotShipped { open_days }) => {
                        // The real date is after the counted days, or the midnight after them.
                        assert!(days_late >= open_days);
                        late += u32::from(days_late > open_days);
                    }
                    (
                        LineResult::NotShipped { open_days: after },
                        LineResult::NotShipped { open_days: before },
                    ) => assert_eq!(*after, before + 20),
                    (after, before) => assert_eq!(after, before),
                }
            }
        }
    }
    assert!(late > 20, "{late} lines shipped in the extra days");
}

#[test]
fn every_condition_has_its_own_rows() {
    let plant = plant(3).0;
    let one = checked(&start(&plant));
    let mut both = checked(&with_conditions(&plant, &["today", "later"]));
    check(&both);
    // Equal conditions give equal rows. Only their number differs.
    for (number, name) in [(2, "later"), (1, "today")] {
        let mut charts = both.charts.clone();
        charts.days.retain(|row| row.condition_number == number);
        charts
            .site_days
            .retain(|row| row.condition_number == number);
        charts.lines.retain(|row| row.condition_number == number);
        charts
            .item_stock
            .retain(|row| row.condition_number == number);
        for row in &mut charts.days {
            row.condition_number = 1;
        }
        for row in &mut charts.site_days {
            row.condition_number = 1;
        }
        for row in &mut charts.lines {
            row.condition_number = 1;
        }
        charts.centers.retain(|row| row.condition_number == number);
        charts
            .late_reasons
            .retain(|row| row.condition_number == number);
        charts
            .late_lines
            .retain(|row| row.condition_number == number);
        charts
            .item_checks
            .retain(|row| row.condition_number == number);
        for row in &mut charts.item_checks {
            row.condition_number = 1;
        }
        charts
            .center_weeks
            .retain(|row| row.condition_number == number);
        for row in &mut charts.center_weeks {
            row.condition_number = 1;
        }
        for row in &mut charts.late_reasons {
            row.condition_number = 1;
        }
        for row in &mut charts.late_lines {
            row.condition_number = 1;
        }
        for row in &mut charts.item_stock {
            row.condition_number = 1;
        }
        for row in &mut charts.centers {
            row.condition_number = 1;
        }
        charts.vendors.retain(|row| row.condition_number == number);
        for row in &mut charts.vendors {
            row.condition_number = 1;
        }
        assert!(charts == one.charts, "{name}");
    }
    // Rows of a case without results have no place in the tables.
    both.cases[3].outcome = Err("no lot".into());
    both.item_costs.clear();
    let text = validate(&both).unwrap_err().to_string();
    assert!(
        text.starts_with(
            "invalid simulation result: policy 2, condition 2, day 2026-01-07: no completed case"
        ),
        "{text}"
    );
}

/// Moves the first midnight of a date one hour back, as if its clock showed midnight twice.
fn with_two_midnights(plant: &mut Plant, day: u32) {
    let mut days = plant.clock.days().to_vec();
    let row = &mut days[usize::try_from(day).unwrap()];
    row.first_midnight_at = SchedTime(row.first_midnight_at.0 - HOUR);
    let sites = plant.catalog.sites.iter().map(|site| {
        let site = site.site_location_id.clone();
        let cutoffs = (0..).map_while(|day| plant.clock.cutoff(&site, date(day)).ok());
        let cutoffs = cutoffs.take(days.len()).collect();
        (site, cutoffs)
    });
    let sites = sites.collect();
    plant.clock = SimClock::new(date(0), days, sites).unwrap();
}

// Some time zones move the clock back at midnight, for example America/Havana.
#[test]
fn a_run_can_end_on_a_date_with_two_midnights() {
    for seed in 0..6 {
        let mut plant = plant(seed).0;
        with_two_midnights(&mut plant, DAYS);
        let result = checked(&start(&plant));
        check(&result);
        let days = result.charts.days.iter().map(|row| row.day);
        assert_eq!(days.max(), Some(date(DAYS - 1)));
    }
}

/// One item for each number, with sales of the given value on day 3.
fn sold_items(values: &[i64]) -> StartData {
    let mut b = common::PlantBuilder::new(60);
    let mut sales = Vec::new();
    for (index, value) in values.iter().enumerate() {
        let node = b.item(&format!("P{index:04}"));
        b.catalog.buy(&node, 1);
        sales.push(sale(&format!("{index:04}"), &node, units(*value), 3));
    }
    let plant = b.build(Opening {
        sales,
        ..Opening::default()
    });
    let settings = settings(7, &["base"]);
    let basis = plant.costs(&settings);
    plant.start(settings, basis)
}

#[test]
fn every_item_has_its_stock_on_every_day() {
    let mut b = common::PlantBuilder::new(60);
    let [sold, part, idle] = ["sold", "part", "idle"].map(|name| {
        let node = b.item(name);
        b.catalog.buy(&node, 1);
        node
    });
    let plant = b.build(Opening {
        stock: vec![(part.clone(), units(7))],
        sales: vec![sale("1", &sold, units(4), 3)],
        ..Opening::default()
    });
    let mut settings = settings(5, &["base"]);
    settings.warm_up_days = WARM_UP;
    settings.trials = 2;
    let basis = plant.costs(&settings);
    let result = checked(&plant.start(settings, basis));
    let rows = &result.charts.item_stock;
    let found: Vec<_> = rows.iter().map(|row| row.item_id.clone()).collect();
    let mut expected = [&sold, &part, &idle].map(|node| node.item_id.clone());
    expected.sort_unstable();
    assert_eq!(found, expected);
    for row in rows {
        assert_eq!(
            (row.first_day, &*row.seconds),
            (date(WARM_UP), &[86_400; 5][..])
        );
        assert_eq!((row.unit_seconds.len(), row.empty_seconds.len()), (10, 10));
    }
    let of = |item: &ExtKey| rows.iter().find(|row| row.item_id == *item).unwrap();
    // Nobody sells or uses these two items.
    let part = of(&part.item_id);
    assert_eq!(part.unit_seconds, [units(7 * 86_400); 10]);
    assert_eq!(part.empty_seconds, [0; 10]);
    let idle = of(&idle.item_id);
    assert_eq!(idle.unit_seconds, [Decimal::ZERO; 10]);
    assert_eq!(idle.empty_seconds, [86_400; 10]);
}

/// The start data of this many policies that are all equal.
fn with_policies(mut data: StartData, count: usize) -> StartData {
    let base = data.settings.policies[0].clone();
    data.settings.policies = vec![base; count];
    let start = data.cases[0].clone();
    let cases = (0..count).map(|policy| CaseStart {
        case: Case {
            policy,
            condition: 0,
        },
        ..start.clone()
    });
    data.cases = cases.collect();
    data
}

#[test]
fn a_run_with_too_many_daily_values_cannot_start() {
    // A run of a normal size always fits: item-sites, days, policies and trials.
    const { assert!(500 * 180 * 8 * 20 <= MAX_DAILY_VALUES) };
    // One item has 7 days * 50 policies * 1000 trials = 350000 values.
    let largest = MAX_DAILY_VALUES / 350_000;
    let run = |items: usize| {
        let mut data = with_policies(sold_items(&vec![1; items]), 50);
        data.settings.trials = 1_000;
        data
    };
    let plan = run(largest).chart_plan().unwrap();
    assert!(plan.warnings()[0].starts_with("The charts have no single sales lines"));

    let data = run(largest + 1);
    let error = data.chart_plan().unwrap_err();
    assert!(error.is_invalid_settings(), "{error}");
    assert_eq!(error.setting_faults().len(), 1);
    let fault = &error.setting_faults()[0];
    assert_eq!(
        (fault.code, &*fault.field),
        (FaultCode::TooManyValues, "trials")
    );
    assert_eq!(
        fault.message,
        "gives (115 items at sites + 0 work centers) * 7 days * 50 cases * 1000 trials = 40250000 \
         daily values. The limit is 40000000. Reduce the trials, the days, the policies or the \
         conditions."
    );
}

#[test]
fn a_run_above_a_limit_keeps_the_other_charts() {
    let mut data = with_policies(sold_items(&[4, 5]), 60);
    data.settings.trials = 1_000;
    let mut plan = data.chart_plan().unwrap();
    assert_eq!(
        plan.warnings(),
        [
            "The charts have no values by day or site, because the days of all policies need \
          420000 values for all trials and the limit is 400000."
        ]
    );
    assert_eq!(plan.center_values(1), 7);
    let policies = plan.take_rows(&data.basis);
    assert_eq!(policies.len(), 60);
    for (rows, number) in policies.iter().zip(1..) {
        assert_eq!((rows.days.len(), rows.lines.len()), (0, 2));
        assert!(rows.site_days.is_empty());
        // The stock of the items has its own limit.
        assert_eq!(rows.item_stock.len(), 2);
        assert_eq!(rows.item_stock[0].unit_seconds.len(), 7 * 1_000);
        assert!(rows.lines.iter().all(|row| row.policy_number == number));
        assert!(rows.lines.iter().all(|row| row.results.len() == 1_000));
    }

    let mut data = sold_items(&[1]);
    data.settings.trials = 1_000;
    let sales = &mut Arc::get_mut(&mut data.bases[0]).unwrap().opening.sales;
    let first = sales[0].clone();
    let lines = (0..4_001).map(|line| OpenSale {
        line: ExtKey(line.to_string()),
        ..first.clone()
    });
    *sales = lines.collect();
    // The plan only counts these lines. A row needs the owner of its line.
    data.owners.clear();
    let mut plan = data.chart_plan().unwrap();
    assert_eq!(
        plan.warnings()[0],
        "The charts have no single sales lines, because their results need \
         4001000 values for all trials and the limit is 4000000."
    );
    assert!(plan.take_rows(&data.basis)[0].lines.is_empty());
}

#[test]
fn a_sales_line_needs_its_order() {
    let mut data = sold_items(&[4]);
    data.owners.remove(&ExtKey("0000".into()));
    let error = data.chart_plan().unwrap_err();
    assert!(error.is_invalid_start(), "{error}");
}

#[test]
fn streamed_charts_count_workers_queue_and_writer() {
    let mut b = common::PlantBuilder::new(150);
    for n in 0..100 {
        let node = b.item(&n.to_string());
        b.catalog.buy(&node, 1);
    }
    let plant = b.build(Opening::default());
    let mut settings = settings(90, &["base"]);
    settings.trials = 5;
    settings.threads = Some(4);
    let basis = plant.costs(&settings);
    let mut data = with_policies(plant.start(settings, basis), 1000);
    assert!(data.check_case_charts().unwrap().0.is_empty());
    assert!(data.chart_plan().is_err());
    data.settings.trials = 1000;
    for cases in [8, 7, 6] {
        data = with_policies(data, cases);
        let error = data.check_case_charts().unwrap_err();
        let message = &error.setting_faults()[0].message;
        if cases <= 7 {
            assert_eq!(
                message,
                &data.chart_plan().unwrap_err().setting_faults()[0].message
            );
        }
        assert!(message.contains(&format!(
            "* {} cases * 1000 trials = {}",
            cases.min(7),
            cases.min(7) * 9_000_000
        )));
    }
}

#[test]
fn a_single_case_can_exceed_the_daily_value_limit() {
    let mut b = common::PlantBuilder::new(150);
    for n in 0..401 {
        let node = b.item(&n.to_string());
        b.catalog.buy(&node, 1);
    }
    let plant = b.build(Opening::default());
    let mut settings = settings(100, &["base"]);
    settings.trials = 1000;
    let basis = plant.costs(&settings);
    let data = plant.start(settings, basis);
    let error = data.check_case_charts().unwrap_err();
    assert_eq!(error.setting_faults()[0].code, FaultCode::TooManyValues);
    assert!(
        error.setting_faults()[0]
            .message
            .contains("40100000 daily values")
    );
}

#[test]
fn sales_line_limits_count_only_cases_held_together() {
    let mut data = with_policies(sold_items(&[1; 600]), 1000);
    data.settings.threads = Some(4);
    data.settings.trials = 5;
    assert!(data.check_case_charts().unwrap().0.is_empty());
    data.settings.trials = 1000;
    assert_eq!(
        data.check_case_charts().unwrap().0,
        [
            "The charts have no single sales lines, because their results need 4200000 values for all trials and the limit is 4000000. For this limit, 7 cases are in memory together."
        ]
    );
}
