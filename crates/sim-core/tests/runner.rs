//! Complete runs of several policies and trials with the real planners and the ledger.
//!
//! Debug builds check the balance of every unit and every value after each
//! step, so each run here is also a test of rows 29 and 30.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use chrono::NaiveDate;
use common::random_plant::{DAYS, all_variants, plant};
use common::{Plant, PlantBuilder, step, units};
use cost_core::{CostInput, Rate};
use mrp_core::{ExtKey, SourceType};
use rust_decimal::Decimal;
use sched_core::RunDuration;
use sched_core::material::MaterialScope;
use sim_core::fixture::{DAY_S, date, sale, settings};
use sim_core::input::{Case, PlanningInputs, StartData};
use sim_core::matrix::matrix;
use sim_core::planner::Stage;
use sim_core::result::{SimulationResult, TrialValues, round_stored, validate};
use sim_core::runner::{NoRunWatch, RunWatch, TrialId, run};
use sim_core::settings::{
    ByGroup, Change, Condition, EventVariants, ItemSettings, Policy, Range, RunSettings,
};
use sim_core::world::Opening;

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn make_matrix(settings: &mut RunSettings) {
    settings.conditions = matrix(&settings.conditions, &settings.event_variants);
}

/// A daily, a weekly and an early policy with all random events.
fn start(plant: &Plant, trials: u32) -> StartData {
    let mut settings = settings(DAYS - 2, &["daily", "every third day", "order scope"]);
    settings.warm_up_days = 2;
    settings.trials = trials;
    settings.seed = 9;
    settings.event_variants = all_variants();
    make_matrix(&mut settings);
    settings.policies[1].replan_days = 3;
    settings.policies[2].material_scope = MaterialScope::Order;
    settings.policies[2].max_days_early = -1;
    let basis = plant.costs(&settings);
    plant.start(settings, basis)
}

fn with_threads(data: &mut StartData, threads: u32) -> SimulationResult {
    data.settings.threads = Some(threads);
    let result = run(data, &NoRunWatch).unwrap();
    validate(&result).unwrap();
    result
}

/// Returns the trials of each case by the names of its policy and condition.
fn by_name(result: &SimulationResult) -> BTreeMap<(&str, &str), &[TrialValues]> {
    let rows = result.cases.iter();
    rows.map(|row| ((&*row.policy, &*row.condition), row.trials()))
        .collect()
}

#[test]
fn row_32_the_number_of_threads_does_not_change_the_result() {
    for seed in 0..6 {
        let mut data = start(&plant(seed).0, 5);
        let one = with_threads(&mut data, 1);
        assert_eq!(one.cases.len(), 3);
        assert!(one.cases.iter().all(|case| case.trials().len() == 5));
        assert_eq!(with_threads(&mut data, 8), one, "plant {seed}");
    }
}

#[test]
fn row_36_the_order_of_the_policies_and_other_trials_change_nothing() {
    let mut different = 0;
    for seed in 0..6 {
        let mut data = start(&plant(seed).0, 3);
        let first = with_threads(&mut data, 4);
        assert_eq!(with_threads(&mut data, 4), first);
        data.settings.policies.reverse();
        let mut turned = with_threads(&mut data, 4);
        assert_eq!(by_name(&turned), by_name(&first), "plant {seed}");
        for cost in &mut turned.item_costs {
            cost.policy_number = 4 - cost.policy_number;
        }
        turned.item_costs.sort_by_key(|cost| {
            let place = (cost.item_id.clone(), cost.site_location_id.clone());
            (cost.policy_number, place)
        });
        assert_eq!(turned.item_costs, first.item_costs, "plant {seed}");

        // Fewer trials give the first ones of the longer run.
        data.settings.policies.reverse();
        data.settings.trials = 2;
        let fewer = with_threads(&mut data, 4);
        for (fewer, all) in fewer.cases.iter().zip(&first.cases) {
            assert_eq!(fewer.trials(), &all.trials()[..2]);
        }
        data.settings.seed += 1;
        different += usize::from(with_threads(&mut data, 4).cases != fewer.cases);
    }
    assert!(different >= 5, "another seed changed {different} of 6 runs");
}

fn five(values: &TrialValues) -> Decimal {
    values.cause_lot_size
        + values.cause_run_time
        + values.cause_material
        + values.cause_scrap
        + values.cause_source
}

