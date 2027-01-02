//! Runs with generated orders and generated stock on a small database.

#[path = "common/factory.rs"]
mod factory;

use std::collections::{BTreeMap, BTreeSet};

use chrono::Days;
use factory::mrp::allocation::{Demand, Supply};
use factory::{DISPLAY, Factory, TestResult, decimal};
use mrp_core::fixture::day;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::input::StartData;
use sim_core::ledger::Ledger;
use sim_core::settings::DEFAULT_PRIORITY_RULE;
use sim_core::world::World;
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use wamn_sim::metric::{MetricRequest, read_metrics};
use wamn_sim::{
    CheckAnswer, Error, StartedRun, check_settings, complete_settings, parse_settings, read_record,
    start_data, start_run,
};

/// Two policies with other planning settings, two trials and every event.
fn document(fields: Value) -> Value {
    let range = |low: &str, high: &str| json!([{"low": low, "high": high}]);
    let mut document = json!({
        "start_date": day(0), "warm_up_days": 20, "days": 25, "max_extra_days": 15, "trials": 2,
        "policies": [
            {"name": "base", "display_horizon_days": DISPLAY, "plan_capacity": false,
             "combine_days": "item"},
            {"name": "combine 20", "display_horizon_days": DISPLAY, "plan_capacity": false,
             "combine_days": 20}
        ],
        "event_variants": {
            "setup_time_pct": range("-20", "50"), "run_time_pct": range("-10", "25"),
            "variable_consumption_pct": range("0", "5"), "random_scrap_pct": range("0", "13"),
            "late_purchases": [{"percent": "20", "days": {"low": "1", "high": "15"}}],
            "late_transfers": [{"percent": "10", "days": {"low": "1", "high": "5"}}],
            "station_stops": [{"mean_open_hours": "40", "repair_hours": {"low": "1", "high": "24"}}]
        }
    });
    for (name, value) in fields.as_object().into_iter().flatten() {
        document[name] = value.clone();
    }
    document
}

fn generated(stock_from: &str, orders: Value) -> Value {
    document(json!({
        "orders_from": "generated", "stock_from": stock_from, "generated_orders": orders
    }))
}

/// A few orders of small quantities.
fn small(fields: Value) -> Value {
    let mut orders =
        json!({"orders": 12, "items": 5, "lines_per_order": 2, "min_qty": 1, "max_qty": 4});
    for (name, value) in fields.as_object().into_iter().flatten() {
        orders[name] = value.clone();
    }
    orders
}

async fn begin(pool: &PgPool, document: &Value) -> Result<StartedRun, Error> {
    loop {
        match start_run(pool, parse_settings(document)?).await {
            // PostgreSQL frees the lock of the last run a moment later.
            Err(error) if error.is_run_in_progress() => {}
            run => return run,
        }
    }
}

async fn simulate(pool: &PgPool, document: &Value) -> Result<(Uuid, Vec<String>), Error> {
    let run = begin(pool, document).await?;
    let id = run.run_id();
    let mut warnings = Vec::new();
    run.complete(|found| warnings = found.to_vec()).await?;
    Ok((id, warnings))
}

async fn data(pool: &PgPool, document: &Value) -> Result<StartData, Error> {
    let complete = complete_settings(pool, parse_settings(document)?).await?;
    start_data(pool, &complete).await
}

/// Returns every stored value of a run except its ID and the names of generated lines.
async fn results(pool: &PgPool, run: Uuid) -> TestResult<BTreeMap<&'static str, Vec<Value>>> {
    let mut tables = BTreeMap::new();
    for table in [
        "sim_case",
        "sim_result",
        "sim_item_cost",
        "sim_daily",
        "sim_site_daily",
        "sim_line_result",
        "sim_item_daily",
        "sim_center_daily",
        "sim_late_reason",
        "sim_late_line",
        "sim_item_check",
        "sim_center_week",
        "sim_vendor_result",
    ] {
        // Live quantities have a fixed scale. Compare demand exactly without trailing zeros.
        let row = if table == "sim_item_check" {
            "to_jsonb(t) || jsonb_build_object('daily_demand', trim_scale(t.daily_demand))"
        } else {
            "to_jsonb(t)"
        };
        let rows: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT ({row}) - '{{sim_run_id,sales_order_number,sales_order_line_number}}'::text[]
             FROM {table} t WHERE sim_run_id = $1 ORDER BY t::text"
        )))
        .bind(run)
        .fetch_all(pool)
        .await?;
        assert!(!rows.is_empty(), "{table}");
        tables.insert(table, rows);
    }
    Ok(tables)
}

/// Writes the orders of a run to the tables of the real system, with the same keys.
async fn write_orders(pool: &PgPool, data: &StartData) -> TestResult<usize> {
    let mut orders = BTreeSet::new();
    // The first extraction can have a shorter horizon than the second one.
    let sales: BTreeMap<_, _> = data
        .bases
        .iter()
        .flat_map(|base| &base.opening.sales)
        .map(|sale| (&sale.line, sale))
        .collect();
    for (line, sale) in &sales {
        let owner = &data.owners[*line];
        let (order, number) = owner.numbers.clone().ok_or("numbers")?;
        if orders.insert(order.clone()) {
            sqlx::query(
                "INSERT INTO sales_order (id, number, subsidiary_id, site_location_id, customer_id,
                                          issued_at, type_id, status_id)
                 SELECT $1::text::uuid, $2, l.subsidiary_id, l.id, $4::text::uuid, now(),
                        (SELECT id FROM sales_order_type LIMIT 1), s.id
                 FROM location l, sales_order_status s
                 WHERE l.id = $3::text::uuid AND s.code = 'open'",
            )
            .bind(&owner.sales_order_id.0)
            .bind(&order)
            .bind(&sale.node.site_location_id.0)
            .bind(&owner.customer_id.0)
            .execute(pool)
            .await?;
        }
        let position: i32 = number.rsplit('-').next().ok_or("position")?.parse()?;
        sqlx::query(
            "INSERT INTO sales_order_line (id, sales_order_id, line_number, number, item_id, uom_id,
                 ordered_quantity, requested_at, promised_at, status_id)
             SELECT $1::text::uuid, $2::text::uuid, $3, $4, i.id, i.stock_uom_id, $6,
                    d.at, d.at, s.id
             FROM item i, sales_order_line_status s,
                  (SELECT $7::date::timestamp AT TIME ZONE timezone AS at FROM system_setting) d
             WHERE i.id = $5::text::uuid AND s.code = 'open'",
        )
        .bind(&line.0)
        .bind(&owner.sales_order_id.0)
        .bind(position)
        .bind(&number)
        .bind(&sale.node.item_id.0)
        .bind(sale.quantity)
        .bind(sale.need_date)
        .execute(pool)
        .await?;
    }
    Ok(sales.len())
}

