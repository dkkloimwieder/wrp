//! Messages and unassigned receipts from the final balances of one pool.

use super::{UnassignedReceipt, is_overdue, physical_date, state::PoolState};
use crate::{
    ActionMessage, ActionTarget, ActionType, ItemPlanningPolicy, PlanError, PlannedOrder,
    PlannedOrderView, PlanningSnapshot, Requirement, SupplyOccurrence, SupplyRef, SupplyType,
    error,
};

/// Emit shortages, overdue releases and lot expiries. Leave receipt advice to propagation.
pub(super) fn run<'a>(
    pool: &PoolState<'a>,
    policy: &ItemPlanningPolicy,
    requirements: &[Requirement],
    orders: &[PlannedOrder],
    snapshot: &PlanningSnapshot,
    actions: &mut Vec<ActionMessage>,
    receipts: &mut Vec<UnassignedReceipt<'a>>,
) {
    let item = &policy.item_id.0;
    if !policy.phantom && !policy.requires_engineering_def {
        for row in requirements {
            let open = pool.open_qty[&row.id];
            if open.is_zero() {
                continue;
            }
            actions.push(ActionMessage {
                node: row.node.clone(),
                target: ActionTarget::Requirement(row.id),
                action_type: ActionType::Shortage,
                scheduled_date: Some(row.need_date),
                suggested_date: None,
                scheduled_qty: Some(open),
                suggested_qty: None,
                reason: format!("Demand for item {item} has {open} units without assigned supply."),
            });
        }
    }
    // With capacity, the lots get their dates after all items are netted.
    if snapshot.capacity.is_none() {
        for order in orders.iter().filter(|order| order.past_due) {
            actions.push(past_due_message(&order.into()));
        }
    }
    // Propagation inserts this pool's receipt advice before its expiry messages.
    let after_actions = actions.len();
    for (key, balance) in &pool.supplies {
        let remaining = balance.remaining_qty;
        if remaining.is_zero() {
            continue;
        }
        if let (SupplyRef::LotInventory { node, lot_id }, Some(last)) =
            (key, balance.last_usable_date)
            && last < snapshot.display_horizon_date
        {
            actions.push(ActionMessage {
                node: node.clone(),
                target: ActionTarget::LotInventory(lot_id.clone()),
                action_type: ActionType::ExpiringStock,
                scheduled_date: Some(last),
                suggested_date: None,
                scheduled_qty: Some(remaining),
                suggested_qty: None,
                reason: format!(
                    "Lot {} has {remaining} units unused on its last usable day, {last}.",
                    lot_id.0
                ),
            });
        }
        if policy.phantom {
            continue;
        }
        let Some(receipt) = balance.receipt else {
            continue;
        };
        // The planner knows an overdue order by its old date.
        let overdue = is_overdue(receipt, snapshot.snapshot_date);
        let scheduled_date = if balance.uncertain || overdue {
            physical_date(receipt)
        } else {
            balance.expected_date()
        };
        if scheduled_date.is_some_and(|date| date > snapshot.calc_horizon_date) {
            continue;
        }
        receipts.push(UnassignedReceipt {
            receipt,
            quantity: remaining,
            scheduled_date,
            uncertain: balance.uncertain,
            overdue,
            after_actions,
        });
    }
}

/// Reports a lot whose required release date is before Day 0.
pub(crate) fn past_due_message(order: &PlannedOrderView<'_>) -> ActionMessage {
    ActionMessage {
        node: order.node.clone(),
        target: ActionTarget::PlannedOrder(order.id),
        action_type: ActionType::PastDueRelease,
        scheduled_date: Some(order.required_release_date),
        suggested_date: Some(order.release_date),
        scheduled_qty: Some(order.quantity),
        suggested_qty: None,
        reason: format!(
            "The required release date for item {} precedes the planning date.",
            order.node.item_id.0
        ),
    }
}

