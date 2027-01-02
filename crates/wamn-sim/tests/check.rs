//! The check before a start, the entries of `vary`, the default warm-up and the estimate.

#[path = "common/factory.rs"]
mod factory;

use factory::{DISPLAY, Factory, TestResult};
use mrp_core::fixture::day;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::result::CaseTrials;
use sqlx::{PgPool, Row};
use uuid::Uuid;
use wamn_sim::metric::{DifferenceType, MetricFilters, MetricRequest, read_metrics};
use wamn_sim::{
    CheckAnswer, Error, RunStatus, StartedRun, check_settings, format_check, format_run,
    last_speed, parse_settings, read_record, read_run, start_run,
};

fn document(days: u32) -> Value {
    json!({
        "start_date": day(0), "warm_up_days": 0, "days": days, "max_extra_days": 0, "threads": 2,
        "policies": [{"name": "base", "display_horizon_days": DISPLAY}]
    })
}

fn vary(setting: &str, values: Value) -> Value {
    json!({"place": "policy", "setting": setting, "values": values})
}

async fn start(pool: &PgPool, document: &Value) -> Result<StartedRun, Error> {
    loop {
        match start_run(pool, parse_settings(document)?).await {
            // PostgreSQL frees the lock of the last run a moment later.
            Err(error) if error.is_run_in_progress() => {}
            run => return run,
        }
    }
}

/// Runs a simulation and returns its ID.
async fn complete(pool: &PgPool, document: &Value) -> Result<Uuid, Error> {
    let run = start(pool, document).await?;
    let id = run.run_id();
    run.complete(|_| ()).await?;
    Ok(id)
}

async fn runs(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM sim_run")
        .fetch_one(pool)
        .await
}

fn names(entries: &[Value]) -> Vec<&str> {
    entries
        .iter()
        .filter_map(|row| row["name"].as_str())
        .collect()
}

