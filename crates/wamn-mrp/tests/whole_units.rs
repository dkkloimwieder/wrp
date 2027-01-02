//! Stored quantities of items with whole units.

mod common;

use std::collections::BTreeSet;

use common::allocation::{Demand, Supply};
use common::{Fixture, at, snapshot_at};
use mrp_core::fixture::day;
use rust_decimal::Decimal;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;
use wamn_mrp::ops::{Consumption, PostBuild, ReceivePoLine, post_build, receive_po_line};
use wamn_mrp::whole_units::{self, Fraction, fractions};
use wamn_mrp::{
    ExtractOptions, RunOptions, RunType, convert_firm_planned_order, firm_planned_order, run,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Numeric columns of the base tables that are no quantity of an item in stock units.
const LEFT_OUT: &[(&str, &str)] = &[
    ("bom_operation", "run_rate"),
    ("bom_operation", "setup_time"),
    ("bom_operation_line", "quantity_per_unit"),
    ("bom_operation_line", "component_yield_pct"),
    ("item", "unit_cost"),
    ("item", "weight"),
    ("item_source", "days_late_high"),
    ("item_source", "days_late_likely"),
    ("item_source", "days_late_low"),
    ("item_source", "on_time_pct"),
    ("item_source", "unit_cost"),
    ("bom_operation", "operation_yield_pct"),
    ("work_order_operation", "operation_yield_pct"),
    ("item_standard_cost", "labor_cost"),
    ("item_standard_cost", "material_cost"),
    ("item_standard_cost", "overhead_cost"),
    ("item_standard_cost", "total_cost"),
    ("mrp_firm_operation", "operation_yield_pct"),
    ("mrp_firm_operation", "input_pct"),
    ("mrp_firm_planned_order_line", "component_yield_pct"),
    ("mrp_firm_planned_order_line", "ratio_numerator"),
    ("mrp_firm_planned_order_line", "ratio_denominator"),
    ("purchase_order_line", "unit_price"),
    ("sales_order_line", "unit_price"),
    ("system_setting", "capacity_limit_pct"),
    ("system_setting", "holding_cost_pct"),
    ("unit_of_measure", "conversion_rate"),
    ("vendor_performance", "days_late_high"),
    ("vendor_performance", "days_late_likely"),
    ("vendor_performance", "days_late_low"),
    ("vendor_performance", "on_time_pct"),
    ("work_center", "capacity_limit_pct"),
    ("work_center", "labor_rate"),
    ("work_center", "overhead_rate"),
    ("work_order_operation", "run_rate"),
    ("work_order_operation", "setup_time"),
    // Like the quantity of a BOM line, this is the need before the allowance.
    ("work_order_operation_line", "expected_quantity"),
    ("work_order_operation_line", "quantity_per_unit"),
    ("work_order_operation_line", "ratio_numerator"),
    ("work_order_operation_line", "ratio_denominator"),
    ("work_order_operation_line", "component_yield_pct"),
];

fn dec(text: &str) -> Decimal {
    Decimal::from_str_exact(text).unwrap_or_default()
}

async fn set_whole_units(pool: &PgPool, whole: bool) -> sqlx::Result<()> {
    sqlx::query("UPDATE unit_of_measure_type SET whole_units = $1")
        .bind(whole)
        .execute(pool)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_numeric_column_is_checked_or_left_out_on_purpose(pool: PgPool) -> TestResult {
    let stored: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.table_name::text, c.column_name::text
         FROM information_schema.columns c JOIN information_schema.tables t
           USING (table_schema, table_name)
         WHERE c.table_schema = 'public' AND t.table_type = 'BASE TABLE' AND c.data_type = 'numeric'",
    )
    .fetch_all(&pool)
    .await?;
    let stored: BTreeSet<_> = stored
        .iter()
        .map(|(table, column)| (table.as_str(), column.as_str()))
        // Only the engines write these tables. A firm order lives on after its run.
        .filter(|(table, _)| {
            let output = ["mrp_", "sched_", "sim_"]
                .iter()
                .any(|p| table.starts_with(p));
            !output || table.starts_with("mrp_firm_")
        })
        .collect();
    let checked: BTreeSet<_> = whole_units::columns().collect();
    let left_out: BTreeSet<_> = LEFT_OUT.iter().copied().collect();
    assert_eq!(checked.len(), whole_units::columns().count());
    assert!(checked.is_disjoint(&left_out));
    let known: BTreeSet<_> = checked.union(&left_out).copied().collect();
    assert_eq!(known, stored);
    Ok(())
}

// Every quantity is in units of each, except for the forecast in cases.
async fn records(pool: &PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let gear = f.item("gear").await?;
    let pump = f.item("pump").await?;
    let bom = f.bom("pump-bom", pump).await?;
    let source = f.make(pump, bom, 1).await?;
    let other = f.site("other", f.site.subsidiary, 127).await?;
    let po = f.purchase_order("PO").await?;
    let line = f.purchase_line(po, 1, gear, dec("2.5"), 0, 2).await?;
    let release = f.purchase_release(line, 1, dec("1.5"), 2).await?;
    receive_po_line(
        pool,
        ReceivePoLine {
            line_id: line,
            release_id: Some(release),
            quantity: dec("0.5"),
            uom_id: f.uom,
            location_id: f.site.bin,
            inspection: false,
            receipt_at: at(1),
        },
    )
    .await?;
    let so = f.sales_order("SO").await?;
    let sale = f.sales_line(so, 1, pump, dec("3.5"), dec("0.5"), 5).await?;
    f.sales_release(sale, 1, dec("1.5"), 5).await?;
    let to = f.transfer_order("TO", other.id, 1, 3).await?;
    f.transfer_line(to, 1, gear, dec("3.5"), dec("2.5"), dec("1.5"))
        .await?;
    let job = f
        .work_order("WO", pump, dec("4.5"), dec("0.5"), 0, 4)
        .await?;
    f.work_order_input(
        job,
        1,
        gear,
        dec("4.08"),
        dec("0.25"),
        Decimal::new(98_039_216, 6),
    )
    .await?;
    let allocation = f.allocation("lock").await?;
    let lock = f
        .lock(
            allocation,
            1,
            pump,
            Supply::Work(job.id),
            Demand::Sales(sale, None),
            dec("1.5"),
        )
        .await?;
    let mut cases = f.clone();
    cases.uom = f.case;
    cases.forecast(gear, "baseline", dec("0.3"), 9).await?;
    sqlx::query("UPDATE work_order SET start_qty = 6.5, scrapped_quantity = 1.5")
        .execute(pool)
        .await?;
    sqlx::query("UPDATE work_order_operation SET scrapped_quantity = 1.5")
        .execute(pool)
        .await?;
    sqlx::query("UPDATE allocation_line SET consumed_quantity = 0.5 WHERE id = $1")
        .bind(lock)
        .execute(pool)
        .await?;
    sqlx::query(
        "UPDATE item_planning_policy SET fixed_order_qty = 1.5, safety_stock_qty = 2.5,
                reorder_point_qty = 3.5, max_stock_qty = 4.5 WHERE item_id = $1",
    )
    .bind(gear)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE item_source SET min_order_qty = 1.5, max_order_qty = 7.5, order_multiple = 0.5,
                standard_lot_qty = 2.5 WHERE id = $1",
    )
    .bind(source)
    .execute(pool)
    .await?;
    sqlx::query(
        "WITH execution AS (
             INSERT INTO production_execution (number, site_location_id) VALUES ('EX', $1) RETURNING id
         )
         INSERT INTO production_execution_operation
             (production_execution_id, line_number, number, work_order_operation_id,
              work_center_id, completed_quantity)
         SELECT id, 1, 'EX-1', $2, $3, 1.25 FROM execution",
    )
    .bind(f.site.id)
    .bind(job.operation)
    .bind(f.site.work_center)
    .execute(pool)
    .await?;
    sqlx::query(
        "WITH firm AS (
             INSERT INTO mrp_firm_planned_order
                 (id, origin_run_id, origin_planned_order_id, item_id, site_location_id,
                  demand_pool_id, item_source_id, order_type, bom_id, bom_revision_id, quantity,
                  start_qty, release_date, receipt_date, available_date)
             VALUES (uuidv7(), uuidv7(), uuidv7(), $1, $2, $3, $4, 'work', $5, $6, 9.5, 10.5, $7, $7, $7)
             RETURNING id
         )
         INSERT INTO mrp_firm_planned_order_line
             (id, firm_planned_order_id, line_number, line_type, item_id, site_location_id,
              demand_pool_id, quantity, need_date)
         SELECT uuidv7(), id, 1, 'component', $8, $2, $3, 4.07, $7 FROM firm",
    )
    .bind(pump)
    .bind(f.site.id)
    .bind(f.demand_pool)
    .bind(source)
    .bind(bom.id)
    .bind(bom.revision)
    .bind(day(3))
    .bind(gear)
    .execute(pool)
    .await?;
    Ok(())
}

