use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::locks::hold;
use super::{
    CLEAR, IMPORT, MRP, SNAPSHOT, changed, demo, filled, plan, post, preview_and_clear, schedule,
    small_demo, state,
};

/// Reads the planned orders without IDs.
async fn planned(pool: &PgPool) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT concat_ws(' ', i.number, l.number, p.order_type, p.quantity, p.release_date,
                          p.receipt_date)
         FROM mrp_planned_order p JOIN item i ON i.id = p.item_id
         JOIN location l ON l.id = p.site_location_id
         JOIN mrp_planning_control c ON c.authoritative_run_id = p.mrp_run_id
         ORDER BY 1",
    )
    .fetch_all(pool)
    .await?)
}

// Tests 4, 5 and 15 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_total_reset_gives_the_state_of_a_new_database(pool: PgPool) -> Result<()> {
    let new = state(&pool).await?;
    let request = json!({"clear": "everything"});
    // An empty database has only its pool, and no list misses a table with a key.
    preview_and_clear(&pool, &request).await?;

    demo(&pool).await?;
    plan(&pool).await?;
    let first = planned(&pool).await?;
    assert!(first.len() > 2);
    let empty = json!({"clear": "everything", "confirm": true});
    post(&pool, CLEAR, empty, 200).await?;
    filled(&pool).await?;
    sqlx::query(
        "UPDATE system_setting SET timezone = 'America/New_York', plan_capacity = true,
                capacity_limit_pct = 50, capacity_buffer_days = 3, max_plan_rows = 9,
                combine_days = 14",
    )
    .execute(&pool)
    .await?;
    let done = preview_and_clear(&pool, &request).await?;
    for name in [
        "sales_orders",
        "firm_orders",
        "mrp_runs",
        "schedules",
        "items",
        "sites",
    ] {
        assert!(done["goes"][name].as_i64() > Some(0), "{name} {done}");
    }
    assert_eq!(done["goes"]["simulations"], 1);
    let stays = done["stays"].as_object().context("stays")?;
    assert!(stays.values().all(|count| count == 0), "{stays:?}");

    // The pool has a new ID, and each clear counts the firming number up.
    assert_eq!(
        changed(&new, &state(&pool).await?),
        [
            "demand_pool",
            "mrp_planning_control",
            "sched_planning_control",
            "system_setting"
        ]
    );
    let setting: (String, bool, String, i32, Option<i64>, Option<i32>) = sqlx::query_as(
        "SELECT timezone, plan_capacity, capacity_limit_pct::text, capacity_buffer_days,
                max_plan_rows, combine_days FROM system_setting",
    )
    .fetch_one(&pool)
    .await?;
    let zone = "America/New_York".to_owned();
    assert_eq!(setting, (zone, false, "90".into(), 0, None, None));
    wamn_mrp::set_planning_timezone(&pool, "UTC").await?;
    demo(&pool).await?;
    plan(&pool).await?;
    schedule(&pool).await?;
    assert_eq!(planned(&pool).await?, first);
    Ok(())
}

// Test 16 of the design. Each import needs the default pool.
#[sqlx::test(migrations = "../../migrations")]
async fn a_total_reset_makes_the_default_pool_again(pool: PgPool) -> Result<()> {
    let other = json!({"demand_pool": [
        {"number": "OTHER", "name": "Other", "type": "common", "status": "active",
         "is_default": false}
    ]});
    post(&pool, IMPORT, other, 200).await?;
    sqlx::raw_sql(
        "UPDATE demand_pool SET is_default = false, number = 'OLD' WHERE number = 'COMMON';
         UPDATE demand_pool SET is_default = true WHERE number = 'OTHER'",
    )
    .execute(&pool)
    .await?;
    post(
        &pool,
        CLEAR,
        json!({"clear": "everything", "confirm": true}),
        200,
    )
    .await?;
    let pools: Vec<(String, bool)> = sqlx::query_as("SELECT number, is_default FROM demand_pool")
        .fetch_all(&pool)
        .await?;
    assert_eq!(pools, [("COMMON".to_owned(), true)]);
    demo(&pool).await?;
    plan(&pool).await?;
    Ok(())
}