/// Writes the opening stock of a run to the inventory.
async fn write_stock(pool: &PgPool, data: &StartData) -> TestResult<usize> {
    let rows = &data.bases[0].opening.stock;
    for (node, units) in rows {
        let done = sqlx::query(
            "INSERT INTO inventory (item_id, location_id, quantity, uom_id, type_id, status_id,
                                    demand_pool_id)
             SELECT i.id, l.id, $3, i.stock_uom_id,
                    (SELECT id FROM inventory_type WHERE code = 'stock'), s.id, $4::text::uuid
             FROM item i, inventory_status s, (
                 SELECT l.id FROM location l JOIN location_type t ON t.id = l.type_id
                 WHERE t.nettable AND l.site_location_id = $2::text::uuid ORDER BY l.id LIMIT 1
             ) l WHERE i.id = $1::text::uuid AND s.code = 'active'",
        )
        .bind(&node.item_id.0)
        .bind(&node.site_location_id.0)
        .bind(units)
        .bind(&node.demand_pool_id.0)
        .execute(pool)
        .await?;
        assert_eq!(done.rows_affected(), 1);
    }
    Ok(rows.len())
}

/// Returns the sales of each extraction. The database gives six decimal places.
fn sorted_sales(data: &StartData) -> Vec<BTreeSet<String>> {
    let bases = data.bases.iter();
    let rows = bases.map(|base| {
        let sales = base.opening.sales.iter().cloned();
        let sales = sales.map(|mut sale| {
            sale.quantity = sale.quantity.normalize();
            format!("{sale:?}")
        });
        sales.collect()
    });
    rows.collect()
}

fn sorted_stock(data: &StartData) -> Vec<String> {
    let rows = data.bases[0].opening.stock.iter();
    let mut rows: Vec<_> = rows
        .map(|(node, n)| format!("{node:?} {}", n.normalize()))
        .collect();
    rows.sort();
    rows
}

/// Tests 2 and 19: generated rows give the results of the same rows in the tables.
#[sqlx::test(migrations = "../../migrations")]
async fn generated_rows_give_the_results_of_the_same_live_rows(pool: PgPool) -> TestResult {
    Factory::new(&pool, "America/New_York").await?;
    let load = json!({"orders": 14, "items": 5, "load_percent": 50});
    for (stock_from, orders) in [
        ("none", small(json!({}))),
        // The first sales are due before any part can arrive.
        ("none", small(json!({"min_days": 0, "seed": 4}))),
        ("generated", small(json!({}))),
        ("generated", load),
    ] {
        let own = generated(stock_from, orders);
        let (run, warnings) = simulate(&pool, &own).await?;
        assert!(
            !warnings.iter().any(|text| text.contains("leaves out")),
            "{warnings:?}"
        );
        let expected = data(&pool, &own).await?;
        assert!(write_orders(&pool, &expected).await? > 20);
        if stock_from == "generated" {
            assert!(write_stock(&pool, &expected).await? > 5);
        }
        let live = document(json!({}));
        let found = data(&pool, &live).await?;
        assert_eq!(sorted_sales(&found), sorted_sales(&expected));
        assert_eq!(sorted_stock(&found), sorted_stock(&expected));
        let (copy, _) = simulate(&pool, &live).await?;
        assert_eq!(results(&pool, copy).await?, results(&pool, run).await?);
        for sql in [
            "DELETE FROM sales_order_line",
            "DELETE FROM sales_order",
            "DELETE FROM inventory",
        ] {
            sqlx::query(sql).execute(&pool).await?;
        }
    }
    Ok(())
}

/// Returns a checksum of every table that is no part of a simulation.
async fn live_tables(pool: &PgPool) -> TestResult<BTreeMap<String, String>> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT relname::text FROM pg_class
         WHERE relkind = 'r' AND relnamespace = 'public'::regnamespace AND relname NOT LIKE 'sim\\_%'",
    )
    .fetch_all(pool)
    .await?;
    let mut tables = BTreeMap::new();
    for name in names {
        let checksum: String = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT md5(coalesce(string_agg(t::text, '' ORDER BY t::text), '')) FROM {name} t"
        )))
        .fetch_one(pool)
        .await?;
        tables.insert(name, checksum);
    }
    Ok(tables)
}

fn codes(error: &Error) -> Vec<String> {
    let problems = error.data_problems().iter();
    problems
        .map(|row| json!(row.code).as_str().unwrap_or_default().to_owned())
        .collect()
}

/// Adds one row or more of each type that a choice can leave out.
async fn live_rows(pool: &PgPool, f: &Factory) -> TestResult {
    f.demand().await?;
    let run = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(factory::mrp::snapshot_at()),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let run = wamn_mrp::run(pool, &run).await?.run_id;
    let planned = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 ORDER BY id LIMIT 1",
    )
    .bind(run)
    .fetch_one(pool)
    .await?;
    wamn_mrp::firm_planned_order(pool, planned).await?;
    let west = &f.west;
    west.work_order("job", f.pump, 3, 0, 0, 4).await?;
    let trip = west.transfer_order("trip", f.east.site.id, 0, 2).await?;
    west.transfer_line(trip, 1, f.motor, 2, 0, 0).await?;
    west.lot_stock("lot-1", f.shell, 2, 9).await?;
    sqlx::query(
        "INSERT INTO demand_forecast (id, item_id, site_location_id, demand_pool_id, bucket_date,
                                      quantity, uom_id)
         SELECT uuidv7(), i.id, $2, default_demand_pool_id(), $3, 5, i.stock_uom_id
         FROM item i WHERE i.id = $1",
    )
    .bind(f.pump)
    .bind(west.site.id)
    .bind(day(14))
    .execute(pool)
    .await?;
    let line: Uuid = sqlx::query_scalar("SELECT id FROM sales_order_line WHERE item_id = $1")
        .bind(f.bolt)
        .fetch_one(pool)
        .await?;
    let hold = west.allocation("hold").await?;
    west.lock(
        hold,
        1,
        f.bolt,
        Supply::Inventory("test-bolts"),
        Demand::Sales(line, None),
        3,
    )
    .await?;
    Ok(())
}

