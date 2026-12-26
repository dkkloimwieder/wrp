//! Settings report every fault, and their JSON form is stable.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a failed step stops the test"
)]

use rust_decimal::Decimal;
use sched_core::PriorityPolicy;
use sched_core::material::MaterialScope;
use sim_core::fixture::{date, settings};
use sim_core::registry::{DefaultValue, SETTINGS};
use sim_core::settings::{
    CombineDays, Condition, DEFAULT_PRIORITY_RULE, Distribution, EventVariants, LateVariant,
    Policy, PriorityRule, Range, ReleasedWorkDates, RunSettings, StopVariant,
};

const MAX_THREADS: u32 = 8;

fn number(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn range(low: &str, high: &str) -> Range {
    Range::normal(number(low), number(high))
}

/// Returns each fault as its path, a colon and its message.
fn faults(change: impl FnOnce(&mut RunSettings)) -> Vec<String> {
    let mut settings = settings(10, &["base"]);
    change(&mut settings);
    match settings.validate(MAX_THREADS) {
        Ok(()) => Vec::new(),
        Err(error) => {
            assert!(error.is_invalid_settings());
            assert!(!error.setting_faults().is_empty());
            let rows = error.setting_faults().iter();
            rows.map(|fault| format!("{}: {}", fault.field, fault.message))
                .collect()
        }
    }
}

#[test]
fn json_of_the_order_is_read_with_its_defaults() -> serde_json::Result<()> {
    let settings: RunSettings = serde_json::from_str(
        r#"{
            "start_date": "2026-01-05", "warm_up_days": 180, "days": 120,
            "trials": 20, "seed": 7,
            "policies": [
                {"name": "base", "combine_days": 7},
                {"name": "other", "replan_days": 7, "display_horizon_days": 200,
                 "combine_days": "item", "plan_capacity": true, "capacity_limit_pct": "85.5",
                 "capacity_buffer_days": 2, "max_days_early": -1, "material_scope": "order",
                 "priority_policy": "critical_ratio", "forecast_scenario": "high"}
            ],
            "event_variants": {
                "station_stops": [{"mean_open_hours": "200", "repair_hours": {"low": "1", "high": "24"}, "distribution": "even"}],
                "run_time_pct": [{"low": "-10", "high": "25"}, {"low": "0", "high": "5", "distribution": "long_tail"}],
                "late_purchases": [{"percent": "20", "days": {"low": "1", "high": "15"}}],
                "assembly_scrap_pct": []
            }
        }"#,
    )?;
    assert!(settings.validate(MAX_THREADS).is_ok());
    let [base, other] = &settings.policies[..] else {
        panic!("two policies")
    };
    assert_eq!((base.replan_days, base.display_horizon_days), (1, 180));
    assert_eq!(base.combine_days, Some(CombineDays::Days(7)));
    assert_eq!((base.plan_capacity, base.max_days_early), (None, 0));
    assert_eq!(base.material_scope, MaterialScope::Operation);
    assert_eq!(base.forecast_scenario, "baseline");
    assert_eq!(other.combine_days, Some(CombineDays::Item));
    assert_eq!(other.capacity_limit_pct, Some(number("85.5")));
    assert_eq!(other.material_scope, MaterialScope::Order);
    assert_eq!(
        PriorityPolicy::from(other.priority_policy),
        PriorityPolicy::CriticalRatio
    );
    let events = &settings.event_variants;
    // An omitted distribution is the normal one.
    let mut second = range("0", "5");
    second.distribution = Distribution::LongTail;
    assert_eq!(events.run_time_pct, [range("-10", "25"), second]);
    let repair = events.station_stops[0].repair_hours;
    assert_eq!(repair.distribution, Distribution::Even);
    assert_eq!(events.late_purchases[0].days, range("1", "15"));
    assert!(events.late_transfers.is_empty() && events.assembly_scrap_pct.is_empty());

    let text = serde_json::to_string(&settings)?;
    assert_eq!(serde_json::from_str::<RunSettings>(&text)?, settings);
    Ok(())
}

