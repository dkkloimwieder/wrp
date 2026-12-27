//! Checksums of the data that a simulation starts with.
//!
//! Two simulations with equal checksums started with the same data. Any change of
//! a row counts, also of a name.

use serde_json::Value;
use sim_core::input::StartData;
use sim_core::settings::StockFrom;
use sqlx::PgConnection;

use crate::given::GivenOrders;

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
            "vendor_performance",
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
    (
        "open_orders",
        &[
            "mrp_firm_planned_order",
            "mrp_firm_planned_order_line",
            "sched_order",
            "sched_operation_schedule",
            "sched_resource_booking",
            "production_execution",
            "production_execution_operation",
            "transfer_order",
            "transfer_order_line",
            "transfer_order_line_status",
            "transfer_order_status",
            "transfer_order_type",
            "work_order",
            "work_order_operation",
            "work_order_operation_line",
            "work_order_operation_line_status",
            "work_order_operation_line_type",
            "work_order_operation_status",
            "work_order_operation_type",
            "work_order_status",
            "work_order_type",
        ],
    ),
];

/// The tables with the reservations, which a run with generated orders leaves out.
const RESERVATIONS: [&str; 2] = ["allocation", "allocation_line"];

/// Calculates one checksum for each part of the data, as a JSON object.
///
/// Call this at the end of a transaction. It changes the format of times for the
/// rest of it, because the text of a time depends on the session.
///
/// Rows that a choice of the run replaces do not count. Generated rows count in their place,
/// so two runs with the same catalog and the same settings have equal checksums.
pub(crate) async fn fingerprint(
    db: &mut PgConnection,
    data: &StartData,
    orders: Option<&GivenOrders>,
) -> sqlx::Result<Value> {
    sqlx::query(
        "SELECT set_config('TimeZone', 'UTC', true), set_config('DateStyle', 'ISO, YMD', true)",
    )
    .execute(&mut *db)
    .await?;
    let mut parts = serde_json::Map::new();
    for (part, tables) in PARTS {
        let given = match *part {
            "stock" => stock(data),
            "purchases" | "open_orders" => orders.map(|_| Vec::new()),
            "sales" => orders.map(sales),
            _ => None,
        };
        if let Some(rows) = given {
            let checksum: String = sqlx::query_scalar(
                "SELECT md5(coalesce(string_agg(row, '' ORDER BY row), ''))
                 FROM (SELECT md5(t) COLLATE \"C\" AS row FROM unnest($1::text[]) t) r",
            )
            .bind(rows)
            .fetch_one(&mut *db)
            .await?;
            parts.insert((*part).to_owned(), checksum.into());
            continue;
        }
        // Without live orders, no reservation of the live stock counts.
        let used = tables
            .iter()
            .filter(|table| orders.is_none() || !RESERVATIONS.contains(table));
        // The names are constants of this file.
        let rows = used.map(|table| {
            let filter = if matches!(*table, "sched_order" | "sched_operation_schedule" | "sched_resource_booking") {
                " WHERE t.sched_run_id = (SELECT authoritative_run_id FROM sched_planning_control WHERE singleton_key AND to_regclass('pg_temp.work_order') IS NULL)"
            } else { "" };
            format!("SELECT md5('{table}' || t::text) COLLATE \"C\" AS row FROM {table} t{filter}")
        });
        let mut rows = rows.collect::<Vec<_>>().join(" UNION ALL ");
        if *part == "catalog" {
            rows.push_str(" UNION ALL SELECT md5('supply_links' || $1::text) COLLATE \"C\"");
        }
        let query = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT md5(coalesce(string_agg(row, '' ORDER BY row), '')) FROM ({rows}) r"
        )));
        let query = if *part == "catalog" {
            let links = data
                .settings
                .policies
                .iter()
                .map(|p| p.supply_links.code())
                .collect::<Vec<_>>();
            query.bind(links.join(","))
        } else {
            query
        };
        let checksum: String = query.fetch_one(&mut *db).await?;
        parts.insert((*part).to_owned(), checksum.into());
    }
    Ok(Value::Object(parts))
}

/// Returns the rows of a stock that is in no table.
fn stock(data: &StartData) -> Option<Vec<String>> {
    // The table of the stock has the rows of a data set too.
    if matches!(
        data.settings.effective_stock_from(),
        StockFrom::Live | StockFrom::DataSet
    ) {
        return None;
    }
    // Every extraction has the same stock.
    let rows = data.bases.first().into_iter();
    let rows = rows.flat_map(|base| &base.opening.stock);
    let texts = rows.map(|(node, units)| {
        let (item, site) = (&node.item_id.0, &node.site_location_id.0);
        let pool = &node.demand_pool_id.0;
        format!("{item} {site} {pool} {}", units.normalize())
    });
    Some(texts.collect())
}

/// Returns the sales lines that are in no table.
///
/// The key of a line contains its numbers, its item, its date and its quantity.
fn sales(orders: &GivenOrders) -> Vec<String> {
    let lines = orders.owners.iter().map(|(line, owner)| {
        let (order, customer) = (&owner.sales_order_id.0, &owner.customer_id.0);
        format!("{} {order} {customer}", line.0)
    });
    lines.collect()
}

/// Returns every table of a part, for a test that no table is forgotten.
#[cfg(feature = "test-util")]
pub fn tables() -> impl Iterator<Item = &'static str> {
    PARTS.iter().flat_map(|(_, tables)| tables.iter().copied())
}