fn text(found: &Fraction) -> String {
    let Fraction {
        table,
        column,
        quantity,
        ..
    } = found;
    format!("{table}.{column} {quantity}: {found}")
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_quantity_with_a_fraction_is_found_with_its_record(pool: PgPool) -> TestResult {
    records(&pool).await?;
    let mut db = pool.acquire().await?;
    assert_eq!(fractions(&mut db, None).await?, []);
    set_whole_units(&pool, true).await?;
    let found = fractions(&mut db, None).await?;
    let columns: Vec<_> = found.iter().map(|f| (f.table, f.column)).collect();
    // Each column has one fraction, in the order of the list.
    assert_eq!(columns, whole_units::columns().collect::<Vec<_>>());
    assert!(found.iter().all(|f| f.counts));
    let firm: Uuid = sqlx::query_scalar("SELECT id FROM mrp_firm_planned_order")
        .fetch_one(&pool)
        .await?;
    let gear = "but item test-gear has whole units.";
    let pump = "but item test-pump has whole units.";
    let each = |record: &str, quantity: &str, item: &str| {
        format!("{quantity}: {record} has {quantity} test-units-each, {item}")
    };
    let expected = [
        (
            "item_planning_policy.fixed_order_qty",
            each("test-gear at test-site", "1.5", gear),
        ),
        (
            "item_planning_policy.safety_stock_qty",
            each("test-gear at test-site", "2.5", gear),
        ),
        (
            "item_planning_policy.reorder_point_qty",
            each("test-gear at test-site", "3.5", gear),
        ),
        (
            "item_planning_policy.max_stock_qty",
            each("test-gear at test-site", "4.5", gear),
        ),
        (
            "item_source.min_order_qty",
            each("test-pump at test-site", "1.5", pump),
        ),
        (
            "item_source.max_order_qty",
            each("test-pump at test-site", "7.5", pump),
        ),
        (
            "item_source.order_multiple",
            each("test-pump at test-site", "0.5", pump),
        ),
        (
            "item_source.standard_lot_qty",
            each("test-pump at test-site", "2.5", pump),
        ),
        (
            "purchase_order_line.ordered_quantity",
            each("test-PO-1", "2.5", gear),
        ),
        (
            "purchase_order_line.received_quantity",
            each("test-PO-1", "0.5", gear),
        ),
        (
            "purchase_order_line_release.quantity",
            each("test-PO-1-1", "1.5", gear),
        ),
    ];
    for (found, (column, refusal)) in found.iter().zip(expected) {
        assert_eq!(text(found), format!("{column} {refusal}"));
    }
    let find = |table: &str| {
        let found = found.iter().find(|f| f.table == table);
        found.map(ToString::to_string).unwrap_or_default()
    };
    assert_eq!(
        find("demand_forecast"),
        format!(
            "Forecast test-gear at test-site for {} has 0.3 test-units-case, \
             which is 3.6 test-units-each, {gear}",
            day(9)
        )
    );
    assert_eq!(
        find("production_execution_operation"),
        format!("EX-1 has 1.25 test-units-each, {pump}")
    );
    assert_eq!(
        find("mrp_firm_planned_order_line"),
        format!("Line 1 of firm planned order {firm} has 4.07 test-units-each, {gear}")
    );
    let first: Vec<_> = found.iter().take(2).collect();
    assert_eq!(
        whole_units::describe(&first),
        "2 stored quantities of items with whole units have fractions: test-gear at test-site (fixed_order_qty 1.5 \
         test-units-each) and test-gear at test-site (safety_stock_qty 2.5 test-units-each). \
         Correct them first."
    );
    // The IDs lead from the row to its order, unit, item and type.
    let release = found
        .iter()
        .find(|f| f.table == "purchase_order_line_release")
        .map(|f| f.links.iter().map(|l| l.table).collect::<Vec<_>>());
    assert_eq!(
        release.as_deref(),
        Some(
            &[
                "purchase_order_line_release",
                "purchase_order_line",
                "purchase_order",
                "unit_of_measure",
                "item",
                "unit_of_measure_type"
            ][..]
        )
    );
    Ok(())
}

async fn unread(db: &mut PgConnection) -> TestResult<Vec<(&'static str, &'static str)>> {
    let found = fractions(db, None).await?;
    let rows = found.iter().filter(|f| !f.counts);
    Ok(rows.map(|f| (f.table, f.column)).collect())
}

#[sqlx::test(migrations = "../../migrations")]
async fn finished_records_do_not_count(pool: PgPool) -> TestResult {
    records(&pool).await?;
    set_whole_units(&pool, true).await?;
    let purchase = [
        ("purchase_order_line", "ordered_quantity"),
        ("purchase_order_line", "received_quantity"),
        ("purchase_order_line_release", "quantity"),
        ("receipt_line", "received_quantity"),
    ];
    let transfer = [
        ("transfer_order_line", "quantity"),
        ("transfer_order_line", "fulfilled_quantity"),
        ("transfer_order_line", "received_quantity"),
    ];
    let job = [
        ("work_order", "quantity"),
        ("work_order", "start_qty"),
        ("work_order", "built_quantity"),
        ("work_order", "scrapped_quantity"),
        ("work_order_operation", "quantity"),
        ("work_order_operation", "scrapped_quantity"),
        ("work_order_operation_line", "consumed_quantity"),
        ("production_execution_operation", "completed_quantity"),
    ];
    let lock = [
        ("allocation_line", "quantity"),
        ("allocation_line", "consumed_quantity"),
    ];
    let firm = [
        ("mrp_firm_planned_order", "quantity"),
        ("mrp_firm_planned_order", "start_qty"),
        ("mrp_firm_planned_order_line", "quantity"),
    ];
    // Shipped units use up the forecast, so they and their release still count.
    let sale = [("sales_order_line", "ordered_quantity")];
    let sale_release = [("sales_order_line_release", "quantity")];
    for (table, code, expected) in [
        ("purchase_order_line", "closed", &purchase[..]),
        ("purchase_order", "cancelled", &purchase),
        ("purchase_order_line_release", "closed", &[]),
        ("purchase_order_line_release", "cancelled", &purchase[2..3]),
        ("receipt_line", "draft", &[]),
        ("receipt_line", "cancelled", &purchase[3..]),
        ("receipt", "draft", &[]),
        ("receipt", "cancelled", &purchase[3..]),
        ("sales_order_line", "closed", &sale),
        ("sales_order", "cancelled", &sale),
        ("sales_order_line_release", "closed", &[]),
        ("sales_order_line_release", "cancelled", &sale_release),
        ("transfer_order_line", "closed", &transfer),
        ("transfer_order", "cancelled", &transfer),
        ("work_order", "closed", &job),
        ("work_order", "cancelled", &job),
        ("work_order", "draft", &[]),
        ("work_order_operation", "closed", &[]),
        ("inventory", "consumed", &[("inventory", "quantity")]),
        ("inventory", "defective", &[]),
        ("allocation_line", "closed", &lock),
        ("allocation", "cancelled", &lock),
    ] {
        let mut tx = pool.begin().await?;
        let sql = format!(
            "UPDATE {table} SET status_id = (SELECT id FROM {table}_status WHERE code = '{code}')"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await?;
        assert_eq!(unread(&mut tx).await?, expected, "{table} {code}");
        tx.rollback().await?;
    }
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE mrp_firm_planned_order SET status = 'cancelled'")
        .execute(&mut *tx)
        .await?;
    assert_eq!(unread(&mut tx).await?, firm);
    tx.rollback().await?;
    // Without shipped units, the release ends with its line.
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE sales_order_line SET fulfilled_quantity = 0, status_id =
             (SELECT id FROM sales_order_line_status WHERE code = 'closed')",
    )
    .execute(&mut *tx)
    .await?;
    let expected = [sale[0], ("sales_order_line_release", "quantity")];
    assert_eq!(unread(&mut tx).await?, expected);
    tx.rollback().await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn whole_items_stay_whole_from_the_plan_to_the_build(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    set_whole_units(&pool, true).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    f.buy(motor, 1).await?;
    let bom = f.bom("pump-bom", pump).await?;
    f.component(bom, 1, motor, 1, Decimal::new(98_039_216, 6))
        .await?;
    f.make(pump, bom, 3).await?;
    f.sales_line(f.sales_order("sale").await?, 1, pump, 4, 0, 10)
        .await?;
    let options = RunOptions {
        extract: ExtractOptions::new(snapshot_at()),
        run_type: RunType::Authoritative,
        snapshot_uri: None,
    };
    let run_id = run(&pool, &options).await?.run_id;
    let orders: Vec<(Uuid, Uuid, Decimal, Decimal)> = sqlx::query_as(
        "SELECT id, item_id, quantity, start_qty FROM mrp_planned_order WHERE mrp_run_id = $1",
    )
    .bind(run_id)
    .fetch_all(&pool)
    .await?;
    let quantity = |item| {
        let mut rows = orders.iter().filter(|row| row.1 == item);
        (rows.next().map(|row| (row.2, row.3)), rows.next())
    };
    assert_eq!(quantity(pump), (Some((4.into(), 4.into())), None));
    assert_eq!(quantity(motor), (Some((5.into(), 5.into())), None));
    for (id, ..) in &orders {
        let firm = firm_planned_order(&pool, *id).await?.id;
        convert_firm_planned_order(&pool, firm).await?;
    }
    let line: Uuid = sqlx::query_scalar("SELECT id FROM purchase_order_line")
        .fetch_one(&pool)
        .await?;
    let receipt = ReceivePoLine {
        line_id: line,
        release_id: None,
        quantity: 5.into(),
        uom_id: f.uom,
        location_id: f.site.bin,
        inspection: false,
        receipt_at: at(1),
    };
    let motors = receive_po_line(&pool, receipt).await?.inventory_id;
    let (job, input): (Uuid, Uuid) = sqlx::query_as(
        "SELECT o.work_order_id, l.id FROM work_order_operation_line l
         JOIN work_order_operation o ON o.id = l.work_order_operation_id
         JOIN work_order_operation_line_type t ON t.id = l.type_id AND t.code = 'input'",
    )
    .fetch_one(&pool)
    .await?;
    let build = PostBuild {
        work_order_id: job,
        completed_quantity: 4.into(),
        uom_id: f.uom,
        location_id: f.site.bin,
        completed_at: at(2),
        consumptions: vec![Consumption {
            input_line_id: input,
            inventory_id: motors,
            quantity: 5.into(),
            uom_id: f.uom,
        }],
    };
    post_build(&pool, build).await?;
    let mut db = pool.acquire().await?;
    assert_eq!(fractions(&mut db, None).await?, []);
    let stored: Vec<(Decimal, Decimal, Decimal)> = sqlx::query_as(
        "SELECT w.quantity, w.built_quantity, l.consumed_quantity FROM work_order w
         JOIN work_order_operation o ON o.work_order_id = w.id
         JOIN work_order_operation_line l ON l.work_order_operation_id = o.id AND l.id = $1",
    )
    .bind(input)
    .fetch_all(&pool)
    .await?;
    assert_eq!(stored, [(4.into(), 4.into(), 5.into())]);
    Ok(())
}
