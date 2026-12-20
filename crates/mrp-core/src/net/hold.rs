//! Match existing supply and flag the balance awaiting engineering (section 4.3, item 3).

use std::ops::Range;

use super::{PlanState, soft, state::PoolState};
use crate::{ActionMessage, ActionTarget, ActionType, PlanError};

/// Hold the open part of each requirement without planning or exploding new supply.
pub(super) fn run(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    requirements: Range<usize>,
    phantom: bool,
) -> Result<(), PlanError> {
    // Phantoms never consume stock. Other held items can wait for any eligible receipt.
    if !phantom {
        soft::run(plan, pool, requirements.clone(), None, None)?;
    }
    for row in &mut plan.result.requirements[requirements] {
        let open = pool.open_qty[&row.id];
        if open.is_zero() {
            continue;
        }
        row.at_risk = true;
        plan.result.actions.push(ActionMessage {
            node: row.node.clone(),
            target: ActionTarget::Requirement(row.id),
            action_type: ActionType::EngineeringHold,
            scheduled_date: Some(row.need_date),
            suggested_date: None,
            scheduled_qty: Some(open),
            suggested_qty: None,
            reason: format!(
                "Item {} requires an engineering definition.",
                row.node.item_id.0
            ),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use crate::{
        ActionMessage, ActionTarget, ActionType, EnabledSupply, LotSizingRule, OrderType,
        PeggingType, PlanError, PlanningMethod, Requirement,
        fixture::{SnapshotBuilder, day},
        net::tests::net,
    };

    fn assert_hold(message: &ActionMessage, row: &Requirement, open: i32) {
        assert!(row.at_risk);
        assert_eq!(row.projected_coverage_date, None);
        assert_eq!(message.action_type, ActionType::EngineeringHold);
        assert_eq!(message.node, row.node);
        assert_eq!(message.target, ActionTarget::Requirement(row.id));
        assert_eq!(message.scheduled_qty, Some(Decimal::from(open)));
        assert_eq!(message.scheduled_date, Some(row.need_date));
        assert_eq!(message.suggested_qty, None);
        assert_eq!(message.suggested_date, None);
        assert!(message.reason.contains(&row.node.item_id.0));
    }

    #[test]
    fn row_15_committed_job_covers_six_and_engineering_holds_four() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("custom-machine");
        let motor = b.item("motor");
        let bom = b.bom(&item);
        b.component(&bom, &motor, 2);
        b.make(&item, &bom, 3);
        b.buy(&motor, 1);
        b.sale(&item, 10, 5);
        let job = b.work_order(&item, 6, 0, 3, Some(3));
        let mut snapshot = b.build();
        snapshot.policies[0].requires_engineering_def = true;

        let result = net(&snapshot)?;
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.requirements.len(), 1);
        let row = &result.requirements[0];
        assert_eq!(row.node, item);
        assert_eq!(row.need_date, day(5));
        assert_eq!(row.required_qty, Decimal::TEN);
        assert_eq!(result.peggings.len(), 1);
        let peg = &result.peggings[0];
        assert_eq!(peg.requirement_id, row.id);
        assert_eq!(peg.pegging_type, PeggingType::Soft);
        assert_eq!(peg.supply, job);
        assert_eq!(peg.pegged_qty, Decimal::from(6));
        assert_eq!(peg.effective_avail_date, Some(day(3)));
        assert!(!peg.late);
        assert_eq!(result.actions.len(), 1);
        assert_hold(&result.actions[0], row, 4);
        // Reconciliation will derive coverage from the pegs.
        assert_eq!(row.covered_on_time_qty, Decimal::ZERO);
        assert_eq!(row.covered_late_qty, Decimal::ZERO);
        assert_eq!(row.uncovered_qty, Decimal::TEN);
        Ok(())
    }

    #[test]
    fn hard_allocation_and_free_stock_cover_the_entire_need() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("custom-frame");
        let sale = b.sale(&item, 10, 2);
        let reserved = b.hard_inventory(&item, 6);
        b.hard_allocation(&reserved, &sale, 6);
        let free = b.free_stock(&item, 4);
        let mut snapshot = b.build();
        snapshot.policies[0].requires_engineering_def = true;

        let result = net(&snapshot)?;
        assert_eq!(result.peggings.len(), 2);
        let hard = &result.peggings[0];
        assert_eq!(hard.pegging_type, PeggingType::Hard);
        assert_eq!(hard.supply, reserved);
        assert_eq!(hard.pegged_qty, Decimal::from(6));
        let soft = &result.peggings[1];
        assert_eq!(soft.pegging_type, PeggingType::Soft);
        assert_eq!(soft.supply, free);
        assert_eq!(soft.pegged_qty, Decimal::from(4));
        assert!(result.actions.is_empty());
        assert!(!result.requirements[0].at_risk);
        assert!(result.planned_orders.is_empty());
        Ok(())
    }

    #[test]
    fn row_08_blocked_allocation_needs_no_engineering_hold() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("custom-frame");
        let sale = b.sale(&item, 10, 2);
        let free = b.free_stock(&item, 4);
        let blocked = b.blocked_inventory(&item, 6);
        b.hard_allocation(&blocked, &sale, 6);
        let mut snapshot = b.build();
        snapshot.policies[0].requires_engineering_def = true;

        let result = net(&snapshot)?;
        let id = result.requirements[0].id;
        assert_eq!(result.peggings.len(), 2);
        let hard = &result.peggings[0];
        assert_eq!(hard.requirement_id, id);
        assert_eq!(hard.pegging_type, PeggingType::Hard);
        assert_eq!(hard.supply, blocked);
        assert_eq!(hard.pegged_qty, Decimal::from(6));
        assert!(hard.supply_uncertain);
        let soft = &result.peggings[1];
        assert_eq!(soft.requirement_id, id);
        assert_eq!(soft.pegging_type, PeggingType::Soft);
        assert_eq!(soft.supply, free);
        assert_eq!(soft.pegged_qty, Decimal::from(4));
        assert!(!soft.supply_uncertain);
        assert_eq!(result.actions.len(), 1);
        assert_eq!(result.actions[0].action_type, ActionType::BlockedAllocation);
        assert_eq!(result.actions[0].target, ActionTarget::Requirement(id));
        assert!(result.planned_orders.is_empty());
        Ok(())
    }

    #[test]
    fn hold_prevents_purchases_for_every_planning_method() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("custom-part");
        b.buy(&item, 1);
        b.sale(&item, 3, 5);
        let template = b.build();

        for method in [
            PlanningMethod::Mrp,
            PlanningMethod::None,
            PlanningMethod::Rop,
        ] {
            let mut snapshot = template.clone();
            let policy = &mut snapshot.policies[0];
            policy.requires_engineering_def = true;
            policy.planning_method = method;
            if method == PlanningMethod::Rop {
                policy.lot_sizing_rule = LotSizingRule::Foq;
                policy.fixed_order_qty = Some(Decimal::TEN);
                policy.reorder_point_qty = Some(Decimal::ONE);
            }
            let result = net(&snapshot)?;
            assert!(result.planned_orders.is_empty());
            assert_eq!(result.actions.len(), 1);
            assert_hold(&result.actions[0], &result.requirements[0], 3);
        }
        Ok(())
    }

    #[test]
    fn held_component_retains_its_parent_work_order_dependency() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let machine = b.item("machine");
        let part = b.item("custom-part");
        let bom = b.bom(&machine);
        b.component(&bom, &part, 2);
        b.make(&machine, &bom, 3);
        b.sale(&machine, 4, 8);
        let mut snapshot = b.build();
        snapshot.policies[1].requires_engineering_def = true;

        let result = net(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1);
        let work = &result.planned_orders[0];
        assert_eq!(work.node, machine);
        assert_eq!(result.requirements.len(), 2);
        let child = &result.requirements[1];
        assert_eq!(child.node, part);
        assert_eq!(child.need_date, day(5));
        assert_eq!(
            child.enables_supply,
            Some(EnabledSupply::PlannedOrder(work.id))
        );
        assert_eq!(result.actions.len(), 1);
        assert_hold(&result.actions[0], child, 8);
        Ok(())
    }

    #[test]
    fn firmed_receipt_leaves_only_the_second_sale_partly_open() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("custom-pump");
        let second = b.sale(&item, 6, 4);
        let first = b.sale(&item, 4, 3);
        let firm = b.firm_planned_order(&item, 7, 2, OrderType::Work);
        let mut snapshot = b.build();
        snapshot.policies[0].requires_engineering_def = true;

        let result = net(&snapshot)?;
        assert_eq!(result.requirements[0].demand, first);
        assert!(!result.requirements[0].at_risk);
        assert_eq!(result.requirements[1].demand, second);
        assert_eq!(result.peggings.len(), 2);
        assert_eq!(result.peggings[0].supply, firm);
        assert_eq!(result.peggings[0].pegged_qty, Decimal::from(4));
        assert_eq!(result.peggings[1].supply, firm);
        assert_eq!(result.peggings[1].pegged_qty, Decimal::from(3));
        assert_eq!(result.actions.len(), 1);
        assert_hold(&result.actions[0], &result.requirements[1], 3);
        Ok(())
    }

    #[test]
    fn existing_receipt_can_cover_a_need_at_the_calculation_horizon() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("custom-part");
        b.buy(&item, 1);
        b.sale(&item, 8, 2);
        let receipt = b.po(&item, 8, 180);
        let mut snapshot = b.build();
        snapshot.policies[0].requires_engineering_def = true;

        let result = net(&snapshot)?;
        assert_eq!(result.peggings.len(), 1);
        let peg = &result.peggings[0];
        assert_eq!(peg.supply, receipt);
        assert_eq!(peg.pegged_qty, Decimal::from(8));
        assert_eq!(peg.effective_avail_date, Some(day(180)));
        assert!(peg.late);
        assert!(result.actions.is_empty());
        assert!(result.planned_orders.is_empty());
        Ok(())
    }

    #[test]
    fn holds_follow_requirement_order_under_shuffled_rows() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("custom-valve");
        let later = b.sale(&item, 4, 6);
        let earlier = b.sale(&item, 7, 3);
        b.po(&item, 2, 2);
        b.po(&item, 3, 2);
        let mut snapshot = b.build();
        snapshot.policies[0].requires_engineering_def = true;

        let result = net(&snapshot)?;
        assert_eq!(result.requirements[0].demand, earlier);
        assert_eq!(result.requirements[1].demand, later);
        assert_eq!(result.actions.len(), 2);
        assert_hold(&result.actions[0], &result.requirements[0], 2);
        assert_hold(&result.actions[1], &result.requirements[1], 4);
        snapshot.demands.reverse();
        snapshot.supplies.reverse();
        assert_eq!(net(&snapshot)?, result);
        Ok(())
    }
}
