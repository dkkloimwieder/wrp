//! Report values that were calculated by hand.

use std::collections::BTreeMap;

use mrp_core::ExtKey;
use rust_decimal::Decimal;
use serde_json::json;
use sim_core::charts::Charts;
use sim_core::input::Case;
use sim_core::report::{
    CaseStatistics, ExtraDays, Outcomes, Statistic, differences, mean_range, nearest_rank,
    open_line_warnings,
};
use sim_core::result::{
    CaseTrials, ItemCost, SimulationResult, TRIAL_VALUES, TrialValues, Unit, ValueType, run_cost,
    validate, work_center_hours,
};

#[expect(clippy::unwrap_used, reason = "The texts are constants of the tests.")]
fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// Returns the trials that are better, equal and worse.
fn counts(outcomes: Outcomes) -> [u32; 3] {
    [outcomes.better, outcomes.equal, outcomes.worse]
}

fn policy(name: &str, trials: Vec<TrialValues>) -> CaseTrials {
    case(name, "stored data", Ok(trials))
}

fn case(policy: &str, condition: &str, outcome: Result<Vec<TrialValues>, String>) -> CaseTrials {
    CaseTrials {
        case: Case::default(),
        policy: policy.into(),
        condition: condition.into(),
        outcome,
        item_changes: Vec::new(),
    }
}

/// Gives each row its place. The rows of one policy follow each other.
fn numbered(mut rows: Vec<CaseTrials>, conditions: usize) -> Vec<CaseTrials> {
    for (index, row) in rows.iter_mut().enumerate() {
        row.case = Case {
            policy: index / conditions,
            condition: index % conditions,
        };
    }
    rows
}

/// Calculates the statistics of completed policies in one condition.
#[expect(
    clippy::unwrap_used,
    reason = "The policies of these tests are complete."
)]
fn report(policies: &[CaseTrials]) -> Vec<CaseStatistics> {
    let reports = sim_core::report::report(&numbered(policies.to_vec(), 1));
    reports
        .into_iter()
        .map(|row| row.outcome.unwrap())
        .collect()
}

/// Lines on time, late and not shipped. Each late line is 2 days late and each open line 4 days old.
fn lines(on_time: u32, late: u32, not_shipped: u32) -> TrialValues {
    TrialValues {
        lines_due: on_time + late + not_shipped,
        lines_on_time: on_time,
        lines_late: late,
        lines_not_shipped: not_shipped,
        average_days_late: (late > 0).then(|| d("2")),
        max_days_late: (late > 0).then_some(2),
        average_age_not_shipped: (not_shipped > 0).then(|| d("4")),
        scrapped_value: Some(d("6")),
        reduced_orders: Some(7),
        ..TrialValues::default()
    }
}

fn several(values: [&str; 4], trials_with_value: usize) -> Statistic {
    let [mean, p10, p50, p90] = values.map(|value| Some(d(value)));
    Statistic::Several {
        mean,
        p10,
        p50,
        p90,
        trials_with_value,
    }
}

fn result(policies: Vec<CaseTrials>, item_costs: Vec<ItemCost>) -> SimulationResult {
    SimulationResult {
        cases: numbered(policies, 1),
        item_costs,
        charts: Charts::default(),
        warnings: Vec::new(),
    }
}

fn item(policy_number: u32) -> ItemCost {
    ItemCost {
        policy_number,
        condition_number: 1,
        item_id: ExtKey("item".into()),
        site_location_id: ExtKey("site".into()),
        units: d("4"),
        standard_cost: d("10"),
        run_cost: Some(d("11")),
        cause_lot_size: d("4"),
        cause_run_time: d("0"),
        cause_material: d("0"),
        cause_scrap: d("0"),
        cause_source: d("0"),
        cause_parts_cost: d("0"),
    }
}

