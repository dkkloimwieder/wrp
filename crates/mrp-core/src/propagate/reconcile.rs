//! Settle requirement coverage and check conservation after propagation (section 4.4).

use std::collections::BTreeMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{AssignmentIndex, Assignments};
use crate::{
    Pegging, PlanError, PlanningResult, PlanningSnapshot, ReqId, Requirement, SupplyRef, error, qty,
};

/// Classify settled pegs, roll up nonstock needs, then verify both sides of the ledger.
pub(super) fn run(
    snapshot: &PlanningSnapshot,
    result: &mut PlanningResult,
    assignments: &AssignmentIndex,
) -> Result<(), PlanError> {
    let mut phantoms = BTreeMap::new();
    for (index, row) in result.requirements.iter_mut().enumerate() {
        if let Some(input) = assignments.get(row.id) {
            settle(row, input, &result.peggings, snapshot.snapshot_date)?;
        } else {
            // Only expanded phantoms are absent from the assignment index.
            phantoms.insert(
                row.id,
                Phantom {
                    index,
                    children: Vec::new(),
                    pending: 0,
                },
            );
        }
    }
    roll_up(&mut result.requirements, phantoms, snapshot.snapshot_date);
    for row in &result.requirements {
        if let Some(input) = assignments.get(row.id) {
            check_requirement(row, input, &result.peggings)?;
        }
    }

    check_supplies(snapshot, result)
}

fn settle(
    row: &mut Requirement,
    input: Assignments<'_>,
    pegs: &[Pegging],
    snapshot_date: NaiveDate,
) -> Result<(), PlanError> {
    let mut on_time = Decimal::ZERO;
    let mut late = Decimal::ZERO;
    let mut uncovered = input.unassigned;
    let mut latest = None;
    for &index in input.pegs {
        let peg = &pegs[index];
        let bucket = if peg.supply_uncertain {
            &mut uncovered
        } else if peg.late {
            &mut late
        } else {
            &mut on_time
        };
        *bucket = qty::checked_add(*bucket, peg.pegged_qty)?;
        latest = latest.max(peg.effective_avail_date);
    }
    row.covered_on_time_qty = on_time;
    row.covered_late_qty = late;
    row.uncovered_qty = uncovered;
    row.projected_coverage_date = uncovered
        .is_zero()
        .then_some(latest.unwrap_or(snapshot_date));
    // Netting already marked outstanding engineering holds.
    row.at_risk |= uncovered > Decimal::ZERO || late > Decimal::ZERO;
    Ok(())
}

struct Phantom {
    index: usize,
    children: Vec<usize>,
    pending: usize,
}

fn roll_up(
    rows: &mut [Requirement],
    mut phantoms: BTreeMap<ReqId, Phantom>,
    snapshot_date: NaiveDate,
) {
    if phantoms.is_empty() {
        return;
    }
    // Snapshot parent links can run in either direction in the ledger. Only
    // phantom children still need work, so count those before visiting parents.
    for (index, child) in rows.iter().enumerate() {
        let Some(parent) = child.parent_requirement_id else {
            continue;
        };
        let nested = phantoms.contains_key(&child.id);
        if let Some(phantom) = phantoms.get_mut(&parent) {
            phantom.children.push(index);
            phantom.pending += usize::from(nested);
        }
    }
    let mut ready: Vec<_> = phantoms
        .iter()
        .filter_map(|(&id, p)| (p.pending == 0).then_some(id))
        .collect();
    while let Some(id) = ready.pop() {
        let phantom = &phantoms[&id];
        let mut uncovered = false;
        let mut late = false;
        let mut latest = None;
        for &index in &phantom.children {
            let child = &rows[index];
            uncovered |= child.uncovered_qty > Decimal::ZERO;
            late |= child.covered_late_qty > Decimal::ZERO;
            latest = latest.max(child.projected_coverage_date);
        }
        let row = &mut rows[phantom.index];
        let full = row.required_qty;
        let zero = Decimal::ZERO;
        (
            row.covered_on_time_qty,
            row.covered_late_qty,
            row.uncovered_qty,
        ) = if uncovered {
            (zero, zero, full)
        } else if late {
            (zero, full, zero)
        } else {
            (full, zero, zero)
        };
        row.projected_coverage_date = (!uncovered).then_some(latest.unwrap_or(snapshot_date));
        row.at_risk = uncovered || late;
        if let Some(parent) = row
            .parent_requirement_id
            .and_then(|id| phantoms.get_mut(&id))
        {
            parent.pending -= 1;
            if parent.pending == 0 {
                ready.push(rows[parent.index].id);
            }
        }
    }
    // Cyclic snapshot parent links cannot establish coverage. Keep the full
    // unassigned quantity from netting for these rows and their ancestors.
    for phantom in phantoms.values().filter(|p| p.pending != 0) {
        rows[phantom.index].at_risk = true;
    }
}

