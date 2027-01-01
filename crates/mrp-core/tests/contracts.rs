//! Public snapshot and output ledger contracts.

use mrp_core::{
    ActionTarget, ActionType, DemandRef, EnabledSupply, LotSizingRule, OrderType, PeggingType,
    PlanningMethod, PlanningResult, PlanningSnapshot, RunStatus, SafetyStockPolicy, SourceType,
    SupplyType, TriggerType,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn round_trip<T: Serialize + DeserializeOwned + std::fmt::Debug + PartialEq>(
    json: Value,
) -> serde_json::Result<()> {
    let original: T = serde_json::from_value(json.clone())?;
    let encoded = serde_json::to_string(&original)?;
    assert_eq!(serde_json::from_str::<T>(&encoded)?, original);
    assert_eq!(serde_json::from_str::<Value>(&encoded)?, json);
    Ok(())
}

#[test]
fn snapshot_preserves_units_reservations_and_existing_job_timing() -> serde_json::Result<()> {
    let node = json!({"item_id": "motor", "site_location_id": "mill", "demand_pool_id": "common"});
    let pump = json!({"item_id": "pump", "site_location_id": "mill", "demand_pool_id": "common"});
    let parent = json!({"type": "sales_order_line", "id": "pump-order"});
    let demand = json!({"type": "work_order_operation_line", "id": "input"});
    round_trip::<PlanningSnapshot>(json!({
        "snapshot_date": "2026-01-02",
        "display_horizon_date": "2026-02-02",
        "calc_horizon_date": "2026-02-10", "combine_start":"fixed", "open_order_tolerance_days":5,
        "common_pool_id": "common",
        "scope_subsidiary_id": "east",
        "sites": [{"site_location_id": "mill", "subsidiary_id": "east", "calendar_id": "week"}],
        "calendars": [{"id": "week", "workday_mask": 31, "exceptions": {"2026-01-05": false}}],
        "policies": [{
            "item_id": "pump", "site_location_id": "mill", "planning_method": "mrp",
            "phantom": false, "pool_isolated": true, "requires_engineering_def": false,
            "gr_processing_days": 1, "lot_sizing_rule": "poq", "fixed_order_qty": null,
            "period_order_days": 5, "combine_days": 2, "safety_stock_qty": "2.500001", "safety_stock_policy": "soft",
            "reorder_point_qty": null, "max_stock_qty": null, "planning_time_fence_days": 2,
            "reschedule_in_dampener_days": 3, "reschedule_out_dampener_days": 4,
            "forecast_consume_back_days": 7, "forecast_consume_fwd_days": 6
        }],
        "sources": [{
            "id": "route", "item_id": "pump", "site_location_id": "mill", "source_type": "make",
            "vendor_id": null, "vendor_calendar_id": null, "bom_id": "kit", "bom_revision_id": "rev",
            "parent_stock_rate": "12", "src_site_location_id": null, "effective_date": "2025-12-01",
            "expiration_date": null, "lead_time_days": 3, "min_order_qty": "2",
            "max_order_qty": "20", "order_multiple": "2", "active": true
        }],
        "boms": [{
            "id": "rev", "bom_id": "kit", "site_location_id": "mill",
            "components": [{
                "bom_operation_line_id": "line", "component_item_id": "motor",
                "quantity_per_unit": "1.25", "comp_rate": "6", "component_yield_pct": "97.560976","operation_index":0,"variable_consumption":false
            }]
        }],
        "opening_stock": [{"node": node, "free_qty": "4", "hard_inventory": {"INV-01": "2"}}],
        "blocked_inventory": [{"inventory_id": "INV-02", "node": node, "quantity": "1"}],
        "supplies": [{
            "supply_type": "work_order", "id": "job", "node": pump,
            "remaining_qty": "7", "fixed_receipt_date": "2026-01-08", "revised_eta_date": null,
            "available_date": "2026-01-09", "start_date": "2026-01-02", "remaining_run_days": 3,
            "gr_processing_days": 1, "firm_planned_order_type": null, "src_site_location_id": null
        }],
        "demands": [{
            "demand": parent, "node": pump, "need_date": "2026-01-09", "quantity": "7",
            "priority": 1, "enables_supply": null, "parent": null, "bom_operation_line_id": null
        }, {
            "demand": demand, "node": node, "need_date": "2026-01-02", "quantity": "14",
            "priority": 2,
            "enables_supply": {"type": "work_order", "id": "job"},
            "parent": parent, "bom_operation_line_id": "line"
        }],
        "hard_allocations": [
            {"allocation_line_id": "lock1", "supply": {"hard_inventory": {"inventory_id": "INV-01"}},
             "demand": demand, "open_qty": "2"},
            {"allocation_line_id": "lock2", "supply": {"hard_inventory": {"inventory_id": "INV-02"}},
             "demand": demand, "open_qty": "1"}
        ]
    }))?;
    Ok(())
}

#[test]
fn result_preserves_local_references_and_unknown_coverage() -> serde_json::Result<()> {
    let node = json!({"item_id": "motor", "site_location_id": "mill", "demand_pool_id": "common"});
    round_trip::<PlanningResult>(json!({
        "planned_orders": [{
            "id": 5, "node": {"item_id": "pump", "site_location_id": "mill", "demand_pool_id": "common"},
            "item_source_id": "route", "order_type": "work", "intercompany": false, "vendor_id": null,
            "src_site_location_id": null, "bom_id": "kit", "bom_revision_id": "rev", "split_index": 1,
            "quantity": "10", "start_qty": "12.5",
            "required_release_date": "2026-01-01", "release_date": "2026-01-02",
            "receipt_date": "2026-01-08", "available_date": "2026-01-09",
            "projected_available_date": null, "past_due": true, "trigger_type": "mrp_shortage"
        }],
        "requirements": [{
            "id": 12, "node": node, "demand": {"type": "planned_work_order", "id": 5},
            "bom_operation_line_id": "line",
            "enables_supply": {"type": "planned_order", "id": 5},
            "parent_requirement_id": null, "need_date": "2026-01-02", "required_qty": "10",
            "covered_on_time_qty": "4", "covered_late_qty": "0", "uncovered_qty": "6",
            "projected_coverage_date": null, "at_risk": true
        }],
        "peggings": [
            {"requirement_id": 12, "pegging_type": "soft", "allocation_line_id": null,
             "supply": {"aggregated_inventory": node}, "effective_avail_date": null,
             "supply_uncertain": false, "pegged_qty": "4", "late": false},
            {"requirement_id": 12, "pegging_type": "soft", "allocation_line_id": null,
             "supply": {"external": {"supply_type": "work_order", "id": "job"}},
             "effective_avail_date": null,
             "supply_uncertain": true, "pegged_qty": "6", "late": false}
        ],
        "actions": [{
            "node": node, "target": {"type": "requirement", "id": 12},
            "action_type": "shortage", "scheduled_date": "2026-01-02", "suggested_date": null,
            "scheduled_qty": "10", "suggested_qty": null, "reason": "Job completion is unknown"
        }]
    }))?;
    Ok(())
}

#[test]
fn policy_and_ledger_codes_match_database_check_lists() -> serde_json::Result<()> {
    round_trip::<Vec<PlanningMethod>>(json!(["none", "mrp", "rop"]))?;
    round_trip::<Vec<LotSizingRule>>(json!(["l4l", "foq", "poq", "min_max"]))?;
    round_trip::<Vec<SafetyStockPolicy>>(json!(["soft", "hard"]))?;
    round_trip::<Vec<SourceType>>(json!(["buy", "make", "transfer"]))?;
    round_trip::<Vec<RunStatus>>(json!([
        "running",
        "published",
        "completed",
        "stale",
        "failed",
        "superseded"
    ]))?;
    round_trip::<Vec<OrderType>>(json!(["purchase", "work", "transfer"]))?;
    round_trip::<Vec<TriggerType>>(json!([
        "mrp_shortage",
        "safety_stock_refill",
        "rop_trigger"
    ]))?;
    round_trip::<Vec<PeggingType>>(json!(["hard", "soft"]))?;
    round_trip::<Vec<SupplyType>>(json!([
        "inventory",
        "purchase_order_line",
        "purchase_order_line_release",
        "work_order",
        "transfer_in_transit",
        "transfer_awaiting_dispatch",
        "firm_planned_order",
        "planned_order"
    ]))?;
    round_trip::<Vec<ActionType>>(json!([
        "shortage",
        "late_component",
        "past_due_release",
        "engineering_hold",
        "blocked_allocation",
        "dependency_cycle",
        "reschedule_in",
        "reschedule_out",
        "excess_within_horizon",
        "cancel",
        "decrease_qty",
        "review_displaced_receipt"
    ]))?;
    Ok(())
}

#[test]
fn ledger_discriminators_select_the_correct_key_type() -> serde_json::Result<()> {
    for demand in [
        "sales_order_line",
        "sales_order_line_release",
        "forecast",
        "work_order_operation_line",
        "transfer_order_line",
        "firm_planned_order_line",
    ] {
        round_trip::<DemandRef>(json!({"type": demand, "id": "input"}))?;
    }
    for demand in ["planned_work_order", "planned_transfer_order"] {
        round_trip::<DemandRef>(json!({"type": demand, "id": 1}))?;
    }
    for supply_type in [
        "work_order",
        "transfer_awaiting_dispatch",
        "firm_planned_order",
    ] {
        round_trip::<EnabledSupply>(json!({"type": supply_type, "id": "input"}))?;
    }
    round_trip::<EnabledSupply>(json!({"type": "planned_order", "id": 1}))?;
    round_trip::<ActionTarget>(json!({"type": "item_site_pool"}))?;
    for target in [
        "purchase_order_line",
        "purchase_order_line_release",
        "work_order",
        "transfer_in_transit",
        "transfer_awaiting_dispatch",
        "firm_planned_order",
    ] {
        round_trip::<ActionTarget>(json!({"type": target, "id": "input"}))?;
    }
    for target in ["requirement", "planned_order"] {
        round_trip::<ActionTarget>(json!({"type": target, "id": 1}))?;
    }
    assert!(
        serde_json::from_value::<ActionTarget>(json!({"type": "requirement", "id": "external"}))
            .is_err()
    );
    Ok(())
}
