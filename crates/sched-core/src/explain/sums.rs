//! Late sales and gaps behind each holder.

use std::ops::{AddAssign, Range};

use super::shop::Shop;
use super::{
    ExplainContext, Gap, Holder, HolderCounts, HolderKey, HolderSums, LateSums, Reason, SaleResult,
    StartReason,
};
use crate::material::Supply;

/// Values on one node or on all nodes behind it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Sums {
    pub(super) late: LateSums,
    unscheduled_sales: u64,
    gap_path_s: u64,
    gap_late_s: u64,
}

impl AddAssign for LateSums {
    fn add_assign(&mut self, other: Self) {
        self.sales += other.sales;
        self.seconds += other.seconds;
        self.days += other.days;
    }
}

impl AddAssign for Sums {
    fn add_assign(&mut self, other: Self) {
        self.late += other.late;
        self.unscheduled_sales += other.unscheduled_sales;
        self.gap_path_s += other.gap_path_s;
        self.gap_late_s += other.gap_late_s;
    }
}

/// The trees of all holders.
///
/// The nodes are the work by position, then the parts and then the ejected supplies.
#[derive(Debug)]
pub(super) struct Forest {
    /// Range of each node in a walk that visits a node before everything behind it.
    ranges: Vec<Range<usize>>,
    /// First node of the path of each node before the first wait for a station.
    own_roots: Vec<usize>,
    below: Vec<Sums>,
    /// The late sales behind each node without a wait for a station between them.
    own_below: Vec<LateSums>,
    /// Gaps that wait directly for each node.
    gap_s: Vec<u64>,
    /// Station, holder, open seconds and seconds before a late sale of each gap with a holder.
    gaps: Vec<(usize, usize, u64, u64)>,
    operations: usize,
    work: usize,
    parts: usize,
}

impl Forest {
    /// Builds the trees and adds the values of the sales and gaps.
    ///
    /// This also marks the gaps before work on the path of a late sale.
    pub(super) fn new(
        shop: &Shop<'_>,
        reasons: &[StartReason],
        sales: &[SaleResult],
        gaps: &mut [Gap],
    ) -> Self {
        let work = shop.windows.len();
        let parts = shop.parts.len();
        let count = work + parts + shop.ejected.len();
        let mut forest = Self {
            ranges: Vec::new(),
            own_roots: (0..count).collect(),
            below: vec![Sums::default(); count],
            own_below: vec![LateSums::default(); count],
            gap_s: vec![0; count],
            gaps: Vec::new(),
            operations: shop.operations.len(),
            work,
            parts,
        };
        let parents: Vec<Option<usize>> = (0..count)
            .map(|node| Some(forest.node(reasons.get(node)?.holder?)))
            .collect();
        let own_parent =
            |node: usize| parents[node].filter(|_| reasons[node].reason != Reason::Station);
        for sale in sales {
            let Some(last) = sale.last else { continue };
            let node = forest.node(last);
            match sale.times {
                None => forest.below[node].unscheduled_sales += 1,
                Some(times) if times.late_s > 0 => {
                    let late = LateSums {
                        sales: 1,
                        seconds: times.late_s,
                        days: times.late_days,
                    };
                    forest.below[node].late += late;
                    forest.own_below[node] += late;
                }
                Some(_) => {}
            }
        }
        add_up(shop, &mut forest.own_below, own_parent);
        for &node in &shop.sequence {
            if let Some(parent) = own_parent(node) {
                forest.own_roots[node] = forest.own_roots[parent];
            }
        }
        // The marks of the gaps need the late sales behind all work.
        add_up(shop, &mut forest.below, |node| parents[node]);
        let mut gap_sums = vec![Sums::default(); count];
        for gap in gaps {
            let Some(next) = gap.next else { continue };
            gap.before_late_sale = forest.is_late(next);
            let Some(parent) = parents[next].filter(|_| gap.reason == reasons[next].reason) else {
                continue;
            };
            let late_s = if gap.before_late_sale { gap.open_s } else { 0 };
            forest.gaps.push((gap.station, parent, gap.open_s, late_s));
            forest.gap_s[parent] += gap.open_s;
            gap_sums[parent].gap_path_s += gap.open_s;
            gap_sums[parent].gap_late_s += late_s;
        }
        add_up(shop, &mut gap_sums, |node| parents[node]);
        for (total, gaps) in forest.below.iter_mut().zip(gap_sums) {
            *total += gaps;
        }
        forest.ranges = ranges(shop, &parents);
        forest
    }