const ORDERS_LEFT_OUT: &str = "10 open sales lines, 1 forecast row, 1 open purchase line, \
     1 open work order, 1 firm planned order, 1 open transfer order line, 1 active reservation";

/// Tests 3, 4 and 26: the rows of the database do not change a generated run, and each pair
/// of choices counts only the rows that it uses.
#[sqlx::test(migrations = "../../migrations")]
async fn a_generated_run_leaves_out_the_live_rows_and_names_them(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let own = generated("none", small(json!({})));
    let (before, _) = simulate(&pool, &own).await?;
    let checksums = read_record(&pool, before).await?.start_data;
    live_rows(&pool, &f).await?;
    let tables = live_tables(&pool).await?;

    let (after, warnings) = simulate(&pool, &own).await?;
    let text = format!(
        "The run leaves out these rows of the database: {ORDERS_LEFT_OUT}, 5 rows of stock."
    );
    assert_eq!(warnings[0], text);
    assert_eq!(results(&pool, after).await?, results(&pool, before).await?);
    // Test 6: the checksums do not depend on rows that the run does not use.
    let again = read_record(&pool, after).await?.start_data;
    assert_eq!(again, checksums);

    // The work order of the fixture has no operation of a BOM.
    for (orders_from, stock_from, codes_of_pair) in [
        ("live", "live", vec!["expiring_stock"]),
        ("live", "generated", vec!["open_work_orders"]),
        ("live", "none", vec!["open_work_orders"]),
        ("generated", "live", vec!["expiring_stock"]),
        ("generated", "generated", vec![]),
        ("generated", "none", vec![]),
    ] {
        let place = format!("{orders_from} {stock_from}");
        let mut pair = document(json!({"stock_from": stock_from}));
        if orders_from == "generated" {
            pair = generated(stock_from, small(json!({})));
        }
        let answer = check_settings(&pool, &pair).await?;
        let found: Vec<_> = answer
            .errors
            .iter()
            .map(|row| row["code"].clone())
            .collect();
        assert_eq!(json!(found), json!(codes_of_pair), "{place}");
        if codes_of_pair.is_empty() {
            assert!(answer.can_start, "{place} {:?}", answer.errors);
        } else if codes_of_pair != ["open_work_orders"] {
            let Err(error) = begin(&pool, &pair).await else {
                return Err(format!("{place} must not start").into());
            };
            assert_eq!(codes(&error), codes_of_pair, "{place}");
        }
    }

    // Without the lot, the live stock is possible, and the reserved units are free.
    sqlx::query("DELETE FROM inventory WHERE lot_id IS NOT NULL")
        .execute(&pool)
        .await?;
    let tables_without_lot = live_tables(&pool).await?;
    let with_stock = generated("live", small(json!({})));
    let (_, warnings) = simulate(&pool, &with_stock).await?;
    let text = format!("The run leaves out these rows of the database: {ORDERS_LEFT_OUT}.");
    assert_eq!(warnings[0], text);
    let start = data(&pool, &with_stock).await?;
    let bolts = start.bases[0].opening.stock.iter();
    let bolts = bolts.filter(|(node, _)| node.item_id.0 == f.bolt.to_string());
    assert_eq!(
        bolts.map(|(_, units)| *units).sum::<Decimal>(),
        decimal("25")
    );
    assert_eq!(live_tables(&pool).await?, tables_without_lot);
    let changed = tables
        .iter()
        .filter(|(name, sum)| tables_without_lot[*name] != **sum);
    assert_eq!(
        changed.map(|(name, _)| name).collect::<Vec<_>>(),
        ["inventory"]
    );

    // The run leaves the reservation out, so it is no part of the checksum of the live stock.
    let (reserved, _) = simulate(&pool, &with_stock).await?;
    sqlx::raw_sql("DELETE FROM allocation_line; DELETE FROM allocation;")
        .execute(&pool)
        .await?;
    let (free, _) = simulate(&pool, &with_stock).await?;
    assert_eq!(results(&pool, free).await?, results(&pool, reserved).await?);
    let reserved = read_record(&pool, reserved).await?.start_data;
    assert_eq!(read_record(&pool, free).await?.start_data, reserved);
    Ok(())
}

/// Live orders with another stock: the stock follows the live sales.
#[sqlx::test(migrations = "../../migrations")]
async fn live_orders_can_have_each_stock(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let live = data(&pool, &document(json!({}))).await?;
    let none = data(&pool, &document(json!({"stock_from": "none"}))).await?;
    let made = document(json!({"stock_from": "generated", "generated_stock": {
        "cover_lead_time": false, "min_cover_days": 7, "max_cover_days": 7
    }}));
    let generated = data(&pool, &made).await?;
    assert_eq!(live.bases[0].opening.stock.len(), 4);
    assert_eq!(none.bases[0].opening.stock, []);
    for other in [&none, &generated] {
        assert_eq!(sorted_sales(other), sorted_sales(&live));
        assert_eq!(
            other.bases[0].opening.purchases,
            live.bases[0].opening.purchases
        );
    }
    // The 37 pumps are sold from day 4 to day 27, which are 24 days.
    let pumps = generated.bases[0].opening.stock.iter();
    let pumps = pumps.filter(|(node, _)| node.item_id.0 == f.pump.to_string());
    let pumps: Vec<_> = pumps.map(|(_, units)| *units).collect();
    let average = decimal("37") * decimal("7") / decimal("24");
    assert!(
        (pumps[0] - average).abs() < Decimal::ONE,
        "{pumps:?} {average}"
    );
    // MRP plans no gasket, so the stock has none.
    let gasket = f.gasket.to_string();
    let mut rows = generated.bases[0].opening.stock.iter();
    assert!(rows.all(|(node, _)| node.item_id.0 != gasket));
    let warning = "The sales need 1 item that MRP does not plan. It starts without stock.";
    assert!(
        generated.warnings.contains(&warning.to_owned()),
        "{:?}",
        generated.warnings
    );

    // Test 22: without a sale, only a safety stock is there.
    sqlx::query("DELETE FROM sales_order_line_release")
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM sales_order_line")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_planning_policy SET safety_stock_qty = 8 WHERE item_id = $1")
        .bind(f.wire)
        .execute(&pool)
        .await?;
    let quiet = data(&pool, &made).await?;
    let rows: Vec<_> = quiet.bases[0].opening.stock.iter().collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (&*rows[0].0.item_id.0, rows[0].1),
        (&*f.wire.to_string(), decimal("8"))
    );
    Ok(())
}

