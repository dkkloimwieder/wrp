//! Extra days after the counted days, in which the factory ships the open lines.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chrono::NaiveDate;
use common::random_plant::{DAYS, all_variants, plant};
use common::{HOUR, Plant, PlantBuilder, step, units};
use mrp_core::horizon::calculation_horizon;
use mrp_core::{LotSizingRule, SourceType};
use rust_decimal::Decimal;
use sim_core::calendar::SimClock;
use sim_core::fixture::{DAY_S, date, sale, settings};
use sim_core::input::StartData;
use sim_core::matrix::matrix;
use sim_core::planner::Stage;
use sim_core::report::{open_line_warnings, report};
use sim_core::result::{SimulationResult, TrialValues, validate};
use sim_core::runner::{NoRunWatch, RunWatch, TrialId, run};
use sim_core::settings::{ByGroup, Change, ItemSettings, PlanningChoice, RunSettings};
use sim_core::world::Opening;

fn start(plant: &Plant, settings: &RunSettings, extra: u32) -> StartData {
    let mut settings = settings.clone();
    settings.max_extra_days = extra;
    settings.conditions = matrix(&settings.conditions, &settings.event_variants);
    let mut policies = settings.policies.iter();
    if policies.any(|policy| !policy.item_settings.is_empty()) {
        return plant.changed(settings);
    }
    let basis = plant.costs(&settings);
    plant.start(settings, basis)
}

fn simulate(plant: &Plant, settings: &RunSettings, extra: u32) -> SimulationResult {
    let result = run(&start(plant, settings, extra), &NoRunWatch).unwrap();
    validate(&result).unwrap();
    result
}

/// Every value that must not see the extra days.
fn counted(result: &SimulationResult) -> SimulationResult {
    let mut result = result.clone();
    result.warnings.clear();
    // A due line's shipment ends its late days and determines which waits
    // explain them, both on its worst path and in the sums by reason.
    result.charts.lines.clear();
    result.charts.late_lines.clear();
    result.charts.late_reasons.clear();
    let trials = result
        .cases
        .iter_mut()
        .filter_map(|case| case.outcome.as_mut().ok());
    for trial in trials.flatten() {
        *trial = TrialValues {
            lines_on_time: 0,
            lines_late: 0,
            lines_not_shipped: 0,
            average_days_late: None,
            max_days_late: None,
            average_age_not_shipped: None,
            extra_days: None,
            ..trial.clone()
        };
    }
    result
}

/// One station makes A in one day. Its part takes some days from the vendor.
///
/// Sale "counted" is due on day 5. The sales on days 12 and 14 are later than most runs.
fn one_line(lead_days: u32, closed: &[u32]) -> Plant {
    let mut b = PlantBuilder::new(90);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, &[(0, DAY_S)], closed);
    b.make(
        &a,
        1,
        vec![step(10, "M1", 3_600, 3_600)],
        &[(&p, units(1), 0)],
    );
    b.catalog.buy(&p, lead_days);
    let sales = [("counted", 5), ("later", 12), ("last", 14)];
    b.build(Opening {
        sales: sales.map(|(key, day)| sale(key, &a, 1, day)).to_vec(),
        ..Opening::default()
    })
}

