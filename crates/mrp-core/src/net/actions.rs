//! Phase 1 messages from the final balances of one pool (sections 2 and 3.3).

use chrono::NaiveDate;

use super::state::PoolState;
use crate::{
    Action, ActionMessage, ActionTarget, ItemPlanningPolicy, PlannedOrder, Requirement, SupplyKind,
    SupplyOccurrence,
};

/// Emit shortages, overdue releases, excess receipts and displaced receipts in that order.
pub(super) fn run(
    pool: &PoolState<'_>,
    policy: &ItemPlanningPolicy,
    requirements: &[Requirement],
    orders: &[PlannedOrder],
    horizon: NaiveDate,
    actions: &mut Vec<ActionMessage>,
) {
    if policy.phantom {
        return;
    }
    let item = &policy.item_id.0;
    let mut review_uncertain = !orders.is_empty();
    for row in requirements {
        let open = pool.open_qty[&row.id];
        if open.is_zero() {
            continue;
        }
        // Held demand still warrants receipt review, but already has a hold message.
        review_uncertain = true;
        if policy.requires_engineering_def {
            continue;
        }
        actions.push(ActionMessage {
            node: row.node.clone(),
            target: ActionTarget::Requirement(row.id),
            action: Action::Shortage,
            scheduled_date: Some(row.need_date),
            suggested_date: None,
            scheduled_qty: Some(open),
            suggested_qty: None,
            reason: format!("Demand for item {item} has {open} units without assigned supply."),
        });
    }
    for order in orders.iter().filter(|order| order.past_due) {
        actions.push(ActionMessage {
            node: order.node.clone(),
            target: ActionTarget::PlannedOrder(order.id),
            action: Action::PastDueRelease,
            scheduled_date: Some(order.required_release_date),
            suggested_date: Some(order.release_date),
            scheduled_qty: Some(order.quantity),
            suggested_qty: None,
            reason: format!(
                "The required release date for item {item} precedes the planning date."
            ),
        });
    }
    receipts(pool, horizon, review_uncertain, actions);
}

fn receipts(
    pool: &PoolState<'_>,
    horizon: NaiveDate,
    review_uncertain: bool,
    actions: &mut Vec<ActionMessage>,
) {
    // The balance map is in supply key order. Defer reviews until all excess is reported.
    let mut reviews = Vec::new();
    for balance in pool.supplies.values() {
        let Some(receipt) = balance.receipt else {
            continue;
        };
        let remaining = balance.remaining_qty;
        if remaining.is_zero() {
            continue;
        }
        let scheduled_date = if balance.uncertain {
            receipt.fixed_receipt_date
        } else {
            balance.netting_date
        };
        if scheduled_date.is_some_and(|date| date > horizon) {
            continue;
        }
        let item = &receipt.node.item_id.0;
        let (output, action, reason) = if balance.uncertain && review_uncertain {
            (
                &mut reviews,
                Action::ReviewDisplacedReceipt,
                format!("The uncertain receipt for item {item} could not cover demand."),
            )
        } else {
            (
                &mut *actions,
                Action::ExcessWithinHorizon,
                format!("The receipt for item {item} has {remaining} unassigned units."),
            )
        };
        output.push(ActionMessage {
            node: receipt.node.clone(),
            target: receipt_target(receipt),
            action,
            scheduled_date,
            suggested_date: None,
            scheduled_qty: Some(remaining),
            suggested_qty: None,
            reason,
        });
    }
    actions.append(&mut reviews);
}

