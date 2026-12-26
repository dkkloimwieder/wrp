use std::collections::BTreeMap;

use anyhow::Result;
use sqlx::PgPool;

/// Tables that a clear changes with their own statements or never changes. A new table with
/// orders, stock, items or results does not belong here, but into `src/clear/tables.rs`.
const OTHER_TABLES: &str = "
    _sqlx_migrations system_setting subsidiary demand_pool operation_requirement
    mrp_run mrp_planning_control sched_run sched_planning_control
    allocation_line_status allocation_status allocation_type
    bom_operation_line_status bom_operation_line_type bom_operation_status bom_operation_type
    bom_revision_status bom_status bom_type customer_status customer_type
    demand_pool_status demand_pool_type inventory_status inventory_type item_status item_type
    location_status location_type lot_status
    purchase_order_line_release_status purchase_order_line_release_type
    purchase_order_line_status purchase_order_status purchase_order_type
    receipt_line_status receipt_status receipt_type
    sales_order_line_release_status sales_order_line_release_type
    sales_order_line_status sales_order_status sales_order_type subsidiary_status
    transfer_order_line_status transfer_order_status transfer_order_type
    vendor_status vendor_type work_center_status work_center_type
    work_order_operation_line_status work_order_operation_line_type
    work_order_operation_status work_order_operation_type work_order_status work_order_type
";

// Test 1 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn each_table_has_one_place_in_the_clear(pool: PgPool) -> Result<()> {
    let mut places = BTreeMap::<String, u32>::new();
    let named = wamn_planning_api::clear_groups();
    let named = named.iter().flat_map(|(_, tables)| tables.iter().copied());
    for table in named.chain(OTHER_TABLES.split_whitespace()) {
        *places.entry(table.to_owned()).or_default() += 1;
    }
    let several: Vec<_> = places.iter().filter(|(_, count)| **count > 1).collect();
    assert!(several.is_empty(), "more than one place: {several:?}");
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT relname::text FROM pg_class
         WHERE relkind IN ('r', 'p') AND relnamespace = 'public'::regnamespace",
    )
    .fetch_all(&pool)
    .await?;
    let without: Vec<_> = tables.iter().filter(|t| !places.contains_key(*t)).collect();
    assert!(
        without.is_empty(),
        "add these tables to crates/wamn-planning-api/src/clear/tables.rs: {without:?}"
    );
    places.retain(|table, _| !tables.contains(table));
    assert!(places.is_empty(), "no such table: {places:?}");
    Ok(())
}

/// The results are always empty when the keys are checked, so they need no index.
const RESULTS: &str = "^(sim_.*|mrp_(planned_order.*|supply|requirement|pegging|action_message)\
    |sched_(order|transfer|sale|operation_schedule))$";

// Test 3 of the design. A partial index counts only if it has every row with a key.
#[sqlx::test(migrations = "../../migrations")]
async fn each_key_to_an_order_has_an_index(pool: PgPool) -> Result<()> {
    let orders = wamn_planning_api::clear_groups();
    let orders = orders
        .iter()
        .filter(|(group, _)| ["orders", "stock"].contains(group));
    let orders: Vec<_> = orders
        .flat_map(|(_, tables)| tables.iter().copied())
        .collect();
    let missing: Vec<String> = sqlx::query_scalar(
        "SELECT format('%s of %s', c.conname, c.conrelid::regclass) FROM pg_constraint c
         WHERE c.contype = 'f' AND c.confrelid::regclass::text = ANY($1)
           AND c.conrelid::regclass::text !~ $2
           AND NOT EXISTS (
               SELECT FROM pg_index i WHERE i.indrelid = c.conrelid
                  AND i.indkey[0] = ANY(c.conkey)
                  AND (i.indpred IS NULL OR pg_get_expr(i.indpred, i.indrelid) = format(
                      '(%I IS NOT NULL)',
                      (SELECT attname FROM pg_attribute
                       WHERE attrelid = i.indrelid AND attnum = i.indkey[0]))))
         ORDER BY 1",
    )
    .bind(&orders)
    .bind(RESULTS)
    .fetch_all(&pool)
    .await?;
    assert!(missing.is_empty(), "no index for {missing:?}");
    Ok(())
}
