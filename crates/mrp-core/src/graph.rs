//! Snapshot sourcing dependencies and parent-first planning order (section 4.3).

use std::collections::{BTreeMap, BTreeSet};

use crate::{ExtKey, ItemSource, NodeKey, PlanError, PlanningSnapshot, SourceType, error};

/// Sourcing dependencies shared by all demand pools at each item and site.
#[derive(Debug, PartialEq, Eq)]
pub struct SourcingGraph {
    /// Parents precede their children, with the smallest ready key chosen first.
    pub order: Vec<NodeKey>,
    /// Dependencies for every node in the order, including leaves.
    pub nodes: BTreeMap<NodeKey, Dependencies>,
}

/// Routes through which demand at one node can flow upstream.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Dependencies {
    /// Distinct components and in-scope transfer origins.
    pub children: BTreeSet<NodeKey>,
    /// Item source IDs of transfers whose dispatch site is outside the scope.
    pub external_sources: BTreeSet<ExtKey>,
}

fn node(item: &ExtKey, site: &ExtKey) -> NodeKey {
    NodeKey {
        item_id: item.clone(),
        site_location_id: site.clone(),
    }
}

/// Returns whether the dates of a source touch the calculation interval.
///
/// Does not check whether the source is active.
pub fn intersects_horizon(source: &ItemSource, snapshot: &PlanningSnapshot) -> bool {
    let start = snapshot.snapshot_date;
    let end = snapshot.calc_horizon_date;
    start.max(source.effective_date.unwrap_or(start))
        <= end.min(source.expiration_date.unwrap_or(end))
}

// Only a referenced key needs to be unambiguous. Keep duplicate rows from
// silently overriding one another when the snapshot is shuffled.
fn index<'a, T>(
    rows: impl Iterator<Item = (&'a ExtKey, &'a T)>,
) -> BTreeMap<&'a ExtKey, Option<&'a T>> {
    let mut index = BTreeMap::new();
    for (id, row) in rows {
        index
            .entry(id)
            .and_modify(|row| *row = None)
            .or_insert(Some(row));
    }
    index
}

fn required<'a, T>(
    index: &BTreeMap<&ExtKey, Option<&'a T>>,
    entity: &'static str,
    id: &ExtKey,
    missing: impl FnOnce() -> PlanError,
) -> Result<&'a T, PlanError> {
    match index.get(id) {
        Some(Some(row)) => Ok(row),
        Some(None) => Err(error::duplicate_key(entity, id)),
        None => Err(missing()),
    }
}

fn snapshot_nodes(
    snapshot: &PlanningSnapshot,
    in_scope: impl Fn(&ExtKey) -> bool,
) -> BTreeMap<NodeKey, Dependencies> {
    let mut nodes = BTreeMap::<NodeKey, Dependencies>::new();
    for policy in snapshot
        .policies
        .iter()
        .filter(|p| in_scope(&p.site_location_id))
    {
        nodes
            .entry(node(&policy.item_id, &policy.site_location_id))
            .or_default();
    }
    for bom in snapshot
        .boms
        .iter()
        .filter(|b| in_scope(&b.site_location_id))
    {
        for line in &bom.components {
            nodes
                .entry(node(&line.component_item_id, &bom.site_location_id))
                .or_default();
        }
    }
    for key in snapshot
        .opening_stock
        .iter()
        .map(|row| &row.node)
        .chain(snapshot.blocked_inventory.iter().map(|row| &row.node))
        .chain(snapshot.supplies.iter().map(|row| &row.node))
        .chain(snapshot.demands.iter().map(|row| &row.node))
        .filter(|key| in_scope(&key.site_location_id))
    {
        nodes
            .entry(node(&key.item_id, &key.site_location_id))
            .or_default();
    }

    nodes
}

/// Builds the sourcing graph for the inclusive calculation interval.
///
/// Scoped runs omit nodes and sources at sites owned by other subsidiaries.
/// Only automatically planned or phantom nodes off engineering hold add outgoing edges.
/// Repeated in-scope source IDs fail before any routes are resolved.
///
/// A route that cannot resolve its components or dispatch scope returns a
/// missing-route or duplicate-key error. A cycle returns a closed
/// [path](PlanError::cycle_path) beginning at its smallest node.
pub fn build(snapshot: &PlanningSnapshot) -> Result<SourcingGraph, PlanError> {
    build_for(snapshot, crate::ItemPlanningPolicy::requires_route)
}