#[test]
fn extra_days_change_only_the_shipments_of_the_due_lines() {
    let (mut used, mut shipped) = (0, 0);
    let (mut lost, mut reduced) = (Decimal::ZERO, 0);
    let mut last_runs = 0;
    for seed in 0..16 {
        let (mut plant, _) = plant(seed);
        let mut settings = settings(DAYS - 2, &["daily", "every fifth day", "changed"]);
        settings.warm_up_days = 2;
        settings.trials = 3;
        settings.seed = seed;
        if seed % 2 == 0 {
            let events = common::random_plant::stress(&mut plant);
            settings.event_variants = all_variants();
            settings.event_variants.random_scrap_pct =
                events.random_scrap_pct.into_iter().collect();
        }
        settings.policies[1].replan_days = 5;
        settings.policies[2].item_settings = ItemSettings {
            safety_stock_days: Some(ByGroup::All(Change::Set(3))),
            order_early_days: Some(ByGroup::All(Change::Set(2))),
            planning_method: (seed % 3 == 0)
                .then_some(ByGroup::All(Change::Set(PlanningChoice::Rop))),
            ..ItemSettings::default()
        };
        let without = simulate(&plant, &settings, 0);
        settings.threads = Some(1);
        let with = simulate(&plant, &settings, 20);
        assert_eq!(counted(&with), counted(&without), "plant {seed}");
        // Work of the last counted day can go on in the extra days.
        for row in &with.charts.centers {
            let last_day = row.run_seconds.iter().rev().take(3);
            last_runs += last_day.filter(|seconds| **seconds > 0).count();
            let days = u64::from(DAYS - 2);
            assert_eq!(row.open_seconds.len(), usize::try_from(days).unwrap());
        }
        settings.threads = Some(8);
        assert_eq!(simulate(&plant, &settings, 20), with, "plant {seed}");

        let trials = |result: &SimulationResult| -> Vec<TrialValues> {
            let cases = result.cases.iter();
            cases.flat_map(|case| case.trials().to_vec()).collect()
        };
        for (before, after) in trials(&without).iter().zip(&trials(&with)) {
            // A line can ship on time only at the midnight after the counted days.
            let on_time = after.lines_on_time - before.lines_on_time;
            assert!(after.lines_late >= before.lines_late);
            assert!(after.lines_not_shipped <= before.lines_not_shipped);
            assert_eq!(before.extra_days, Some(0));
            let extra = after.extra_days.unwrap();
            assert_eq!(
                extra > 0,
                before.lines_not_shipped > on_time,
                "plant {seed}"
            );
            assert!(extra == 20 || after.lines_not_shipped == 0, "plant {seed}");
            used += u32::from(extra > 0);
            shipped += before.lines_not_shipped - after.lines_not_shipped;
            lost += after.scrapped_value.unwrap();
            reduced += after.reduced_orders.unwrap();
        }
    }
    assert!(used > 20 && shipped > 20, "{used} trials, {shipped} lines");
    assert!(last_runs > 20, "{last_runs}");
    // The scrap of the extra days would change these two values.
    assert!(
        lost > units(100) && reduced > 20,
        "{lost}, {reduced} orders"
    );
}

#[test]
fn a_line_due_on_the_last_day_ships_in_the_extra_days_with_its_real_date() {
    // The part arrives on day 8, and the job ends on the same day.
    let plant = one_line(8, &[]);
    let settings = settings(6, &["base"]);
    let without = simulate(&plant, &settings, 0);
    let open = &without.cases[0].trials()[0];
    assert_eq!((open.lines_due, open.lines_not_shipped), (1, 1));
    assert_eq!(open.average_age_not_shipped, Some(Decimal::ZERO));

    let with = simulate(&plant, &settings, 30);
    let late = &with.cases[0].trials()[0];
    assert_eq!((late.lines_due, late.lines_late), (1, 1));
    assert_eq!((late.lines_on_time, late.lines_not_shipped), (0, 0));
    assert_eq!(late.max_days_late, Some(3));
    assert_eq!(counted(&with), counted(&without));
    assert!(without.charts.late_lines.is_empty());
    assert!(without.charts.late_reasons.is_empty());
    assert_eq!(with.charts.late_lines.len(), 1);
    assert_eq!(with.charts.late_lines[0].line.late_days, 3);
    let booked: Decimal = with
        .charts
        .late_reasons
        .iter()
        .map(|row| row.late_days)
        .sum();
    assert_eq!(booked, units(3));
    assert_eq!(late.average_days_late, Some(units(3)));
    assert_eq!(late.average_age_not_shipped, None);
    // Days 6, 7 and 8.
    assert_eq!(late.extra_days, Some(3));
    assert!(open_line_warnings(&with.cases).is_empty());
    assert!(open_line_warnings(&without.cases).is_empty());

    // The same run with enough counted days has the same days late.
    let mut longer = settings;
    longer.days = 9;
    let longer = simulate(&plant, &longer, 0);
    assert_eq!(longer.cases[0].trials()[0].max_days_late, Some(3));
}

