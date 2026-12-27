//! Trace delayed original needs to joined lots after capacity and propagation.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    CompactPlanningResult, PlanningSnapshot, PoolNodeKey, SupplyRef,
    compact::{Row, Supply},
    propagate,
};

fn original(row: &Row<'_>) -> bool {
    row.details().is_some_and(|d| d.original)
}

pub(super) fn score(plan: &CompactPlanningResult<'_>) -> (usize, i64) {
    let mut unknown = 0;
    let mut days = 0;
    for row in plan.requirements.iter().filter(|r| original(r)) {
        match row.projected_coverage_date {
            None => unknown += 1,
            Some(date) => days += (date - row.need_date).num_days().max(0),
        }
    }
    (unknown, days)
}

pub(super) fn nodes(
    snapshot: &PlanningSnapshot,
    plan: &CompactPlanningResult<'_>,
) -> BTreeSet<PoolNodeKey> {
    let mut nodes = BTreeSet::new();
    if !snapshot.policies.iter().any(|p| p.combines_needs()) {
        return nodes;
    }
    let rows = &plan.requirements;
    let mut pending: Vec<_> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| {
            (original(row)
                && row
                    .projected_coverage_date
                    .is_none_or(|date| date > row.need_date))
            .then_some(i)
        })
        .collect();
    if pending.is_empty() {
        return nodes;
    }

    // Compare all users of each lot, including those that are on time.
    let mut first = vec![None; plan.planned_orders.len()];
    let mut joined = vec![false; first.len()];
    for peg in plan.peggings.iter() {
        if let Supply::Planned(id) = peg.supply {
            let i = peg.requirement_id.slot();
            let a = &rows[*first[id.slot()].get_or_insert(i)];
            let b = &rows[i];
            joined[id.slot()] |= a.need_date != b.need_date
                || a.enabled() != b.enabled()
                || a.parent() != b.parent();
        }
    }
    if !joined.contains(&true) {
        return nodes;
    }
    let eligible: BTreeSet<_> = snapshot
        .policies
        .iter()
        .filter(|p| p.combines_needs())
        .map(|p| (&p.item_id, &p.site_location_id))
        .collect();
    let mut inputs = BTreeMap::<SupplyRef, Vec<usize>>::new();
    let mut children = BTreeMap::<usize, Vec<usize>>::new();
    for (i, row) in rows.iter().enumerate() {
        if !original(row)
            && let Some(parent) = row.parent()
        {
            children.entry(parent.slot()).or_default().push(i);
        }
        if let Some(order) = row.enabled() {
            inputs
                .entry(propagate::enabled_key(&order))
                .or_default()
                .push(i);
        }
    }
    let mut pegs = vec![Vec::new(); rows.len()];
    for peg in plan.peggings.iter() {
        pegs[peg.requirement_id.slot()].push(peg);
    }
    // Consume each edge once, even for a cycle of existing orders.
    while let Some(i) = pending.pop() {
        if let Some(parts) = children.remove(&i) {
            pending.extend(parts);
        }
        for peg in pegs[i].drain(..) {
            if let Supply::Planned(id) = peg.supply
                && joined[id.slot()]
            {
                let node = rows[i].node.as_ref();
                if eligible.contains(&(&node.item_id, &node.site_location_id)) {
                    nodes.insert(node.clone());
                }
            }
            if let Some(parts) = inputs.remove(peg.supply().as_ref()) {
                pending.extend(parts);
            }
        }
    }
    nodes
}