/// Identifies an existing receipt in both netting and propagation messages.
pub(crate) fn receipt_target(receipt: &SupplyOccurrence) -> Result<ActionTarget, PlanError> {
    let id = receipt.id.clone();
    Ok(match receipt.supply_type {
        SupplyType::PurchaseOrderLine => ActionTarget::PurchaseOrderLine(id),
        SupplyType::PurchaseOrderLineRelease => ActionTarget::PurchaseOrderLineRelease(id),
        SupplyType::WorkOrder => ActionTarget::WorkOrder(id),
        SupplyType::TransferInTransit => ActionTarget::TransferInTransit(id),
        SupplyType::TransferAwaitingDispatch => ActionTarget::TransferAwaitingDispatch(id),
        SupplyType::FirmPlannedOrder => ActionTarget::FirmPlannedOrder(id),
        SupplyType::Inventory | SupplyType::PlannedOrder => {
            return Err(error::internal_invariant(format!(
                "invalid type for a validated receipt {receipt:?}"
            )));
        }
    })
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use crate::{
        ActionMessage, ActionTarget, ActionType, ExtKey, LotSizingRule, OrderType, PlanError,
        PlanningMethod, PoolNodeKey, SupplyRef,
        fixture::{SnapshotBuilder, day},
        plan,
    };

    fn buy(lead: u32) -> (SnapshotBuilder, PoolNodeKey) {
        let mut b = SnapshotBuilder::default();
        let item = b.item("motor");
        b.buy(&item, lead);
        (b, item)
    }

    fn id(supply: SupplyRef) -> ExtKey {
        let SupplyRef::External { id, .. } = supply else {
            unreachable!("fixture must return an external receipt");
        };
        id
    }

    fn assert_message(
        message: &ActionMessage,
        item: &PoolNodeKey,
        action_type: ActionType,
        target: ActionTarget,
        quantity: i32,
        scheduled: impl Into<Option<i32>>,
        suggested: Option<i32>,
    ) {
        assert_eq!(&message.node, item);
        assert_eq!(message.action_type, action_type);
        assert_eq!(message.target, target);
        assert_eq!(message.scheduled_qty, Some(Decimal::from(quantity)));
        assert_eq!(message.scheduled_date, scheduled.into().map(day));
        assert_eq!(
            message.suggested_qty,
            (action_type == ActionType::Cancel).then_some(Decimal::ZERO)
        );
        assert_eq!(message.suggested_date, suggested.map(day));
        assert!(message.reason.contains(&item.item_id.0));
    }

    #[test]
    fn row_04_move_the_day_30_purchase_in_for_day_2() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        b.sale(&item, 10, 2);
        let po = b.po(&item, 10, 30);
        let result = plan(&b.build())?;
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.actions.len(), 1);
        let message = &result.actions[0];
        assert_eq!(message.node, item);
        assert_eq!(message.action_type, ActionType::RescheduleIn);
        assert_eq!(message.target, ActionTarget::PurchaseOrderLine(id(po)));
        assert_eq!(message.scheduled_qty, Some(Decimal::TEN));
        assert_eq!(
            (message.scheduled_date, message.suggested_date),
            (Some(day(30)), Some(day(2)))
        );
        assert!(message.reason.contains("28 days late"));
        Ok(())
    }

    #[test]
    fn replacement_purchase_prompts_review_of_undated_receipt() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        b.sale(&item, 10, 2);
        b.free_stock(&item, 4);
        let po = b.undated_po(&item, 6);
        let result = plan(&b.build())?;
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(6));
        assert_eq!(result.actions.len(), 1);
        assert_message(
            &result.actions[0],
            &item,
            ActionType::ReviewDisplacedReceipt,
            ActionTarget::PurchaseOrderLine(id(po)),
            6,
            None,
            None,
        );
        Ok(())
    }

    #[test]
    fn overdue_receipt_without_demand_is_excess() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        let po = b.po(&item, 6, -2);
        let result = plan(&b.build())?;
        assert_eq!(result.actions.len(), 2);
        assert_eq!(result.actions[1].action_type, ActionType::LateComponent);
        assert_message(
            &result.actions[0],
            &item,
            ActionType::ExcessWithinHorizon,
            ActionTarget::PurchaseOrderLine(id(po)),
            6,
            -2,
            None,
        );
        Ok(())
    }

    #[test]
    fn partial_excess_uses_revised_eta_date_plus_processing_days() -> Result<(), PlanError> {
        let (mut b, item) = buy(1);
        let po = b.po(&item, 10, -1);
        b.sale(&item, 4, 6);
        let mut snapshot = b.build();
        snapshot.supplies[0].revised_eta_date = Some(day(3));
        snapshot.supplies[0].gr_processing_days = 2;
        let result = plan(&snapshot)?;
        assert_eq!(result.actions.len(), 2);
        assert_eq!(result.actions[1].action_type, ActionType::RescheduleOut);
        assert_eq!(result.actions[1].target, result.actions[0].target);
        let decrease = &result.actions[0];
        assert_eq!(decrease.node, item);
        assert_eq!(decrease.target, ActionTarget::PurchaseOrderLine(id(po)));
        assert_eq!(decrease.action_type, ActionType::DecreaseQty);
        assert_eq!(decrease.scheduled_qty, Some(Decimal::TEN));
        assert_eq!(decrease.suggested_qty, Some(4.into()));
        assert_eq!(decrease.scheduled_date, Some(day(5)));
        assert_eq!(decrease.suggested_date, None);
        assert!(decrease.reason.contains(&item.item_id.0));
        Ok(())
    }

    #[test]
    fn excess_stops_at_the_inclusive_horizon_and_excludes_stock_and_lots() -> Result<(), PlanError>
    {
        let (mut b, item) = buy(1);
        b.sale(&item, 2, 5);
        let last = b.po(&item, 3, 180);
        b.po(&item, 5, 181);
        let spare = b.item("spare");
        b.buy(&spare, 1);
        b.free_stock(&spare, 10);
        b.hard_inventory(&spare, 2);
        let mut snapshot = b.build();
        snapshot.sources[0].min_order_qty = Decimal::TEN;
        let result = plan(&snapshot)?;
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.peggings[0].supply, last);
        assert_eq!(result.peggings[0].pegged_qty, Decimal::TWO);
        assert_eq!(result.actions.len(), 2, "{:?}", result.actions);
        assert_message(
            &result.actions[0],
            &item,
            ActionType::ExcessWithinHorizon,
            ActionTarget::PurchaseOrderLine(id(last)),
            1,
            180,
            None,
        );
        assert_eq!(result.actions[1].action_type, ActionType::RescheduleIn);
        Ok(())
    }

    #[test]
    fn none_and_rop_report_shortages_in_need_order_before_reviews() -> Result<(), PlanError> {
        for method in [PlanningMethod::None, PlanningMethod::Rop] {
            let (mut b, item) = buy(1);
            b.sale(&item, 2, 7);
            b.sale(&item, 10, 3);
            b.free_stock(&item, 4);
            let undated = b.undated_po(&item, 5);
            let mut snapshot = b.build();
            let policy = &mut snapshot.policies[0];
            policy.planning_method = method;
            if method == PlanningMethod::Rop {
                policy.lot_sizing_rule = LotSizingRule::Foq;
                policy.fixed_order_qty = Some(Decimal::TEN);
                policy.reorder_point_qty = Some(Decimal::ONE);
            }
            let result = plan(&snapshot)?;
            assert!(result.planned_orders.is_empty());
            assert_eq!(result.actions.len(), 3);
            for (index, qty, date) in [(0, 6, 3), (1, 2, 7)] {
                assert_message(
                    &result.actions[index],
                    &item,
                    ActionType::Shortage,
                    ActionTarget::Requirement(result.requirements[index].id),
                    qty,
                    date,
                    None,
                );
            }
            assert_message(
                &result.actions[2],
                &item,
                ActionType::ReviewDisplacedReceipt,
                ActionTarget::PurchaseOrderLine(id(undated)),
                5,
                None,
                None,
            );
        }
        Ok(())
    }

    #[test]
    fn release_reviews_and_late_receipts_follow_key_order() -> Result<(), PlanError> {
        let (mut b, item) = buy(5);
        b.sale(&item, 10, 2);
        let first_review = b.undated_po(&item, 1);
        let first_excess = b.po(&item, 2, 50);
        let second_review = b.undated_po(&item, 3);
        let second_excess = b.po(&item, 4, 30);
        let mut snapshot = b.build();
        snapshot.sources[0].max_order_qty = Some(Decimal::from(6));
        let result = plan(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(4));
        let expected = [
            (
                ActionType::PastDueRelease,
                ActionTarget::PlannedOrder(result.planned_orders[0].id),
                4,
            ),
            (
                ActionType::ReviewDisplacedReceipt,
                ActionTarget::PurchaseOrderLine(id(first_review)),
                1,
            ),
            (
                ActionType::ReviewDisplacedReceipt,
                ActionTarget::PurchaseOrderLine(id(second_review)),
                3,
            ),
            (
                ActionType::RescheduleIn,
                ActionTarget::PurchaseOrderLine(id(first_excess)),
                2,
            ),
            (
                ActionType::RescheduleIn,
                ActionTarget::PurchaseOrderLine(id(second_excess)),
                4,
            ),
        ];
        assert_eq!(result.actions.len(), expected.len(), "{:?}", result.actions);
        let dates = [
            (Some(-3), Some(0)),
            (None, None),
            (None, None),
            (Some(50), Some(2)),
            (Some(30), Some(2)),
        ];
        for ((a, (kind, target, units)), (date, suggested)) in
            result.actions.iter().zip(expected).zip(dates)
        {
            assert_message(a, &item, kind, target, units, date, suggested);
        }
        snapshot.supplies.reverse();
        assert_eq!(plan(&snapshot)?, result);
        Ok(())
    }

    #[test]
    fn excess_targets_each_receipt_type_including_both_transfer_legs() -> Result<(), PlanError> {
        let (mut b, item) = buy(1);
        let site = b.site(&ExtKey("daily".into()));
        let origin = b.item_at("motor", &site);
        b.buy(&origin, 1);
        b.free_stock(&origin, 5);
        let firm = b.firm_planned_order(&item, 6, 4, OrderType::Work);
        let (dispatch, _) = b.transfer_awaiting_dispatch("line", &item, &site, 5, 3, 5);
        let transit = b.transfer_in_transit("line", &item, &site, 4, 6);
        let job = b.work_order(&item, 3, 0, 7, Some(7));
        let release = b.po_release(&item, 2, 8);
        let po = b.po(&item, 1, 9);

        let result = plan(&b.build())?;
        let targets = [
            ActionTarget::PurchaseOrderLine(id(po)),
            ActionTarget::PurchaseOrderLineRelease(id(release)),
            ActionTarget::WorkOrder(id(job)),
            ActionTarget::TransferInTransit(id(transit)),
            ActionTarget::TransferAwaitingDispatch(id(dispatch)),
            ActionTarget::FirmPlannedOrder(id(firm)),
        ];
        assert_eq!(result.actions.len(), targets.len());
        for ((message, target), qty) in result.actions.iter().zip(targets).zip(1..=6) {
            assert_message(
                message,
                &item,
                match target {
                    ActionTarget::TransferInTransit(_) | ActionTarget::FirmPlannedOrder(_) => {
                        ActionType::ExcessWithinHorizon
                    }
                    _ => ActionType::Cancel,
                },
                target,
                qty,
                10 - qty,
                None,
            );
        }
        Ok(())
    }

    #[test]
    fn uncertain_receipts_report_only_the_unreserved_balance() -> Result<(), PlanError> {
        let (mut b, item) = buy(1);
        let sale = b.sale(&item, 10, 3);
        let full = b.undated_po(&item, 2);
        let partial = b.undated_po(&item, 9);
        b.hard_allocation(&full, &sale, 2);
        b.hard_allocation(&partial, &sale, 4);
        let result = plan(&b.build())?;
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(4));
        assert_eq!(result.actions.len(), 1);
        assert_message(
            &result.actions[0],
            &item,
            ActionType::ReviewDisplacedReceipt,
            ActionTarget::PurchaseOrderLine(id(partial)),
            5,
            None,
            None,
        );
        Ok(())
    }

    #[test]
    fn hold_replaces_shortage_and_receipt_review_stays_local_to_the_pool() -> Result<(), PlanError>
    {
        let (mut b, item) = buy(1);
        let project = PoolNodeKey {
            demand_pool_id: ExtKey("project".into()),
            ..item.clone()
        };
        b.sale(&item, 8, 3);
        let undated = b.undated_po(&item, 6);
        let other = b.po(&project, 7, -2);
        let spare = b.po(&project, 9, 4);
        let mut snapshot = b.build();
        snapshot.policies[0].requires_engineering_def = true;
        let result = plan(&snapshot)?;
        assert_eq!(result.actions.len(), 5);
        assert_eq!(result.actions[4].action_type, ActionType::LateComponent);
        assert_message(
            &result.actions[0],
            &item,
            ActionType::EngineeringHold,
            ActionTarget::Requirement(result.requirements[0].id),
            8,
            3,
            None,
        );
        assert_message(
            &result.actions[1],
            &item,
            ActionType::ReviewDisplacedReceipt,
            ActionTarget::PurchaseOrderLine(id(undated)),
            6,
            None,
            None,
        );
        for (index, po, action, qty, date) in [
            (2, other, ActionType::ExcessWithinHorizon, 7, -2),
            (3, spare, ActionType::Cancel, 9, 4),
        ] {
            assert_message(
                &result.actions[index],
                &project,
                action,
                ActionTarget::PurchaseOrderLine(id(po)),
                qty,
                date,
                None,
            );
        }
        Ok(())
    }

    #[test]
    fn phantom_never_reports_shortages_or_receipts() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let kit = b.item("kit");
        let bom = b.bom(&kit);
        b.make(&kit, &bom, 1);
        b.sale(&kit, 4, 5);
        b.po(&kit, 7, 3);
        b.undated_po(&kit, 9);
        let mut snapshot = b.build();
        snapshot.policies[0].phantom = true;
        let result = plan(&snapshot)?;
        assert_eq!(result.requirements.len(), 1);
        assert!(result.actions.is_empty());
        Ok(())
    }
}
