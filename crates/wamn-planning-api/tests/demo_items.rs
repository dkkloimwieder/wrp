//! Demo catalog with a chosen number of items.
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;

async fn call(
    pool: &PgPool,
    method: &str,
    path: &str,
    body: Option<&Value>,
    status: u16,
) -> Result<String> {
    let media = body.map_or("", |_| "application/json");
    let body = body.map(Value::to_string).unwrap_or_default();
    let reply = common::request(pool, method, path, media, body.as_bytes()).await?;
    let start: String = reply.body.chars().take(800).collect();
    assert_eq!(reply.status, status, "{path} {start}");
    assert_eq!(reply.content_type, "application/json");
    Ok(reply.body)
}

async fn catalog(pool: &PgPool, query: &str) -> Result<Value> {
    let path = format!("/api/demo/catalog?{query}");
    Ok(serde_json::from_str(
        &call(pool, "GET", &path, None, 200).await?,
    )?)
}

async fn post(pool: &PgPool, path: &str, body: &Value, status: u16) -> Result<Value> {
    Ok(serde_json::from_str(
        &call(pool, "POST", path, Some(body), status).await?,
    )?)
}

/// The texts of one field in all rows of a table.
fn texts<'a>(data: &'a Value, table: &str, field: &str) -> Result<BTreeSet<&'a str>> {
    let rows = data[table].as_array().with_context(|| table.to_owned())?;
    let texts = rows.iter().map(|row| row.pointer(field)?.as_str());
    texts
        .collect::<Option<_>>()
        .with_context(|| field.to_owned())
}

