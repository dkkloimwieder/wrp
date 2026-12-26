//! The tables that a clear empties, by group.
//!
//! A new table with orders, stock, items or results belongs into one of these lists. A test
//! compares them with the database and fails for a table without a place.

use crate::tables::{MRP_RESULTS, SCHEDULING_DETAILS, SCHEDULING_RESULTS};

/// Orders of all types with everything that names only them.
const ORDERS: &[&str] = &[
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
];

const STOCK: &[&str] = &["inventory", "lot"];

/// Each table with results of a simulation, and its header.
const SIMULATIONS: &[&str] = &[
    "sim_run",
    "sim_case",
    "sim_result",
    "sim_item_cost",
    "sim_daily",
    "sim_site_daily",
    "sim_line_result",
    "sim_item_stock",
    "sim_item_daily",
    "sim_center_daily",
];

const ITEMS: &[&str] = &[
    "item_source",
    "item",
    "item_planning_policy",
    "item_standard_cost",
    "bom",
    "bom_item",
    "bom_site",
    "bom_revision",
    "bom_operation",
    "bom_operation_line",
    "sched_bom_operation_policy",
    "sched_bom_operation_resource_req",
    "sched_bom_operation_req_capability",
];

/// Sites, units, partners, work centers and their stations.
const BASE: &[&str] = &[
    "location",
    "unit_of_measure_type",
    "unit_of_measure",
    "work_center",
    "shift_calendar",
    "shift_calendar_window",
    "shift_calendar_exception",
    "work_center_shift_calendar",
    "vendor",
    "customer",
    "calendar",
    "calendar_exception",
    "location_calendar",
    "vendor_calendar",
    "employee",
    "equipment",
    "sched_site_policy",
    "sched_resource",
    "sched_resource_group",
    "sched_resource_group_member",
    "sched_capability",
    "sched_resource_capability",
    "sched_setup_family",
    "sched_setup_matrix",
];

/// Results of all MRP runs and schedules.
pub(super) const PLANS: &[&[&str]] = &[MRP_RESULTS, SCHEDULING_RESULTS, SCHEDULING_DETAILS];

/// The groups that a clear of orders empties completely if the simulations go too.
///
/// The file `delete.sql` deletes the orders and the stock by rows.
pub(super) const WITH_SIMULATIONS: &[&[&str]] = &[
    MRP_RESULTS,
    SCHEDULING_RESULTS,
    SCHEDULING_DETAILS,
    SIMULATIONS,
];

/// The groups of a clear of all items.
pub(super) const WITH_ITEMS: &[&[&str]] = &[
    MRP_RESULTS,
    SCHEDULING_RESULTS,
    SCHEDULING_DETAILS,
    ORDERS,
    STOCK,
    SIMULATIONS,
    ITEMS,
];

/// The groups of a total reset.
pub(super) const EVERYTHING: &[&[&str]] = &[
    MRP_RESULTS,
    SCHEDULING_RESULTS,
    SCHEDULING_DETAILS,
    ORDERS,
    STOCK,
    SIMULATIONS,
    ITEMS,
    BASE,
];

/// Returns the statement that empties all tables of these groups at once.
///
/// It has no CASCADE, so PostgreSQL refuses it if another table names one of them.
pub(super) fn truncate(groups: &[&[&str]]) -> String {
    format!("TRUNCATE {}", groups.concat().join(", "))
}

/// Returns the statement for new statistics after a delete by rows.
pub(super) fn analyze_rows() -> String {
    format!("ANALYZE {}", [ORDERS, STOCK, ITEMS].concat().join(", "))
}

/// Returns the groups by name, for the test that no table is forgotten.
#[cfg(feature = "test-util")]
pub fn clear_groups() -> [(&'static str, Vec<&'static str>); 6] {
    [
        ("plans", PLANS.concat()),
        ("orders", ORDERS.to_vec()),
        ("stock", STOCK.to_vec()),
        ("simulations", SIMULATIONS.to_vec()),
        ("items", ITEMS.to_vec()),
        ("base", BASE.to_vec()),
    ]
}

#[cfg(test)]
mod tests {
    use super::{ORDERS, STOCK};

    // A table that only the list has would stop each clear with an error of its key.
    #[test]
    fn a_clear_of_orders_deletes_the_rows_of_each_table() {
        let sql = include_str!("delete.sql");
        // These two follow their firm order.
        let children = ["mrp_firm_planned_order_line", "mrp_firm_planned_order_load"];
        for table in ORDERS.iter().chain(STOCK) {
            let deletes = sql.contains(&format!("DELETE FROM {table} "));
            assert_ne!(deletes, children.contains(table), "{table}");
        }
    }
}
