//! Data sets: upload, wrong rows, delete, and simulations that use them.

#[path = "simulation/client.rs"]
#[expect(dead_code, reason = "these tests stop no run")]
mod client;
mod common;
#[path = "../../wamn-sim/tests/common/factory.rs"]
mod factory;

use anyhow::Context;
use serde_json::{Value, json};
use sqlx::PgPool;

use client::{RUN, call, get, wait_for_end};
use factory::{DISPLAY, Factory, TestResult};

const SET: &str = "/api/simulation/data-set";
const CHECK: &str = "/api/simulation/check";
const IMPORT: &str = "/api/import";

fn settings() -> Value {
    json!({
        "start_date": "2026-01-05", "warm_up_days": 3, "days": 25, "max_extra_days": 0,
        "policies": [{"name": "base", "display_horizon_days": DISPLAY}]
    })
}

fn with_set(id: &Value) -> Value {
    let mut settings = settings();
    settings["orders_from"] = json!("data_set");
    settings["orders_data_set"] = json!({"id": id});
    settings
}

/// Returns the orders and the stock of the database as a user would write them.
async fn document(pool: &PgPool) -> TestResult<Value> {
    let text: String = sqlx::query_scalar(
        "SELECT json_build_object(
            'sales_order', (SELECT json_agg(json_build_object('number', h.number,
                    'customer', c.number, 'site_location', l.number) ORDER BY h.id)
                FROM sales_order h JOIN customer c ON c.id = h.customer_id
                JOIN location l ON l.id = h.site_location_id),
            'sales_order_line', (SELECT json_agg(json_build_object('sales_order', h.number,
                    'line_number', l.line_number, 'item', i.number,
                    'ordered_quantity', l.ordered_quantity, 'fulfilled_quantity', l.fulfilled_quantity,
                    'promised_at', to_char(l.promised_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')) ORDER BY l.id)
                FROM sales_order_line l JOIN sales_order h ON h.id = l.sales_order_id
                JOIN item i ON i.id = l.item_id),
            'sales_order_line_release', (SELECT json_agg(json_build_object('sales_order_line', l.number,
                    'release_number', r.release_number, 'quantity', r.quantity,
                    'scheduled_at', r.scheduled_at) ORDER BY r.id)
                FROM sales_order_line_release r JOIN sales_order_line l ON l.id = r.sales_order_line_id),
            'purchase_order', (SELECT json_agg(json_build_object('number', h.number,
                    'vendor', v.number, 'site_location', l.number) ORDER BY h.id)
                FROM purchase_order h JOIN vendor v ON v.id = h.vendor_id
                JOIN location l ON l.id = h.site_location_id),
            'purchase_order_line', (SELECT json_agg(json_build_object('purchase_order', h.number,
                    'line_number', l.line_number, 'item', i.number,
                    'ordered_quantity', l.ordered_quantity, 'received_quantity', l.received_quantity,
                    'promised_at', to_char(l.promised_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')) ORDER BY l.id)
                FROM purchase_order_line l JOIN purchase_order h ON h.id = l.purchase_order_id
                JOIN item i ON i.id = l.item_id),
            'inventory', (SELECT json_agg(json_build_object('item', i.number, 'quantity', v.quantity,
                    'location', json_build_object('site_location', s.number, 'number', p.number))
                    ORDER BY v.id)
                FROM inventory v JOIN item i ON i.id = v.item_id JOIN location p ON p.id = v.location_id
                JOIN location s ON s.id = p.site_location_id)
         )::text",
    )
    .fetch_one(pool)
    .await?;
    Ok(serde_json::from_str(&text)?)
}

/// Runs a simulation and returns its ID and its detail.
async fn run(pool: &PgPool, settings: &Value) -> TestResult<Value> {
    let started = call(pool, "POST", RUN, settings, 202).await?;
    let id = started["run_id"].as_str().context("run_id")?;
    wait_for_end(pool, id.parse()?).await?;
    let detail = get(pool, &format!("/api/simulation/{id}")).await?;
    assert_eq!(detail["status"], "completed", "{}", detail["error_message"]);
    Ok(detail)
}

/// Returns the result rows of a run. The IDs of its orders are not in them.
async fn results(pool: &PgPool, run: &Value) -> TestResult<Vec<String>> {
    let mut rows = Vec::new();
    for (table, left_out) in [
        ("sim_result", "'{}'"),
        ("sim_item_cost", "'{}'"),
        ("sim_daily", "'{}'"),
        ("sim_line_result", "'{sales_order_line_id,sales_order_id}'"),
    ] {
        let sql = format!(
            "SELECT '{table} ' || (to_jsonb(t) - 'sim_run_id' - {left_out}::text[])::text AS row
             FROM {table} t WHERE sim_run_id = $1::text::uuid ORDER BY 1"
        );
        let found: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(run["id"].as_str())
            .fetch_all(pool)
            .await?;
        assert!(!found.is_empty(), "{table}");
        rows.extend(found);
    }
    Ok(rows)
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_set_gives_the_results_of_the_same_live_rows(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // This purchase is late.
    let late = f.west.purchase_order("late").await?;
    f.west.purchase_line(late, 1, f.bolt, 30, 5, -2).await?;
    let set = json!({"name": "January", "rows": document(&pool).await?});
    let set = call(&pool, "POST", SET, &set, 201).await?;
    let live = run(&pool, &settings()).await?;
    let expected = results(&pool, &live).await?;

    // Now the database has other orders and another stock, and also a work order.
    sqlx::raw_sql(
        "UPDATE sales_order_line SET ordered_quantity = ordered_quantity + 5;
         UPDATE inventory SET quantity = quantity + 50;",
    )
    .execute(&pool)
    .await?;
    f.west.work_order("job", f.pump, 3, 0, 0, 4).await?;
    let by_set = with_set(&set["id"]);
    // A cached statement would read the live work order in a later check.
    for _ in 0..12 {
        let checked = call(&pool, "POST", CHECK, &by_set, 200).await?;
        assert_eq!(checked["errors"], json!([]));
        assert_eq!(checked["stock"]["from"], "data_set");
        assert_eq!(
            checked["orders"]["data_set"],
            json!({"id": set["id"], "name": "January"})
        );
    }
    let first = run(&pool, &by_set).await?;
    assert_eq!(results(&pool, &first).await?, expected);
    let sets = first["data_sets"].as_array().context("data_sets")?;
    assert_eq!(sets.len(), 2);
    let warnings = first["warnings"].to_string();
    assert!(warnings.contains("1 open work order"), "{warnings}");
    assert!(warnings.contains("test-late-1 (2026-01-03)"), "{warnings}");

    // A copy gives the same rows, also the same IDs of the orders.
    let copy = run(&pool, &first["settings"]).await?;
    assert_eq!(results(&pool, &copy).await?, expected);
    let lines = "SELECT array_agg(DISTINCT sales_order_line_id ORDER BY sales_order_line_id)::text
                 FROM sim_line_result WHERE sim_run_id = $1::text::uuid";
    let mut ids = Vec::new();
    for run in [&first, &copy] {
        let found: String = sqlx::query_scalar(lines)
            .bind(run["id"].as_str())
            .fetch_one(&pool)
            .await?;
        ids.push(found);
    }
    assert_eq!(ids[0], ids[1]);
    // The live orders are visible again.
    let refused = call(&pool, "POST", RUN, &settings(), 422).await?;
    assert_eq!(refused["errors"][0]["code"], "open_work_orders");

    let listed = get(&pool, SET).await?;
    assert_eq!(
        (&listed["total"], &listed["data_sets"][0]["simulations"]),
        (&json!(1), &json!(2))
    );
    let ids = json!({"ids": [set["id"]]});
    let deleted = call(&pool, "POST", &format!("{SET}/delete"), &ids, 200).await?;
    assert_eq!(deleted, json!({"used_by_simulations": 2}));
    let refused = call(&pool, "POST", RUN, &by_set, 422).await?;
    assert_eq!(
        refused["errors"],
        json!([{"code": "invalid_setting", "field": "orders_data_set.id",
                "message": "is not a data set of this database. It was deleted. Choose another one."}])
    );
    call(&pool, "POST", &format!("{SET}/delete"), &ids, 404).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn orders_and_stock_are_separate_choices(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let all = document(&pool).await?;
    let stock = json!({"name": "stock", "rows": {"inventory": all["inventory"]}});
    let stock = call(&pool, "POST", SET, &stock, 201).await?;
    assert_eq!(
        (&stock["has_orders"], &stock["has_stock"]),
        (&json!(false), &json!(true))
    );
    let mut rows = all.clone();
    rows.as_object_mut().context("rows")?.remove("inventory");
    let orders = json!({"name": "orders", "rows": rows});
    let orders = call(&pool, "POST", SET, &orders, 201).await?;

    // The set has no stock, so the run generates it. The warm-up then has its usual length.
    let mut settings = with_set(&orders["id"]);
    settings
        .as_object_mut()
        .context("settings")?
        .remove("warm_up_days");
    let checked = call(&pool, "POST", CHECK, &settings, 200).await?;
    assert_eq!(
        (&checked["errors"], &checked["stock"]["from"]),
        (&json!([]), &json!("generated"))
    );
    assert_eq!(checked["warm_up_days"], 120);
    // The orders and the stock of one day are a real state, so its first days count.
    settings["stock_from"] = json!("live");
    let checked = call(&pool, "POST", CHECK, &settings, 200).await?;
    assert_eq!(
        (&checked["errors"], &checked["warm_up_days"]),
        (&json!([]), &json!(0))
    );
    let mut settings = self::settings();
    settings["stock_from"] = json!("data_set");
    settings["stock_data_set"] = json!({"id": stock["id"]});
    let checked = call(&pool, "POST", CHECK, &settings, 200).await?;
    assert_eq!(checked["errors"], json!([]));
    assert_eq!(
        (&checked["orders"]["from"], &checked["stock"]["from"]),
        (&json!("live"), &json!("data_set"))
    );
    let refused = call(&pool, "POST", RUN, &with_set(&stock["id"]), 422).await?;
    assert_eq!(refused["errors"][0]["message"], "has no open sales line");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_wrong_row_has_its_place_and_nothing_is_stored(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    f.west.item("old").await?;
    sqlx::raw_sql("UPDATE unit_of_measure_type SET whole_units = true")
        .execute(&pool)
        .await?;
    let good = document(&pool).await?;
    let faults = async |change: &dyn Fn(&mut Value)| -> TestResult<Vec<Value>> {
        let mut rows = good.clone();
        change(&mut rows);
        let body = json!({"name": "wrong", "rows": rows});
        let answer = call(&pool, "POST", SET, &body, 422).await?;
        let faults = answer["errors"].as_array().context("errors")?;
        Ok(faults
            .iter()
            .map(|row| {
                json!([
                    row["table"],
                    row["row"],
                    row["field"],
                    row["value"],
                    row["count"],
                    row["message"]
                ])
            })
            .collect())
    };
    let found = faults(&|rows| {
        rows["sales_order_line"][1]["item"] = json!("PUMP-9");
        rows["sales_order_line"][3]["item"] = json!("PUMP-9");
        rows["sales_order_line"][4]["ordered_quantity"] = json!("-1");
        rows["sales_order_line"][5]["promised_at"] = json!("2026-02-30");
        rows["purchase_order"][0]["vendor"] = json!("V-9");
        rows["purchase_order_line"][0]["promised_at"] = Value::Null;
        rows["inventory"][0]["item"] = json!("test-old");
        rows["inventory"][1]["lot"] = json!("L1");
        rows["work_order"] = json!([]);
    })
    .await?;
    assert_eq!(
        found,
        [
            json!([
                "inventory",
                0,
                "item",
                "test-old",
                1,
                "Item test-old has no source at site test-site. Add a source or remove the row."
            ]),
            json!([
                "inventory",
                1,
                "lot",
                "L1",
                1,
                "A data set has no lots. Leave out this field."
            ]),
            json!(["purchase_order", 0, "vendor", "V-9", 1, "Unknown vendor."]),
            json!([
                "purchase_order_line",
                0,
                "promised_at",
                null,
                1,
                "Give promised_at or requested_at."
            ]),
            json!(["sales_order_line", 1, "item", "PUMP-9", 2, "Unknown item."]),
            json!([
                "sales_order_line",
                4,
                "ordered_quantity",
                "-1",
                1,
                "The quantity is below 0."
            ]),
            json!([
                "sales_order_line",
                5,
                "promised_at",
                "2026-02-30",
                1,
                "Expected YYYY-MM-DD."
            ]),
            json!([
                "work_order",
                0,
                "",
                null,
                1,
                "A data set cannot have the table work_order yet."
            ]),
        ]
    );
    let found = faults(&|rows| {
        rows["sales_order"][0]["site_location"] = json!("NOWHERE");
        rows["purchase_order_line"][0]["ordered_quantity"] = json!("8.5");
        rows["inventory"][0]["id"] = json!("DS-3");
    })
    .await?;
    // The order without a site gives no second fault for a value that the set fills.
    assert_eq!(
        found[..2],
        [
            json!([
                "inventory",
                0,
                "id",
                "DS-3",
                1,
                "A data set cannot have this field."
            ]),
            json!([
                "sales_order",
                0,
                "site_location",
                "NOWHERE",
                1,
                "Unknown location."
            ]),
        ]
    );
    assert_eq!(found.len(), 2);
    let twice = faults(&|rows| {
        let line = rows["purchase_order_line"][0].clone();
        rows["purchase_order_line"] = json!([line, line]);
        rows["purchase_order_line"][0]["ordered_quantity"] = json!("8.5");
    })
    .await?;
    assert_eq!(twice.len(), 1, "{twice:?}");
    assert_eq!(
        (&twice[0][1], &twice[0][2]),
        (&json!(1), &json!("line_number"))
    );
    let fraction =
        faults(&|rows| rows["purchase_order_line"][0]["ordered_quantity"] = json!("8.5"));
    let fraction = fraction.await?;
    assert_eq!(
        fraction[0][5],
        "test-shells-1 has 8.5 test-units-each, but item test-shell has whole units."
    );
    assert_eq!(get(&pool, SET).await?["total"], 0);

    let body = json!({"name": "January", "rows": good});
    call(&pool, "POST", SET, &body, 201).await?;
    call(&pool, "POST", SET, &body, 409).await?;
    let none = json!({"name": "empty", "rows": {}});
    call(&pool, "POST", SET, &none, 422).await?;
    let many = json!({"name": "many", "rows": {"inventory": vec![json!({}); 50_001]}});
    let many = call(&pool, "POST", SET, &many, 422).await?;
    assert_eq!(
        many["message"],
        "The data set has 50001 rows. The limit is 50000."
    );
    Ok(())
}

/// A set fits a new catalog with the same numbers, and the start names each row that does not.
#[sqlx::test(migrations = "../../migrations")]
async fn a_set_has_only_business_numbers(pool: PgPool) -> TestResult {
    let demo: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    call(&pool, "POST", IMPORT, &demo, 200).await?;
    let item = demo["sales_order_line"][0]["item"].clone();
    let mut rows = json!({"inventory": [{"item": item, "location": "PLANT", "quantity": 3}]});
    for table in ["sales_order", "sales_order_line"] {
        rows[table] = demo[table].clone();
    }
    // The demo demand closes the orders of an earlier one in this way.
    let orders = rows["sales_order"].as_array_mut().context("orders")?;
    orders.push(json!({"number": "OLD", "status": "closed"}));
    let set = json!({"name": "demo", "rows": rows});
    let set = call(&pool, "POST", SET, &set, 201).await?;
    assert_eq!(set["rows_without_effect"], json!({"sales_order": 1}));

    let clear = json!({"clear": "all_items", "confirm": true});
    let cleared = call(&pool, "POST", "/api/clear", &clear, 200).await?;
    assert_eq!(
        (
            &cleared["goes"]["data_sets"],
            &cleared["stays"]["data_sets"]
        ),
        (&json!(0), &json!(1))
    );
    let refused = call(&pool, "POST", CHECK, &with_set(&set["id"]), 200).await?;
    let message = refused["errors"][0]["message"]
        .as_str()
        .context("message")?;
    let number = item.as_str().context("item")?;
    assert!(
        message.starts_with("has rows that do not fit the catalog: "),
        "{message}"
    );
    assert!(
        message.contains(&format!(
            "sales_order_line row 0 (item {number}: Unknown item.)"
        )),
        "{message}"
    );
    call(&pool, "POST", IMPORT, &demo, 200).await?;
    let checked = call(&pool, "POST", CHECK, &with_set(&set["id"]), 200).await?;
    assert_eq!(checked["orders"]["data_set"]["name"], "demo");

    let reset = json!({"clear": "everything", "confirm": true});
    call(&pool, "POST", "/api/clear", &reset, 200).await?;
    assert_eq!(get(&pool, SET).await?["total"], 0);
    Ok(())
}
