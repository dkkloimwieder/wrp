//! Honor existing reservations before assigning any free supply (section 4.3).

use std::collections::BTreeMap;

use rust_decimal::Decimal;

use super::state::PoolState;
use crate::{
    ActionMessage, ActionTarget, ActionType, Pegging, PeggingType, PlanError, Requirement,
    SupplyRef, error, qty,
};

/// Deduct each validated allocation portion from both balances in allocation order.
pub(super) fn pre_match(
    pool: &mut PoolState<'_>,
    requirements: &[Requirement],
    peggings: &mut Vec<Pegging>,
    actions: &mut Vec<ActionMessage>,
) -> Result<(), PlanError> {
    if pool.allocations.is_empty() {
        return Ok(());
    }
    // Only snapshot demands can carry reservations. Validation makes their keys unique.
    let by_demand: BTreeMap<_, _> = requirements
        .iter()
        .filter(|r| super::is_snapshot_requirement(&r.demand, r.parent_requirement_id))
        .map(|r| (&r.demand, r))
        .collect();
    for allocation in &pool.allocations {
        let Some(&requirement) = by_demand.get(&allocation.demand) else {
            return Err(error::internal_invariant(format!(
                "missing requirement for validated allocation {allocation:?}"
            )));
        };
        let Some(open) = pool.open_qty.get_mut(&requirement.id) else {
            return Err(error::internal_invariant(format!(
                "missing open balance for requirement {:?}",
                requirement.id
            )));
        };
        let Some(supply) = pool.supplies.get_mut(&allocation.supply) else {
            return Err(error::internal_invariant(format!(
                "missing supply for validated allocation {allocation:?}"
            )));
        };
        let quantity = allocation.open_qty;
        if quantity > *open {
            return Err(error::internal_invariant(format!(
                "validated allocation {allocation:?} exceeds open demand {open}"
            )));
        }
        if quantity > supply.remaining_qty {
            return Err(error::internal_invariant(format!(
                "validated allocation {allocation:?} exceeds remaining supply {}",
                supply.remaining_qty
            )));
        }
        *open = qty::checked_sub(*open, quantity)?;
        supply.remaining_qty = qty::checked_sub(supply.remaining_qty, quantity)?;

        let effective_avail_date = supply.netting_date.filter(|_| !supply.uncertain);
        peggings.push(Pegging {
            requirement_id: requirement.id,
            pegging_type: PeggingType::Hard,
            allocation_line_id: Some(allocation.allocation_line_id.clone()),
            supply: allocation.supply.clone(),
            effective_avail_date,
            supply_uncertain: supply.uncertain,
            pegged_qty: quantity,
            late: effective_avail_date.is_some_and(|date| date > requirement.need_date),
        });
        if supply.uncertain
            && let SupplyRef::HardInventory { inventory_id } = &allocation.supply
        {
            actions.push(ActionMessage {
                node: requirement.node.clone(),
                target: ActionTarget::Requirement(requirement.id),
                action_type: ActionType::BlockedAllocation,
                scheduled_date: None,
                suggested_date: None,
                scheduled_qty: Some(quantity),
                suggested_qty: None,
                reason: format!("Reserved inventory {} is blocked.", inventory_id.0),
            });
        }
    }
    pool.queue
        .retain(|key| pool.supplies[key].remaining_qty > Decimal::ZERO);
    pool.beyond_horizon
        .retain(|key| pool.supplies[key].remaining_qty > Decimal::ZERO);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rust_decimal::Decimal;

    use crate::{
        ActionTarget, ActionType, PeggingType, PlanError, PlanningResult, PlanningSnapshot,
        fixture::{SnapshotBuilder, day},
        graph,
        net::{PlanState, state::PoolState},
        schedule::CalendarIndex,
        validate,
    };

    // Inspect a single stock pool before soft netting consumes the unassigned quantities.
    fn matched(snapshot: &PlanningSnapshot) -> Result<(PoolState<'_>, PlanningResult), PlanError> {
        validate(snapshot)?;
        let mut plan = PlanState::new(
            snapshot,
            &graph::build(snapshot)?,
            &CalendarIndex::new(snapshot)?,
        )?;
        let Some((pool_id, mut pool)) = plan.pending.values_mut().find_map(BTreeMap::pop_first)
        else {
            unreachable!("hard matching fixture must supply a pool");
        };
        plan.prepare_pool(&mut pool, &snapshot.policies[0], &pool_id)?;
        Ok((pool, plan.result))
    }

    #[test]
    fn on_hand_peg_preserves_the_inventory_and_allocation_keys() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.buy(&item, 1);
        let stock = b.hard_inventory(&item, 3);
        let sale = b.sale(&item, 3, 1);
        let line = b.hard_allocation(&stock, &sale, 3);
        let snapshot = b.build();
        let (pool, result) = matched(&snapshot)?;

        assert_eq!(result.peggings.len(), 1);
        let peg = &result.peggings[0];
        assert_eq!(peg.requirement_id, result.requirements[0].id);
        assert_eq!(peg.pegging_type, PeggingType::Hard);
        assert_eq!(peg.allocation_line_id, Some(line));
        assert_eq!(peg.supply, stock);
        assert_eq!(peg.pegged_qty, Decimal::from(3));
        assert_eq!(peg.effective_avail_date, None);
        assert!(!peg.supply_uncertain);
        assert!(!peg.late);
        assert_eq!(pool.open_qty[&peg.requirement_id], Decimal::ZERO);
        assert_eq!(pool.supplies[&stock].remaining_qty, Decimal::ZERO);
        assert!(result.actions.is_empty());
        Ok(())
    }

    #[test]
    fn split_po_reservation_keeps_late_and_on_time_matches() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.buy(&item, 1);
        let free = b.free_stock(&item, 10);
        let po = b.po(&item, 8, 1);
        let early = b.sale(&item, 3, 2);
        let on_time = b.sale(&item, 5, 3);
        let line = b.hard_allocation(&po, &early, 3);
        b.hard_allocation_portion(&line, &po, &on_time, 4);
        let mut snapshot = b.build();
        snapshot.supplies[0].available_date = Some(day(3));
        snapshot.hard_allocations.reverse();
        let (pool, result) = matched(&snapshot)?;

        assert_eq!(result.peggings.len(), 2);
        for peg in &result.peggings {
            assert_eq!(peg.pegging_type, PeggingType::Hard);
            assert_eq!(peg.allocation_line_id.as_ref(), Some(&line));
            assert_eq!(peg.supply, po);
            assert_eq!(peg.effective_avail_date, Some(day(3)));
            assert!(!peg.supply_uncertain);
        }
        let late = &result.peggings[0];
        let timely = &result.peggings[1];
        assert!(late.late);
        assert_eq!(late.requirement_id, result.requirements[0].id);
        assert_eq!(late.pegged_qty, Decimal::from(3));
        assert_eq!(pool.open_qty[&late.requirement_id], Decimal::ZERO);
        assert!(!timely.late);
        assert_eq!(timely.requirement_id, result.requirements[1].id);
        assert_eq!(timely.pegged_qty, Decimal::from(4));
        assert_eq!(pool.open_qty[&timely.requirement_id], Decimal::ONE);
        assert_eq!(pool.supplies[&po].remaining_qty, Decimal::ONE);
        assert_eq!(pool.supplies[&free].remaining_qty, Decimal::from(10));
        assert_eq!(pool.queue, [free, po]);
        Ok(())
    }

    #[test]
    fn a_fully_reserved_revised_po_leaves_the_queue() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.buy(&item, 1);
        let po = b.po(&item, 2, -1);
        let sale = b.sale(&item, 2, 4);
        b.hard_allocation(&po, &sale, 2);
        let mut snapshot = b.build();
        snapshot.supplies[0].revised_eta_date = Some(day(2));
        snapshot.supplies[0].gr_processing_days = 1;
        let (pool, result) = matched(&snapshot)?;

        assert_eq!(result.peggings[0].effective_avail_date, Some(day(3)));
        assert!(!result.peggings[0].late);
        assert!(!result.peggings[0].supply_uncertain);
        assert_eq!(pool.supplies[&po].remaining_qty, Decimal::ZERO);
        assert!(pool.queue.is_empty());
        Ok(())
    }

    #[test]
    fn overdue_po_stays_reserved_without_a_date_or_blocked_action() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.buy(&item, 1);
        let po = b.po(&item, 5, -1);
        let sale = b.sale(&item, 5, 2);
        b.hard_allocation(&po, &sale, 5);
        let mut snapshot = b.build();
        // Even a nominal availability after need is unreliable without a revised ETA.
        snapshot.supplies[0].available_date = Some(day(3));
        let (pool, result) = matched(&snapshot)?;

        let peg = &result.peggings[0];
        assert_eq!(peg.supply, po);
        assert_eq!(peg.pegged_qty, Decimal::from(5));
        assert!(peg.supply_uncertain);
        assert_eq!(peg.effective_avail_date, None);
        assert!(!peg.late);
        assert_eq!(pool.open_qty[&peg.requirement_id], Decimal::ZERO);
        assert_eq!(pool.supplies[&po].remaining_qty, Decimal::ZERO);
        assert!(result.actions.is_empty());
        Ok(())
    }

    #[test]
    fn row_08_blocked_stock_leaves_only_four_open_for_soft_netting() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.buy(&item, 1);
        let free = b.free_stock(&item, 4);
        let blocked = b.blocked_inventory(&item, 6);
        let sale = b.sale(&item, 10, 2);
        let line = b.hard_allocation(&blocked, &sale, 6);
        let snapshot = b.build();
        let (pool, result) = matched(&snapshot)?;

        let requirement = &result.requirements[0];
        assert_eq!(result.peggings.len(), 1);
        let peg = &result.peggings[0];
        assert_eq!(peg.requirement_id, requirement.id);
        assert_eq!(peg.pegging_type, PeggingType::Hard);
        assert_eq!(peg.allocation_line_id, Some(line));
        assert_eq!(peg.supply, blocked);
        assert_eq!(peg.pegged_qty, Decimal::from(6));
        assert!(peg.supply_uncertain);
        assert_eq!(peg.effective_avail_date, None);
        assert!(!peg.late);
        assert_eq!(pool.supplies[&blocked].remaining_qty, Decimal::ZERO);
        assert_eq!(pool.supplies[&free].remaining_qty, Decimal::from(4));
        assert_eq!(pool.open_qty[&requirement.id], Decimal::from(4));
        assert_eq!(requirement.uncovered_qty, Decimal::from(10));
        assert_eq!(requirement.projected_coverage_date, None);
        assert!(!requirement.at_risk);
        assert_eq!(result.actions.len(), 1);
        let message = &result.actions[0];
        assert_eq!(message.node, item);
        assert_eq!(message.action_type, ActionType::BlockedAllocation);
        assert_eq!(message.target, ActionTarget::Requirement(requirement.id));
        assert_eq!(message.scheduled_qty, Some(Decimal::from(6)));
        assert_eq!(pool.queue, [free]);
        Ok(())
    }
}
