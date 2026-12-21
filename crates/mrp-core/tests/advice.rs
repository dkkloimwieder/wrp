//! Quantity advice for existing receipts.

mod common;

use common::plan_with_receipt_checks;
use mrp_core::{
    ActionMessage, ActionTarget, ActionType, ExtKey, OrderType, PlanError, PlanningMethod,
    PlanningSnapshot,
    fixture::{SnapshotBuilder, day},
};

fn purchase(units: i32, date: i32, sale: Option<(i32, i32)>) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.po(&item, units, date);
    if let Some((qty, need)) = sale {
        b.sale(&item, qty, need);
    }
    b.build()
}

#[track_caller]
fn assert_quantity(
    message: &ActionMessage,
    action: ActionType,
    current: i32,
    suggested: Option<i32>,
) {
    assert_eq!(message.action_type, action);
    assert_eq!(message.scheduled_qty, Some(current.into()));
    assert_eq!(message.suggested_qty, suggested.map(Into::into));
    assert_eq!(message.suggested_date, None);
}

#[test]
fn unassigned_purchase_outside_the_fence_gets_one_cancel() -> Result<(), PlanError> {
    let mut snapshot = purchase(10, 3, None);
    snapshot.policies[0].planning_time_fence_days = 2;
    let result = plan_with_receipt_checks(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    let message = &result.actions[0];
    assert_eq!(
        message.target,
        ActionTarget::PurchaseOrderLine(snapshot.supplies[0].id.clone())
    );
    assert_eq!(message.scheduled_date, Some(day(3)));
    assert_quantity(message, ActionType::Cancel, 10, Some(0));
    Ok(())
}

#[test]
fn decrease_preserves_soft_safety_stock() -> Result<(), PlanError> {
    // The purchase arrives on the earliest attainable refill day.
    let mut snapshot = purchase(10, 1, None);
    snapshot.policies[0].safety_stock_qty = 6.into();
    let result = plan_with_receipt_checks(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_quantity(&result.actions[0], ActionType::DecreaseQty, 10, Some(6));
    Ok(())
}

#[test]
fn decrease_precedes_the_move_to_the_sale_date() -> Result<(), PlanError> {
    let result = plan_with_receipt_checks(&purchase(10, 3, Some((4, 20))))?;
    assert_eq!(result.actions.len(), 2);
    let decrease = &result.actions[0];
    let later = &result.actions[1];
    assert_quantity(decrease, ActionType::DecreaseQty, 10, Some(4));
    assert_eq!(decrease.scheduled_date, Some(day(3)));
    assert_eq!(later.target, decrease.target);
    assert_eq!(later.action_type, ActionType::RescheduleOut);
    assert_eq!(later.scheduled_qty, Some(10.into()));
    assert_eq!(later.suggested_date, Some(day(20)));
    Ok(())
}

#[test]
fn decrease_keeps_the_hard_allocation() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    let po = b.po(&item, 100, 3);
    let sale = b.sale(&item, 30, 3);
    b.hard_allocation(&po, &sale, 30);
    let result = plan_with_receipt_checks(&b.build())?;
    assert_eq!(result.actions.len(), 1);
    assert_quantity(&result.actions[0], ActionType::DecreaseQty, 100, Some(30));
    Ok(())
}

fn partial_purchase(minimum: i32) -> PlanningSnapshot {
    let mut snapshot = purchase(60, 3, Some((12, 3)));
    snapshot.supplies[0].received_qty = 40.into();
    snapshot.sources[0].min_order_qty = minimum.into();
    snapshot.sources[0].order_multiple = Some(25.into());
    snapshot
}

#[test]
fn decrease_rounds_the_total_before_deducting_received_units() -> Result<(), PlanError> {
    let result = plan_with_receipt_checks(&partial_purchase(50))?;
    assert_eq!(result.actions.len(), 1);
    assert_quantity(&result.actions[0], ActionType::DecreaseQty, 60, Some(35));
    Ok(())
}

#[test]
fn minimum_that_keeps_the_full_balance_suppresses_advice() -> Result<(), PlanError> {
    let result = plan_with_receipt_checks(&partial_purchase(100))?;
    assert!(result.actions.is_empty(), "{:?}", result.actions);
    Ok(())
}

#[test]
fn purchase_keeps_the_buy_minimum_when_a_make_source_is_also_active() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    let revision = b.bom(&item);
    b.make(&item, &revision, 1);
    b.po(&item, 10, 3);
    b.sale(&item, 4, 3);
    let mut snapshot = b.build();
    snapshot.policies[0].planning_method = PlanningMethod::None;
    snapshot.sources[0].min_order_qty = 10.into();

    for _ in 0..2 {
        let result = plan_with_receipt_checks(&snapshot)?;
        assert!(result.actions.is_empty(), "{:?}", result.actions);
        snapshot.sources.reverse();
    }
    Ok(())
}

#[test]
fn cancel_starts_on_the_fence_boundary() -> Result<(), PlanError> {
    for (date, action, qty) in [
        (5, ActionType::ExcessWithinHorizon, None),
        (10, ActionType::Cancel, Some(0)),
    ] {
        let mut snapshot = purchase(10, date, None);
        snapshot.policies[0].planning_time_fence_days = 10;
        let result = plan_with_receipt_checks(&snapshot)?;
        assert_eq!(result.actions.len(), 1);
        assert_quantity(&result.actions[0], action, 10, qty);
    }
    Ok(())
}

