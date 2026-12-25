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
use sim_core::charts::{Charts, DayRow, LineResult, LineRow, SiteDayRow, StockRow};
use sim_core::engine::RandomEvents;
use sim_core::fixture::{date, sale, settings};
use sim_core::input::{Case, CaseStart, StartData};
use sim_core::ledger::Ledger;
use sim_core::matrix::matrix;
use sim_core::planner::NoWatch;
use sim_core::random::Trial;
use sim_core::result::{SimulationResult, TrialValues, round_stored, validate};
use sim_core::runner::{NoRunWatch, run};
use sim_core::settings::Condition;
use sim_core::world::{OpenSale, Opening, Sale};

const WARM_UP: u32 = 2;

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// Two policies and four trials with all events, and the stock of every item.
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
    settings.stock_items = plant.names.items.values().cloned().collect();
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

/// Every item has a stock history, so its value explains the stock of each week.
fn check_items(items: &[&StockRow], days: &[&DayRow], trial: usize) {
    let mut weeks = BTreeMap::<_, (u32, Decimal, usize)>::new();
    let mut small = 0;
    for row in items {
        let week = weeks
            .entry(row.week)
            .or_insert((row.seconds, Decimal::ZERO, 0));
        assert_eq!(week.0, row.seconds);
        let empty = row.empty_seconds[trial];
        assert!(empty <= row.seconds);
        // A week without units is empty. The average of a very small rest can round to zero:
        // the parts of a smaller job and of its replacement round separately.
        assert!(empty < row.seconds || row.quantity[trial].is_zero());
        if row.quantity[trial].is_zero() && empty < row.seconds {
            small += 1;
        }
        week.1 += row.quantity[trial] * row.standard_cost;
        week.2 += 1;
    }
    assert!(small * 10 <= items.len(), "{small} of {}", items.len());
    let mut count = 0;
    for (monday, (seconds, value, rows)) in weeks {
        let of_week = |day: &&&DayRow| (0..7).contains(&(day.day - monday).num_days());
        let days: Vec<_> = days.iter().filter(of_week).collect();
        count += days.len();
        assert_eq!(days.iter().map(|day| day.seconds).sum::<u32>(), seconds);
        let area = sum(days
            .iter()
            .map(|day| day.stock_value[trial] * Decimal::from(day.seconds)));
        // Each quantity is rounded, and no item costs more than 5000.
        let limit = decimal("0.0025") * Decimal::from(rows);
        assert_close(value, area / Decimal::from(seconds), limit, "week");
    }
    assert_eq!(count, days.len());
}

fn check(result: &SimulationResult) {
    let Charts {
        days,
        site_days,
        lines,
        item_stock,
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
        for (trial, values) in row.trials().iter().enumerate() {
            check_days(&days, trial, values);
            check_sites(&sites, &days, trial, values);
            check_lines(&lines, trial, values);
            check_items(&items, &days, trial);
        }
    }
}

