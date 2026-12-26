//! Deletion of orders, of items and of all data.
#![expect(
    clippy::duplicate_mod,
    reason = "both fixtures of wamn-sim use the one of wamn-mrp"
)]

mod common;
#[path = "../../wamn-sim/tests/common/factory.rs"]
mod factory;
#[path = "../../wamn-sim/tests/common/mod.rs"]
#[expect(dead_code, reason = "these tests use the items of the demo")]
mod fake;
#[path = "clear/firm.rs"]
mod firm;
#[path = "clear/items.rs"]
mod items;
#[path = "clear/locks.rs"]
mod locks;
#[path = "clear/orders.rs"]
mod orders;
#[path = "clear/reset.rs"]
mod reset;
#[path = "clear/runs.rs"]
mod runs;
#[path = "clear/schema.rs"]
mod schema;
#[path = "clear/selected.rs"]
mod selected;
#[path = "clear/simulations.rs"]
mod simulations;
#[path = "clear/story.rs"]
mod story;

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use fake::{Keys, new_run, result};
use serde_json::{Value, json};
use sqlx::PgPool;
use wamn_sim::{Counters, RunHandle, admit};

const CLEAR: &str = "/api/clear";
const IMPORT: &str = "/api/import";
const MRP: &str = "/api/mrp/run";
const SCHEDULE: &str = "/api/scheduling/run";
const FIRM: &str = "/api/mrp/planned-order/firm";
const CONVERT: &str = "/api/mrp/firm-planned-order/convert";
const SNAPSHOT: &str = "2026-01-05T00:00:00Z";
const NO_WORK: Counters = Counters {
    trials: 0,
    replans: 0,
    skipped_replans: 0,
    only_schedules: 0,
    open_replans: None,
};

/// Sends a JSON body and returns the JSON answer.
async fn post(pool: &PgPool, path: &str, body: Value, status: u16) -> Result<Value> {
    let body = body.to_string();
    let media = "application/json";
    let response = common::request(pool, "POST", path, media, body.as_bytes()).await?;
    let start = |text: &str| text.chars().take(800).collect::<String>();
    assert_eq!(
        response.status,
        status,
        "{path} {} {}",
        start(&body),
        start(&response.body)
    );
    assert_eq!(response.content_type, media);
    let answer: Value = serde_json::from_str(&response.body)?;
    if status >= 400 {
        assert!(answer["code"].is_string() && answer["message"].is_string());
    }
    Ok(answer)
}

fn small_demo() -> Result<Value> {
    Ok(serde_json::from_str(include_str!(
        "../../../examples/demo.json"
    ))?)
}

/// Imports the small demo and gives its work centers a shift and run times.
async fn demo(pool: &PgPool) -> Result<()> {
    post(pool, IMPORT, small_demo()?, 200).await?;
    let resources = ["ASSY", "MACH"].map(|center| {
        json!({
            "site_location": "PLANT", "code": center, "name": center,
            "resource_type": "work_center",
            "work_center": {"site_location": "PLANT", "number": center}, "shift_calendar": "DAY"
        })
    });
    let shop = json!({
        "shift_calendar": [{"code": "DAY", "name": "Day shift"}],
        "shift_calendar_window": [
            {"shift_calendar": "DAY", "weekday": 0, "start_time": "08:00", "end_time": "16:00"}
        ],
        "sched_resource": resources,
        "sched_bom_operation_policy": [
            {"bom_operation": "BOM-PUMP-PLANT-A-10", "fixed_run_s": 600},
            {"bom_operation": "BOM-ROTOR-PLANT-A-10", "fixed_run_s": 600}
        ]
    });
    post(pool, IMPORT, shop, 200).await?;
    Ok(())
}

async fn plan(pool: &PgPool) -> Result<Value> {
    post(pool, MRP, json!({"snapshot_at": SNAPSHOT}), 200).await
}

async fn schedule(pool: &PgPool) -> Result<Value> {
    post(pool, SCHEDULE, json!({"snapshot_at": SNAPSHOT}), 200).await
}

