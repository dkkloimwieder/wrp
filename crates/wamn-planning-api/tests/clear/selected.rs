//! A clear of selected orders, by IDs and by the filters of a page.

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::{CLEAR, changed, demo, filled, plan, post, preview_and_clear, schedule, state};

/// Reads the ID of one row, for example `purchase_order WHERE number = 'DEMO-PO'`.
async fn id(pool: &PgPool, rows: &str) -> Result<String> {
    let sql = format!("SELECT id::text FROM {rows}");
    let id = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).fetch_one(pool);
    id.await.with_context(|| rows.to_owned())
}

/// Clears and returns the counts above zero, without the runs.
async fn cleared(pool: &PgPool, order_type: &str, selection: Value) -> Result<Value> {
    let mut request = json!({"clear": "orders", "type": order_type});
    let fields = selection.as_object().context("selection")?.clone();
    request.as_object_mut().context("request")?.extend(fields);
    let preview = post(pool, CLEAR, request.clone(), 200).await?;
    request["confirm"] = json!(true);
    request["expected"] = preview["goes"].clone();
    let done = post(pool, CLEAR, request, 200).await?;
    assert_eq!(
        (&done["goes"], &done["stays"]),
        (&preview["goes"], &preview["stays"])
    );
    let goes = done["goes"].as_object().context("goes")?;
    assert!(goes["mrp_runs"].as_i64() > Some(0));
    let goes = goes
        .iter()
        .filter(|(name, count)| **count != 0 && !["mrp_runs", "schedules"].contains(&&***name));
    let goes: Map<_, _> = goes
        .map(|(name, count)| (name.clone(), count.clone()))
        .collect();
    // The orders that stay are still a valid plan and a valid schedule.
    plan(pool).await?;
    schedule(pool).await?;
    Ok(goes.into())
}

// Test 8 of the design for IDs.
#[sqlx::test(migrations = "../../migrations")]
async fn one_selected_order_of_each_type_goes_alone(pool: PgPool) -> Result<()> {
    filled(&pool).await?;
    let firm = "mrp_firm_planned_order WHERE status = 'firmed'";
    // The firm order of the rotor goes alone here. Its work order stays.
    let rotor =
        "mrp_firm_planned_order f WHERE item_id = (SELECT id FROM item WHERE number = 'ROTOR')";
    let work = |item: &str| {
        format!("work_order WHERE item_id = (SELECT id FROM item WHERE number = '{item}')")
    };
    for (order_type, rows, expected) in [
        ("firm", rotor.to_owned(), json!({"firm_orders": 1})),
        ("firm", firm.to_owned(), json!({"firm_orders": 1})),
        (
            "sales",
            "sales_order WHERE number = 'DEMO-SO2'".to_owned(),
            json!({"sales_orders": 1, "reservations": 1}),
        ),
        (
            "forecast",
            "demand_forecast".to_owned(),
            json!({"forecasts": 1}),
        ),
        // The production record of both work orders stays, because the pump is still in it.
        ("work", work("ROTOR"), json!({"work_orders": 1})),
        (
            "purchase",
            "purchase_order WHERE number = 'DEMO-PO'".to_owned(),
            json!({"purchase_orders": 1, "receipts": 1, "reservations": 2}),
        ),
        (
            "work",
            work("PUMP"),
            json!({"work_orders": 1, "firm_orders": 1, "production_records": 2, "reservations": 1,
                "stock_in_process": 2}),
        ),
        (
            "transfer",
            "transfer_order".to_owned(),
            json!({"transfer_orders": 1, "firm_orders": 1, "receipts": 1}),
        ),
        (
            "purchase",
            "purchase_order ORDER BY number LIMIT 1".to_owned(),
            json!({"purchase_orders": 1, "firm_orders": 1}),
        ),
    ] {
        let selected = id(&pool, &rows).await?;
        // A repeated ID counts once.
        let goes = cleared(&pool, order_type, json!({"ids": [selected, selected]})).await?;
        assert_eq!(goes, expected, "{rows}");
    }
    let left: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM sales_order), (SELECT count(*) FROM purchase_order),
                (SELECT count(*) FROM mrp_firm_planned_order), (SELECT count(*) FROM allocation)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(left, (1, 1, 1, 0));
    Ok(())
}

