//! Once all possible parents have exploded, the earliest open need is stable.

use super::{Catalog, PlanState, SourcingGraph};
use crate::{NodeKey, PlanError, error, qty};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn visit<'a>(
    graph: &SourcingGraph,
    catalog: &Catalog<'_>,
    plan: &mut PlanState<'a>,
    mut process: impl FnMut(&NodeKey, &mut PlanState<'a>) -> Result<(), PlanError>,
) -> Result<(), PlanError> {
    let mut parents = BTreeMap::new();
    for edges in graph.nodes.values() {
        for child in &edges.children {
            *parents.entry(child).or_insert(0usize) += 1;
        }
    }
    let mut ready = BTreeSet::new();
    let priority = |node, plan: &mut PlanState<'a>| -> Result<_, PlanError> {
        let date = earliest(node, catalog, plan)?;
        Ok((date.is_none(), date, node))
    };
    for node in &graph.order {
        if !parents.contains_key(node) {
            ready.insert(priority(node, plan)?);
        }
    }
    let mut processed = 0;
    while let Some((_, _, node)) = ready.pop_first() {
        process(node, plan)?;
        processed += 1;
        for child in &graph.nodes[node].children {
            let count = parents
                .get_mut(child)
                .ok_or_else(|| error::internal_invariant("each graph edge was counted"))?;
            *count -= 1;
            if *count == 0 {
                ready.insert(priority(child, plan)?);
            }
        }
    }
    if processed != graph.order.len() {
        return Err(error::internal_invariant("validated graph must be acyclic"));
    }
    Ok(())
}

// Preview only the reservations. IDs, pegs and the actual debits wait for
// the item to win its turn, and free stock is still unassigned at that point.
fn earliest(
    node: &NodeKey,
    catalog: &Catalog<'_>,
    plan: &mut PlanState<'_>,
) -> Result<Option<NaiveDate>, PlanError> {
    let Some(&policy) = catalog
        .policies
        .get(&(&node.item_id, &node.site_location_id))
    else {
        return Ok(None);
    };
    let Some(pools) = plan.pending.get_mut(node) else {
        return Ok(None);
    };
    let mut earliest = None;
    for pool in pools.values_mut() {
        PlanState::prepare_demands(plan.snapshot_date, plan.calc_horizon_date, pool, policy)?;
        let mut reserved = BTreeMap::new();
        if !policy.phantom {
            for line in &pool.allocations {
                let amount = reserved.entry(&line.demand).or_insert(Decimal::ZERO);
                *amount = qty::checked_add(*amount, line.open_qty)?;
            }
        }
        for pending in &pool.demands {
            if pending
                .snapshot()
                .and_then(|d| reserved.get(&d.demand))
                .is_none_or(|q| *q < pending.quantity)
            {
                earliest = Some(earliest.map_or(pending.need_date, |date: NaiveDate| {
                    date.min(pending.need_date)
                }));
                break;
            }
        }
    }
    Ok(earliest)
}
