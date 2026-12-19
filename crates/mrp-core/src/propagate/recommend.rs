//! Advisory receipt dates from final assignments. No supply or peg is moved.

use std::collections::BTreeMap;

use chrono::NaiveDate;

use super::Assignments;
use crate::{
    Action, ActionMessage, PlanningResult, PlanningSnapshot, ReqId, SupplyKind, SupplyOccurrence,
    SupplyRef, net,
    schedule::{CalendarIndex, receipt_by},
};

/// Evaluate existing receipts once against the earliest need using each receipt.
pub(super) fn run(
    snapshot: &PlanningSnapshot,
    calendars: &CalendarIndex<'_>,
    assignments: &BTreeMap<ReqId, Assignments>,
    result: &mut PlanningResult,
) {
    let mut earliest = BTreeMap::new();
    for row in &result.requirements {
        let Some(input) = assignments.get(&row.id) else {
            continue;
        };
        for &i in &input.pegs {
            let peg = &result.peggings[i];
            if let SupplyRef::External { kind, id } = &peg.supply
                && !peg.supply_uncertain
                && let Some(available) = peg.effective_avail_date
            {
                let (need, _) = earliest
                    .entry((*kind, id))
                    .or_insert((row.need_date, available));
                *need = (*need).min(row.need_date);
            }
        }
    }
    if earliest.is_empty() {
        return;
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
        let Some(&(need, available)) = earliest.get(&(receipt.kind, &receipt.id)) else {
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
        receipt_by(&site, need, processing).ok()?
    };
    Some((scheduled, suggested))
}
