//! Tests of changes for single items, with the start of a completed run.

#[path = "common/factory.rs"]
mod factory;

use factory::{Factory, TestResult, decimal, settings};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::settings::{EventVariants, Range};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{
    Error, TestRequest, check_test, delete_runs, read_record, read_test, start_run, start_test,
};

fn request(value: Value) -> TestResult<TestRequest> {
    Ok(serde_json::from_value(value)?)
}

/// Runs two policies in two conditions with random run times.
async fn first(pool: &PgPool) -> TestResult<Uuid> {
    let mut settings = settings(20, &["base", "weekly"]);
    settings.trials = 3;
    settings.seed = 5;
    settings.max_extra_days = 0;
    settings.policies[1].replan_days = 7;
    settings.event_variants = EventVariants {
        run_time_pct: vec![
            Range::normal(decimal("0"), decimal("30")),
            Range::normal(decimal("20"), decimal("90")),
        ],
        ..EventVariants::default()
    };
    let run = start_run(pool, settings.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    Ok(id)
}

fn changes() -> Value {
    json!([
        {"item": "test-shell", "site": "test-site", "safety_stock_qty": {"set": "40"}},
        {"item": "test-pump", "site": "test-site", "order_period_days": {"set": 9}}
    ])
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_test_has_the_first_run_and_each_change(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let first = first(&pool).await?;
    let all = request(json!({"policy": 2, "items": changes(), "note": "top items"}))?;
    let check = check_test(&pool, first, &all).await?;
    assert!(check.can_start, "{:?}", check.errors);
    assert!(check.estimate.is_some());
    let names: Vec<_> = check
        .policies
        .iter()
        .map(|row| row["name"].clone())
        .collect();
    let expected = [
        "weekly",
        "Safety stock test-shell at test-site",
        "Order period test-pump at test-site",
        "All changes",
    ];
    assert_eq!(names, expected);

    let run = start_test(&pool, first, &all).await?;
    let id = run.run_id();
    let error = read_test(&pool, id, decimal("20")).await.err();
    assert!(error.is_some_and(|error| error.is_not_completed()));
    run.complete(|_| {}).await?;
    let record = read_record(&pool, id).await?;
    assert_eq!(record.settings["test"]["first_run_id"], first.to_string());
    assert_eq!(record.settings["seed"], 5);
    assert_eq!(record.start_settings().get("test"), None);
    let result = read_test(&pool, id, decimal("20")).await?;
    assert_eq!(
        (result.first_run_exists, result.base_matches_first_run),
        (true, Some(true))
    );
    assert_eq!(result.policies.len(), 3);
    let shell = &result.policies[0];
    assert_eq!(shell.change.as_ref(), changes().get(0));
    assert_eq!(shell.conditions.len(), 2);
    let case = &shell.conditions[0];
    let stock = case.stock_value.mean.ok_or("mean")?;
    assert!(stock > Decimal::ZERO, "{case:?}");
    let holding = stock * decimal("20") * Decimal::from(20) / Decimal::from(36_500);
    let mean = case.holding_cost.mean.ok_or("mean")?;
    assert!(
        (mean - holding).abs() < decimal("0.00001"),
        "{mean} and {holding}"
    );
    assert!(case.late_days.mean.is_some() && case.lines_on_time.p90.is_some());
    assert_eq!(result.policies[2].change, None);

    // Another catalog gives other results of the policy without a change.
    sqlx::query("UPDATE item SET unit_cost = 9 WHERE number = 'test-shell'")
        .execute(&pool)
        .await?;
    let one = json!({"policy": 1, "condition": 2, "items": [changes()[1]]});
    let run = start_test(&pool, first, &request(one)?).await?;
    let other = run.run_id();
    run.complete(|_| {}).await?;
    let result = read_test(&pool, other, decimal("20")).await?;
    assert_eq!(result.base_matches_first_run, Some(false));
    assert_eq!(
        (result.policies.len(), result.policies[0].conditions.len()),
        (1, 1)
    );

    // The test stays after a delete of the first run.
    delete_runs(&pool, &[first]).await?;
    let result = read_test(&pool, id, decimal("20")).await?;
    assert_eq!(
        (result.first_run_exists, result.base_matches_first_run),
        (false, None)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_wrong_test_names_its_fault(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let first = first(&pool).await?;
    let faults = async |body: Value| -> TestResult<Vec<String>> {
        let error: Option<Error> = check_test(&pool, first, &request(body)?).await.err();
        let error = error.ok_or("no error")?;
        Ok(error
            .setting_faults()
            .iter()
            .map(ToString::to_string)
            .collect())
    };
    let entry =
        json!({"item": "test-shell", "site": "test-site", "order_early_days": {"set": 400}});
    for (body, fault) in [
        (
            json!({"policy": 3, "items": changes()}),
            "policy is not a policy of the first run",
        ),
        (
            json!({"policy": 1, "condition": 3, "items": changes()}),
            "condition is not a condition of the first run",
        ),
        (
            json!({"policy": 1, "items": []}),
            "items must have from 1 to 10 entries",
        ),
        (
            json!({"policy": 1, "items": [entry]}),
            "items[0].order_early_days.set must be from 0 to 366",
        ),
        (
            json!({"policy": 1, "items": [{"item": "a", "site": "b", "order_early_days": {"purchased": {"set": 1}}}]}),
            "items[0].order_early_days.purchased is not a known setting",
        ),
    ] {
        assert_eq!(faults(body).await?.first().map(String::as_str), Some(fault));
    }
    let body = request(json!({"policy": 1, "items": changes()}))?;
    let unknown = check_test(&pool, Uuid::nil(), &body).await.err();
    assert!(unknown.is_some_and(|error| error.is_unknown_run()));
    let plain = read_test(&pool, first, decimal("20")).await.err();
    assert!(plain.is_some_and(|error| error.is_invalid_settings()));
    // An unknown item is a fault of its case, and the first policy has no such change.
    let nut = json!([{"item": "nut", "site": "test-site", "order_early_days": {"set": 1}}]);
    let answer = check_test(&pool, first, &request(json!({"policy": 1, "items": nut}))?).await?;
    let cases = answer.cases.ok_or("cases")?;
    let text = cases[2].error_message.as_deref().unwrap_or_default();
    assert!(
        text.contains("item nut at test-site has no planning policy"),
        "{text}"
    );
    Ok(())
}