#[test]
fn nearest_rank_takes_an_existing_value() {
    let values: Vec<Decimal> = (1..=20).map(Decimal::from).collect();
    // ceil(0.1 n), ceil(0.5 n) and ceil(0.9 n) by hand.
    for (n, expected) in [
        (1, [1, 1, 1]),
        (2, [1, 1, 2]),
        (3, [1, 2, 3]),
        (10, [1, 5, 9]),
        (11, [2, 6, 10]),
        (20, [2, 10, 18]),
    ] {
        let taken = [10, 50, 90].map(|percent| nearest_rank(&values[..n], percent));
        assert_eq!(taken, expected.map(Decimal::from), "{n} values");
    }
}

#[test]
fn differences_pair_the_trials() {
    let pairs = |rows: &[(&str, &str)]| rows.iter().map(|(a, b)| (d(a), d(b))).collect::<Vec<_>>();
    let found = differences(pairs(&[("0", "4"), ("2", "0"), ("3", "5")]));
    // -4, 2 and -2.
    let summary = found.summary;
    assert_eq!(
        [
            summary.mean,
            summary.min,
            summary.p50,
            summary.max,
            summary.sum
        ],
        ["-1.333333", "-4", "-2", "2", "-4"].map(|text| Some(d(text)))
    );
    assert_eq!((summary.count, found.base_total), (3, Some(d("9"))));
    let none = differences([]);
    assert_eq!((none.summary.count, none.base_total), (0, None));
}

#[test]
fn several_trials_give_mean_and_ranks() {
    // Sorted: 1, 2, 4. Mean 7 / 3.
    let trials = ["4", "1", "2"].map(|hours| TrialValues {
        setup_hours: d(hours),
        ..lines(5, 0, 0)
    });
    let reports = report(&[policy("base", trials.to_vec())]);
    assert_eq!(
        reports[0].values["setup_hours"],
        several(["2.333333", "1", "2", "4"], 3)
    );
    assert_eq!(reports[0].values["lines_due"], several(["5"; 4], 3));
    assert_eq!(reports[0].compared_with_first, None);
}

// Test 44 of the order.
#[test]
fn missed_lines_decide_and_not_late_lines() {
    // The base ships 90 lines on time and leaves 10 open. The other ships 95 on time and 5 late.
    let base = lines(90, 0, 10);
    let other = lines(95, 5, 0);
    for trial in [&base, &other] {
        assert_eq!(
            trial.lines_on_time + trial.lines_late + trial.lines_not_shipped,
            trial.lines_due
        );
    }
    let reports = report(&[
        policy("base", vec![base.clone(), base]),
        policy("other", vec![other.clone(), other]),
    ]);
    assert_eq!(reports[0].values["missed_lines"], several(["10"; 4], 2));
    assert_eq!(reports[1].values["missed_lines"], several(["5"; 4], 2));
    let compared = reports[1].compared_with_first.unwrap();
    assert_eq!(counts(compared.missed_lines), [2, 0, 0]);
}

#[test]
fn comparison_uses_the_same_trial_of_both_policies() {
    let trial = |stock: &str, setup: &str| TrialValues {
        stock_value_avg: d(stock),
        setup_hours: d(setup),
        ..lines(1, 0, 0)
    };
    // The two sets of stock values are equal, but each trial differs.
    let reports = report(&[
        policy(
            "base",
            vec![trial("1", "5"), trial("2", "5"), trial("3", "5")],
        ),
        policy(
            "other",
            vec![trial("2", "6"), trial("3", "6"), trial("1", "4.0000001")],
        ),
        policy(
            "same",
            vec![trial("1", "5.0000004"), trial("2", "5"), trial("3", "5")],
        ),
    ]);
    assert_eq!(reports[0].compared_with_first, None);
    let other = reports[1].compared_with_first.unwrap();
    assert_eq!(counts(other.missed_lines), [0, 3, 0]);
    assert_eq!(counts(other.stock_value), [1, 0, 2]);
    assert_eq!(counts(other.setup_hours), [1, 0, 2]);
    // A difference that the stored values do not have is no difference.
    let same = reports[2].compared_with_first.unwrap();
    assert_eq!(counts(same.setup_hours), [0, 3, 0]);
}

