//! Simulations during and after a clear of orders.

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::oneshot;
use wamn_sim::{RunStatus, execute, parse_settings, read_record, start_run};

use super::factory::{DISPLAY, Factory, TestResult};
use super::orders::ALL;
use super::runs::{calculates, simulate};
use super::{CLEAR, admit_simulation, common, demo, demo_keys, post, result};

fn request(stop_runs: bool) -> Value {
    json!({"clear": "orders", "types": ALL, "stop_runs": stop_runs, "confirm": true})
}

async fn sales(pool: &PgPool) -> Result<i64> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM sales_order")
        .fetch_one(pool)
        .await?)
}

// Test 22 of the design for orders.
#[sqlx::test(migrations = "../../migrations")]
async fn a_simulation_that_reads_stops_or_refuses_a_clear_of_orders(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let run = admit_simulation(&pool).await?;
    let id = run.run_id();
    let work = simulate(run, true);
    let answer = post(&pool, CLEAR, request(false), 409).await?;
    assert_eq!(
        answer["message"],
        "A simulation still reads its data. Try again in a moment, or send stop_runs. \
         Nothing was deleted."
    );
    assert_eq!(answer["runs"][0]["run_id"], id.to_string());
    assert_eq!(sales(&pool).await?, 2);

    let done = post(&pool, CLEAR, request(true), 200).await?;
    assert_eq!(done["runs"][0]["run_id"], id.to_string());
    assert_eq!(
        (&done["goes"]["simulations"], &done["stays"]["simulations"]),
        (&json!(0), &json!(1))
    );
    assert!(work.await?.is_err_and(|error| error.is_run_canceled()));
    assert_eq!(read_record(&pool, id).await?.status, RunStatus::Canceled);
    assert_eq!(sales(&pool).await?, 0);

    // A simulation without a process reads nothing, so the clear does not wait for it.
    drop(admit_simulation(&pool).await?);
    post(&pool, CLEAR, request(false), 200).await?;
    Ok(())
}

// Test 23 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_simulation_that_calculates_goes_on_during_a_clear_of_orders(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let keys = demo_keys(&pool).await?;
    let run = admit_simulation(&pool).await?;
    let id = run.run_id();
    let (end, wait) = oneshot::channel::<()>();
    let start = async |_| Ok::<_, String>(((), Vec::<String>::new()));
    let work = tokio::spawn(execute(run, start, move |(), _| {
        wait.blocking_recv().map_err(|error| error.to_string())?;
        Ok(result(keys))
    }));
    calculates(&pool, id).await?;
    let preview = json!({"clear": "orders", "types": ALL});
    assert_eq!(post(&pool, CLEAR, preview, 200).await?["runs"], json!([]));
    let done = post(&pool, CLEAR, request(false), 200).await?;
    assert_eq!(
        (&done["runs"], &done["stays"]["simulations"]),
        (&json!([]), &json!(1))
    );
    assert!(end.send(()).is_ok());
    work.await??;
    assert_eq!(read_record(&pool, id).await?.status, RunStatus::Completed);
    let results: i64 = sqlx::query_scalar("SELECT count(*) FROM sim_result")
        .fetch_one(&pool)
        .await?;
    assert_eq!(results, 4);

    // This one goes with its request, so the run in progress refuses it.
    let run = admit_simulation(&pool).await?;
    let id = run.run_id();
    let work = simulate(run, false);
    calculates(&pool, id).await?;
    // A filter without a match and an unknown ID stop nothing.
    let mut none = json!({"clear": "orders", "type": "sales", "filters": {"number": "NONE"},
                          "simulations": true, "stop_runs": true, "confirm": true});
    let answer = post(&pool, CLEAR, none.clone(), 200).await?;
    assert_eq!(answer["runs"], json!([]));
    none.as_object_mut().context("request")?.remove("filters");
    none["ids"] = json!([uuid::Uuid::nil().to_string()]);
    post(&pool, CLEAR, none, 404).await?;
    let canceled: bool =
        sqlx::query_scalar("SELECT cancel_requested_at IS NOT NULL FROM sim_run WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert!(!canceled);
    let mut all = request(false);
    all["simulations"] = json!(true);
    let text = "1 run is in progress. Wait for its end, or send stop_runs. Nothing was deleted.";
    // The signs of life of a run change its row, so do not compare it.
    let answer = post(&pool, CLEAR, all.clone(), 409).await?;
    assert_eq!(answer["message"], text);
    all["stop_runs"] = json!(true);
    let done = post(&pool, CLEAR, all, 200).await?;
    assert_eq!(
        (&done["goes"]["simulations"], &done["stays"]["simulations"]),
        (&json!(2), &json!(0))
    );
    assert!(work.await?.is_err_and(|error| error.is_run_canceled()));
    Ok(())
}

/// Reads the numbers of the orders and of the lines in the metrics of a run.
async fn labels(pool: &PgPool, run: &str) -> Result<Vec<String>> {
    let mut labels = Vec::new();
    for by in ["order", "line"] {
        let path =
            format!("/api/simulation/{run}/metric?metric=lines_due&by=policy,{by}&limit=1000");
        let answer = common::request(pool, "GET", &path, "", b"").await?;
        assert_eq!(answer.status, 200, "{}", answer.body);
        let answer: Value = serde_json::from_str(&answer.body)?;
        let dimensions = answer["dimensions"].as_array().context("dimensions")?;
        let own = dimensions
            .iter()
            .find(|row| row["key"] == by)
            .context("dimension")?;
        for member in own["members"].as_array().context("members")? {
            labels.push(member["label"].as_str().context("label")?.to_owned());
        }
    }
    Ok(labels)
}

// Test 34 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_simulation_keeps_the_numbers_of_deleted_orders(pool: PgPool) -> TestResult {
    let factory = Factory::new(&pool, "UTC").await?;
    factory.demand().await?;
    let settings = json!({
        "start_date": "2026-01-05", "warm_up_days": 0, "days": 20, "max_extra_days": 0,
        "threads": 1, "policies": [{"name": "base", "display_horizon_days": DISPLAY}]
    });
    let run = start_run(&pool, parse_settings(&settings)?).await?;
    let id = run.run_id().to_string();
    run.complete(|_| ()).await?;
    let first = labels(&pool, &id).await?;
    assert!(first.len() > 1);
    assert!(
        first
            .iter()
            .all(|label| label.parse::<uuid::Uuid>().is_err()),
        "{first:?}"
    );

    // A run from before the migration has no number of a live order.
    sqlx::raw_sql(
        "ALTER TABLE sim_line_result DISABLE TRIGGER sim_line_result_write_guard;
         UPDATE sim_line_result SET sales_order_number = NULL, sales_order_line_number = NULL;
         ALTER TABLE sim_line_result ENABLE TRIGGER sim_line_result_write_guard",
    )
    .execute(&pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../../migrations/0026_simulation_live_order_numbers.sql"
    ))
    .execute(&pool)
    .await?;
    // The fixture writes its stock together with the orders.
    let mut orders_and_stock = request(false);
    orders_and_stock["types"]
        .as_array_mut()
        .ok_or("types")?
        .push(json!("stock"));
    post(&pool, CLEAR, orders_and_stock, 200).await?;
    assert_eq!(sales(&pool).await?, 0);
    assert_eq!(labels(&pool, &id).await?, first);
    // The same orders again have new IDs.
    factory.demand().await?;
    assert_eq!(labels(&pool, &id).await?, first);
    // The results are still protected.
    let change = sqlx::query("UPDATE sim_line_result SET sales_order_number = 'X'");
    assert!(change.execute(&pool).await.is_err());
    Ok(())
}