// A schedule expands only phantom kits. Real orders already have their inputs.
pub(crate) fn build_for(
    snapshot: &PlanningSnapshot,
    expands: impl Fn(&crate::ItemPlanningPolicy) -> bool,
) -> Result<SourcingGraph, PlanError> {
    let sites = index(
        snapshot
            .sites
            .iter()
            .map(|site| (&site.site_location_id, site)),
    );
    let in_scope = |id: &ExtKey| {
        let Some(scope) = &snapshot.scope_subsidiary_id else {
            return true;
        };
        // Only a known foreign site can be excluded. Transfer dispatch
        // still requires an unambiguous owner to decide whether to add an edge.
        match sites.get(id) {
            Some(Some(site)) => &site.subsidiary_id == scope,
            _ => true,
        }
    };
    let sources = index(
        snapshot
            .sources
            .iter()
            .filter(|s| in_scope(&s.site_location_id))
            .map(|s| (&s.id, s)),
    );
    if let Some((id, _)) = sources.iter().find(|(_, row)| row.is_none()) {
        return Err(error::duplicate_key("source", id));
    }

    let mut nodes = snapshot_nodes(snapshot, in_scope);
    let revisions = index(
        snapshot
            .boms
            .iter()
            .filter(|b| in_scope(&b.site_location_id))
            .map(|bom| (&bom.id, bom)),
    );
    let expand: BTreeSet<_> = snapshot
        .policies
        .iter()
        .filter(|p| expands(p) && in_scope(&p.site_location_id))
        .map(|p| node(&p.item_id, &p.site_location_id))
        .collect();
    for source in sources.into_values().flatten() {
        let parent = node(&source.item_id, &source.site_location_id);
        let deps = nodes.entry(parent.clone()).or_default();
        if !source.active || !intersects_horizon(source, snapshot) || !expand.contains(&parent) {
            continue;
        }
        let missing = || {
            let first = snapshot.snapshot_date;
            let day = first.max(source.effective_date.unwrap_or(first));
            error::missing_route(parent.clone(), day, Box::new([source.id.clone()]))
        };
        match source.source_type {
            SourceType::Buy => {}
            SourceType::Make => {
                let Some(id) = &source.bom_revision_id else {
                    return Err(missing());
                };
                let bom = required(&revisions, "BOM revision", id, missing)?;
                deps.children.extend(
                    bom.components
                        .iter()
                        .map(|line| node(&line.component_item_id, &parent.site_location_id)),
                );
            }
            SourceType::Transfer => {
                let Some(origin) = &source.src_site_location_id else {
                    return Err(missing());
                };
                if let Some(scope) = &snapshot.scope_subsidiary_id
                    && &required(&sites, "site", origin, missing)?.subsidiary_id != scope
                {
                    deps.external_sources.insert(source.id.clone());
                } else {
                    deps.children.insert(node(&source.item_id, origin));
                }
            }
        }
    }

    // A transfer origin may have no policy or occurrences of its own.
    let leaves: BTreeSet<_> = nodes
        .values()
        .flat_map(|deps| &deps.children)
        .filter(|child| !nodes.contains_key(*child))
        .cloned()
        .collect();
    for leaf in leaves {
        nodes.entry(leaf).or_default();
    }
    let order = kahn(&nodes)?;
    Ok(SourcingGraph { order, nodes })
}

type Parents<'a> = BTreeMap<&'a NodeKey, BTreeSet<&'a NodeKey>>;

fn kahn(nodes: &BTreeMap<NodeKey, Dependencies>) -> Result<Vec<NodeKey>, PlanError> {
    let mut parents = Parents::new();
    for (parent, deps) in nodes {
        for child in &deps.children {
            parents.entry(child).or_default().insert(parent);
        }
    }
    let mut ready: BTreeSet<_> = nodes
        .keys()
        .filter(|key| !parents.contains_key(*key))
        .collect();
    let mut order = Vec::with_capacity(nodes.len());
    while let Some(parent) = ready.pop_first() {
        order.push(parent.clone());
        for child in &nodes[parent].children {
            let Some(pending) = parents.get_mut(child) else {
                return Err(error::internal_invariant(format!(
                    "unprocessed edge to {child:?} must have a pending parent"
                )));
            };
            pending.remove(parent);
            if pending.is_empty() {
                parents.remove(child);
                ready.insert(child);
            }
        }
    }
    if let Some((&start, _)) = parents.first_key_value() {
        return Err(error::cycle(cycle_path(start, &parents)?));
    }
    Ok(order)
}