    /// Returns the node of a holder.
    pub(super) fn node(&self, holder: Holder) -> usize {
        match holder {
            Holder::Operation(index) => index,
            Holder::Transfer(index) => self.operations + index,
            Holder::Part(index) => self.work + index,
            Holder::Ejected(index) => self.work + self.parts + index,
        }
    }

    /// Returns the range that contains a node and everything behind it.
    pub(super) fn range(&self, node: usize) -> Range<usize> {
        self.ranges[node].clone()
    }

    /// Whether no wait for a station lies on the way from a node to one before it.
    pub(super) fn is_own(&self, node: usize, before: usize) -> bool {
        self.own_roots[node] == self.own_roots[before]
    }

    /// Whether some work is on the path of a late sale.
    pub(super) fn is_late(&self, work: usize) -> bool {
        self.below[work].late.sales > 0
    }

    /// Adds the values behind several nodes. Each path counts one time.
    pub(super) fn sum(&self, nodes: impl IntoIterator<Item = usize>) -> Sums {
        let mut sums = Sums::default();
        for node in self.tops(nodes) {
            sums += self.below[node];
        }
        sums
    }

    /// Adds the late sales behind several nodes without a wait for a station between them.
    fn sum_own(&self, nodes: impl IntoIterator<Item = usize>) -> LateSums {
        let mut sums = LateSums::default();
        let mut nodes: Vec<_> = nodes.into_iter().collect();
        nodes.sort_unstable_by_key(|&node| (self.own_roots[node], self.ranges[node].start));
        for tree in nodes.chunk_by(|&a, &b| self.is_own(a, b)) {
            for node in self.tops(tree.iter().copied()) {
                sums += self.own_below[node];
            }
        }
        sums
    }

    /// Keeps the nodes that have no other one of them on the way to their root.
    pub(super) fn tops(&self, nodes: impl IntoIterator<Item = usize>) -> Vec<usize> {
        let mut nodes: Vec<_> = nodes.into_iter().collect();
        nodes.sort_unstable_by_key(|&node| self.ranges[node].start);
        let mut end = 0;
        nodes.retain(|&node| {
            let top = self.ranges[node].start >= end;
            if top {
                end = self.ranges[node].end;
            }
            top
        });
        nodes
    }

    /// Whether one of the nodes from [Self::tops] is on the path of a node.
    fn has_top(&self, tops: &[usize], node: usize) -> bool {
        let at = self.ranges[node].start;
        let after = tops.partition_point(|&top| self.ranges[top].start <= at);
        after > 0 && at < self.ranges[tops[after - 1]].end
    }
}

// Each holder was placed before the work that waited for it.
fn add_up<T: AddAssign + Copy>(
    shop: &Shop<'_>,
    values: &mut [T],
    parent: impl Fn(usize) -> Option<usize>,
) {
    for &node in shop.sequence.iter().rev() {
        if let Some(parent) = parent(node) {
            let behind = values[node];
            values[parent] += behind;
        }
    }
}

/// Gives each node a range that contains the ranges of all nodes behind it.
fn ranges(shop: &Shop<'_>, parents: &[Option<usize>]) -> Vec<Range<usize>> {
    let mut size = vec![1; parents.len()];
    for &node in shop.sequence.iter().rev() {
        if let Some(parent) = parents[node] {
            size[parent] += size[node];
        }
    }
    let mut ranges = vec![0..0; parents.len()];
    // Next free place in the range of each node.
    let mut free = vec![0; parents.len()];
    let mut root = 0;
    let other = shop.windows.len()..parents.len();
    for node in other.chain(shop.sequence.iter().copied()) {
        let next = match parents[node] {
            Some(parent) => &mut free[parent],
            None => &mut root,
        };
        let start = *next;
        *next += size[node];
        ranges[node] = start..start + size[node];
        free[node] = start + 1;
    }
    ranges
}

/// One holder with its business key.
struct Row<K> {
    key: K,
    holder: HolderKey,
    sums: Sums,
    own: Option<LateSums>,
    gap_s: Option<u64>,
}

