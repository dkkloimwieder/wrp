//! Calendar groups and distributions from small stored runs.
#[path = "../../wamn-sim/tests/common/chart_run.rs"]
#[expect(dead_code, reason = "The chart tests share this fixture.")]
mod chart_run;
mod common;
use chart_run::{TestResult, store};
use serde_json::{Value, json};
use sqlx::PgPool;

async fn get(pool: &PgPool, path: &str, status: u16) -> TestResult<Value> {
    let r = common::request(pool, "GET", path, "", b"").await?;
    assert_eq!(r.content_type, "application/json");
    assert_eq!(r.status, status, "{path} {}", r.body);
    Ok(serde_json::from_str(&r.body)?)
}
#[sqlx::test(migrations = "../../migrations")]
async fn monthly_counts_include_trials_without_a_match(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let a=get(&pool,&format!("/api/simulation/{run}/metric?metric=lines_due&by=month,trial&policy=1&trial=1,2&late_class=1"),200).await?;
    let rows = a["rows"].as_array().ok_or("rows")?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["values"]["lines_due"]["value"], "0");
    assert_eq!(rows[1]["values"]["lines_due"]["value"], "1");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_month_has_eight_zero_counts(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    sqlx::raw_sql(
        "ALTER TABLE sim_daily DISABLE TRIGGER USER;
 UPDATE sim_daily SET day='2026-02-01' WHERE day='2026-01-06';
 ALTER TABLE sim_daily ENABLE TRIGGER USER",
    )
    .execute(&pool)
    .await?;
    let a=get(&pool,&format!("/api/simulation/{run}/metric/distribution?metric=lines_due&by=month&count_by=late_class&policy=1"),200).await?;
    let feb = &a["rows"][1];
    assert_eq!(feb["units"], "8");
    assert_eq!(feb["classes"][0]["share"]["mean"], "100");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn partial_month_counts_distinct_orders(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let a=get(&pool,&format!("/api/simulation/{run}/metric/distribution?metric=lines_due&count_by=month&unit=orders&policy=1&target=1"),200).await?;
    let row = &a["rows"][0];
    assert_eq!(row["left_out_months"], 0);
    assert_eq!(row["units"], "1");
    assert_eq!(row["target"]["above"]["mean"], "100");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_count_preserves_original_choices(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let a = get(
        &pool,
        &format!("/api/simulation/{run}/metric/distribution?metric=lines_due&policy=1"),
        422,
    )
    .await?;
    assert_eq!(
        a["errors"],
        json!([{"field":"count_by","metric":null,"code":"missing_parameter","message":"Add the parameter count_by.","allowed":["item","week","trial"]}])
    );
    Ok(())
}
