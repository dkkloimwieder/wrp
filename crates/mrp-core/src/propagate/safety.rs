//! Report hard floor breaches using settled dates, without reassigning supply.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{Assignments, Dates};
use crate::{
    ActionMessage, ActionTarget, ActionType, PeggingType, PlanError, PlanningResult,
    PlanningSnapshot, ReqId, SupplyRef, net::HardFloor, qty,
};

/// Recover only when dependable free stock reaches the floor after the day's needs.
/// Return the margin above the floor at each balance change for reschedule-out advice.
pub(super) fn report(
    floor: &HardFloor,
    snapshot: &PlanningSnapshot,
    dates: &Dates,
    assignments: &BTreeMap<ReqId, Assignments>,
    result: &mut PlanningResult,
) -> Result<BTreeMap<NaiveDate, Decimal>, PlanError> {
    let snapshot_date = snapshot.snapshot_date;
    let mut changes = BTreeMap::from([(snapshot_date, Decimal::ZERO)]);
    let available = |key: &SupplyRef| match key {
        SupplyRef::AggregatedInventory(_) => Some(snapshot_date),
        SupplyRef::HardInventory { .. } => None,
        _ => dates[key].date().map(|date| date.max(snapshot_date)),
    };
    for (key, amount) in &floor.unassigned {
        let Some(date) = available(key) else { continue };
        let change = changes.entry(date).or_default();
        *change = qty::checked_add(*change, *amount)?;
    }
    // The queue contains only leftovers. Add each soft peg for just the
    // interval when it was free. Hard reservations never enter the balance.
    for row in &result.requirements[floor.requirements.clone()] {
        for &i in &assignments[&row.id].pegs {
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
        free = qty::checked_add(free, *change)?;
        if free >= floor.quantity {
            for message in &mut result.actions[pending..] {
                message.suggested_date = Some(date);
            }
            pending = result.actions.len();
        } else if date == snapshot_date || *change < Decimal::ZERO {
            let gap = qty::checked_sub(floor.quantity, free)?;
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
        *change = qty::checked_sub(free, floor.quantity)?;
    }
    Ok(changes)
}