/// Starts a simulation that no process calculates. A lost lock needs a moment.
async fn admit_simulation(pool: &PgPool) -> Result<RunHandle> {
    loop {
        match admit(pool, &new_run()).await {
            Err(error) if error.is_run_in_progress() => {}
            run => return Ok(run?),
        }
    }
}

/// Returns rows of the demo for the foreign keys of a simulation result.
async fn demo_keys(pool: &PgPool) -> Result<Keys> {
    let (item, site, work_center) = sqlx::query_as(
        "SELECT i.id, w.site_location_id, w.id FROM item i, work_center w
         ORDER BY i.number, w.number LIMIT 1",
    )
    .fetch_one(pool)
    .await?;
    let keys = Keys {
        item,
        site,
        work_center,
    };
    Ok(keys)
}

/// Stores a completed simulation with results for an item of the demo.
async fn completed_simulation(pool: &PgPool) -> Result<()> {
    let keys = demo_keys(pool).await?;
    let mut run = admit_simulation(pool).await?;
    run.finish(&result(keys), NO_WORK).await?;
    Ok(())
}

/// Loads the demo with orders of every type and step, two plans, a schedule and a simulation.
async fn filled(pool: &PgPool) -> Result<()> {
    demo(pool).await?;
    let run = plan(pool).await?["run_id"].clone();
    let firmed = post(pool, FIRM, json!({"run": run, "filters": {}}), 200).await?;
    assert_eq!(firmed["failed"], 0);
    // Only the last purchase stays firm.
    let converted = json!({"filters": {"release_date_to": "2026-01-17"}});
    let converted = post(pool, CONVERT, converted, 200).await?;
    assert_eq!(
        (&converted["done"], &converted["failed"]),
        (&json!(5), &json!(0))
    );
    sqlx::raw_sql(include_str!("clear/progress.sql"))
        .execute(pool)
        .await?;
    plan(pool).await?;
    schedule(pool).await?;
    completed_simulation(pool).await
}

/// Returns the number and a checksum of the rows of each table.
async fn state(pool: &PgPool) -> Result<BTreeMap<String, String>> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT relname::text FROM pg_class
         WHERE relkind = 'r' AND relnamespace = 'public'::regnamespace
           AND relname <> '_sqlx_migrations'",
    )
    .fetch_all(pool)
    .await?;
    let tables = tables.iter().map(|table| {
        format!(
            "SELECT '{table}', count(*) || ' ' || coalesce(md5(string_agg(t::text, ',' ORDER BY t::text)), '')
             FROM {table} t"
        )
    });
    let sql = tables.collect::<Vec<_>>().join(" UNION ALL ");
    let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Returns the names of the tables that differ.
fn changed(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Vec<String> {
    let changed = before
        .iter()
        .filter(|(table, rows)| after[*table] != **rows);
    changed.map(|(table, _)| table.clone()).collect()
}

/// Asks for the preview and then clears. Both must give the numbers of the database.
async fn preview_and_clear(pool: &PgPool, request: &Value) -> Result<Value> {
    let before = state(pool).await?;
    let preview = post(pool, CLEAR, request.clone(), 200).await?;
    assert_eq!(changed(&before, &state(pool).await?), [""; 0]);
    assert_eq!(preview["done"], false);
    let mut confirmed = request.clone();
    confirmed["confirm"] = json!(true);
    confirmed["expected"] = preview["goes"].clone();
    let done = post(pool, CLEAR, confirmed, 200).await?;
    assert_eq!(done["done"], true);
    for part in ["goes", "stays", "runs"] {
        assert_eq!(done[part], preview[part], "{part}");
    }
    let after = post(pool, CLEAR, request.clone(), 200).await?;
    let left = after["goes"].as_object().context("goes")?;
    assert!(left.values().all(|count| count == 0), "{left:?}");
    assert_eq!(after["stays"], preview["stays"]);
    Ok(done)
}