#[test]
fn a_line_that_never_ships_ends_at_the_maximum_with_a_warning() {
    // The part of the first plant comes after all extra days. The second plant stands still.
    let closed: Vec<u32> = (0..85).collect();
    for plant in [one_line(60, &[]), one_line(0, &closed)] {
        for (extra, text) in [(1, "1 extra day"), (20, "20 extra days")] {
            let result = simulate(&plant, &settings(6, &["base"]), extra);
            let trial = &result.cases[0].trials()[0];
            assert_eq!((trial.lines_due, trial.lines_not_shipped), (1, 1));
            assert_eq!(trial.extra_days, Some(extra));
            // Due on day 5, open until the end of day 5 + extra.
            assert_eq!(trial.average_age_not_shipped, Some(units(extra.into())));
            let expected = format!("Policy base: 1 sales line was still not shipped after {text}.");
            assert_eq!(open_line_warnings(&result.cases), [expected]);
        }
    }
}

#[test]
fn a_run_with_all_lines_shipped_uses_no_extra_day() {
    let plant = one_line(2, &[]);
    let mut data = start(&plant, &settings(6, &["base"]), 30);
    // A plan of an extra day would fail.
    Arc::make_mut(&mut data.cases[0].horizons).retain(|day, _| *day < date(6));
    let result = run(&data, &NoRunWatch).unwrap();
    let trial = &result.cases[0].trials()[0];
    assert_eq!((trial.lines_on_time, trial.extra_days), (1, Some(0)));
}

#[test]
fn policies_with_other_extra_days_are_compared() {
    let mut settings = settings(6, &["base", "slow part", "fast part"]);
    settings.trials = 2;
    let mut data = start(&one_line(8, &[]), &settings, 30);
    for (policy, lead_days) in [(1, 10), (2, 2)] {
        let mut inputs = (*data.bases[0]).clone();
        let sources = inputs.snapshot.sources.iter_mut();
        for source in sources.filter(|source| source.source_type == SourceType::Buy) {
            source.lead_time_days = lead_days;
        }
        data.cases[policy].base = data.bases.len();
        data.bases.push(inputs.into());
    }
    let result = run(&data, &NoRunWatch).unwrap();
    let reports = report(&result.cases);
    let values: Vec<_> = reports
        .iter()
        .map(|row| row.outcome.as_ref().unwrap())
        .collect();
    let used = values.iter().map(|values| values.extra_days.unwrap());
    let used: Vec<_> = used.map(|extra| (extra.mean, extra.max)).collect();
    assert_eq!(used, [(units(3), 3), (units(5), 5), (units(0), 0)]);
    let missed = |policy: usize| values[policy].compared_with_first.unwrap().missed_lines;
    assert_eq!((missed(1).equal, missed(2).better), (2, 2));
}