fn check_requirement(
    row: &Requirement,
    input: Assignments<'_>,
    pegs: &[Pegging],
) -> Result<(), PlanError> {
    // Recompute from the dates independently of the late flags used to settle.
    let mut total = Decimal::ZERO;
    let mut on_time = Decimal::ZERO;
    let mut late = Decimal::ZERO;
    let mut uncertain = Decimal::ZERO;
    for &index in input.pegs {
        let peg = &pegs[index];
        let amount = peg.pegged_qty;
        total = qty::checked_add(total, amount)?;
        if peg.supply_uncertain {
            uncertain = qty::checked_add(uncertain, amount)?;
        } else if peg
            .effective_avail_date
            .is_some_and(|date| date > row.need_date)
        {
            late = qty::checked_add(late, amount)?;
        } else {
            on_time = qty::checked_add(on_time, amount)?;
        }
    }
    let id = row.id;
    let required = row.required_qty;
    if total > required {
        return Err(error::internal_invariant(format!(
            "requirement {id:?} has {total} pegged but requires {required}"
        )));
    }
    if row.covered_on_time_qty != on_time {
        return Err(error::internal_invariant(format!(
            "requirement {id:?} has {} on time but on-time pegs total {on_time}",
            row.covered_on_time_qty
        )));
    }
    if row.covered_late_qty != late {
        return Err(error::internal_invariant(format!(
            "requirement {id:?} has {} late but late pegs total {late}",
            row.covered_late_qty
        )));
    }
    let unassigned = qty::checked_sub(required, total)?;
    let residual = qty::checked_sub(qty::checked_sub(required, on_time)?, late)?;
    if row.uncovered_qty != residual || residual != qty::checked_add(unassigned, uncertain)? {
        return Err(error::internal_invariant(format!(
            "requirement {id:?} has {} uncovered but {residual} remaining, {unassigned} unassigned and {uncertain} uncertain",
            row.uncovered_qty
        )));
    }
    Ok(())
}

#[derive(Default)]
struct Balance {
    pegged: Decimal,
    available: Decimal,
}