fn errors(answer: &CheckAnswer) -> Vec<String> {
    let rows = answer.errors.iter();
    rows.map(|row| {
        let text = |name: &str| row[name].as_str().unwrap_or_default().to_owned();
        format!("{} {} {}", text("code"), text("field"), text("message"))
    })
    .collect()
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_check_and_the_start_make_the_same_entries(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = document(4);
    settings["trials"] = json!(2);
    settings["policies"].as_array_mut().ok_or("policies")?.push(
        json!({"name": "Early start: 14", "replan_days": 3, "display_horizon_days": DISPLAY}),
    );
    settings["vary"] = json!([
        // The system setting is the setting of each item, so the text is not a new policy.
        vary("combine_days", json!(["item", 20])),
        vary("max_days_early", json!([14, 0, -1])),
        vary("plan_capacity", json!([true])),
        vary("capacity_limit_pct", json!(["85.50"])),
    ]);
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!(errors(&answer), Vec::<String>::new());
    assert!(answer.can_start);
    assert_eq!(runs(&pool).await?, 0);
    let expected = [
        "base",
        "Early start: 14",
        "Combined days of made items: 20",
        // The user has a policy with this name.
        "Early start: 14 (2)",
        "Early start: -1",
        "Plan with capacity: Yes",
        "Capacity limit: 85.5",
    ];
    assert_eq!(names(&answer.policies), expected);
    assert_eq!(names(&answer.conditions), ["stored data"]);
    assert_eq!(answer.left_out, 2);
    assert_eq!(answer.policies[4]["changes"], json!({"max_days_early": -1}));
    assert_eq!((answer.days, answer.warm_up_days), (Some(4), Some(0)));
    // Six policies plan on each of the four days, and one on two of them. All of them make
    // a schedule on each day.
    assert_eq!((answer.trials, answer.replans), (Some(14), Some(56)));
    assert_eq!(answer.mrp_runs, Some(52));
    let cases = answer.cases.as_ref().ok_or("cases")?;
    assert_eq!(cases.len(), 7);
    assert!(cases.iter().all(|case| case.error_message.is_none()));

    let id = complete(&pool, &settings).await?;
    let record = read_record(&pool, id).await?;
    assert_eq!(record.policy_names(), expected);
    assert_eq!((record.trials_done, record.replans_done), (14, 56));
    assert_eq!((record.trials_total, record.replans_total), (14, 56));
    assert_eq!(record.left_out(), 2);
    let from = record.generated_from();
    assert_eq!(
        (&from["policies"], &from["conditions"]),
        (&json!(2), &json!(1))
    );
    assert_eq!(from["vary"][1]["values"], json!([14, 0, -1]));
    let warnings = record.warnings.clone().ok_or("warnings")?;
    // The last warning is only about the settings of the check.
    assert_eq!(
        answer.warnings,
        [&warnings[..], &[NO_SALE.to_owned()]].concat()
    );

    // The stored settings name each policy, so they start the same run without vary.
    let again = record.start_settings();
    let answer = check_settings(&pool, &again).await?;
    assert_eq!(names(&answer.policies), expected);
    assert_eq!(answer.left_out, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_release_gives_its_warnings_to_the_check_and_to_the_run(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = document(12);
    let plain = check_settings(&pool, &settings).await?.warnings;
    assert!(!plain.iter().any(|text| text.contains("Release")));
    let new = |warnings: Vec<String>| -> Vec<String> {
        let warnings = warnings.into_iter();
        warnings.filter(|text| !plain.contains(text)).collect()
    };

    // Only work orders are released, so a fence of the bought shell does not count.
    for (item, days) in [(f.pump, 9), (f.motor, 3), (f.shell, 20)] {
        sqlx::query(
            "UPDATE item_planning_policy SET planning_time_fence_days = $2 WHERE item_id = $1",
        )
        .bind(item)
        .bind(days)
        .execute(&pool)
        .await?;
    }
    settings["policies"][0]["max_days_early"] = json!(-1);
    settings["vary"] = json!([
        vary("replan_days", json!([10])),
        vary("release_days", json!([0]))
    ]);
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!(errors(&answer), Vec::<String>::new());
    let no_effect = |policy: &str| {
        format!(
            "Policy {policy} releases work ahead. Released jobs start as early as possible, \
             so Early start has no effect."
        )
    };
    let of_both = [
        no_effect("base"),
        no_effect("Days between MRP runs: 10"),
        // 10 days between two plans and the fence of 9 days.
        "2 items have a planning time fence. Their orders are released up to 19 days ahead."
            .to_owned(),
    ];
    let followed = answer.policies.iter().map(|row| &row["from_default"]);
    let window = json!(["release_days"]);
    assert_eq!(followed.collect::<Vec<_>>(), [&window, &window, &json!([])]);
    let also = "Policy Days between MRP runs: 10 also has another Release window: 10 and not 7.";
    let warnings = new(answer.warnings);
    assert_eq!(warnings[0], also);
    assert_eq!(warnings[1..], of_both);
    let id = complete(&pool, &settings).await?;
    let record = read_record(&pool, id).await?;
    assert_eq!(new(record.warnings.ok_or("warnings")?), of_both);

    // A daily plan with a window of 7 days contains the fence of 3 days.
    settings["policies"][0]["max_days_early"] = json!(0);
    settings["vary"] = json!([]);
    let answer = check_settings(&pool, &settings).await?;
    let one = "1 item has a planning time fence. Its orders are released up to 10 days ahead.";
    assert_eq!(new(answer.warnings), [one]);
    settings["policies"][0]["release_days"] = json!(10);
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!(new(answer.warnings), Vec::<String>::new());

    // Without a release ahead, a fence of 9 and one of 3 days move the orders for ever, but
    // only if no plan and no early start comes before the end of the fence.
    let never = |items: &str| {
        let text = "orders inside the fence move with each plan and never start.";
        vec![format!("{items} {text}")]
    };
    let both = "2 items have a planning time fence. With Release window 0, their";
    let pump = "1 item has a planning time fence. With Release window 0, its";
    settings["policies"][0]["release_days"] = json!(0);
    for (replan_days, max_days_early, expected) in [
        (1, 0, never(both)),
        (3, 0, never(both)),
        (1, 3, never(pump)),
        (4, 5, never(pump)),
        (4, 6, Vec::new()),
        (10, 0, Vec::new()),
        (1, -1, Vec::new()),
    ] {
        settings["policies"][0]["replan_days"] = json!(replan_days);
        settings["policies"][0]["max_days_early"] = json!(max_days_early);
        let answer = check_settings(&pool, &settings).await?;
        assert_eq!(
            new(answer.warnings),
            expected,
            "{replan_days} {max_days_early}"
        );
    }
    Ok(())
}

/// Test 33 of the design for scrap: a new run, a comparison, a copy and an old run.
#[sqlx::test(migrations = "../../migrations")]
async fn short_production_is_on_in_a_new_run_and_off_in_an_old_one(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = document(12);
    settings["vary"] = json!([vary("allow_short_production", json!([true, false]))]);
    let answer = check_settings(&pool, &settings).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    // The first policy has the value true already.
    assert_eq!(answer.left_out, 1);
    let no = "Short production: No";
    assert_eq!(names(&answer.policies), ["base", no]);
    assert_eq!(
        answer.policies[1]["changes"],
        json!({"allow_short_production": false})
    );
    settings["vary"][0]["values"] = json!([null, "yes"]);
    assert_eq!(
        errors(&check_settings(&pool, &settings).await?),
        [
            "invalid_setting vary[0].values[0] must not be null, because a policy setting has no stored value",
            "invalid_setting vary[0].values[1] must be true or false"
        ]
    );

    settings["vary"][0]["values"] = json!([false]);
    let id = complete(&pool, &settings).await?;
    let record = read_run(&pool, id).await?.record;
    assert!(record.has_short_production());
    let stored = |record: &wamn_sim::RunRecord| {
        let policies = record.settings["policies"].as_array().cloned();
        let policies = policies.unwrap_or_default().into_iter();
        policies
            .map(|policy| policy["allow_short_production"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(stored(&record), [json!(true), json!(false)]);
    // A copy has the values of the run.
    let copy = check_settings(&pool, &record.start_settings()).await?;
    assert_eq!(names(&copy.policies), ["base", no]);
    assert_eq!(copy.policies[1]["changes"], answer.policies[1]["changes"]);

    // A run from before the setting stays readable. Nobody writes the value into it.
    let mut old = record.clone();
    for policy in old.settings["policies"].as_array_mut().ok_or("policies")? {
        let removed = policy.as_object_mut().ok_or("policy")?;
        assert!(removed.remove("allow_short_production").is_some());
    }
    assert!(!old.has_short_production());
    assert_eq!(stored(&old), [Value::Null, Value::Null]);
    let text = old.settings["policies"][0].to_string();
    let policy: sim_core::settings::Policy = serde_json::from_str(&text)?;
    assert!(!policy.effective_short_production());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn pairs_of_two_settings_come_only_on_request(pool: PgPool) -> TestResult {
    let mut settings = document(4);
    settings["vary"] = json!([
        vary("max_days_early", json!([14, -1])),
        vary("material_scope", json!(["order", "operation"])),
    ]);
    let single = check_settings(&pool, &settings).await?;
    assert_eq!(
        names(&single.policies),
        [
            "base",
            "Early start: 14",
            "Early start: -1",
            "Parts before the start: Parts of the complete job"
        ]
    );
    settings["vary_combinations"] = json!(true);
    let pairs = check_settings(&pool, &settings).await?;
    assert_eq!(
        names(&pairs.policies),
        [
            "base",
            "Early start: 14; Parts before the start: Parts of the complete job",
            "Early start: 14; Parts before the start: Parts of the operation",
            "Early start: -1; Parts before the start: Parts of the complete job",
            "Early start: -1; Parts before the start: Parts of the operation"
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn faults_are_in_the_answer_and_no_data_is_read(pool: PgPool) -> TestResult {
    let mut settings = document(4);
    settings["days"] = json!(0);
    settings["colour"] = json!("red");
    settings
        .as_object_mut()
        .ok_or("object")?
        .remove("warm_up_days");
    let answer = check_settings(&pool, &settings).await?;
    assert!(!answer.can_start);
    assert_eq!(
        errors(&answer),
        [
            "invalid_setting colour is not a known setting",
            "invalid_setting days must be at least 1"
        ]
    );
    assert_eq!(
        (answer.warm_up_days, answer.longest_chain_days),
        (None, None)
    );
    assert_eq!((answer.cases, answer.estimate), (None, None));

    // The omitted warm-up can make the run too long. The answer then has no entries too.
    let mut settings = document(3_600);
    settings["vary"] = json!([vary("max_days_early", json!([14, 0]))]);
    let mut answers = Vec::new();
    for warm_up in [json!(100), json!(null)] {
        settings["warm_up_days"] = warm_up;
        let mut answer = check_settings(&pool, &settings).await?;
        assert_eq!(
            errors(&answer),
            ["invalid_setting days must be at most 3650 together with warm_up_days"]
        );
        assert_eq!((answer.policies.len(), answer.conditions.len()), (0, 0));
        assert_eq!(
            (answer.trials, answer.replans, answer.left_out),
            (None, None, 0)
        );
        assert_eq!(answer.days, Some(3_600));
        // The user knows only the value that he wrote.
        answer.warm_up_days = None;
        answers.push(answer);
    }
    assert_eq!(answers[0], answers[1]);

    // These faults appear only after the system settings and the values of vary.
    let mut settings = document(4);
    settings["policies"][0]["display_horizon_days"] = json!(180);
    settings["vary"] = json!([
        vary("replan_days", json!([7, 200])),
        vary("forecast_scenario", json!(["none"]))
    ]);
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!(
        errors(&answer),
        [
            "invalid_setting vary[0].values[1] gives the policy \"Days between MRP runs: 200\", \
             in which Planning horizon must be at least Days between MRP runs"
        ]
    );
    settings["vary"][0]["values"] = json!([7]);
    let fault = "vary[1].values[0] names a scenario without a forecast";
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!(errors(&answer), [format!("invalid_setting {fault}")]);
    let error = start(&pool, &settings).await.err().ok_or("refused")?;
    assert_eq!(error.setting_faults()[0].to_string(), fault);

    let values: Vec<_> = (1..=999).collect();
    settings["policies"] = json!([{"name": "a"}, {"name": "b"}]);
    settings["vary"] = json!([vary("max_days_early", json!(values))]);
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!(
        errors(&answer),
        ["too_many_cases vary gives 1001 policies * 1 condition = 1001 cases. The limit is 1000."]
    );
    // An equal entry does not count.
    settings["vary"][0]["values"][0] = json!(0);
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!((answer.policies.len(), answer.left_out), (1000, 1));
    assert_eq!(runs(&pool).await?, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn problems_of_the_data_have_their_codes(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // A start finds this only in the calculation.
    sqlx::query("UPDATE item SET unit_cost = NULL WHERE id = $1")
        .bind(f.wire)
        .execute(&pool)
        .await?;
    let answer = check_settings(&pool, &document(4)).await?;
    assert!(!answer.can_start && answer.cases.is_none());
    assert_eq!(answer.errors.len(), 1, "{:?}", answer.errors);
    assert_eq!(answer.errors[0]["code"], "cost");
    assert_eq!(names(&answer.policies), ["base"]);
    f.west.lot_stock("lot-1", f.shell, 2, 9).await?;
    let answer = check_settings(&pool, &document(4)).await?;
    assert_eq!(answer.errors[0]["code"], "expiring_stock");
    let text = format_check(&answer);
    let expected = "The simulation cannot start.\n\
                    Error: The database has 1 inventory row with an expiration date. \
                    A simulation cannot start with this data.\n";
    assert!(text.starts_with(expected), "{text}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_omitted_warm_up_covers_the_longest_chain(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = document(4);
    let answer = check_settings(&pool, &settings).await?;
    // The part of the valve needs 60 days and the valve one more. The site works from
    // Monday to Saturday and closes on the 14th of January.
    let days = i32::try_from(answer.longest_chain_days.ok_or("chain")?)?;
    assert_eq!(day(days), day(72));
    let short = "The warm-up has 0 days, but the longest chain of lead times has 72 days. \
                 The results can depend on the start.";
    assert_eq!(answer.warnings, [short, NO_SALE]);

    let fields = settings.as_object_mut().ok_or("object")?;
    fields.remove("warm_up_days");
    fields.insert("days".into(), json!(null));
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!((answer.warm_up_days, answer.days), (Some(120), Some(90)));
    assert_eq!(answer.replans, Some(210));
    assert_eq!(answer.warnings, Vec::<String>::new());

    // Nobody sells the other items, so their lead times have no effect.
    for (item, days, expected) in [(f.pump, 0, 120), (f.gasket, 900, 120), (f.slow, 200, 235)] {
        sqlx::query("UPDATE item_source SET lead_time_days = $2 WHERE item_id = $1")
            .bind(item)
            .bind(days)
            .execute(&pool)
            .await?;
        if item == f.gasket {
            sqlx::query("UPDATE sales_order_line SET ordered_quantity = 0 WHERE item_id = $1")
                .bind(f.cap)
                .execute(&pool)
                .await?;
        }
        let answer = check_settings(&pool, &settings).await?;
        assert_eq!(answer.warm_up_days, Some(expected), "{days} days");
    }
    // The start stores the same number and never changes it later.
    let run = start(&pool, &settings).await?;
    let record = read_record(&pool, run.run_id()).await?;
    assert_eq!(record.settings["warm_up_days"], 235);
    assert_eq!(record.settings["counted_from"], json!(day(235)));
    assert_eq!(record.replans_total, 325);

    sqlx::query("UPDATE item_source SET lead_time_days = 3500 WHERE item_id = $1")
        .bind(f.slow)
        .execute(&pool)
        .await?;
    let answer = check_settings(&pool, &settings).await?;
    let [error] = &errors(&answer)[..] else {
        return Err(format!("one error, got {:?}", answer.errors).into());
    };
    assert!(
        error.contains("must be at most 3650 together with"),
        "{error}"
    );
    Ok(())
}

fn items(name: &str, settings: Value) -> Value {
    json!({"name": name, "display_horizon_days": DISPLAY, "item_settings": settings})
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_check_and_the_start_show_the_same_changed_items(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = document(6);
    settings["policies"]
        .as_array_mut()
        .ok_or("policies")?
        .extend([
            items("stock", json!({"safety_stock_days": {"set": 10}})),
            items("early", json!({"order_early_days": {"set": 60}})),
            items(
                "percent",
                json!({"safety_stock_qty": {"purchased": {"percent": "20"}}}),
            ),
        ]);
    let rop = json!({"place": "item_settings", "setting": "planning_method",
                     "values": [{"set": "rop"}, null]});
    settings["vary"] = json!([rop]);
    let answer = check_settings(&pool, &settings).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    let cases = answer.cases.as_ref().ok_or("cases")?;
    assert_eq!(cases.len(), 5);
    assert!(cases.iter().all(|case| case.error_message.is_none()));
    let rows = |case: usize| json!(cases[case].item_changes);
    assert_eq!(rows(0), json!([]));
    // Four pumps and eight bolts are due in the six days. The pump has a yield of 90 percent.
    let row = |setting: &str, group: &str, items: u32, changed: u32, not_possible: u32| {
        json!({"setting": setting, "group": group, "items": items, "changed": changed,
               "not_possible": not_possible})
    };
    let counted = |case: usize| -> Vec<Value> {
        let rows = cases[case].item_changes.iter().map(|change| {
            let mut row = json!(change);
            if let Some(fields) = row.as_object_mut() {
                fields.remove("average_before");
                fields.remove("average_after");
            }
            row
        });
        rows.collect()
    };
    assert_eq!(answer.policies[4]["name"], "Planning method: Reorder point");
    let rop = counted(4);
    assert_eq!(rop.len(), 1);
    assert_eq!(rop[0]["group"], "purchased");
    // Nobody sells valves in these days, so their part has no demand. A changed method has
    // no average.
    assert!(rop[0]["changed"].as_u64() > Some(0) && rop[0]["not_possible"].as_u64() > Some(0));
    assert_eq!(rows(4)[0]["average_after"], json!(null));
    let stock = counted(1);
    let groups: Vec<_> = stock.iter().map(|row| row["group"].clone()).collect();
    assert_eq!(groups, ["purchased", "assembly", "finished"]);
    assert_eq!(rows(1)[0]["average_before"], "0");
    // Only purchased items have early days, and all of them get the same number.
    let early = &counted(2)[0];
    let count = early["items"].as_u64().ok_or("items")?;
    let count = u32::try_from(count)?;
    assert_eq!(
        *early,
        row("order_early_days", "purchased", count, count, 0)
    );
    assert_eq!(rows(2)[0]["average_after"], "60");
    let no_effect = "Safety stock for purchased items changes no item, because all values are 0.";
    assert!(answer.warnings.iter().any(|text| text == no_effect));
    let text = format_check(&answer);
    assert!(text.contains("Changed item settings"), "{text}");

    let id = complete(&pool, &settings).await?;
    let stored = read_run(&pool, id).await?;
    let results = stored.results.as_ref().ok_or("results")?;
    for (case, result) in cases.iter().zip(results) {
        assert_eq!(result.item_changes, case.item_changes);
        assert!(result.outcome.is_ok());
    }
    let warnings = stored.record.warnings.clone().ok_or("warnings")?;
    assert!(warnings.iter().any(|text| text == no_effect));
    let text = format_run(&stored);
    assert!(text.contains("Changed item settings"), "{text}");
    Ok(())
}

/// The example policies in three conditions. The run is much shorter than the example.
#[sqlx::test(migrations = "../../migrations")]
async fn the_example_policies_run_in_own_conditions(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    sqlx::query("UPDATE unit_of_measure_type SET whole_units = true")
        .execute(&pool)
        .await?;
    let mut settings: Value = serde_json::from_str(include_str!("../examples/events.json"))?;
    settings["conditions"] = json!([
        {"name": "today"},
        {"name": "slow suppliers", "supplier_lead_time_days": {"percent": "50"},
         "setup_time": {"percent": "20"}}
    ]);
    settings["vary"] = json!([
        {"place": "conditions", "setting": "sales_qty", "values": [{"percent": "30"}]}
    ]);
    let answer = check_settings(&pool, &settings).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    assert_eq!(answer.cases.as_ref().map(Vec::len), Some(9));

    settings["conditions"][1]["sales_known_days"] = json!({"set": 6});
    settings["warm_up_days"] = json!(2);
    settings["days"] = json!(12);
    settings["max_extra_days"] = json!(20);
    settings["trials"] = json!(1);
    for policy in settings["policies"].as_array_mut().ok_or("policies")? {
        policy["display_horizon_days"] = json!(DISPLAY);
    }
    let id = complete(&pool, &settings).await?;
    let run = read_run(&pool, id).await?;
    assert_eq!(run.record.failed_cases, 0);
    let results = run.results.ok_or("results")?;
    assert_eq!(results.len(), 9);
    for policy in results.chunks(3) {
        let [today, slow, more] = policy else {
            return Err("three conditions".into());
        };
        let due = |row: &CaseTrials| row.trials()[0].lines_due;
        assert_eq!((due(slow), due(more)), (due(today), due(today)));
        assert_ne!(slow.outcome, today.outcome);
        assert_ne!(more.outcome, today.outcome);
    }
    // Each condition gives a policy the same changed items.
    for policy in results.chunks(3) {
        assert!(
            policy
                .iter()
                .all(|row| row.item_changes == policy[0].item_changes)
        );
    }
    Ok(())
}

/// Ends every BOM revision on this day. A longer range has no valid revision.
async fn end_revisions(pool: &PgPool, end: i32) -> sqlx::Result<()> {
    sqlx::query("UPDATE bom_revision SET expiration_at = $1::date")
        .bind(day(end))
        .execute(pool)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_example_with_events_plans_a_loss_in_two_policies(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    sqlx::query("UPDATE bom_operation o SET operation_yield_pct = 99
         WHERE NOT EXISTS (SELECT FROM item_source s JOIN item_planning_policy p USING (item_id, site_location_id)
                           WHERE s.bom_revision_id = o.bom_revision_id AND p.phantom)").execute(&pool).await?;
    sqlx::query("UPDATE bom_operation_line SET component_yield_pct = 98")
        .execute(&pool)
        .await?;
    let settings: Value = serde_json::from_str(include_str!("../examples/events.json"))?;
    let answer = check_settings(&pool, &settings).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    let cases = answer.cases.as_ref().ok_or("cases")?;
    assert_eq!(cases.len(), 3);
    for case in cases {
        assert_eq!(case.error_message, None);
    }
    let changed = |case: usize| -> Vec<(&str, bool)> {
        // Purchased items have no planned yield and no BOM.
        let rows = cases[case].item_changes.iter().filter(|row| row.items > 0);
        let mut rows: Vec<_> = rows.map(|row| (row.setting, row.changed > 0)).collect();
        rows.sort_unstable();
        rows.dedup();
        rows
    };
    assert_eq!(changed(0), [("order_early_days", true)]);
    assert_eq!(changed(1), [("order_early_days", true)]);
    assert_eq!(
        changed(2),
        [("component_yield_pct", true), ("operation_yield_pct", true)]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_horizon_that_the_data_does_not_cover_fails_only_its_policy(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    end_revisions(&pool, 130).await?;
    let mut settings = document(6);
    settings["policies"][0]["name"] = json!("base");
    // The slow part needs 60 days, and the last plan covers 45. So 5 more days fit.
    settings["vary"] = json!([
        {"place": "item_settings", "setting": "order_early_days",
         "values": [{"set": 5}, {"set": 40}, {"set": 60}, {"set": 90}]},
        {"place": "item_settings", "setting": "safety_stock_days", "values": [{"set": 4}]}
    ]);
    let answer = check_settings(&pool, &settings).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    let cases = answer.cases.as_ref().ok_or("cases")?;
    let failed: Vec<_> = cases
        .iter()
        .map(|case| case.error_message.is_some())
        .collect();
    assert_eq!(failed, [false, false, true, true, true, false]);
    for case in &cases[2..5] {
        let message = case.error_message.as_deref().ok_or("message")?;
        assert!(
            message.starts_with("The changed data needs records until 2026-"),
            "{message}"
        );
        assert!(
            message.contains("needs exactly one active BOM revision"),
            "{message}"
        );
        assert!(!case.item_changes.is_empty());
    }
    let id = complete(&pool, &settings).await?;
    let results = read_run(&pool, id).await?.results.ok_or("results")?;
    let failed: Vec<_> = results.iter().map(|row| row.outcome.is_err()).collect();
    assert_eq!(failed, [false, false, true, true, true, false]);

    // The first policy is the base of the comparison.
    settings["policies"][0]["item_settings"] = json!({"order_early_days": {"set": 60}});
    settings["vary"] = json!(null);
    let answer = check_settings(&pool, &settings).await?;
    assert!(!answer.can_start);
    let message = &answer.cases.as_ref().ok_or("cases")?[0].error_message;
    assert!(message.is_some());
    let run = start(&pool, &settings).await?;
    let error = run.complete(|_| ()).await.err().ok_or("failed")?;
    assert!(error.is_run_failed(), "{error}");
    Ok(())
}

/// A slow condition needs later data too, and it changes no item.
#[sqlx::test(migrations = "../../migrations")]
async fn a_condition_that_the_data_does_not_cover_names_no_items(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    end_revisions(&pool, 130).await?;
    let mut settings = document(6);
    settings["conditions"] = json!([
        {"name": "today"},
        {"name": "slow suppliers", "supplier_lead_time_days": {"set": 200}}
    ]);
    let answer = check_settings(&pool, &settings).await?;
    // The first policy is the base in each condition.
    assert!(!answer.can_start);
    let cases = answer.cases.as_ref().ok_or("cases")?;
    assert_eq!(cases[0].error_message, None);
    let message = cases[1].error_message.as_deref().ok_or("message")?;
    assert!(
        message.starts_with("The changed data needs records until 2026-"),
        "{message}"
    );
    assert!(cases[1].item_changes.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_horizon_of_an_extra_day_costs_only_its_policy_extra_days(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    end_revisions(&pool, 210).await?;
    // The sale of the cap is due on day 10, and nobody can make the cap.
    let mut settings = document(12);
    settings["max_extra_days"] = json!(60);
    let alone = check_settings(&pool, &settings).await?;
    settings["vary"] = json!([
        {"place": "item_settings", "setting": "order_early_days", "values": [{"set": 40}]}
    ]);
    let answer = check_settings(&pool, &settings).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    let cases = answer.cases.as_ref().ok_or("cases")?;
    assert!(
        cases.iter().all(|case| case.error_message.is_none()),
        "{cases:?}"
    );
    let run_warnings = |answer: &CheckAnswer| {
        let rows = answer.warnings.iter();
        rows.filter(|text| text.starts_with("The run has ")).count()
    };
    assert_eq!((run_warnings(&alone), run_warnings(&answer)), (0, 0));
    let own =
        "Policy Order early: 40: the extra days end early, because its plans need data until ";
    let own = answer.warnings.iter().filter(|text| text.starts_with(own));
    assert_eq!(own.count(), 1, "{:?}", answer.warnings);

    // So the base uses all of its extra days.
    let id = complete(&pool, &settings).await?;
    let results = read_run(&pool, id).await?.results.ok_or("results")?;
    let extra: Vec<_> = results
        .iter()
        .map(|row| row.trials()[0].extra_days)
        .collect();
    assert_eq!(extra[0], Some(60));
    assert!(extra[1] < Some(60) && extra[1] > Some(0), "{extra:?}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_changed_value_that_mrp_refuses_fails_only_its_policy(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // MRP fills up the stock of two parts. The maximum must be above the reorder point.
    sqlx::query(
        "UPDATE item_planning_policy SET planning_method = 'rop', lot_sizing_rule = 'min_max',
                reorder_point_qty = 5, max_stock_qty = 30
         WHERE item_id = ANY($1)",
    )
    .bind(vec![f.shell, f.bolt])
    .execute(&pool)
    .await?;
    let mut settings = document(4);
    settings["vary"] = json!([
        {"place": "item_settings", "setting": "max_stock_qty", "values": [{"set": "4"}, {"set": "9"}]}
    ]);
    let answer = check_settings(&pool, &settings).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    let cases = answer.cases.as_ref().ok_or("cases")?;
    let message = cases[1].error_message.as_deref().ok_or("refused")?;
    let start = "MRP refuses the changed data for the plan of 2026-01-05: 2 items are not valid: \
                 test-bolt at test-site, test-shell at test-site. ";
    assert!(message.starts_with(start), "{message}");
    assert!(message.contains("max_stock_qty"), "{message}");
    assert_eq!(cases[1].item_changes[0].changed, 2);
    assert!(cases[0].error_message.is_none() && cases[2].error_message.is_none());

    let id = complete(&pool, &settings).await?;
    let stored = read_run(&pool, id).await?;
    let results = stored.results.ok_or("results")?;
    assert_eq!(
        results[1].outcome.as_ref().err().map(String::as_str),
        Some(message)
    );
    assert!(results[0].outcome.is_ok() && results[2].outcome.is_ok());

    // The first policy is the base, so its fault prevents the start.
    settings["policies"][0]["item_settings"] = json!({"max_stock_qty": {"set": "4"}});
    settings["vary"] = json!(null);
    assert!(!check_settings(&pool, &settings).await?.can_start);
    Ok(())
}

/// Somebody can write a fraction with SQL, before or after the type gets whole units.
#[sqlx::test(migrations = "../../migrations")]
async fn a_stored_fraction_of_a_whole_item_stops_the_start_with_its_record(
    pool: PgPool,
) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    sqlx::query("UPDATE unit_of_measure_type SET whole_units = true")
        .execute(&pool)
        .await?;
    let answer = check_settings(&pool, &document(4)).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    sqlx::query(
        "INSERT INTO demand_forecast (id, item_id, site_location_id, demand_pool_id, bucket_date,
                                      quantity, uom_id)
         SELECT uuidv7(), i.id, $2, default_demand_pool_id(), $3, 2.5, i.stock_uom_id
         FROM item i WHERE i.id = $1",
    )
    .bind(f.pump)
    .bind(f.west.site.id)
    .bind(day(3))
    .execute(&pool)
    .await?;
    let answer = check_settings(&pool, &document(4)).await?;
    assert!(!answer.can_start);
    let [text] = &errors(&answer)[..] else {
        return Err(format!("{:?}", answer.errors).into());
    };
    let expected = "quantity is 2.5 for forecast test-pump at test-site on 2026-01-08, but item \
                    test-pump has whole units";
    assert!(text.ends_with(expected), "{text}");
    Ok(())
}

// Test 24 of the whole units.
#[sqlx::test(migrations = "../../migrations")]
async fn a_change_that_breaks_whole_units_fails_its_policy_and_names_the_items(
    pool: PgPool,
) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // One started pump with a yield of 99 percent gives no good one.
    sqlx::raw_sql(
        "UPDATE unit_of_measure_type SET whole_units = true;
         UPDATE bom_operation SET operation_yield_pct = 100;
         UPDATE item_source s SET max_order_qty = 1 FROM item i
             WHERE i.id = s.item_id AND i.number = 'test-pump';",
    )
    .execute(&pool)
    .await?;
    let mut settings = document(4);
    settings["event_variants"] = json!({"random_scrap_pct": [{"low": "0", "high": "2"}]});
    settings["vary"] = json!([
        {"place": "item_settings", "setting": "operation_yield_pct", "values": [{"set": "99"}]},
        {"place": "item_settings", "setting": "safety_stock_qty", "group": "finished",
         "values": [{"set": "10.5"}, {"set": "10"}]}
    ]);
    let answer = check_settings(&pool, &settings).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    let cases = answer.cases.as_ref().ok_or("cases")?;
    let texts: Vec<_> = cases.iter().map(|case| &case.error_message).collect();
    let [None, Some(no_good), Some(half), None] = texts[..] else {
        return Err(format!("{texts:?}").into());
    };
    let refused = "MRP refuses the changed data for the plan of 2026-01-05: ";
    for text in [no_good, half] {
        assert!(text.starts_with(refused), "{text}");
        assert!(text.contains("test-pump at test-site"), "{text}");
    }
    assert!(
        no_good.contains("an order that starts 1 gives no whole good unit"),
        "{no_good}"
    );
    assert!(half.contains("safety_stock_qty is 10.5"), "{half}");
    assert!(half.contains("has whole units"), "{half}");
    Ok(())
}

// The slowest condition decides, because all cases have the same days.
#[sqlx::test(migrations = "../../migrations")]
async fn slower_suppliers_make_the_default_warm_up_longer(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = document(4);
    let fields = settings.as_object_mut().ok_or("object")?;
    fields.remove("warm_up_days");
    let warm_up = async |settings: &Value| -> TestResult<(Option<u32>, Option<u32>)> {
        let answer = check_settings(&pool, settings).await?;
        assert_eq!(errors(&answer), Vec::<String>::new());
        Ok((answer.warm_up_days, answer.longest_chain_days))
    };
    assert_eq!(warm_up(&settings).await?, (Some(120), Some(72)));
    let slow = json!({"name": "slow suppliers", "supplier_lead_time_days": {"set": 200}});
    settings["conditions"] = json!([{"name": "today"}, slow]);
    let (days, chain) = warm_up(&settings).await?;
    assert_eq!(days, chain);
    assert!(days > Some(200), "{days:?}");
    // An entry of vary counts too, and other changes do not.
    let mut varied = settings.clone();
    varied["conditions"] = json!([{"name": "today", "sales_qty": {"percent": "50"}}]);
    assert_eq!(warm_up(&varied).await?, (Some(120), Some(72)));
    varied["vary"] = json!([{"place": "conditions", "setting": "supplier_lead_time_days",
                             "values": [{"set": 200}]}]);
    assert_eq!(warm_up(&varied).await?, (days, chain));
    // The start stores the same number.
    let run = start(&pool, &settings).await?;
    let record = read_record(&pool, run.run_id()).await?;
    assert_eq!(record.settings["warm_up_days"], json!(days));
    drop(run);

    // A database with these lead times has the same chain.
    sqlx::query("UPDATE item_source SET lead_time_days = 200 WHERE source_type = 'buy'")
        .execute(&pool)
        .await?;
    settings["conditions"] = json!(null);
    assert_eq!(warm_up(&settings).await?, (days, chain));
    Ok(())
}

const NO_SALE: &str =
    "No sale is due on the first simulated day, so the factory has little work then.";

#[sqlx::test(migrations = "../../migrations")]
async fn the_estimate_needs_a_completed_run_of_this_version(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    assert_eq!(last_speed(&pool).await?, None);
    let id = complete(&pool, &document(4)).await?;
    let speed = last_speed(&pool).await?.ok_or("speed")?;
    assert_eq!((speed.run_id, speed.threads), (id, 2));
    assert_eq!(
        read_record(&pool, id).await?.seconds_per_replan,
        Some(speed.seconds_per_replan)
    );

    // A check works during a run and shows this run only after its end.
    let running = start(&pool, &document(4)).await?;
    let mut settings = document(40);
    settings["threads"] = json!(1);
    let answer = check_settings(&pool, &settings).await?;
    let estimate = answer.estimate.as_ref().ok_or("estimate")?;
    let seconds = (speed.seconds_per_replan * Decimal::from(40)).ceil();
    assert_eq!(Decimal::from(estimate.seconds), seconds);
    assert_eq!(estimate.from_run, id.to_string());
    assert_eq!((estimate.from_run_threads, estimate.threads), (2, 1));
    let threads = "another number of threads. That run had 2, and this one has 1.";
    assert!(answer.warnings.iter().any(|text| text.ends_with(threads)));
    let text = format_check(&answer);
    assert!(text.starts_with("The simulation can start.\n"), "{text}");
    assert!(
        text.contains("\nTrials: 1. MRP runs: 40. Schedules: 40.\nExpected time: 0 h "),
        "{text}"
    );
    // Six MRP runs with their schedules, and 34 schedules alone with 0.4 units each.
    settings["policies"][0]["replan_days"] = json!(7);
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!((answer.mrp_runs, answer.replans), (Some(6), Some(40)));
    let seconds = (speed.seconds_per_replan * Decimal::new(196, 1)).ceil();
    let estimate = answer.estimate.as_ref().ok_or("estimate")?;
    assert_eq!(Decimal::from(estimate.seconds), seconds);
    drop(running);

    sqlx::query("ALTER TABLE sim_run DISABLE TRIGGER USER")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE sim_run SET engine_version = 'old'")
        .execute(&pool)
        .await?;
    assert_eq!(last_speed(&pool).await?, None);
    assert_eq!(check_settings(&pool, &settings).await?.estimate, None);
    Ok(())
}

/// Adds the forecast scenario `much`, which no plan can cover.
async fn add_large_forecast(pool: &PgPool, f: &Factory) -> TestResult {
    // One lot has at most six pumps, and MRP refuses more than 100,000 lots per item, site and day.
    sqlx::query(
        "INSERT INTO demand_forecast (id, item_id, site_location_id, demand_pool_id, bucket_date,
                                      quantity, uom_id, scenario)
         SELECT uuidv7(), i.id, l.id, default_demand_pool_id(), $2, 1000000, i.stock_uom_id, 'much'
         FROM item i, location l WHERE i.id = $1 AND l.number = 'test-site'",
    )
    .bind(f.pump)
    .bind(day(20))
    .execute(pool)
    .await?;
    Ok(())
}

// Two policies of `vary` in two conditions. One of them always fails.
#[sqlx::test(migrations = "../../migrations")]
async fn each_policy_of_vary_has_a_difference_to_the_first_one(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    add_large_forecast(&pool, &f).await?;
    let mut settings = document(12);
    settings["trials"] = json!(2);
    settings["event_variants"] = json!({
        "run_time_pct": [{"low": "0", "high": "0"}, {"low": "900", "high": "900"}]
    });
    settings["vary"] = json!([
        vary("combine_days", json!([30])),
        vary("forecast_scenario", json!(["much"]))
    ]);
    let id = complete(&pool, &settings).await?;
    let stored = read_run(&pool, id).await?;
    assert_eq!(stored.record.failed_cases, 2);
    let results = stored.results.ok_or("results")?;

    let metrics = [
        "stock_value",
        "item_supply_cost_difference",
        "job_cost_difference",
        "cause_source_received",
    ];
    let mut request = MetricRequest {
        metrics: metrics.map(str::to_owned).into(),
        by: vec!["policy".into(), "condition".into()],
        base_policy: Some(1),
        difference: Some(DifferenceType::OfStatistics),
        limit: 10,
        ..MetricRequest::default()
    };
    let answer = json!(read_metrics(&pool, id, &request).await?);
    assert_eq!(
        answer["base"]["policy"],
        json!({"value": 1, "label": "base"})
    );
    assert_eq!(
        answer["dimensions"][0]["members"][1]["label"],
        results[2].policy
    );
    assert_eq!(answer["total"], 4);
    let mean = |values: &Value, metric: &str| -> TestResult<Decimal> {
        let text = values[metric]["mean"].as_str().ok_or("a mean")?;
        Ok(text.parse()?)
    };
    let mut changed = 0;
    for row in answer["rows"].as_array().ok_or("rows")? {
        let number = |name: &str| row["by"][name].as_u64().ok_or("a number");
        let (policy, condition) = (number("policy")?, number("condition")?);
        let stock = |policy: u64| {
            let case = results.iter().find(|case| {
                let (one, other) = case.case.numbers();
                (u64::from(one), u64::from(other)) == (policy, condition)
            });
            let trials = case.map(|case| case.trials()).unwrap_or_default();
            let sum: Decimal = trials.iter().map(|trial| trial.stock_value_avg).sum();
            sum / Decimal::from(2)
        };
        let expected = stock(policy) - stock(1);
        let found = mean(&row["difference"], "stock_value")?;
        // Both means are rounded to six places.
        assert!((found - expected).abs() < Decimal::new(1, 5), "{row}");
        changed += usize::from(!expected.is_zero());
        // The sums of the items belong to the trials of one case.
        let values = &row["values"];
        let jobs = mean(values, "job_cost_difference")? + mean(values, "cause_source_received")?;
        let items = mean(values, "item_supply_cost_difference")?;
        assert!((items - jobs).abs() < Decimal::new(1, 4), "{items} {jobs}");
    }
    assert!(changed > 0);
    let sides = |answer: &Value| -> Vec<Value> {
        let failed = answer["failed"].as_array().into_iter().flatten();
        failed
            .map(|row| json!([row["policy"], row["condition"], row["side"]]))
            .collect()
    };
    assert_eq!(
        sides(&answer),
        [json!([3, 1, "shown"]), json!([3, 2, "shown"])]
    );
    let message = answer["failed"][0]["error_message"].as_str();
    assert!(
        message.is_some_and(|text| text.contains("test-pump")),
        "{message:?}"
    );

    // Without any result of the base, the rows keep their values.
    request.base_policy = Some(3);
    request.filters.policy = Some([1, 2].into());
    let answer = json!(read_metrics(&pool, id, &request).await?);
    assert_eq!(
        sides(&answer),
        [json!([3, 1, "base"]), json!([3, 2, "base"])]
    );
    assert_eq!(answer["total"], 4);
    for row in answer["rows"].as_array().ok_or("rows")? {
        assert!(mean(&row["values"], "stock_value").is_ok());
        assert_eq!(
            (&row["base"], &row["difference"]),
            (&Value::Null, &Value::Null)
        );
    }
    Ok(())
}

// Test 8 of the order on data of the database.
#[sqlx::test(migrations = "../../migrations")]
async fn a_policy_that_fails_later_keeps_the_results_of_the_first_one(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    add_large_forecast(&pool, &f).await?;
    let mut settings = document(6);
    settings["trials"] = json!(3);
    settings["vary"] = json!([vary("forecast_scenario", json!(["much"]))]);
    settings["max_extra_days"] = json!(10);
    let answer = check_settings(&pool, &settings).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    let id = complete(&pool, &settings).await?;
    let stored = read_run(&pool, id).await?;
    let record = &stored.record;
    assert_eq!(
        (record.status, record.failed_cases),
        (RunStatus::Completed, 1)
    );
    // The plans that nobody made count as done, also those of the extra days. The check
    // counts without them.
    assert_eq!((record.trials_done, record.replans_done), (6, 96));
    assert_eq!(answer.replans, Some(36));
    let results = stored.results.ok_or("results")?;
    assert_eq!(results[0].trials().len(), 3);
    let message = results[1].outcome.as_ref().err().ok_or("failed")?;
    assert!(
        message.starts_with("trial 1, plan of 2026-01-05: MRP failed: "),
        "{message}"
    );
    assert!(message.contains("test-pump"), "{message}");
    let rows = sqlx::query("SELECT DISTINCT policy_number FROM sim_result")
        .fetch_all(&pool)
        .await?;
    let numbers: Vec<i32> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(numbers, [1]);

    // The first policy is the base of the comparison, so its failure ends the run.
    settings["policies"][0]["forecast_scenario"] = json!("much");
    let run = start(&pool, &settings).await?;
    let id = run.run_id();
    let error = run.complete(|_| ()).await.err().ok_or("failed")?;
    assert!(error.is_run_failed(), "{error}");
    let record = read_record(&pool, id).await?;
    let message = record.error_message.ok_or("message")?;
    assert!(
        message.starts_with("policy \"base\", trial 1, plan of 2026-01-05: "),
        "{message}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_row_limit_of_a_plan_has_no_effect(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut results = Vec::new();
    for limit in [None, Some(5_i64)] {
        sqlx::query("UPDATE system_setting SET max_plan_rows = $1")
            .bind(limit)
            .execute(&pool)
            .await?;
        let id = complete(&pool, &document(6)).await?;
        results.push(read_run(&pool, id).await?.results);
    }
    assert_eq!(results[0], results[1]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_combination_of_the_event_variants_is_a_condition(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = document(12);
    settings["trials"] = json!(2);
    settings["event_variants"] = json!({
        "run_time_pct": [{"low": "0", "high": "0"}, {"low": "900", "high": "900"}],
        "setup_time_pct": [{"low": "-10", "high": "10"}]
    });
    settings["vary"] = json!([vary("max_days_early", json!([-1]))]);
    let answer = check_settings(&pool, &settings).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    let expected = ["Random run time: 0 %", "Random run time: +900 %"];
    assert_eq!(names(&answer.conditions), expected);
    assert_eq!(answer.conditions[1]["event_variants"]["run_time_pct"], 2);
    assert_eq!(answer.conditions[1]["event_variants"]["setup_time_pct"], 1);
    assert_eq!((answer.trials, answer.replans), (Some(8), Some(96)));

    let id = complete(&pool, &settings).await?;
    let stored = read_run(&pool, id).await?;
    let record = &stored.record;
    assert_eq!((record.trials_done, record.replans_done), (8, 96));
    let varied: Vec<_> = record.varied_conditions().into_iter().collect();
    assert_eq!(varied, ["event_variants.run_time_pct"]);
    let results = stored.results.as_ref().ok_or("results")?;
    let of: Vec<_> = results
        .iter()
        .map(|row| (&*row.policy, &*row.condition, row.trials().len()))
        .collect();
    let policies = ["base", "Early start: -1"];
    let all = policies.map(|policy| expected.map(|condition| (policy, condition, 2)));
    assert_eq!(of, all.concat());
    // Ten times the run time needs more hours and leaves more lines open.
    let [quick, slow] = [0, 1].map(|index| &results[index].trials()[0]);
    assert!(slow.lines_on_time < quick.lines_on_time, "{slow:?}");

    // Each table has the rows of both conditions, and the text names both.
    for table in [
        "sim_result",
        "sim_item_cost",
        "sim_daily",
        "sim_site_daily",
        "sim_line_result",
        "sim_item_daily",
        "sim_center_daily",
        "sim_vendor_result",
    ] {
        let sql =
            format!("SELECT DISTINCT policy_number, condition_number FROM {table} ORDER BY 1, 2");
        let numbers: Vec<(i32, i32)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .fetch_all(&pool)
            .await?;
        assert_eq!(numbers, [(1, 1), (1, 2), (2, 1), (2, 2)], "{table}");
    }
    let text = format_run(&stored);
    assert!(text.contains("base / Random run time: +900 %"), "{text}");
    let request = MetricRequest {
        metrics: vec!["lines_on_time".into()],
        by: vec!["condition".into()],
        filters: MetricFilters {
            policy: Some([1].into()),
            ..MetricFilters::default()
        },
        limit: 10,
        ..MetricRequest::default()
    };
    let metrics = json!(read_metrics(&pool, id, &request).await?);
    let members = &metrics["dimensions"][0]["members"];
    assert_eq!(members[1]["label"], expected[1]);
    assert_eq!(members[1]["details"]["event_variants"]["run_time_pct"], 2);
    assert_eq!(metrics["total"], 2);

    // The stored settings make the same conditions again and not more of them.
    let again = check_settings(&pool, &record.start_settings()).await?;
    assert_eq!(names(&again.conditions), expected);
    assert_eq!(names(&again.policies), policies);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_with_too_many_daily_values_cannot_start(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = document(572);
    let policies =
        (1..=50).map(|n| json!({"name": n.to_string(), "display_horizon_days": DISPLAY}));
    settings["policies"] = policies.collect();
    settings["trials"] = json!(1_000);
    let places: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT DISTINCT item_id, site_location_id FROM item_source) s",
    )
    .fetch_one(&pool)
    .await?;
    let centers: i64 = sqlx::query_scalar("SELECT count(*) FROM work_center")
        .fetch_one(&pool)
        .await?;
    let message = format!(
        "gives ({places} items at sites + {centers} work centers) * 572 days * 5 cases * 1000 \
         trials = 40040000 daily values. The limit is 40000000. The case count includes only \
         cases in memory together. Reduce the threads, trials or days."
    );
    let answer = check_settings(&pool, &settings).await?;
    assert!(!answer.can_start);
    let expected = json!([{"code": "too_many_values", "field": "trials", "message": message}]);
    assert_eq!(json!(answer.errors), expected);

    // A start without a check fails before its first trial.
    let run = start(&pool, &settings).await?;
    let id = run.run_id();
    let error = run.complete(|_| ()).await.expect_err("too many values");
    assert!(error.is_run_failed(), "{error}");
    let record = read_record(&pool, id).await?;
    assert_eq!((record.status, record.replans_done), (RunStatus::Failed, 0));
    let text = record.error_message.unwrap_or_default();
    let line = text.lines().next().unwrap_or_default();
    assert_eq!(
        line,
        format!("invalid simulation settings: trials {message}")
    );

    settings["days"] = json!(90);
    settings["trials"] = json!(10);
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!(errors(&answer), Vec::<String>::new());
    assert!(answer.can_start);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn vary_conditions_counts_single_changes_and_pairs(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let mut settings = document(4);
    settings["vary"] = json!([
        {"place":"conditions","setting":"supplier_lead_time_days","values":[{"set":3},{"set":4}]},
        {"place":"conditions","setting":"sales_qty","values":[{"percent":"10"}]}
    ]);
    let answer = check_settings(&pool, &settings).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    assert_eq!(
        names(&answer.conditions),
        [
            "stored data",
            "Supplier lead time: 3",
            "Supplier lead time: 4",
            "Sales quantity: +10 %"
        ]
    );
    assert_eq!(answer.replans, Some(16));

    settings["vary_combinations"] = json!(true);
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!(
        names(&answer.conditions),
        [
            "stored data",
            "Supplier lead time: 3; Sales quantity: +10 %",
            "Supplier lead time: 4; Sales quantity: +10 %"
        ]
    );
    assert_eq!(answer.replans, Some(12));

    settings["vary"][1]["values"] = (1..=500)
        .map(|n| json!({"percent":n.to_string()}))
        .collect();
    let answer = check_settings(&pool, &settings).await?;
    assert_eq!(
        errors(&answer),
        ["too_many_cases vary gives 1 policy * 1001 conditions = 1001 cases. The limit is 1000."]
    );
    Ok(())
}
