//! The tables that a clear empties, by group.
//!
//! A new table with orders, stock, items or results belongs into one of these lists. A test
//! compares them with the database and fails for a table without a place.

use wamn_import::tables::{ORDERS, STOCK};

use crate::tables::{MRP_RESULTS, SCHEDULING_DETAILS, SCHEDULING_RESULTS};

/// Each table with results of a simulation, and its header.
const SIMULATIONS: &[&str] = &[
    "sim_run",
    "sim_case",
    "sim_case_recording",
    "sim_center_detail",
    "sim_line_reason",
    "sim_item_supply_day",
    "sim_plan_change",
    "sim_item_order_day",
    "sim_order_period",
    "sim_purchase_day",
    "sim_site_cost_day",
    "sim_shared_stop",
    "sim_sales_release",
    "sim_sales_release_owner",
    "sim_item_fact",
    "sim_center_fact",
    "sim_item_demand",
    "sim_result",
    "sim_item_cost",
    "sim_daily",
    "sim_site_daily",
    "sim_line_result",
    "sim_item_stock",
    "sim_item_daily",
    "sim_center_daily",
    "sim_late_reason",
    "sim_late_line",
    "sim_item_check",
    "sim_center_week",
    "sim_vendor_result",
];

/// Uploaded orders and stock. They have only business numbers, so a clear of items keeps them.
const DATA_SETS: &[&str] = &["sim_data_set"];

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
    "vendor_performance",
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
    DATA_SETS,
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
pub fn clear_groups() -> [(&'static str, Vec<&'static str>); 7] {
    [
        ("plans", PLANS.concat()),
        ("orders", ORDERS.to_vec()),
        ("stock", STOCK.to_vec()),
        ("simulations", SIMULATIONS.to_vec()),
        ("items", ITEMS.to_vec()),
        ("base", BASE.to_vec()),
        ("data sets", DATA_SETS.to_vec()),
    ]
}

#[cfg(test)]
mod tests {
    use super::{ORDERS, STOCK};

    // A table that only the list has would stop each clear with an error of its key.
    #[test]
    fn a_clear_of_orders_deletes_the_rows_of_each_table() {
        let sql = include_str!("delete.sql");
        // These rows follow their firm order.
        let children = [
            "mrp_firm_operation",
            "mrp_firm_planned_order_line",
            "mrp_firm_planned_order_load",
        ];
        for table in ORDERS.iter().chain(STOCK) {
            let deletes = sql.contains(&format!("DELETE FROM {table} "));
            assert_ne!(deletes, children.contains(table), "{table}");
        }
    }
}