#[test]
fn a_plan_that_does_not_fit_ends_only_the_extra_days() {
    let mut settings = settings(6, &["daily", "every fourth day"]);
    settings.trials = 2;
    settings.policies[1].replan_days = 4;
    // The part arrives on day 60. The station closes before that and never opens again.
    for (closed_from, extra) in [(9, [3, 6]), (6, [0, 2])] {
        let closed: Vec<u32> = (closed_from..90).collect();
        let plant = one_line(60, &closed);
        let without = simulate(&plant, &settings, 0);
        let data = start(&plant, &settings, 20);
        let watch = Watch::new(NaiveDate::MAX);
        let with = run(&data, &watch).unwrap();
        validate(&with).unwrap();
        assert_eq!(counted(&with), counted(&without));
        for (case, extra) in with.cases.iter().zip(extra) {
            for trial in case.trials() {
                assert_eq!(
                    (trial.lines_not_shipped, trial.extra_days),
                    (1, Some(extra))
                );
                assert_eq!(trial.average_age_not_shipped, Some(units(extra.into())));
            }
        }
        let warnings = &with.warnings;
        for (warning, day) in warnings.iter().zip(extra) {
            let day = date(6 + day);
            let start = format!("In trial 1 they end before {day}, because the plan does not fit ");
            assert!(warning.contains(&start), "{warning}");
        }
        assert_eq!(warnings.len(), 2);
        let start = "Policy daily: the extra days end early in 2 of 2 trials. ";
        assert!(warnings[0].starts_with(start), "{warnings:?}");
        let [plans, rest] = [&watch.plans, &watch.left_out].map(|n| n.load(Ordering::Relaxed));
        assert_eq!(plans + rest, data.settings.replans().unwrap());
    }
}

#[test]
fn a_changed_case_that_mrp_refuses_in_an_extra_day_keeps_its_counted_days() {
    let mut plant = one_line(60, &[]);
    let nut = sim_core::fixture::node("nut", "site");
    let mut b = PlantBuilder::new(1);
    let node = b.item("nut");
    b.catalog.buy(&node, 1);
    let nuts = b.build(Opening::default()).catalog;
    plant.catalog.policies.extend(nuts.policies);
    let mut source = nuts.sources;
    source[0].id.0 = "nut source".into();
    plant.catalog.sources.extend(source);
    let row = plant.catalog.policies.last_mut().unwrap();
    row.lot_sizing_rule = LotSizingRule::Foq;
    row.fixed_order_qty = Some(units(100));
    // The plan of day 10 is the first one that sees this sale. 200,000 lots are too many.
    let horizon = calculation_horizon(&plant.catalog, date(0), date(30)).unwrap();
    let seen = u32::try_from((horizon - date(0)).num_days()).unwrap();
    plant
        .opening
        .sales
        .push(sale("nuts", &nut, 200_000, seen + 10));
    let mut settings = settings(6, &["base", "small lots"]);
    settings.policies[1].item_settings.fixed_order_qty =
        Some(ByGroup::All(Change::Set(Decimal::ONE)));
    let without = simulate(&plant, &settings, 0);
    let with = simulate(&plant, &settings, 20);
    assert_eq!(counted(&with), counted(&without));
    let outcomes = with.cases.iter().map(|case| case.outcome.as_ref().unwrap());
    let extra = outcomes.map(|trials| trials[0].extra_days);
    assert_eq!(extra.collect::<Vec<_>>(), [Some(20), Some(4)]);
    let [warning] = &with.warnings[..] else {
        unreachable!("one warning, got {:?}", with.warnings)
    };
    let start = "Policy small lots: the extra days end before 2026-01-15, because MRP failed: ";
    assert!(warning.starts_with(start), "{warning}");
}

/// Repeats the last hour before a date, so this date has two midnights.
fn repeat_midnight(plant: &mut Plant, day: usize) {
    let mut days = plant.clock.days().to_vec();
    days[day].first_midnight_at.0 -= HOUR;
    let cutoffs = plant.names.sites.keys().map(|site| {
        let dates = (0..).zip(&days).map(|(day, _)| date(day));
        let cutoffs = dates.map(|date| plant.clock.cutoff(site, date).unwrap());
        (site.clone(), cutoffs.collect())
    });
    plant.clock = SimClock::new(date(0), days.clone(), cutoffs.collect()).unwrap();
}

#[test]
fn the_counted_days_can_end_at_a_repeated_midnight() {
    for seed in 0..6 {
        let (mut plant, _) = plant(seed);
        repeat_midnight(&mut plant, 12);
        let mut settings = settings(DAYS, &["base"]);
        settings.event_variants = all_variants();
        let without = simulate(&plant, &settings, 0);
        // The last extra day can also end at such a midnight.
        repeat_midnight(&mut plant, 13);
        for extra in [1, 25] {
            let with = simulate(&plant, &settings, extra);
            assert_eq!(counted(&with), counted(&without), "plant {seed}, {extra}");
        }
    }
}

