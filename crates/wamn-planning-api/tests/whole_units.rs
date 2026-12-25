//! Refusals of fractions for items with whole units.

mod common;

use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;

async fn call(pool: &PgPool, method: &str, path: &str, body: &Value, status: u16) -> Result<Value> {
    let body = if body.is_null() {
        Vec::new()
    } else {
        serde_json::to_vec(body)?
    };
    let reply = common::request(pool, method, path, "application/json", &body).await?;
    assert_eq!(reply.status, status, "{method} {path} {}", reply.body);
    assert_eq!(reply.content_type, "application/json");
    Ok(serde_json::from_str(&reply.body)?)
}

async fn import(pool: &PgPool, doc: Value, status: u16) -> Result<Value> {
    call(pool, "POST", "/api/import", &doc, status).await
}

/// Loads the small demo with a dozen and the given value of whole_units.
async fn demo(pool: &PgPool, whole: bool) -> Result<()> {
    let mut data: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    data["unit_of_measure_type"][0]["whole_units"] = json!(whole);
    data["unit_of_measure"]
        .as_array_mut()
        .context("units")?
        .push(json!({"uom_type":"DEMO-COUNT","code":"DEMO-DOZEN","name":"Dozen","conversion_rate":"12"}));
    import(pool, data, 200).await?;
    Ok(())
}

async fn unit_type(pool: &PgPool) -> Result<String> {
    let id: String =
        sqlx::query_scalar("SELECT id::text FROM unit_of_measure_type WHERE code='DEMO-COUNT'")
            .fetch_one(pool)
            .await?;
    Ok(format!("/api/catalog/unit-of-measure-type/{id}"))
}

async fn set_whole_units(pool: &PgPool, whole: bool, status: u16) -> Result<Value> {
    let path = unit_type(pool).await?;
    call(pool, "PUT", &path, &json!({"whole_units":whole}), status).await
}

/// All rows that a refused call must not change.
async fn stored(pool: &PgPool) -> Result<String> {
    let tables = [
        "unit_of_measure_type",
        "unit_of_measure",
        "item",
        "item_planning_policy",
        "item_source",
        "purchase_order",
        "purchase_order_line",
        "purchase_order_line_release",
        "sales_order",
        "sales_order_line",
        "receipt",
        "receipt_line",
        "work_order",
        "inventory",
        "demand_forecast",
        "mrp_planning_control",
        "mrp_firm_planned_order",
        "mrp_firm_planned_order_line",
    ];
    let parts = tables
        .map(|table| {
            format!("(SELECT jsonb_agg(to_jsonb(t) ORDER BY to_jsonb(t)::text) FROM {table} t)")
        })
        .join(",");
    let sql = format!("SELECT jsonb_build_array({parts})::text");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await?)
}

fn sale(number: &str, quantity: &str, unit: &str) -> Value {
    json!({
        "sales_order":"DEMO-SO1","line_number":number.len(),"number":number,"status":"open",
        "item":"PUMP","demand_pool":"COMMON","ordered_quantity":quantity,"uom":unit,
        "requested_at":"2026-01-08T00:00:00Z"
    })
}

