//! The complete work of a user in one database: load, plan, clear and start again.

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::orders::ALL;
use super::{CLEAR, CONVERT, FIRM, IMPORT, MRP, SNAPSHOT, common, post, small_demo};

const SIMULATE: &str = "/api/simulation/run";

async fn get(pool: &PgPool, path: &str) -> Result<Value> {
    let answer = common::request(pool, "GET", path, "", b"").await?;
    assert_eq!(answer.status, 200, "{path}");
    Ok(serde_json::from_str(&answer.body)?)
}

/// Runs MRP and returns the ID of the run and the numbers of its rows.
async fn plan(pool: &PgPool) -> Result<(Value, Value)> {
    let run = json!({"snapshot_at": SNAPSHOT, "horizon_days": 200});
    let run = post(pool, MRP, run, 200).await?;
    assert_eq!(run["status"], "published");
    assert!(run["counts"]["planned_orders"].as_i64() > Some(3), "{run}");
    Ok((run["run_id"].clone(), run["counts"].clone()))
}

/// Firms orders of the plan and converts a part of them.
async fn firm_and_convert(pool: &PgPool, run: &Value, limit: usize) -> Result<()> {
    let firmed = json!({"run": run, "filters": {}, "limit": limit});
    let firmed = post(pool, FIRM, firmed, 200).await?;
    assert_eq!(
        (&firmed["done"], &firmed["failed"]),
        (&json!(limit), &json!(0))
    );
    let converted = json!({"filters": {}, "limit": limit - 1});
    let converted = post(pool, CONVERT, converted, 200).await?;
    assert_eq!(
        (&converted["done"], &converted["failed"]),
        (&json!(limit - 1), &json!(0))
    );
    Ok(())
}

