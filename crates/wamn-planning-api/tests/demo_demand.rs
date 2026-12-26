mod common;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use chrono::{Days, NaiveDate};
use serde_json::{Value, json};
use sqlx::PgPool;

async fn post(pool: &PgPool, path: &str, body: &Value, status: u16) -> Result<String> {
    let response = common::request(
        pool,
        "POST",
        path,
        "application/json",
        &serde_json::to_vec(body)?,
    )
    .await?;
    assert_eq!(
        response.status,
        status,
        "{path} {}",
        response.body.chars().take(800).collect::<String>()
    );
    assert_eq!(response.content_type, "application/json");
    Ok(response.body)
}

async fn import(pool: &PgPool, doc: &Value) -> Result<()> {
    post(pool, "/api/import", doc, 200).await?;
    Ok(())
}

async fn generate(pool: &PgPool, body: &Value) -> Result<Value> {
    Ok(serde_json::from_str(
        &post(pool, "/api/demo/demand", body, 200).await?,
    )?)
}

async fn reject(pool: &PgPool, body: &Value, reason: &str, available: &str) -> Result<()> {
    let error: Value = serde_json::from_str(&post(pool, "/api/demo/demand", body, 422).await?)?;
    assert_eq!(error["code"], "invalid_data");
    let message = error["message"].as_str().context("message")?;
    assert!(
        message.contains(reason) && message.contains(available),
        "{body} gave {message}"
    );
    Ok(())
}

fn demo() -> Result<Value> {
    Ok(serde_json::from_str(include_str!(
        "../../../examples/demo.json"
    ))?)
}