#[test]
fn days_lines_and_items_agree_with_the_report() {
    let (mut late, mut open, mut stock) = (0, 0, Decimal::ZERO);
    let (mut output, mut shipped, mut most_sites) = (Decimal::ZERO, Decimal::ZERO, 0);
    for seed in 0..12 {
        let data = start(&plant(seed).0);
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
        }
    }
    assert!(most_sites > 1 && output > units(1_000) && shipped > units(1_000));
    assert!(late > 20 && open > 20 && stock > units(1_000));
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

        // Every item has a stock history, so its rows have all costs.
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
            if counted(sale) && at >= period.end_at() {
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
        for row in &mut charts.item_stock {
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

fn items(data: &StartData) -> Vec<String> {
    let rows = data.chart_plan().unwrap().take_rows(&data.basis);
    let rows = rows.into_iter().flat_map(|policy| policy.item_stock);
    rows.map(|row| row.item_id.0).collect()
}

#[test]
fn the_items_with_the_highest_sales_have_a_stock_history() {
    // One week, so 1000 trials leave room for 2000 items.
    let values: Vec<_> = (0..2_002).map(|n| if n == 7 { 1 } else { 5 }).collect();
    let mut data = sold_items(&values);
    data.settings.trials = 999;
    assert_eq!(items(&data).len(), 2_002);
    assert_eq!(data.chart_plan().unwrap().warnings(), [] as [String; 0]);
    data.settings.trials = 1_000;
    let chosen = items(&data);
    // The ID decides between equal values.
    assert_eq!(chosen.len(), 2_000);
    for absent in ["P0007", "P2001"] {
        assert!(!chosen.contains(&absent.to_owned()), "{absent}");
    }
    assert_eq!(
        data.chart_plan().unwrap().warnings(),
        [
            "The stock history has 2000 of 2002 items with sales, because the next item needs \
          2001000 values for all trials and the limit is 2000000."
        ]
    );
    data.settings.stock_items = vec!["number P0007".into(), "unknown".into()];
    let chosen = items(&data);
    assert_eq!(chosen.len(), 2_000);
    assert!(chosen.contains(&"P0007".to_owned()));
    assert!(!chosen.contains(&"P2000".to_owned()));
    let plan = data.chart_plan().unwrap();
    assert_eq!(
        plan.warnings()[1],
        "The stock history leaves out chosen items without a source: unknown."
    );
}

/// Four sales of each item with these quantities. The last item has its own order.
fn equal_sales(quantities: [Decimal; 4], last: [Decimal; 4]) -> StartData {
    let mut data = sold_items(&vec![1; 2_001]);
    data.settings.trials = 1_000;
    let inputs = Arc::get_mut(&mut data.bases[0]).unwrap();
    let sales = std::mem::take(&mut inputs.opening.sales).into_iter();
    let sales = sales.flat_map(|sale| {
        let of_item = if sale.line.0 == "2000" {
            last
        } else {
            quantities
        };
        (0..).zip(of_item).map(move |(number, quantity)| {
            let line = ExtKey(format!("{} {number}", sale.line.0));
            OpenSale {
                line,
                quantity,
                ..sale.clone()
            }
        })
    });
    inputs.opening.sales = sales.collect();
    let owner = data.owners.values().next().unwrap().clone();
    let lines = inputs.opening.sales.iter().map(|sale| sale.line.clone());
    data.owners = lines.map(|line| (line, owner.clone())).collect();
    data
}

#[test]
fn the_order_of_the_sales_does_not_change_the_choice_of_items() {
    // The sum of these values rounds in its last digit, and the order decides how.
    let unit = decimal("0.1234567890123456789012345678");
    let quantities = [1_837, 8_743, 5_842, 2_874].map(|n| unit * Decimal::from(n));
    let mut reversed = quantities;
    reversed.reverse();
    let value = |rows: [Decimal; 4]| sum(rows.map(|quantity| quantity * units(3)).into_iter());
    assert_ne!(value(quantities), value(reversed));
    let chosen = items(&equal_sales(quantities, quantities));
    // All sales are equal, so the ID decides.
    assert_eq!(chosen.len(), 2_000);
    assert!(!chosen.contains(&"P2000".to_owned()));
    let other = items(&equal_sales(quantities, reversed));
    assert!(other == chosen, "the choice depends on the order");
}

#[test]
fn a_run_above_a_limit_keeps_the_other_charts() {
    let mut data = sold_items(&[4, 5]);
    let base = data.settings.policies[0].clone();
    data.settings.trials = 1_000;
    data.settings.policies = vec![base; 60];
    let start = data.cases[0].clone();
    let cases = (0..60).map(|policy| CaseStart {
        case: Case {
            policy,
            condition: 0,
        },
        ..start.clone()
    });
    data.cases = cases.collect();
    let mut plan = data.chart_plan().unwrap();
    assert_eq!(
        plan.warnings(),
        [
            "The charts have no values by day or site, because the days of all policies need \
          420000 values for all trials and the limit is 400000."
        ]
    );
    let policies = plan.take_rows(&data.basis);
    assert_eq!(policies.len(), 60);
    for (rows, number) in policies.iter().zip(1..) {
        assert_eq!((rows.days.len(), rows.lines.len()), (0, 2));
        assert!(rows.site_days.is_empty());
        assert_eq!(rows.item_stock.len(), 2);
        assert!(rows.lines.iter().all(|row| row.policy_number == number));
        assert!(rows.lines.iter().all(|row| row.results.len() == 1_000));
    }

    let lines: Vec<_> = (0..4_001).map(|_| 1).collect();
    let mut data = sold_items(&lines);
    data.settings.trials = 1_000;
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
