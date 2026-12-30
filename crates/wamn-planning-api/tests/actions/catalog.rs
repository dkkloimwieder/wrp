use super::{call, demo, get, plan, post, rows};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const SOURCES: &str = "/api/catalog/item-source";

fn policy(item: &Value, site: &Value) -> Result<String> {
    Ok(format!(
        "/api/catalog/item-planning-policy/{}/{}",
        item.as_str().context("item")?,
        site.as_str().context("site")?
    ))
}

fn source(row: &Value) -> Result<String> {
    Ok(format!("{SOURCES}/{}", row["id"].as_str().context("id")?))
}

async fn put(pool: &PgPool, path: &str, row: &Value, status: u16) -> Result<Value> {
    call(pool, "PUT", path, &serde_json::to_vec(row)?, status).await
}

async fn invalid(pool: &PgPool, path: &str, row: &Value, field: &str) -> Result<()> {
    let error = put(pool, path, row, 422).await?;
    assert_eq!(error["code"], "invalid_data");
    assert!(
        !error["message"].as_str().context("reason")?.contains("::"),
        "SQL in message: {error}"
    );
    assert!(
        error["message"].as_str().context("reason")?.contains(field),
        "{error}"
    );
    Ok(())
}

async fn inputs(pool: &PgPool) -> Result<(Value, Value, Value)> {
    demo(pool).await?;
    let catalog = get(pool, "/api/catalog").await?;
    let sources = rows(&catalog, "item_source")?;
    let transfer = sources
        .iter()
        .find(|s| s["source_type"] == "transfer")
        .context("transfer")?;
    let policy = rows(&catalog, "item_planning_policy")?
        .iter()
        .find(|p| p["site_location_id"] == transfer["site_location_id"])
        .context("policy")?;
    let buy = sources
        .iter()
        .find(|s| s["source_type"] == "buy")
        .context("buy")?;
    Ok((policy.clone(), transfer.clone(), buy.clone()))
}

