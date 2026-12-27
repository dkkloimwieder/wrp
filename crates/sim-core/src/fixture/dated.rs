//! Compare two dated plans in BOM order, across releases and completions.
use super::changes::Progress;
use chrono::NaiveDate;
use mrp_core::{
    EnabledSupply, NodeKey, PlanningResult, PlanningSnapshot, PoolNodeKey, SupplyType, graph,
};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

type Plan<'a> = (&'a PlanningSnapshot, &'a PlanningResult);

/// Counts of changed orders and the rows of the first different pool.
#[derive(Debug, Default)]
pub struct Difference {
    /// Different units or material dates.
    pub mrp: usize,
    /// Different scheduled dates for otherwise identical orders.
    pub scheduled: usize,
    /// The two plans, with a star next to each unmatched row.
    pub table: String,
}

fn real(s: &mrp_core::SupplyOccurrence) -> String {
    let kind = match s.supply_type {
        SupplyType::WorkOrder => "WO",
        SupplyType::TransferInTransit | SupplyType::TransferAwaitingDispatch => "TO",
        SupplyType::FirmPlannedOrder => "FPO",
        _ => "PO",
    };
    format!("{kind}-{}", s.id.0)
}

type Material = (String, Decimal, Option<NaiveDate>, Option<NaiveDate>);
type Dates = (Option<NaiveDate>, Option<NaiveDate>);

fn orders(
    (snapshot, result): Plan<'_>,
    node: &PoolNodeKey,
    progress: Option<&Progress>,
) -> BTreeMap<Material, Vec<Dates>> {
    let mut map = BTreeMap::<Material, Vec<Dates>>::new();
    for o in result.planned_orders.iter().filter(|o| &o.node == node) {
        let name = format!("PLAN-{}", o.id.0);
        let id = progress
            .and_then(|p| p.released.get(&name))
            .cloned()
            .unwrap_or_default();
        if progress.is_some_and(|p| p.finished.contains(&id)) {
            continue;
        }
        let start = Some(o.release_date);
        map.entry((id, o.quantity, o.mrp_start_date, o.mrp_due_date))
            .or_default()
            .push((start, Some(o.receipt_date)));
    }
    for o in snapshot.supplies.iter().filter(|o| &o.node == node) {
        let id = real(o);
        if progress.is_some_and(|p| p.finished.contains(&id)) {
            continue;
        }
        let start = o.start_date;
        map.entry((
            id,
            o.remaining_qty,
            o.mrp_dates.map(|d| d.start),
            o.mrp_dates.map(|d| d.due),
        ))
        .or_default()
        .push((start, o.fixed_receipt_date));
    }
    map
}

fn rows((s, r): Plan<'_>, node: &PoolNodeKey) -> Vec<String> {
    let mut rows = Vec::new();
    for n in r.requirements.iter().filter(|n| &n.node == node) {
        let date = match &n.enables_supply {
            Some(EnabledSupply::PlannedOrder(id)) => r
                .planned_orders
                .iter()
                .find(|o| o.id == *id)
                .and_then(|o| o.mrp_start_date),
            Some(key) => s
                .supplies
                .iter()
                .find(|o| o.dependent_order().as_ref() == Some(key))
                .and_then(|o| o.mrp_dates.map(|d| d.start)),
            None => None,
        }
        .unwrap_or(n.need_date);
        rows.push(format!(
            "need {} {:?} {} MRP {} scheduled {}",
            n.id.0, n.demand, n.required_qty, date, n.need_date
        ));
        for p in r.peggings.iter().filter(|p| p.requirement_id == n.id) {
            rows.push(format!(
                "link {:?} -> {} {}",
                p.supply, n.id.0, p.pegged_qty
            ));
        }
    }
    for b in s.opening_stock.iter().filter(|b| &b.node == node) {
        rows.push(format!(
            "stock {} expiring {:?} reserved {:?}",
            b.free_qty, b.expiring, b.hard_inventory
        ));
    }
    for o in s.supplies.iter().filter(|o| &o.node == node) {
        rows.push(format!(
            "open {} {} MRP {:?} scheduled {:?}..{:?}",
            real(o),
            o.remaining_qty,
            o.mrp_dates,
            o.start_date,
            o.revised_eta_date.or(o.fixed_receipt_date)
        ));
    }
    for o in r.planned_orders.iter().filter(|o| &o.node == node) {
        rows.push(format!(
            "lot {} {} MRP {:?}..{:?} scheduled {}..{}",
            o.id.0, o.quantity, o.mrp_start_date, o.mrp_due_date, o.release_date, o.receipt_date
        ));
    }
    rows
}

/// Prints the first changed item, or a specified pool for a limit failure.
pub fn table(before: Plan<'_>, after: Plan<'_>, node: &PoolNodeKey) -> String {
    let a = rows(before, node);
    let b = rows(after, node);
    let mut out = format!("{node:?}\n");
    for (date, these, other) in [
        (before.0.snapshot_date, &a, &b),
        (after.0.snapshot_date, &b, &a),
    ] {
        let _ = writeln!(out, "{date}");
        for line in these {
            let mark = if other.contains(line) { " " } else { "*" };
            let _ = writeln!(out, "{mark} {line}");
        }
    }
    out
}

/// Matches equal lots regardless of their run-local numbers.
///
/// # Panics
/// The snapshots must already have passed planning.
pub fn compare(
    before: Plan<'_>,
    after: Plan<'_>,
    progress: &Progress,
    bad: Option<&PoolNodeKey>,
) -> Difference {
    let mut diff = Difference::default();
    let mut nodes = BTreeSet::new();
    for (s, r) in [before, after] {
        nodes.extend(s.supplies.iter().map(|o| &o.node));
        nodes.extend(r.planned_orders.iter().map(|o| &o.node));
    }
    let mut rank = BTreeMap::new();
    for s in [after.0, before.0] {
        for node in graph::build(s)
            .expect("a planned snapshot has a valid graph")
            .order
        {
            let n = rank.len();
            rank.entry(node).or_insert(n);
        }
    }
    let mut nodes: Vec<_> = nodes.into_iter().collect();
    nodes.sort_by_key(|n| {
        rank.get(&NodeKey {
            item_id: n.item_id.clone(),
            site_location_id: n.site_location_id.clone(),
        })
    });
    for node in nodes {
        let old = orders(before, node, Some(progress));
        let mut new = orders(after, node, None);
        let mut removed = 0;
        let mut added = 0;
        let mut moved = 0;
        for (key, dates) in old {
            let mut next = new.remove(&key).unwrap_or_default();
            let mut missing = 0;
            for d in dates {
                if let Some(i) = next.iter().position(|v| *v == d) {
                    next.swap_remove(i);
                } else {
                    missing += 1
                }
            }
            let changes = missing.min(next.len());
            moved += changes;
            removed += missing - changes;
            added += next.len() - changes;
        }
        added += new.values().map(Vec::len).sum::<usize>();
        diff.mrp += removed.max(added);
        diff.scheduled += moved;
        if diff.table.is_empty() && (added + removed + moved > 0 || bad == Some(node)) {
            diff.table = table(before, after, node);
        }
    }
    diff
}