/// Checks both sums of the cost differences and returns the number of items.
fn check_differences(result: &SimulationResult) -> usize {
    for trial in result.cases.iter().flat_map(|case| case.trials()) {
        let total = trial.job_cost_at_standard - trial.output_standard_cost;
        let limit = total.abs().max(trial.job_cost_at_standard) * decimal("0.000000000001");
        assert!((total - five(trial)).abs() <= limit.max(decimal("0.000000000001")));
    }
    let mut items = 0;
    for cost in &result.item_costs {
        let Some(run_cost) = cost.run_cost else {
            continue;
        };
        let six = cost.cause_lot_size
            + cost.cause_run_time
            + cost.cause_material
            + cost.cause_scrap
            + cost.cause_source
            + cost.cause_parts_cost;
        // The cost of one unit has six places.
        let total = cost.units * (run_cost - cost.standard_cost);
        let limit = cost.units * decimal("0.000001");
        assert!((total - six).abs() <= limit, "{cost:?}");
        items += 1;
    }
    items
}

#[test]
fn row_31_the_differences_explain_the_cost_of_random_plants() {
    let mut items = 0;
    let mut sums = TrialValues::default();
    for seed in 0..12 {
        let (mut plant, _) = plant(seed);
        let makes = plant.catalog.sources.iter_mut();
        for source in makes.filter(|s| s.source_type == SourceType::Make) {
            let steps = source
                .bom_revision_id
                .as_ref()
                .and_then(|id| plant.routes.operations.get(id))
                .copied()
                .unwrap_or(1);
            source.operation_yields = vec![units(100); steps.saturating_sub(1)];
            source.operation_yields.push(units(80));
        }
        let mut data = start(&plant, 2);
        let result = with_threads(&mut data, 4);
        items += check_differences(&result);
        for trial in result.cases.iter().flat_map(|case| case.trials()) {
            sums.cause_lot_size += trial.cause_lot_size.abs();
            sums.cause_run_time += trial.cause_run_time.abs();
            sums.cause_material += trial.cause_material.abs();
            sums.cause_scrap += trial.cause_scrap.abs();
            sums.loss_value += trial.loss_value;
        }
    }
    assert!(items > 100, "{items} items");
    let used = [
        sums.cause_lot_size,
        sums.cause_run_time,
        sums.cause_material,
        sums.cause_scrap,
    ];
    assert!(used.iter().all(|sum| *sum > Decimal::ONE), "{sums:?}");
}

#[test]
fn row_31_a_second_source_with_another_yield_and_two_levels() {
    let mut b = PlantBuilder::new(60);
    let [b_item, a, p] = ["B", "A", "P"].map(|name| b.item(name));
    let site = a.site_location_id.clone();
    for name in ["M1", "M2"] {
        b.station(name, &site, &[(0, DAY_S)], &[]);
    }
    let work = |station: &str, setup_s, rate: i64| {
        let mut row = step(10, station, setup_s, 0);
        row.run_duration = RunDuration::RatePerHour(units(rate));
        vec![row]
    };
    b.make(&a, 0, work("M1", 1_800, 20), &[(&p, units(2), 0)]);
    let parts = [(&a, units(1), 0), (&p, units(3), 0)];
    b.make(&b_item, 6, work("M1", 3_600, 10), &parts);
    b.make(&b_item, 0, work("M2", 3_600, 8), &parts);
    b.catalog.buy(&p, 0);
    let sales = [(8, 1), (3, 5), (20, 14)];
    let sales = sales.iter().enumerate();
    let mut plant = b.build(Opening {
        stock: vec![(a.clone(), units(4)), (p.clone(), units(30))],
        sales: sales
            .map(|(n, (quantity, day))| sale(&n.to_string(), &b_item, units(*quantity), *day))
            .collect(),
        ..Opening::default()
    });
    let mut of_b = 0;
    for source in &mut plant.catalog.sources {
        if source.source_type == SourceType::Make {
            source.order_multiple = Some(Decimal::ONE);
            source.operation_yields = vec![units(95)];
            if source.item_id == b_item.item_id {
                of_b += 1;
                source.priority = of_b;
                source.operation_yields = vec![units(if of_b == 1 { 90 } else { 80 })];
            }
        }
    }
    let settings = settings(20, &["base"]);
    let basis = plant.costs(&settings);
    let mut data = plant.start(settings, basis);
    let result = with_threads(&mut data, 1);
    assert_eq!(check_differences(&result), 3);
    let values = &result.cases[0].trials()[0];
    assert_eq!((values.lines_due, values.lines_not_shipped), (3, 0));
    // The slow source is the preferred one. The first two sales need the fast one.
    assert!(!values.cause_source.is_zero(), "{values:?}");
    assert!(!values.cause_lot_size.is_zero(), "{values:?}");
    let cost = result
        .item_costs
        .iter()
        .find(|row| row.item_id == b_item.item_id);
    let cost = cost.unwrap();
    // Started units: 10 and 4 at 80 percent, then 22 at 90 percent.
    assert_eq!(cost.units, units(8) + decimal("3.2") + decimal("19.8"));
    // The opening stock of A has another value than the lots that follow.
    assert!(!cost.cause_parts_cost.is_zero(), "{cost:?}");
}