fn rows<'a>(doc: &'a Value, table: &str) -> Result<&'a [Value]> {
    Ok(doc[table].as_array().context("missing table")?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn twenty_orders_cover_four_items_on_working_days(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    for number in ["PUMP-A", "PUMP-B"] {
        for table in ["item", "item_planning_policy", "item_source", "bom_item"] {
            let mut row = data[table][0].clone();
            row[if table == "item" { "number" } else { "item" }] = json!(number);
            data[table].as_array_mut().context("table")?.push(row);
        }
    }
    data["calendar"][0]["workday_mask"] = json!(31);
    data["calendar_exception"] = json!([
        {"calendar":"DEMO-PLANT","exception_date":"2026-01-09","working_day":false},
        {"calendar":"DEMO-PLANT","exception_date":"2026-01-10","working_day":true}
    ]);
    import(&pool, &data).await?;
    wamn_mrp::set_planning_timezone(&pool, "America/New_York").await?;
    let doc = generate(
        &pool,
        &json!({"site":"PLANT","start_date":"2026-01-08","sales_days":4,
        "orders":20,"lines_per_order":2,"items":4,"min_qty":3,"max_qty":7}),
    )
    .await?;
    assert_eq!(rows(&doc, "sales_order")?.len(), 20);
    let lines = rows(&doc, "sales_order_line")?;
    assert_eq!(lines.len(), 40);
    let mut items = BTreeSet::new();
    let mut dates = BTreeSet::new();
    for (i, pair) in lines.chunks_exact(2).enumerate() {
        let number = format!("DEMO-{}", i + 1);
        assert_eq!(doc["sales_order"][i]["number"], number);
        assert_ne!(pair[0]["item"], pair[1]["item"]);
        for (j, line) in pair.iter().enumerate() {
            assert_eq!(line["sales_order"], number);
            assert_eq!(line["number"], format!("{number}-{}", j + 1));
            assert_eq!(line["uom"], "DEMO-EA");
            assert_eq!(line["demand_pool"], "COMMON");
            assert_eq!(line["promised_at"], pair[0]["promised_at"]);
            assert_eq!(line["requested_at"], line["promised_at"]);
            dates.insert(line["promised_at"].as_str().context("date")?);
            items.insert(line["item"].as_str().context("item")?);
            assert!(
                (3..=7).contains(
                    &line["ordered_quantity"]
                        .as_str()
                        .context("qty")?
                        .parse::<u32>()?
                )
            );
        }
    }
    assert_eq!(items, BTreeSet::from(["PUMP", "PUMP-A", "PUMP-B", "ROTOR"]));
    assert_eq!(
        dates,
        BTreeSet::from(["2026-01-08T20:00:00.000000Z", "2026-01-10T20:00:00.000000Z"])
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sales_order")
            .fetch_one(&pool)
            .await?,
        2
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_timezone_uses_the_same_validation_code(pool: PgPool) -> Result<()> {
    let response = common::request(
        &pool,
        "PUT",
        "/api/setting/timezone",
        "application/json",
        br#"{"timezone":"Nowhere"}"#,
    )
    .await?;
    assert_eq!(response.status, 422);
    let error: Value = serde_json::from_str(&response.body)?;
    assert_eq!(error["code"], "invalid_data");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inactive_assembly_still_counts_toward_depth(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    data["item"][1]["status"] = json!("inactive");
    import(&pool, &data).await?;
    let mut body = json!({"site":"PLANT","start_date":"2026-01-05","min_levels":2,"items":1});
    let doc = generate(&pool, &body).await?;
    assert_eq!(doc["sales_order_line"][0]["item"], "PUMP");
    body["min_levels"] = json!(1);
    body["items"] = json!(2);
    reject(&pool, &body, "items", "1").await
}

fn add_rotor(data: &mut Value, number: &str) -> Result<()> {
    for table in ["item", "item_planning_policy", "item_source", "bom_item"] {
        let mut row = data[table][1].clone();
        row[if table == "item" { "number" } else { "item" }] = json!(number);
        data[table].as_array_mut().context("table")?.push(row);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inputs_of_inactive_parents_are_still_components(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    add_rotor(&mut data, "SPARE")?;
    data["item"][0]["status"] = json!("inactive");
    import(&pool, &data).await?;
    check_spare_is_preferred(&pool).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn inputs_of_parents_without_active_sources_are_still_components(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    add_rotor(&mut data, "SPARE")?;
    data["item_source"][0]["active"] = json!(false);
    import(&pool, &data).await?;
    check_spare_is_preferred(&pool).await
}

async fn check_spare_is_preferred(pool: &PgPool) -> Result<()> {
    for seed in 1..=8 {
        let body =
            json!({"site":"PLANT","start_date":"2026-01-05","orders":1,"items":1,"seed":seed});
        let doc = generate(pool, &body).await?;
        assert_eq!(doc["sales_order_line"][0]["item"], "SPARE");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn same_seed_returns_the_same_bytes(pool: PgPool) -> Result<()> {
    import(&pool, &demo()?).await?;
    let mut body = json!({"site":"PLANT","start_date":"2026-01-05","items":1});
    let first = post(&pool, "/api/demo/demand", &body, 200).await?;
    assert_eq!(post(&pool, "/api/demo/demand", &body, 200).await?, first);
    body["seed"] = json!(2);
    assert_ne!(post(&pool, "/api/demo/demand", &body, 200).await?, first);
    let doc: Value = serde_json::from_str(&first)?;
    assert_eq!(rows(&doc, "sales_order_line")?.len(), 50);
    assert!(
        rows(&doc, "sales_order_line")?
            .iter()
            .all(|l| l["item"] == "PUMP")
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn reversing_insertion_order_gives_the_same_bytes(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    add_rotor(&mut data, "SPARE")?;
    add_rotor(&mut data, "ROTOR-B")?;
    data["bom_operation_line"][0]["item"] = json!("ROTOR-B");
    for number in ["SECOND", "THIRD"] {
        let mut customer = data["customer"][0].clone();
        customer["number"] = json!(number);
        data["customer"]
            .as_array_mut()
            .context("customers")?
            .push(customer);
    }
    let body = json!({"site":"PLANT","start_date":"2026-01-05","items":4,"orders":12});
    import(&pool, &data).await?;
    let first = post(&pool, "/api/demo/demand", &body, 200).await?;
    sqlx::query("TRUNCATE item, customer CASCADE")
        .execute(&pool)
        .await?;
    for table in data.as_object_mut().context("tables")?.values_mut() {
        table.as_array_mut().context("rows")?.reverse();
    }
    import(&pool, &data).await?;
    let second = post(&pool, "/api/demo/demand", &body, 200).await?;
    assert!(first == second, "The response changed with insertion order");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn weekly_forecasts_continue_after_the_last_sale(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    data["demand_forecast"] = json!([]);
    import(&pool, &data).await?;
    let doc = generate(
        &pool,
        &json!({"site":"PLANT","start_date":"2026-01-06","sales_days":28,
        "forecast_weeks":8,"items":2,"forecast_percent":75,"orders":7,"min_qty":11,"max_qty":11}),
    )
    .await?;
    let mut sales = BTreeMap::<&str, u64>::new();
    for line in rows(&doc, "sales_order_line")? {
        *sales
            .entry(line["item"].as_str().context("item")?)
            .or_default() += 11;
    }
    assert_eq!(sales.len(), 2);
    let first: NaiveDate = "2026-01-12".parse()?;
    let forecasts = rows(&doc, "demand_forecast")?;
    assert_eq!(forecasts.len(), 16);
    for (&item, qty) in &sales {
        let expected = (qty * 3).div_ceil(16).to_string();
        for week in 0..8 {
            let day = first + Days::new(week * 7);
            assert!(forecasts.iter().any(|f| f["item"] == item
                && f["bucket_date"] == day.to_string()
                && f["quantity"] == expected
                && f["scenario"] == "baseline"));
        }
    }
    import(&pool, &doc).await?;
    let run = wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new("2026-01-05T00:00:00Z".parse()?),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?;
    let last_sale: NaiveDate = sqlx::query_scalar(
        "SELECT max(promised_at AT TIME ZONE 'UTC')::date FROM sales_order_line",
    )
    .fetch_one(&pool)
    .await?;
    // With these sales both items have demand left on every later Monday.
    let weeks: Vec<_> = (0..8)
        .map(|week| first + Days::new(week * 7))
        .filter(|day| *day > last_sale)
        .collect();
    assert!(weeks.len() >= 4);
    for item in sales.keys() {
        let dates: Vec<NaiveDate> = sqlx::query_scalar(
            "SELECT r.need_date FROM mrp_requirement r JOIN item i ON i.id=r.item_id
             WHERE r.mrp_run_id=$1 AND r.demand_forecast_id IS NOT NULL AND r.required_qty>0
               AND r.need_date > $2 AND i.number=$3 ORDER BY r.need_date",
        )
        .bind(run.run_id)
        .bind(last_sale)
        .bind(item)
        .fetch_all(&pool)
        .await?;
        assert_eq!(dates, weeks, "Forecast weeks for {item}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn zero_weeks_leaves_existing_forecasts_alone(pool: PgPool) -> Result<()> {
    import(&pool, &demo()?).await?;
    let doc = generate(
        &pool,
        &json!({"site":"PLANT","start_date":"2026-01-05","items":1,"forecast_weeks":0}),
    )
    .await?;
    assert!(doc.get("demand_forecast").is_none_or(|v| v == &json!([])));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn regeneration_closes_only_numbers_the_generator_writes(pool: PgPool) -> Result<()> {
    import(&pool, &demo()?).await?;
    let body =
        json!({"site":"PLANT","start_date":"2026-01-05","orders":1,"items":1,"forecast_weeks":0});
    let mut data = generate(&pool, &body).await?;
    for number in ["DEMO-0", "DEMO-001", "OTHER-1"] {
        let mut order = data["sales_order"][0].clone();
        order["number"] = json!(number);
        data["sales_order"]
            .as_array_mut()
            .context("orders")?
            .push(order);
    }
    for (parent, line, number) in [
        ("DEMO-0", 1, "DEMO-0-1"),
        ("DEMO-001", 1, "DEMO-001-1"),
        ("DEMO-1", 2, "DEMO-1-0"),
        ("DEMO-1", 3, "DEMO-1-003"),
        ("OTHER-1", 1, "DEMO-9-1"),
        ("DEMO-1", 4, "DEMO-1-5"),
    ] {
        let mut row = data["sales_order_line"][0].clone();
        row["sales_order"] = json!(parent);
        row["line_number"] = json!(line);
        row["number"] = json!(number);
        data["sales_order_line"]
            .as_array_mut()
            .context("lines")?
            .push(row);
    }
    import(&pool, &data).await?;
    let doc = generate(&pool, &body).await?;
    for table in ["sales_order_line", "sales_order"] {
        let rows = rows(&doc, table)?;
        assert_eq!(rows.len(), 1, "{rows:?}");
    }
    Ok(())
}

async fn unrelated_rows(pool: &PgPool) -> Result<Value> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'order', to_jsonb(o),
            'lines', (SELECT jsonb_agg(l ORDER BY l.id) FROM sales_order_line l WHERE l.sales_order_id=o.id),
            'forecast', to_jsonb(f))
         FROM sales_order o CROSS JOIN demand_forecast f
         WHERE o.number='OTHER-1' AND f.scenario='high'",
    ).fetch_one(pool).await?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn importing_fewer_orders_closes_only_the_old_demo_rows(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    data["demand_forecast"][0]["scenario"] = json!("high");
    import(&pool, &data).await?;
    let other = json!({"site":"PLANT","start_date":"2026-01-05","orders":1,"items":2,
        "lines_per_order":2,"forecast_weeks":0,"prefix":"OTHER"});
    import(&pool, &generate(&pool, &other).await?).await?;
    let before = unrelated_rows(&pool).await?;
    assert_eq!(rows(&before, "lines")?.len(), 2);
    let large = json!({"site":"PLANT","start_date":"2026-01-05","orders":20,"items":2,"lines_per_order":2,"forecast_weeks":3});
    let small =
        json!({"site":"PLANT","start_date":"2026-01-05","orders":10,"items":1,"forecast_weeks":1});
    import(&pool, &generate(&pool, &large).await?).await?;
    import(&pool, &generate(&pool, &small).await?).await?;
    assert_eq!(unrelated_rows(&pool).await?, before);
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT
        count(*) FILTER (WHERE s.open AND o.number ~ '^DEMO-[0-9]+$'),
        count(*) FILTER (WHERE s.code='closed'),
        count(*) FILTER (WHERE s.open AND o.number IN ('DEMO-SO1','DEMO-SO2'))
        FROM sales_order o JOIN sales_order_status s ON s.id=o.status_id",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(counts, (10, 10, 2));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT
        count(*) FILTER (WHERE s.open AND l.number ~ '^DEMO-[0-9]+-1$'),
        count(*) FILTER (WHERE s.code='closed'),
        count(*) FILTER (WHERE s.open AND l.number IN ('DEMO-SO1-1','DEMO-SO2-1'))
        FROM sales_order_line l JOIN sales_order_line_status s ON s.id=l.status_id",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(counts, (10, 30, 2));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT
        count(*) FILTER (WHERE scenario='baseline' AND quantity>0),
        count(*) FILTER (WHERE scenario='baseline' AND quantity=0),
        count(*) FILTER (WHERE scenario='high' AND quantity=3)
        FROM demand_forecast",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(counts, (1, 5, 1));
    let mut literal = small.clone();
    literal["prefix"] = json!("D%_O");
    let doc = generate(&pool, &literal).await?;
    assert_eq!(rows(&doc, "sales_order")?.len(), 10);
    assert_eq!(rows(&doc, "sales_order_line")?.len(), 10);
    import(&pool, &generate(&pool, &large).await?).await?;
    let reopened: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sales_order_line l
        JOIN sales_order o ON o.id=l.sales_order_id
        JOIN sales_order_status s ON s.id=o.status_id
        JOIN sales_order_line_status t ON t.id=l.status_id
        WHERE s.open AND t.open AND o.number ~ '^DEMO-[0-9]+$'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(reopened, 40);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_requests_report_the_reason_and_available_count(pool: PgPool) -> Result<()> {
    import(&pool, &demo()?).await?;
    let base = json!({"site":"PLANT","start_date":"2026-01-05","items":2});
    for (changes, reason, n) in [
        (json!({"items":3}), "items", "2"),
        (json!({"orders":1}), "lines", "1"),
        (json!({"lines_per_order":3}), "lines_per_order", "2"),
        (json!({"min_qty":9,"max_qty":8}), "min_qty", "8"),
        (json!({"forecast_weeks":-1}), "forecast_weeks", "0"),
        (json!({"site":"MISSING"}), "site", "0"),
        (json!({"orders":u64::MAX}), "orders", "64"),
        (
            json!({"max_qty":1000000000000u64}),
            "max_qty",
            "999999999999",
        ),
        (json!({"forecast_weeks":u64::MAX}), "forecast_weeks", "0"),
    ] {
        let mut body = base.clone();
        for (key, value) in changes.as_object().context("parameters")? {
            body[key] = value.clone();
        }
        reject(&pool, &body, reason, n).await?;
    }
    for field in [
        "sales_days",
        "orders",
        "lines_per_order",
        "items",
        "min_levels",
        "min_qty",
        "max_qty",
    ] {
        let mut body = base.clone();
        body[field] = json!(0);
        reject(&pool, &body, field, "1").await?;
    }
    post(
        &pool,
        "/api/demo/demand",
        &json!({"site":"PLANT","extra":2}),
        400,
    )
    .await?;
    sqlx::query(
        "INSERT INTO calendar_exception (calendar_id,exception_date,working_day)
         SELECT id,'2026-01-05',false FROM calendar WHERE code='DEMO-PLANT'",
    )
    .execute(&pool)
    .await?;
    reject(
        &pool,
        &json!({"site":"PLANT","start_date":"2026-01-05","sales_days":1,"items":1}),
        "working days",
        "0",
    )
    .await?;
    sqlx::query(
        "UPDATE customer SET status_id=(SELECT id FROM customer_status WHERE code='inactive')",
    )
    .execute(&pool)
    .await?;
    reject(&pool, &base, "customers", "0").await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn exactly_twenty_catalog_items_have_twenty_levels(pool: PgPool) -> Result<()> {
    let catalog = common::request(&pool, "GET", "/api/demo/catalog", "", b"").await?;
    assert_eq!(catalog.status, 200);
    import(&pool, &serde_json::from_str(&catalog.body)?).await?;
    let mut body = json!({"site":"D10-SITE","start_date":"2026-01-05","min_levels":20,"items":20});
    let doc = generate(&pool, &body).await?;
    let items: BTreeSet<_> = rows(&doc, "sales_order_line")?
        .iter()
        .filter_map(|l| l["item"].as_str())
        .collect();
    assert_eq!(items.len(), 20);
    assert!(items.iter().all(|s| s.starts_with("D10-F20-")));
    body["items"] = json!(21);
    reject(&pool, &body, "items", "20").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn demand_must_fit_in_one_import(pool: PgPool) -> Result<()> {
    import(&pool, &demo()?).await?;
    let body = json!({"site":"PLANT","items":1,"orders":32,"prefix":"D".repeat(750_000)});
    reject(&pool, &body, "import", "64").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_item_shortage_names_the_requested_bom_depth(pool: PgPool) -> Result<()> {
    import(&pool, &demo()?).await?;
    for (levels, expected) in [
        (1, "Only 2 items qualify at this site."),
        (
            20,
            "Only 0 items with at least 20 BOM levels qualify at this site (min_levels).",
        ),
    ] {
        let body = json!({"site":"PLANT","start_date":"2026-01-05","items":3,"min_levels":levels});
        let error: Value =
            serde_json::from_str(&post(&pool, "/api/demo/demand", &body, 422).await?)?;
        assert_eq!(error["message"], expected);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn omitted_and_zero_delays_keep_the_original_response(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    data["demand_forecast"] = json!([]);
    import(&pool, &data).await?;
    let mut body = json!({"site":"PLANT","start_date":"2026-01-05","items":2,
        "orders":1,"lines_per_order":2,"forecast_weeks":1,"seed":42});
    let original = concat!(
        r#"{"sales_order":[{"customer":"DEMO-C","number":"DEMO-1","site_location":"PLANT","status":"open","subsidiary":"DEMO","type":"standard"}],"#,
        r#""sales_order_line":[{"demand_pool":"COMMON","item":"ROTOR","line_number":1,"number":"DEMO-1-1","ordered_quantity":"175","promised_at":"2026-02-05T15:00:00.000000Z","requested_at":"2026-02-05T15:00:00.000000Z","sales_order":"DEMO-1","status":"open","uom":"DEMO-EA"},"#,
        r#"{"demand_pool":"COMMON","item":"PUMP","line_number":2,"number":"DEMO-1-2","ordered_quantity":"199","promised_at":"2026-02-05T15:00:00.000000Z","requested_at":"2026-02-05T15:00:00.000000Z","sales_order":"DEMO-1","status":"open","uom":"DEMO-EA"}],"#,
        r#""demand_forecast":[{"bucket_date":"2026-01-05","demand_pool":"COMMON","item":"PUMP","quantity":"24","scenario":"baseline","site_location":"PLANT","uom":"DEMO-EA"},"#,
        r#"{"bucket_date":"2026-01-05","demand_pool":"COMMON","item":"ROTOR","quantity":"21","scenario":"baseline","site_location":"PLANT","uom":"DEMO-EA"}]}"#,
    );
    assert_eq!(post(&pool, "/api/demo/demand", &body, 200).await?, original);
    body["min_days"] = json!(0);
    body["days_per_level"] = json!(0);
    assert_eq!(post(&pool, "/api/demo/demand", &body, 200).await?, original);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_line_starts_after_its_own_bom_levels(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    data["calendar"][0]["workday_mask"] = json!(31);
    data["calendar_exception"] = json!([
        {"calendar":"DEMO-PLANT","exception_date":"2026-01-18","working_day":true}
    ]);
    import(&pool, &data).await?;
    let doc = generate(
        &pool,
        &json!({"site":"PLANT","start_date":"2026-01-04",
        "min_days":2,"days_per_level":6,"sales_days":1,
        "items":2,"orders":1,"lines_per_order":2,"forecast_weeks":0}),
    )
    .await?;
    let lines = rows(&doc, "sales_order_line")?;
    assert_eq!(lines.len(), 2);
    for (item, day) in [("ROTOR", "2026-01-12"), ("PUMP", "2026-01-18")] {
        let line = lines.iter().find(|l| l["item"] == item).context("item")?;
        assert_eq!(line["requested_at"], format!("{day}T15:00:00.000000Z"));
        assert_eq!(line["promised_at"], line["requested_at"]);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn delays_change_only_dates_and_keep_sales_on_working_days(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    add_rotor(&mut data, "SPARE")?;
    let second = data["customer"][0].clone();
    data["customer"]
        .as_array_mut()
        .context("customers")?
        .push(second);
    data["customer"][1]["number"] = json!("SECOND");
    data["calendar"][0]["workday_mask"] = json!(31);
    data["calendar_exception"] = json!([
        {"calendar":"DEMO-PLANT","exception_date":"2026-01-13","working_day":false},
        {"calendar":"DEMO-PLANT","exception_date":"2026-01-17","working_day":true}
    ]);
    data["demand_forecast"] = json!([]);
    import(&pool, &data).await?;
    wamn_mrp::set_planning_timezone(&pool, "America/New_York").await?;
    let mut body = json!({"site":"PLANT","start_date":"2026-01-05","items":3,
        "orders":40,"lines_per_order":2,"sales_days":5,"forecast_weeks":2,"seed":1});
    let original = generate(&pool, &body).await?;
    body["min_days"] = json!(1);
    body["days_per_level"] = json!(4);
    let mut shifted = generate(&pool, &body).await?;
    let mut observed = BTreeMap::<String, BTreeSet<String>>::new();
    for (i, line) in shifted["sales_order_line"]
        .as_array_mut()
        .context("lines")?
        .iter_mut()
        .enumerate()
    {
        observed
            .entry(line["item"].as_str().context("item")?.to_owned())
            .or_default()
            .insert(line["promised_at"].as_str().context("date")?.to_owned());
        assert_eq!(line["requested_at"], line["promised_at"]);
        for field in ["promised_at", "requested_at"] {
            line[field] = original["sales_order_line"][i][field].clone();
        }
    }
    for (item, days) in [
        ("PUMP", &[14, 15, 16, 17][..]),
        ("ROTOR", &[12, 14]),
        ("SPARE", &[12, 14]),
    ] {
        let expected = days
            .iter()
            .map(|day| format!("2026-01-{day}T20:00:00.000000Z"))
            .collect::<BTreeSet<_>>();
        assert_eq!(observed.get(item), Some(&expected), "{item}");
    }
    for (i, row) in shifted["demand_forecast"]
        .as_array_mut()
        .context("weeks")?
        .iter_mut()
        .enumerate()
    {
        row["bucket_date"] = original["demand_forecast"][i]["bucket_date"].clone();
    }
    assert_eq!(shifted, original);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn forecasts_start_on_each_items_next_monday_and_clear_old_weeks(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    data["demand_forecast"] = json!([]);
    import(&pool, &data).await?;
    let mut body = json!({"site":"PLANT","start_date":"2026-01-05","items":2,
        "orders":2,"forecast_weeks":2});
    import(&pool, &generate(&pool, &body).await?).await?;
    body["min_days"] = json!(1);
    body["days_per_level"] = json!(6);
    let doc = generate(&pool, &body).await?;
    let mut active = Vec::new();
    let mut cleared = Vec::new();
    for row in rows(&doc, "demand_forecast")? {
        let key = (
            row["item"].as_str().context("item")?,
            row["bucket_date"].as_str().context("date")?,
        );
        if row["quantity"] == "0" {
            cleared.push(key);
        } else {
            active.push(key);
        }
    }
    assert_eq!(
        active,
        [
            ("PUMP", "2026-01-19"),
            ("PUMP", "2026-01-26"),
            ("ROTOR", "2026-01-12"),
            ("ROTOR", "2026-01-19")
        ]
    );
    assert_eq!(
        cleared,
        [
            ("PUMP", "2026-01-05"),
            ("PUMP", "2026-01-12"),
            ("ROTOR", "2026-01-05")
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn delays_must_be_nonnegative_whole_numbers(pool: PgPool) -> Result<()> {
    for field in ["min_days", "days_per_level"] {
        for value in [json!(-1), json!(1.5), json!("two")] {
            reject(
                &pool,
                &json!({"site":"PLANT",field:value}),
                field,
                "whole number",
            )
            .await?;
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_unused_date_past_year_9999_in_utc_does_not_block_sales(pool: PgPool) -> Result<()> {
    import(&pool, &demo()?).await?;
    wamn_mrp::set_planning_timezone(&pool, "Pacific/Honolulu").await?;
    let doc = generate(
        &pool,
        &json!({"site":"PLANT","start_date":"9999-11-02","sales_days":60,
        "items":2,"orders":1,"lines_per_order":2,"forecast_weeks":0,"seed":42}),
    )
    .await?;
    let lines = rows(&doc, "sales_order_line")?;
    assert_eq!(lines.len(), 2);
    for line in lines {
        assert_eq!(line["requested_at"], "9999-12-04T01:00:00.000000Z");
        assert_eq!(line["promised_at"], line["requested_at"]);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn delayed_dates_must_fit_in_year_9999(pool: PgPool) -> Result<()> {
    import(&pool, &demo()?).await?;
    let base = json!({"site":"PLANT","start_date":"9999-12-29","items":2,
        "sales_days":1,"forecast_weeks":0});
    for (field, value) in [
        ("min_days", 3),
        ("days_per_level", 2),
        ("days_per_level", u64::MAX),
        ("sales_days", 2),
        ("forecast_weeks", 1),
    ] {
        let mut body = base.clone();
        body["days_per_level"] = json!(1);
        body[field] = json!(value);
        reject(&pool, &body, field, "9999").await?;
    }
    let mut last_day = base;
    last_day["days_per_level"] = json!(1);
    generate(&pool, &last_day).await?;
    // At 15:00 in Honolulu the UTC date is already January 1.
    wamn_mrp::set_planning_timezone(&pool, "Pacific/Honolulu").await?;
    reject(&pool, &last_day, "sales_days", "9999").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_single_item_without_working_days_rejects_the_request(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    data["calendar"][0]["workday_mask"] = json!(31);
    import(&pool, &data).await?;
    reject(
        &pool,
        &json!({"site":"PLANT","start_date":"2026-01-05","items":2,
        "sales_days":1,"days_per_level":3}),
        "sales_days",
        "0 working days",
    )
    .await
}

fn copy_row(data: &mut Value, table: &str, from: usize, changes: &Value) -> Result<()> {
    let rows = data[table].as_array_mut().context("table")?;
    let mut row = rows.get(from).context("row")?.clone();
    for (key, value) in changes.as_object().context("changes")? {
        row[key] = value.clone();
    }
    rows.push(row);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn transferred_items_use_the_bom_levels_of_their_origin(pool: PgPool) -> Result<()> {
    let mut data = demo()?;
    // The origin buys SHAFT, so it has no BOM level at either site.
    copy_row(&mut data, "item_source", 4, &json!({"item":"SHAFT"}))?;
    copy_row(
        &mut data,
        "item_planning_policy",
        4,
        &json!({"item":"SHAFT"}),
    )?;
    import(&pool, &data).await?;
    let mut body = json!({"site":"DC","start_date":"2026-01-05","min_levels":2,"items":1,
        "orders":1,"sales_days":1,"min_days":1,"days_per_level":7,"forecast_weeks":1});
    let doc = generate(&pool, &body).await?;
    assert_eq!(doc["sales_order"][0]["site_location"], "DC");
    let line = &doc["sales_order_line"][0];
    assert_eq!(line["item"], "PUMP");
    // One day plus two levels of seven days.
    assert_eq!(line["promised_at"], "2026-01-20T15:00:00.000000Z");
    assert_eq!(doc["demand_forecast"][0]["site_location"], "DC");
    import(&pool, &doc).await?;
    body["min_levels"] = json!(3);
    reject(&pool, &body, "min_levels", "0").await?;
    body["min_levels"] = json!(1);
    body["items"] = json!(2);
    body["orders"] = json!(2);
    reject(&pool, &body, "items", "1").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_transferred_component_keeps_its_level_in_the_parent(pool: PgPool) -> Result<()> {
    // Move the ROTOR to DC and send it back to the plant.
    let mut data = demo()?;
    data["item_source"][1] = json!({"item":"ROTOR","site_location":"PLANT",
        "source_type":"transfer","src_site_location":"DC","lead_time_days":2});
    data["item_source"].as_array_mut().context("sources")?.push(
        json!({"item":"ROTOR","site_location":"DC","source_type":"make","bom":"BOM-ROTOR",
            "lead_time_days":2}),
    );
    copy_row(
        &mut data,
        "item_planning_policy",
        1,
        &json!({"site_location":"DC"}),
    )?;
    for table in ["bom_site", "bom_revision"] {
        let row = data[table]
            .as_array_mut()
            .context("table")?
            .iter_mut()
            .find(|r| r["bom"] == "BOM-ROTOR")
            .context("ROTOR")?;
        row["site_location"] = json!("DC");
    }
    import(&pool, &data).await?;
    let mut body = json!({"site":"PLANT","start_date":"2026-01-05","min_levels":2,"items":1,
        "forecast_weeks":0});
    let doc = generate(&pool, &body).await?;
    assert_eq!(doc["sales_order_line"][0]["item"], "PUMP");
    body["items"] = json!(2);
    reject(&pool, &body, "min_levels", "1").await?;
    // PUMP and ROTOR both reach DC, one by transfer and one from its own BOM.
    for site in ["PLANT", "DC"] {
        let body = json!({"site":site,"start_date":"2026-01-05","items":2,"forecast_weeks":0});
        generate(&pool, &body).await?;
    }
    sqlx::query("UPDATE item_source SET active=false WHERE source_type='transfer'")
        .execute(&pool)
        .await?;
    body["site"] = json!("DC");
    body["min_levels"] = json!(1);
    reject(&pool, &body, "items", "1").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_unusable_make_source_still_hides_the_transfer(pool: PgPool) -> Result<()> {
    // DC receives PUMP by transfer and also has a make source without a revision.
    let mut data = demo()?;
    data["item_source"].as_array_mut().context("sources")?.push(
        json!({"item":"PUMP","site_location":"DC","source_type":"make","bom":"BOM-PUMP",
            "lead_time_days":2}),
    );
    import(&pool, &data).await?;
    let body = json!({"site":"DC","start_date":"2026-01-05","items":1,"forecast_weeks":0});
    reject(&pool, &body, "items", "Only 0").await?;

    // Two matching revisions are as unusable as none.
    let revisions = json!({
        "bom_site":[{"bom":"BOM-PUMP","site_location":"DC"}],
        "bom_revision":[
            {"bom":"BOM-PUMP","site_location":"DC","revision":"A","number":"DC-A","status":"active"},
            {"bom":"BOM-PUMP","site_location":"DC","revision":"B","number":"DC-B","status":"active"}]
    });
    import(&pool, &revisions).await?;
    reject(&pool, &body, "items", "Only 0").await?;

    // A make source that is not in effect leaves the transfer in use.
    sqlx::query(
        "UPDATE item_source SET effective_at='2027-01-01'
         WHERE source_type='make' AND site_location_id=(SELECT id FROM location WHERE site AND number='DC')",
    )
    .execute(&pool)
    .await?;
    let doc = generate(&pool, &body).await?;
    assert_eq!(doc["sales_order_line"][0]["item"], "PUMP");
    Ok(())
}

/// The digests come from the answers before the generator moved to the simulation.
#[sqlx::test(migrations = "../../migrations")]
async fn the_demo_catalog_keeps_its_demand(pool: PgPool) -> Result<()> {
    let catalog = common::request(&pool, "GET", "/api/demo/catalog?sites=2", "", b"").await?;
    assert_eq!(catalog.status, 200);
    import(&pool, &serde_json::from_str(&catalog.body)?).await?;
    let mut found = Vec::new();
    for body in [
        json!({"site":"D10-SITE","start_date":"2026-01-05"}),
        json!({"site":"D10-SITE","start_date":"2026-01-05","min_days":30,"days_per_level":2,
            "sales_days":90,"orders":700,"lines_per_order":3,"items":400,"min_levels":2,
            "min_qty":1,"max_qty":10,"forecast_percent":90,"seed":7,"prefix":"SIM"}),
        json!({"site":"D10-SITE-2","start_date":"2026-01-05","sales_days":120,"orders":250,
            "items":50,"min_qty":1,"max_qty":10,"forecast_weeks":0,"seed":3}),
    ] {
        let answer = post(&pool, "/api/demo/demand", &body, 200).await?;
        let digest: String = sqlx::query_scalar("SELECT encode(sha256($1),'hex')")
            .bind(answer.as_bytes())
            .fetch_one(&pool)
            .await?;
        found.push((answer.len(), digest));
    }
    let expected = [
        (
            28_026,
            "69d9cf7a774d065f8bc2453cd48fb6479491bf01c837cfb23e46fbe4a8ed4178",
        ),
        (
            1_335_014,
            "cf2f30107e896a4f70b2e8e198f5ed0e2f48e5ee5bfdbcd9a4304f59ef0a35bf",
        ),
        (
            94_667,
            "065b2dd852b96a23bb2b0442ad7fd0acee1076115b38a67788b1361fa24c2882",
        ),
    ];
    let expected = expected.map(|(length, digest)| (length, digest.to_owned()));
    assert_eq!(found, expected);
    Ok(())
}

// MRP cannot read such a number, but only an order of this item needs it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_conversion_rate_with_many_digits_does_not_stop_the_answer(pool: PgPool) -> Result<()> {
    let mut base = demo()?;
    // An item with whole units needs a whole sales unit for another reason.
    base["unit_of_measure_type"][0]["whole_units"] = json!(false);
    let body = json!({"site":"PLANT","start_date":"2026-01-05","sales_days":30,"orders":2,
        "items":1,"min_qty":1,"max_qty":2,"forecast_weeks":0,"seed":1});
    import(&pool, &base).await?;
    let expected = generate(&pool, &body).await?;
    for rate in [
        "0.3333333333333333333333333333333333333333",
        "100000000000000000000000000000000",
    ] {
        let mut data = base.clone();
        let mut unit = data["unit_of_measure"][0].clone();
        unit["code"] = json!("DEMO-LONG");
        unit["name"] = json!("Long");
        unit["base"] = json!(false);
        unit["conversion_rate"] = json!(rate);
        let units = data["unit_of_measure"].as_array_mut().context("units")?;
        units.push(unit);
        let items = data["item"].as_array_mut().context("items")?;
        let rotor = items.iter_mut().find(|row| row["number"] == "ROTOR");
        rotor.context("ROTOR")?["sales_uom"] = json!("DEMO-LONG");
        import(&pool, &data).await?;
        assert_eq!(generate(&pool, &body).await?, expected, "{rate}");
        // The endpoint can still sell the item itself.
        let mut both = body.clone();
        both["items"] = json!(2);
        let doc = generate(&pool, &both).await?;
        let lines = rows(&doc, "sales_order_line")?;
        assert!(lines.iter().any(|line| line["uom"] == "DEMO-LONG"));
        // A simulation needs the quantity in base units.
        let mut db = pool.acquire().await?;
        let start = "2026-01-05".parse()?;
        let site = Some("PLANT");
        let read = wamn_sim::generate::catalog::read(&mut db, site, start, (start, 7)).await?;
        let sold = read.sites[0].items.iter().map(|item| item.number.as_str());
        assert_eq!(sold.collect::<Vec<_>>(), ["PUMP"]);
    }
    Ok(())
}