/// Tests 5, 6, 9 and 17: the start does not depend on the policies, the threads or the seed.
#[sqlx::test(migrations = "../../migrations")]
async fn the_start_depends_only_on_its_own_settings(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let own = generated("generated", small(json!({})));
    let start = data(&pool, &own).await?;
    assert_eq!(start.bases.len(), 2);
    // The second extraction has a longer horizon. Until then, the sales are equal.
    let sales = sorted_sales(&start);
    assert!(sales[0].is_subset(&sales[1]) && sales[0].len() < sales[1].len());
    assert_eq!(start.bases[0].opening.stock, start.bases[1].opening.stock);

    let due = |data: &StartData| -> BTreeSet<String> {
        let sales = data.bases[0].opening.sales.iter();
        let sales = sales.filter(|sale| sale.need_date < day(45));
        sales.map(|sale| format!("{sale:?}")).collect()
    };
    for (name, value) in [
        ("seed", json!(99)),
        ("threads", json!(1)),
        ("trials", json!(1)),
        ("max_extra_days", json!(30)),
        (
            "policies",
            json!([
                {"name": "x", "plan_capacity": false, "display_horizon_days": 90, "replan_days": 5}
            ]),
        ),
        (
            "conditions",
            json!([{"name": "slow", "supplier_lead_time_days": {"percent": "50"}}]),
        ),
    ] {
        let mut other = own.clone();
        other[name] = value;
        let other = data(&pool, &other).await?;
        assert_eq!(due(&other), due(&start), "{name}");
        assert_eq!(sorted_stock(&other), sorted_stock(&start), "{name}");
    }
    let mut other = own.clone();
    other["generated_orders"]["seed"] = json!(2);
    assert_ne!(due(&data(&pool, &other).await?), due(&start));
    let mut other = own.clone();
    other["generated_stock"] = json!({"seed": 2});
    let other = data(&pool, &other).await?;
    assert_eq!(due(&other), due(&start));
    assert_ne!(sorted_stock(&other), sorted_stock(&start));

    // Exactly the orders of the settings are due in the counted days of each site.
    let (from, end) = (day(20), day(45));
    let counted = start.bases[0].opening.sales.iter();
    let counted = counted.filter(|sale| (from..end).contains(&sale.need_date));
    let mut sites = BTreeMap::<_, usize>::new();
    for sale in counted {
        *sites.entry(&sale.node.site_location_id).or_default() += 1;
    }
    // The east site sells one item, so its orders have one line.
    assert_eq!(
        sites.into_values().collect::<BTreeSet<_>>(),
        [12, 24].into()
    );

    // Test 10: the last plan sees sales until its calculation horizon.
    for base in &start.bases {
        let last = base.opening.sales.iter().map(|sale| sale.need_date).max();
        let horizon = base.snapshot.calc_horizon_date;
        assert!(
            last > horizon.checked_sub_days(Days::new(14)),
            "{last:?} {horizon}"
        );
    }
    Ok(())
}

/// Test 18: a changed policy that needs a longer range keeps the stock one time.
#[sqlx::test(migrations = "../../migrations")]
async fn a_second_read_keeps_the_generated_stock(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let own = generated("generated", small(json!({})));
    let plain = data(&pool, &own).await?;
    let mut early = own.clone();
    early["policies"]
        .as_array_mut()
        .ok_or("policies")?
        .push(json!({
            "name": "early", "display_horizon_days": DISPLAY, "plan_capacity": false,
            "combine_days": "item",
            "item_settings": {"order_early_days": {"set": 40}}
        }));
    let early = data(&pool, &early).await?;
    let horizon = |data: &StartData| data.bases[0].snapshot.calc_horizon_date;
    assert!(horizon(&early) > horizon(&plain));
    for base in &early.bases {
        assert_eq!(base.opening.stock, plain.bases[0].opening.stock);
    }
    let nodes: BTreeSet<_> = plain.bases[0]
        .opening
        .stock
        .iter()
        .map(|(node, _)| node)
        .collect();
    assert_eq!(nodes.len(), plain.bases[0].opening.stock.len());
    Ok(())
}

fn faults(answer: &CheckAnswer) -> Vec<String> {
    let rows = answer.errors.iter();
    rows.map(|row| {
        let text = |name: &str| row[name].as_str().unwrap_or_default().to_owned();
        format!("{} {}", text("field"), text("message"))
    })
    .collect()
}

