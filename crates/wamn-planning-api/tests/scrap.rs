//! Scrapped units of work orders in an import.

mod common;

use anyhow::Result;
use serde_json::{Value, json};
use sqlx::PgPool;

async fn import(pool: &PgPool, doc: Value, status: u16) -> Result<Value> {
    let body = serde_json::to_vec(&doc)?;
    let reply = common::request(pool, "POST", "/api/import", "application/json", &body).await?;
    assert_eq!(reply.status, status, "{}", reply.body);
    assert_eq!(reply.content_type, "application/json");
    Ok(serde_json::from_str(&reply.body)?)
}

/// An order for 95 pumps from 100 started ones, with two operations.
fn order(total: &str, first: &str, second: &str) -> Value {
    let step = |line: i32, scrapped: &str| {
        json!({
            "work_order":"WO-17","line_number":line,"number":format!("WO-17-{line}"),
            "type":"standard","status":"open","scrapped_quantity":scrapped,
            "work_center":{"site_location":"PLANT","number":"ASSY"}
        })
    };
    json!({
        "work_order":[{
            "number":"WO-17","subsidiary":"DEMO","type":"standard","status":"open",
            "site_location":"PLANT","item":"PUMP","demand_pool":"COMMON","uom":"DEMO-EA",
            "quantity":"92","start_qty":"100","scrapped_quantity":total
        }],
        "work_order_operation":[step(10, first), step(20, second)]
    })
}

async fn stored(pool: &PgPool) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT string_agg(w.scrapped_quantity::int || ' ' || o.scrapped_quantity::int, ', '
                           ORDER BY o.line_number)
         FROM work_order w JOIN work_order_operation o ON o.work_order_id=w.id
         WHERE w.number='WO-17'",
    )
    .fetch_one(pool)
    .await?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_scrap_of_an_order_is_the_sum_of_its_operations(pool: PgPool) -> Result<()> {
    let demo: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    import(&pool, demo, 200).await?;
    let error = import(&pool, order("8", "0", "0"), 422).await?;
    let refusal = |table: &str, message: &str| json!([{"table":table,"row":0,"field":"scrapped_quantity","message":message}]);
    assert_eq!(
        error["errors"],
        refusal(
            "work_order",
            "WO-17 has 8 scrapped units, but its operations have 0. \
             Give the units of each operation too."
        )
    );
    assert_eq!(stored(&pool).await?, None);
    import(&pool, order("8", "5", "3"), 200).await?;
    assert_eq!(stored(&pool).await?.as_deref(), Some("8 5, 8 3"));

    // Only one of the two tables is in the document.
    let total = json!({"work_order":[{"number":"WO-17","scrapped_quantity":"7"}]});
    let error = import(&pool, total, 422).await?;
    assert_eq!(
        error["errors"],
        refusal(
            "work_order",
            "WO-17 has 7 scrapped units, but its operations have 8. \
             Give the units of each operation too."
        )
    );
    let step = json!({"work_order_operation":[{"number":"WO-17-20","scrapped_quantity":"1"}]});
    let error = import(&pool, step, 422).await?;
    assert_eq!(
        error["errors"],
        refusal(
            "work_order_operation",
            "WO-17 has 8 scrapped units, but its operations have 6. \
             Give the units of the work order too."
        )
    );
    assert_eq!(stored(&pool).await?.as_deref(), Some("8 5, 8 3"));

    // An old document has no field for the scrap and keeps the stored units.
    let old = json!({
        "work_order":[{"number":"WO-17","quantity":"90"}],
        "work_order_operation":[{"number":"WO-17-20","status":"closed"}]
    });
    import(&pool, old, 200).await?;
    assert_eq!(stored(&pool).await?.as_deref(), Some("8 5, 8 3"));
    // Only 92 units are left.
    let more = json!({"work_order":[{"number":"WO-17","quantity":"93"}]});
    let error = import(&pool, more, 422).await?;
    let message = error["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(message.contains("work_order_units_left_check"), "{message}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scrap_of_a_whole_item_has_no_fraction(pool: PgPool) -> Result<()> {
    let demo: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    import(&pool, demo, 200).await?;
    let error = import(&pool, order("1.5", "0", "1.5"), 422).await?;
    let message = "has 1.5 DEMO-EA, but item PUMP has whole units.";
    assert_eq!(
        error["errors"],
        json!([
            {"table":"work_order","row":0,"field":"scrapped_quantity","message":format!("WO-17 {message}")},
            {"table":"work_order_operation","row":1,"field":"scrapped_quantity",
             "message":format!("WO-17-20 {message}")}
        ])
    );
    Ok(())
}