/// Identifies an existing receipt in both netting and propagation messages.
pub(crate) fn receipt_target(receipt: &SupplyOccurrence) -> ActionTarget {
    let id = receipt.id.clone();
    match receipt.kind {
        SupplyKind::PurchaseOrderLine => ActionTarget::PurchaseOrderLine(id),
        SupplyKind::PurchaseOrderLineRelease => ActionTarget::PurchaseOrderLineRelease(id),
        SupplyKind::WorkOrder => ActionTarget::WorkOrder(id),
        SupplyKind::TransferInTransit | SupplyKind::TransferAwaitingDispatch => {
            ActionTarget::TransferOrderLine(id)
        }
        SupplyKind::Commitment => ActionTarget::Commitment(id),
        SupplyKind::Inventory | SupplyKind::PlannedOrder => {
            unreachable!("invalid kind for a validated receipt {receipt:?}")
        }
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use crate::{
        Action, ActionMessage, ActionTarget, ExtKey, LotSizingRule, OrderType, PlanError,
        PlanningMethod, PoolNodeKey, SupplyRef,
        fixture::{SnapshotBuilder, day},
        net::tests::net,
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
        action: Action,
        target: ActionTarget,
        quantity: i32,
        scheduled: i32,
        suggested: Option<i32>,
    ) {
        assert_eq!(&message.node, item);
        assert_eq!(message.action, action);
        assert_eq!(message.target, target);
        assert_eq!(message.scheduled_qty, Some(Decimal::from(quantity)));
        assert_eq!(message.scheduled_date, Some(day(scheduled)));
        assert_eq!(message.suggested_qty, None);
        assert_eq!(message.suggested_date, suggested.map(day));
        assert!(message.reason.contains(&item.item_id.0));
    }

    #[test]
    fn row_04_day_30_purchase_is_excess_after_buying_for_day_2() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        b.sale(&item, 10, 2);
        let po = b.po(&item, 10, 30);
        let result = net(&b.build())?;
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].quantity, Decimal::TEN);
        assert_eq!(result.planned_orders[0].available_date, day(2));
        assert_eq!(result.actions.len(), 1);
        assert_message(
            &result.actions[0],
            &item,
            Action::ExcessWithinHorizon,
            ActionTarget::PurchaseOrderLine(id(po)),
            10,
            30,
            None,
        );
        Ok(())
    }

    #[test]
    fn row_08_replacement_purchase_prompts_review_of_overdue_receipt() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        b.sale(&item, 10, 2);
        b.free_stock(&item, 4);
        let po = b.po(&item, 6, -3);
        let mut snapshot = b.build();
        // A stale availability date must not replace the original receipt date.
        snapshot.supplies[0].available_date = Some(day(1));
        let result = net(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(6));
        assert_eq!(result.actions.len(), 1);
        assert_message(
            &result.actions[0],
            &item,
            Action::ReviewDisplacedReceipt,
            ActionTarget::PurchaseOrderLine(id(po)),
            6,
            -3,
            None,
        );
        Ok(())
    }

    #[test]
    fn overdue_receipt_without_demand_is_excess() -> Result<(), PlanError> {
        let (mut b, item) = buy(2);
        let po = b.po(&item, 6, -2);
        let result = net(&b.build())?;
        assert_eq!(result.actions.len(), 1);
        assert_message(
            &result.actions[0],
            &item,
            Action::ExcessWithinHorizon,
            ActionTarget::PurchaseOrderLine(id(po)),
            6,
            -2,
            None,
        );
        Ok(())
    }

    #[test]
    fn partial_excess_uses_revised_eta_plus_processing_days() -> Result<(), PlanError> {
        let (mut b, item) = buy(1);
        let po = b.po(&item, 10, -1);
        b.sale(&item, 4, 6);
        let mut snapshot = b.build();
        snapshot.supplies[0].revised_eta = Some(day(3));
        snapshot.supplies[0].gr_processing_days = 2;
        let result = net(&snapshot)?;
        assert_eq!(result.actions.len(), 1);
        assert_message(
            &result.actions[0],
            &item,
            Action::ExcessWithinHorizon,
            ActionTarget::PurchaseOrderLine(id(po)),
            6,
            5,
            None,
        );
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
        let result = net(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].quantity, Decimal::TEN);
        assert_eq!(result.actions.len(), 1);
        assert_message(
            &result.actions[0],
            &item,
            Action::ExcessWithinHorizon,
            ActionTarget::PurchaseOrderLine(id(last)),
            3,
            180,
            None,
        );
        Ok(())
    }

    #[test]
    fn none_and_rop_report_shortages_in_need_order_before_reviews() -> Result<(), PlanError> {
        for method in [PlanningMethod::None, PlanningMethod::Rop] {
            let (mut b, item) = buy(1);
            b.sale(&item, 2, 7);
            b.sale(&item, 10, 3);
            b.free_stock(&item, 4);
            let overdue = b.po(&item, 5, -2);
            let mut snapshot = b.build();
            let policy = &mut snapshot.policies[0];
            policy.planning_method = method;
            if method == PlanningMethod::Rop {
                policy.lot_sizing_rule = LotSizingRule::Foq;
                policy.fixed_order_qty = Some(Decimal::TEN);
                policy.reorder_point_qty = Some(Decimal::ONE);
            }
            let result = net(&snapshot)?;
            assert!(result.planned_orders.is_empty());
            assert_eq!(result.actions.len(), 3);
            for (index, qty, date) in [(0, 6, 3), (1, 2, 7)] {
                assert_message(
                    &result.actions[index],
                    &item,
                    Action::Shortage,
                    ActionTarget::Requirement(result.requirements[index].id),
                    qty,
                    date,
                    None,
                );
            }
            assert_message(
                &result.actions[2],
                &item,
                Action::ReviewDisplacedReceipt,
                ActionTarget::PurchaseOrderLine(id(overdue)),
                5,
                -2,
                None,
            );
        }
        Ok(())
    }

    #[test]
    fn split_releases_then_excess_then_reviews_follow_key_order() -> Result<(), PlanError> {
        let (mut b, item) = buy(5);
        b.sale(&item, 10, 2);
        let first_review = b.po(&item, 1, -1);
        let first_excess = b.po(&item, 2, 50);
        let second_review = b.po(&item, 3, -4);
        let second_excess = b.po(&item, 4, 30);
        let mut snapshot = b.build();
        snapshot.sources[0].max_order_qty = Some(Decimal::from(6));
        let result = net(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 2);
        assert_eq!(result.actions.len(), 6);
        // Day 2 minus five lead days is Day -3. Both lots can start on Day 0.
        for (index, qty) in [(0, 6), (1, 4)] {
            assert_message(
                &result.actions[index],
                &item,
                Action::PastDueRelease,
                ActionTarget::PlannedOrder(result.planned_orders[index].id),
                qty,
                -3,
                Some(0),
            );
        }
        for (index, action, po, qty, date) in [
            (2, Action::ExcessWithinHorizon, first_excess, 2, 50),
            (3, Action::ExcessWithinHorizon, second_excess, 4, 30),
            (4, Action::ReviewDisplacedReceipt, first_review, 1, -1),
            (5, Action::ReviewDisplacedReceipt, second_review, 3, -4),
        ] {
            assert_message(
                &result.actions[index],
                &item,
                action,
                ActionTarget::PurchaseOrderLine(id(po)),
                qty,
                date,
                None,
            );
        }
        snapshot.supplies.reverse();
        assert_eq!(net(&snapshot)?, result);
        Ok(())
    }

    #[test]
    fn excess_targets_each_receipt_kind_including_both_transfer_legs() -> Result<(), PlanError> {
        let (mut b, item) = buy(1);
        let site = b.site(&ExtKey("daily".into()));
        let origin = b.item_at("motor", &site);
        b.buy(&origin, 1);
        b.free_stock(&origin, 5);
        let firm = b.commitment(&item, 6, 4, OrderType::Work);
        let (dispatch, _) = b.transfer_awaiting_dispatch("line", &item, &site, 5, 3, 5);
        let transit = b.transfer_in_transit("line", &item, &site, 4, 6);
        let job = b.work_order(&item, 3, 0, 7, Some(7));
        let release = b.po_release(&item, 2, 8);
        let po = b.po(&item, 1, 9);

        let result = net(&b.build())?;
        let targets = [
            ActionTarget::PurchaseOrderLine(id(po)),
            ActionTarget::PurchaseOrderLineRelease(id(release)),
            ActionTarget::WorkOrder(id(job)),
            ActionTarget::TransferOrderLine(id(transit)),
            ActionTarget::TransferOrderLine(id(dispatch)),
            ActionTarget::Commitment(id(firm)),
        ];
        assert_eq!(result.actions.len(), targets.len());
        for ((message, target), qty) in result.actions.iter().zip(targets).zip(1..=6) {
            assert_message(
                message,
                &item,
                Action::ExcessWithinHorizon,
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
        let full = b.po(&item, 2, -1);
        let partial = b.po(&item, 9, -2);
        b.hard_allocation(&full, &sale, 2);
        b.hard_allocation(&partial, &sale, 4);
        let result = net(&b.build())?;
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(4));
        assert_eq!(result.actions.len(), 1);
        assert_message(
            &result.actions[0],
            &item,
            Action::ReviewDisplacedReceipt,
            ActionTarget::PurchaseOrderLine(id(partial)),
            5,
            -2,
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
        let overdue = b.po(&item, 6, -1);
        let other = b.po(&project, 7, -2);
        let spare = b.po(&project, 9, 4);
        let mut snapshot = b.build();
        snapshot.policies[0].requires_engineering_def = true;
        let result = net(&snapshot)?;
        assert_eq!(result.actions.len(), 4);
        assert_message(
            &result.actions[0],
            &item,
            Action::EngineeringHold,
            ActionTarget::Requirement(result.requirements[0].id),
            8,
            3,
            None,
        );
        assert_message(
            &result.actions[1],
            &item,
            Action::ReviewDisplacedReceipt,
            ActionTarget::PurchaseOrderLine(id(overdue)),
            6,
            -1,
            None,
        );
        for (index, po, qty, date) in [(2, other, 7, -2), (3, spare, 9, 4)] {
            assert_message(
                &result.actions[index],
                &project,
                Action::ExcessWithinHorizon,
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
        b.po(&kit, 9, -2);
        let mut snapshot = b.build();
        snapshot.policies[0].phantom = true;
        let result = net(&snapshot)?;
        assert_eq!(result.requirements.len(), 1);
        assert!(result.actions.is_empty());
        Ok(())
    }
}