/// Test 25 for the rules that need the database. No fault stores a run.
#[sqlx::test(migrations = "../../migrations")]
async fn a_catalog_that_cannot_give_the_orders_is_a_fault_of_the_settings(
    pool: PgPool,
) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    for (orders, expected) in [
        (
            json!({"site": "nowhere"}),
            "generated_orders.site is not the number of a site",
        ),
        (
            json!({"min_levels": 9}),
            "generated_orders.min_levels leaves no item. The deepest BOM at the chosen sites has \
             2 levels.",
        ),
        (
            json!({"orders": 100_000, "min_qty": 1}),
            "generated_orders.orders gives ",
        ),
        (
            json!({"orders": 2_000, "items": 5, "load_percent": 1}),
            "generated_orders.load_percent cannot be 1. With 1 unit for each line, the work center ",
        ),
        // The main part has only a Sunday.
        (
            json!({"min_qty": 1, "items": 5, "sales_days": 1}),
            "generated_orders.sales_days gives no working day for the item ",
        ),
        (
            json!({"load_percent": 50, "peak_percent": 500, "peak_day": 5, "peak_length_days": 40}),
            "generated_orders.peak_percent must be at most ",
        ),
    ] {
        let own = generated("none", orders.clone());
        let found = faults(&check_settings(&pool, &own).await?);
        assert_eq!(found.len(), 1, "{orders} {found:?}");
        assert!(found[0].starts_with(expected), "{orders} {found:?}");
        let Err(error) = begin(&pool, &own).await else {
            return Err(format!("{orders} must not start").into());
        };
        assert_eq!(error.setting_faults()[0].to_string(), found[0]);
    }
    // These faults do not depend on a value of the settings.
    let own = generated("none", small(json!({})));
    sqlx::query(
        "UPDATE customer SET status_id = (SELECT id FROM customer_status WHERE code <> 'active' LIMIT 1)",
    )
    .execute(&pool)
    .await?;
    let found = faults(&check_settings(&pool, &own).await?);
    assert_eq!(
        found,
        ["generated_orders needs at least one active customer"]
    );
    sqlx::query("UPDATE item_planning_policy SET planning_method = 'none'")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_source SET active = false WHERE source_type <> 'buy'")
        .execute(&pool)
        .await?;
    let found = faults(&check_settings(&pool, &own).await?);
    assert!(
        found[0].starts_with("generated_orders.items finds no item for a sale. An item needs "),
        "{found:?}"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM sim_run")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

/// Test 29: the numbers of generated orders are in no table of the real system.
#[sqlx::test(migrations = "../../migrations")]
async fn the_metrics_show_the_numbers_of_generated_orders(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let (run, _) = simulate(&pool, &generated("generated", small(json!({})))).await?;
    let labels = async |by: &str| -> TestResult<BTreeSet<String>> {
        let request = MetricRequest {
            metrics: vec!["lines_due".into()],
            by: vec!["policy".into(), by.into()],
            limit: 1_000,
            ..MetricRequest::default()
        };
        let answer = json!(read_metrics(&pool, run, &request).await?);
        let dimensions = answer["dimensions"].as_array().ok_or("dimensions")?;
        let own = dimensions.iter().filter(|row| row["key"] == by);
        let members = own.filter_map(|row| row["members"].as_array()).flatten();
        let labels = members.filter_map(|row| row["label"].as_str());
        Ok(labels.map(str::to_owned).collect())
    };
    let orders = labels("order").await?;
    let lines = labels("line").await?;
    // The counted days have the 12 orders of each site.
    let expected =
        (1..=12).flat_map(|n| [format!("SIM-test-east-{n}"), format!("SIM-test-site-{n}")]);
    assert_eq!(orders, expected.collect());
    assert_eq!(lines.len(), 36);
    let known = |line: &String| {
        line.rsplit_once('-')
            .is_some_and(|(order, _)| orders.contains(order))
    };
    assert!(lines.iter().all(known), "{lines:?}");

    // A run also stores the numbers of live orders, because somebody can delete them.
    f.demand().await?;
    let (live, _) = simulate(&pool, &document(json!({}))).await?;
    let (rows, equal): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (
             WHERE r.sales_order_number = o.number AND r.sales_order_line_number = l.number)
         FROM sim_line_result r LEFT JOIN sales_order_line l ON l.id = r.sales_order_line_id
         LEFT JOIN sales_order o ON o.id = l.sales_order_id WHERE r.sim_run_id = $1",
    )
    .bind(live)
    .fetch_one(&pool)
    .await?;
    assert!(rows > 0);
    assert_eq!(equal, rows);
    Ok(())
}

/// Test 30: the numbers of the check are those of the run.
#[sqlx::test(migrations = "../../migrations")]
async fn the_check_has_the_numbers_of_the_run(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let load = json!({"orders": 14, "items": 5, "load_percent": 50});
    let mut without_events = generated("generated", load);
    without_events["event_variants"] = json!({});
    let answer = check_settings(&pool, &without_events).await?;
    assert!(answer.can_start, "{:?}", answer.errors);
    let (run, _) = simulate(&pool, &without_events).await?;
    let due: i32 =
        sqlx::query_scalar("SELECT lines_due FROM sim_result WHERE sim_run_id = $1 LIMIT 1")
            .bind(run)
            .fetch_one(&pool)
            .await?;
    let shown = json!(answer);
    let orders = &shown["orders"];
    assert_eq!(orders["lines_due_in_counted_days"], due);
    assert_eq!(due, 28);
    assert_eq!(orders["from"], "generated");
    assert_eq!(orders["values"]["load_percent"], 50);
    assert_eq!((&orders["sites"], &orders["items"]), (&json!(2), &json!(5)));
    assert_eq!(orders["lines"], orders["rows"]);
    let number = |value: &Value| value.as_str().and_then(|text| text.parse::<Decimal>().ok());
    let highest = number(&orders["load"]["highest_pct"]).ok_or("a load")?;
    // Few orders of a short run give a rough load.
    assert!((highest - decimal("50")).abs() < decimal("20"), "{highest}");
    let centers = orders["load"]["work_centers"].as_array().ok_or("centers")?;
    assert_eq!(centers.len(), 3);
    assert_eq!(centers[0]["load_pct"], orders["load"]["highest_pct"]);
    assert_eq!(
        shown["forecasts"],
        json!({"from": "none", "values": null, "data_set": null, "rows": 0,
               "first_date": null, "last_date": null})
    );
    let stock = &shown["stock"];
    assert_eq!(stock["items_without_stock"], 0);
    let start = data(&pool, &without_events).await?;
    let world = World::new(start.bases[0].opening.clone());
    let ledger = Ledger::new(&start.basis, &world?)?;
    assert_eq!(
        number(&stock["value"]),
        Some(ledger.totals().opening.normalize())
    );
    assert!(number(&stock["value"]) > Some(Decimal::ZERO));
    // The part of the valve takes 60 working days. The chain has the valve too.
    assert!(answer.longest_lead_time_days >= Some(60));
    assert!(answer.longest_chain_days.map(u64::from) >= answer.longest_lead_time_days);

    // Live orders have the same facts, with a load and without the values of a generator.
    f.demand().await?;
    let live = json!(check_settings(&pool, &document(json!({}))).await?);
    let orders = &live["orders"];
    assert_eq!(
        (&orders["from"], &orders["values"]),
        (&json!("live"), &Value::Null)
    );
    // One of the ten lines has two releases.
    assert_eq!(
        (&orders["rows"], &orders["lines"], &orders["orders"]),
        (&json!(11), &json!(10), &json!(2))
    );
    assert!(orders["load"]["work_centers"].is_array());
    assert_eq!(
        (&live["stock"]["from"], &live["stock"]["rows"]),
        (&json!("live"), &json!(4))
    );
    assert!(live["stock"]["items_without_stock"].as_u64() > Some(0));

    // A wrong setting has no answer about the start, and a problem of the data has no number.
    let wrong = check_settings(&pool, &generated("none", json!({"orders": 0}))).await?;
    assert_eq!((wrong.orders, wrong.stock), (None, None));
    f.west.work_order("job", f.pump, 3, 0, 0, 4).await?;
    let refused = json!(check_settings(&pool, &document(json!({}))).await?);
    assert_eq!(refused["orders"]["from"], "live");
    for (part, name) in [("orders", "lines"), ("orders", "load"), ("stock", "value")] {
        assert!(refused[part][name].is_null(), "{part} {name}");
    }
    Ok(())
}

