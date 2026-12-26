//! Deletion of orders, of items and of all data.

mod common;
#[path = "../../wamn-sim/tests/common/factory.rs"]
mod factory;
#[path = "clear/locks.rs"]
mod locks;
#[path = "clear/schema.rs"]
mod schema;

use anyhow::Result;
use serde_json::{Value, json};
use sqlx::PgPool;

const MRP: &str = "/api/mrp/run";
const SCHEDULE: &str = "/api/scheduling/run";
const SNAPSHOT: &str = "2026-01-05T00:00:00Z";

/// Sends a JSON body and returns the JSON answer.
async fn post(pool: &PgPool, path: &str, body: Value, status: u16) -> Result<Value> {
    let body = body.to_string();
    let media = "application/json";
    let response = common::request(pool, "POST", path, media, body.as_bytes()).await?;
    assert_eq!(response.status, status, "{path} {body} {}", response.body);
    assert_eq!(response.content_type, media);
    let answer: Value = serde_json::from_str(&response.body)?;
    if status >= 400 {
        assert!(answer["code"].is_string() && answer["message"].is_string());
    }
    Ok(answer)
}

/// Imports the small demo and gives its work centers a shift and run times.
async fn demo(pool: &PgPool) -> Result<()> {
    let data = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    post(pool, "/api/import", data, 200).await?;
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
    post(pool, "/api/import", shop, 200).await?;
    Ok(())
}
