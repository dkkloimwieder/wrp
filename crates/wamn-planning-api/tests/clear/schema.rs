use anyhow::Result;
use sqlx::PgPool;

/// Tables whose rows a clear of orders deletes one by one.
const ORDER_TABLES: [&str; 26] = [
    "allocation",
    "allocation_line",
    "receipt",
    "receipt_line",
    "production_execution",
    "production_execution_operation",
    "sales_order",
    "sales_order_line",
    "sales_order_line_release",
    "demand_forecast",
    "purchase_order",
    "purchase_order_line",
    "purchase_order_line_release",
    "transfer_order",
    "transfer_order_line",
    "mrp_firm_planned_order",
    "mrp_firm_planned_order_line",
    "mrp_firm_planned_order_load",
    "work_order",
    "work_order_operation",
    "work_order_operation_line",
    "sched_work_order_operation_policy",
    "sched_work_order_operation_resource_req",
    "sched_work_order_operation_req_capability",
    "inventory",
    "lot",
];

/// The results are always empty when the keys are checked, so they need no index.
const RESULTS: &str = "^(sim_.*|mrp_(planned_order.*|supply|requirement|pegging|action_message)\
    |sched_(order|transfer|sale|operation_schedule))$";

// Test 3 of the design. A partial index counts only if it has every row with a key.
#[sqlx::test(migrations = "../../migrations")]
async fn each_key_to_an_order_has_an_index(pool: PgPool) -> Result<()> {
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
    .bind(ORDER_TABLES)
    .bind(RESULTS)
    .fetch_all(&pool)
    .await?;
    assert!(missing.is_empty(), "no index for {missing:?}");
    Ok(())
}