/// One station, one level and three sales of one unit on days 2, 4 and 6.
fn three_sales() -> Plant {
    let mut b = PlantBuilder::new(60);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, &[(0, DAY_S)], &[]);
    let mut row = step(10, "M1", 2 * 3_600, 0);
    row.run_duration = RunDuration::RatePerHour(Decimal::ONE);
    b.make(&a, 1, vec![row], &[(&p, units(1), 0)]);
    b.catalog.buy(&p, 9);
    let sales = [2, 4, 6].map(|day| sale(&day.to_string(), &a, 1, day));
    b.build(Opening {
        stock: vec![(p, units(3))],
        sales: sales.to_vec(),
        ..Opening::default()
    })
}

#[test]
fn row_33_a_pooled_policy_has_fewer_setup_hours_and_more_stock() {
    let plant = three_sales();
    let settings = settings(8, &["base", "combine 7"]);
    let mut input = CostInput::default();
    input.unit_costs.insert(ExtKey("P".into()), units(3));
    let rate = Rate {
        labor: Some(units(40)),
        overhead: Some(units(60)),
    };
    input.rates.insert(ExtKey("M1".into()), rate);
    let make = plant.catalog.sources.iter();
    let make = make.filter(|s| s.source_type == SourceType::Make);
    input
        .standard_lots
        .extend(make.map(|s| (s.id.clone(), units(2))));
    let basis = plant.costs_from(&settings, input);
    let mut data = plant.start(settings, basis);
    let mut pooled = (*data.bases[0]).clone();
    for policy in &mut pooled.snapshot.policies {
        if policy.item_id.0 == "A" {
            policy.combine_days = 7;
        }
    }
    data.bases.push(Arc::new(pooled));
    data.cases[1].base = 1;

    let result = with_threads(&mut data, 2);
    let [base, pooled] = [0, 1].map(|index| &result.cases[index].trials()[0]);
    // One lot of 2 + 1 hours on days 1, 3 and 5, or one of 2 + 3 hours on day 1.
    assert_eq!((base.setup_hours, base.run_hours), (units(6), units(3)));
    assert_eq!((pooled.setup_hours, pooled.run_hours), (units(2), units(3)));
    assert_eq!((base.lines_on_time, pooled.lines_on_time), (3, 3));
    // One unit costs 3 + (2 / 2 + 1) * 100 = 203. The run has 192 hours.
    // Base: three times 21 hours. Pooled: 3 * 19 + 2 * 48 + 1 * 48 hours.
    let average = |unit_hours: i64, cost: i64| units(unit_hours * cost) / units(192);
    assert_eq!(base.finished_value_avg, average(63, 203));
    assert_eq!(pooled.finished_value_avg, average(201, 203));
    // The parts leave the stock on days 1, 3 and 5, or all on day 1.
    assert_eq!(base.purchased_value_avg, average(216, 3));
    assert_eq!(pooled.purchased_value_avg, average(72, 3));
    assert!(pooled.stock_value_avg > base.stock_value_avg);
    assert_eq!(base.finished_value_max, units(203));
    assert_eq!(pooled.finished_value_max, units(609));
    assert_eq!(base.cause_lot_size, units(300));
    assert_eq!(pooled.cause_lot_size, units(-100));
}

/// Makes the plans of a case on these days fail in every trial.
fn remove_horizons(data: &mut StartData, case: usize, days: std::ops::Range<u32>) {
    let horizons = Arc::make_mut(&mut data.cases[case].horizons);
    for day in days {
        horizons.remove(&date(day));
    }
}