// Test 3 of the analysis of late sales.
#[test]
fn a_line_that_never_ships_counts_with_its_age() {
    let nothing = TrialValues {
        average_age_not_shipped: Some(d("9")),
        ..lines(0, 0, 3)
    };
    let late = TrialValues {
        average_days_late: Some(d("4")),
        ..lines(1, 2, 0)
    };
    // 3 and 5 days late and 20 days open.
    let both = TrialValues {
        average_age_not_shipped: Some(d("20")),
        average_days_late: Some(d("4")),
        ..lines(0, 2, 1)
    };
    // 1 / 3 day late, as the database stores it.
    let stored = TrialValues {
        average_days_late: Some(d("1.333333")),
        ..lines(0, 3, 0)
    };
    let reports = report(&[
        policy("nothing", vec![nothing]),
        policy("late", vec![late]),
        policy("both", vec![both]),
        policy("stored", vec![stored]),
        policy("on time", vec![lines(3, 0, 0)]),
    ]);
    let all = reports
        .iter()
        .map(|row| row.values["average_days_late_all"]);
    let expected = [
        Some("9"),
        Some("4"),
        Some("9.333333"),
        Some("1.333333"),
        None,
    ]
    .map(|value| Statistic::Single {
        value: value.map(d),
    });
    assert_eq!(all.collect::<Vec<_>>(), expected);
}

#[test]
fn a_comparison_gives_the_size_of_each_difference() {
    let trial = |on_time: u32, stock: &str| TrialValues {
        stock_value_avg: d(stock),
        ..lines(on_time, 100 - on_time, 0)
    };
    let trials = |on_time: [u32; 5], stock: [&str; 5]| {
        let rows = on_time.into_iter().zip(stock);
        rows.map(|(on_time, stock)| trial(on_time, stock)).collect()
    };
    let reports = report(&[
        policy("base", trials([86, 88, 87, 86, 100], ["10"; 5])),
        policy(
            "other",
            trials([90, 88, 91, 85, 100], ["9", "9", "10", "10", "12.5"]),
        ),
        policy("on time", trials([100; 5], ["10"; 5])),
    ]);
    let compared = reports[1].compared_with_first.unwrap();
    let outcomes = |[better, equal, worse]: [u32; 3], [mean, p10, p90]: [&str; 3]| Outcomes {
        better,
        equal,
        worse,
        mean: Some(d(mean)),
        p10: Some(d(p10)),
        p90: Some(d(p90)),
    };
    // 4, 0, 4, -1 and 0 more lines on time.
    assert_eq!(
        compared.lines_on_time,
        outcomes([2, 2, 1], ["1.4", "-1", "4"])
    );
    assert_eq!(
        compared.missed_lines,
        outcomes([2, 2, 1], ["-1.4", "-4", "1"])
    );
    assert_eq!(compared.lines_not_shipped, outcomes([0, 5, 0], ["0"; 3]));
    // -1, -1, 0, 0 and 2.5.
    assert_eq!(
        compared.stock_value,
        outcomes([2, 2, 1], ["0.1", "-1", "2.5"])
    );
    // Each late line has 2 days late. A trial with all lines on time counts as 0 days.
    let on_time = reports[2].compared_with_first.unwrap();
    assert_eq!(
        on_time.average_days_late_all,
        outcomes([4, 1, 0], ["-1.6", "-2", "0"])
    );
}

#[test]
fn one_trial_gives_only_values() {
    let reports = report(&[
        policy("base", vec![lines(3, 0, 1)]),
        policy("other", vec![lines(4, 0, 0)]),
    ]);
    assert_eq!(
        reports[1].values["lines_on_time"],
        Statistic::Single {
            value: Some(d("4"))
        }
    );
    assert_eq!(reports[1].compared_with_first, None);
    let shown = serde_json::to_value(&reports[0]).unwrap();
    assert_eq!(shown["values"]["missed_lines"], json!({"value": "1"}));
    assert_eq!(shown["values"]["average_days_late"], json!({"value": null}));
}

