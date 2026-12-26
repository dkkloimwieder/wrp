//! Unit costs, rates, normal lots and the standard cost over HTTP.

mod common;

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const RUN: &str = "/api/cost/standard/run";
const RATE: &str = "/api/setting/work-center-rate";
const DATE: &str = "2026-01-05";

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

async fn put(pool: &PgPool, path: &str, body: Value, status: u16) -> Result<Value> {
    call(pool, "PUT", path, &body, status).await
}

async fn rows(pool: &PgPool, table: &str, query: &str) -> Result<Vec<Value>> {
    let path = format!("/api/catalog/table/{table}?limit=1000{query}");
    let page = call(pool, "GET", &path, &Value::Null, 200).await?;
    Ok(page["rows"].as_array().context("rows")?.clone())
}

fn text<'a>(row: &'a Value, field: &str) -> &'a str {
    row[field].as_str().unwrap_or_default()
}

/// Loads the small demo with a run rate on every operation but without costs.
async fn catalog(pool: &PgPool) -> Result<()> {
    let mut data: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    for op in data["bom_operation"].as_array_mut().context("operations")? {
        op["run_rate"] = json!("60");
    }
    call(pool, "POST", "/api/import", &data, 200).await?;
    Ok(())
}

fn names(error: &Value, field: &str) {
    assert_eq!(error["code"], "invalid_data", "{error}");
    assert!(text(error, "message").contains(field), "{error}");
}

