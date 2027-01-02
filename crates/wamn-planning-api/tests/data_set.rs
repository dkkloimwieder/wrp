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
            'transfer_order', (SELECT json_agg(json_build_object('number', h.number,
                    'src_site_location', a.number, 'dst_site_location', b.number,
                    'dispatch_at', h.dispatch_at, 'delivery_at', h.delivery_at) ORDER BY h.id)
                FROM transfer_order h JOIN location a ON a.id = h.src_site_location_id
                JOIN location b ON b.id = h.dst_site_location_id),
            'transfer_order_line', (SELECT json_agg(json_build_object('transfer_order', h.number,
                    'line_number', l.line_number, 'item', i.number, 'quantity', l.quantity,
                    'fulfilled_quantity', l.fulfilled_quantity,
                    'received_quantity', l.received_quantity) ORDER BY l.id)
                FROM transfer_order_line l JOIN transfer_order h ON h.id = l.transfer_order_id
                JOIN item i ON i.id = l.item_id),
            'work_order', (SELECT json_agg(json_build_object('number', w.number,
                    'site_location', l.number, 'item', i.number, 'quantity', w.quantity,
                    'start_qty', w.start_qty, 'built_quantity', w.built_quantity,
                    'bom', b.number, 'bom_revision', r.number,
                    'required_completion_at', w.required_completion_at,
                    'planned_start_at', w.planned_start_at,
                    'planned_end_at', w.planned_end_at) ORDER BY w.id)
                FROM work_order w JOIN location l ON l.id = w.site_location_id
                JOIN item i ON i.id = w.item_id LEFT JOIN bom b ON b.id = w.bom_id
                LEFT JOIN bom_revision r ON r.id = w.bom_revision_id),
            'work_order_operation', (SELECT json_agg(json_build_object('work_order', w.number,
                    'line_number', o.line_number, 'status', s.code, 'quantity', o.quantity,
                    'operation_yield_pct', o.operation_yield_pct,
                    'work_center', json_build_object('site_location', l.number, 'number', c.number),
                    'bom_operation', b.number, 'planned_start_at', o.planned_start_at)
                    ORDER BY o.id)
                FROM work_order_operation o JOIN work_order w ON w.id = o.work_order_id
                JOIN work_order_operation_status s ON s.id = o.status_id
                JOIN work_center c ON c.id = o.work_center_id
                JOIN location l ON l.id = c.site_location_id
                LEFT JOIN bom_operation b ON b.id = o.bom_operation_id),
            'work_order_operation_line', (SELECT json_agg(json_build_object(
                    'work_order_operation', w.number || '-' || o.line_number,
                    'line_number', p.line_number, 'item', i.number,
                    'expected_quantity', p.expected_quantity,
                    'consumed_quantity', p.consumed_quantity,
                    'quantity_per_unit', p.quantity_per_unit,
                    'component_yield_pct', p.component_yield_pct, 'variable_consumption', p.variable_consumption,
                    'bom_operation_line', b.number) ORDER BY p.id)
                FROM work_order_operation_line p
                JOIN work_order_operation o ON o.id = p.work_order_operation_id
                JOIN work_order w ON w.id = o.work_order_id JOIN item i ON i.id = p.item_id
                LEFT JOIN bom_operation_line b ON b.id = p.bom_operation_line_id),
            'inventory', (SELECT json_agg(json_build_object('item', i.number, 'quantity', v.quantity,
                    'location', json_build_object('site_location', s.number, 'number', p.number))
                    ORDER BY v.id)
                FROM inventory v JOIN item i ON i.id = v.item_id JOIN location p ON p.id = v.location_id
                JOIN location s ON s.id = p.site_location_id)
         )::text",
    )
    .fetch_one(pool)
    .await?;
    let mut rows: Value = serde_json::from_str(&text)?;
    // A table without rows gives null.
    rows.as_object_mut()
        .context("rows")?
        .retain(|_, rows| !rows.is_null());
    Ok(rows)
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
    // Three real work orders. One of them has finished its first operation.
    let options = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(factory::mrp::snapshot_at()),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let plan = wamn_mrp::run(&pool, &options).await?.run_id;
    let orders: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2
         ORDER BY receipt_date, id LIMIT 3",
    )
    .bind(plan)
    .bind(f.pump)
    .fetch_all(&pool)
    .await?;
    for order in orders {
        let firm = wamn_mrp::firm_planned_order(&pool, order).await?.id;
        wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
    }
    sqlx::raw_sql(
        "UPDATE work_order_operation SET status_id =
                (SELECT id FROM work_order_operation_status WHERE code = 'closed')
             WHERE line_number = 10
               AND work_order_id = (SELECT id FROM work_order ORDER BY id LIMIT 1);
         UPDATE work_order SET built_quantity = 1
             WHERE id = (SELECT id FROM work_order ORDER BY id DESC LIMIT 1);",
    )
    .execute(&pool)
    .await?;
    let trip = f.west.transfer_order("trip", f.east.site.id, -1, 2).await?;
    f.west.transfer_line(trip, 1, f.motor, 4, 3, 1).await?;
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
    let runs = get(&pool, "/api/simulation").await?;
    let row = runs["simulations"].as_array().context("simulations")?;
    let row = row.iter().find(|row| row["id"] == first["id"]);
    assert_eq!(row.context("run")?["data_sets"], first["data_sets"]);
    let warnings = first["warnings"].to_string();
    assert!(warnings.contains("4 open work orders"), "{warnings}");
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
    let refused = call(&pool, "POST", CHECK, &settings(), 200).await?;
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
        rows["receipt"] = json!([]);
        rows["work_order"] = json!([{"number": "W-1", "site_location": "test-site",
            "item": "test-pump", "quantity": 3}]);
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
            json!([
                "receipt",
                0,
                "",
                null,
                1,
                "A data set cannot have the table receipt yet."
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
                "required_completion_at",
                null,
                1,
                "Give required_completion_at or planned_end_at."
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

const FILES: [(&str, &str); 6] = [
    (
        "sales",
        include_str!("../../../examples/data-set/sales.csv"),
    ),
    (
        "forecasts",
        include_str!("../../../examples/data-set/forecasts.csv"),
    ),
    (
        "purchases",
        include_str!("../../../examples/data-set/purchases.csv"),
    ),
    (
        "stock",
        include_str!("../../../examples/data-set/stock.csv"),
    ),
    (
        "transfers",
        include_str!("../../../examples/data-set/transfers.csv"),
    ),
    (
        "work_orders",
        include_str!("../../../examples/data-set/work_orders.csv"),
    ),
];

/// The example files of the README fit the small demo.
#[sqlx::test(migrations = "../../migrations")]
async fn files_give_the_rows_of_the_import(pool: PgPool) -> TestResult {
    let demo: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    call(&pool, "POST", IMPORT, &demo, 200).await?;
    let mut csv: Value = FILES.into_iter().collect();
    let set = json!({"name": "files", "csv": csv});
    let set = call(&pool, "POST", SET, &set, 201).await?;
    assert_eq!(
        json!([
            set["sales_lines"],
            set["forecast_rows"],
            set["purchase_lines"],
            set["stock_rows"],
            set["transfer_lines"],
            set["work_orders"]
        ]),
        json!([3, 2, 2, 3, 2, 2])
    );
    // The shipped units of the cancelled line use up a forecast, so only the units in
    // inspection change nothing.
    assert_eq!(set["rows_without_effect"], json!({"inventory": 1}));
    // The cancelled line of December is no open sale.
    assert_eq!(set["first_need_date"], "2026-01-20");
    let document = async |name: &str| -> TestResult<Value> {
        let sql = "SELECT document::text FROM sim_data_set WHERE name = $1";
        let text: String = sqlx::query_scalar(sql).bind(name).fetch_one(&pool).await?;
        Ok(serde_json::from_str(&text)?)
    };
    let stored = document("files").await?;
    assert_eq!(
        (&stored["purchase_order"], &stored["purchase_order_line"][0]),
        (
            &json!([{"number": "PO-77", "vendor": "DEMO-V", "site_location": "PLANT"}]),
            &json!({"purchase_order": "PO-77", "line_number": 1, "item": "BEARING",
                    "ordered_quantity": "500", "received_quantity": "200",
                    "promised_at": "2026-01-12"})
        )
    );
    assert_eq!(
        stored["inventory"][2],
        json!({"item": "SHAFT", "location": "PLANT", "quantity": "2", "status": "inspection"})
    );

    assert_eq!(
        stored["transfer_order"][0],
        json!({"number": "TO-31", "src_site_location": "PLANT", "dst_site_location": "DC",
               "dispatch_at": "2026-01-02", "delivery_at": "2026-01-06"})
    );
    // The run makes the operations and the parts from the BOM of its start.
    assert_eq!(
        stored["work_order"][1],
        json!({"number": "WO-502", "site_location": "PLANT", "item": "ROTOR", "quantity": "30",
               "built_quantity": "0", "scrapped_quantity": "0", "planned_start_at": "2026-01-07",
               "required_completion_at": "2026-01-12", "operations": "bom"})
    );
    assert_eq!(stored["work_order_operation"], Value::Null);

    // A file of a spreadsheet has other line ends, a mark at its begin, spaces and empty lines.
    for text in csv.as_object_mut().context("csv")?.values_mut() {
        let lines = text.as_str().context("text")?.replace(',', " , ");
        *text = json!(format!("\u{feff}{},,\r\n", lines.replace('\n', "\r\n")));
    }
    let columns = |text: &str| {
        text.lines()
            .next()
            .map_or(0, |line| line.split(',').count())
    };
    for (name, text) in FILES {
        let end = ",".repeat(columns(text) - 1);
        let own = csv[name]
            .as_str()
            .context("text")?
            .replace("\n,,\r", &format!("\n{end}\r"));
        csv[name] = json!(own);
    }
    let same = json!({"name": "spreadsheet", "csv": csv});
    call(&pool, "POST", SET, &same, 201).await?;
    assert_eq!(document("spreadsheet").await?, stored);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_wrong_line_of_a_file_has_its_place(pool: PgPool) -> TestResult {
    let demo: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    call(&pool, "POST", IMPORT, &demo, 200).await?;
    let faults = async |csv: Value| -> TestResult<Vec<Value>> {
        let body = json!({"name": "wrong", "csv": csv});
        let answer = call(&pool, "POST", SET, &body, 422).await?;
        let faults = answer["errors"].as_array().context("errors")?;
        Ok(faults
            .iter()
            .map(|row| {
                json!([
                    row["file"],
                    row["line"],
                    row["field"],
                    row["value"],
                    row["count"],
                    row["message"]
                ])
            })
            .collect())
    };
    let sales =
        "sales_order,line_number,customer,site_location,item,ordered_quantity,promised_at,status\n";
    let found = faults(json!({
        "sales": format!("{sales}\nS1,1,C-9,DC,PUMP-9,1,2026-02-03,\nS1,2,C-9,DC,PUMP-9,-4,2026-02-03,\n\
                          S1,2,C-9,DC,PUMP,x,2026-02-03,done\n,1,DEMO-C,DC,PUMP,1,,\n"),
        "stock": "quantity,item,site_location\n1,PUMP,NOWHERE\n2,SHAFT,PLANT\n"
    }))
    .await?;
    assert_eq!(
        found,
        [
            json!([
                "stock",
                2,
                "site_location",
                "NOWHERE",
                1,
                "Unknown location."
            ]),
            json!(["sales", 3, "customer", "C-9", 1, "Unknown customer."]),
            json!(["sales", 3, "item", "PUMP-9", 2, "Unknown item."]),
            json!([
                "sales",
                4,
                "ordered_quantity",
                "-4",
                1,
                "The quantity is below 0."
            ]),
            json!([
                "sales",
                5,
                "ordered_quantity",
                "x",
                1,
                "Expected a finite number that fits numeric(18,6)."
            ]),
            json!([
                "sales",
                5,
                "status",
                "done",
                1,
                "Use draft, open, closed or cancelled."
            ]),
            json!([
                "sales",
                5,
                "line_number",
                "2",
                1,
                "Line 2 of S1 is there twice."
            ]),
            json!([
                "sales",
                6,
                "promised_at",
                null,
                1,
                "Give promised_at or requested_at."
            ]),
            json!(["sales", 6, "sales_order", null, 1, "Missing key field."]),
        ]
    );
    let found = faults(json!({
        "sales": format!("{sales}S1,1,DEMO-C,DC,PUMP,1,2026-02-03,\nS1,2,C-9,DC,PUMP,1,2026-02-03,\nS2,1\n"),
        "forecasts": "item,site,bucket_date,quantity,item\n",
        "purchases": "purchase_order;line_number\n",
        "stock": "item,site_location,quantity\nPUMP\u{fffd},DC,1\n",
        "orders": ""
    }))
    .await?;
    assert_eq!(
        found,
        [
            json!(["forecasts", 1, "site", null, 1, "Unknown column."]),
            json!(["forecasts", 1, "item", null, 1, "Repeated column."]),
            json!(["forecasts", 1, "site_location", null, 1, "Missing column."]),
            json!([
                "orders",
                null,
                "",
                null,
                1,
                "Use sales, forecasts, purchases, transfers, work_orders or stock."
            ]),
            json!([
                "purchases",
                1,
                "",
                null,
                1,
                "Use a comma between the columns."
            ]),
            json!([
                "sales",
                3,
                "customer",
                "C-9",
                1,
                "Differs from line 2 of the same order."
            ]),
            json!([
                "sales",
                4,
                "",
                null,
                1,
                "The line has 2 columns, but the header has 8."
            ]),
            json!([
                "stock",
                2,
                "",
                null,
                1,
                "This line is not UTF-8. Save the file as UTF-8."
            ]),
        ]
    );
    let found = faults(json!({
        "transfers": "transfer_order,line_number,src_site_location,dst_site_location,item,quantity,\
                      received_quantity,dispatch_at,delivery_at\n\
                      T1,1,DC,PLANT,ROTOR,1,,2026-01-02,2026-01-06\n\
                      T2,1,PLANT,DC,PUMP,3,2,2026-01-02,2026-01-06\n",
        "work_orders": "work_order,site_location,item,quantity,scrapped_quantity,\
                        required_completion_at\n\
                        W1,DC,PUMP,5,0,2026-01-09\nW2,PLANT,SHAFT,5,0,2026-01-09\n\
                        W3,PLANT,PUMP,5,x,\nW3,PLANT,PUMP,5,0,2026-01-09\n"
    }))
    .await?;
    assert_eq!(
        found,
        [
            json!([
                "transfers",
                2,
                "item",
                "ROTOR",
                1,
                "Item ROTOR has no transfer source from site DC to site PLANT."
            ]),
            json!([
                "transfers",
                3,
                "received_quantity",
                "2",
                1,
                "More units arrived than left. Give the units that left in fulfilled_quantity."
            ]),
            json!([
                "work_orders",
                2,
                "item",
                "PUMP",
                1,
                "Item PUMP has no make source with operations at site DC."
            ]),
            json!([
                "work_orders",
                3,
                "item",
                "SHAFT",
                1,
                "Item SHAFT has no make source with operations at site PLANT."
            ]),
            json!([
                "work_orders",
                4,
                "scrapped_quantity",
                "x",
                1,
                "Expected a finite number that fits numeric(18,6)."
            ]),
            json!([
                "work_orders",
                4,
                "required_completion_at",
                null,
                1,
                "Give required_completion_at or planned_end_at."
            ]),
            json!(["work_orders", 5, "work_order", "W3", 1, "Duplicate row."]),
        ]
    );
    let both = json!({"name": "both", "rows": {}, "csv": {}});
    let both = call(&pool, "POST", SET, &both, 422).await?;
    assert_eq!(both["message"], "Send either rows or csv.");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_file_with_too_many_lines_or_faults_has_a_short_answer(pool: PgPool) -> TestResult {
    let upload = async |lines: usize| -> TestResult<Value> {
        let text = format!("item,site_location,quantity\n{}", "a,b\n".repeat(lines));
        let body = json!({"name": "wrong", "csv": {"stock": text}});
        Ok(call(&pool, "POST", SET, &body, 422).await?)
    };
    let answer = upload(501).await?;
    assert_eq!(answer["errors_total"], 501);
    assert_eq!(answer["errors"].as_array().map(Vec::len), Some(500));
    let answer = upload(50_001).await?;
    assert_eq!(
        answer["message"],
        "The data set has more than 50000 rows. This is the limit."
    );
    assert_eq!(answer["errors"], Value::Null);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_id_in_upper_case_is_the_same_set(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let set = json!({"name": "January", "rows": document(&pool).await?});
    let set = call(&pool, "POST", SET, &set, 201).await?;
    let id = set["id"].as_str().context("id")?;
    let mut settings = with_set(&json!(id.to_uppercase()));
    settings["stock_from"] = json!("data_set");
    settings["stock_data_set"] = json!({"id": id});
    let checked = call(&pool, "POST", CHECK, &settings, 200).await?;
    assert_eq!(checked["errors"], json!([]));
    let warnings = checked["warnings"].to_string();
    assert!(!warnings.contains("does not use them"), "{warnings}");
    let detail = run(&pool, &settings).await?;
    assert_eq!(detail["settings"]["orders_data_set"]["id"], id);
    let listed = get(&pool, SET).await?;
    assert_eq!(listed["data_sets"][0]["simulations"], 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_shipped_line_is_no_open_sale(pool: PgPool) -> TestResult {
    let demo: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    call(&pool, "POST", IMPORT, &demo, 200).await?;
    let rows = json!({
        "sales_order": [{"number": "S1", "customer": "DEMO-C", "site_location": "DC"}],
        "sales_order_line": [{"sales_order": "S1", "line_number": 1, "item": "PUMP",
            "ordered_quantity": 5, "fulfilled_quantity": 5, "promised_at": "2025-11-20"}],
        "sales_order_line_release": [{"sales_order_line": "S1-1", "release_number": 1,
            "quantity": 5, "scheduled_at": "2025-11-20"}],
        "demand_forecast": [{"item": "PUMP", "site_location": "DC", "bucket_date": "2026-02-02",
            "quantity": 10}]
    });
    let set = json!({"name": "shipped", "rows": rows});
    let set = call(&pool, "POST", SET, &set, 201).await?;
    assert_eq!(
        (&set["has_orders"], &set["first_need_date"]),
        (&json!(false), &Value::Null)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_order_with_a_wrong_status_is_an_error(pool: PgPool) -> TestResult {
    let demo: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    call(&pool, "POST", IMPORT, &demo, 200).await?;
    let rows = json!({
        "sales_order": [{"number": "X", "status": "opne"}, {"number": "Y", "status": "cancelled"}],
        "inventory": [{"item": "SHAFT", "location": "PLANT", "quantity": 3}]
    });
    let answer = call(
        &pool,
        "POST",
        SET,
        &json!({"name": "wrong", "rows": rows}),
        422,
    )
    .await?;
    let faults = answer["errors"].as_array().context("errors")?;
    assert!(faults.iter().all(|fault| fault["row"] == 0), "{answer}");
    let status = faults.iter().find(|fault| fault["field"] == "status");
    let status = status.context("status")?;
    assert_eq!(status["message"], "Use draft, open, closed or cancelled.");
    Ok(())
}

// A work order of a file has only its units. The run must give it the open operations and parts
// that the same order has with all its rows.
#[sqlx::test(migrations = "../../migrations")]
async fn a_work_order_of_a_file_starts_with_the_units_that_are_left(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let options = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(factory::mrp::snapshot_at()),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let plan = wamn_mrp::run(&pool, &options).await?.run_id;
    let order: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2
           AND order_type = 'work' AND quantity > 2 ORDER BY receipt_date, id LIMIT 1",
    )
    .bind(plan)
    .bind(f.motor)
    .fetch_one(&pool)
    .await?;
    let firm = wamn_mrp::firm_planned_order(&pool, order).await?.id;
    wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
    // One motor is built, and its parts are used.
    sqlx::raw_sql(
        "UPDATE work_order SET number = 'W-1', built_quantity = 1, planned_end_at = NULL;
         UPDATE work_order_operation_line l SET consumed_quantity = l.expected_quantity * 100 / (l.component_yield_pct * w.quantity)
             FROM work_order_operation o JOIN work_order w ON w.id = o.work_order_id
             WHERE o.id = l.work_order_operation_id;",
    )
    .execute(&pool)
    .await?;
    let mut rows = document(&pool).await?;
    let set = json!({"name": "rows", "rows": rows});
    let set = call(&pool, "POST", SET, &set, 201).await?;
    let expected = run(&pool, &with_set(&set["id"])).await?;
    let expected = results(&pool, &expected).await?;

    // The same order as a file, with its other rows as before.
    let own = &rows["work_order"][0];
    let text = |field: &str| {
        own[field]
            .as_str()
            .map_or(own[field].to_string(), str::to_owned)
    };
    let line = [
        "number",
        "site_location",
        "item",
        "quantity",
        "built_quantity",
        "planned_start_at",
        "required_completion_at",
    ];
    let line = line.map(text).join(",");
    let file = format!(
        "work_order,site_location,item,quantity,built_quantity,planned_start_at,\
         required_completion_at\n{line}\n"
    );
    let set = json!({"name": "file", "csv": {"work_orders": file}});
    call(&pool, "POST", SET, &set, 201).await?;
    let stored: String =
        sqlx::query_scalar("SELECT document::text FROM sim_data_set WHERE name = 'file'")
            .fetch_one(&pool)
            .await?;
    let stored: Value = serde_json::from_str(&stored)?;
    let all = rows.as_object_mut().context("rows")?;
    all.retain(|table, _| !table.starts_with("work_order"));
    all.insert("work_order".to_owned(), stored["work_order"].clone());
    let refused = json!({"name": "field", "rows": all});
    let refused = call(&pool, "POST", SET, &refused, 422).await?;
    assert_eq!(refused["errors"][0]["message"], "Unknown field.");
    let set = wamn_sim::store_data_set(&pool, "mixed", all.clone()).await?;
    let done = run(&pool, &with_set(&json!(set.id.to_string()))).await?;
    assert_eq!(results(&pool, &done).await?, expected);

    // All units are built or lost, so nothing is left to make.
    let left = all["work_order"][0].as_object_mut().context("order")?;
    left.insert("scrapped_quantity".to_owned(), json!("1000"));
    let set = wamn_sim::store_data_set(&pool, "lost", all.clone()).await?;
    let done = run(&pool, &with_set(&json!(set.id.to_string()))).await?;
    let warnings = done["warnings"].to_string();
    assert!(warnings.contains("no unit left to make"), "{warnings}");
    assert!(warnings.contains("W-1"), "{warnings}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn sales_date_of_a_set_is_chosen_again_at_start(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let order = f.west.sales_order("pump").await?;
    f.west.sales_line(order, 1, f.pump, 1, 0, 6).await?;
    let mut rows = document(&pool).await?;
    rows["sales_order_line"][0]["requested_at"] = json!("2026-01-09");
    sqlx::query("UPDATE system_setting SET sales_date='requested'")
        .execute(&pool)
        .await?;
    let set = call(
        &pool,
        "POST",
        SET,
        &json!({"name":"sales","rows":rows}),
        201,
    )
    .await?;
    assert_eq!(set["first_need_date"], "2026-01-09");
    let input = with_set(&set["id"]);
    let checked = call(&pool, "POST", CHECK, &input, 200).await?;
    assert_eq!(checked["orders"]["first_need_date"], "2026-01-09");
    sqlx::query("UPDATE system_setting SET sales_date='promised'")
        .execute(&pool)
        .await?;
    let checked = call(&pool, "POST", CHECK, &input, 200).await?;
    assert_eq!(checked["orders"]["first_need_date"], "2026-01-11");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn preview_keeps_the_calendar_date_skipped_in_apia(pool: PgPool) -> TestResult {
    let demo: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    call(&pool, "POST", IMPORT, &demo, 200).await?;
    sqlx::query("UPDATE system_setting SET timezone='Pacific/Apia'")
        .execute(&pool)
        .await?;
    let set = json!({"name":"Apia","rows":{
        "sales_order":[{"number":"S1","customer":"DEMO-C","site_location":"DC"}],
        "sales_order_line":[{"sales_order":"S1","line_number":1,"item":"PUMP",
            "ordered_quantity":10,"promised_at":"2011-12-30"}]
    }});
    let preview = call(&pool, "POST", SET, &set, 201).await?;
    assert_eq!(preview["first_need_date"], "2011-12-30");
    assert_eq!(preview["last_need_date"], "2011-12-30");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firm_sale_in_a_set_keeps_its_promise(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let order = f.west.sales_order("pump").await?;
    f.west.sales_line(order, 1, f.pump, 1, 0, 6).await?;
    let mut rows = document(&pool).await?;
    rows["sales_order_line"][0]["requested_at"] = json!("2026-01-09");
    rows["sales_order_line"][0]["firmed_at"] = json!("2026-01-05");
    sqlx::query("UPDATE system_setting SET sales_date='requested'")
        .execute(&pool)
        .await?;
    let set = call(&pool, "POST", SET, &json!({"name":"firm","rows":rows}), 201).await?;
    assert_eq!(set["first_need_date"], "2026-01-11");
    let input = with_set(&set["id"]);
    let checked = call(&pool, "POST", CHECK, &input, 200).await?;
    assert_eq!(checked["orders"]["first_need_date"], "2026-01-11");
    let done = run(&pool, &input).await?;
    let need: chrono::NaiveDate =
        sqlx::query_scalar("SELECT need_date FROM sim_line_result WHERE sim_run_id=$1::text::uuid")
            .bind(done["id"].as_str().context("run")?)
            .fetch_one(&pool)
            .await?;
    assert_eq!(need.to_string(), "2026-01-11");
    Ok(())
}