#[test]
fn trials_without_a_value_do_not_count() {
    // Only trial 2 has a late line. No trial has an open line.
    let reports = report(&[policy(
        "base",
        vec![lines(4, 0, 0), lines(3, 1, 0), lines(4, 0, 0)],
    )]);
    assert_eq!(reports[0].values["average_days_late"], several(["2"; 4], 1));
    let shown = serde_json::to_value(reports[0].values["average_age_not_shipped"]).unwrap();
    assert_eq!(
        shown,
        json!({"mean": null, "p10": null, "p50": null, "p90": null, "trials_with_value": 0})
    );
}

#[test]
fn each_work_center_has_its_own_statistics() {
    let trial = |press: &str, saw: &str| TrialValues {
        work_centers: [("saw", saw, "0"), ("press", press, "50")]
            .map(|(id, setup, open)| {
                work_center_hours(ExtKey(id.into()), d(setup), d("1"), d("0"), d(open))
            })
            .to_vec(),
        ..lines(1, 0, 0)
    };
    let reports = report(&[policy("base", vec![trial("4", "0"), trial("9", "0")])]);
    assert_eq!(reports[0].work_centers.len(), 2);
    let (press, saw) = (&reports[0].work_centers[0], &reports[0].work_centers[1]);
    assert_eq!(press.work_center_id.0, "press");
    // Loads 5 / 50 and 10 / 50.
    assert_eq!(
        press.values["load_pct"],
        several(["15", "10", "10", "20"], 2)
    );
    assert_eq!(
        press.values["setup_hours"],
        several(["6.5", "4", "4", "9"], 2)
    );
    let shown = serde_json::to_value(saw).unwrap();
    assert_eq!(shown["work_center_id"], "saw");
    assert_eq!(shown["load_pct"]["mean"], json!(null));
    assert_eq!(shown["run_hours"]["mean"], "1");
}

#[test]
fn each_value_has_a_type_and_a_unit() {
    let shown = serde_json::to_value(TRIAL_VALUES).unwrap();
    assert_eq!(
        shown[0],
        json!({"name": "lines_due", "value_type": "integer", "unit": "lines"})
    );
    let info = |name: &str| {
        let info = TRIAL_VALUES.iter().find(|info| info.name == name).unwrap();
        (info.value_type, info.unit)
    };
    assert_eq!(info("max_days_late"), (ValueType::Integer, Unit::Days));
    assert_eq!(info("average_days_late"), (ValueType::Decimal, Unit::Days));
    assert_eq!(info("loss_value"), (ValueType::Decimal, Unit::Money));
    assert_eq!(info("stop_hours"), (ValueType::Decimal, Unit::Hours));
    assert_eq!(info("scrapped_value"), (ValueType::Decimal, Unit::Money));
    assert_eq!(info("reduced_orders"), (ValueType::Integer, Unit::Orders));
    assert_eq!(serde_json::to_value(Unit::Orders).unwrap(), "orders");
}

#[test]
fn a_run_from_before_the_scrap_has_no_value_and_not_zero() {
    let old = TrialValues {
        scrapped_value: None,
        reduced_orders: None,
        ..lines(1, 0, 0)
    };
    let reports = report(&[policy("old", vec![old.clone()])]);
    for name in ["scrapped_value", "reduced_orders"] {
        assert_eq!(
            reports[0].values[name],
            Statistic::Single { value: None },
            "{name}"
        );
    }
    let mixed = report(&[policy("mixed", vec![old, lines(1, 0, 0)])]);
    assert_eq!(mixed[0].values["scrapped_value"], several(["6"; 4], 1));
    assert_eq!(mixed[0].values["reduced_orders"], several(["7"; 4], 1));
}

