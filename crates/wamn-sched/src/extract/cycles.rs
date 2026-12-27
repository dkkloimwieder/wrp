//! Transfers that wait for their own goods.
//!
//! MRP accepts supplies that depend on each other and reports a dependency
//! cycle. The engine rejects them, so their transfers must leave the snapshot.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use sched_core::{
    MaterialStatus, NodeKey, OpKey, SchedulingSnapshot,
    material::{MaterialLinks, Supply},
};

use super::EjectedTransfer;

/// The order or the transfer of a node.
///
/// Only the last operation of an order supplies other work. So each edge into
/// an order leads to all its edges out, and its operations need no nodes.
fn owner(node: &NodeKey) -> Supply {
    match node {
        NodeKey::Operation(op) => Supply::Order(op.order_ref.clone()),
        NodeKey::Transfer(id) => Supply::Transfer(id.clone()),
    }
}

/// Finds each transfer on a cycle and describes the shortest one.
///
/// The keys are durable keys. A cycle of orders alone is not reported.
pub(super) fn find(
    snapshot: &SchedulingSnapshot,
    edges: &BTreeSet<(NodeKey, NodeKey)>,
) -> BTreeMap<String, String> {
    if snapshot.transfers.is_empty() {
        return BTreeMap::new();
    }
    let edges: BTreeSet<_> = edges.iter().map(|(a, b)| (owner(a), owner(b))).collect();
    let mut users = BTreeMap::<&Supply, Vec<&Supply>>::new();
    let mut suppliers = BTreeMap::<&Supply, usize>::new();
    for (supplier, user) in &edges {
        users.entry(supplier).or_default().push(user);
        suppliers.entry(supplier).or_default();
        *suppliers.entry(user).or_default() += 1;
    }
    // Remove everything that has no open supplier. Most plans have no rest.
    let mut ready: Vec<_> = suppliers
        .iter()
        .filter_map(|(&node, &count)| (count == 0).then_some(node))
        .collect();
    while let Some(node) = ready.pop() {
        suppliers.remove(node);
        for user in users.remove(node).unwrap_or_default() {
            if let Some(count) = suppliers.get_mut(user) {
                *count -= 1;
                if *count == 0 {
                    ready.push(user);
                }
            }
        }
    }
    if suppliers.is_empty() {
        return BTreeMap::new();
    }

    // Durable keys give the same path in every database.
    let mut names = BTreeMap::new();
    for order in &snapshot.orders {
        let node = Supply::Order(order.order_ref.clone());
        names.insert(node, order.durable_key.as_str());
    }
    for transfer in &snapshot.transfers {
        let node = Supply::Transfer(transfer.transfer_ref.clone());
        names.insert(node, transfer.durable_key.as_str());
    }
    let mut graph = BTreeMap::<&str, BTreeSet<&str>>::new();
    for (supplier, next) in users {
        let next = next.into_iter().map(|user| names[user]).collect();
        graph.insert(names[supplier], next);
    }
    snapshot
        .transfers
        .iter()
        .filter_map(|transfer| {
            let name = transfer.durable_key.as_str();
            let cycle = shortest(&graph, name)?.join(" -> ");
            let fault = format!("It waits for its own goods: {cycle}.");
            Some((name.to_owned(), fault))
        })
        .collect()
}

/// Returns the shortest path from a node back to itself.
fn shortest<'a>(
    graph: &BTreeMap<&'a str, BTreeSet<&'a str>>,
    start: &'a str,
) -> Option<Vec<&'a str>> {
    let mut previous = BTreeMap::new();
    let mut queue = VecDeque::from([start]);
    while let Some(node) = queue.pop_front() {
        for &next in graph.get(node).into_iter().flatten() {
            if next == start {
                let mut path = vec![start, node];
                while let Some(&before) = previous.get(path[path.len() - 1]) {
                    path.push(before);
                }
                path.reverse();
                return Some(path);
            }
            previous.entry(next).or_insert_with(|| {
                queue.push_back(next);
                node
            });
        }
    }
    None
}