fn job(number: &str, status: &str) -> Value {
    json!({
        "number":number,"subsidiary":"DEMO","type":"standard","status":status,
        "site_location":"PLANT","item":"PUMP","demand_pool":"COMMON","quantity":"4.07","uom":"DEMO-EA"
    })
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_import_refuses_each_fraction_with_its_row_and_field(pool: PgPool) -> Result<()> {
    demo(&pool, true).await?;
    let before = stored(&pool).await?;
    let error = import(
        &pool,
        json!({
            "sales_order_line":[sale("SO-A", "2", "DEMO-EA"), sale("SO-AB", "2.5", "DEMO-EA")],
            "inventory":[{
                "id":"INV-A","item":"BEARING","demand_pool":"COMMON","quantity":"0.5","uom":"DEMO-EA",
                "location":{"site_location":"PLANT","number":"PLANT-BIN"},"type":"stock","status":"active"
            }],
            "receipt":[{
                "number":"RC-A","purchase_order":"DEMO-PO","site_location":"PLANT","type":"purchase",
                "status":"posted","receipt_at":"2026-01-05T00:00:00Z"
            }],
            "receipt_line":[{
                "receipt":"RC-A","line_number":1,"number":"RC-A-1","status":"posted",
                "purchase_order_line":"DEMO-PO-1","received_quantity":"1.5","uom":"DEMO-EA",
                "location":{"site_location":"PLANT","number":"PLANT-BIN"}
            }],
            "demand_forecast":[{
                "item":"BEARING","site_location":"PLANT","demand_pool":"COMMON",
                "bucket_date":"2026-03-02","quantity":"2.5","uom":"DEMO-EA"
            }],
            "item_source":[{
                "item":"BEARING","site_location":"PLANT","source_type":"buy","vendor":"DEMO-V",
                "max_order_qty":"7.5"
            }]
        }),
        422,
    )
    .await?;
    let message = |text: &str| format!("{text} DEMO-EA, but item");
    let expected = json!([
        {"table":"item_source","row":0,"field":"max_order_qty",
         "message":message("BEARING at PLANT has 7.5") + " BEARING has whole units."},
        {"table":"receipt_line","row":0,"field":"received_quantity",
         "message":message("RC-A-1 has 1.5") + " BEARING has whole units."},
        {"table":"sales_order_line","row":1,"field":"ordered_quantity",
         "message":message("SO-AB has 2.5") + " PUMP has whole units."},
        {"table":"inventory","row":0,"field":"quantity",
         "message":message("INV-A has 0.5") + " BEARING has whole units."},
        {"table":"demand_forecast","row":0,"field":"quantity",
         "message":message("Forecast BEARING at PLANT for 2026-03-02 has 2.5") + " BEARING has whole units."}
    ]);
    assert_eq!(error["errors"], expected);
    assert_eq!(stored(&pool).await?, before);

    // Half a dozen is 6, but 0.3 dozen is 3.6.
    import(
        &pool,
        json!({"sales_order_line":[sale("SO-A", "0.5", "DEMO-DOZEN")]}),
        200,
    )
    .await?;
    let before = stored(&pool).await?;
    let error = import(
        &pool,
        json!({"sales_order_line":[sale("SO-A", "0.3", "DEMO-DOZEN")]}),
        422,
    )
    .await?;
    assert_eq!(
        error["errors"][0]["message"],
        "SO-A has 0.3 DEMO-DOZEN, which is 3.6 DEMO-EA, but item PUMP has whole units."
    );
    assert_eq!(stored(&pool).await?, before);
    Ok(())
}

const REFUSAL: &str = "12 stored quantities of items with whole units have fractions: \
    F-01 (ordered_quantity 1.5 DEMO-EA), F-02 (ordered_quantity 2.5 DEMO-EA), \
    F-03 (ordered_quantity 3.5 DEMO-EA), F-04 (ordered_quantity 4.5 DEMO-EA), \
    F-05 (ordered_quantity 5.5 DEMO-EA), F-06 (ordered_quantity 6.5 DEMO-EA), \
    F-07 (ordered_quantity 7.5 DEMO-EA), F-08 (ordered_quantity 8.5 DEMO-EA), \
    F-09 (ordered_quantity 9.5 DEMO-EA), F-10 (ordered_quantity 10.5 DEMO-EA) \
    and 2 more. Correct them first.";

#[sqlx::test(migrations = "../../migrations")]
async fn whole_units_need_whole_stored_quantities(pool: PgPool) -> Result<()> {
    demo(&pool, false).await?;
    let lines = |fraction: &str| -> Vec<Value> {
        (1..=12)
            .map(|i| {
                json!({
                    "sales_order":"DEMO-SO1","line_number":100 + i,"number":format!("F-{i:02}"),
                    "status":"open","item":"PUMP","demand_pool":"COMMON","uom":"DEMO-EA",
                    "ordered_quantity":format!("{i}{fraction}"),"requested_at":"2026-01-08T00:00:00Z"
                })
            })
            .collect()
    };
    let jobs = [job("WO-CLOSED", "closed"), job("WO-CANCELLED", "cancelled")];
    import(
        &pool,
        json!({"sales_order_line":lines(".5"),"work_order":jobs}),
        200,
    )
    .await?;
    let before = stored(&pool).await?;

    let error = set_whole_units(&pool, true, 422).await?;
    assert_eq!(error["message"], format!("whole_units: {REFUSAL}"));
    assert_eq!(
        error["errors"],
        json!([{"table":"unit_of_measure_type","row":0,"field":"whole_units","message":REFUSAL}])
    );
    let whole = json!({"unit_of_measure_type":[{"code":"DEMO-COUNT","whole_units":true}]});
    let error = import(&pool, whole.clone(), 422).await?;
    assert_eq!(
        error["errors"],
        json!([{"table":"unit_of_measure_type","row":0,"field":"whole_units","message":REFUSAL}])
    );
    assert_eq!(stored(&pool).await?, before);

    import(&pool, json!({"sales_order_line":lines("")}), 200).await?;
    // The closed and the cancelled job still have 4.07 units.
    let saved = set_whole_units(&pool, true, 200).await?;
    assert_eq!(saved["whole_units"], true);
    assert_eq!(
        set_whole_units(&pool, false, 200).await?["whole_units"],
        false
    );
    import(&pool, whole, 200).await?;

    let before = stored(&pool).await?;
    let open = json!({"work_order":[{"number":"WO-CANCELLED","status":"open"}]});
    let error = import(&pool, open, 422).await?;
    let fields: Vec<_> = error["errors"]
        .as_array()
        .context("errors")?
        .iter()
        .map(|e| (e["row"].clone(), e["field"].clone(), e["message"].clone()))
        .collect();
    let message = "WO-CANCELLED has 4.07 DEMO-EA, but item PUMP has whole units.";
    assert_eq!(
        fields,
        ["quantity", "start_qty"].map(|field| (json!(0), json!(field), json!(message)))
    );
    assert_eq!(stored(&pool).await?, before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shipped_fractions_of_a_closed_line_still_count(pool: PgPool) -> Result<()> {
    demo(&pool, false).await?;
    let mut line = sale("SO-A", "4", "DEMO-EA");
    line["status"] = json!("closed");
    line["fulfilled_quantity"] = json!("2.5");
    import(&pool, json!({"sales_order_line":[line]}), 200).await?;
    let error = set_whole_units(&pool, true, 422).await?;
    assert_eq!(
        error["errors"][0]["message"],
        "1 stored quantity of an item with whole units has a fraction: SO-A (fulfilled_quantity 2.5 DEMO-EA). Correct it first."
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_new_unit_of_a_line_checks_its_releases(pool: PgPool) -> Result<()> {
    demo(&pool, true).await?;
    import(
        &pool,
        json!({
            "purchase_order_line":[{
                "purchase_order":"DEMO-PO","line_number":2,"number":"PO-A","status":"open",
                "item":"SHAFT","demand_pool":"COMMON","ordered_quantity":"1","uom":"DEMO-DOZEN"
            }],
            "purchase_order_line_release":[{
                "purchase_order_line":"PO-A","release_number":1,"number":"PO-A-R1","type":"standard",
                "status":"open","scheduled_at":"2026-01-12T00:00:00Z","quantity":"0.5"
            }]
        }),
        200,
    )
    .await?;
    let before = stored(&pool).await?;
    let error = import(
        &pool,
        json!({"purchase_order_line":[{"number":"PO-A","uom":"DEMO-EA"}]}),
        422,
    )
    .await?;
    assert_eq!(
        error["errors"],
        json!([{
            "table":"purchase_order_line","row":0,"field":"uom",
            "message":"PO-A-R1 has 0.5 DEMO-EA, but item SHAFT has whole units."
        }])
    );
    // A new rate of the unit has the same effect on every quantity.
    let error = import(
        &pool,
        json!({"unit_of_measure":[{"code":"DEMO-DOZEN","conversion_rate":"11"}]}),
        422,
    )
    .await?;
    assert_eq!(
        error["errors"],
        json!([{
            "table":"unit_of_measure","row":0,"field":"conversion_rate",
            "message":"1 stored quantity of an item with whole units has a fraction: PO-A-R1 (quantity 0.5 DEMO-DOZEN). Correct it first."
        }])
    );
    assert_eq!(stored(&pool).await?, before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_catalog_edit_refuses_a_fraction_of_a_whole_item(pool: PgPool) -> Result<()> {
    demo(&pool, true).await?;
    let before = stored(&pool).await?;
    let catalog = call(&pool, "GET", "/api/catalog", &Value::Null, 200).await?;
    let first =
        |table: &str| Ok::<_, anyhow::Error>(catalog[table].as_array().context("rows")?[0].clone());
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();

    let mut policy = first("item_planning_policy")?;
    let mut source = first("item_source")?;
    let policy_path = format!(
        "/api/catalog/item-planning-policy/{}/{}",
        text(&policy["item_id"]),
        text(&policy["site_location_id"])
    );
    let source_path = format!("/api/catalog/item-source/{}", text(&source["id"]));
    policy["safety_stock_qty"] = json!("2.5");
    let error = call(&pool, "PUT", &policy_path, &policy, 422).await?;
    let message = text(&error["message"]);
    assert!(
        message.starts_with("safety_stock_qty: 2.5 is not whole, but item "),
        "{message}"
    );
    source["max_order_qty"] = json!("7.5");
    let error = call(&pool, "PUT", &source_path, &source, 422).await?;
    let message = text(&error["message"]);
    assert!(
        message.starts_with("max_order_qty: 7.5 is not whole, but item "),
        "{message}"
    );
    assert_eq!(stored(&pool).await?, before);

    policy["safety_stock_qty"] = json!("2");
    source["max_order_qty"] = json!("7");
    call(&pool, "PUT", &policy_path, &policy, 200).await?;
    call(&pool, "PUT", &source_path, &source, 200).await?;
    // Without whole units, the same edits pass.
    set_whole_units(&pool, false, 200).await?;
    policy["safety_stock_qty"] = json!("2.5");
    source["max_order_qty"] = json!("7.5");
    call(&pool, "PUT", &policy_path, &policy, 200).await?;
    call(&pool, "PUT", &source_path, &source, 200).await?;
    Ok(())
}

/// Publishes a plan with 4.07 shafts and returns the ID of their purchase.
async fn fractional_plan(pool: &PgPool) -> Result<String> {
    demo(pool, false).await?;
    import(
        pool,
        json!({
            "bom_operation_line":[{"number":"BOM-ROTOR-PLANT-A-10-1","scrap_allowance_rate":"0.0175"}],
            "sales_order_line":[
                {"number":"DEMO-SO1-1","ordered_quantity":"2"},
                {"number":"DEMO-SO2-1","ordered_quantity":"4"}
            ]
        }),
        200,
    )
    .await?;
    let snapshot = json!({"snapshot_at":"2026-01-05T00:00:00Z"});
    call(pool, "POST", "/api/mrp/run", &snapshot, 200).await?;
    Ok(sqlx::query_scalar(
        "SELECT p.id::text FROM mrp_planned_order p JOIN item i ON i.id=p.item_id
         WHERE i.number='SHAFT' AND p.quantity=4.07",
    )
    .fetch_one(pool)
    .await?)
}

async fn wait_for_locks(pool: &PgPool, expected: i64) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname=current_database() AND wait_event_type='Lock'",
            )
            .fetch_one(pool)
            .await?;
            if waiting == expected {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("Nobody waits for a lock")?
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_change_to_whole_units_waits_for_a_running_firming(pool: PgPool) -> Result<()> {
    let order = fractional_plan(&pool).await?;
    // Firming writes the hours last, so it already checked the unit type.
    let mut blocker = pool.begin().await?;
    sqlx::query("LOCK TABLE mrp_firm_planned_order_load IN SHARE MODE")
        .execute(&mut *blocker)
        .await?;
    let firming = tokio::spawn({
        let pool = pool.clone();
        let path = format!("/api/mrp/planned-order/{order}/firm");
        async move { call(&pool, "POST", &path, &json!({}), 200).await }
    });
    wait_for_locks(&pool, 1).await?;
    let change = tokio::spawn({
        let pool = pool.clone();
        async move { set_whole_units(&pool, true, 422).await }
    });
    wait_for_locks(&pool, 2).await?;
    blocker.rollback().await?;
    let firm = firming.await??;
    let error = change.await??;
    let id = firm["id"].as_str().context("id")?;
    assert_eq!(
        error["errors"][0]["message"],
        format!(
            "2 stored quantities of items with whole units have fractions: \
             Firm planned order {id} (quantity 4.07 DEMO-EA) \
             and Firm planned order {id} (start_qty 4.07 DEMO-EA). Correct them first."
        )
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firming_waits_for_a_running_change_to_whole_units(pool: PgPool) -> Result<()> {
    let order = fractional_plan(&pool).await?;
    // The change reads the forecasts after it wrote the unit type.
    let mut blocker = pool.begin().await?;
    sqlx::query("LOCK TABLE demand_forecast IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await?;
    let change = tokio::spawn({
        let pool = pool.clone();
        async move { set_whole_units(&pool, true, 200).await }
    });
    wait_for_locks(&pool, 1).await?;
    let firming = tokio::spawn({
        let pool = pool.clone();
        let path = format!("/api/mrp/planned-order/{order}/firm");
        async move { call(&pool, "POST", &path, &json!({}), 409).await }
    });
    wait_for_locks(&pool, 2).await?;
    blocker.rollback().await?;
    assert_eq!(change.await??["whole_units"], true);
    let error = firming.await??;
    assert_eq!(error["code"], "conflict");
    assert_eq!(
        error["message"],
        format!(
            "Planned order {order} has the quantity 4.07 for item SHAFT, which now has whole units. \
             Run MRP again and firm the new order."
        )
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM mrp_firm_planned_order) + last_firming_seq FROM mrp_planning_control",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(count, 0);
    // The bulk call gives the same reason for each order.
    let body = json!({"ids":[order]});
    let bulk = call(&pool, "POST", "/api/mrp/planned-order/firm", &body, 200).await?;
    assert_eq!(bulk["failures"][0]["message"], error["message"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_cancelled_receipt_counts_only_after_somebody_posts_it(pool: PgPool) -> Result<()> {
    demo(&pool, false).await?;
    import(
        &pool,
        json!({
            "receipt":[{
                "number":"RC-A","purchase_order":"DEMO-PO","site_location":"PLANT","type":"purchase",
                "status":"cancelled","receipt_at":"2026-01-05T00:00:00Z"
            }],
            "receipt_line":[{
                "receipt":"RC-A","line_number":1,"number":"RC-A-1","status":"posted",
                "purchase_order_line":"DEMO-PO-1","received_quantity":"1.5","uom":"DEMO-EA",
                "location":{"site_location":"PLANT","number":"PLANT-BIN"}
            }]
        }),
        200,
    )
    .await?;
    set_whole_units(&pool, true, 200).await?;
    let posted = json!({"receipt":[{"number":"RC-A","status":"posted"}]});
    let error = import(&pool, posted, 422).await?;
    assert_eq!(
        error["errors"],
        json!([{
            "table":"receipt","row":0,"field":"status",
            "message":"1 stored quantity of an item with whole units has a fraction: RC-A-1 (received_quantity 1.5 DEMO-EA). Correct it first."
        }])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_fixed_quantity_names_its_order_without_a_good_unit(pool: PgPool) -> Result<()> {
    demo(&pool, true).await?;
    sqlx::query("UPDATE item_source SET yield_pct=95 WHERE source_type='make'")
        .execute(&pool)
        .await?;
    let policy: String = sqlx::query_scalar(
        "SELECT row_to_json(p)::text FROM item_planning_policy p
         JOIN item i ON i.id=p.item_id JOIN location l ON l.id=p.site_location_id
         WHERE i.number='ROTOR' AND l.number='PLANT'",
    )
    .fetch_one(&pool)
    .await?;
    let mut policy: Value = serde_json::from_str(&policy)?;
    policy["safety_stock_qty"] = json!("0");
    policy["lot_sizing_rule"] = json!("foq");
    policy["fixed_order_qty"] = json!("1");
    let id = |field: &str| policy[field].as_str().unwrap_or_default().to_owned();
    let path = format!(
        "/api/catalog/item-planning-policy/{}/{}",
        id("item_id"),
        id("site_location_id")
    );
    let error = call(&pool, "PUT", &path, &policy, 422).await?;
    let message = error["message"].as_str().context("message")?;
    let (fields, reason) = message.split_once(": ").context("fields")?;
    assert!(
        fields.split(", ").any(|field| field == "fixed_order_qty"),
        "{message}"
    );
    let expected = "fixed_order_qty 1: an order that starts 1 gives no whole good unit \
                    at a yield of 95 percent for source ";
    assert!(reason.contains(expected), "{message}");
    Ok(())
}

/// Adds a unit type with whole units and returns the document that gives it to the shaft.
async fn piece(pool: &PgPool) -> Result<Value> {
    let units = json!({
        "unit_of_measure_type":[{"code":"PIECE","name":"Piece","whole_units":true}],
        "unit_of_measure":[
            {"uom_type":"PIECE","code":"PC","name":"Piece","base":true,"conversion_rate":"1"}
        ]
    });
    import(pool, units, 200).await?;
    Ok(json!({"item":[{"number":"SHAFT","uom_type":"PIECE","stock_uom":"PC"}]}))
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_new_unit_type_of_an_item_waits_for_a_running_firming(pool: PgPool) -> Result<()> {
    let order = fractional_plan(&pool).await?;
    let document = piece(&pool).await?;
    let mut blocker = pool.begin().await?;
    sqlx::query("LOCK TABLE mrp_firm_planned_order_load IN SHARE MODE")
        .execute(&mut *blocker)
        .await?;
    let firming = tokio::spawn({
        let pool = pool.clone();
        let path = format!("/api/mrp/planned-order/{order}/firm");
        async move { call(&pool, "POST", &path, &json!({}), 200).await }
    });
    wait_for_locks(&pool, 1).await?;
    let change = tokio::spawn({
        let pool = pool.clone();
        async move { import(&pool, document, 422).await }
    });
    wait_for_locks(&pool, 2).await?;
    blocker.rollback().await?;
    let firm = firming.await??;
    let error = change.await??;
    let id = firm["id"].as_str().context("id")?;
    assert_eq!(
        error["errors"],
        json!([{
            "table":"item","row":0,"field":"uom_type",
            "message":format!(
                "2 stored quantities of items with whole units have fractions: \
                 Firm planned order {id} (quantity 4.07 PC) and \
                 Firm planned order {id} (start_qty 4.07 PC). Correct them first."
            )
        }])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firming_waits_for_a_new_unit_type_of_its_item(pool: PgPool) -> Result<()> {
    let order = fractional_plan(&pool).await?;
    let document = piece(&pool).await?;
    // The import reads these lines after it wrote the item. Firming reads them before it
    // locks the item, so it can only see the old type or wait for the import.
    let mut blocker = pool.begin().await?;
    sqlx::query("LOCK TABLE mrp_firm_planned_order_line IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await?;
    let change = tokio::spawn({
        let pool = pool.clone();
        async move { import(&pool, document, 200).await }
    });
    wait_for_locks(&pool, 1).await?;
    let firming = tokio::spawn({
        let pool = pool.clone();
        let path = format!("/api/mrp/planned-order/{order}/firm");
        async move { call(&pool, "POST", &path, &json!({}), 409).await }
    });
    wait_for_locks(&pool, 2).await?;
    blocker.rollback().await?;
    change.await??;
    let error = firming.await??;
    let message = error["message"].as_str().context("message")?;
    assert!(
        message.contains("SHAFT, which now has whole units"),
        "{message}"
    );
    Ok(())
}

/// An import writes the unit types, then the units, then the items. Firming must lock in this
/// order too, or both wait for each other.
#[sqlx::test(migrations = "../../migrations")]
async fn firming_and_an_import_of_a_type_and_its_item_do_not_block_each_other(
    pool: PgPool,
) -> Result<()> {
    let order = fractional_plan(&pool).await?;
    // The import waits for the unit after it wrote the unit type and before it writes the item.
    let mut blocker = pool.begin().await?;
    sqlx::query("SELECT FROM unit_of_measure WHERE code='DEMO-EA' FOR SHARE")
        .execute(&mut *blocker)
        .await?;
    let change = tokio::spawn({
        let pool = pool.clone();
        let document = json!({
            "unit_of_measure_type":[{"code":"DEMO-COUNT","whole_units":true}],
            "unit_of_measure":[{"code":"DEMO-EA","name":"Piece"}],
            "item":[{"number":"SHAFT","name":"Shaft"}]
        });
        async move { import(&pool, document, 200).await }
    });
    wait_for_locks(&pool, 1).await?;
    let firming = tokio::spawn({
        let pool = pool.clone();
        let path = format!("/api/mrp/planned-order/{order}/firm");
        async move { call(&pool, "POST", &path, &json!({}), 409).await }
    });
    wait_for_locks(&pool, 2).await?;
    blocker.rollback().await?;
    change.await??;
    let error = firming.await??;
    let message = error["message"].as_str().context("message")?;
    assert!(message.contains("now has whole units"), "{message}");
    Ok(())
}