// Test 8 of the design for filters. A selection by a filter has no limit.
#[sqlx::test(migrations = "../../migrations")]
async fn a_filter_selects_every_row_of_its_page(pool: PgPool) -> Result<()> {
    filled(&pool).await?;
    sqlx::query(
        "INSERT INTO demand_forecast (id, item_id, site_location_id, demand_pool_id, scenario,
                                      bucket_date, quantity, uom_id)
         SELECT uuidv7(), item_id, site_location_id, demand_pool_id, 'many', bucket_date + n, 1, uom_id
         FROM demand_forecast, generate_series(1, 1200) n",
    )
    .execute(&pool)
    .await?;
    for (order_type, filters, expected) in [
        (
            "forecast",
            json!({"scenario": "many"}),
            json!({"forecasts": 1200}),
        ),
        (
            "sales",
            json!({"search": "so1", "search_in": "number"}),
            json!({"sales_orders": 1}),
        ),
        (
            "firm",
            json!({"status": "converted", "order_type": ["work", "transfer"]}),
            json!({"firm_orders": 3}),
        ),
        (
            "purchase",
            json!({"number": "DEMO-PO"}),
            json!({"purchase_orders": 1, "receipts": 1, "reservations": 2}),
        ),
    ] {
        let goes = cleared(&pool, order_type, json!({"filters": filters})).await?;
        assert_eq!(goes, expected, "{filters}");
    }
    // A selected clear can also delete the simulations.
    let request = json!({"clear": "orders", "type": "sales", "filters": {"number": "DEMO-SO2"},
                         "simulations": true});
    let done = preview_and_clear(&pool, &request).await;
    // Afterwards the filter finds nothing, so the simulations are only in the first answer.
    assert_eq!(done?["goes"]["simulations"], 1);
    Ok(())
}

// Test 9 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_selection_without_rows_changes_nothing(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    plan(&pool).await?;
    let before = state(&pool).await?;
    let known = id(&pool, "sales_order WHERE number = 'DEMO-SO1'").await?;
    let missing = [1_u128, 2].map(|n| Uuid::from_u128(n).to_string());
    for confirm in [false, true] {
        let request = json!({"clear": "orders", "type": "sales", "confirm": confirm,
                             "ids": [missing[1], known, missing[0]]});
        assert_eq!(
            post(&pool, CLEAR, request, 404).await?,
            json!({"code": "not_found", "ids": missing,
                   "message": "2 of the selected rows do not exist. Nothing was deleted."})
        );
        // The ID of an order of another type is unknown too.
        let request =
            json!({"clear": "orders", "type": "purchase", "confirm": confirm, "ids": [known]});
        assert_eq!(
            post(&pool, CLEAR, request, 404).await?["message"],
            "1 of the selected rows does not exist. Nothing was deleted."
        );
        let request = json!({"clear": "orders", "type": "sales", "confirm": confirm,
                             "simulations": true, "filters": {"number": "OTHER"}});
        let answer = post(&pool, CLEAR, request, 200).await?;
        assert_eq!(answer["done"], confirm);
        let goes = answer["goes"].as_object().context("goes")?;
        assert!(goes.values().all(|count| count == 0), "{goes:?}");
        assert_eq!(answer["stays"]["mrp_runs"], 1);
    }
    assert_eq!(changed(&before, &state(&pool).await?), [""; 0]);
    Ok(())
}

// Test 10 of the design for selections.
#[sqlx::test(migrations = "../../migrations")]
async fn a_wrong_selection_deletes_nothing(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    plan(&pool).await?;
    let before = state(&pool).await?;
    let id = id(&pool, "sales_order WHERE number = 'DEMO-SO1'").await?;
    let filters = json!({"number": "DEMO-SO1"});
    let mut many = vec![id.clone()];
    many.extend((0..1000).map(|i| Uuid::from_u128(u128::MAX - i).to_string()));
    for (body, status) in [
        (json!({"type": "sales"}), 422),
        (json!({"ids": [id]}), 422),
        (json!({"filters": filters}), 422),
        (
            json!({"type": "sales", "ids": [id], "filters": filters}),
            422,
        ),
        (json!({"types": ["sales"], "type": "sales"}), 422),
        (json!({"types": ["sales"], "ids": [id]}), 422),
        (json!({"types": ["sales"], "filters": filters}), 422),
        (json!({"type": "sales", "filters": {}}), 422),
        (json!({"type": "sales", "ids": many}), 422),
        (json!({"type": "stock", "ids": [id]}), 422),
        (json!({"type": "stock", "filters": filters}), 422),
        (json!({"type": null, "ids": [id]}), 400),
        (json!({"type": "sales", "ids": null}), 400),
        (
            json!({"type": "sales", "ids": null, "filters": filters}),
            400,
        ),
        (json!({"type": "sales", "ids": []}), 400),
        (json!({"type": "sales", "ids": ["oops"]}), 400),
        (json!({"type": "sales", "filters": null}), 400),
        (json!({"type": "sales", "filters": []}), 400),
        (json!({"type": "sales", "filters": {"nothing": "x"}}), 400),
        (
            json!({"type": "sales", "filters": {"search_in": "number"}}),
            400,
        ),
        (json!({"type": "sales", "filters": {"search": ""}}), 400),
        (json!({"type": "sales", "filters": {"limit": 1}}), 400),
        (json!({"type": "item", "ids": [id]}), 400),
        (json!({"clear": "all_items", "ids": [id]}), 422),
        (
            json!({"clear": "everything", "type": "sales", "filters": filters}),
            422,
        ),
        (json!({"clear": "items", "ids": [id]}), 422),
    ] {
        for confirm in [false, true] {
            let mut body = body.clone();
            if body["clear"].is_null() {
                body["clear"] = json!("orders");
            }
            body["confirm"] = json!(confirm);
            post(&pool, CLEAR, body, status).await?;
        }
    }
    assert_eq!(changed(&before, &state(&pool).await?), [""; 0]);
    Ok(())
}