#[test]
fn after_the_display_horizon_only_excess_is_reported() -> Result<(), PlanError> {
    for (date, action, qty) in [
        (4, ActionType::ExcessWithinHorizon, None),
        (3, ActionType::Cancel, Some(0)),
    ] {
        let mut snapshot = purchase(10, date, None);
        snapshot.display_horizon_date = day(3);
        let result = plan_with_receipt_checks(&snapshot)?;
        assert_eq!(result.actions.len(), 1);
        assert_quantity(&result.actions[0], action, 10, qty);
    }
    Ok(())
}

#[test]
fn only_the_unstarted_job_and_purchase_release_can_be_cancelled() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let origin = b.site(&ExtKey("daily".into()));
    let item = b.item("gear");
    b.buy(&item, 1);
    b.transfer_in_transit("line", &item, &origin, 10, 3);
    b.firm_planned_order(&item, 10, 3, OrderType::Purchase);
    b.work_order(&item, 10, 1, 3, Some(2));
    b.work_order(&item, 10, 1, 3, Some(2));
    b.po_release(&item, 10, 3);
    let mut snapshot = b.build();
    snapshot.supplies[2].started = true;
    let result = plan_with_receipt_checks(&snapshot)?;
    assert_eq!(result.actions.len(), 5);
    let id = |i: usize| snapshot.supplies[i].id.clone();
    let expected = [
        (
            ActionTarget::PurchaseOrderLineRelease(id(4)),
            ActionType::Cancel,
            Some(0),
        ),
        (
            ActionTarget::WorkOrder(id(2)),
            ActionType::ExcessWithinHorizon,
            None,
        ),
        (ActionTarget::WorkOrder(id(3)), ActionType::Cancel, Some(0)),
        (
            ActionTarget::TransferInTransit(id(0)),
            ActionType::ExcessWithinHorizon,
            None,
        ),
        (
            ActionTarget::FirmPlannedOrder(id(1)),
            ActionType::ExcessWithinHorizon,
            None,
        ),
    ];
    for (message, (target, action, qty)) in result.actions.iter().zip(expected) {
        assert_eq!(message.target, target);
        assert_quantity(message, action, 10, qty);
    }
    Ok(())
}

#[test]
fn uncertain_purchase_keeps_excess_until_availability_is_known() -> Result<(), PlanError> {
    let mut snapshot = purchase(10, 3, None);
    snapshot.supplies[0].available_date = None;
    let result = plan_with_receipt_checks(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_quantity(
        &result.actions[0],
        ActionType::ExcessWithinHorizon,
        10,
        None,
    );
    snapshot.supplies[0].available_date = Some(day(3));
    let result = plan_with_receipt_checks(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_quantity(&result.actions[0], ActionType::Cancel, 10, Some(0));
    Ok(())
}

#[test]
fn work_order_ignores_purchase_limits() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.work_order(&item, 10, 1, 3, Some(2));
    b.sale(&item, 4, 3);
    let mut snapshot = b.build();
    snapshot.sources[0].min_order_qty = 10.into();
    let result = plan_with_receipt_checks(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_quantity(&result.actions[0], ActionType::DecreaseQty, 10, Some(4));
    Ok(())
}

#[test]
fn row_50_decrease_keeps_withheld_units_without_current_demand() -> Result<(), PlanError> {
    let mut snapshot = purchase(4, 3, None);
    snapshot.supplies[0].withheld_qty = 6.into();
    let result = plan_with_receipt_checks(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_quantity(&result.actions[0], ActionType::DecreaseQty, 10, Some(6));
    Ok(())
}

#[test]
fn row_51_decrease_keeps_withheld_units_and_current_demand() -> Result<(), PlanError> {
    let mut snapshot = purchase(14, 3, Some((4, 3)));
    snapshot.supplies[0].withheld_qty = 6.into();
    let result = plan_with_receipt_checks(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_quantity(&result.actions[0], ActionType::DecreaseQty, 20, Some(10));
    Ok(())
}

#[test]
fn row_52_minimum_keeps_the_whole_purchase_with_withheld_units() -> Result<(), PlanError> {
    let mut snapshot = purchase(4, 3, None);
    snapshot.supplies[0].withheld_qty = 6.into();
    snapshot.sources[0].min_order_qty = 10.into();
    let result = plan_with_receipt_checks(&snapshot)?;
    assert!(result.actions.is_empty(), "{:?}", result.actions);
    Ok(())
}

#[test]
fn row_53_decrease_counts_withheld_units_before_rounding() -> Result<(), PlanError> {
    let mut snapshot = purchase(50, 3, Some((2, 3)));
    snapshot.supplies[0].received_qty = 40.into();
    snapshot.supplies[0].withheld_qty = 10.into();
    snapshot.sources[0].min_order_qty = 50.into();
    snapshot.sources[0].order_multiple = Some(25.into());
    let result = plan_with_receipt_checks(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_quantity(&result.actions[0], ActionType::DecreaseQty, 60, Some(35));
    Ok(())
}

#[test]
fn row_54_excess_inside_the_fence_excludes_withheld_units() -> Result<(), PlanError> {
    let mut snapshot = purchase(4, 3, None);
    snapshot.supplies[0].withheld_qty = 6.into();
    snapshot.policies[0].planning_time_fence_days = 10;
    let result = plan_with_receipt_checks(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_quantity(&result.actions[0], ActionType::ExcessWithinHorizon, 4, None);
    Ok(())
}
