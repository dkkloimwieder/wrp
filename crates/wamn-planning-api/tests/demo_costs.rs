//! Costs, normal lots and rates of the demo catalog.
mod common;

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::PgPool;

const ITEMS: &str = include_str!("../demo/item.csv");

async fn call(pool: &PgPool, method: &str, path: &str, body: &[u8]) -> Result<Value> {
    let reply = common::request(pool, method, path, "application/json", body).await?;
    let start: String = reply.body.chars().take(800).collect();
    assert_eq!(reply.status, 200, "{path} {start}");
    assert_eq!(reply.content_type, "application/json");
    Ok(serde_json::from_str(&reply.body)?)
}

fn rows<'a>(data: &'a Value, table: &str) -> Result<&'a [Value]> {
    Ok(data[table]
        .as_array()
        .with_context(|| format!("Missing {table}"))?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn unit_costs_are_a_new_last_column_and_change_nothing_else(pool: PgPool) -> Result<()> {
    let mut before = String::new();
    let mut costs = Vec::new();
    for line in ITEMS.lines() {
        let (rest, cost) = line.rsplit_once(',').context("columns")?;
        before += rest;
        before.push('\n');
        if cost == "unit_cost" {
            continue;
        }
        if rest.contains(",purchased,") {
            costs.push(Decimal::from_str_exact(cost)?);
        } else {
            assert_eq!(cost, "", "{line}");
        }
    }
    let digest: String = sqlx::query_scalar("SELECT encode(sha256($1),'hex')")
        .bind(before.as_bytes())
        .fetch_one(&pool)
        .await?;
    // Digest of the file before it had unit costs.
    assert_eq!(
        digest,
        "c45319d66cdc21e722fd0317e20f38569324e0362a456dcdf94f589ffc301463"
    );
    assert_eq!(costs.len(), 5000);
    let (low, high) = (Decimal::new(50, 2), Decimal::new(5000, 2));
    assert!(
        costs
            .iter()
            .all(|c| (low..=high).contains(c) && c.scale() == 2)
    );
    costs.sort_unstable();
    assert!(costs[0] < Decimal::ONE && costs[4999] > Decimal::from(49));
    let middle = costs[2500];
    assert!(
        (Decimal::from(23)..Decimal::from(28)).contains(&middle),
        "{middle}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn normal_lots_ignore_the_factor_and_each_site_has_its_rates(pool: PgPool) -> Result<()> {
    let mut maximums = BTreeMap::new();
    for row in csv::Reader::from_reader(ITEMS.as_bytes()).records() {
        let row = row?;
        maximums.insert(row[0].to_owned(), row[8].to_owned());
    }
    for query in ["?sites=2", "?sites=2&max_order_factor=5"] {
        let data = call(&pool, "GET", &format!("/api/demo/catalog{query}"), b"").await?;
        let mut lots = 0;
        for source in rows(&data, "item_source")? {
            let number = source["item"].as_str().context("item")?;
            if source["source_type"] == "make" {
                assert_eq!(source["standard_lot_qty"], maximums[number], "{number}");
                lots += 1;
            } else {
                assert!(source.get("standard_lot_qty").is_none(), "{source}");
            }
        }
        assert_eq!(lots, 5000);
        let centers = rows(&data, "work_center")?;
        assert_eq!(centers.len(), 20);
        for center in centers {
            let expected = if center["site_location"] == "D10-SITE" {
                ("30", "50")
            } else {
                ("27", "46")
            };
            assert_eq!(center["labor_rate"], expected.0);
            assert_eq!(center["overhead_rate"], expected.1);
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_standard_cost_has_no_error_at_both_sites(pool: PgPool) -> Result<()> {
    let data = call(&pool, "GET", "/api/demo/catalog?sites=2", b"").await?;
    call(&pool, "POST", "/api/import", &serde_json::to_vec(&data)?).await?;
    let policies = rows(&data, "item_planning_policy")?.len();
    let path = "/api/cost/standard/run";
    let started = std::time::Instant::now();
    let run = call(&pool, "POST", path, br#"{"date":"2026-01-05"}"#).await?;
    eprintln!(
        "Estimated cost of {} items took {:?}",
        run["items"],
        started.elapsed()
    );
    assert_eq!(run["items"], json!(policies));

    let cost = async |item: &str, site: &str| {
        sqlx::query_as::<_, (Decimal, Decimal, Decimal)>(
            "SELECT c.material_cost, c.labor_cost, c.overhead_cost
             FROM item_standard_cost c JOIN item i ON i.id=c.item_id
             JOIN location l ON l.id=c.site_location_id WHERE i.number=$1 AND l.number=$2",
        )
        .bind(item)
        .bind(site)
        .fetch_one(&pool)
        .await
    };
    // The second site makes D10-S004 and sends it to the first one.
    let made = cost("D10-S004", "D10-SITE-2").await?;
    assert_eq!(cost("D10-S004", "D10-SITE").await?, made);
    let (_, labor, overhead) = made;
    // Both are hours times a rate. The rounding to six places can add up to 0.00005.
    let difference = labor * Decimal::from(46) - overhead * Decimal::from(27);
    assert!(difference.abs() < Decimal::new(5, 5), "{difference}");
    // One operation of half an hour for a normal lot, and 12 to 60 units for each hour.
    assert!(labor > Decimal::ZERO && labor < Decimal::from(9), "{labor}");
    // A product with 20 levels collects the cost of all of them.
    let (material, labor, overhead) = cost("D10-F20-19", "D10-SITE").await?;
    let (_, lower, _) = cost("D10-A3800", "D10-SITE").await?;
    assert!(material > Decimal::ZERO && labor > lower && overhead > labor);
    assert_eq!(
        cost("D10-F20-19", "D10-SITE-2").await?,
        (material, labor, overhead)
    );
    Ok(())
}