/// Counts the plans and the trials as the progress of a run does.
#[derive(Default)]
struct Count {
    made: AtomicU64,
    skipped: AtomicU64,
    done: AtomicU32,
    without_result: AtomicU32,
}

impl RunWatch for Count {
    fn stage(&self, _: TrialId, _: NaiveDate, stage: Stage<'_>) {
        if matches!(stage, Stage::Factory(_)) {
            self.made.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn trial_done(&self, _: TrialId) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    fn trial_skipped(&self, _: TrialId, plans: u64) {
        self.skipped.fetch_add(plans, Ordering::Relaxed);
        self.without_result.fetch_add(1, Ordering::Relaxed);
    }
}

// Test 8 of the order.
#[test]
fn a_failed_policy_leaves_the_results_of_the_others() {
    let mut data = start(&plant(3).0, 4);
    let complete = with_threads(&mut data, 4);
    // The second policy makes a plan every third day, so its second plan fails.
    remove_horizons(&mut data, 1, 3..DAYS);
    let mut results = Vec::new();
    for threads in [1, 8] {
        data.settings.threads = Some(threads);
        let count = Count::default();
        let result = run(&data, &count).unwrap();
        validate(&result).unwrap();
        let message = result.cases[1].outcome.as_ref().unwrap_err();
        assert!(
            message.starts_with("trial 1, plan of 2026-01-08: invalid data setup: "),
            "{message}"
        );
        for policy in [0, 2] {
            assert_eq!(result.cases[policy], complete.cases[policy]);
        }
        let costs = complete.item_costs.iter();
        let costs: Vec<_> = costs.filter(|cost| cost.policy_number != 2).collect();
        assert_eq!(result.item_costs.iter().collect::<Vec<_>>(), costs);
        // The progress ends at the total, also with the plans that nobody made.
        let [made, skipped] = [&count.made, &count.skipped].map(|n| n.load(Ordering::Relaxed));
        assert_eq!(made + skipped, data.settings.replans().unwrap());
        assert!(skipped >= 4 * 3, "{skipped}");
        assert_eq!(count.done.load(Ordering::Relaxed), 8);
        assert_eq!(count.without_result.load(Ordering::Relaxed), 4);
        results.push(result);
    }
    assert_eq!(results[0], results[1]);
}

#[test]
fn a_failure_of_the_first_policy_in_any_condition_fails_the_run() {
    let mut data = with_conditions(&plant(3).0, &["today", "later"], all_variants());
    remove_horizons(&mut data, 1, 6..DAYS);
    remove_horizons(&mut data, 2, 0..DAYS);
    for threads in [1, 8] {
        data.settings.threads = Some(threads);
        let text = run(&data, &NoRunWatch).unwrap_err().to_string();
        let start = "policy \"daily\", condition \"later\", trial 1, plan of 2026-01-11: ";
        assert!(text.starts_with(start), "{text}");
    }
}

#[test]
fn the_first_failure_names_its_policy_trial_and_date() {
    let mut data = start(&plant(3).0, 4);
    // The first policy fails on its fourth plan, the third one at once.
    for (policy, days) in [(0, 3..DAYS), (2, 0..DAYS)] {
        remove_horizons(&mut data, policy, days);
    }
    for threads in [1, 2, 8] {
        data.settings.threads = Some(threads);
        for _ in 0..5 {
            let error = run(&data, &NoRunWatch).unwrap_err();
            assert!(error.is_invalid_start(), "{error}");
            let text = error.to_string();
            assert!(
                text.starts_with("policy \"daily\", trial 1, plan of 2026-01-08: "),
                "{text}"
            );
        }
    }
}

/// Stops the run after some plans.
struct Limit {
    plans: AtomicU32,
    limit: u32,
    trials: AtomicU32,
}

impl RunWatch for Limit {
    fn is_stopped(&self) -> bool {
        self.plans.load(Ordering::Relaxed) >= self.limit
    }

    fn stage(&self, _: TrialId, _: NaiveDate, stage: Stage<'_>) {
        if matches!(stage, Stage::Factory(_)) {
            self.plans.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn trial_done(&self, _: TrialId) {
        self.trials.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn a_stopped_run_ends_before_the_next_plan_of_each_thread() {
    let mut data = start(&plant(1).0, 4);
    data.settings.threads = Some(4);
    let watch = |limit| Limit {
        plans: AtomicU32::new(0),
        limit,
        trials: AtomicU32::new(0),
    };
    let all = watch(u32::MAX);
    run(&data, &all).unwrap();
    let plans = u32::try_from(data.settings.replans().unwrap()).unwrap();
    assert_eq!(all.plans.load(Ordering::Relaxed), plans);
    assert_eq!(all.trials.load(Ordering::Relaxed), 12);

    let some = watch(20);
    let error = run(&data, &some).unwrap_err();
    assert!(error.is_stopped(), "{error}");
    assert!((20..24).contains(&some.plans.load(Ordering::Relaxed)));
}

/// Panics at the first plan of some policies and trials, as after a program error.
struct Broken;

impl RunWatch for Broken {
    #[expect(clippy::panic, reason = "the test needs a program error")]
    fn stage(&self, trial: TrialId, date: NaiveDate, stage: Stage<'_>) {
        if trial
            >= (TrialId {
                case: Case {
                    policy: 1,
                    condition: 0,
                },
                trial: 2,
            })
            && date == sim_core::fixture::date(3)
            && matches!(stage, Stage::Mrp(_))
        {
            panic!("the balance of trial {} is impossible", trial.trial);
        }
    }
}

#[test]
fn a_program_error_keeps_its_text_and_names_its_trial() {
    let mut data = start(&plant(1).0, 3);
    for threads in [1, 8] {
        data.settings.threads = Some(threads);
        let panic = std::panic::catch_unwind(|| run(&data, &Broken)).unwrap_err();
        let text = panic.downcast::<String>().unwrap();
        assert_eq!(
            *text,
            "policy \"every third day\", trial 2, plan of 2026-01-08: \
             the balance of trial 2 is impossible"
        );
    }
}

/// Panics when the scheduler begins on this day.
struct OnSchedule(u32);

impl RunWatch for OnSchedule {
    #[expect(clippy::panic, reason = "the test needs a program error")]
    fn stage(&self, _: TrialId, date: NaiveDate, stage: Stage<'_>) {
        if date == sim_core::fixture::date(self.0) && matches!(stage, Stage::ScheduleInput) {
            panic!("no place");
        }
    }
}

#[test]
fn an_error_on_a_day_without_a_plan_names_the_schedule() {
    let mut data = start(&plant(1).0, 1);
    data.settings.threads = Some(1);
    data.settings.policies.truncate(1);
    data.cases.truncate(1);
    let policy = &mut data.settings.policies[0];
    (policy.replan_days, policy.schedule_days) = (3, Some(1));
    // The plan of day 3 has a schedule too, and day 4 has only a schedule.
    for (day, name) in [(3, "plan of 2026-01-08"), (4, "schedule of 2026-01-09")] {
        let run = std::panic::AssertUnwindSafe(|| run(&data, &OnSchedule(day)));
        let text = std::panic::catch_unwind(run).unwrap_err();
        let text = text.downcast::<String>().unwrap();
        assert!(
            text.contains(&format!("trial 1, {name}: no place")),
            "{text}"
        );
    }
}

#[test]
fn every_policy_needs_its_inputs() {
    let mut data = start(&plant(1).0, 1);
    data.settings.policies.push(Policy::new("more"));
    let error = run(&data, &NoRunWatch).unwrap_err();
    assert!(error.is_invalid_start(), "{error}");
}

#[test]
fn stored_values_and_hours_agree_with_the_load() {
    let mut data = start(&plant(5).0, 1);
    let result = with_threads(&mut data, 1);
    let trial = &result.cases[0].trials()[0];
    let hours: Decimal = trial
        .work_centers
        .iter()
        .map(|row| row.setup_hours + row.run_hours)
        .sum();
    let limit = decimal("0.00001");
    assert!((hours - round_stored(trial.setup_hours + trial.run_hours)).abs() < limit);
    let names: BTreeSet<_> = trial
        .work_centers
        .iter()
        .map(|row| &row.work_center_id)
        .collect();
    assert_eq!(names.len(), 3);
}

/// The start of a run with these conditions and these events.
fn with_conditions(plant: &Plant, names: &[&str], variants: EventVariants) -> StartData {
    let mut settings = start(plant, 3).settings;
    settings.conditions = names.iter().map(|name| Condition::new(*name)).collect();
    settings.event_variants = variants;
    make_matrix(&mut settings);
    let basis = plant.costs(&settings);
    plant.start(settings, basis)
}

// Test 9 of the order for the second dimension.
#[test]
fn equal_conditions_give_the_results_of_a_run_without_conditions() {
    for seed in 0..4 {
        let plant = plant(seed).0;
        let plain = with_threads(&mut start(&plant, 3), 4);
        let mut data = with_conditions(&plant, &["one", "two"], all_variants());
        let both = with_threads(&mut data, 4);
        assert_eq!(both, with_threads(&mut data, 1), "plant {seed}");
        let order: Vec<_> = both.cases.iter().map(|row| row.case).collect();
        assert!(order.is_sorted() && order.len() == 6);
        for row in &both.cases {
            let expected = &plain.cases[row.case.policy];
            assert_eq!(row.policy, expected.policy);
            assert_eq!(
                row.outcome, expected.outcome,
                "plant {seed}, {:?}",
                row.case
            );
        }
        for number in [1, 2] {
            let rows = both.item_costs.iter();
            let rows = rows.filter(|cost| cost.condition_number == number);
            let mut rows: Vec<_> = rows.cloned().collect();
            for row in &mut rows {
                row.condition_number = 1;
            }
            assert_eq!(rows, plain.item_costs, "plant {seed}, condition {number}");
        }
    }
}

#[test]
fn a_variant_gives_the_results_of_a_run_with_only_this_variant() {
    let plant = plant(1).0;
    let mut variants = all_variants();
    let slow = Range::normal(units(20), units(60));
    variants.run_time_pct.push(slow);
    let names = [
        "Random run time: -50 to +50 %",
        "Random run time: +20 to +60 %",
    ];
    let both = with_threads(&mut with_conditions(&plant, &["stored data"], variants), 4);
    let trials = by_name(&both);
    let mut slow_only = all_variants();
    slow_only.run_time_pct = vec![slow];
    for (name, variants) in names.into_iter().zip([all_variants(), slow_only]) {
        let one = with_threads(&mut with_conditions(&plant, &["one"], variants), 4);
        for row in &one.cases {
            assert_eq!(trials[&(&*row.policy, name)], row.trials(), "{name}");
        }
    }
    let of = |name| trials[&("daily", name)];
    assert_ne!(of(names[0]), of(names[1]));
}

#[test]
fn a_run_needs_the_matrix_of_its_events() {
    let mut data = start(&plant(1).0, 1);
    data.settings.conditions = vec![Condition::new("today")];
    let error = run(&data, &NoRunWatch).unwrap_err();
    assert!(error.is_invalid_start(), "{error}");
}

/// A run with the setting for short production, without it and from before it. All three see
/// the same loss of each job.
#[test]
fn short_production_changes_only_the_runs_with_lost_units() {
    let policies = |variants: EventVariants| {
        let mut settings = settings(DAYS - 2, &["short", "waits", "old"]);
        settings.warm_up_days = 2;
        settings.trials = 3;
        settings.seed = 9;
        settings.event_variants = variants;
        make_matrix(&mut settings);
        settings.policies[0].allow_short_production = Some(true);
        settings.policies[1].allow_short_production = Some(false);
        settings
    };
    let calm = || EventVariants {
        random_scrap_pct: Vec::new(),
        variable_consumption_pct: Vec::new(),
        ..all_variants()
    };
    let (mut short_orders, mut waiting_orders) = (0, 0);
    for seed in 0..3 {
        let (mut plant, _) = plant(seed);
        let events = common::random_plant::stress(&mut plant);
        for losses in [false, true] {
            let settings = policies(if losses {
                EventVariants {
                    random_scrap_pct: events.random_scrap_pct.into_iter().collect(),
                    ..all_variants()
                }
            } else {
                calm()
            });
            let basis = plant.costs(&settings);
            let mut data = plant.start(settings, basis);
            let result = with_threads(&mut data, 1);
            assert_eq!(result, with_threads(&mut data, 3), "{seed}");
            let trials = |policy: usize| result.cases[policy].trials();
            let reduced = |policy| {
                let rows = trials(policy).iter();
                rows.map(|row| row.reduced_orders.unwrap()).sum::<u32>()
            };
            assert_eq!(trials(1), trials(2), "{seed}");
            if losses {
                short_orders += reduced(0);
                waiting_orders += reduced(1);
            } else {
                assert_eq!(trials(0), trials(1), "{seed}");
                assert_eq!(reduced(0), 0, "{seed}");
            }
        }
    }
    println!("{short_orders} smaller orders with short production, {waiting_orders} without it");
    assert!(waiting_orders > 20 && short_orders > waiting_orders);
}

#[test]
fn a_failure_names_its_condition_if_the_run_has_several() {
    let mut data = with_conditions(&plant(3).0, &["today", "later"], all_variants());
    // Later cases fail too, but the first policy comes first in every condition.
    for case in [1, 2, 5] {
        Arc::make_mut(&mut data.cases[case].horizons).clear();
    }
    for threads in [1, 8] {
        data.settings.threads = Some(threads);
        let text = run(&data, &NoRunWatch).unwrap_err().to_string();
        let start = "policy \"daily\", condition \"later\", trial 1, plan of 2026-01-05: ";
        assert!(text.starts_with(start), "{text}");
    }
}

#[test]
fn every_condition_needs_its_start_data() {
    let mut data = start(&plant(1).0, 1);
    data.settings.conditions.push(Condition::new("more"));
    let error = run(&data, &NoRunWatch).unwrap_err();
    assert!(error.is_invalid_start(), "{error}");

    let mut data = start(&plant(1).0, 1);
    data.conditions.clear();
    let error = run(&data, &NoRunWatch).unwrap_err();
    assert!(error.is_invalid_start(), "{error}");
}

/// Holds the first trial until all others have ended.
#[derive(Default)]
struct FirstIsLast {
    done: AtomicU32,
}

impl RunWatch for FirstIsLast {
    fn stage(&self, trial: TrialId, _: NaiveDate, _: Stage<'_>) {
        let start = std::time::Instant::now();
        while trial.trial == 1
            && self.done.load(Ordering::Relaxed) < 7
            && start.elapsed().as_secs() < 20
        {
            std::thread::yield_now();
        }
    }

    fn trial_done(&self, _: TrialId) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn a_sum_that_overflows_names_its_trial_for_every_number_of_threads() {
    let mut b = PlantBuilder::new(60);
    let p = b.item("P");
    b.catalog.buy(&p, 0);
    let many = decimal("30000000000000000000000000000");
    let plant = b.build(Opening {
        sales: vec![sale("1", &p, many, 1)],
        ..Opening::default()
    });
    let mut settings = settings(8, &["x"]);
    settings.trials = 8;
    // The checks add up the planned units of all plans, so a trial has only one plan.
    for policy in &mut settings.policies {
        policy.replan_days = 8;
    }
    let mut input = CostInput::default();
    input
        .unit_costs
        .insert(ExtKey("P".into()), decimal("0.0001"));
    let basis = plant.costs_from(&settings, input);
    let mut data = plant.start(settings, basis);
    // Two trials fit into the sum, and the third one does not.
    let expected = "policy \"x\", trial 3, plan of 2026-01-05: ";
    data.settings.threads = Some(1);
    let text = run(&data, &NoRunWatch).unwrap_err().to_string();
    assert!(text.starts_with(expected), "{text}");
    data.settings.threads = Some(8);
    let text = run(&data, &FirstIsLast::default()).unwrap_err().to_string();
    assert!(text.starts_with(expected), "{text}");
}

/// Two policies. The sum of the second one overflows in the third of eight trials.
fn overflow() -> StartData {
    let mut b = PlantBuilder::new(60);
    let p = b.item("P");
    b.catalog.buy(&p, 0);
    let opening = |quantity| Opening {
        sales: vec![sale("1", &p, quantity, 1)],
        ..Opening::default()
    };
    let small = opening(units(1));
    let large = opening(decimal("30000000000000000000000000000"));
    let plant = b.build(large);
    let mut settings = settings(8, &["small", "large"]);
    settings.trials = 8;
    // The checks add up the planned units of all plans, so a trial has only one plan.
    for policy in &mut settings.policies {
        policy.replan_days = 8;
    }
    let mut input = CostInput::default();
    input
        .unit_costs
        .insert(ExtKey("P".into()), decimal("0.0001"));
    let basis = plant.costs_from(&settings, input);
    let mut data = plant.start(settings, basis);
    let mut first = PlanningInputs::clone(&data.bases[0]);
    first.sales[0].quantity = units(1);
    first.opening.sales = small.sales;
    data.bases.push(Arc::new(first));
    data.cases[0].base = 1;
    data
}

/// Panics in some trials of the second policy. One thread holds the first trial of it.
struct Panics {
    trials: &'static [u32],
    held: AtomicU32,
}

impl RunWatch for Panics {
    #[expect(clippy::panic, reason = "the test needs a program error")]
    fn stage(&self, trial: TrialId, _: NaiveDate, _: Stage<'_>) {
        if trial.case.policy == 0 {
            return;
        }
        if self.trials.contains(&trial.trial) {
            self.held.fetch_add(1, Ordering::Relaxed);
            panic!("the balance of trial {} is impossible", trial.trial);
        }
        // With several threads, the panic is then always earlier than the first sum.
        let start = std::time::Instant::now();
        while trial.trial == 1
            && self.held.load(Ordering::Relaxed) == 0
            && start.elapsed().as_secs() < 20
        {
            std::thread::yield_now();
        }
    }
}

#[test]
fn a_panic_after_a_failed_trial_of_the_same_case_does_not_count() {
    let mut data = overflow();
    let watch = |trials, held| Panics {
        trials,
        held: AtomicU32::new(held),
    };
    let mut results = Vec::new();
    // One thread never comes to the trial with the panic.
    for (threads, held) in [(1, 1), (8, 0)] {
        data.settings.threads = Some(threads);
        let result = run(&data, &watch(&[5], held)).unwrap();
        let message = result.cases[1].outcome.as_ref().unwrap_err();
        assert!(
            message.starts_with("trial 3, plan of 2026-01-05: "),
            "{message}"
        );
        assert_eq!(result.cases[0].trials().len(), 8);
        results.push(result);
    }
    assert_eq!(results[0], results[1]);

    // A panic before the failed trial is a program error and ends the run.
    for (threads, held) in [(1, 1), (8, 0)] {
        data.settings.threads = Some(threads);
        let watch = watch(&[2, 5], held);
        let run = std::panic::AssertUnwindSafe(|| run(&data, &watch));
        let text = std::panic::catch_unwind(run).unwrap_err();
        assert_eq!(
            *text.downcast::<String>().unwrap(),
            "policy \"large\", trial 2, plan of 2026-01-05: \
             the balance of trial 2 is impossible"
        );
    }
}

#[test]
fn a_fault_of_changed_data_fails_its_case_before_the_first_plan() {
    let mut data = with_conditions(&plant(1).0, &["today", "later"], all_variants());
    let fault = "the maximum is below the reorder point";
    data.cases[2].fault = Some(fault.into());
    let count = Count::default();
    let result = run(&data, &count).unwrap();
    assert_eq!(result.cases[2].outcome, Err(fault.to_owned()));
    assert_eq!(result.cases[3].trials().len(), 3);
    let policy = &data.settings.policies[1];
    let plans = data.settings.plans(policy) * 3;
    assert_eq!(count.skipped.load(Ordering::Relaxed), plans);

    // A fault of the first policy ends the run before any trial.
    data.cases[1].fault = Some(fault.into());
    let count = Count::default();
    let text = run(&data, &count).unwrap_err().to_string();
    let expected = "policy \"daily\", condition \"later\": invalid data setup: \
                    the maximum is below the reorder point";
    assert!(text.starts_with(expected), "{text}");
    assert_eq!(count.made.load(Ordering::Relaxed), 0);
}

#[test]
fn cases_without_a_change_share_the_stored_inputs() {
    let mut data = with_conditions(&plant(1).0, &["today", "later"], EventVariants::default());
    let shared = |data: &StartData, case: usize| {
        let inputs = data.inputs(&data.cases[case]).unwrap();
        Arc::ptr_eq(&inputs, &data.bases[0])
    };
    // Events and the notice of sales change no data.
    data.settings.conditions[1].sales_known_days = Some(Change::Set(5));
    assert!((0..6).all(|case| shared(&data, case)));
    data.settings.conditions[1].transfer_days = Some(Change::Set(5));
    let own: Vec<_> = (0..6).map(|case| !shared(&data, case)).collect();
    assert_eq!(own, [false, true, false, true, false, true]);
    data.settings.policies[0].item_settings = ItemSettings {
        safety_stock_days: Some(ByGroup::All(Change::Set(5))),
        ..ItemSettings::default()
    };
    assert!(!shared(&data, 0));
}