fn about_the_warm_up(warnings: &[String]) -> Vec<&str> {
    let words = ["warm-up", "The counted days begin"];
    let warnings = warnings.iter().map(String::as_str);
    warnings
        .filter(|text| words.iter().any(|word| text.contains(word)))
        .collect()
}

/// Test 23: at most one warning tells about the warm-up, and it knows a low stock.
#[sqlx::test(migrations = "../../migrations")]
async fn a_low_stock_and_the_warm_up_give_one_warning(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    sqlx::query(
        "UPDATE item_source SET lead_time_days = 9 WHERE source_type = 'make' AND item_id = $1",
    )
    .bind(f.valve)
    .execute(&pool)
    .await?;
    // The chain is longer than the lead time of its slowest item.
    let base = generated("generated", small(json!({})));
    let answer = check_settings(&pool, &base).await?;
    let lead = answer.longest_lead_time_days.ok_or("a lead time")?;
    let chain = u64::from(answer.longest_chain_days.ok_or("a chain")?);
    assert!(lead < chain && chain < 120, "{lead} {chain}");
    let low = json!({"min_stock_percent": 30, "max_stock_percent": 60});
    let empty = json!({"empty_items_percent": 10});
    let enough = json!({"min_cover_days": 200, "max_cover_days": 200});
    for (warm_up, stock, start) in [
        (
            lead - 1,
            &low,
            "The counted days begin while the low opening stock has an effect.",
        ),
        (
            lead - 1,
            &empty,
            "The counted days begin while the low opening stock has an effect.",
        ),
        (lead, &low, "The opening stock is low, but the warm-up ("),
        (
            chain - 1,
            &low,
            "The opening stock is low, but the warm-up (",
        ),
        (
            120,
            &empty,
            "The opening stock is low, but the warm-up (120 days) is not shorter",
        ),
        (chain - 1, &json!({}), "The warm-up has "),
        (chain, &json!({}), "The warm-up has "),
        (119, &json!({}), "The warm-up has 119 days, which is less"),
        (120, &json!({}), ""),
        (120, &enough, "The opening stock of "),
    ] {
        let mut own = base.clone();
        own["warm_up_days"] = json!(warm_up);
        own["generated_stock"] = stock.clone();
        own["days"] = json!(120);
        own["generated_orders"]["sales_days"] = json!(240);
        own["generated_orders"]["orders"] = json!(12);
        let answer = check_settings(&pool, &own).await?;
        assert!(answer.can_start, "{:?}", answer.errors);
        assert_eq!(answer.longest_chain_days.map(u64::from), Some(chain));
        let found = about_the_warm_up(&answer.warnings);
        assert_eq!(
            found.len(),
            usize::from(!start.is_empty()),
            "{warm_up} {found:?}"
        );
        assert!(
            found.iter().all(|text| text.starts_with(start)),
            "{warm_up} {stock} {found:?}"
        );
    }
    // The slowest condition decides about both numbers.
    let mut slow = base.clone();
    slow["conditions"] =
        json!([{"name": "a"}, {"name": "b", "supplier_lead_time_days": {"percent": "50"}}]);
    let slow = check_settings(&pool, &slow).await?;
    assert!(slow.longest_lead_time_days > Some(lead));
    assert!(slow.longest_chain_days.map(u64::from) > Some(chain));

    // With its defaults, a seasonal run has the usual warm-up and enough stock.
    f.west.stock("spare", f.bolt, 1).await?;
    let preset = json!({"start_date": day(0), "days": 60, "trials": 1, "max_extra_days": 0,
        "start_preset": "seasonal", "orders_from": "generated",
        "policies": [{"name": "base", "display_horizon_days": DISPLAY}],
        "generated_orders": {"orders": 20, "items": 5, "peak_length_days": 21}});
    let answer = check_settings(&pool, &preset).await?;
    assert_eq!(
        (answer.warm_up_days, &answer.errors[..]),
        (Some(120), &[][..])
    );
    assert_eq!(about_the_warm_up(&answer.warnings), Vec::<&str>::new());
    // The check shows the policy that the run uses.
    let policy = &answer.policies[0]["settings"];
    assert_eq!(
        (&policy["plan_capacity"], &policy["combine_days"]),
        (&json!(true), &json!(7))
    );
    let left_out = "The run leaves out these rows of the database: 1 row of stock.";
    assert!(
        answer.warnings.contains(&left_out.to_owned()),
        "{:?}",
        answer.warnings
    );
    Ok(())
}

