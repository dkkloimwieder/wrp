use super::{MRP, SNAPSHOT, call, demo, get, post, rows};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;

const SETTING: &str = "/api/setting/capacity";

async fn set(pool: &PgPool, days: Option<Value>, status: u16) -> Result<Value> {
    let mut body = json!({"plan_capacity":false,"capacity_limit_pct":90});
    if let Some(days) = days {
        body["combine_days"] = days;
    }
    call(pool, "PUT", SETTING, &serde_json::to_vec(&body)?, status).await
}

async fn run(pool: &PgPool, days: Option<Value>, status: u16) -> Result<Value> {
    let mut body = json!({"snapshot_at":SNAPSHOT});
    if let Some(days) = days {
        body["combine_days"] = days;
    }
    post(pool, MRP, body, status).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_setting_keeps_changes_and_clears_combined_days(pool: PgPool) -> Result<()> {
    for (value, expected) in [
        (None, Value::Null),
        (Some(json!(7)), json!(7)),
        (None, json!(7)),
        (Some(json!(0)), json!(0)),
        (Some(Value::Null), Value::Null),
    ] {
        let saved = set(&pool, value, 200).await?;
        assert_eq!(saved.get("combine_days"), Some(&expected));
        let catalog = get(&pool, "/api/catalog").await?;
        let stored = &catalog["system_setting"][0];
        assert_eq!(stored.get("combine_days"), Some(&expected));
    }
    set(&pool, Some(json!(3)), 200).await?;
    for bad in [
        json!(-1),
        json!(1.5),
        json!("item"),
        json!("7"),
        json!(true),
        json!(2_147_483_648_i64),
    ] {
        let error = set(&pool, Some(bad), 422).await?;
        let message = error["message"].as_str().context("message")?;
        assert_eq!(
            message,
            "combine_days must be an integer between 0 and 2147483647 or null."
        );
    }
    let kept = set(&pool, None, 200).await?;
    assert_eq!(kept["combine_days"], 3);
    Ok(())
}

/// Checks the stored days of a run and returns its planned work orders.
async fn work_orders(pool: &PgPool, run: &Value) -> Result<Vec<[String; 4]>> {
    let plan = get(pool, "/api/mrp").await?;
    let stored = rows(&plan, "mrp_run")?
        .iter()
        .find(|row| row["id"] == run["run_id"])
        .context("run")?;
    // The column is empty for the item settings. Only the answer says "item".
    let days = Some(&run["combine_days"]).filter(|days| *days != "item");
    assert_eq!(
        stored.get("combine_days"),
        Some(days.unwrap_or(&Value::Null))
    );
    let mut orders: Vec<_> = rows(&plan, "mrp_planned_order")?
        .iter()
        .filter(|order| order["order_type"] == "work")
        .map(|order| {
            ["item_id", "quantity", "release_date", "receipt_date"]
                .map(|name| order[name].to_string())
        })
        .collect();
    orders.sort();
    Ok(orders)
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_reports_the_days_that_it_used(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    // Two sales of the pump need two transfers and two production dates.
    sqlx::query("UPDATE sales_order_line SET ordered_quantity=8 WHERE number='DEMO-SO1-1'")
        .execute(&pool)
        .await?;
    set(&pool, Some(json!(30)), 200).await?;
    let mut lots = Vec::new();
    for (value, answer) in [
        (None, json!(30)),
        (Some(Value::Null), json!(30)),
        (Some(json!("item")), json!("item")),
        (Some(json!(1)), json!(1)),
    ] {
        let first = run(&pool, value, 200).await?;
        assert_eq!(first.get("combine_days"), Some(&answer));
        let orders = work_orders(&pool, &first).await?;
        // A client can send the answer back and get the same plan.
        let again = run(&pool, first.get("combine_days").cloned(), 200).await?;
        assert_eq!(again.get("combine_days"), Some(&answer));
        assert_eq!(work_orders(&pool, &again).await?, orders);
        lots.push(orders.len());
    }
    // The two sales fall in different fixed periods. Each pump lot needs rotors.
    assert_eq!(lots, [4, 4, 4, 4]);
    for bad in [json!(-1), json!(1.5), json!("x"), json!("7"), json!([1])] {
        let error = run(&pool, Some(bad), 422).await?;
        let message = error["message"].as_str().context("message")?;
        assert_eq!(
            message,
            "combine_days must be an integer between 0 and 2147483647 or \"item\"."
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_setting_saves_scheduling_and_netting_defaults(pool: PgPool) -> Result<()> {
    let body = json!({"plan_capacity":true,"capacity_limit_pct":80,"firm_window_days":null,"open_order_tolerance_days":3,"capacity_period_days":7,"combine_start":"first_need"});
    let saved = call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, 200).await?;
    let catalog = get(&pool, "/api/catalog").await?;
    for key in [
        "firm_window_days",
        "open_order_tolerance_days",
        "capacity_period_days",
        "combine_start",
    ] {
        assert_eq!(saved.get(key), body.get(key));
        assert_eq!(catalog["system_setting"][0].get(key), body.get(key));
    }
    let mut clear = body.clone();
    clear["open_order_tolerance_days"] = Value::Null;
    let saved = call(&pool, "PUT", SETTING, &serde_json::to_vec(&clear)?, 200).await?;
    assert_eq!(saved.get("open_order_tolerance_days"), Some(&Value::Null));
    for (key, value) in [
        ("firm_window_days", json!(-1)),
        ("capacity_period_days", json!(3)),
        ("open_order_tolerance_days", json!(-1)),
        ("combine_start", json!("other")),
    ] {
        let mut bad = body.clone();
        bad[key] = value;
        call(&pool, "PUT", SETTING, &serde_json::to_vec(&bad)?, 422).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn sales_date_is_checked_and_saved(pool: PgPool) -> Result<()> {
    assert_eq!(set(&pool, None, 200).await?["sales_date"], "promised");
    for (date, status) in [
        (json!("requested"), 200),
        (json!("other"), 422),
        (Value::Null, 422),
        (json!(1), 422),
        (json!("promised"), 200),
    ] {
        let body = json!({"plan_capacity":false,"capacity_limit_pct":90,"sales_date":date});
        let response = call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, status).await?;
        if status == 200 {
            assert_eq!(response["sales_date"], date);
            assert_eq!(
                get(&pool, "/api/catalog").await?["system_setting"][0]["sales_date"],
                date
            );
        } else {
            assert_eq!(
                response["message"],
                "sales_date must be promised or requested."
            );
            assert_eq!(set(&pool, None, 200).await?["sales_date"], "requested");
        }
    }
    Ok(())
}
