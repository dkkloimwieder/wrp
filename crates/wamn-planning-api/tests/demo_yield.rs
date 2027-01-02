//! Operation and component yields of the demo catalog.

mod common;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;

async fn text(pool: &PgPool, query: &str) -> Result<String> {
    let path = format!("/api/demo/catalog{query}");
    let reply = common::request(pool, "GET", &path, "", b"").await?;
    assert_eq!(reply.status, 200, "{path}");
    assert_eq!(reply.content_type, "application/json");
    Ok(reply.body)
}

async fn catalog(pool: &PgPool, query: &str) -> Result<Value> {
    Ok(serde_json::from_str(&text(pool, query).await?)?)
}

fn rows<'a>(data: &'a mut Value, table: &str) -> Result<&'a mut Vec<Value>> {
    data[table]
        .as_array_mut()
        .with_context(|| format!("Missing {table}"))
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_default_values_do_not_change_the_catalog(pool: PgPool) -> Result<()> {
    let plain = text(&pool, "?sites=2").await?;
    assert!(!plain.contains("operation_yield_pct"));
    assert!(!plain.contains("component_yield_pct"));
    assert!(!plain.contains("order_multiple"));
    let units = &serde_json::from_str::<Value>(&plain)?["unit_of_measure_type"];
    assert_eq!(units[0]["whole_units"], true);
    for query in [
        "&operation_yield_pct=100",
        "&component_yield_pct=100",
        "&operation_yield_pct=100.00&component_yield_pct=100.0",
    ] {
        let same = text(&pool, &format!("?sites=2{query}")).await?;
        assert!(same == plain, "{query} changes the catalog");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_parameter_changes_only_its_field(pool: PgPool) -> Result<()> {
    let plain = catalog(&pool, "?sites=2&max_order_factor=5").await?;
    for (query, percent, rate) in [
        ("&operation_yield_pct=95", Some("95"), None),
        ("&component_yield_pct=98.50", None, Some("98.5")),
        (
            "&operation_yield_pct=99.5&component_yield_pct=98",
            Some("99.5"),
            Some("98"),
        ),
    ] {
        let mut data = catalog(&pool, &format!("?sites=2&max_order_factor=5{query}")).await?;
        let made = rows(&mut data, "item_source")?
            .iter()
            .filter(|s| s["source_type"] == "make")
            .count();
        assert_eq!(made, 5000);
        assert!(!rows(&mut data, "bom_operation")?.is_empty());
        assert!(!rows(&mut data, "bom_operation_line")?.is_empty());
        for step in rows(&mut data, "bom_operation")? {
            assert_eq!(
                step.as_object_mut()
                    .context("step")?
                    .remove("operation_yield_pct"),
                percent.map(|p| json!(p))
            );
        }
        for line in rows(&mut data, "bom_operation_line")? {
            assert_eq!(
                line.as_object_mut()
                    .context("line")?
                    .remove("component_yield_pct"),
                rate.map(|p| json!(p))
            );
        }
        assert!(data == plain, "{query} changes other fields");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_wrong_percentage_is_refused(pool: PgPool) -> Result<()> {
    for (query, field) in [
        ("operation_yield_pct=0", "operation_yield_pct"),
        ("operation_yield_pct=-5", "operation_yield_pct"),
        ("operation_yield_pct=100.1", "operation_yield_pct"),
        ("operation_yield_pct=99.1234567", "operation_yield_pct"),
        ("operation_yield_pct=NaN", "operation_yield_pct"),
        ("operation_yield_pct=", "operation_yield_pct"),
        ("component_yield_pct=-1", "component_yield_pct"),
        ("component_yield_pct=100.5", "component_yield_pct"),
        // The rate has six decimal places.
        ("component_yield_pct=9.0000001", "component_yield_pct"),
        ("component_yield_pct=1_0", "component_yield_pct"),
    ] {
        let path = format!("/api/demo/catalog?{query}");
        let reply = common::request(&pool, "GET", &path, "", b"").await?;
        assert_eq!(reply.status, 422, "{query}");
        let error: Value = serde_json::from_str(&reply.body)?;
        let message = error["message"].as_str().context("message")?;
        assert!(message.contains(field), "{query}: {message}");
    }
    Ok(())
}

/// The smallest maximum of a made item is 2, and one of 2 started units must be good.
#[sqlx::test(migrations = "../../migrations")]
async fn a_yield_that_no_plan_can_use_is_refused_with_its_limit(pool: PgPool) -> Result<()> {
    for (factor, low, limit) in [
        (1, "70.710677", "70.710678"),
        (5, "31.622775", "31.622776"),
        (3, "40.824828", "40.824829"),
    ] {
        let path = |percent: &str| {
            format!("/api/demo/catalog?max_order_factor={factor}&operation_yield_pct={percent}")
        };
        let reply = common::request(&pool, "GET", &path(low), "", b"").await?;
        assert_eq!(reply.status, 422, "{factor}");
        let error: Value = serde_json::from_str(&reply.body)?;
        assert_eq!(
            error["message"],
            format!(
                "operation_yield_pct must be at least {limit} with max_order_factor {factor}. \
                 Below it, the largest order of an item has no whole good unit."
            )
        );
        let reply = common::request(&pool, "GET", &path(limit), "", b"").await?;
        assert_eq!(reply.status, 200, "{factor}");
    }
    Ok(())
}

/// The unit type has whole units, so MRP rounds each start up and its good units down.
#[sqlx::test(migrations = "../../migrations")]
async fn a_plan_of_the_catalog_starts_whole_units(pool: PgPool) -> Result<()> {
    let post = async |path: &str, body: &str| {
        let media = "application/json";
        let reply = common::request(&pool, "POST", path, media, body.as_bytes()).await?;
        let start: String = reply.body.chars().take(500).collect();
        assert_eq!(reply.status, 200, "{path} {start}");
        anyhow::Ok(reply.body)
    };
    let data = text(
        &pool,
        "?items=300&sites=2&operation_yield_pct=95&component_yield_pct=98",
    )
    .await?;
    post("/api/import", &data).await?;
    let demand = post(
        "/api/demo/demand",
        r#"{"site":"D10-SITE","start_date":"2026-01-05","min_days":100,"items":10,
            "orders":20,"min_levels":3,"forecast_weeks":0}"#,
    )
    .await?;
    post("/api/import", &demand).await?;
    post(
        "/api/mrp/run",
        r#"{"snapshot_at":"2026-01-05T00:00:00Z","horizon_days":200}"#,
    )
    .await?;
    let (work, fractions, covered, more): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE order_type = 'work'),
                count(*) FILTER (WHERE start_qty <> trunc(start_qty) OR quantity <> trunc(quantity)),
                count(*) FILTER (WHERE order_type = 'work' AND quantity = floor(start_qty * (SELECT input_pct FROM mrp_run_operation o WHERE o.mrp_run_id=p.mrp_run_id AND o.bom_revision_id=p.bom_revision_id ORDER BY position DESC LIMIT 1) * 0.0095)),
                (SELECT count(*) FROM mrp_requirement WHERE required_qty <> trunc(required_qty))
         FROM mrp_planned_order p",
    )
    .fetch_one(&pool)
    .await?;
    assert!(work > 50, "{work}");
    assert_eq!((fractions, more), (0, 0));
    assert_eq!(covered, work);
    Ok(())
}
