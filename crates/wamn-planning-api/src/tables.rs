pub(crate) use wamn_import::tables::{CATALOG, OPERATIONS, SCHEDULING_INPUTS};

pub(crate) const MRP: &[&str] = &[
    "mrp_planning_control",
    "mrp_firm_planned_order",
    "mrp_firm_planned_order_line",
    "mrp_run",
];

pub(crate) fn obsolete(table: &str, field: &str) -> bool {
    table == "mrp_firm_planned_order" && matches!(field, "first_need_date" | "refill_date")
}

pub(crate) fn mrp_load(table: &str) -> bool {
    matches!(table, "mrp_planned_order_load" | "mrp_capacity_load")
}

pub(crate) const MRP_RESULTS: &[&str] = &[
    "mrp_planned_order",
    "mrp_supply",
    "mrp_requirement",
    "mrp_pegging",
    "mrp_action_message",
    "mrp_planned_order_load",
    "mrp_capacity_load",
];

pub(crate) const SCHEDULING_RESULTS: &[&str] = &[
    "sched_order",
    "sched_operation_schedule",
    "sched_transfer",
    "sched_resource_booking",
    "sched_capacity_load",
    "sched_capacity_load_capability",
    "sched_exception_message",
];

/// Explanation of a finite schedule. The read of a whole run leaves these tables out,
/// because they would push a large run over its limit of rows.
pub(crate) const SCHEDULING_DETAILS: &[&str] = &[
    "sched_start_reason",
    "sched_gap",
    "sched_center_day",
    "sched_sale",
    "sched_holder",
    "sched_holder_sale",
];

pub(crate) const SIMULATION_RESULTS: &[&str] = &[
    "sim_result",
    "sim_item_cost",
    "sim_late_reason",
    "sim_late_line",
];
