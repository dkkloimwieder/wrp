//! Sources of the cost interval, their dependencies and cycles.

use std::collections::{BTreeMap, BTreeSet};

use mrp_core::{
    BomRevisionDef, ExtKey, ItemSource, NodeKey, PlanningSnapshot, SourceType,
    graph::intersects_horizon, sources_for,
};

pub(crate) fn node(item: &ExtKey, site: &ExtKey) -> NodeKey {
    NodeKey {
        item_id: item.clone(),
        site_location_id: site.clone(),
    }
}

/// Active sources that touch the cost interval, by item and site.
pub(crate) struct Routes<'a> {
    snapshot: &'a PlanningSnapshot,
    phantoms: BTreeSet<NodeKey>,
    boms: BTreeMap<&'a ExtKey, &'a BomRevisionDef>,
    pub(crate) sources: BTreeMap<NodeKey, Vec<&'a ItemSource>>,
}

impl<'a> Routes<'a> {
    pub(crate) fn new(snapshot: &'a PlanningSnapshot) -> Self {
        let phantoms: BTreeSet<_> = snapshot
            .policies
            .iter()
            .filter(|p| p.phantom)
            .map(|p| node(&p.item_id, &p.site_location_id))
            .collect();
        let mut sources = BTreeMap::<_, Vec<_>>::new();
        for source in &snapshot.sources {
            if !source.active || !intersects_horizon(source, snapshot) {
                continue;
            }
            let key = node(&source.item_id, &source.site_location_id);
            // MRP expands a phantom only through its make sources.
            if source.source_type == SourceType::Make || !phantoms.contains(&key) {
                sources.entry(key).or_default().push(source);
            }
        }
        for list in sources.values_mut() {
            list.sort_unstable_by_key(|s| &s.id);
        }
        Self {
            snapshot,
            phantoms,
            boms: snapshot.boms.iter().map(|b| (&b.id, b)).collect(),
            sources,
        }
    }

    pub(crate) fn is_phantom(&self, node: &NodeKey) -> bool {
        self.phantoms.contains(node)
    }

    pub(crate) fn revision(&self, source: &ItemSource) -> Option<&'a BomRevisionDef> {
        self.boms.get(source.bom_revision_id.as_ref()?).copied()
    }

    /// The source that sets the standard cost on the first day of the interval.
    pub(crate) fn preferred(&self, node: &NodeKey) -> Option<&'a ItemSource> {
        let (_, valid) = sources_for(
            self.sources.get(node)?,
            self.snapshot.snapshot_date,
            self.snapshot,
        );
        valid.into_iter().min_by_key(|s| (s.priority, &s.id))
    }

    /// Returns the preferred source of each item and site.
    fn all_preferred(&self) -> BTreeMap<NodeKey, &'a ItemSource> {
        let nodes = self.sources.keys();
        nodes
            .filter_map(|node| Some((node.clone(), self.preferred(node)?)))
            .collect()
    }

    fn children(&self, source: &ItemSource) -> Vec<NodeKey> {
        match source.source_type {
            SourceType::Buy => Vec::new(),
            SourceType::Transfer => source
                .src_site_location_id
                .iter()
                .map(|origin| node(&source.item_id, origin))
                .collect(),
            SourceType::Make => self
                .revision(source)
                .into_iter()
                .flat_map(|bom| &bom.components)
                .map(|line| node(&line.component_item_id, &source.site_location_id))
                .collect(),
        }
    }

    pub(crate) fn dependencies(&self) -> Dependencies {
        let mut open = BTreeMap::<_, BTreeSet<_>>::new();
        let mut users = BTreeMap::<_, BTreeSet<_>>::new();
        for (parent, sources) in &self.sources {
            let children: BTreeSet<_> = sources.iter().flat_map(|s| self.children(s)).collect();
            for child in &children {
                users
                    .entry(child.clone())
                    .or_default()
                    .insert(parent.clone());
            }
            open.insert(parent.clone(), children);
        }
        Dependencies { open, users }
    }
}