/// Shows the preview to the user and then clears.
async fn clear(pool: &PgPool, mut request: Value) -> Result<Value> {
    let preview = post(pool, CLEAR, request.clone(), 200).await?;
    request["confirm"] = json!(true);
    request["expected"] = preview["goes"].clone();
    let done = post(pool, CLEAR, request, 200).await?;
    assert_eq!(done["goes"], preview["goes"]);
    Ok(done)
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_user_generates_plans_clears_and_generates_again(pool: PgPool) -> Result<()> {
    let catalog = get(&pool, "/api/demo/catalog?items=300").await?;
    let items = catalog["item"].as_array().context("item")?.len();
    let demand = json!({"site": "D10-SITE", "start_date": "2026-01-05", "orders": 50,
        "lines_per_order": 5, "items": 40, "sales_days": 60, "forecast_weeks": 4});
    let simulation = json!({"start_date": "2026-01-05", "warm_up_days": 0, "days": 1,
        "max_extra_days": 0, "threads": 1, "policies": [{"name": "base"}]});
    post(&pool, IMPORT, catalog.clone(), 200).await?;
    let orders = post(&pool, "/api/demo/demand", demand.clone(), 200).await?;
    post(&pool, IMPORT, orders.clone(), 200).await?;
    let (run, first) = plan(&pool).await?;
    firm_and_convert(&pool, &run, 20).await?;
    // The converted orders prevent a simulation of the stored orders.
    let refused = post(&pool, SIMULATE, simulation.clone(), 422).await?;
    let codes = refused["errors"].as_array().context("errors")?;
    assert!(
        codes.iter().any(|row| row["code"] == "firm_planned_orders"),
        "{refused}"
    );

    let done = clear(&pool, json!({"clear": "orders", "types": ALL})).await?;
    assert_eq!(
        (&done["goes"]["sales_orders"], &done["goes"]["firm_orders"]),
        (&json!(50), &json!(20))
    );
    assert_eq!(
        (&done["stays"]["items"], &done["stays"]["sales_orders"]),
        (&json!(items), &json!(0))
    );

    // The same request gives the same orders, and they give the same plan.
    let again = post(&pool, "/api/demo/demand", demand.clone(), 200).await?;
    assert!(again == orders, "the clear changed the generated orders");
    post(&pool, IMPORT, again, 200).await?;
    assert_eq!(plan(&pool).await?.1, first);
    let started = post(&pool, SIMULATE, simulation, 202).await?;

    let refused = post(
        &pool,
        CLEAR,
        json!({"clear": "everything", "confirm": true}),
        409,
    )
    .await?;
    assert_eq!(refused["runs"][0]["run_id"], started["run_id"]);
    let reset = json!({"clear": "everything", "stop_runs": true});
    let done = clear(&pool, reset).await?;
    assert!(
        done["stays"]
            .as_object()
            .context("stays")?
            .values()
            .all(|count| count == 0)
    );
    post(&pool, IMPORT, catalog, 200).await?;
    let again = post(&pool, "/api/demo/demand", demand, 200).await?;
    assert!(again == orders, "the reset changed the generated orders");
    post(&pool, IMPORT, again, 200).await?;
    assert_eq!(plan(&pool).await?.1, first);
    Ok(())
}

/// Splits the small demo into a file with the items and the stock and a file with the orders.
fn files() -> Result<(Value, Value)> {
    let Value::Object(demo) = small_demo()? else {
        anyhow::bail!("the demo is not an object");
    };
    let is_order = |table: &str| {
        let starts = ["sales_order", "purchase_order", "demand_forecast"];
        starts.iter().any(|start| table.starts_with(start))
    };
    let (orders, items): (Map<_, _>, Map<_, _>) =
        demo.into_iter().partition(|(table, _)| is_order(table));
    assert!(orders.len() == 5 && items.contains_key("inventory"));
    Ok((items.into(), orders.into()))
}

async fn quantities(pool: &PgPool) -> Result<(Vec<String>, Vec<String>)> {
    let stock = "SELECT concat_ws(' ', v.id, i.number, l.number, v.quantity) FROM inventory v
                 JOIN item i ON i.id = v.item_id JOIN location l ON l.id = v.location_id ORDER BY 1";
    let progress = "SELECT concat_ws(' ', number, received_quantity) FROM purchase_order_line
                    UNION ALL SELECT concat_ws(' ', number, fulfilled_quantity) FROM sales_order_line
                    ORDER BY 1";
    Ok((
        sqlx::query_scalar(stock).fetch_all(pool).await?,
        sqlx::query_scalar(progress).fetch_all(pool).await?,
    ))
}

// With tests 12 and 13 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_user_imports_plans_clears_and_imports_again(pool: PgPool) -> Result<()> {
    let (items, orders) = files()?;
    post(&pool, IMPORT, items.clone(), 200).await?;
    post(&pool, IMPORT, orders.clone(), 200).await?;
    let (stock, no_progress) = quantities(&pool).await?;
    let (run, first) = plan(&pool).await?;
    firm_and_convert(&pool, &run, 5).await?;
    let mut later = orders.clone();
    later["purchase_order_line"][0]["received_quantity"] = json!("2");
    later["sales_order_line"][0]["fulfilled_quantity"] = json!("1");
    post(&pool, IMPORT, later, 200).await?;
    assert_ne!(quantities(&pool).await?.1, no_progress);

    clear(&pool, json!({"clear": "orders", "types": ALL})).await?;
    assert_eq!(quantities(&pool).await?, (stock.clone(), vec![]));
    // The file has no progress, and nothing of the deleted orders comes back.
    post(&pool, IMPORT, orders.clone(), 200).await?;
    assert_eq!(
        quantities(&pool).await?,
        (stock.clone(), no_progress.clone())
    );
    assert_eq!(plan(&pool).await?.1, first);

    let mut types = ALL.to_vec();
    types.push("stock");
    clear(&pool, json!({"clear": "orders", "types": types})).await?;
    assert_eq!(quantities(&pool).await?, (vec![], vec![]));
    // The file with the items also has the opening stock.
    post(&pool, IMPORT, items.clone(), 200).await?;
    assert_eq!(quantities(&pool).await?.0, stock);

    clear(&pool, json!({"clear": "everything"})).await?;
    // Orders before their items give an error for each row and change nothing.
    let early = post(&pool, IMPORT, orders.clone(), 422).await?;
    assert_eq!(early["code"], "invalid_data");
    post(&pool, IMPORT, items, 200).await?;
    post(&pool, IMPORT, orders, 200).await?;
    assert_eq!(quantities(&pool).await?, (stock, no_progress));
    assert_eq!(plan(&pool).await?.1, first);
    Ok(())
}