/// Lists the holders of each type with a value above zero, the largest first.
///
/// Each work center has its row, also without a value.
pub(super) fn holders(
    shop: &Shop<'_>,
    forest: &Forest,
    reasons: &[StartReason],
    context: &ExplainContext<'_>,
) -> (Vec<HolderSums>, HolderCounts) {
    let limit = context.limits.holders_per_type;
    let mut result = Vec::new();
    fn single<K>(forest: &Forest, key: K, holder: HolderKey, node: usize) -> Row<K> {
        Row {
            key,
            holder,
            sums: forest.below[node],
            own: Some(forest.own_below[node]),
            gap_s: Some(forest.gap_s[node]),
        }
    }
    let ejected = shop.ejected.iter().enumerate();
    let ejected = ejected.filter_map(|(index, &(name, supply))| {
        let holder = match supply {
            Supply::Order(id) => HolderKey::Order(id.clone()),
            Supply::Transfer(id) => HolderKey::Transfer(id.clone()),
            Supply::Inventory | Supply::External => return None,
        };
        let node = forest.node(Holder::Ejected(index));
        Some(single(forest, name, holder, node))
    });
    let (lost_orders, lost_transfers): (Vec<_>, Vec<_>) =
        ejected.partition(|row| matches!(row.holder, HolderKey::Order(_)));

    let parts = (0..forest.parts).map(|index| {
        let node = forest.node(Holder::Part(index));
        single(forest, index, HolderKey::Part(index), node)
    });
    let parts = largest(parts, limit, &mut result);

    let orders = shop.orders.iter().map(|order| {
        let steps = order.operations.clone();
        Row {
            key: order.input.durable_key.as_str(),
            holder: HolderKey::Order(order.input.order_ref.clone()),
            sums: forest.sum(steps.clone()),
            own: Some(forest.sum_own(steps.clone())),
            gap_s: Some(forest.gap_s[steps].iter().sum()),
        }
    });
    let orders = largest(orders.chain(lost_orders), limit, &mut result);

    let operations = (0..forest.operations)
        .map(|index| single(forest, index, HolderKey::Operation(index), index));
    let operations = largest(operations, limit, &mut result);

    let transfers = shop.transfers.iter().enumerate().map(|(index, transfer)| {
        let holder = HolderKey::Transfer(transfer.transfer_ref.clone());
        let node = forest.node(Holder::Transfer(index));
        single(forest, transfer.durable_key.as_str(), holder, node)
    });
    let transfers = largest(transfers.chain(lost_transfers), limit, &mut result);

    let centers = centers(shop, forest, reasons);
    let work_centers = centers.len();
    result.extend(centers);
    let counts = HolderCounts {
        parts,
        orders,
        operations,
        transfers,
        work_centers,
    };
    (result, counts)
}

/// Adds up the sales and gaps whose path waits at each work center at least one time.
///
/// The gaps at the stations of the center itself do not count.
fn centers(shop: &Shop<'_>, forest: &Forest, reasons: &[StartReason]) -> Vec<HolderSums> {
    let mut waits = vec![Vec::new(); shop.centers.len()];
    for (index, operation) in shop.operations.iter().enumerate() {
        if let Some((station, _)) = operation.place
            && reasons[index].reason == Reason::Station
        {
            for &center in &shop.stations[station].centers {
                waits[center].push(index);
            }
        }
    }
    let tops: Vec<_> = waits.into_iter().map(|nodes| forest.tops(nodes)).collect();
    let mut sums: Vec<_> = tops.iter().map(|t| forest.sum(t.iter().copied())).collect();
    for &(station, holder, open_s, late_s) in &forest.gaps {
        for &center in &shop.stations[station].centers {
            if forest.has_top(&tops[center], holder) {
                sums[center].gap_path_s -= open_s;
                sums[center].gap_late_s -= late_s;
            }
        }
    }
    let rows = sums.into_iter().enumerate().map(|(index, sums)| Row {
        key: index,
        holder: HolderKey::Center(index),
        sums,
        own: None,
        gap_s: None,
    });
    let mut rows: Vec<_> = rows.collect();
    sort(&mut rows);
    rows.into_iter().map(HolderSums::from).collect()
}

impl<K> From<Row<K>> for HolderSums {
    fn from(row: Row<K>) -> Self {
        Self {
            // Work without a place never waits at a station.
            unscheduled_sales: row.own.map(|_| row.sums.unscheduled_sales),
            holder: row.holder,
            late: row.sums.late,
            own: row.own,
            gap_s: row.gap_s,
            gap_path_s: row.sums.gap_path_s,
            gap_late_s: row.sums.gap_late_s,
            saved: None,
        }
    }
}