fn cycle_path<'a>(
    mut current: &'a NodeKey,
    parents: &Parents<'a>,
) -> Result<Vec<NodeKey>, PlanError> {
    // Every remaining node has a remaining parent, even if it is downstream
    // of a cycle. Follow the smallest parent until a node repeats.
    let mut positions = BTreeMap::new();
    let mut path = Vec::new();
    let first = loop {
        if let Some(first) = positions.insert(current, path.len()) {
            break first;
        }
        path.push(current.clone());
        let Some(&parent) = parents.get(current).and_then(BTreeSet::first) else {
            return Err(error::internal_invariant(
                "a blocked node must have a pending parent",
            ));
        };
        current = parent;
    };
    // Discard the tail, restore edge direction and canonicalize the start.
    path.drain(..first);
    path.reverse();
    let Some((start, _)) = path.iter().enumerate().min_by_key(|(_, key)| *key) else {
        return Err(error::internal_invariant(
            "a repeated node must yield a nonempty cycle",
        ));
    };
    path.rotate_left(start);
    path.push(path[0].clone());
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::build;
    use crate::{
        ExtKey, NodeKey, PlanError, PoolNodeKey,
        fixture::{SnapshotBuilder, day},
    };

    fn key(item: &PoolNodeKey) -> NodeKey {
        NodeKey {
            item_id: item.item_id.clone(),
            site_location_id: item.site_location_id.clone(),
        }
    }

    fn make(fixture: &mut SnapshotBuilder, parent: &PoolNodeKey, children: &[&PoolNodeKey]) {
        let revision = fixture.bom(parent);
        for child in children {
            fixture.component(&revision, child, 1);
        }
        fixture.make(parent, &revision, 1);
    }

    #[test]
    fn chain_reconsiders_the_smallest_ready_node_after_each_step() -> Result<(), PlanError> {
        let mut f = SnapshotBuilder::default();
        let parent = f.item("motor");
        let middle = f.item("coil");
        let leaf = f.item("copper");
        let other = f.item("wire");
        make(&mut f, &parent, &[&middle]);
        make(&mut f, &middle, &[&leaf]);
        f.buy(&leaf, 1);

        let graph = build(&f.build())?;
        assert_eq!(
            graph.order,
            [key(&parent), key(&middle), key(&leaf), key(&other)]
        );
        assert!(graph.nodes[&key(&leaf)].children.is_empty());
        Ok(())
    }

    #[test]
    fn diamond_waits_for_both_parents_and_ignores_row_order() -> Result<(), PlanError> {
        let mut f = SnapshotBuilder::default();
        let top = f.item("top");
        let left = f.item("left");
        let right = f.item("right");
        let bolt = f.item("bolt");
        make(&mut f, &top, &[&right, &left, &right]);
        make(&mut f, &right, &[&bolt]);
        make(&mut f, &left, &[&bolt]);
        let mut snapshot = f.build();
        let graph = build(&snapshot)?;
        assert_eq!(
            graph.order,
            [key(&top), key(&left), key(&right), key(&bolt)]
        );
        assert_eq!(
            graph.nodes[&key(&top)].children,
            BTreeSet::from([key(&left), key(&right)])
        );

        snapshot.policies.reverse();
        snapshot.sources.rotate_left(1);
        snapshot.boms[0].components.rotate_left(1);
        snapshot.boms.reverse();
        assert_eq!(build(&snapshot)?, graph);
        Ok(())
    }

    #[test]
    fn phantom_remains_between_parent_and_leaf() -> Result<(), PlanError> {
        let mut f = SnapshotBuilder::default();
        let parent = f.item("pump");
        let phantom = f.item("kit");
        let leaf = f.item("gasket");
        make(&mut f, &parent, &[&phantom]);
        make(&mut f, &phantom, &[&leaf]);
        let mut snapshot = f.build();
        snapshot.policies[1].phantom = true;

        let graph = build(&snapshot)?;
        assert_eq!(graph.order, [key(&parent), key(&phantom), key(&leaf)]);
        assert_eq!(
            graph.nodes[&key(&parent)].children,
            BTreeSet::from([key(&phantom)])
        );
        Ok(())
    }

    #[test]
    fn transfer_orders_destination_before_origin_without_origin_policy() -> Result<(), PlanError> {
        let mut f = SnapshotBuilder::default();
        let calendar = f.calendar(127);
        let site = f.site(&calendar);
        let destination = f.item_at("nut", &site);
        let origin = f.item("nut");
        f.transfer(&destination, &origin.site_location_id, 1);
        let mut snapshot = f.build();
        snapshot.policies.truncate(1);

        let graph = build(&snapshot)?;
        assert_eq!(graph.order, [key(&destination), key(&origin)]);
        let deps = &graph.nodes[&key(&destination)];
        assert_eq!(deps.children, BTreeSet::from([key(&origin)]));
        assert!(deps.external_sources.is_empty());
        assert!(graph.nodes[&key(&origin)].children.is_empty());
        Ok(())
    }

    #[test]
    fn cross_subsidiary_transfer_is_external_only_in_scoped_run() -> Result<(), PlanError> {
        let mut f = SnapshotBuilder::default();
        let destination = f.item("nut");
        let calendar = f.calendar(127);
        let site = f.site(&calendar);
        let source = f.transfer(&destination, &site, 1);
        let mut snapshot = f.build();
        snapshot.sites[1].subsidiary_id = ExtKey("other".into());

        let scoped = build(&snapshot)?;
        assert_eq!(scoped.order, [key(&destination)]);
        let deps = &scoped.nodes[&key(&destination)];
        assert!(deps.children.is_empty());
        assert_eq!(deps.external_sources, BTreeSet::from([source]));

        snapshot.scope_subsidiary_id = None;
        let consolidated = build(&snapshot)?;
        let origin = NodeKey {
            site_location_id: site,
            ..key(&destination)
        };
        assert_eq!(consolidated.order, [key(&destination), origin]);
        assert!(
            consolidated.nodes[&key(&destination)]
                .external_sources
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn cycle_behind_external_transfer_only_affects_consolidated_run() -> Result<(), PlanError> {
        let mut f = SnapshotBuilder::default();
        let destination = f.item("x");
        let calendar = f.calendar(127);
        let site = f.site(&calendar);
        let origin = f.item_at("x", &site);
        let component = f.item_at("y", &site);
        let source = f.transfer(&destination, &site, 1);
        make(&mut f, &origin, &[&component]);
        make(&mut f, &component, &[&origin]);
        f.free_stock(&origin, 1);
        f.blocked_inventory(&origin, 1);
        f.po(&component, 1, 2);
        f.sale(&component, 1, 3);
        let mut snapshot = f.build();
        snapshot.sites[1].subsidiary_id = ExtKey("other".into());

        let graph = build(&snapshot)?;
        assert_eq!(graph.order, [key(&destination)]);
        let deps = &graph.nodes[&key(&destination)];
        assert!(deps.children.is_empty());
        assert_eq!(deps.external_sources, BTreeSet::from([source]));

        snapshot.scope_subsidiary_id = None;
        let cycle = [key(&origin), key(&component), key(&origin)];
        assert!(build(&snapshot).is_err_and(|e| e.cycle_path() == Some(cycle.as_slice())));
        Ok(())
    }

    #[test]
    fn engineering_hold_needs_no_revision() -> Result<(), PlanError> {
        let mut f = SnapshotBuilder::default();
        let held = f.item("custom");
        make(&mut f, &held, &[]);
        let mut snapshot = f.build();
        snapshot.policies[0].requires_engineering_def = true;
        snapshot.sources[0].bom_revision_id = None;

        let graph = build(&snapshot)?;
        assert_eq!(graph.order, [key(&held)]);
        assert!(graph.nodes[&key(&held)].children.is_empty());
        Ok(())
    }

    #[test]
    fn engineering_hold_keeps_incoming_edge_and_skips_cyclic_bom() -> Result<(), PlanError> {
        let mut f = SnapshotBuilder::default();
        let held = f.item("custom");
        let parent = f.item("motor");
        make(&mut f, &parent, &[&held]);
        make(&mut f, &held, &[&parent]);
        let mut snapshot = f.build();
        snapshot.policies[0].requires_engineering_def = true;

        let graph = build(&snapshot)?;
        assert_eq!(graph.order, [key(&parent), key(&held)]);
        assert_eq!(
            graph.nodes[&key(&parent)].children,
            BTreeSet::from([key(&held)])
        );
        assert!(graph.nodes[&key(&held)].children.is_empty());
        Ok(())
    }

    #[test]
    fn isolated_nodes_survive_and_pools_share_one_node() -> Result<(), PlanError> {
        let mut f = SnapshotBuilder::default();
        let policy = f.item("a");
        let route = f.item("b");
        let component = f.item("c");
        let mut stock = f.item("d");
        let blocked = f.item("e");
        let supply = f.item("f");
        let demand = f.item("g");
        f.buy(&route, 1);
        let unused = f.bom(&policy);
        f.component(&unused, &component, 1);
        f.free_stock(&stock, 1);
        stock.demand_pool_id = ExtKey("project".into());
        f.free_stock(&stock, 2);
        f.blocked_inventory(&blocked, 1);
        f.po(&supply, 1, 2);
        f.sale(&demand, 1, 3);
        let mut snapshot = f.build();
        snapshot.policies.truncate(1);

        let graph = build(&snapshot)?;
        assert_eq!(
            graph.order,
            [
                key(&policy),
                key(&route),
                key(&component),
                key(&stock),
                key(&blocked),
                key(&supply),
                key(&demand),
            ]
        );
        assert!(graph.nodes.values().all(|deps| deps.children.is_empty()));
        Ok(())
    }

    #[test]
    fn only_enabled_routes_overlapping_the_inclusive_window_add_edges() -> Result<(), PlanError> {
        let mut f = SnapshotBuilder::default();
        let parent = f.item("z");
        let child = f.item("a");
        make(&mut f, &parent, &[&child]);
        let mut snapshot = f.build();
        for (start, end, active, included) in [
            (None, Some(day(0)), true, true),
            (Some(day(180)), None, true, true),
            (None, Some(day(-1)), true, false),
            (Some(day(181)), None, true, false),
            (None, None, false, false),
        ] {
            snapshot.sources[0].effective_date = start;
            snapshot.sources[0].expiration_date = end;
            snapshot.sources[0].active = active;
            let graph = build(&snapshot)?;
            assert_eq!(
                graph.nodes[&key(&parent)].children.contains(&key(&child)),
                included
            );
        }
        Ok(())
    }

    #[test]
    fn missing_route_data_only_matters_when_needed_for_an_edge() -> Result<(), PlanError> {
        let mut f = SnapshotBuilder::default();
        let make_item = f.item("gear");
        let transfer = f.item("shaft");
        make(&mut f, &make_item, &[]);
        f.transfer(&transfer, &ExtKey("absent".into()), 1);
        let mut snapshot = f.build();
        snapshot.boms.clear();
        assert!(build(&snapshot).is_err_and(|e| e.node() == Some(&key(&make_item))));
        snapshot.sources[0].active = false;
        assert!(build(&snapshot).is_err_and(|e| e.node() == Some(&key(&transfer))));
        snapshot.scope_subsidiary_id = None;
        let graph = build(&snapshot)?;
        assert_eq!(graph.nodes[&key(&transfer)].children.len(), 1);
        Ok(())
    }

    #[test]
    fn duplicate_source_id_precedes_route_errors_in_both_row_orders() {
        let mut f = SnapshotBuilder::default();
        let item = f.item("motor");
        make(&mut f, &item, &[]);
        let mut snapshot = f.build();
        let id = snapshot.sources[0].id.clone();
        let mut duplicate = snapshot.sources[0].clone();
        duplicate.bom_revision_id = None;
        snapshot.sources.push(duplicate);
        snapshot.boms.push(snapshot.boms[0].clone());

        for _ in 0..2 {
            assert!(build(&snapshot).is_err_and(|e| e.duplicate_key() == Some(("source", &id))));
            snapshot.sources.reverse();
        }
    }

    #[test]
    fn duplicate_revision_cannot_change_edges_by_row_order() {
        let mut f = SnapshotBuilder::default();
        let parent = f.item("motor");
        let child = f.item("coil");
        make(&mut f, &parent, &[&child]);
        let mut snapshot = f.build();
        let mut duplicate = snapshot.boms[0].clone();
        duplicate.components.clear();
        snapshot.boms.push(duplicate);
        for _ in 0..2 {
            assert!(build(&snapshot).is_err_and(|e| e.is_duplicate_key()));
            snapshot.boms.reverse();
        }
    }

    #[test]
    fn cycle_follows_edges_from_smallest_member_and_excludes_downstream_tail() {
        let mut f = SnapshotBuilder::default();
        let tail = f.item("a");
        let b = f.item("b");
        let c = f.item("c");
        let d = f.item("d");
        make(&mut f, &b, &[&d]);
        make(&mut f, &d, &[&c, &tail]);
        make(&mut f, &c, &[&b]);
        let mut snapshot = f.build();
        let expected = [key(&b), key(&d), key(&c), key(&b)];
        for _ in 0..2 {
            assert!(
                build(&snapshot)
                    .is_err_and(|e| e.is_cycle() && e.cycle_path() == Some(expected.as_slice()))
            );
            snapshot.sources.reverse();
            snapshot.boms.reverse();
            snapshot.boms[1].components.reverse();
        }
    }

    #[test]
    fn self_cycle_repeats_the_node() {
        let mut f = SnapshotBuilder::default();
        let item = f.item("loop");
        make(&mut f, &item, &[&item]);
        let expected = [key(&item), key(&item)];
        assert!(build(&f.build()).is_err_and(|e| e.cycle_path() == Some(expected.as_slice())));
    }
}
