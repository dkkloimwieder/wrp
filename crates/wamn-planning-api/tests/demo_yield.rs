//! Planned yield and scrap allowance of the demo catalog.

mod common;

use std::collections::HashSet;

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
    assert!(!plain.contains("yield_pct"));
    assert!(!plain.contains("scrap_allowance_rate"));
    assert!(!plain.contains("order_multiple"));
    let units = &serde_json::from_str::<Value>(&plain)?["unit_of_measure_type"];
    assert_eq!(units[0]["whole_units"], true);
    for query in [
        "&yield_pct=100",
        "&scrap_allowance_pct=0",
        "&yield_pct=100.00&scrap_allowance_pct=0.0",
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
        ("&yield_pct=95", Some("95"), None),
        ("&scrap_allowance_pct=2.50", None, Some("0.025")),
        (
            "&yield_pct=99.5&scrap_allowance_pct=2",
            Some("99.5"),
            Some("0.02"),
        ),
    ] {
        let mut data = catalog(&pool, &format!("?sites=2&max_order_factor=5{query}")).await?;
        let mut made = 0;
        for source in rows(&mut data, "item_source")? {
            let make = source["source_type"] == "make";
            let row = source.as_object_mut().context("source")?;
            assert!(!row.contains_key("order_multiple"), "{query}");
            let expected = percent.filter(|_| make).map(|value| json!(value));
            assert_eq!(row.remove("yield_pct"), expected, "{query}");
            made += usize::from(make);
        }
        assert_eq!(made, 5000);
        // The planned yield covers the loss of made parts, so only bought parts get an allowance.
        let bought: HashSet<Value> = rows(&mut data, "item_source")?
            .iter()
            .filter(|source| source["source_type"] == "buy")
            .map(|source| source["item"].clone())
            .collect();
        let mut with_rate = 0;
        for line in rows(&mut data, "bom_operation_line")? {
            let row = line.as_object_mut().context("line")?;
            let expected = rate
                .filter(|_| bought.contains(&row["item"]))
                .map(|value| json!(value));
            with_rate += usize::from(expected.is_some());
            assert_eq!(row.remove("scrap_allowance_rate"), expected, "{query}");
        }
        let lines = rows(&mut data, "bom_operation_line")?.len();
        assert_eq!(with_rate > 0, rate.is_some(), "{query}");
        assert!(with_rate < lines, "{query}");
        assert!(data == plain, "{query} changes other fields");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_wrong_percentage_is_refused(pool: PgPool) -> Result<()> {
    for (query, field) in [
        ("yield_pct=0", "yield_pct"),
        ("yield_pct=-5", "yield_pct"),
        ("yield_pct=100.1", "yield_pct"),
        ("yield_pct=99.1234567", "yield_pct"),
        ("yield_pct=NaN", "yield_pct"),
        ("yield_pct=", "yield_pct"),
        ("scrap_allowance_pct=-1", "scrap_allowance_pct"),
        ("scrap_allowance_pct=100.5", "scrap_allowance_pct"),
        // The rate has six decimal places.
        ("scrap_allowance_pct=2.00001", "scrap_allowance_pct"),
        ("scrap_allowance_pct=1_0", "scrap_allowance_pct"),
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
        (1, "49.999999", "50"),
        (5, "9.999999", "10"),
        (3, "16.6", "16.666667"),
    ] {
        let path = |percent: &str| {
            format!("/api/demo/catalog?max_order_factor={factor}&yield_pct={percent}")
        };
        let reply = common::request(&pool, "GET", &path(low), "", b"").await?;
        assert_eq!(reply.status, 422, "{factor}");
        let error: Value = serde_json::from_str(&reply.body)?;
        assert_eq!(
            error["message"],
            format!(
                "yield_pct must be at least {limit} with max_order_factor {factor}. \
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
    let data = text(&pool, "?sites=2&yield_pct=95&scrap_allowance_pct=2").await?;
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
                count(*) FILTER (WHERE order_type = 'work' AND quantity = floor(start_qty * 0.95)),
                (SELECT count(*) FROM mrp_requirement WHERE required_qty <> trunc(required_qty))
         FROM mrp_planned_order",
    )
    .fetch_one(&pool)
    .await?;
    assert!(work > 50, "{work}");
    assert_eq!((fractions, more), (0, 0));
    assert_eq!(covered, work);
    Ok(())
}