/// Keeps the dates of all plans and stops the run at one of them.
struct Watch {
    stop_at: NaiveDate,
    dates: Mutex<BTreeSet<NaiveDate>>,
    plans: AtomicU64,
    left_out: AtomicU64,
}

impl Watch {
    fn new(stop_at: NaiveDate) -> Self {
        Self {
            stop_at,
            dates: Mutex::default(),
            plans: AtomicU64::new(0),
            left_out: AtomicU64::new(0),
        }
    }
}

impl RunWatch for Watch {
    fn is_stopped(&self) -> bool {
        self.dates.lock().unwrap().last() >= Some(&self.stop_at)
    }

    fn stage(&self, _: TrialId, date: NaiveDate, stage: Stage<'_>) {
        if matches!(stage, Stage::Factory(_)) {
            self.dates.lock().unwrap().insert(date);
            self.plans.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn plans_left_out(&self, _: TrialId, plans: u64) {
        self.left_out.fetch_add(plans, Ordering::Relaxed);
    }

    fn trial_skipped(&self, _: TrialId, plans: u64) {
        self.left_out.fetch_add(plans, Ordering::Relaxed);
    }
}

#[test]
fn a_stop_works_in_the_extra_days() {
    let data = start(&one_line(60, &[]), &settings(6, &["base"]), 20);
    let watch = Watch::new(date(9));
    let error = run(&data, &watch).unwrap_err();
    assert!(error.is_stopped(), "{error}");
    assert_eq!(watch.plans.load(Ordering::Relaxed), 10);
}

#[test]
fn made_plans_and_plans_left_out_add_up_to_the_total() {
    let mut settings = settings(6, &["daily", "every fourth day"]);
    settings.trials = 2;
    settings.policies[1].replan_days = 4;
    for (lead_days, left_out) in [(2, true), (8, true), (60, false)] {
        let data = start(&one_line(lead_days, &[]), &settings, 20);
        let watch = Watch::new(NaiveDate::MAX);
        run(&data, &watch).unwrap();
        let [plans, rest] = [&watch.plans, &watch.left_out].map(|n| n.load(Ordering::Relaxed));
        assert_eq!(plans + rest, data.settings.replans().unwrap());
        assert_eq!(rest > 0, left_out, "lead time {lead_days}");
    }
}

#[test]
fn a_failed_case_leaves_out_its_plans_of_the_extra_days_too() {
    let mut settings = settings(6, &["base", "failed", "changed"]);
    settings.trials = 2;
    let mut data = start(&one_line(8, &[]), &settings, 20);
    data.cases[1].fault = Some("no lot".into());
    // The second plan of the last policy has no horizon, so its first trial fails there.
    Arc::make_mut(&mut data.cases[2].horizons).remove(&date(1));
    data.settings.threads = Some(1);
    let watch = Watch::new(NaiveDate::MAX);
    let result = run(&data, &watch).unwrap();
    let extra = result.cases[0]
        .trials()
        .iter()
        .map(|trial| trial.extra_days);
    assert_eq!(extra.collect::<Vec<_>>(), [Some(3); 2]);
    assert!(result.cases[1..].iter().all(|case| case.outcome.is_err()));
    let [plans, rest] = [&watch.plans, &watch.left_out].map(|n| n.load(Ordering::Relaxed));
    // Nine plans for each trial of the first policy, and one until the failure.
    assert_eq!((plans, plans + rest), (19, 6 * 26));
    assert_eq!(data.settings.replans(), Some(6 * 26));
    // An estimate knows nothing about the extra days.
    assert_eq!(data.settings.counted_replans(), Some(6 * 6));
}