#[test]
fn each_name_reads_its_own_field() {
    // Each field has another number, in falling order of the names.
    let mut fields = serde_json::to_value(lines(1, 1, 1)).unwrap();
    let fields = fields.as_object_mut().unwrap();
    assert!(fields.remove("work_centers").is_some());
    // The report of the extra days is not a statistic.
    assert!(fields.remove("extra_days").is_some());
    let mut expected = BTreeMap::new();
    for (index, (name, value)) in fields.iter_mut().enumerate() {
        let number = 100 - index;
        *value = if value.is_number() {
            json!(number)
        } else {
            json!(number.to_string())
        };
        expected.insert(name.clone(), Decimal::from(number));
    }
    // lines_due, lines_late, lines_not_shipped and lines_on_time follow each other.
    expected.insert("missed_lines".into(), d("3"));
    let days = |average, lines| expected[average] * expected[lines];
    let days = days("average_days_late", "lines_late")
        + days("average_age_not_shipped", "lines_not_shipped");
    let all = days / (expected["lines_late"] + expected["lines_not_shipped"]);
    expected.insert(
        "average_days_late_all".into(),
        sim_core::result::round_stored(all),
    );
    let mut complete = json!(fields);
    complete["work_centers"] = json!([]);
    let trial: TrialValues = serde_json::from_value(complete).unwrap();
    let read: BTreeMap<_, _> = TRIAL_VALUES
        .iter()
        .map(|info| (info.name.to_owned(), info.read(&trial).unwrap()))
        .collect();
    assert_eq!(read, expected);
    assert_eq!(TRIAL_VALUES.len(), expected.len());
}

#[test]
fn extra_days_have_a_mean_and_a_maximum_for_each_policy() {
    let trial = |days, open| TrialValues {
        extra_days: days,
        ..lines(5, 0, open)
    };
    let mixed = [trial(Some(180), 3), trial(Some(180), 1), trial(Some(7), 0)];
    let old = [trial(None, 3), trial(None, 0), trial(None, 0)];
    let stopped = [trial(Some(0), 2), trial(Some(0), 0), trial(Some(0), 0)];
    let policies = [
        policy("mixed", mixed.to_vec()),
        policy("old", old.to_vec()),
        policy("stopped", stopped.to_vec()),
    ];
    let reports = report(&policies);
    let expected = ExtraDays {
        mean: d("122.333333"),
        max: 180,
        open_lines_mean: d("1.333333"),
        open_lines_max: 3,
    };
    assert_eq!(reports[0].extra_days, Some(expected));
    // A run from before the extra days has no number.
    assert_eq!(reports[1].extra_days, None);
    assert_eq!(reports[2].extra_days.unwrap().max, 0);
    // Only a line that waited for all extra days is worth a warning.
    assert_eq!(
        open_line_warnings(&policies),
        [
            "Policy mixed: 3 sales lines were still not shipped after 180 extra days \
          in the worst trial. 2 of 3 trials had an open line."
        ]
    );
    // With several conditions the text names the condition. A failed case has no text.
    let rows = numbered(
        vec![
            case("base", "today", Ok(vec![trial(Some(1), 1)])),
            case("base", "slow", Err("no plan".into())),
        ],
        2,
    );
    assert_eq!(
        open_line_warnings(&rows),
        ["Policy base, condition today: 1 sales line was still not shipped after 1 extra day."]
    );
}

#[test]
fn load_is_setup_and_run_against_open_hours() {
    let id = ExtKey("press".into());
    // (10 + 65) / 120 = 62.5 percent. The 7 stop hours do not count.
    let hours = work_center_hours(id.clone(), d("10"), d("65"), d("7"), d("120"));
    assert_eq!(hours.load_pct, Some(d("62.5")));
    let closed = work_center_hours(id, d("0"), d("0"), d("0"), d("0"));
    assert_eq!(closed.load_pct, None);
}

