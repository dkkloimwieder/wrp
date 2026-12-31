//! Complete simulations in conditions that change the stored data.

#[path = "common/factory.rs"]
mod factory;

use factory::{Factory, TestResult, settings};
use mrp_core::fixture::day;
use serde_json::{Value, json};
use sim_core::result::TrialValues;
use sim_core::settings::{Change, Condition, RunSettings, STORED_DATA};
use sqlx::PgPool;
use wamn_sim::metric::{MetricFilters, MetricRequest, read_metrics};
use wamn_sim::{Error, StoredRun, check_settings, read_run, start_run};

fn percent<T>(percent: i64) -> Option<Change<T>> {
    Some(Change::Percent(percent.into()))
}

/// Fifteen days with two policies and at most 60 extra days.
fn short(conditions: Vec<Condition>) -> RunSettings {
    let mut settings = settings(12, &["base", "every fifth day"]);
    settings.warm_up_days = 3;
    settings.max_extra_days = 60;
    settings.policies[1].replan_days = 5;
    settings.conditions = conditions;
    settings
}

async fn simulate(pool: &PgPool, run: RunSettings) -> Result<StoredRun, Error> {
    let run = loop {
        match start_run(pool, run.clone().into()).await {
            // PostgreSQL frees the lock of the last run a moment later.
            Err(error) if error.is_run_in_progress() => {}
            run => break run?,
        }
    };
    let id = run.run_id();
    run.complete(|_| {}).await?;
    read_run(pool, id).await
}

/// The trials of the policies in one condition.
fn trials(run: &StoredRun, condition: &str) -> Vec<Vec<TrialValues>> {
    let cases = run.results.iter().flatten();
    let cases = cases.filter(|case| case.condition == condition);
    cases.map(|case| case.trials().to_vec()).collect()
}

/// Every value that must not see the extra days.
fn counted(run: &StoredRun, condition: &str) -> Vec<TrialValues> {
    let rows = trials(run, condition).into_iter().flatten();
    rows.map(|trial| TrialValues {
        lines_on_time: 0,
        lines_late: 0,
        lines_not_shipped: 0,
        average_days_late: None,
        max_days_late: None,
        average_age_not_shipped: None,
        extra_days: None,
        ..trial
    })
    .collect()
}

/// The estimated and the real cost of each item in one condition.
async fn costs(pool: &PgPool, run: &StoredRun, condition: i32) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT (to_jsonb(c) - 'sim_run_id' - 'condition_number' - 'condition_name')::text
         FROM sim_item_cost c WHERE sim_run_id = $1 AND condition_number = $2
         ORDER BY policy_number, item_id, site_location_id",
    )
    .bind(run.record.id)
    .bind(condition)
    .fetch_all(pool)
    .await
}