/// Generated orders in the conditions of a run, with whole units and losses.
#[sqlx::test(migrations = "../../migrations")]
async fn conditions_change_generated_sales_as_live_ones(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    sqlx::query("UPDATE unit_of_measure_type SET whole_units = true")
        .execute(&pool)
        .await?;
    sqlx::raw_sql(
        "UPDATE bom_operation SET operation_yield_pct=90 WHERE bom_revision_id IN
         (SELECT s.bom_revision_id FROM item_source s JOIN item i ON i.id=s.item_id WHERE i.number='test-pump');
        UPDATE bom_operation_line SET variable_consumption=true",
    )
    .execute(&pool)
    .await?;
    let mut own = generated("generated", small(json!({})));
    own["event_variants"]["random_scrap_pct"] = json!([{"low":"50","high":"150"}]);
    own["policies"][1] = json!({
        "name": "waits", "display_horizon_days": DISPLAY, "plan_capacity": false,
        "combine_days": "item", "allow_short_production": false
    });
    own["conditions"] = json!([
        {"name": "today"},
        {"name": "more", "sales_qty": {"percent": "30"}},
        {"name": "late notice", "sales_known_days": {"set": 5}}
    ]);
    let start = data(&pool, &own).await?;
    let mut stock = start.bases[0].opening.stock.iter();
    assert!(stock.all(|(_, units)| units.is_integer()));
    let (run, warnings) = simulate(&pool, &own).await?;
    let text = "Generated orders have no forecast. With Notice of sales, MRP then orders too \
                late for each lead time that is longer than the notice.";
    assert!(warnings.contains(&text.to_owned()), "{warnings:?}");
    let failed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sim_case WHERE sim_run_id = $1 AND error_message IS NOT NULL",
    )
    .bind(run)
    .fetch_one(&pool)
    .await?;
    assert_eq!(failed, 0);
    // All cases have the same lines, and only the second condition has other quantities.
    let rows: Vec<(i32, i32, i64, Decimal, bool)> = sqlx::query_as(
        "SELECT policy_number, condition_number, count(DISTINCT sales_order_line_id), sum(quantity),
                bool_and(quantity = trunc(quantity))
         FROM sim_line_result WHERE sim_run_id = $1 GROUP BY 1, 2 ORDER BY 1, 2",
    )
    .bind(run)
    .fetch_all(&pool)
    .await?;
    assert_eq!(rows.len(), 6);
    let (first, more) = (&rows[0], &rows[1]);
    assert!(rows.iter().all(|row| row.2 == first.2 && row.4));
    let share = more.3 / first.3;
    assert!((share - decimal("1.3")).abs() < decimal("0.1"), "{share}");
    for row in &rows {
        assert_eq!(row.3, if row.1 == 2 { more.3 } else { first.3 });
    }
    // Lost units and short orders exist, and the first policy reduces its orders.
    let reduced: Vec<(i32, i64)> = sqlx::query_as(
        "SELECT policy_number, sum(reduced_orders) FROM sim_result WHERE sim_run_id = $1
         GROUP BY 1 ORDER BY 1",
    )
    .bind(run)
    .fetch_all(&pool)
    .await?;
    assert!(reduced[0].1 > reduced[1].1, "{reduced:?}");
    Ok(())
}

/// The preset sets the omitted planning values of a policy. A run without one, also an old
/// one, has the system settings.
#[sqlx::test(migrations = "../../migrations")]
async fn a_preset_gives_the_policies_their_planning_values(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let policies = json!([
        {"name": "omitted"},
        {"name": "own", "plan_capacity": false, "combine_days": "item"},
        {"name": "one", "combine_days": 0}
    ]);
    let values = async |fields: Value| -> TestResult<Vec<Value>> {
        let mut document = json!({"start_date": day(0), "warm_up_days": 5, "policies": policies});
        for (name, value) in fields.as_object().into_iter().flatten() {
            document[name] = value.clone();
        }
        let run = complete_settings(&pool, parse_settings(&document)?)
            .await?
            .run;
        assert!(
            run.policies
                .iter()
                .all(|row| row.priority_policy == DEFAULT_PRIORITY_RULE)
        );
        let rows = run.policies.iter();
        Ok(rows
            .map(|row| json!([row.plan_capacity, row.combine_days]))
            .collect())
    };
    let preset = [json!([true, 7]), json!([false, "item"]), json!([true, 0])];
    let generated = json!({"orders_from": "generated"});
    assert_eq!(values(generated.clone()).await?, preset);
    let demo = json!({"orders_from": "generated", "start_preset": "demo"});
    assert_eq!(values(demo).await?, preset);
    let system = [
        json!([false, "item"]),
        json!([false, "item"]),
        json!([false, 0]),
    ];
    assert_eq!(values(json!({})).await?, system);
    assert_eq!(values(json!({"stock_from": "generated"})).await?, system);
    Ok(())
}