// Tests 2, 4, 5 and 14 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_clear_of_all_items_keeps_the_sites_for_the_next_catalog(pool: PgPool) -> Result<()> {
    let request = json!({"clear": "all_items"});
    preview_and_clear(&pool, &request).await?;
    filled(&pool).await?;
    let before = state(&pool).await?;
    let done = preview_and_clear(&pool, &request).await?;
    for name in ["sites", "work_centers", "customers", "vendors"] {
        assert_eq!(done["goes"][name], 0);
        assert!(done["stays"][name].as_i64() > Some(0), "{name} {done}");
    }
    let changed = changed(&before, &state(&pool).await?);
    for (group, tables) in wamn_planning_api::clear_groups() {
        if group == "base" {
            assert!(
                tables
                    .iter()
                    .all(|table| !changed.iter().any(|c| c == table))
            );
        }
    }
    assert!(!changed.iter().any(|table| table == "system_setting"));
    assert!(changed.iter().any(|table| table == "item_source"));

    // The next catalog has no sites and units, and it buys the pump in place of making it.
    let mut items = small_demo()?;
    let tables = items.as_object_mut().context("document")?;
    for (group, names) in wamn_planning_api::clear_groups() {
        if group == "base" {
            tables.retain(|table, _| !names.contains(&&**table) && !table.starts_with("bom"));
        }
    }
    let policies = items["item_planning_policy"]
        .as_array_mut()
        .context("policies")?;
    policies.retain(|policy| policy["item"] != "ROTOR");
    let sources = items["item_source"].as_array_mut().context("sources")?;
    sources.retain(|source| source["source_type"] != "make");
    let bought = json!({"item": "PUMP", "site_location": "PLANT", "source_type": "buy",
                        "vendor": "DEMO-V", "lead_time_days": 2});
    sources.push(bought);
    post(&pool, IMPORT, items, 200).await?;
    plan(&pool).await?;
    let orders = planned(&pool).await?;
    assert!(
        orders
            .iter()
            .any(|order| order.starts_with("PUMP PLANT purchase"))
    );
    // A source of the old catalog would make the pump.
    assert!(
        !orders.iter().any(|order| order.contains(" work ")),
        "{orders:?}"
    );
    Ok(())
}

// Test 10 of the design for the two large clears. No faulty request may widen a clear.
#[sqlx::test(migrations = "../../migrations")]
async fn a_wrong_request_deletes_nothing(pool: PgPool) -> Result<()> {
    filled(&pool).await?;
    let before = state(&pool).await?;
    let goes = post(&pool, CLEAR, json!({"clear": "all_items"}), 200).await?["goes"].clone();
    let mut unknown = goes.clone();
    unknown["orders"] = json!(1);
    let mut missing = goes.clone();
    missing.as_object_mut().context("goes")?.remove("items");
    let mut text = goes.clone();
    text["items"] = json!("1");
    for (body, status) in [
        (json!({}), 400),
        (json!({"clear": null}), 400),
        (json!({"clear": "all"}), 400),
        (json!({"clear": "everything", "extra": 1}), 400),
        (json!({"clear": "everything", "stop_runs": null}), 400),
        (json!({"clear": "everything", "stop_runs": "yes"}), 400),
        (json!({"clear": "everything", "expected": null}), 400),
        (json!({"clear": "everything", "expected": {}}), 400),
        (json!({"clear": "everything", "expected": unknown}), 400),
        (json!({"clear": "everything", "expected": missing}), 400),
        (json!({"clear": "everything", "expected": text}), 400),
        (json!({"clear": "items"}), 422),
    ] {
        let mut body = body;
        body["confirm"] = json!(true);
        post(&pool, CLEAR, body, status).await?;
    }
    post(
        &pool,
        CLEAR,
        json!({"clear": "everything", "confirm": null}),
        400,
    )
    .await?;
    let body = br#"{"clear":"everything","confirm":true}"#;
    let plain = super::common::request(&pool, "POST", CLEAR, "text/plain", body).await?;
    assert_eq!(plain.status, 415);
    assert_eq!(changed(&before, &state(&pool).await?), [""; 0]);
    Ok(())
}

// Test 33 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn more_rows_than_in_the_preview_refuse_the_clear(pool: PgPool) -> Result<()> {
    filled(&pool).await?;
    let request = json!({"clear": "all_items"});
    let preview = post(&pool, CLEAR, request, 200).await?;
    let mut confirmed = json!({"clear": "all_items", "expected": preview["goes"], "confirm": true});
    plan(&pool).await?;
    let before = state(&pool).await?;
    let mut refused = post(&pool, CLEAR, confirmed.clone(), 409).await?;
    let runs = preview["goes"]["mrp_runs"].as_i64().context("runs")?;
    assert_eq!(refused["goes"]["mrp_runs"], runs + 1);
    refused["goes"]["mrp_runs"] = json!(runs);
    assert_eq!(
        refused,
        json!({"code": "conflict", "goes": preview["goes"], "stays": preview["stays"],
               "runs": [], "message": "The data changed after the preview. Nothing was deleted."})
    );
    assert_eq!(changed(&before, &state(&pool).await?), [""; 0]);

    // Fewer rows are no reason to ask again.
    confirmed["expected"]["mrp_runs"] = json!(runs + 2);
    let done = post(&pool, CLEAR, confirmed, 200).await?;
    assert_eq!(done["goes"]["mrp_runs"], runs + 1);
    Ok(())
}