/// Slower and larger, with sales that become known late.
fn hard_times() -> Condition {
    Condition {
        supplier_lead_time_days: percent(100),
        transfer_days: percent(200),
        sales_qty: percent(100),
        sales_known_days: Some(Change::Set(6)),
        ..Condition::new("hard times")
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_condition_gives_the_results_of_a_changed_database(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let stored = Condition::new(STORED_DATA);
    let both = simulate(&pool, short(vec![stored.clone(), hard_times()])).await?;
    let only = simulate(&pool, short(vec![stored.clone()])).await?;
    // A changed condition has no effect on the results of the stored data.
    assert_eq!(trials(&both, STORED_DATA), trials(&only, STORED_DATA));
    assert_eq!(costs(&pool, &both, 1).await?, costs(&pool, &only, 1).await?);

    sqlx::raw_sql(
        "UPDATE item_source SET lead_time_days = lead_time_days * 2 WHERE source_type = 'buy';
         UPDATE item_source SET lead_time_days = lead_time_days * 3 WHERE source_type = 'transfer';
         UPDATE sales_order_line SET ordered_quantity = ordered_quantity * 2;
         UPDATE sales_order_line_release SET quantity = quantity * 2",
    )
    .execute(&pool)
    .await?;
    let late = Condition {
        sales_known_days: Some(Change::Set(6)),
        ..stored
    };
    let changed = simulate(&pool, short(vec![late])).await?;
    assert_eq!(trials(&both, "hard times"), trials(&changed, STORED_DATA));
    let expected = costs(&pool, &changed, 1).await?;
    assert_eq!(costs(&pool, &both, 2).await?, expected);
    assert_ne!(trials(&both, "hard times"), trials(&both, STORED_DATA));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_longer_setup_keeps_the_estimated_cost_and_takes_more_hours(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let long = Condition {
        setup_time: percent(100),
        ..Condition::new("long setup")
    };
    let mut run = short(vec![Condition::new(STORED_DATA), long]);
    // One lot for each need in both conditions, so the number of setups is equal.
    run.policies.truncate(1);
    run.policies[0].plan_capacity = Some(false);
    let run = simulate(&pool, run).await?;
    let [stored, long] = [STORED_DATA, "long setup"].map(|name| trials(&run, name)[0][0].clone());
    assert!(long.setup_hours > stored.setup_hours, "{long:?}");
    let costs: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT count(*), count(DISTINCT standard_cost) FROM sim_item_cost
         WHERE sim_run_id = $1 GROUP BY item_id, site_location_id",
    )
    .bind(run.record.id)
    .fetch_all(&pool)
    .await?;
    assert!(
        !costs.is_empty() && costs.iter().all(|row| *row == (2, 1)),
        "{costs:?}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_plan_that_mrp_refuses_in_the_extra_days_does_not_fail_a_changed_case(
    pool: PgPool,
) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // MRP allows 100,000 lots per item, site and day. The plan of day 23 is the first one
    // that knows this sale.
    sqlx::query(
        "UPDATE item_source SET min_order_qty = 0, max_order_qty = 1, order_multiple = NULL
                 WHERE item_id = $1",
    )
    .bind(f.bolt)
    .execute(&pool)
    .await?;
    let order = f.west.sales_order("bolts").await?;
    f.west.sales_line(order, 1, f.bolt, 10_000, 0, 25).await?;
    let known = Condition {
        supplier_lead_time_days: Some(Change::Set(30)),
        sales_known_days: Some(Change::Set(2)),
        ..Condition::new("known late")
    };
    let more = Condition {
        name: "more".into(),
        sales_qty: percent(1_000),
        ..known.clone()
    };
    let mut settings = short(vec![known, more]);
    settings.policies.truncate(1);
    let check = check_settings(&pool, &document(&settings)?).await?;
    assert!(check.can_start, "{:?}", check.errors);
    let cases = check.cases.ok_or("cases")?;
    assert!(cases.iter().all(|case| case.error_message.is_none()));

    let run = simulate(&pool, settings.clone()).await?;
    assert_eq!(run.record.failed_cases, 0);
    let warnings = run.record.warnings.clone().ok_or("warnings")?;
    let ends: Vec<_> = warnings
        .iter()
        .filter(|text| text.contains("extra days end"))
        .collect();
    let [end] = ends[..] else {
        return Err(format!("one warning, got {warnings:?}").into());
    };
    let expected = format!("the extra days end before {}, because ", day(23));
    assert!(end.contains("more") && end.contains(&expected), "{end}");

    // The counted values do not see the extra days.
    settings.max_extra_days = 0;
    let without = simulate(&pool, settings).await?;
    for name in ["known late", "more"] {
        assert_eq!(counted(&run, name), counted(&without, name), "{name}");
    }
    Ok(())
}

/// The JSON document of these settings.
fn document(settings: &RunSettings) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::to_value(settings)
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_much_longer_lead_time_reads_a_longer_range(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let slow = Condition {
        supplier_lead_time_days: Some(Change::Set(500)),
        ..Condition::new("slow suppliers")
    };
    let both = short(vec![Condition::new(STORED_DATA), slow]);
    let check = check_settings(&pool, &document(&both)?).await?;
    assert!(check.can_start, "{:?}", check.errors);
    let run = simulate(&pool, both).await?;
    let only = simulate(&pool, short(vec![Condition::new(STORED_DATA)])).await?;
    assert_eq!(trials(&run, STORED_DATA), trials(&only, STORED_DATA));
    assert_eq!(costs(&pool, &run, 1).await?, costs(&pool, &only, 1).await?);
    // The check has the list and the changes of the start.
    let names: Vec<_> = run
        .record
        .conditions()
        .into_iter()
        .map(|row| row.name)
        .collect();
    let listed: Vec<_> = check
        .conditions
        .iter()
        .map(|row| row["name"].clone())
        .collect();
    assert_eq!(listed, names);
    let changes = &check.conditions[1]["changes"];
    assert_eq!(changes["supplier_lead_time_days"]["set"], 500);
    let varied: Vec<_> = run.record.varied_conditions().into_iter().collect();
    assert_eq!(varied, ["supplier_lead_time_days"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_sales_line_has_no_quantity_if_the_shown_conditions_differ(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let changed = |name: &str, sales| Condition {
        sales_qty: sales,
        ..Condition::new(name)
    };
    let slow = Condition {
        supplier_lead_time_days: percent(50),
        ..Condition::new("slow suppliers")
    };
    let conditions = vec![
        Condition::new(STORED_DATA),
        changed("double", percent(100)),
        slow,
    ];
    let mut settings = short(conditions);
    settings.max_extra_days = 0;
    let run = simulate(&pool, settings).await?;
    // The quantities of one line for the conditions of the request.
    let quantity = async |conditions: &[u32]| -> TestResult<Value> {
        let request = MetricRequest {
            metrics: vec!["lines_due".into()],
            by: vec!["line".into(), "condition".into()],
            filters: MetricFilters {
                policy: Some([1].into()),
                condition: Some(conditions.iter().copied().collect()),
                ..MetricFilters::default()
            },
            limit: 100,
            ..MetricRequest::default()
        };
        let answer = json!(read_metrics(&pool, run.record.id, &request).await?);
        let members = answer["dimensions"][0]["members"].as_array().cloned();
        let members = members.ok_or("members")?;
        let line = members.iter().find(|row| row["label"] == "test-motors-1");
        let details = &line.ok_or("line")?["details"];
        assert_eq!(details["item"], "test-motor");
        assert!(details["need_date"].is_string());
        Ok(details["quantity"].clone())
    };
    assert_eq!(quantity(&[1]).await?, "3");
    assert_eq!(quantity(&[2]).await?, "6");
    assert_eq!(quantity(&[1, 3]).await?, "3");
    assert_eq!(quantity(&[1, 2]).await?, Value::Null);
    assert_eq!(quantity(&[1, 2, 3]).await?, Value::Null);
    Ok(())
}