/// Returns the source that sets the standard cost of each item and site.
///
/// This is the source with the lowest priority number, then the smallest key, on the
/// first day of the snapshot. If none is valid on this day, the first later one counts.
/// The costs can be incomplete.
pub fn preferred_sources(snapshot: &PlanningSnapshot) -> BTreeMap<NodeKey, &ItemSource> {
    Routes::new(snapshot).all_preferred()
}

/// Edges between items at sites.
pub(crate) struct Dependencies {
    // Needs of each node. Sorting removes a need once its order is known.
    open: BTreeMap<NodeKey, BTreeSet<NodeKey>>,
    users: BTreeMap<NodeKey, BTreeSet<NodeKey>>,
}

impl Dependencies {
    /// Returns the made items that use this item here or after a transfer.
    pub(crate) fn assemblies(&self, item: &NodeKey) -> BTreeSet<&NodeKey> {
        let mut found = BTreeSet::new();
        let mut seen = BTreeSet::from([item]);
        let mut pending = vec![item];
        while let Some(next) = pending.pop() {
            for user in self.users.get(next).into_iter().flatten() {
                if user.item_id != next.item_id {
                    found.insert(user);
                } else if seen.insert(user) {
                    pending.push(user);
                }
            }
        }
        found
    }

    /// Returns the sites that receive this item from here by transfer.
    pub(crate) fn receivers(&self, item: &NodeKey) -> impl Iterator<Item = &NodeKey> {
        let users = self.users.get(item).into_iter().flatten();
        users.filter(|user| user.item_id == item.item_id)
    }

    /// Orders all nodes from the lowest level up and finds the cycles.
    ///
    /// The order omits the nodes on a cycle and those that depend on one.
    pub(crate) fn sort(&mut self) -> (Vec<NodeKey>, Vec<Vec<NodeKey>>) {
        let known: BTreeSet<_> = self.open.keys().cloned().collect();
        // An item without a source has no cost. The checks report it.
        for needs in self.open.values_mut() {
            needs.retain(|need| known.contains(need));
        }
        let ready = self
            .open
            .iter()
            .filter(|(_, needs)| needs.is_empty())
            .map(|(node, _)| node.clone())
            .collect();
        let order = self.settle(ready);
        let mut cycles = Vec::new();
        while let Some(cycle) = self.cycle() {
            // Drop one edge of this cycle to find the others.
            let last = &cycle[cycle.len() - 1];
            let mut ready = BTreeSet::new();
            if let Some(needs) = self.open.get_mut(last) {
                needs.remove(&cycle[0]);
                if needs.is_empty() {
                    ready.insert(last.clone());
                }
            }
            self.settle(ready);
            cycles.push(cycle);
        }
        (order, cycles)
    }

    // Kahn's algorithm with the smallest ready node first.
    fn settle(&mut self, mut ready: BTreeSet<NodeKey>) -> Vec<NodeKey> {
        let mut order = Vec::new();
        while let Some(node) = ready.pop_first() {
            self.open.remove(&node);
            for user in self.users.get(&node).into_iter().flatten() {
                if let Some(needs) = self.open.get_mut(user)
                    && needs.remove(&node)
                    && needs.is_empty()
                {
                    ready.insert(user.clone());
                }
            }
            order.push(node);
        }
        order
    }

    // Each remaining node needs another remaining node. Follow the smallest
    // need until a node repeats, and drop the nodes before the first visit.
    fn cycle(&self) -> Option<Vec<NodeKey>> {
        let mut current = self.open.keys().next()?;
        let mut positions = BTreeMap::new();
        let mut path = Vec::new();
        let first = loop {
            if let Some(first) = positions.insert(current, path.len()) {
                break first;
            }
            path.push(current.clone());
            let next = self.open.get(current).and_then(BTreeSet::first);
            assert!(
                next.is_some(),
                "an unsorted node must need another one, found {current:?}"
            );
            current = next?;
        };
        path.drain(..first);
        let smallest = path.iter().enumerate().min_by_key(|(_, node)| *node);
        let start = smallest.map_or(0, |(position, _)| position);
        path.rotate_left(start);
        Some(path)
    }
}