#[test]
fn run_cost_includes_losses_and_needs_units() {
    // A good job costs 90 and a job without good units 10. 100 / 8 units = 12.5.
    assert_eq!(run_cost(d("90") + d("10"), d("8")), Some(d("12.5")));
    assert_eq!(run_cost(d("10"), d("0")), None);
    assert_eq!(run_cost(d("10"), d("0.0000004")), None);
}

#[test]
fn faults_name_the_policy_and_the_trial() {
    let good = lines(4, 1, 1);
    let valid = result(vec![policy("base", vec![good.clone()])], vec![item(1)]);
    validate(&valid).unwrap();

    let fault = |policies, items, expected: &str| {
        let error = validate(&result(policies, items)).unwrap_err();
        assert!(error.is_invalid_result());
        assert!(error.to_string().contains(expected), "{error}");
    };
    let one = |trial: TrialValues| vec![policy("base", vec![good.clone(), trial])];
    fault(vec![], vec![], "no policy");
    fault(vec![policy(" ", vec![good.clone()])], vec![], "no name");
    fault(vec![policy("base", vec![])], vec![], "no trial");
    let twin = policy("base", vec![good.clone()]);
    fault(vec![twin.clone(), twin.clone()], vec![], "twice");
    fault(
        vec![twin.clone(), policy("other", vec![good.clone(); 2])],
        vec![],
        "\"other\" has 2 trials",
    );
    fault(
        one(TrialValues {
            lines_due: 7,
            ..good.clone()
        }),
        vec![],
        "policy \"base\", trial 2: 4 on time, 1 late and 1 not shipped",
    );
    fault(
        one(TrialValues {
            max_days_late: None,
            ..good.clone()
        }),
        vec![],
        "max_days_late",
    );
    fault(
        one(TrialValues {
            loss_value: d("999999999999999999.9999995"),
            ..good.clone()
        }),
        vec![],
        "loss_value",
    );
    fault(
        one(TrialValues {
            scrapped_value: Some(d("-0.000001")),
            ..good.clone()
        }),
        vec![],
        "trial 2: scrapped_value -0.000001 is negative",
    );
    fault(
        one(TrialValues {
            reduced_orders: Some(u32::MAX),
            ..good.clone()
        }),
        vec![],
        "reduced_orders 4294967295 is too large",
    );
    let press = work_center_hours(ExtKey("press".into()), d("1"), d("1"), d("0"), d("8"));
    fault(
        one(TrialValues {
            work_centers: vec![press.clone()],
            ..good.clone()
        }),
        vec![],
        "trial 2: the work centers differ",
    );
    fault(
        one(TrialValues {
            work_centers: vec![press.clone(), press],
            ..good.clone()
        }),
        vec![],
        "a work center occurs twice",
    );
    fault(vec![twin.clone()], vec![item(2)], "no completed case");
    fault(vec![twin.clone()], vec![item(0)], "no completed case");
    fault(vec![twin.clone()], vec![item(1), item(1)], "twice");
    let no_units = ItemCost {
        units: d("0"),
        ..item(1)
    };
    fault(vec![twin], vec![no_units], "run cost");
}

#[test]
fn a_policy_is_compared_only_in_the_same_condition() {
    let missed = |numbers: [u32; 2]| Ok(numbers.map(|n| lines(10 - n, 0, n)).to_vec());
    let rows = numbered(
        vec![
            case("base", "today", missed([4, 4])),
            case("base", "slow", missed([8, 8])),
            case("other", "today", missed([5, 5])),
            case("other", "slow", missed([5, 8])),
        ],
        2,
    );
    let compared: Vec<_> = sim_core::report::report(&rows)
        .into_iter()
        .map(|row| row.outcome.unwrap().compared_with_first)
        .collect();
    assert_eq!(compared[..2], [None, None]);
    let [today, slow] = [2, 3].map(|index| compared[index].unwrap().missed_lines);
    assert_eq!(counts(today), [0, 0, 2]);
    assert_eq!(counts(slow), [1, 1, 0]);
}