#[sqlx::test(migrations = "../../migrations")]
async fn every_cost_input_can_be_edited_and_the_result_is_a_table(pool: PgPool) -> Result<()> {
    catalog(&pool).await?;
    let error = call(&pool, "POST", RUN, &json!({"date":DATE}), 422).await?;
    assert_eq!(error["code"], "invalid_data");
    let errors = error["errors"].as_array().context("errors")?;
    assert_eq!(error["errors_total"], json!(errors.len()));
    assert_eq!(
        error["message"],
        format!("The estimated cost has {} errors.", errors.len())
    );

    // Repair each error with the ids in the answer.
    for error in errors {
        assert!(!text(error, "message").is_empty());
        match text(error, "code") {
            "missing_unit_cost" => {
                assert!(!text(error, "item").is_empty() && !text(error, "site").is_empty());
                assert!(error["used_by_total"].is_u64(), "{error}");
                let path = format!("/api/catalog/item/{}", text(error, "item_id"));
                let saved = put(&pool, &path, json!({"unit_cost":"2.50"}), 200).await?;
                assert_eq!(saved["unit_cost"], "2.5");
                assert_eq!(saved["number"], error["item"]);
                assert_eq!(saved["name"], error["item_name"]);
            }
            "missing_rate" => {
                let path = format!("/api/catalog/work-center/{}", text(error, "work_center_id"));
                assert!(!text(error, "bom_operation_id").is_empty());
                let stored = rows(&pool, "work_center", "").await?;
                let mut row = stored
                    .into_iter()
                    .find(|r| r["id"] == error["work_center_id"])
                    .context("work center")?;
                row["labor_rate"] = json!("30");
                row["overhead_rate"] = json!("50.0");
                // A complete stored row is valid input.
                let saved = put(&pool, &path, row, 200).await?;
                assert_eq!(saved["labor_rate"], "30");
                assert_eq!(saved["overhead_rate"], "50");
            }
            other => anyhow::bail!("unexpected error {other}"),
        }
    }
    let run = call(&pool, "POST", RUN, &json!({"date":DATE}), 200).await?;
    assert_eq!(run["date"], DATE);
    let costs = rows(&pool, "item_standard_cost", "&sort=-total_cost").await?;
    assert_eq!(run["items"], json!(costs.len()));
    assert!(
        costs
            .iter()
            .all(|r| r["calculated_at"] == run["calculated_at"])
    );
    assert!(costs.iter().all(|r| r["cost_date"] == DATE));
    let totals: Vec<f64> = costs
        .iter()
        .map(|r| text(r, "total_cost").parse())
        .collect::<Result<_, _>>()?;
    assert!(totals.is_sorted_by(|a, b| a >= b), "{totals:?}");
    let sources = rows(&pool, "item_source", "").await?;
    let buy = sources
        .iter()
        .find(|s| s["source_type"] == "buy")
        .context("buy")?;
    let bought: Vec<_> = costs
        .iter()
        .filter(|c| c["item_source_id"] == buy["id"])
        .collect();
    assert_eq!(bought.len(), 1);
    assert_eq!(bought[0]["total_cost"], "2.5");
    assert_eq!(bought[0]["material_cost"], "2.5");
    let filtered = rows(&pool, "item_standard_cost", "&total_cost_to=2.5").await?;
    assert!(filtered.iter().all(|r| text(r, "total_cost") == "2.5"));
    assert!(filtered.len() < costs.len());
    // Joined columns sort and search like in the other tables.
    let made = rows(
        &pool,
        "item_standard_cost",
        "&search=make&search_in=item_source.source_type&sort=item.number,site_location.number",
    )
    .await?;
    assert!(!made.is_empty());
    let types: Vec<_> = made
        .iter()
        .map(|c| sources.iter().find(|s| s["id"] == c["item_source_id"]))
        .map(|s| s.map(|s| text(s, "source_type")))
        .collect();
    assert!(types.iter().all(|t| *t == Some("make")), "{types:?}");
    let whole = call(&pool, "GET", "/api/catalog", &Value::Null, 200).await?;
    assert_eq!(
        whole["item_standard_cost"].as_array().map(Vec::len),
        Some(costs.len())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn standard_cost_requests_are_checked_and_default_to_today(pool: PgPool) -> Result<()> {
    for body in [
        json!({"date":"05.01.2026"}),
        json!({"date":7}),
        json!({"day":DATE}),
    ] {
        call(&pool, "POST", RUN, &body, 400).await?;
    }
    // An empty catalog has nothing to calculate.
    for body in [json!({}), json!({"date":null})] {
        let before = today(&pool).await?;
        let run = call(&pool, "POST", RUN, &body, 200).await?;
        let after = today(&pool).await?;
        assert!([before, after].contains(&text(&run, "date").to_owned()));
        assert_eq!(run["items"], 0);
    }
    Ok(())
}

async fn today(pool: &PgPool) -> Result<String> {
    Ok(
        sqlx::query_scalar("SELECT (now() AT TIME ZONE timezone)::date::text FROM system_setting")
            .fetch_one(pool)
            .await?,
    )
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_long_error_list_is_cut_at_500(pool: PgPool) -> Result<()> {
    let items: Vec<_> = (0..501)
        .map(|n| {
            json!({"number":format!("P{n:03}"),"name":"Part","type":"inventory","status":"active",
                   "uom_type":"COUNT","stock_uom":"EA"})
        })
        .collect();
    let mut data: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    let template = data["item_source"]
        .as_array()
        .and_then(|s| s.iter().find(|s| s["source_type"] == "buy"))
        .context("buy")?
        .clone();
    let unit = data["item"][0].clone();
    for mut item in items {
        for field in ["uom_type", "stock_uom"] {
            item[field] = unit[field].clone();
        }
        let mut source = template.clone();
        source["item"] = item["number"].clone();
        data["item"].as_array_mut().context("items")?.push(item);
        data["item_source"]
            .as_array_mut()
            .context("sources")?
            .push(source);
    }
    call(&pool, "POST", "/api/import", &data, 200).await?;
    let error = call(&pool, "POST", RUN, &json!({"date":DATE}), 422).await?;
    assert_eq!(error["errors"].as_array().map(Vec::len), Some(500));
    let total = error["errors_total"].as_u64().context("total")?;
    assert!(total > 501, "{total}");
    assert_eq!(
        error["message"],
        format!("The estimated cost has {total} errors.")
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rates_of_one_site_or_all_sites_can_be_set_and_cleared(pool: PgPool) -> Result<()> {
    catalog(&pool).await?;
    // The small demo has work centers at one site only.
    sqlx::query(
        "INSERT INTO work_center (site_location_id, number, name, type_id, status_id)
         SELECT l.id, 'DOCK', 'Dock', w.type_id, w.status_id
         FROM location l, (SELECT type_id, status_id FROM work_center LIMIT 1) w
         WHERE l.site AND l.id NOT IN (SELECT site_location_id FROM work_center)",
    )
    .execute(&pool)
    .await?;
    let centers = rows(&pool, "work_center", "").await?;
    let site = centers
        .iter()
        .find(|c| c["number"] != "DOCK")
        .context("center")?["site_location_id"]
        .clone();
    let here = centers
        .iter()
        .filter(|c| c["site_location_id"] == site)
        .count();
    assert!(here < centers.len());

    let all = json!({"site_location_id":null,"labor_rate":"30.50","overhead_rate":"0"});
    let saved = put(&pool, RATE, all, 200).await?;
    assert_eq!(
        saved,
        json!({"site_location_id":null,"labor_rate":"30.5","overhead_rate":"0","work_centers":centers.len()})
    );
    // Null clears a rate.
    let one = json!({"site_location_id":site,"labor_rate":"27","overhead_rate":null});
    let saved = put(&pool, RATE, one, 200).await?;
    assert_eq!(saved["work_centers"], json!(here));
    assert_eq!(saved["overhead_rate"], Value::Null);
    for center in rows(&pool, "work_center", "").await? {
        let expected = if center["site_location_id"] == site {
            (json!("27"), Value::Null)
        } else {
            (json!("30.5"), json!("0"))
        };
        assert_eq!(
            (
                center["labor_rate"].clone(),
                center["overhead_rate"].clone()
            ),
            expected
        );
    }

    let before = rows(&pool, "work_center", "").await?;
    let bin = rows(&pool, "location", "&site=false").await?;
    for unknown in [json!(Uuid::now_v7().to_string()), bin[0]["id"].clone()] {
        let body = json!({"site_location_id":unknown,"labor_rate":"1","overhead_rate":"1"});
        put(&pool, RATE, body, 404).await?;
    }
    for (field, value) in [
        ("labor_rate", json!("-1")),
        ("labor_rate", json!("NaN")),
        ("overhead_rate", json!("1000000000000")),
        ("overhead_rate", json!(50)),
    ] {
        let mut body = json!({"site_location_id":null,"labor_rate":"1","overhead_rate":"1"});
        body[field] = value;
        names(&put(&pool, RATE, body, 422).await?, field);
    }
    // Nobody may overwrite all sites by a forgotten key.
    for missing in ["site_location_id", "labor_rate", "overhead_rate"] {
        let mut body = json!({"site_location_id":null,"labor_rate":"1","overhead_rate":"1"});
        body.as_object_mut().context("body")?.remove(missing);
        put(&pool, RATE, body, 400).await?;
    }
    let bad_id = json!({"site_location_id":"MAIN","labor_rate":"1","overhead_rate":"1"});
    put(&pool, RATE, bad_id, 400).await?;
    assert_eq!(rows(&pool, "work_center", "").await?, before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_item_accepts_only_a_valid_unit_cost(pool: PgPool) -> Result<()> {
    catalog(&pool).await?;
    let item = rows(&pool, "item", "").await?.swap_remove(0);
    let path = format!("/api/catalog/item/{}", text(&item, "id"));
    let mut complete = item.clone();
    complete["unit_cost"] = json!("0");
    let saved = put(&pool, &path, complete.clone(), 200).await?;
    assert_eq!(saved, complete);
    let cleared = put(&pool, &path, json!({"unit_cost":null}), 200).await?;
    assert_eq!(cleared, item);
    for (value, status) in [("-0.01", 422), ("1000000000000", 422), ("NaN", 422)] {
        let error = put(&pool, &path, json!({"unit_cost":value}), status).await?;
        assert_eq!(error["errors"][0]["table"], "item");
        assert_eq!(error["errors"][0]["field"], "unit_cost");
    }
    let mut renamed = item.clone();
    renamed["name"] = json!("Other");
    let error = put(&pool, &path, renamed, 422).await?;
    assert_eq!(error["errors"][0]["field"], "name");
    call(&pool, "DELETE", &path, &Value::Null, 405).await?;
    let other = format!("/api/catalog/item/{}", Uuid::now_v7());
    put(&pool, &other, json!({"unit_cost":"1"}), 404).await?;
    for (field, message) in [
        ("labor_rate", "must be 0 or more and below 1000000000000."),
        (
            "overhead_rate",
            "must be 0 or more and below 1000000000000.",
        ),
    ] {
        let mut center = rows(&pool, "work_center", "").await?.swap_remove(0);
        let path = format!("/api/catalog/work-center/{}", text(&center, "id"));
        center[field] = json!("-1");
        let error = put(&pool, &path, center, 422).await?;
        assert_eq!(error["errors"][0]["field"], field);
        assert_eq!(error["errors"][0]["message"], message);
    }
    Ok(())
}

/// The standard cost does not change a plan, so an old planning error cannot matter.
#[sqlx::test(migrations = "../../migrations")]
async fn a_cost_edit_works_while_the_catalog_has_planning_errors(pool: PgPool) -> Result<()> {
    catalog(&pool).await?;
    sqlx::query("DELETE FROM location_calendar")
        .execute(&pool)
        .await?;
    let item = rows(&pool, "item", "").await?.swap_remove(0);
    let path = format!("/api/catalog/item/{}", text(&item, "id"));
    let saved = put(&pool, &path, json!({"unit_cost":"3"}), 200).await?;
    assert_eq!(saved["unit_cost"], "3");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_a_make_source_accepts_a_standard_lot(pool: PgPool) -> Result<()> {
    // Without run rates, the planning check of a source needs no shifts.
    let demo = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    call(&pool, "POST", "/api/import", &demo, 200).await?;
    for source in rows(&pool, "item_source", "").await? {
        let path = format!("/api/catalog/item-source/{}", text(&source, "id"));
        assert_eq!(source["standard_lot_qty"], Value::Null);
        let mut row = source.clone();
        row["standard_lot_qty"] = json!("12");
        if source["source_type"] == "make" {
            let saved = put(&pool, &path, row.clone(), 200).await?;
            assert_eq!(saved["standard_lot_qty"], "12");
            for value in [json!("0"), json!("-1"), json!("NaN"), json!(5)] {
                row["standard_lot_qty"] = value;
                names(
                    &put(&pool, &path, row.clone(), 422).await?,
                    "standard_lot_qty",
                );
            }
        } else {
            let error = put(&pool, &path, row.clone(), 422).await?;
            names(&error, "standard_lot_qty");
            assert!(text(&error, "message").contains("make"), "{error}");
            // The same rule applies to a new source.
            row.as_object_mut().context("row")?.remove("id");
            row["effective_at"] = json!("2020-01-01T00:00:00Z");
            let error = call(&pool, "POST", "/api/catalog/item-source", &row, 422).await?;
            names(&error, "standard_lot_qty");
        }
        let mut missing = source.clone();
        missing
            .as_object_mut()
            .context("row")?
            .remove("standard_lot_qty");
        names(&put(&pool, &path, missing, 422).await?, "standard_lot_qty");
    }
    Ok(())
}

/// Sets the price and the four values of the reliability in a row.
fn set_vendor(row: &mut Value, values: [Value; 5]) {
    let fields = "unit_cost on_time_pct days_late_low days_late_likely days_late_high";
    for (field, value) in fields.split(' ').zip(values) {
        row[field] = value;
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_a_purchase_source_accepts_the_values_of_a_vendor(pool: PgPool) -> Result<()> {
    let mut demo: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    call(&pool, "POST", "/api/import", &demo, 200).await?;
    let some = || ["9.5", "90", "1", "3", "10"].map(|text| json!(text));
    let none = || [(); 5].map(|()| Value::Null);
    for source in rows(&pool, "item_source", "").await? {
        let path = format!("/api/catalog/item-source/{}", text(&source, "id"));
        let mut row = source.clone();
        set_vendor(&mut row, some());
        if source["source_type"] != "buy" {
            let error = put(&pool, &path, row, 422).await?;
            names(&error, "Only a purchase source");
            continue;
        }
        let saved = put(&pool, &path, row.clone(), 200).await?;
        assert_eq!(saved["unit_cost"], "9.5");
        assert_eq!(saved["days_late_high"], "10");
        for (field, value, message) in [
            ("on_time_pct", Value::Null, "all four values or none"),
            ("days_late_high", Value::Null, "all four values or none"),
            ("on_time_pct", json!("100.5"), "from 0 to 100"),
            ("days_late_low", json!("4"), "must ascend"),
            ("days_late_high", json!("3651"), "from 0 to 3650"),
            ("unit_cost", json!("-1"), "0 or more"),
        ] {
            let mut wrong = row.clone();
            wrong[field] = value;
            names(&put(&pool, &path, wrong, 422).await?, message);
        }
        let mut empty = row.clone();
        set_vendor(&mut empty, none());
        assert_eq!(
            put(&pool, &path, empty, 200).await?["unit_cost"],
            Value::Null
        );
    }
    // An import follows the same rules and keeps the values that it leaves out.
    let sources = demo["item_source"].as_array_mut().context("sources")?;
    let buy = sources.iter().position(|s| s["source_type"] == "buy");
    let buy = buy.context("buy")?;
    set_vendor(&mut sources[buy], some());
    call(
        &pool,
        "POST",
        "/api/import",
        &json!({"item_source":sources}),
        200,
    )
    .await?;
    set_vendor(&mut sources[buy], none());
    let fields = sources[buy].as_object_mut().context("row")?;
    fields.retain(|_, value| !value.is_null());
    let one = json!({"item_source":[sources[buy]]});
    call(&pool, "POST", "/api/import", &one, 200).await?;
    let stored = rows(&pool, "item_source", "").await?;
    let priced = stored.iter().filter(|row| row["unit_cost"] == "9.5");
    assert_eq!(priced.count(), 1);
    let one = one["item_source"][0].clone();
    let mut wrong = one.clone();
    wrong["days_late_low"] = Value::Null;
    let error = call(
        &pool,
        "POST",
        "/api/import",
        &json!({"item_source":[wrong]}),
        422,
    )
    .await?;
    assert_eq!(
        error["errors"][0]["message"],
        "Give all four values or none."
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_reliability_of_a_vendor_is_one_record(pool: PgPool) -> Result<()> {
    let demo = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    call(&pool, "POST", "/api/import", &demo, 200).await?;
    let vendor = rows(&pool, "vendor", "").await?[0].clone();
    let path = format!("/api/catalog/vendor-performance/{}", text(&vendor, "id"));
    let good = json!({"on_time_pct":"70","days_late_low":"3","days_late_likely":"7","days_late_high":"25"});
    let saved = put(&pool, &path, good.clone(), 200).await?;
    assert_eq!(saved["on_time_pct"], "70");
    let table = rows(&pool, "vendor_performance", "&sort=vendor.number").await?;
    assert_eq!(table[0]["vendor_id"], vendor["id"]);
    for (field, value) in [
        ("on_time_pct", json!("101")),
        ("days_late_low", json!("8")),
        ("days_late_high", Value::Null),
    ] {
        let mut wrong = good.clone();
        wrong[field] = value;
        names(&put(&pool, &path, wrong, 422).await?, field);
    }
    let unknown = format!("/api/catalog/vendor-performance/{}", Uuid::nil());
    put(&pool, &unknown, good, 404).await?;
    call(&pool, "DELETE", &path, &Value::Null, 200).await?;
    assert!(rows(&pool, "vendor_performance", "").await?.is_empty());
    let data = json!({"vendor_performance":[{"vendor":vendor["number"],"on_time_pct":"98",
        "days_late_low":"1","days_late_likely":"1","days_late_high":"3"}]});
    let counts = call(&pool, "POST", "/api/import", &data, 200).await?;
    assert_eq!(
        counts["vendor_performance"],
        json!({"inserted":1,"updated":0})
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn import_names_the_standard_lot_of_a_buy_or_transfer_source(pool: PgPool) -> Result<()> {
    let mut data: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    call(&pool, "POST", "/api/import", &data, 200).await?;
    let sources = data["item_source"].as_array_mut().context("sources")?;
    for source in &mut *sources {
        source["standard_lot_qty"] = json!("5");
    }
    let mut expected = Vec::new();
    for (row, source) in sources.iter().enumerate() {
        if source["source_type"] != "make" {
            expected.push(json!({
                "table":"item_source","row":row,"field":"standard_lot_qty",
                "message":"Only a make source can have a normal lot size."
            }));
        }
    }
    let types = sources.iter().map(|s| text(s, "source_type"));
    assert_eq!(
        types.collect::<BTreeSet<_>>(),
        ["buy", "make", "transfer"].into()
    );
    let error = call(&pool, "POST", "/api/import", &data, 422).await?;
    assert_eq!(error["errors"], json!(expected));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn import_accepts_the_inputs_and_refuses_the_result(pool: PgPool) -> Result<()> {
    catalog(&pool).await?;
    let demo: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    let center = &demo["work_center"][0];
    let number = &demo["item"][0]["number"];
    let make = demo["item_source"]
        .as_array()
        .and_then(|s| s.iter().find(|s| s["source_type"] == "make"))
        .context("make")?;
    let mut make = make.clone();
    make["standard_lot_qty"] = json!("40");
    let data = json!({
        "item":[{"number":number,"unit_cost":"1.25"}],
        "work_center":[{"site_location":center["site_location"],"number":center["number"],
                        "labor_rate":"31","overhead_rate":"51"}],
        "item_source":[make]
    });
    let counts = call(&pool, "POST", "/api/import", &data, 200).await?;
    for table in ["item", "work_center", "item_source"] {
        assert_eq!(counts[table], json!({"inserted":0,"updated":1}), "{table}");
    }
    let item = rows(&pool, "item", "").await?;
    let item = item.iter().find(|i| i["number"] == *number);
    assert_eq!(item.context("item")?["unit_cost"], "1.25");
    let refused = json!({"item_standard_cost":[]});
    let error = call(&pool, "POST", "/api/import", &refused, 422).await?;
    assert_eq!(error["errors"][0]["message"], "Unknown table.");
    Ok(())
}
