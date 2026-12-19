//! Receipt advice from final assignments and projected dates. No supply or peg is moved.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{Assignments, Dates, Projected, Timing, peg_date};
use crate::{
    Action, ActionMessage, AllocationKind, PlanError, PlanningResult, PlanningSnapshot,
    PoolNodeKey, ReqId, SupplyKind, SupplyOccurrence, SupplyRef, net, qty,
    schedule::{CalendarIndex, add_gr_days, receipt_by},
};

#[derive(Default)]
struct PoolDemand {
    review_uncertain: bool,
    late_pegs: Vec<(Projected, Decimal)>,
}

/// Assess unused balances and the earliest assigned need from the same final pegs.
///
/// A delayed safety stock refill has no customer peg, so its unused alternative retains `excess_within_horizon`.
pub(super) fn run(
    snapshot: &PlanningSnapshot,
    calendars: &CalendarIndex<'_>,
    assignments: &BTreeMap<ReqId, Assignments>,
    dates: &Dates,
    unassigned: &[net::UnassignedReceipt<'_>],
    mut margins: BTreeMap<&PoolNodeKey, BTreeMap<NaiveDate, Decimal>>,
    result: &mut PlanningResult,
) -> Result<(), PlanError> {
    let mut pools = BTreeMap::<&PoolNodeKey, PoolDemand>::new();
    for balance in unassigned {
        pools.entry(&balance.receipt.node).or_default();
    }
    let mut delayed = BTreeSet::new();
    for order in &result.planned_orders {
        let Some(pool) = pools.get_mut(&order.node) else {
            continue;
        };
        pool.review_uncertain = true;
        if order
            .projected_available_date
            .is_none_or(|d| d > order.available_date)
        {
            delayed.insert(SupplyRef::Planned(order.id));
        }
    }
    // Firming freezes the order, but its inputs can still delay the same peg.
    for receipt in &snapshot.supplies {
        if receipt.kind != SupplyKind::Commitment || !pools.contains_key(&receipt.node) {
            continue;
        }
        let key = SupplyRef::External {
            kind: receipt.kind,
            id: receipt.id.clone(),
        };
        if Timing::Existing(receipt).late_or_unknown(dates[&key]) {
            delayed.insert(key);
        }
    }
    let mut earliest = BTreeMap::new();
    for row in &result.requirements {
        let Some(input) = assignments.get(&row.id) else {
            continue;
        };
        if !input.unassigned.is_zero()
            && let Some(pool) = pools.get_mut(&row.node)
        {
            pool.review_uncertain = true;
        }
        for &i in &input.pegs {
            let peg = &result.peggings[i];
            match (&peg.supply, peg_date(peg, dates)) {
                (supply, projected)
                    if (peg.is_late || projected == Projected::Unknown)
                        && delayed.contains(supply) =>
                {
                    pools
                        .entry(&row.node)
                        .or_default()
                        .late_pegs
                        .push((projected, peg.pegged_qty));
                }
                (SupplyRef::External { kind, id }, Projected::On(available)) => {
                    let (need, _, reserved) = earliest.entry((*kind, id)).or_insert((
                        row.need_date,
                        available,
                        Decimal::ZERO,
                    ));
                    *need = (*need).min(row.need_date);
                    if peg.allocation_kind == AllocationKind::Hard {
                        *reserved = qty::checked_add(*reserved, peg.pegged_qty)?;
                    }
                }
                _ => {}
            }
        }
    }
    if !pools.is_empty() {
        classify(unassigned, dates, pools, &mut result.actions)?;
    }
    if earliest.is_empty() {
        return Ok(());
    }
    let policies: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .map(|p| ((&p.item_id, &p.site_location_id), p))
        .collect();
    let mut receipts: Vec<_> = snapshot.supplies.iter().collect();
    receipts.sort_unstable_by_key(|s| (&s.durable_key, s.kind, &s.id));
    for receipt in receipts {
        // Commitments are frozen. Only the undispatched leg of a transfer can move.
        if !matches!(
            receipt.kind,
            SupplyKind::PurchaseOrderLine
                | SupplyKind::PurchaseOrderLineRelease
                | SupplyKind::WorkOrder
                | SupplyKind::TransferAwaitingDispatch
        ) {
            continue;
        }
        let Some(&(need, available, reserved)) = earliest.get(&(receipt.kind, &receipt.id)) else {
            continue;
        };
        if available == need {
            continue;
        }
        let Some((scheduled, suggested)) =
            receipt_dates(receipt, snapshot.as_of_date, calendars, available, need)
        else {
            continue;
        };
        let node = &receipt.node;
        let policy = policies[&(&node.item_id, &node.site_location_id)];
        let shift = (suggested - scheduled).num_days();
        let action = if available > need && shift < -i64::from(policy.reschedule_in_dampener_days) {
            Action::Expedite
        } else if available < need && shift > i64::from(policy.reschedule_out_dampener_days) {
            // Only unreserved units support the floor. Each defer must leave
            // enough stock even if the planner follows all earlier advice.
            if let Some(margin) = margins.get_mut(node)
                && receipt.remaining_qty > reserved
            {
                // The deferred units can support the floor as soon as processing ends.
                let Ok(suggested_available) = calendars
                    .site(&node.site_location_id)
                    .and_then(|site| add_gr_days(&site, suggested, receipt.gr_processing_days))
                else {
                    continue;
                };
                let gap = available..suggested_available.max(available);
                let free = qty::checked_sub(receipt.remaining_qty, reserved)?;
                if margin.range(gap.clone()).any(|(_, &qty)| qty < free) {
                    continue;
                }
                for (_, qty) in margin.range_mut(gap) {
                    *qty = qty::checked_sub(*qty, free)?;
                }
            }
            Action::Defer
        } else {
            continue;
        };
        result.actions.push(ActionMessage {
            node: node.clone(),
            target: net::receipt_target(receipt),
            action,
            scheduled_date: Some(scheduled),
            suggested_date: Some(suggested),
            scheduled_qty: Some(receipt.remaining_qty),
            suggested_qty: None,
            reason: format!("The earliest assigned need is on {need}. Receive by {suggested} to allow for goods processing."),
        });
    }
    Ok(())
}

// Keep the documented pool order even though the decision waits for projection.
fn classify(
    unassigned: &[net::UnassignedReceipt<'_>],
    dates: &Dates,
    mut pools: BTreeMap<&PoolNodeKey, PoolDemand>,
    actions: &mut Vec<ActionMessage>,
) -> Result<(), PlanError> {
    let mut previous = std::mem::take(actions).into_iter();
    let mut copied = 0;
    for group in unassigned.chunk_by(|a, b| a.receipt.node == b.receipt.node) {
        let end = group[0].after_actions;
        actions.extend(previous.by_ref().take(end - copied));
        copied = end;
        let mut pool = pools.remove(&group[0].receipt.node).unwrap_or_default();
        let affected = displaced(group, dates, &mut pool.late_pegs)?;
        let mut reviews = Vec::new();
        for (balance, amount) in group.iter().zip(affected) {
            let receipt = balance.receipt;
            let item = &receipt.node.item_id.0;
            let (action, quantity, reason) = if !amount.is_zero() {
                (
                    Action::ReviewDisplacedReceipt,
                    amount,
                    format!(
                        "Review the receipt for item {item} as an alternative for {amount} units of late or uncertain supply."
                    ),
                )
            } else if balance.uncertain && pool.review_uncertain {
                (
                    Action::ReviewDisplacedReceipt,
                    balance.quantity,
                    format!("The uncertain receipt for item {item} could not cover demand."),
                )
            } else {
                (
                    Action::ExcessWithinHorizon,
                    balance.quantity,
                    format!(
                        "The receipt for item {item} has {} unassigned units.",
                        balance.quantity
                    ),
                )
            };
            let message = ActionMessage {
                node: receipt.node.clone(),
                target: net::receipt_target(receipt),
                action,
                scheduled_date: balance.scheduled_date,
                suggested_date: None,
                scheduled_qty: Some(quantity),
                suggested_qty: None,
                reason,
            };
            if action == Action::ReviewDisplacedReceipt {
                reviews.push(message);
            } else {
                actions.push(message);
            }
        }
        actions.append(&mut reviews);
    }
    actions.extend(previous);
    Ok(())
}

// Netting already exhausted eligible receipts through each proposal's nominal day.
// For review only, Unknown sorts after every reliable dated receipt.
// Count each pegged unit once, without changing its assignment.
fn displaced(
    group: &[net::UnassignedReceipt<'_>],
    dates: &Dates,
    late: &mut [(Projected, Decimal)],
) -> Result<Vec<Decimal>, PlanError> {
    let mut affected = vec![Decimal::ZERO; group.len()];
    if late.is_empty() {
        return Ok(affected);
    }
    let mut candidates = Vec::new();
    for (index, balance) in group.iter().enumerate() {
        if balance.uncertain {
            continue;
        }
        let receipt = balance.receipt;
        let key = SupplyRef::External {
            kind: receipt.kind,
            id: receipt.id.clone(),
        };
        if let Some(date) = dates[&key].date() {
            candidates.push((date, &receipt.durable_key, index));
        }
    }
    candidates.sort_unstable();
    late.sort_unstable_by_key(|&(date, _)| date);
    let mut pegs = late.iter_mut().peekable();
    for (date, _, index) in candidates {
        let mut remaining = group[index].quantity;
        while !remaining.is_zero() {
            let Some((arrival, quantity)) = pegs.peek_mut() else {
                break;
            };
            if *arrival <= Projected::On(date) || quantity.is_zero() {
                pegs.next();
                continue;
            }
            let take = remaining.min(*quantity);
            *quantity = qty::checked_sub(*quantity, take)?;
            remaining = qty::checked_sub(remaining, take)?;
        }
        affected[index] = qty::checked_sub(group[index].quantity, remaining)?;
    }
    Ok(affected)
}

/// A bounded calendar search can fail without invalidating settled coverage.
fn receipt_dates(
    receipt: &SupplyOccurrence,
    as_of: NaiveDate,
    calendars: &CalendarIndex<'_>,
    available: NaiveDate,
    need: NaiveDate,
) -> Option<(NaiveDate, NaiveDate)> {
    let physical = receipt.revised_eta.or(receipt.fixed_receipt_date)?;
    let site = calendars.site(&receipt.node.site_location_id).ok()?;
    let processing = receipt.gr_processing_days;
    // A delayed input can move the projected receipt past its original date.
    let (nominal, _) = net::receipt_timing(receipt, as_of, calendars).ok()?;
    let scheduled = if nominal == Some(available) {
        physical
    } else {
        receipt_by(&site, available, processing).ok()?
    };
    let suggested = if receipt.kind == SupplyKind::TransferAwaitingDispatch {
        let origin = receipt.src_site_location_id.as_ref()?;
        let route = calendars
            .transfer(origin, site, receipt.remaining_run_days?)
            .ok()?;
        let order = route.schedule(need, processing).ok()?;
        (order.available_date <= need).then_some(order.receipt_date)?
    } else {
        let deadline = receipt_by(&site, need, processing).ok()?;
        site.next_working_day(deadline.max(as_of)).ok()?
    };
    Some((scheduled, suggested))
}
