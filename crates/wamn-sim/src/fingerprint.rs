//! Checksums of the data that a simulation starts with.
//!
//! Two simulations with equal checksums started with the same data. Any change of
//! a row counts, also of a name.

use serde_json::Value;
use sqlx::PgConnection;

/// The parts of the data with their tables.
///
/// Statuses, types and names are a part of the catalog. The settings of a run
/// already contain the system settings that it uses, so `system_setting` is in no part.
const PARTS: &[(&str, &[&str])] = &[
    (
        "catalog",
        &[
            "bom",
            "bom_item",
            "bom_operation",
            "bom_operation_line",
            "bom_operation_line_status",
            "bom_operation_line_type",
            "bom_operation_status",
            "bom_operation_type",
            "bom_revision",
            "bom_revision_status",
            "bom_site",
            "bom_status",
            "bom_type",
            "calendar",
            "calendar_exception",
            "customer",
            "customer_status",
            "customer_type",
            "demand_pool",
            "demand_pool_status",
            "demand_pool_type",
            "employee",
            "equipment",
            "item",
            "item_planning_policy",
            "item_source",
            "item_status",
            "item_type",
            "location",
            "location_calendar",
            "location_status",
            "location_type",
            "operation_requirement",
            "sched_bom_operation_policy",
            "sched_bom_operation_req_capability",
            "sched_bom_operation_resource_req",
            "sched_capability",
            "sched_resource",
            "sched_resource_capability",
            "sched_resource_group",
            "sched_resource_group_member",
            "sched_setup_family",
            "sched_setup_matrix",
            "sched_site_policy",
            "shift_calendar",
            "shift_calendar_exception",
            "shift_calendar_window",
            "subsidiary",
            "subsidiary_status",
            "unit_of_measure",
            "unit_of_measure_type",
            "vendor",
            "vendor_calendar",
            "vendor_status",
            "vendor_type",
            "work_center",
            "work_center_shift_calendar",
            "work_center_status",
            "work_center_type",
        ],
    ),
    (
        "stock",
        &[
            "allocation",
            "allocation_line",
            "allocation_line_status",
            "allocation_status",
            "allocation_type",
            "inventory",
            "inventory_status",
            "inventory_type",
            "lot",
            "lot_status",
        ],
    ),
    (
        "purchases",
        &[
            "purchase_order",
            "purchase_order_line",
            "purchase_order_line_release",
            "purchase_order_line_release_status",
            "purchase_order_line_release_type",
            "purchase_order_line_status",
            "purchase_order_status",
            "purchase_order_type",
            "receipt",
            "receipt_line",
            "receipt_line_status",
            "receipt_status",
            "receipt_type",
        ],
    ),
    (
        "sales",
        &[
            "demand_forecast",
            "sales_order",
            "sales_order_line",
            "sales_order_line_release",
            "sales_order_line_release_status",
            "sales_order_line_release_type",
            "sales_order_line_status",
            "sales_order_status",
            "sales_order_type",
        ],
    ),
];

/// Calculates one checksum for each part of the data, as a JSON object.
///
/// Call this at the end of a transaction. It changes the format of times for the
/// rest of it, because the text of a time depends on the session.
pub(crate) async fn fingerprint(db: &mut PgConnection) -> sqlx::Result<Value> {
    sqlx::query(
        "SELECT set_config('TimeZone', 'UTC', true), set_config('DateStyle', 'ISO, YMD', true)",
    )
    .execute(&mut *db)
    .await?;
    let mut parts = serde_json::Map::new();
    for (part, tables) in PARTS {
        // The names are constants of this file.
        let rows = tables.iter().map(|table| {
            format!("SELECT md5('{table}' || t::text) COLLATE \"C\" AS row FROM {table} t")
        });
        let rows = rows.collect::<Vec<_>>().join(" UNION ALL ");
        let checksum: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT md5(coalesce(string_agg(row, '' ORDER BY row), '')) FROM ({rows}) r"
        )))
        .fetch_one(&mut *db)
        .await?;
        parts.insert((*part).to_owned(), checksum.into());
    }
    Ok(Value::Object(parts))
}

/// Returns every table of a part, for a test that no table is forgotten.
#[cfg(feature = "test-util")]
pub fn tables() -> impl Iterator<Item = &'static str> {
    PARTS.iter().flat_map(|(_, tables)| tables.iter().copied())
}