fn check_supplies(snapshot: &PlanningSnapshot, result: &PlanningResult) -> Result<(), PlanError> {
    // Unused supplies have zero assigned. Accumulate only referenced balances,
    // so stock outside this run's subsidiary scope never enters the arithmetic.
    let mut balances = BTreeMap::<&SupplyRef, Balance>::new();
    let mut planned = vec![Decimal::ZERO; result.planned_orders.len()];
    for peg in &result.peggings {
        if let SupplyRef::Planned(id) = peg.supply {
            let Some(sum) = planned.get_mut(id.slot()) else {
                return Err(error::internal_invariant(format!(
                    "unknown planned supply {id:?}"
                )));
            };
            *sum = qty::checked_add(*sum, peg.pegged_qty)?;
            continue;
        }
        let balance = balances.entry(&peg.supply).or_default();
        balance.pegged = qty::checked_add(balance.pegged, peg.pegged_qty)?;
    }
    // Match netting's small-fractions-first order for split free stock balances.
    let mut opening: Vec<_> = snapshot.opening_stock.iter().collect();
    opening.sort_unstable_by_key(|stock| (&stock.node, stock.free_qty));
    for stock in opening {
        if let Some(balance) = balances.get_mut(&SupplyRef::AggregatedInventory(stock.node.clone()))
        {
            balance.available = qty::checked_add(balance.available, stock.free_qty)?;
        }
        for (id, &amount) in &stock.hard_inventory {
            if let Some(balance) = balances.get_mut(&SupplyRef::HardInventory {
                inventory_id: id.clone(),
            }) {
                balance.available = amount;
            }
        }
    }
    for (node, lot_id, lot) in snapshot.expiring_stock() {
        if let Some(balance) = balances.get_mut(&SupplyRef::LotInventory {
            node: node.clone(),
            lot_id: lot_id.clone(),
        }) {
            balance.available = qty::checked_add(balance.available, lot.free_qty)?;
        }
    }
    for blocked in &snapshot.blocked_inventory {
        if let Some(balance) = balances.get_mut(&SupplyRef::HardInventory {
            inventory_id: blocked.inventory_id.clone(),
        }) {
            balance.available = blocked.quantity;
        }
    }
    for receipt in &snapshot.supplies {
        if let Some(balance) = balances.get_mut(&SupplyRef::External {
            supply_type: receipt.supply_type,
            id: receipt.id.clone(),
        }) {
            balance.available = receipt.remaining_qty;
        }
    }
    for (key, Balance { pegged, available }) in balances {
        if pegged > available {
            return Err(error::internal_invariant(format!(
                "supply {key:?} has {pegged} pegged but only {available} available"
            )));
        }
    }
    for (order, pegged) in result.planned_orders.iter().zip(planned) {
        if pegged > order.quantity {
            return Err(error::internal_invariant(format!(
                "supply {:?} has {pegged} pegged but only {} available",
                SupplyRef::Planned(order.id),
                order.quantity
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{PlanError, PlanningMethod, fixture::SnapshotBuilder, net, propagate, validate};

    fn corrupt_last_peg(stock: i32, needs: &[i32], amount: i32) -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("part");
        b.free_stock(&item, stock);
        for &need in needs {
            b.sale(&item, need, 2);
        }
        let mut snapshot = b.build();
        snapshot.policies[0].planning_method = PlanningMethod::None;
        let (calendars, graph) = validate::prepare(&snapshot)?;
        let (mut result, inputs) = net::run(&snapshot, &graph, &calendars)?;
        let Some(peg) = result.peggings.last_mut() else {
            unreachable!("expected a stock peg to corrupt");
        };
        peg.pegged_qty = amount.into();
        propagate::run(&snapshot, &calendars, inputs, &mut result)
    }

    #[test]
    fn excess_assignment_names_the_requirement() {
        let error = corrupt_last_peg(6, &[5], 6).unwrap_err();
        assert!(error.is_internal_invariant());
        assert!(
            error
                .to_string()
                .contains("requirement ReqId(1) has 6 pegged but requires 5")
        );
    }

    #[test]
    fn excess_assignment_names_the_supply() {
        // Each sale can take three, but the pool has only five between them.
        let error = corrupt_last_peg(5, &[3, 3], 3).unwrap_err();
        assert!(error.is_internal_invariant());
        let message = error.to_string();
        assert!(message.contains("supply AggregatedInventory"));
        assert!(message.contains("has 6 pegged but only 5 available"));
    }

    #[test]
    fn two_requirements_cannot_overdraw_one_planned_supply() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let part = b.item("part");
        b.buy(&part, 1);
        b.sale(&part, 3, 2);
        b.sale(&part, 3, 5);
        let snapshot = b.build();
        let mut result = crate::plan(&snapshot)?;
        // Change only the supply reference. Each requirement still has exactly three.
        result.peggings[1].supply = result.peggings[0].supply.clone();
        let error = super::check_supplies(&snapshot, &result).unwrap_err();
        assert!(error.is_internal_invariant());
        assert!(
            error
                .to_string()
                .contains("has 6 pegged but only 3 available")
        );
        Ok(())
    }
}