#[test]
fn a_failed_case_has_a_message_and_no_statistics() {
    let trials = || Ok(vec![lines(1, 0, 0); 2]);
    let rows = numbered(
        vec![
            case("base", "today", trials()),
            case("base", "slow", Err("no plan".into())),
            case("other", "today", Err("too many lots".into())),
            case("other", "slow", trials()),
        ],
        2,
    );
    let mut complete = SimulationResult {
        cases: rows.clone(),
        item_costs: vec![item(1)],
        charts: Charts::default(),
        warnings: Vec::new(),
    };
    validate(&complete).unwrap();
    // Policy 2 in condition 1 failed, so it has no cost.
    complete.item_costs = vec![item(2)];
    let error = validate(&complete).unwrap_err().to_string();
    assert!(error.contains("no completed case"), "{error}");

    let reports = sim_core::report::report(&rows);
    let messages: Vec<_> = reports
        .iter()
        .map(|row| row.outcome.as_ref().err())
        .collect();
    let failed = ["no plan", "too many lots"].map(String::from);
    assert_eq!(messages, [None, Some(&failed[0]), Some(&failed[1]), None]);
    // The first policy has no trial to compare with in the second condition.
    let last = reports[3].outcome.as_ref().unwrap();
    assert_eq!(last.compared_with_first, None);
    assert_eq!(last.values["lines_due"], several(["1"; 4], 2));
}

#[test]
fn a_result_needs_every_policy_in_every_condition() {
    let good = || Ok(vec![lines(1, 0, 0)]);
    let complete = numbered(
        vec![
            case("base", "today", good()),
            case("base", "slow", good()),
            case("other", "today", good()),
            case("other", "slow", good()),
        ],
        2,
    );
    let fault = |change: &dyn Fn(&mut Vec<CaseTrials>), expected: &str| {
        let mut cases = complete.clone();
        change(&mut cases);
        let result = SimulationResult {
            cases,
            item_costs: Vec::new(),
            charts: Charts::default(),
            warnings: Vec::new(),
        };
        let error = validate(&result).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    };
    fault(&|rows| rows.truncate(3), "not in every condition");
    fault(&|rows| rows.swap(1, 2), "case 2 is not policy 1");
    fault(&|rows| rows[3].policy = "third".into(), "is also \"third\"");
    fault(
        &|rows| rows[3].condition = "fast".into(),
        "is also \"fast\"",
    );
    fault(&|rows| rows[1].condition = "today".into(), "occurs twice");
    fault(
        &|rows| rows[3].outcome = Ok(vec![lines(1, 0, 0); 2]),
        "policy \"other\", condition \"slow\" has 2 trials",
    );
}

#[expect(clippy::expect_used, reason = "The values have a range.")]
#[test]
fn the_range_of_the_mean_needs_five_values_and_uses_the_t_distribution() {
    // The mean is -6 and the standard deviation is 4. t is 2.262 for 10 values.
    let spread = [-6, -6, -6, -6, -12, 0, -12, 0, -6, -6].map(Decimal::from);
    let (low, high) = mean_range(&spread).expect("a range");
    assert_eq!(
        (low.round_dp(3), high.round_dp(3)),
        (d("-8.861"), d("-3.139"))
    );
    assert_eq!(mean_range(&spread[..4]), None);
    assert_eq!(
        mean_range(&[Decimal::TEN; 5]),
        Some((Decimal::TEN, Decimal::TEN))
    );
    // Values with the mean 0. The range divided by the error of the mean is t of the table.
    for (pairs, t) in [(3, "2.571"), (10, "2.093"), (50, "1.984")] {
        let values = [Decimal::ONE, Decimal::NEGATIVE_ONE].repeat(pairs);
        let free = Decimal::from(2 * pairs - 1);
        let (_, high) = mean_range(&values).expect("a range");
        let table: Decimal = d(t);
        // The square of the error of the mean is 1 / free.
        let found = high * high * free;
        assert!((found - table * table).abs() < d("0.006"), "{pairs} {high}");
    }
}