/// Puts the largest values first. Equal values follow the business key.
fn sort<K: Ord>(rows: &mut [Row<K>]) {
    rows.sort_unstable_by(|a, b| {
        let values = |s: &Sums| (s.unscheduled_sales, s.late.days, s.gap_late_s, s.gap_path_s);
        let order = values(&b.sums).cmp(&values(&a.sums));
        order.then_with(|| a.key.cmp(&b.key))
    });
}

/// Chooses holders by their sales without a date and their days late.
///
/// The holders have the order of [sort]. Two lists get the places in turn. One has the most
/// sales without a date first, the other one the most days late. So one kind of trouble never
/// hides the other one. If a list ends, the other one gets its places. Holders without such
/// a sale come last.
pub(super) fn choose(values: &[(u64, u64)], places: usize) -> Vec<usize> {
    let having = |value: fn(&(u64, u64)) -> u64| -> Vec<usize> {
        let all = 0..values.len();
        all.filter(|&index| value(&values[index]) > 0).collect()
    };
    // The holders already have this order for the sales without a date.
    let undated = having(|row| row.0);
    let mut late = having(|row| row.1);
    late.sort_by_key(|&index| std::cmp::Reverse(values[index].1));
    let mut lists = [undated.into_iter(), late.into_iter()];
    let mut chosen = Vec::with_capacity(places.min(values.len()));
    let mut taken = vec![false; values.len()];
    loop {
        let before = chosen.len();
        for list in &mut lists {
            if chosen.len() < places
                && let Some(index) = list.find(|&index| !taken[index])
            {
                taken[index] = true;
                chosen.push(index);
            }
        }
        if chosen.len() == before {
            break;
        }
    }
    let rest = (0..values.len()).filter(|&index| !taken[index]);
    chosen.extend(rest.take(places - chosen.len()));
    chosen
}

/// Adds the holders of one type that [choose] selects, and returns how many have a value.
fn largest<K: Ord>(
    rows: impl Iterator<Item = Row<K>>,
    limit: usize,
    result: &mut Vec<HolderSums>,
) -> usize {
    // Each gap on a holder is also on its path.
    let mut rows: Vec<_> = rows.filter(|row| row.sums != Sums::default()).collect();
    sort(&mut rows);
    let count = rows.len();
    let values = |row: &Row<K>| (row.sums.unscheduled_sales, row.sums.late.days);
    let mut kept = vec![false; count];
    for index in choose(&rows.iter().map(values).collect::<Vec<_>>(), limit) {
        kept[index] = true;
    }
    let rows = rows.into_iter().zip(kept).filter(|(_, kept)| *kept);
    result.extend(rows.map(|(row, _)| HolderSums::from(row)));
    count
}

#[cfg(test)]
mod tests {
    use super::choose;

    #[test]
    fn two_lists_share_the_places() {
        // Sales without a date and days late, in the order of the holders.
        let both = [
            (5, 9),
            (4, 0),
            (3, 0),
            (2, 7),
            (0, 8),
            (0, 7),
            (0, 0),
            (0, 0),
        ];
        assert!(choose(&both, 0).is_empty());
        assert_eq!(choose(&both, 1), [0]);
        // The first holder has a place in the first list, so the second list goes on.
        assert_eq!(choose(&both, 4), [0, 4, 1, 3]);
        assert_eq!(choose(&both, 6), [0, 4, 1, 3, 2, 5]);
        assert_eq!(choose(&both, 7), [0, 4, 1, 3, 2, 5, 6]);
        assert_eq!(choose(&both, 100), [0, 4, 1, 3, 2, 5, 6, 7]);
        // The free places of one list go to the other one.
        assert_eq!(choose(&[(1, 0), (0, 9), (0, 9), (0, 8)], 4), [0, 1, 2, 3]);
        assert_eq!(choose(&[(3, 0), (2, 0), (1, 0), (0, 1)], 3), [0, 3, 1]);
    }

    #[test]
    fn each_list_gets_half_of_the_places() {
        let rows: Vec<_> = (0..300)
            .map(|i| (300 - i, 0))
            .chain((1..=300).map(|d| (0, d)))
            .collect();
        let chosen = choose(&rows, 100);
        assert_eq!(chosen.len(), 100);
        let open: Vec<_> = chosen.iter().copied().filter(|&i| i < 300).collect();
        let late: Vec<_> = chosen.into_iter().filter(|&i| i >= 300).collect();
        assert_eq!(open, (0..50).collect::<Vec<_>>());
        assert_eq!(late, (550..600).rev().collect::<Vec<_>>());
    }
}