// Test 29 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn an_error_in_the_clear_deletes_nothing(pool: PgPool) -> Result<()> {
    filled(&pool).await?;
    sqlx::query("CREATE TABLE unknown_to_the_clear (id uuid REFERENCES sales_order(id))")
        .execute(&pool)
        .await?;
    let before = state(&pool).await?;
    for clear in ["all_items", "everything"] {
        let error = post(&pool, CLEAR, json!({"clear": clear, "confirm": true}), 500).await?;
        assert_eq!(error["code"], "internal_error");
    }
    assert_eq!(changed(&before, &state(&pool).await?), [""; 0]);
    Ok(())
}

// Test 28 of the design. A long download holds a table of results.
#[sqlx::test(migrations = "../../migrations")]
async fn a_clear_does_not_wait_for_ever(pool: PgPool) -> Result<()> {
    filled(&pool).await?;
    let before = state(&pool).await?;
    let mut download = pool.begin().await?;
    sqlx::query("SELECT count(*) FROM mrp_requirement")
        .execute(&mut *download)
        .await?;
    let request = json!({"clear": "everything", "confirm": true});
    let busy = json!({"code": "conflict",
        "message": "Another transaction conflicted with this one. Send the request again."});
    assert_eq!(post(&pool, CLEAR, request.clone(), 409).await?, busy);
    download.rollback().await?;

    let mut import = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('wamn-planning-api/import', 0))")
        .execute(&mut *import)
        .await?;
    assert_eq!(post(&pool, CLEAR, request.clone(), 409).await?, busy);
    import.rollback().await?;
    assert_eq!(changed(&before, &state(&pool).await?), [""; 0]);
    post(&pool, CLEAR, request, 200).await?;
    Ok(())
}

// Tests 26 and 27 of the design. An import, a calculation of the costs and a clear wait for
// each other and never end in a deadlock.
#[sqlx::test(migrations = "../../migrations")]
async fn a_clear_waits_for_other_writers(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let request = json!({"clear": "all_items", "confirm": true});
    let stock = hold(&pool, "inventory").await?;
    // The import has its lock and stands at the stock.
    let import = post(&pool, IMPORT, small_demo()?, 200);
    let clear = async {
        super::locks::wanted_any(&pool, "inventory").await?;
        let clear = post(&pool, CLEAR, request.clone(), 200);
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            stock.rollback().await?;
            anyhow::Ok(())
        };
        let (clear, released) = tokio::join!(clear, release);
        released?;
        clear
    };
    let (import, clear) = tokio::join!(import, clear);
    import?;
    assert!(clear?["goes"]["items"].as_i64() > Some(0));
    let items: i64 = sqlx::query_scalar("SELECT count(*) FROM item")
        .fetch_one(&pool)
        .await?;
    assert_eq!(items, 0);

    demo(&pool).await?;
    let mut costs = pool.begin().await?;
    sqlx::query("LOCK TABLE item_source IN EXCLUSIVE MODE")
        .execute(&mut *costs)
        .await?;
    let clear = post(&pool, CLEAR, request, 200);
    let end = async {
        super::locks::wanted(&pool, "item_source", "AccessExclusiveLock").await?;
        sqlx::query("DELETE FROM item_standard_cost")
            .execute(&mut *costs)
            .await?;
        costs.commit().await?;
        anyhow::Ok(())
    };
    let (clear, ended) = tokio::join!(clear, end);
    ended?;
    clear?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_order_action_after_a_clear_finds_no_order(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let run = post(&pool, MRP, json!({"snapshot_at": SNAPSHOT}), 200).await?;
    let planned: Vec<String> = sqlx::query_scalar("SELECT id::text FROM mrp_planned_order")
        .fetch_all(&pool)
        .await?;
    post(
        &pool,
        CLEAR,
        json!({"clear": "all_items", "confirm": true}),
        200,
    )
    .await?;
    let answer: Value = post(&pool, super::FIRM, json!({"ids": planned}), 200).await?;
    assert_eq!(
        (&answer["done"], &answer["failed"]),
        (&json!(0), &json!(planned.len()))
    );
    // The numbers of the admissions go on, so a new plan is never older than a deleted one.
    demo(&pool).await?;
    let next = plan(&pool).await?;
    assert_eq!(next["status"], "published");
    assert!(next["admission_seq"].as_i64() > run["admission_seq"].as_i64());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn total_reset_restores_the_promised_sales_date(pool: PgPool) -> Result<()> {
    sqlx::query("UPDATE system_setting SET sales_date='requested'")
        .execute(&pool)
        .await?;
    preview_and_clear(&pool, &json!({"clear":"everything"})).await?;
    let saved: String = sqlx::query_scalar("SELECT sales_date FROM system_setting")
        .fetch_one(&pool)
        .await?;
    assert_eq!(saved, "promised");
    Ok(())
}