#[test]
fn each_priority_rule_of_the_list_is_read_and_only_new_input_gets_the_default() {
    let read = |rule: &str| -> Policy {
        serde_json::from_str(&format!(r#"{{"name": "a"{rule}}}"#)).unwrap()
    };
    let setting = SETTINGS
        .iter()
        .find(|s| s.key == "priority_policy")
        .unwrap();
    let choices = setting.choices.unwrap().iter().map(|choice| choice.value);
    let rules: Vec<_> = choices
        .map(|value| {
            let value = serde_json::to_value(value).unwrap();
            let policy = read(&format!(r#", "priority_policy": {value}"#));
            // A stored run names its rule, so another default never changes it.
            assert_eq!(
                serde_json::to_value(&policy).unwrap()["priority_policy"],
                value
            );
            PriorityPolicy::from(policy.priority_policy)
        })
        .collect();
    let expected = [
        PriorityPolicy::DueDate,
        PriorityPolicy::PriorityDueDate,
        PriorityPolicy::CriticalRatio,
        PriorityPolicy::LatestStart,
    ];
    assert_eq!(rules, expected);
    // The settings list and the input have one default.
    let policy = read("");
    assert_eq!(policy.priority_policy, DEFAULT_PRIORITY_RULE);
    assert_eq!(
        setting.default,
        DefaultValue::Text(DEFAULT_PRIORITY_RULE.name())
    );
    // A policy in code keeps the rule of an old run.
    assert_eq!(Policy::new("a").priority_policy, PriorityRule::DueDate);
}

#[test]
fn unknown_names_and_values_are_errors() {
    let read = |policy: &str| {
        serde_json::from_str::<RunSettings>(&format!(
            r#"{{"start_date": "2026-01-05", "days": 1, "policies": [{{"name": "a", {policy}}}]}}"#
        ))
    };
    assert!(read(r#""combine_days": 0"#).is_ok());
    for policy in [
        // A decimal is text, because serde_json reads a JSON number in two ways.
        r#""capacity_limit_pct": 85.5"#,
        r#""capacity_limit_pct": 85"#,
        r#""combine_day": 1"#,
        r#""combine_days": "items""#,
        r#""combine_days": -1"#,
        r#""combine_days": 4294967296"#,
        r#""combine_days": 1.5"#,
        r#""priority_policy": "setup_aware_due_date""#,
        r#""material_scope": "job""#,
    ] {
        assert!(read(policy).is_err(), "{policy}");
    }
    let text = read(r#""combine_days": "items""#).unwrap_err().to_string();
    assert!(
        text.contains(r#"a whole number of days or "item""#),
        "{text}"
    );
}

#[test]
fn every_fault_is_in_one_error() {
    assert_eq!(faults(|_| ()), Vec::<String>::new());
    let found = faults(|s| {
        s.days = 0;
        s.trials = 0;
        s.threads = Some(0);
        s.policies[0].replan_days = 0;
        s.policies[0].max_days_early = -2;
        s.policies[0].capacity_limit_pct = Some(number("100.5"));
        s.policies[0].forecast_scenario = " ".into();
        s.policies.push(Policy::new("other"));
        s.policies[1].capacity_limit_pct = Some(number("0"));
        s.event_variants.assembly_scrap_pct = vec![range("0", "101")];
    });
    assert_eq!(
        found,
        [
            "days: must be at least 1",
            "trials: must be from 1 to 1000",
            "threads: must be from 1 to 8",
            "policies[0].replan_days: must be at least 1",
            "policies[0].capacity_limit_pct: must be from 1 to 100",
            "policies[0].max_days_early: must be at least -1",
            "policies[0].forecast_scenario: must not be empty",
            "policies[1].capacity_limit_pct: must be from 1 to 100",
            "event_variants.assembly_scrap_pct[0].high: must be from 0 to 100",
        ]
    );
}

#[test]
fn the_items_of_the_stock_history_are_different_and_at_most_100() {
    let numbers = |count: u32| (0..count).map(|n| n.to_string()).collect();
    assert_eq!(
        faults(|s| s.stock_items = numbers(100)),
        Vec::<String>::new()
    );
    assert_eq!(
        faults(|s| s.stock_items = numbers(101)),
        ["stock_items: must have at most 100 entries"]
    );
    assert_eq!(
        faults(|s| s.stock_items = ["A", "B", "A"].map(String::from).to_vec()),
        ["stock_items[2]: must differ from every other item"]
    );
}

#[test]
fn a_fault_is_readable_as_text_and_as_json() {
    let mut run = settings(0, &["base"]);
    run.trials = 0;
    let error = run.validate(MAX_THREADS).unwrap_err();
    let text = error.to_string();
    assert!(
        text.starts_with(
            "invalid settings: days must be at least 1; trials must be from 1 to 1000"
        ),
        "{text}"
    );
    assert_eq!(
        serde_json::to_value(&error.setting_faults()[0]).unwrap(),
        serde_json::json!({
            "code": "invalid_setting", "field": "days", "message": "must be at least 1"
        })
    );
}

#[test]
fn a_seed_and_a_name_have_an_upper_limit() {
    let seed = |seed| faults(|s| s.seed = seed);
    // A web page reads a JSON number exactly up to this value.
    assert_eq!(seed(9_007_199_254_740_991), Vec::<String>::new());
    assert_eq!(
        seed(9_007_199_254_740_992),
        ["seed: must be at most 9007199254740991"]
    );
    // The limit counts characters and not bytes.
    let name = |length| faults(|s| s.policies[0].name = "ü".repeat(length));
    assert_eq!(name(200), Vec::<String>::new());
    assert_eq!(
        name(201),
        ["policies[0].name: must have at most 200 characters"]
    );
}

#[test]
fn the_size_of_a_run_has_limits() {
    let none = Vec::<String>::new();
    let trials = |trials| faults(|s| s.trials = trials);
    assert_eq!((trials(1), trials(1000)), (none.clone(), none.clone()));
    assert_eq!(trials(1001), ["trials: must be from 1 to 1000"]);

    let threads = |threads| faults(|s| s.threads = threads);
    assert_eq!(threads(None), none);
    assert_eq!(
        (threads(Some(1)), threads(Some(8))),
        (none.clone(), none.clone())
    );
    assert_eq!(threads(Some(9)), ["threads: must be from 1 to 8"]);

    let policies = |count: u32| {
        faults(|s| s.policies = (0..count).map(|n| Policy::new(n.to_string())).collect())
    };
    assert_eq!((policies(1), policies(50)), (none.clone(), none.clone()));
    for count in [0, 51] {
        assert_eq!(
            policies(count),
            ["policies: must have from 1 to 50 entries"]
        );
    }

    let days = |warm_up_days, days| faults(|s| (s.warm_up_days, s.days) = (warm_up_days, days));
    assert_eq!((days(0, 3650), days(3649, 1)), (none.clone(), none));
    for (warm_up_days, counted) in [(0, 3651), (1, 3650), (3649, 2)] {
        assert_eq!(
            days(warm_up_days, counted),
            ["days: must be at most 3650 together with warm_up_days"]
        );
    }
    // No number of counted days can correct a warm-up that is too long.
    for warm_up_days in [3650, u32::MAX] {
        assert_eq!(
            days(warm_up_days, 1),
            ["warm_up_days: must be at most 3650 together with days"]
        );
    }
}

#[test]
fn policies_need_different_names_and_a_plan_past_the_next_plan() {
    let twice = faults(|s| {
        s.policies = ["a", "b", "a", "a"].map(Policy::new).to_vec();
    });
    assert_eq!(
        twice,
        [2, 3].map(|n| format!("policies[{n}].name: must differ from every other name"))
    );
    assert_eq!(
        faults(|s| s.policies = vec![Policy::new(" "), Policy::new(" ")]),
        [0, 1].map(|n| format!("policies[{n}].name: must not be empty"))
    );
    let short = |display| {
        faults(|s| {
            s.policies[0].replan_days = 7;
            s.policies[0].display_horizon_days = display;
        })
    };
    assert_eq!(short(7), Vec::<String>::new());
    assert_eq!(
        short(6),
        ["policies[0].display_horizon_days: must be at least Days between MRP runs"]
    );
}

#[test]
fn a_policy_without_the_release_settings_means_the_behavior_of_an_old_run() {
    let mut policy = Policy::new("old");
    policy.replan_days = 7;
    assert_eq!(policy.effective_schedule_days(), 7);
    assert_eq!(policy.effective_release_days(), 0);
    assert_eq!(
        policy.effective_released_work_dates(),
        ReleasedWorkDates::Planned
    );
    let json = serde_json::to_value(&policy).unwrap();
    for key in ["schedule_days", "release_days", "released_work_dates"] {
        assert!(json.get(key).is_none(), "{key}");
    }

    let text = r#"{"name": "new", "replan_days": 7, "schedule_days": 2, "release_days": 14,
                   "released_work_dates": "schedule"}"#;
    let policy: Policy = serde_json::from_str(text).unwrap();
    assert_eq!(policy.effective_schedule_days(), 2);
    assert_eq!(policy.effective_release_days(), 14);
    assert_eq!(
        policy.effective_released_work_dates(),
        ReleasedWorkDates::Schedule
    );
    let again = serde_json::to_string(&policy).unwrap();
    assert_eq!(serde_json::from_str::<Policy>(&again).unwrap(), policy);
    let wrong = r#"{"name": "a", "released_work_dates": "late"}"#;
    assert!(serde_json::from_str::<Policy>(wrong).is_err());
}

// Test 33 of the design for scrap.
#[test]
fn a_policy_without_short_production_waits_as_an_old_run_did() {
    let old = Policy::new("old");
    assert!(!old.effective_short_production());
    let json = serde_json::to_value(&old).unwrap();
    assert!(json.get("allow_short_production").is_none());
    for (text, allowed) in [("true", true), ("false", false)] {
        let text = format!(r#"{{"name": "new", "allow_short_production": {text}}}"#);
        let policy: Policy = serde_json::from_str(&text).unwrap();
        assert_eq!(policy.effective_short_production(), allowed);
        let json = serde_json::to_value(&policy).unwrap();
        assert_eq!(json["allow_short_production"], allowed);
    }
    let old: Policy = serde_json::from_str(r#"{"name": "old"}"#).unwrap();
    assert!(!old.effective_short_production());
}

#[test]
fn the_intervals_and_the_release_must_fit_together() {
    let none = Vec::<String>::new();
    let days = |replan, schedule, release| {
        faults(|s| {
            let policy = &mut s.policies[0];
            policy.replan_days = replan;
            (policy.schedule_days, policy.release_days) = (schedule, release);
        })
    };
    let schedule = "policies[0].schedule_days: must be at most Days between MRP runs";
    let release = "policies[0].release_days: must be 0 or at least Days between MRP runs";
    // Released work would run out before the next MRP run.
    assert_eq!(days(7, None, Some(5)), [release]);
    assert_eq!(days(1, Some(2), None), [schedule]);
    assert_eq!(days(7, Some(8), Some(6)), [schedule, release]);
    for release in [None, Some(0), Some(7), Some(8)] {
        for schedule in [None, Some(1), Some(7)] {
            assert_eq!(days(7, schedule, release), none, "{schedule:?} {release:?}");
        }
    }
    assert_eq!(
        days(1, Some(0), Some(u32::MAX)),
        [
            "policies[0].schedule_days: must be at least 1",
            "policies[0].release_days: must be at most 2147483647",
        ]
    );
    // A wrong interval of the MRP runs is one fault and not two.
    assert_eq!(
        days(0, Some(1), Some(7)),
        ["policies[0].replan_days: must be at least 1"]
    );
}

#[test]
fn numbers_must_fit_the_calendar_and_the_database() {
    assert_eq!(
        faults(|s| {
            s.policies[0].combine_days = Some(CombineDays::Days(u32::MAX));
            s.policies[0].capacity_buffer_days = Some(u32::MAX);
            s.policies[0].display_horizon_days = u32::MAX;
        }),
        [
            "policies[0].combine_days: must be at most 2147483647",
            "policies[0].capacity_buffer_days: must be at most 2147483647",
            "policies[0].display_horizon_days: goes past the last supported date",
        ]
    );
    assert_eq!(
        faults(|s| s.start_date = chrono::NaiveDate::MAX),
        ["start_date: leaves no room for the days of the run"]
    );
}

#[test]
fn replans_match_the_numbers_of_the_measurement() {
    // Seven policies replan each day and one each week, for 20 trials.
    let mut run = settings(120, &["1", "2", "3", "4", "5", "6", "7", "8"]);
    run.warm_up_days = 180;
    run.trials = 20;
    run.policies[7].replan_days = 7;
    assert_eq!(run.replans(), Some(2_143 * 20));
    let weekly: Vec<_> = run.replan_dates(&run.policies[7]).collect();
    assert_eq!(weekly.len(), 43);
    assert_eq!(
        (weekly[0], weekly[1], weekly[42]),
        (date(0), date(7), date(294))
    );
    assert_eq!(run.replan_dates(&run.policies[0]).count(), 300);
    assert_eq!(run.counted_from(), Some(date(180)));
    assert_eq!(run.end_date(), Some(date(300)));
}

#[test]
fn schedules_count_again_from_each_mrp_run() {
    let mut run = settings(300, &["base"]);
    for (extra, expected) in [
        (0, [(300, 300), (43, 300), (43, 43), (43, 171)]),
        (14, [(314, 314), (45, 314), (45, 45), (45, 179)]),
    ] {
        run.max_extra_days = extra;
        let intervals = [(1, 1), (7, 1), (7, 7), (7, 2)];
        for ((replan, schedule), (plans, schedules)) in intervals.into_iter().zip(expected) {
            run.policies[0].replan_days = replan;
            run.policies[0].schedule_days = Some(schedule);
            let policy = &run.policies[0];
            let place = format!("{replan} and {schedule} days, {extra} extra days");
            assert_eq!(run.mrp_runs(policy), plans, "{place}");
            assert_eq!(run.plans(policy), schedules, "{place}");
            assert_eq!(run.replans(), Some(schedules), "{place}");
            let dates: Vec<_> = run.schedule_dates(policy).collect();
            assert_eq!(dates.len(), usize::try_from(schedules).unwrap(), "{place}");
            assert!(dates.is_sorted_by(|a, b| a < b), "{place}");
            assert!(run.replan_dates(policy).all(|date| dates.contains(&date)));
            // The extra days never change the counted numbers.
            assert_eq!(
                run.counted_mrp_runs(),
                Some(300_u64.div_ceil(replan.into()))
            );
        }
    }
    // 7 and 2 days: the plan of day 7 comes one day after the schedule of day 6.
    let first: Vec<_> = run.schedule_dates(&run.policies[0]).take(6).collect();
    assert_eq!(first, [0, 2, 4, 6, 7, 9].map(date));

    // Two conditions and three trials. An old policy makes a schedule only with a plan.
    run.policies[0].schedule_days = None;
    run.conditions.push(Condition::new("later"));
    run.trials = 3;
    assert_eq!(run.counted_mrp_runs(), Some(43 * 6));
    assert_eq!(run.counted_replans(), Some(43 * 6));
}

#[test]
fn extra_days_follow_the_counted_days_and_have_a_limit() {
    let mut run = settings(120, &["daily", "weekly"]);
    run.warm_up_days = 180;
    run.policies[1].replan_days = 7;
    run.max_extra_days = 14;
    // The dates of the counted days stay.
    assert_eq!(run.simulated_days(), 300);
    assert_eq!(run.end_date(), Some(date(300)));
    assert_eq!(run.last_date(), Some(date(314)));
    // 43 weekly plans until day 294, and two more on the days 301 and 308.
    assert_eq!(run.replans(), Some(314 + 45));
    let last = run.replan_dates(&run.policies[1]).last();
    assert_eq!(last, Some(date(308)));

    // The longest run can have all extra days.
    let limit = |extra| {
        faults(|s| {
            s.days = 3650;
            s.max_extra_days = extra;
        })
    };
    assert_eq!(limit(366), Vec::<String>::new());
    assert_eq!(limit(367), ["max_extra_days: must be at most 366"]);

    let mut document = serde_json::to_value(&run).unwrap();
    document.as_object_mut().unwrap().remove("max_extra_days");
    let read: RunSettings = serde_json::from_value(document).unwrap();
    assert_eq!(read.max_extra_days, 180);
}

#[test]
fn events_need_ordered_ranges_inside_their_limits() {
    let events = |variants: EventVariants| faults(|s| s.event_variants = variants);
    assert_eq!(events(EventVariants::default()), Vec::<String>::new());
    let late = |percent, days| {
        events(EventVariants {
            late_transfers: vec![LateVariant {
                percent: number(percent),
                days,
            }],
            ..EventVariants::default()
        })
    };
    assert_eq!(late("10", range("1", "5")), Vec::<String>::new());
    assert_eq!(late("10", range("5", "5")), Vec::<String>::new());
    assert_eq!(
        late("101", range("1", "5")),
        ["event_variants.late_transfers[0].percent: must be from 0 to 100"]
    );
    assert_eq!(
        late("10", range("6", "5")),
        ["event_variants.late_transfers[0].days: low must not be above high"]
    );
    assert_eq!(
        late("10", range("-1", "5")),
        ["event_variants.late_transfers[0].days.low: must be from 0 to 100000"]
    );
    assert_eq!(
        late("10", range("1", "1.0000001")),
        ["event_variants.late_transfers[0].days.high: must have at most 6 decimal places"]
    );

    let stops = |mean, repair_hours| {
        events(EventVariants {
            station_stops: vec![StopVariant {
                mean_open_hours: number(mean),
                repair_hours,
            }],
            ..EventVariants::default()
        })
    };
    assert_eq!(stops("200", range("1", "24")), Vec::<String>::new());
    for mean in ["-1", "0", "100000.1"] {
        assert_eq!(
            stops(mean, range("1", "24")),
            ["event_variants.station_stops[0].mean_open_hours: must be from 0.000001 to 100000"]
        );
    }
    assert_eq!(
        stops("200", range("1", "100001")),
        ["event_variants.station_stops[0].repair_hours.high: must be from 0 to 100000"]
    );

    let changes = |setup: Range, run: Range| {
        events(EventVariants {
            setup_time_pct: vec![setup],
            run_time_pct: vec![run],
            ..EventVariants::default()
        })
    };
    let widest = changes(range("-100", "1000"), range("-99.9999", "1000"));
    assert_eq!(widest, Vec::<String>::new());
    assert_eq!(
        changes(range("0", "0.00001"), range("-100", "0")),
        [
            "event_variants.setup_time_pct[0].high: must have at most 4 decimal places",
            "event_variants.run_time_pct[0].low: must be from -99.9999 to 1000",
        ]
    );
}

#[test]
fn two_equal_variants_of_one_event_are_a_fault() {
    let runs = |variants: Vec<Range>| faults(|s| s.event_variants.run_time_pct = variants);
    let with = |distribution, low, high| Range {
        distribution,
        ..range(low, high)
    };
    let even = Distribution::Even;
    // Another distribution makes another variant, but not for a fixed value.
    let different = vec![range("0", "5"), with(even, "0", "5"), range("5", "5")];
    assert_eq!(runs(different), Vec::<String>::new());
    assert_eq!(
        runs(vec![range("1", "2"), range("0", "5"), range("0.0", "5.00")]),
        ["event_variants.run_time_pct[2]: is equal to variant 2"]
    );
    assert_eq!(
        runs(vec![range("5", "5"), with(even, "5", "5")]),
        ["event_variants.run_time_pct[1]: is equal to variant 1"]
    );
}

#[test]
fn a_run_without_days_counts_ninety() {
    let text = r#"{"start_date": "2026-01-05", "policies": [{"name": "a"}]}"#;
    let settings: RunSettings = serde_json::from_str(text).unwrap();
    assert_eq!((settings.days, settings.warm_up_days), (90, 0));
    // The total also has the 180 extra days, and an estimate counts without them.
    assert_eq!(settings.plans(&settings.policies[0]), 270);
    assert_eq!(settings.counted_replans(), Some(90));
}