/// Checks that nothing is missing and that nothing is without a use.
fn check(data: &Value, sites: usize) -> Result<()> {
    let items = texts(data, "item", "/number")?;
    let used = texts(data, "bom_operation_line", "/item")?;
    assert!(used.is_subset(&items), "a part is missing");
    let products: BTreeSet<_> = items.iter().filter(|n| n.starts_with("D10-F")).collect();
    let unused = items.difference(&used).collect::<BTreeSet<_>>();
    assert_eq!(unused, products, "only a product has no parent");
    assert_eq!(texts(data, "item_source", "/item")?, items);

    let sources = data["item_source"].as_array().context("sources")?;
    let bought = sources.iter().filter_map(|row| row["vendor"].as_str());
    assert_eq!(texts(data, "vendor", "/number")?, bought.collect());
    let boms = sources.iter().filter_map(|row| row["bom"].as_str());
    assert_eq!(texts(data, "bom", "/number")?, boms.collect());
    let centers = texts(data, "work_center", "/number")?;
    let work = texts(data, "bom_operation", "/work_center/number")?;
    assert_eq!(centers, work);
    let stations = data["sched_resource"].as_array().context("stations")?;
    assert_eq!(stations.len(), 3 * centers.len());
    let locations = texts(data, "location", "/site_location")?;
    assert_eq!(locations.len(), sites);
    assert_eq!(texts(data, "bom_site", "/site_location")?.len(), sites);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_small_catalog_has_whole_products_of_all_depths(pool: PgPool) -> Result<()> {
    for (items, least) in [(50, 45), (300, 285), (1_000, 985)] {
        for sites in 1..=2 {
            let data = catalog(&pool, &format!("items={items}&sites={sites}")).await?;
            check(&data, sites).with_context(|| format!("{items} items"))?;
            let count = data["item"].as_array().context("items")?.len();
            assert!((least..=items).contains(&count), "{count} of {items}");
        }
    }
    let data = catalog(&pool, "items=300").await?;
    let items = texts(&data, "item", "/number")?;
    // The two digits after the F are the levels of a product.
    let levels = items
        .iter()
        .filter_map(|n| n.strip_prefix("D10-F")?.get(..2));
    let levels: BTreeSet<_> = levels.collect();
    assert!(levels.contains("01") && levels.contains("13"), "{levels:?}");
    assert!(levels.len() >= 6, "{levels:?}");
    // The lead times of the parts are 10 to 60 days, as in the complete catalog.
    let mut days = BTreeMap::<_, u32>::new();
    for source in data["item_source"].as_array().context("sources")? {
        if source["source_type"] == "buy" {
            let lead = source["lead_time_days"].as_u64().context("days")?;
            *days.entry(lead / 10).or_default() += 1;
        }
    }
    assert!((1..=5).all(|ten| days[&ten] >= 20), "{days:?}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn all_items_give_the_same_answer_as_no_number(pool: PgPool) -> Result<()> {
    for query in [
        "",
        "sites=2&max_order_factor=5&operation_yield_pct=95&component_yield_pct=98",
    ] {
        let path = format!("/api/demo/catalog?{query}");
        let plain = call(&pool, "GET", &path, None, 200).await?;
        let all = call(&pool, "GET", &format!("{path}&items=10000"), None, 200).await?;
        assert!(plain == all, "{query}");
    }
    for value in [
        "49",
        "10001",
        "0",
        "-1",
        "text",
        "300.0",
        "",
        "300&items=300",
    ] {
        let path = format!("/api/demo/catalog?items={value}");
        let error: Value = serde_json::from_str(&call(&pool, "GET", &path, None, 422).await?)?;
        assert_eq!(error["code"], "invalid_data", "{path}");
        let message = error["message"].as_str().context("message")?;
        assert!(message.contains("items as a whole number from 50 to 10000"));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn varied_vendors_have_four_profiles_and_second_sources(pool: PgPool) -> Result<()> {
    let plain = catalog(&pool, "").await?;
    assert!(catalog(&pool, "vendors=equal").await? == plain);
    let mut varied = catalog(&pool, "vendors=varied").await?;
    let mut profiles = BTreeMap::<_, u32>::new();
    for row in varied["vendor_performance"].as_array().context("vendors")? {
        let fields = [
            "on_time_pct",
            "days_late_low",
            "days_late_likely",
            "days_late_high",
        ];
        let values = fields.map(|field| row[field].as_str().unwrap_or_default());
        *profiles.entry(values).or_default() += 1;
    }
    let expected = [
        (["70", "3", "7", "25"], 5),
        (["90", "1", "3", "10"], 5),
        (["95", "1", "2", "5"], 5),
        (["98", "1", "1", "3"], 5),
    ];
    assert_eq!(profiles, expected.into());
    let sources = varied["item_source"].as_array().context("sources")?;
    let of = |item: &str| -> Vec<Value> {
        let rows = sources.iter().filter(|row| row["item"] == item);
        let rows = rows.map(|row| {
            json!([
                row["vendor"],
                row["priority"],
                row["lead_time_days"],
                row["unit_cost"]
            ])
        });
        rows.collect()
    };
    // Normal and cheap for 14.13, reliable for 49.29, fast and normal for 1.55.
    assert_eq!(
        of("D10-P0000"),
        [
            json!(["D10-V00", null, 36, null]),
            json!(["D10-V01", 2, 36, "13.00"])
        ]
    );
    assert_eq!(of("D10-P0002"), [json!(["D10-V02", null, 14, "52.25"])]);
    assert_eq!(
        of("D10-P0003"),
        [
            json!(["D10-V03", null, 27, "1.74"]),
            json!(["D10-V04", 2, 54, null])
        ]
    );
    assert_eq!(
        sources.iter().filter(|row| row["priority"] == 2).count(),
        1_667
    );
    // Nothing else is different.
    let tables = varied.as_object_mut().context("tables")?;
    tables.remove("vendor_performance");
    let sources = tables["item_source"].as_array_mut().context("sources")?;
    sources.retain(|row| row["priority"] != 2);
    let stored = plain["item_source"].as_array().context("sources")?;
    for (row, stored) in sources.iter_mut().zip(stored) {
        row.as_object_mut().context("row")?.remove("unit_cost");
        row["lead_time_days"] = stored["lead_time_days"].clone();
    }
    assert!(varied == plain);

    // A small catalog has the same sources for its items, and every vendor that they name.
    let all = catalog(&pool, "vendors=varied&sites=2").await?;
    let small = catalog(&pool, "vendors=varied&sites=2&items=300").await?;
    check(&small, 2)?;
    let items = texts(&small, "item", "/number")?;
    let bought = |data: &Value| -> Result<BTreeSet<String>> {
        let rows = data["item_source"].as_array().context("sources")?.iter();
        let rows = rows.filter(|row| {
            row["source_type"] == "buy"
                && row["site_location"] == "D10-SITE"
                && items.contains(row["item"].as_str().unwrap_or_default())
        });
        Ok(rows.map(Value::to_string).collect())
    };
    assert_eq!(bought(&small)?, bought(&all)?);
    let seconds = |site: &str| {
        let rows = small["item_source"].as_array().into_iter().flatten();
        rows.filter(|row| row["priority"] == 2 && row["site_location"] == site)
            .count()
    };
    assert!(seconds("D10-SITE") > 50 && seconds("D10-SITE-2") > 0);
    assert_eq!(
        texts(&small, "vendor_performance", "/vendor")?,
        texts(&small, "vendor", "/number")?
    );
    post(&pool, "/api/import", &small, 200).await?;
    for value in ["other", "", "varied&vendors=varied"] {
        let path = format!("/api/demo/catalog?vendors={value}");
        let error = call(&pool, "GET", &path, None, 422).await?;
        assert!(error.contains("vendors as equal or varied"), "{error}");
    }
    Ok(())
}

/// Starts a simulation and waits until it is completed.
async fn simulate(pool: &PgPool, settings: &Value) -> Result<Value> {
    let started = post(pool, "/api/simulation/run", settings, 202).await?;
    let id = started["run_id"].as_str().context("run")?;
    let path = format!("/api/simulation/{id}");
    let detail = loop {
        let detail: Value = serde_json::from_str(&call(pool, "GET", &path, None, 200).await?)?;
        if detail["status"] != "running" {
            break detail;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    assert_eq!(detail["status"], "completed", "{}", detail["error_message"]);
    Ok(detail)
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_small_sites_with_losses_can_be_planned(pool: PgPool) -> Result<()> {
    let query =
        "items=300&sites=2&max_order_factor=5&operation_yield_pct=95&component_yield_pct=98";
    post(&pool, "/api/import", &catalog(&pool, query).await?, 200).await?;
    for site in ["D10-SITE", "D10-SITE-2"] {
        let demand = json!({"site": site, "prefix": site, "start_date": "2026-07-04", "orders": 10,
                            "items": 5, "min_qty": 1, "max_qty": 5, "sales_days": 60,
                            "forecast_weeks": 0, "seed": 1});
        let demand = post(&pool, "/api/demo/demand", &demand, 200).await?;
        post(&pool, "/api/import", &demand, 200).await?;
    }
    let run = json!({"snapshot_at": "2026-01-05T08:00:00Z", "horizon_days": 400});
    let plan = post(&pool, "/api/mrp/run", &run, 200).await?;
    assert_eq!(plan["status"], "published", "{plan}");
    assert!(
        plan["counts"]["planned_orders"].as_u64() > Some(100),
        "{plan}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_small_catalog_is_planned_scheduled_and_simulated(pool: PgPool) -> Result<()> {
    post(
        &pool,
        "/api/import",
        &catalog(&pool, "items=300").await?,
        200,
    )
    .await?;
    let demand = json!({"site": "D10-SITE", "start_date": "2026-07-04", "orders": 20, "items": 10,
                        "min_qty": 1, "max_qty": 5, "sales_days": 60, "forecast_weeks": 0,
                        "seed": 1});
    let demand = post(&pool, "/api/demo/demand", &demand, 200).await?;
    post(&pool, "/api/import", &demand, 200).await?;
    let run = json!({"snapshot_at": "2026-01-05T08:00:00Z", "horizon_days": 400});
    let plan = post(&pool, "/api/mrp/run", &run, 200).await?;
    assert_eq!(plan["status"], "published", "{plan}");
    assert!(
        plan["counts"]["planned_orders"].as_u64() > Some(100),
        "{plan}"
    );
    let schedule = post(&pool, "/api/scheduling/run", &run, 200).await?;
    assert_eq!(schedule["status"], "published", "{schedule}");

    let mut settings = json!({
        "start_date": "2026-01-05", "warm_up_days": 0, "days": 14, "max_extra_days": 14,
        "start_preset": "steady", "orders_from": "generated",
        "generated_orders": {"orders": 50, "items": 50, "load_percent": 50},
        "policies": [{"name": "base", "plan_capacity": true, "combine_days": 7}]
    });
    simulate(&pool, &settings).await?;
    let (due, on_time): (i32, i32) =
        sqlx::query_as("SELECT lines_due, lines_on_time FROM sim_result")
            .fetch_one(&pool)
            .await?;
    assert_eq!(due, 50);
    assert!(on_time >= 45, "{on_time} of {due} lines are on time");

    // An import with varied vendors adds their values and the second sources.
    let varied = catalog(&pool, "items=300&vendors=varied").await?;
    post(&pool, "/api/import", &varied, 200).await?;
    let policy = |name: &str, choice: &str| {
        json!({"name": name, "plan_capacity": true, "combine_days": 7, "replan_days": 5,
               "schedule_days": 5, "vendor_choice": choice})
    };
    settings["policies"] = json!([policy("a", "stored"), policy("b", "cheapest")]);
    settings["event_variants"] = json!({
        "vendor_performance": [true],
        "vendor_outages": [{"mean_days_between": "20", "days": {"low": "2", "high": "5"}}]
    });
    // Without stock, the first plan orders the parts at once.
    settings["generated_stock"] = json!({"min_stock_percent": 0, "max_stock_percent": 0});
    settings["max_extra_days"] = json!(0);
    simulate(&pool, &settings).await?;
    let orders: Vec<i64> = sqlx::query_scalar(
        "SELECT sum(n) FILTER (WHERE p.on_time_pct = 70) FROM sim_vendor_result r
         JOIN vendor_performance p USING (vendor_id), unnest(orders) n
         WHERE r.sim_run_id = (SELECT id FROM sim_run ORDER BY started_at DESC LIMIT 1)
         GROUP BY policy_number ORDER BY policy_number",
    )
    .fetch_all(&pool)
    .await?;
    assert!(
        orders.len() == 2 && 0 < orders[0] && orders[0] < orders[1],
        "{orders:?}"
    );
    Ok(())
}
