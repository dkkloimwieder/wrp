//! Protect safety stock and reorder levels using settled dates.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{AssignmentIndex, Dates};
use crate::{
    ActionMessage, ActionTarget, ActionType, CompactPlanningResult, PeggingType, PlanError,
    PlanningSnapshot, SafetyStockPolicy, SupplyRef, net::SafetyFloor, qty,
};

/// Free stock above the protected quantity after each day's needs.
#[derive(Debug)]
pub(super) struct Margin<'a> {
    pub(super) distant: &'a BTreeMap<SupplyRef, Decimal>,
    pub(super) policy: SafetyStockPolicy,
    pub(super) protects_reorder_level: bool,
    pub(super) by_date: BTreeMap<NaiveDate, Decimal>,
}

/// Compute the margin for receipt advice and report shortages only for hard floors.
pub(super) fn report<'a>(
    floor: &'a SafetyFloor,
    snapshot: &PlanningSnapshot,
    dates: &Dates,
    assignments: &AssignmentIndex,
    result: &mut CompactPlanningResult,
) -> Result<Margin<'a>, PlanError> {
    let snapshot_date = snapshot.snapshot_date;
    let mut changes = BTreeMap::from([(snapshot_date, Decimal::ZERO)]);
    let available = |key: &SupplyRef| match key {
        SupplyRef::AggregatedInventory(_) | SupplyRef::LotInventory { .. } => Some(snapshot_date),
        SupplyRef::HardInventory { .. } => None,
        _ => dates[key].date().map(|date| date.max(snapshot_date)),
    };
    for (key, amount) in floor
        .unassigned
        .iter()
        .map(|(key, amount)| (key, amount))
        .chain(&floor.distant)
    {
        let Some(date) = available(key) else { continue };
        let change = changes.entry(date).or_default();
        *change = qty::checked_add(*change, *amount)?;
    }
    let mut expiries = BTreeMap::new();
    for &(last, amount) in &floor.expiring {
        let opening = changes.entry(snapshot_date).or_default();
        *opening = qty::checked_add(*opening, amount)?;
        if let Some(date) = last.succ_opt() {
            let loss = expiries.entry(date).or_default();
            *loss = qty::checked_add(*loss, amount)?;
            changes.entry(date).or_default();
        }
    }
    // The balances contain only leftovers. Add each soft peg for just the
    // interval when it was free. Hard reservations never enter the balance.
    for position in floor.requirements.clone() {
        let row = &result.requirements[position];
        for &i in assignments.stock(position).pegs {
            let peg = &result.peggings[i];
            if peg.pegging_type == PeggingType::Hard || peg.supply_uncertain {
                continue;
            }
            // Receipts admitted only for retained needs never entered free stock.
            if matches!(peg.supply, SupplyRef::External { .. })
                && peg.effective_avail_date > Some(snapshot.calc_horizon_date)
            {
                continue;
            }
            if let Some(date) = available(&peg.supply)
                && date < row.need_date
            {
                let start = changes.entry(date).or_default();
                *start = qty::checked_add(*start, peg.pegged_qty)?;
                let end = changes.entry(row.need_date).or_default();
                *end = qty::checked_sub(*end, peg.pegged_qty)?;
            }
        }
    }
    let mut free = Decimal::ZERO;
    let mut pending = result.actions.len();
    for (&date, change) in &mut changes {
        // Expiry takes effect before the day's refill. Report even a gap
        // recovered the same day, but protect the closing balance for advice.
        let previous = free;
        if let Some(&loss) = expiries.get(&date) {
            free = qty::checked_sub(free, loss)?;
        }
        let opening = free;
        free = qty::checked_add(free, *change)?;
        *change = qty::checked_sub(free, floor.protected_qty)?;
        if floor.policy == SafetyStockPolicy::Soft {
            continue;
        }
        let low = if opening < previous {
            opening.min(free)
        } else {
            free
        };
        if low < floor.safety_stock_qty && (date == snapshot_date || low < previous) {
            let gap = qty::checked_sub(floor.safety_stock_qty, low)?;
            result.actions.push(ActionMessage {
                node: floor.node.clone(),
                target: ActionTarget::ItemSitePool,
                action_type: ActionType::Shortage,
                scheduled_date: Some(date),
                suggested_date: None,
                scheduled_qty: Some(gap),
                suggested_qty: None,
                reason: format!("Free stock is {gap} units below the hard safety stock floor."),
            });
        }
        if free >= floor.safety_stock_qty {
            for message in &mut result.actions[pending..] {
                message.suggested_date = Some(date);
            }
            pending = result.actions.len();
        }
    }
    Ok(Margin {
        distant: &floor.distant,
        policy: floor.policy,
        protects_reorder_level: floor.protected_qty > floor.safety_stock_qty,
        by_date: changes,
    })
}