#[sqlx::test(migrations = "../../migrations")]
async fn complete_rows_create_replace_and_delete(pool: PgPool) -> Result<()> {
    let (mut p, _, mut buy) = inputs(&pool).await?;
    // The test also checks how the answer writes a fraction.
    sqlx::query("UPDATE unit_of_measure_type SET whole_units=false")
        .execute(&pool)
        .await?;
    p["item_id"] = buy["item_id"].clone();
    let path = policy(&p["item_id"], &p["site_location_id"])?;
    invalid(&pool, &path, &p, "planning_method").await?;
    buy.as_object_mut().context("buy")?.remove("id");
    buy["site_location_id"] = p["site_location_id"].clone();
    buy["effective_at"] = json!("2020-01-01T02:00:00+02:00");
    let created = post(&pool, SOURCES, buy, 200).await?;
    assert_eq!(created["effective_at"], "2020-01-01T00:00:00.000000Z");
    let id = source(&created)?;
    p.as_object_mut().context("policy")?.remove("item_id");
    p.as_object_mut()
        .context("policy")?
        .remove("site_location_id");
    for (method, rule) in [
        ("mrp", "l4l"),
        ("mrp", "foq"),
        ("mrp", "poq"),
        ("rop", "min_max"),
    ] {
        p["planning_method"] = json!(method);
        p["lot_sizing_rule"] = json!(rule);
        if rule == "foq" {
            p["fixed_order_qty"] = json!("12.250000");
        }
        if rule == "poq" {
            p["period_order_days"] = json!(5);
        }
        if rule == "min_max" {
            p["reorder_point_qty"] = json!("10");
            p["max_stock_qty"] = json!("12");
        }
        let saved = put(&pool, &path, &p, 200).await?;
        assert_eq!(saved["lot_sizing_rule"], rule);
        if rule == "foq" {
            assert_eq!(saved["fixed_order_qty"], "12.25");
        }
    }
    call(&pool, "DELETE", &id, &[], 409).await?;
    let deleted = call(&pool, "DELETE", &path, &[], 200).await?;
    assert_eq!(deleted["max_stock_qty"], "12");
    assert_eq!(call(&pool, "DELETE", &id, &[], 200).await?, created);
    for url in [&path, &id] {
        call(&pool, "DELETE", url, &[], 404).await?;
    }
    put(&pool, &id, &created, 404).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn policy_errors_name_the_field_and_keep_the_previous_row(pool: PgPool) -> Result<()> {
    let (p, _, _) = inputs(&pool).await?;
    let url = policy(&p["item_id"], &p["site_location_id"])?;
    for (field, changes) in [
        ("planning_method", json!({"planning_method":"buy"})),
        ("fixed_order_qty", json!({"lot_sizing_rule":"foq"})),
        (
            "period_order_days",
            json!({"lot_sizing_rule":"poq","period_order_days":0}),
        ),
        (
            "max_stock_qty",
            json!({"planning_method":"rop","lot_sizing_rule":"min_max","reorder_point_qty":"3","max_stock_qty":"3"}),
        ),
        (
            "reorder_point_qty",
            json!({"planning_method":"rop","lot_sizing_rule":"foq","fixed_order_qty":"2"}),
        ),
        (
            "pool_isolated",
            json!({"planning_method":"rop","lot_sizing_rule":"foq","fixed_order_qty":"2","reorder_point_qty":"0","pool_isolated":true}),
        ),
        (
            "lot_sizing_rule",
            json!({"lot_sizing_rule":"min_max","max_stock_qty":"2"}),
        ),
        ("combine_days", json!({"combine_days":-1})),
        ("phantom", json!({"phantom":true})),
        (
            "safety_stock_policy",
            json!({"safety_stock_policy":"extra"}),
        ),
        ("safety_stock_qty", json!({"safety_stock_qty":"NaN"})),
        (
            "forecast_consume_back_days",
            json!({"forecast_consume_back_days":false}),
        ),
        ("other", json!({"other":42})),
    ] {
        let mut bad = p.clone();
        bad.as_object_mut()
            .context("row")?
            .extend(changes.as_object().context("changes")?.clone());
        invalid(&pool, &url, &bad, field).await?;
    }
    let mut missing = p.clone();
    missing
        .as_object_mut()
        .context("row")?
        .remove("fixed_order_qty");
    invalid(&pool, &url, &missing, "fixed_order_qty").await?;
    assert!(rows(&get(&pool, "/api/catalog").await?, "item_planning_policy")?.contains(&p));
    call(&pool, "DELETE", &url, &[], 409).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn source_checks_references_dates_quantities_and_coverage(pool: PgPool) -> Result<()> {
    let (_, _, buy) = inputs(&pool).await?;
    let url = source(&buy)?;
    for (field, value) in [
        ("priority", json!(0)),
        ("lead_time_days", json!(-1)),
        ("vendor_id", Value::Null),
        ("vendor_id", json!(Uuid::now_v7().to_string())),
        ("vendor_id", json!("bad")),
        ("source_type", json!("invalid")),
        ("active", json!(false)),
        ("expiration_at", json!("2000-01-01T00:00:00Z")),
        ("effective_at", json!("tomorrow")),
        ("min_order_qty", json!("-1")),
        ("min_order_qty", json!(2)),
        ("min_order_qty", json!("0x50")),
        ("min_order_qty", json!("1_2")),
        ("min_order_qty", json!("0.0000001")),
        ("max_order_qty", json!("0")),
        ("order_multiple", json!("NaN")),
    ] {
        let mut bad = buy.clone();
        bad[field] = value;
        invalid(&pool, &url, &bad, field).await?;
    }
    let mut dates = buy.clone();
    dates["effective_at"] = json!("2020-01-02T00:00:00Z");
    dates["expiration_at"] = json!("2020-01-01T00:00:00Z");
    invalid(&pool, &url, &dates, "expiration_at").await?;
    let mut bad = buy.clone();
    bad["min_order_qty"] = json!("6");
    bad["max_order_qty"] = json!("7");
    bad["order_multiple"] = json!("5");
    invalid(&pool, &url, &bad, "order_multiple").await?;
    bad.as_object_mut().context("row")?.remove("priority");
    invalid(&pool, &url, &bad, "priority").await?;
    assert!(rows(&get(&pool, "/api/catalog").await?, "item_source")?.contains(&buy));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn yields_belong_to_make_sources_of_planned_items(pool: PgPool) -> Result<()> {
    let (_, transfer, buy) = inputs(&pool).await?;
    let only_make = "yield_pct: must be 100, because only a make source";
    for row in [buy, transfer] {
        assert_eq!(row["yield_pct"], "100");
        let url = source(&row)?;
        let mut bad = row.clone();
        bad["yield_pct"] = json!("90");
        let error = put(&pool, &url, &bad, 422).await?;
        let reason = error["message"].as_str().context("reason")?;
        assert!(reason.starts_with(only_make), "{reason}");
        bad.as_object_mut().context("source")?.remove("id");
        let error = post(&pool, SOURCES, bad, 422).await?;
        assert_eq!(error["code"], "invalid_data");
    }

    let catalog = get(&pool, "/api/catalog").await?;
    let sources = rows(&catalog, "item_source")?;
    let mut make = sources
        .iter()
        .find(|s| s["source_type"] == "make")
        .context("make")?
        .clone();
    let url = source(&make)?;
    for value in [
        "0",
        "-1",
        "100.5",
        "95.1234567",
        "95.1234567890123456789012345",
    ] {
        make["yield_pct"] = json!(value);
        let reason = "yield_pct: must be above 0 and at most 100, with up to six decimal places";
        invalid(&pool, &url, &make, reason).await?;
    }
    make["yield_pct"] = json!("95.123456");
    let saved = put(&pool, &url, &make, 200).await?;
    assert_eq!(saved["yield_pct"], "95.123456");
    make["yield_pct"] = json!("90.500000");
    let saved = put(&pool, &url, &make, 200).await?;
    assert_eq!(saved["yield_pct"], "90.5");

    // MRP makes no order for a phantom, so nothing could count the scrap.
    let mut policy_row = rows(&catalog, "item_planning_policy")?
        .iter()
        .find(|p| {
            p["item_id"] == make["item_id"] && p["site_location_id"] == make["site_location_id"]
        })
        .context("policy")?
        .clone();
    policy_row["phantom"] = json!(true);
    let path = policy(&policy_row["item_id"], &policy_row["site_location_id"])?;
    invalid(
        &pool,
        &path,
        &policy_row,
        "phantom: planning failed: phantom item",
    )
    .await?;
    make["yield_pct"] = json!("100");
    put(&pool, &url, &make, 200).await?;
    put(&pool, &path, &policy_row, 200).await?;
    make["yield_pct"] = json!("90");
    invalid(
        &pool,
        &url,
        &make,
        "yield_pct: planning failed: phantom item",
    )
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn overlaps_are_ranked_but_cycles_and_unresolved_boms_fail(pool: PgPool) -> Result<()> {
    let (_, mut transfer, buy) = inputs(&pool).await?;
    transfer.as_object_mut().context("row")?.remove("id");
    transfer["effective_at"] = json!("2020-01-01T00:00:00Z");
    post(&pool, SOURCES, transfer.clone(), 200).await?;
    let site = transfer["site_location_id"].take();
    transfer["site_location_id"] = transfer["src_site_location_id"].take();
    transfer["src_site_location_id"] = site;
    let error = post(&pool, SOURCES, transfer, 422).await?;
    assert!(
        error["message"]
            .as_str()
            .context("reason")?
            .contains("cycle"),
        "{error}"
    );
    let catalog = get(&pool, "/api/catalog").await?;
    let mut make = rows(&catalog, "item_source")?
        .iter()
        .find(|s| s["source_type"] == "make")
        .context("make")?
        .clone();
    make["item_id"] = buy["item_id"].clone();
    make.as_object_mut().context("row")?.remove("id");
    let error = post(&pool, SOURCES, make, 422).await?;
    assert!(
        error["message"]
            .as_str()
            .context("reason")?
            .contains("bom_id"),
        "{error}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn next_run_uses_fixed_quantity_and_transfer_multiple_and_protects_source(
    pool: PgPool,
) -> Result<()> {
    let (mut p, mut transfer, _) = inputs(&pool).await?;
    p["lot_sizing_rule"] = json!("foq");
    p["fixed_order_qty"] = json!("13");
    put(
        &pool,
        &policy(&p["item_id"], &p["site_location_id"])?,
        &p,
        200,
    )
    .await?;
    let url = source(&transfer)?;
    transfer["order_multiple"] = json!("5");
    assert_eq!(put(&pool, &url, &transfer, 200).await?, transfer);
    assert_eq!(plan(&pool).await?["status"], "published");
    let doc = get(&pool, "/api/mrp").await?;
    let order = rows(&doc, "mrp_planned_order")?
        .iter()
        .find(|o| o["item_source_id"] == transfer["id"])
        .context("transfer")?;
    assert_eq!(order["quantity"], "15");
    // With a replacement in place, only the saved order blocks deletion.
    let mut replacement = transfer.clone();
    replacement
        .as_object_mut()
        .context("transfer")?
        .remove("id");
    replacement["effective_at"] = json!("2020-01-01T00:00:00Z");
    post(&pool, SOURCES, replacement, 200).await?;
    let error = call(&pool, "DELETE", &url, &[], 409).await?;
    assert!(
        error["message"]
            .as_str()
            .context("reason")?
            .contains("active=false")
    );
    let fields = transfer.as_object_mut().context("transfer")?;
    for key in ["id", "item_id", "site_location_id"] {
        fields.remove(key);
    }
    transfer["active"] = json!(false);
    let saved = put(&pool, &url, &transfer, 200).await?;
    assert_eq!(saved["id"], order["item_source_id"]);
    assert_eq!(saved["active"], false);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unknown_keys_duplicate_import_keys_and_immutable_source_ownership(
    pool: PgPool,
) -> Result<()> {
    let (mut p, mut transfer, mut buy) = inputs(&pool).await?;
    p["item_id"] = json!(Uuid::now_v7().to_string());
    put(
        &pool,
        &policy(&p["item_id"], &p["site_location_id"])?,
        &p,
        404,
    )
    .await?;
    let url = source(&transfer)?;
    transfer["item_id"] = buy["item_id"].clone();
    invalid(&pool, &url, &transfer, "item_id").await?;
    buy.as_object_mut().context("buy")?.remove("id");
    let duplicate = post(&pool, SOURCES, buy.clone(), 422).await?;
    assert!(
        duplicate["message"]
            .as_str()
            .context("key")?
            .contains("effective_at")
    );
    buy["site_location_id"] = json!(Uuid::now_v7().to_string());
    let unknown = post(&pool, SOURCES, buy, 422).await?;
    assert!(
        unknown["message"]
            .as_str()
            .context("site")?
            .contains("site_location_id")
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fixed_batch_must_fit_one_split_on_policy_and_source_edits(pool: PgPool) -> Result<()> {
    let (mut p, mut transfer, _) = inputs(&pool).await?;
    let path = policy(&p["item_id"], &p["site_location_id"])?;
    let url = source(&transfer)?;
    transfer["max_order_qty"] = json!("1");
    put(&pool, &url, &transfer, 200).await?;
    p["planning_method"] = json!("rop");
    p["reorder_point_qty"] = json!("0");
    p["lot_sizing_rule"] = json!("foq");
    p["fixed_order_qty"] = json!("100001");
    invalid(&pool, &path, &p, "fixed_order_qty").await?;
    p["fixed_order_qty"] = json!("100000");
    put(&pool, &path, &p, 200).await?;
    transfer["max_order_qty"] = json!("0.5");
    invalid(&pool, &url, &transfer, "max_order_qty").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn rounded_lot_minimum_must_fit_storage(pool: PgPool) -> Result<()> {
    let (_, _, mut buy) = inputs(&pool).await?;
    buy["min_order_qty"] = json!("999999999999");
    buy["order_multiple"] = json!("600000000000");
    invalid(&pool, &source(&buy)?, &buy, "order_multiple").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn expired_routes_can_be_repaired_independently_without_masking_new_errors(
    pool: PgPool,
) -> Result<()> {
    demo(&pool).await?;
    let data = get(&pool, "/api/catalog").await?;
    sqlx::query(
        "UPDATE item_source SET expiration_at=now()-interval '2 days' WHERE source_type='buy'",
    )
    .execute(&pool)
    .await?;
    let mut buys = rows(&data, "item_source")?
        .iter()
        .filter(|s| s["source_type"] == "buy");
    let first = buys.next().context("first")?;
    let second = buys.next().context("second")?;
    put(&pool, &source(first)?, first, 200).await?;
    let mut bad = first.clone();
    bad["active"] = json!(false);
    invalid(&pool, &source(first)?, &bad, "active").await?;
    bad = second.clone();
    bad["expiration_at"] = json!("2000-01-01T00:00:00Z");
    invalid(&pool, &source(second)?, &bad, "expiration_at").await?;
    put(&pool, &source(second)?, second, 200).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn policy_delete_checks_open_sales_beyond_the_shortened_horizon(pool: PgPool) -> Result<()> {
    let (p, _, _) = inputs(&pool).await?;
    sqlx::raw_sql(
        "UPDATE inventory SET quantity=0;
        UPDATE item_source SET lead_time_days=30 WHERE source_type='transfer';
        UPDATE sales_order_line SET promised_at=NULL, requested_at=now()+interval '200 days'",
    )
    .execute(&pool)
    .await?;
    let result = call(
        &pool,
        "DELETE",
        &policy(&p["item_id"], &p["site_location_id"])?,
        &[],
        409,
    )
    .await?;
    assert!(
        result["message"]
            .as_str()
            .context("reason")?
            .contains("sales"),
        "{result}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn policy_delete_ignores_unrelated_sales_and_does_not_reconcile_releases(
    pool: PgPool,
) -> Result<()> {
    let (p, _, buy) = inputs(&pool).await?;
    let url = policy(&buy["item_id"], &p["site_location_id"])?;
    sqlx::query("INSERT INTO item_planning_policy(item_id,site_location_id,planning_method) VALUES ($1::uuid,$2::uuid,'none')")
        .bind(buy["item_id"].as_str()).bind(p["site_location_id"].as_str()).execute(&pool).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("LOCK TABLE sales_order_line_release IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        call(&pool, "DELETE", &url, &[], 200),
    )
    .await??;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn priority_edit_does_not_expand_capacity_or_read_sales(pool: PgPool) -> Result<()> {
    let (_, _, mut buy) = inputs(&pool).await?;
    sqlx::query("UPDATE system_setting SET plan_capacity=true")
        .execute(&pool)
        .await?;
    let mut tx = pool.begin().await?;
    sqlx::query("LOCK TABLE sched_resource, sales_order_line IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    buy["priority"] = json!(2);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        put(&pool, &source(&buy)?, &buy, 200),
    )
    .await??;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn activation_and_dates_are_named_for_transfer_cycles(pool: PgPool) -> Result<()> {
    let (_, mut transfer, _) = inputs(&pool).await?;
    transfer.as_object_mut().context("source")?.remove("id");
    let site = transfer["site_location_id"].take();
    transfer["site_location_id"] = transfer["src_site_location_id"].take();
    transfer["src_site_location_id"] = site;
    transfer["active"] = json!(false);
    let mut reverse = post(&pool, SOURCES, transfer, 200).await?;
    reverse["active"] = json!(true);
    let error = put(&pool, &source(&reverse)?, &reverse, 422).await?;
    for field in ["cycle", "active", "effective_at", "expiration_at"] {
        assert!(
            error["message"]
                .as_str()
                .context("message")?
                .contains(field),
            "{error}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn existing_bin_is_an_invalid_site_but_unknown_location_is_missing(
    pool: PgPool,
) -> Result<()> {
    let (mut p, _, _) = inputs(&pool).await?;
    let bin: String = sqlx::query_scalar("SELECT id::text FROM location WHERE number='DC-BIN'")
        .fetch_one(&pool)
        .await?;
    p["site_location_id"] = json!(bin);
    invalid(
        &pool,
        &policy(&p["item_id"], &p["site_location_id"])?,
        &p,
        "site_location_id",
    )
    .await?;
    p["site_location_id"] = json!(Uuid::now_v7().to_string());
    put(
        &pool,
        &policy(&p["item_id"], &p["site_location_id"])?,
        &p,
        404,
    )
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn repair_an_invalid_horizon_one_policy_at_a_time(pool: PgPool) -> Result<()> {
    let (p, _, mut buy) = inputs(&pool).await?;
    sqlx::query("UPDATE item_planning_policy SET combine_days=2147483647 WHERE item_id=$1::uuid AND site_location_id=$2::uuid")
        .bind(p["item_id"].as_str()).bind(p["site_location_id"].as_str()).execute(&pool).await?;
    buy["priority"] = json!(2);
    put(&pool, &source(&buy)?, &buy, 200).await?;
    put(
        &pool,
        &policy(&p["item_id"], &p["site_location_id"])?,
        &p,
        200,
    )
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_shorter_horizon_cannot_remove_another_items_only_route(pool: PgPool) -> Result<()> {
    let (_, transfer, buy) = inputs(&pool).await?;
    sqlx::raw_sql("UPDATE item_source SET lead_time_days=60 WHERE source_type='transfer'")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_source SET effective_at=now()+interval '220 days' WHERE id=$1::uuid")
        .bind(buy["id"].as_str())
        .execute(&pool)
        .await?;
    let error = put(&pool, &source(&transfer)?, &transfer, 422).await?;
    assert!(
        error["message"]
            .as_str()
            .context("message")?
            .contains("lead_time_days"),
        "{error}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unrelated_calendar_and_component_errors_do_not_block_source_repairs(
    pool: PgPool,
) -> Result<()> {
    let (_, transfer, mut buy) = inputs(&pool).await?;
    sqlx::query("UPDATE bom_operation_line SET uom_id=NULL WHERE number='BOM-PUMP-PLANT-A-10-2'")
        .execute(&pool)
        .await?;
    buy["priority"] = json!(2);
    put(&pool, &source(&buy)?, &buy, 200).await?;
    sqlx::query("DELETE FROM location_calendar WHERE site_location_id=$1::uuid")
        .bind(transfer["site_location_id"].as_str())
        .execute(&pool)
        .await?;
    buy["priority"] = json!(3);
    put(&pool, &source(&buy)?, &buy, 200).await?;
    invalid(&pool, &source(&transfer)?, &transfer, "site_location_id").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn policy_delete_names_bom_and_transfer_dependencies(pool: PgPool) -> Result<()> {
    let (_, transfer, _) = inputs(&pool).await?;
    let shaft: String = sqlx::query_scalar("SELECT id::text FROM item WHERE number='SHAFT'")
        .fetch_one(&pool)
        .await?;
    for (item, reason) in [
        (json!(shaft), "BOM"),
        (transfer["item_id"].clone(), "transfer"),
    ] {
        let path = policy(&item, &transfer["src_site_location_id"])?;
        let error = call(&pool, "DELETE", &path, &[], 409).await?;
        assert!(
            error["message"]
                .as_str()
                .context("reason")?
                .contains(reason),
            "{error}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn deleting_an_unused_policy_cannot_hide_another_items_only_source(
    pool: PgPool,
) -> Result<()> {
    let (p, _, buy) = inputs(&pool).await?;
    sqlx::raw_sql(
        "DELETE FROM sales_order_line; DELETE FROM inventory;
        UPDATE item_source SET lead_time_days=60 WHERE source_type='transfer'",
    )
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE item_source SET effective_at=now()+interval '220 days' WHERE id=$1::uuid")
        .bind(buy["id"].as_str())
        .execute(&pool)
        .await?;
    let path = policy(&p["item_id"], &p["site_location_id"])?;
    let error = call(&pool, "DELETE", &path, &[], 409).await?;
    assert!(
        error["message"]
            .as_str()
            .context("reason")?
            .contains("horizon"),
        "{error}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn activating_a_make_source_checks_its_operation_times(pool: PgPool) -> Result<()> {
    let (_, _, buy) = inputs(&pool).await?;
    let data = get(&pool, "/api/catalog").await?;
    let make = rows(&data, "item_source")?
        .iter()
        .find(|s| s["source_type"] == "make")
        .context("make")?;
    sqlx::query("UPDATE item_source SET active=false WHERE id=$1::uuid")
        .bind(make["id"].as_str())
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE bom_operation SET run_rate=0")
        .execute(&pool)
        .await?;
    put(&pool, &source(&buy)?, &buy, 200).await?;
    invalid(&pool, &source(make)?, make, "run_rate").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn minimum_reorder_must_fit_the_split_limit(pool: PgPool) -> Result<()> {
    let (mut p, mut transfer, _) = inputs(&pool).await?;
    transfer["max_order_qty"] = json!("1");
    put(&pool, &source(&transfer)?, &transfer, 200).await?;
    let path = policy(&p["item_id"], &p["site_location_id"])?;
    p["planning_method"] = json!("rop");
    p["lot_sizing_rule"] = json!("min_max");
    p["reorder_point_qty"] = json!("1");
    p["max_stock_qty"] = json!("100001");
    put(&pool, &path, &p, 200).await?;
    p["reorder_point_qty"] = json!("0");
    invalid(&pool, &path, &p, "max_stock_qty").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn expired_source_does_not_limit_the_current_fixed_batch(pool: PgPool) -> Result<()> {
    let (mut p, mut transfer, _) = inputs(&pool).await?;
    transfer.as_object_mut().context("source")?.remove("id");
    transfer["effective_at"] = json!("2000-01-01T00:00:00Z");
    transfer["expiration_at"] = json!("2001-01-01T00:00:00Z");
    transfer["max_order_qty"] = json!("1");
    post(&pool, SOURCES, transfer, 200).await?;
    p["lot_sizing_rule"] = json!("foq");
    p["fixed_order_qty"] = json!("100001");
    put(
        &pool,
        &policy(&p["item_id"], &p["site_location_id"])?,
        &p,
        200,
    )
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_route_after_shorter_window_names_combine_days(pool: PgPool) -> Result<()> {
    let (p, _, buy) = inputs(&pool).await?;
    sqlx::query("UPDATE item_planning_policy SET combine_days=60 WHERE site_location_id=$1::uuid")
        .bind(p["site_location_id"].as_str())
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_source SET effective_at=now()+interval '220 days' WHERE id=$1::uuid")
        .bind(buy["id"].as_str())
        .execute(&pool)
        .await?;
    invalid(
        &pool,
        &policy(&p["item_id"], &p["site_location_id"])?,
        &p,
        "combine_days",
    )
    .await
}