/// Test 27: a copy of a run draws the same orders and the same stock.
#[sqlx::test(migrations = "../../migrations")]
async fn a_copy_of_a_generated_run_has_the_same_results(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let own = json!({
        "start_date": day(0), "days": 25, "max_extra_days": 10, "trials": 1,
        "start_preset": "seasonal", "orders_from": "generated",
        "policies": [{"name": "base", "display_horizon_days": DISPLAY}],
        "generated_orders": {"orders": 20, "items": 5, "peak_length_days": 10, "peak_percent": 130}
    });
    let (run, warnings) = simulate(&pool, &own).await?;
    let record = read_record(&pool, run).await?;
    let settings = &record.settings;
    assert_eq!(
        (&settings["orders_from"], &settings["stock_from"]),
        (&json!("generated"), &json!("generated"))
    );
    assert_eq!(
        (&settings["start_preset"], &settings["warm_up_days"]),
        (&json!("seasonal"), &json!(120))
    );
    let policy = &settings["policies"][0];
    assert_eq!(
        (&policy["plan_capacity"], &policy["combine_days"]),
        (&json!(true), &json!(7))
    );
    // The copy has these values, so another system setting changes nothing.
    sqlx::query("UPDATE system_setting SET combine_days = 3, capacity_limit_pct = 50")
        .execute(&pool)
        .await?;
    let orders = &settings["generated_orders"];
    assert_eq!(
        (
            &orders["min_days"],
            &orders["sales_days"],
            &orders["peak_day"]
        ),
        (&json!(0), &json!(25), &json!(12))
    );
    assert_eq!(
        record.start_from_default(),
        json!([
            "stock_from",
            "generated_orders.min_days",
            "generated_orders.sales_days",
            "generated_orders.peak_day"
        ])
    );
    let (copy, _) = simulate(&pool, &record.start_settings()).await?;
    assert_eq!(results(&pool, copy).await?, results(&pool, run).await?);
    let again = read_record(&pool, copy).await?;
    assert_eq!(again.start_data, record.start_data);

    // A number that the user wrote tells about a small site. The number of a preset means as
    // many items as possible.
    let text = "Site test-east has only 1 item for generated orders, not 5.";
    assert!(warnings.contains(&text.to_owned()), "{warnings:?}");
    let mut preset = own.clone();
    preset["generated_orders"] =
        json!({"peak_length_days": 10, "peak_percent": 130, "load_percent": 200});
    let answer = check_settings(&pool, &preset).await?;
    assert!(
        !answer.warnings.iter().any(|text| text.contains("has only")),
        "{:?}",
        answer.warnings
    );
    Ok(())
}

/// Few orders limit the items of each site without a fault.
#[sqlx::test(migrations = "../../migrations")]
async fn fewer_lines_than_items_sell_fewer_items(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let few = |items: Value| {
        generated(
            "generated",
            json!({"orders": 2, "items": items, "min_qty": 1}),
        )
    };
    // The user leaves the items of the preset out.
    let (run, warnings) = simulate(&pool, &few(Value::Null)).await?;
    assert!(
        !warnings.iter().any(|text| text.contains("has only")),
        "{warnings:?}"
    );
    let answer = check_settings(&pool, &few(Value::Null)).await?;
    let orders = answer.orders.ok_or("orders")?;
    assert_eq!(orders.values.ok_or("values")?.items, 500);
    // The east site has only one item.
    assert_eq!(
        (orders.items, orders.lines_due_in_counted_days),
        (Some(3), Some(4))
    );
    let (same, _) = simulate(&pool, &few(json!(2))).await?;
    assert_eq!(results(&pool, same).await?, results(&pool, run).await?);
    // A site that cannot fill its lines gives the warning with the number of the lines.
    let wide = check_settings(&pool, &few(json!(9))).await?;
    let text = "Site test-east has only 1 item for generated orders, not 2.";
    let found = wide
        .warnings
        .iter()
        .filter(|text| text.contains("has only"));
    assert_eq!(found.collect::<Vec<_>>(), [text]);
    Ok(())
}

/// Test 31: data of the catalog refuses every pair of choices.
#[sqlx::test(migrations = "../../migrations")]
async fn a_setup_matrix_and_a_missing_price_refuse_every_start(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let load = json!({"orders": 14, "items": 5, "load_percent": 50});
    let pairs = [
        document(json!({})),
        document(json!({"stock_from": "generated"})),
        generated("live", small(json!({}))),
        generated("generated", small(json!({}))),
        // The hours need the costs before the first extraction.
        generated("none", load),
    ];
    sqlx::query("UPDATE item SET unit_cost = NULL WHERE id = $1")
        .bind(f.wire)
        .execute(&pool)
        .await?;
    for pair in &pairs {
        let answer = check_settings(&pool, pair).await?;
        let found: Vec<_> = answer
            .errors
            .iter()
            .map(|row| row["code"].clone())
            .collect();
        assert_eq!(found, ["cost"], "{:?}", answer.errors);
        assert!(json!(answer)["stock"]["value"].is_null());
    }
    sqlx::raw_sql(
        "INSERT INTO sched_setup_family (id, code, name) VALUES (uuidv7(), 'red', 'Red');
         INSERT INTO sched_setup_matrix (id, resource_id, from_type, to_setup_family_id, setup_s)
             SELECT uuidv7(), r.id, 'any', f.id, 60 FROM sched_resource r, sched_setup_family f",
    )
    .execute(&pool)
    .await?;
    for pair in &pairs {
        let Err(error) = begin(&pool, pair).await else {
            return Err("the setup matrix must refuse the start".into());
        };
        assert_eq!(codes(&error), ["setup_matrix"]);
    }
    Ok(())
}

/// A plan with fewer hours than the orders need gives a warning.
#[sqlx::test(migrations = "../../migrations")]
async fn a_low_capacity_limit_gives_a_warning(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let mut own = generated(
        "generated",
        json!({"orders": 14, "items": 5, "load_percent": 60}),
    );
    // The load of the drawn lines decides, and it is not exactly the wanted one.
    let answer = json!(check_settings(&pool, &own).await?);
    let real = answer["orders"]["load"]["highest_pct"]
        .as_str()
        .ok_or("a load")?;
    let real: Decimal = real.parse()?;
    assert_ne!(real, decimal("60"));
    let policy = |name: &str, plan: bool, limit: Decimal| {
        json!({"name": name, "display_horizon_days": DISPLAY, "plan_capacity": plan,
               "capacity_limit_pct": limit.to_string()})
    };
    let below = real - decimal("0.1");
    own["policies"] = json!([
        policy("low", true, below),
        policy("off", false, below),
        policy("equal", true, real)
    ]);
    let answer = check_settings(&pool, &own).await?;
    let warnings = answer.warnings.iter();
    let warnings: Vec<_> = warnings
        .filter(|text| text.contains("open hours"))
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let load = &json!(answer)["orders"]["load"]["work_centers"][0];
    let highest = load["load_pct"]
        .as_str()
        .and_then(|text| text.parse::<Decimal>().ok());
    let expected = format!(
        "Policy low plans only {} percent of the open hours, but the orders need {} percent at {}.",
        below.normalize(),
        highest.ok_or("a load")?.normalize(),
        load["work_center"].as_str().ok_or("a work center")?
    );
    assert_eq!(*warnings[0], expected);
    Ok(())
}