/// Takes the named transfers out of the schedule and blocks the work that waits for them.
pub(super) fn eject(
    snapshot: &mut SchedulingSnapshot,
    links: &mut MaterialLinks,
    faults: &BTreeMap<String, String>,
) -> Vec<EjectedTransfer> {
    if faults.is_empty() {
        return Vec::new();
    }
    let (ejected, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut snapshot.transfers)
        .into_iter()
        .partition(|transfer| faults.contains_key(&transfer.durable_key));
    snapshot.transfers = kept;
    if snapshot.transfers.is_empty() {
        // The engine needs these days only for transfers.
        snapshot.local_days.clear();
    }
    let names: BTreeMap<NodeKey, &String> = ejected
        .iter()
        .map(|t| (t.transfer_ref.clone().into(), &t.durable_key))
        .collect();
    for pool in &mut snapshot.pools {
        pool.needs.retain(|(key, _, _)| !names.contains_key(key));
        pool.outputs.retain(|(key, _, _)| !names.contains_key(key));
    }
    for transfer in &ejected {
        links.users.remove(&transfer.transfer_ref);
    }
    links
        .ejected_supplies
        .retain(|node, _| !names.contains_key(node));

    let mut blocked = BTreeSet::new();
    for (supplier, user) in std::mem::take(&mut links.edges) {
        if names.contains_key(&user) {
            continue;
        }
        if let Some(&name) = names.get(&supplier) {
            let supplies = links.ejected_supplies.entry(user.clone()).or_default();
            supplies.insert(name.clone());
            blocked.insert(user);
        } else {
            links.edges.insert((supplier, user));
        }
    }
    for order in &mut snapshot.orders {
        for op in &mut order.operations {
            let node = NodeKey::from(OpKey {
                order_ref: order.order_ref.clone(),
                op_id: op.op_id.clone(),
            });
            if blocked.contains(&node) {
                op.material_status = MaterialStatus::UnknownBlocked;
            }
        }
    }
    for transfer in &mut snapshot.transfers {
        if blocked.contains(&transfer.transfer_ref.clone().into()) {
            transfer.material_status = MaterialStatus::UnknownBlocked;
        }
    }
    ejected
        .into_iter()
        .map(|transfer| {
            let fault = faults[&transfer.durable_key].clone();
            EjectedTransfer::new(transfer, &[fault])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use sched_core::fixture::{SnapshotBuilder, op_key, operation};
    use sched_core::{
        Direction, ExtKey, MaterialConstraintMode, MaterialStatus, NodeKey, ResourceSelector,
        RunDuration, SchedOperation,
    };

    use super::{MaterialLinks, eject, find};

    fn step(name: &str, line_number: i32) -> SchedOperation {
        let machine = ResourceSelector::Specific(ExtKey("machine".into()));
        operation(name, line_number, machine, RunDuration::FixedSeconds(60))
    }

    #[test]
    fn a_cycle_through_production_ejects_only_its_transfers() {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::On, 1000);
        let made = b.order("made", 900, [step("cut", 1), step("weld", 2)]);
        let whole = b.order("whole", 900, [step("join", 1)]);
        let sites = ["west", "east"].map(|name| ExtKey(name.into()));
        let mut trip = |name| b.transfer(name, [&sites[0], &sites[1]], 0, 1, 900);
        let [before, there, back, after, alone] =
            ["before", "there", "back", "after", "alone"].map(&mut trip);
        let mut snapshot = b.build();

        let node = |id: &sched_core::TransferRef| NodeKey::from(id.clone());
        let last = NodeKey::from(op_key(&made, "weld"));
        let join = NodeKey::from(op_key(&whole, "join"));
        let supply = (node(&alone), join.clone());
        let mut links = MaterialLinks {
            edges: BTreeSet::from([
                (node(&before), node(&there)),
                (node(&there), op_key(&made, "cut").into()),
                (last.clone(), node(&back)),
                (node(&back), node(&there)),
                (last.clone(), node(&after)),
                (node(&back), join.clone()),
                supply.clone(),
            ]),
            users: BTreeMap::from([
                (back.clone(), BTreeSet::from([op_key(&whole, "join")])),
                (alone.clone(), BTreeSet::from([op_key(&whole, "join")])),
            ]),
            ..MaterialLinks::default()
        };
        let faults = find(&snapshot, &links.edges);
        // An order appears with its own key, without a step.
        let order = &snapshot.orders[0].durable_key;
        assert_eq!(
            faults,
            BTreeMap::from([
                (
                    "back".to_owned(),
                    format!("It waits for its own goods: back -> there -> {order} -> back.")
                ),
                (
                    "there".to_owned(),
                    format!("It waits for its own goods: there -> {order} -> back -> there.")
                ),
            ])
        );

        let mut pool = sched_core::shared::Pool::new("part");
        pool.need(node(&back), 1.into(), sched_core::SchedTime(0));
        pool.output(node(&there), 1.into(), None);
        snapshot.pools.push(pool);
        let ejected = eject(&mut snapshot, &mut links, &faults);
        assert!(
            snapshot
                .pools
                .iter()
                .all(|p| p.needs.is_empty() && p.outputs.is_empty())
        );
        let names: Vec<_> = ejected
            .iter()
            .map(|e| e.transfer.durable_key.as_str())
            .collect();
        assert_eq!(names, ["there", "back"]);
        assert_eq!(links.edges, BTreeSet::from([(last, node(&after)), supply]));
        let keys = links.users.into_keys().collect::<Vec<_>>();
        assert_eq!(keys, [alone]);
        assert_eq!(
            links.ejected_supplies,
            BTreeMap::from([
                (
                    op_key(&made, "cut").into(),
                    BTreeSet::from(["there".to_owned()])
                ),
                (join, BTreeSet::from(["back".to_owned()])),
            ])
        );
        let status: Vec<_> = snapshot
            .orders
            .iter()
            .flat_map(|order| &order.operations)
            .map(|op| op.material_status)
            .chain(snapshot.transfers.iter().map(|t| t.material_status))
            .collect();
        let (blocked, free) = (MaterialStatus::UnknownBlocked, MaterialStatus::NotRequired);
        assert_eq!(status, [blocked, free, blocked, free, free, free]);
    }

    #[test]
    fn a_cycle_of_orders_alone_stays_for_the_engine() {
        let mut b = SnapshotBuilder::default();
        let [first, second] = ["first", "second"].map(|name| b.order(name, 900, [step("cut", 1)]));
        let sites = ["west", "east"].map(|name| ExtKey(name.into()));
        let after = b.transfer("after", [&sites[0], &sites[1]], 0, 1, 900);
        let snapshot = b.build();
        let [first, second] = [first, second].map(|order| NodeKey::from(op_key(&order, "cut")));
        let edges = BTreeSet::from([
            (first.clone(), second.clone()),
            (second, first.clone()),
            (first, after.into()),
        ]);
        assert_eq!(find(&snapshot, &edges), BTreeMap::new());
    }
}
