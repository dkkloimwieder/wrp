//! Receipt advice for the common pool of a reorder point item.

mod common;

use common::plan_with_receipt_checks;
use mrp_core::{
    ActionMessage, ActionTarget, ActionType, LotSizingRule, PlanError, PlanningMethod,
    PlanningSnapshot, SafetyStockPolicy, SupplyRef, SupplyType,
    fixture::{SnapshotBuilder, day},
};

fn purchase(quantity: i32, sale: Option<i32>) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.po(&item, quantity, 3);
    if let Some(units) = sale {
        b.sale(&item, units, 20);
    }
    let mut snapshot = b.build();
    let policy = &mut snapshot.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.reorder_point_qty = Some(5.into());
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.fixed_order_qty = Some(10.into());
    // Keep the purchase inside the fence so surplus remains an excess message.
    policy.planning_time_fence_days = 4;
    snapshot
}

fn excess(snapshot: &PlanningSnapshot, units: i32) -> ActionMessage {
    let receipt = &snapshot.supplies[0];
    ActionMessage {
        node: receipt.node.clone(),
        target: ActionTarget::PurchaseOrderLine(receipt.id.clone()),
        action_type: ActionType::ExcessWithinHorizon,
        scheduled_date: Some(day(3)),
        suggested_date: None,
        scheduled_qty: Some(units.into()),
        suggested_qty: None,
        reason: format!("Of the unassigned units for item gear, {units} exceed the reorder level."),
    }
}

#[test]
fn fixed_lot_below_the_reorder_level_is_kept() -> Result<(), PlanError> {
    let result = plan_with_receipt_checks(&purchase(10, None))?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.actions, []);
    Ok(())
}

#[test]
fn mrp_keeps_the_full_purchase_as_excess_inside_the_fence() -> Result<(), PlanError> {
    let mut snapshot = purchase(10, None);
    snapshot.policies[0].planning_method = PlanningMethod::Mrp;
    let result = plan_with_receipt_checks(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(
        result.actions,
        [ActionMessage {
            reason: "The receipt for item gear has 10 unassigned units.".into(),
            ..excess(&snapshot, 10)
        }]
    );
    Ok(())
}

#[test]
fn fixed_lot_protects_the_reorder_point_plus_one_lot() -> Result<(), PlanError> {
    let snapshot = purchase(30, None);
    let result = plan_with_receipt_checks(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.actions, [excess(&snapshot, 15)]);
    Ok(())
}

#[test]
fn min_max_protects_the_stock_maximum() -> Result<(), PlanError> {
    let mut snapshot = purchase(30, None);
    let policy = &mut snapshot.policies[0];
    policy.lot_sizing_rule = LotSizingRule::MinMax;
    policy.fixed_order_qty = None;
    policy.max_stock_qty = Some(20.into());
    let result = plan_with_receipt_checks(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.actions, [excess(&snapshot, 10)]);
    Ok(())
}

#[test]
fn hard_shortage_recovers_below_the_reorder_level() -> Result<(), PlanError> {
    let mut snapshot = purchase(10, None);
    let policy = &mut snapshot.policies[0];
    policy.safety_stock_policy = SafetyStockPolicy::Hard;
    policy.safety_stock_qty = 6.into();
    let result = plan_with_receipt_checks(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(
        result.actions,
        [ActionMessage {
            node: snapshot.supplies[0].node.clone(),
            target: ActionTarget::ItemSitePool,
            action_type: ActionType::Shortage,
            scheduled_date: Some(day(0)),
            suggested_date: Some(day(3)),
            scheduled_qty: Some(6.into()),
            suggested_qty: None,
            reason: "Free stock is 6 units below the hard safety stock floor.".into(),
        }]
    );
    Ok(())
}

#[test]
fn later_sale_keeps_its_receipt_early_to_protect_the_reorder_level() -> Result<(), PlanError> {
    let snapshot = purchase(20, Some(20));
    let result = plan_with_receipt_checks(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.peggings.len(), 1);
    let peg = &result.peggings[0];
    assert_eq!(
        peg.supply,
        SupplyRef::External {
            supply_type: SupplyType::PurchaseOrderLine,
            id: snapshot.supplies[0].id.clone(),
        }
    );
    assert_eq!(peg.pegged_qty, 20.into());
    assert_eq!(peg.effective_avail_date, Some(day(3)));
    assert_eq!(result.actions, []);
    Ok(())
}
