//! Late sales and gaps behind each holder.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::ops::{AddAssign, Range};

use super::shop::Shop;
use super::{
    ExplainContext, Gap, Holder, HolderCounts, HolderKey, HolderSums, Sale, SaleResult, SaleTimes,
    StartReason,
};
use crate::material::Supply;
use crate::{OrderRef, SchedTime, TransferRef, duration};

const DAY_S: u64 = 86_400;

/// Finds the end of each sale and the supply that decides it.
pub(super) fn sales(shop: &Shop<'_>, context: &ExplainContext<'_>) -> Vec<SaleResult> {
    let supplies = Supplies::new(shop, context);
    context
        .sales
        .iter()
        .map(|sale| supplies.sale(sale))
        .collect()
}

/// Finds the supplies of the sales in the schedule.
struct Supplies<'a> {
    shop: &'a Shop<'a>,
    context: &'a ExplainContext<'a>,
    // Only lookups use these maps, so their order does not matter.
    orders: HashMap<&'a OrderRef, usize>,
    transfers: HashMap<&'a TransferRef, usize>,
    ejected: BTreeMap<&'a Supply, usize>,
}

impl<'a> Supplies<'a> {
    fn new(shop: &'a Shop<'a>, context: &'a ExplainContext<'a>) -> Self {
        let orders = shop.orders.iter();
        let transfers = shop.transfers.iter().enumerate();
        let ejected = shop.ejected.iter().enumerate();
        Self {
            orders: orders
                .map(|o| (&o.input.order_ref, o.operations.end - 1))
                .collect(),
            transfers: transfers.map(|(i, t)| (&t.transfer_ref, i)).collect(),
            ejected: ejected.map(|(i, &(_, supply))| (supply, i)).collect(),
            shop,
            context,
        }
    }

    fn holder(&self, supply: &Supply) -> Option<Holder> {
        let known = match supply {
            Supply::Order(id) => self.orders.get(id).copied().map(Holder::Operation),
            Supply::Transfer(id) => self.transfers.get(id).copied().map(Holder::Transfer),
            Supply::Inventory | Supply::External => None,
        };
        known.or_else(|| self.ejected.get(supply).copied().map(Holder::Ejected))
    }

    /// Returns when the goods of a supply are usable.
    ///
    /// Production has no goods processing here, as in the summary of a schedule.
    fn usable_at(&self, holder: Holder) -> Option<SchedTime> {
        match holder {
            Holder::Operation(index) => self.shop.windows[index].ok().map(|(_, end_at)| end_at),
            Holder::Transfer(index) => {
                let (_, arrival_at) = self.shop.windows[self.shop.operations.len() + index].ok()?;
                let transfer = self.shop.transfers[index];
                let days = self
                    .context
                    .receiving_days
                    .get(&transfer.dst_site_location_id);
                duration::apply_lag(
                    arrival_at,
                    self.context.goods_processing.get(&transfer.transfer_ref)?,
                    days.map(Vec::as_slice).unwrap_or_default(),
                    self.shop.horizon,
                )
            }
            Holder::Part(_) | Holder::Ejected(_) => None,
        }
    }

    fn sale(&self, sale: &Sale) -> SaleResult {
        let supplies: Vec<_> = sale
            .supplies
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let last = self.holder(&row.supply);
                let usable_at = last.and_then(|holder| self.usable_at(holder));
                (index, last, usable_at.map(|at| (at, row.need_end_at)))
            })
            .collect();
        // Work comes first, then ejected supplies and then unknown ones.
        let first = supplies
            .iter()
            .filter(|(_, _, times)| times.is_none())
            .min_by_key(|(_, last, _)| (last.is_none(), *last));
        if let Some(&(supply, last, _)) = first {
            return SaleResult {
                supply,
                last,
                times: None,
            };
        }
        let latest = supplies
            .iter()
            .filter_map(|&(supply, last, times)| {
                let (usable_at, need_end_at) = times?;
                Some((
                    supply,
                    last,
                    usable_at,
                    usable_at.0.saturating_sub(need_end_at.0),
                ))
            })
            .min_by_key(|&(_, last, _, delay)| (Reverse(delay), last));
        let Some((supply, last, usable_at, delay)) = latest else {
            unreachable!("each sale has a supply");
        };
        let late_s = u64::try_from(delay).unwrap_or(0);
        SaleResult {
            supply,
            last,
            times: Some(SaleTimes {
                usable_at,
                late_s,
                late_days: late_s.div_ceil(DAY_S),
            }),
        }
    }
}

/// Values on one node or on all nodes behind it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Sums {
    pub(super) late_days: u64,
    pub(super) gap_late_s: u64,
    pub(super) gap_path_s: u64,
    pub(super) late_sales: u64,
    pub(super) late_s: u64,
}

impl AddAssign for Sums {
    fn add_assign(&mut self, other: Self) {
        self.late_days += other.late_days;
        self.gap_late_s += other.gap_late_s;
        self.gap_path_s += other.gap_path_s;
        self.late_sales += other.late_sales;
        self.late_s += other.late_s;
    }
}

/// The trees of all holders.
///
/// The nodes are the work by position, then the parts and then the ejected supplies.
#[derive(Debug)]
pub(super) struct Forest {
    /// Range of each node in a walk that visits a node before everything behind it.
    ranges: Vec<Range<usize>>,
    below: Vec<Sums>,
    /// Gaps that wait directly for each node.
    gap_s: Vec<u64>,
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
            below: vec![Sums::default(); count],
            gap_s: vec![0; count],
            work,
            parts,
        };
        let parents: Vec<Option<usize>> = (0..count)
            .map(|node| {
                let holder = reasons.get(node)?.holder?;
                Some(forest.node(shop, holder))
            })
            .collect();
        for sale in sales {
            if let (Some(last), Some(times)) = (sale.last, sale.times)
                && times.late_s > 0
            {
                let node = forest.node(shop, last);
                forest.below[node] += Sums {
                    late_sales: 1,
                    late_s: times.late_s,
                    late_days: times.late_days,
                    ..Sums::default()
                };
            }
        }
        // The marks of the gaps need the late sales behind all work.
        forest.add_up(shop, &parents);
        let mut gap_sums = vec![Sums::default(); count];
        for gap in gaps {
            let Some(next) = gap.next else { continue };
            gap.before_late_sale = forest.is_late(next);
            let Some(parent) = parents[next].filter(|_| gap.reason == reasons[next].reason) else {
                continue;
            };
            forest.gap_s[parent] += gap.open_s;
            gap_sums[parent] += Sums {
                gap_path_s: gap.open_s,
                gap_late_s: if gap.before_late_sale { gap.open_s } else { 0 },
                ..Sums::default()
            };
        }
        std::mem::swap(&mut forest.below, &mut gap_sums);
        forest.add_up(shop, &parents);
        for (total, late) in forest.below.iter_mut().zip(gap_sums) {
            *total += late;
        }
        forest.ranges = ranges(shop, &parents);
        forest
    }

    fn node(&self, shop: &Shop<'_>, holder: Holder) -> usize {
        match holder {
            Holder::Operation(index) => index,
            Holder::Transfer(index) => shop.operations.len() + index,
            Holder::Part(index) => self.work + index,
            Holder::Ejected(index) => self.work + self.parts + index,
        }
    }

    // Each holder was placed before the work that waited for it.
    fn add_up(&mut self, shop: &Shop<'_>, parents: &[Option<usize>]) {
        for &node in shop.sequence.iter().rev() {
            if let Some(parent) = parents[node] {
                let behind = self.below[node];
                self.below[parent] += behind;
            }
        }
    }

    /// Whether some work is on the path of a late sale.
    pub(super) fn is_late(&self, work: usize) -> bool {
        self.below[work].late_sales > 0
    }

    /// Adds the values behind several nodes. Each path counts one time.
    pub(super) fn sum(&self, nodes: impl IntoIterator<Item = usize>) -> Sums {
        let mut sums = Sums::default();
        for node in self.tops(nodes) {
            sums += self.below[node];
        }
        sums
    }

    /// Keeps the nodes that have no other one of them on the way to their root.
    fn tops(&self, nodes: impl IntoIterator<Item = usize>) -> Vec<usize> {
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

/// Lists the holders of each type with a value above zero, the largest first.
pub(super) fn holders(
    shop: &Shop<'_>,
    forest: &Forest,
    context: &ExplainContext<'_>,
) -> (Vec<HolderSums>, HolderCounts) {
    let limit = context.limits.holders_per_type;
    let mut result = Vec::new();
    let single = |node: usize| (forest.below[node], forest.gap_s[node]);
    let ejected = shop
        .ejected
        .iter()
        .enumerate()
        .map(|(index, &(name, supply))| {
            let node = forest.work + forest.parts + index;
            (name, supply, single(node))
        });
    let parts = (0..forest.parts).map(|index| {
        let sums = single(forest.work + index);
        (index, HolderKey::Part(index), sums)
    });
    let parts = largest(parts, limit, &mut result);

    let orders = shop.orders.iter().map(|order| {
        let sums = forest.sum(order.operations.clone());
        let gap_s = forest.gap_s[order.operations.clone()].iter().sum();
        let key = HolderKey::Order(order.input.order_ref.clone());
        (order.input.durable_key.as_str(), key, (sums, gap_s))
    });
    let lost = ejected
        .clone()
        .filter_map(|(name, supply, sums)| match supply {
            Supply::Order(id) => Some((name, HolderKey::Order(id.clone()), sums)),
            _ => None,
        });
    let orders = largest(orders.chain(lost), limit, &mut result);

    let operations =
        (0..shop.operations.len()).map(|index| (index, HolderKey::Operation(index), single(index)));
    let operations = largest(operations, limit, &mut result);

    let transfers = shop.transfers.iter().enumerate().map(|(index, transfer)| {
        let sums = single(shop.operations.len() + index);
        let key = HolderKey::Transfer(transfer.transfer_ref.clone());
        (transfer.durable_key.as_str(), key, sums)
    });
    let lost = ejected.filter_map(|(name, supply, sums)| match supply {
        Supply::Transfer(id) => Some((name, HolderKey::Transfer(id.clone()), sums)),
        _ => None,
    });
    let transfers = largest(transfers.chain(lost), limit, &mut result);
    let counts = HolderCounts {
        parts,
        orders,
        operations,
        transfers,
    };
    (result, counts)
}

/// Adds the first holders of one type and returns how many have a value.
///
/// Equal values follow the business key.
fn largest<K: Ord>(
    holders: impl Iterator<Item = (K, HolderKey, (Sums, u64))>,
    limit: usize,
    result: &mut Vec<HolderSums>,
) -> usize {
    let mut rows: Vec<_> = holders
        .filter(|(_, _, (sums, gap_s))| *sums != Sums::default() || *gap_s > 0)
        .collect();
    rows.sort_unstable_by(|(a, _, (left, _)), (b, _, (right, _))| {
        let order = |s: &Sums| (s.late_days, s.gap_late_s, s.gap_path_s);
        order(right).cmp(&order(left)).then_with(|| a.cmp(b))
    });
    let count = rows.len();
    result.extend(
        rows.into_iter()
            .take(limit)
            .map(|(_, holder, (sums, gap_s))| HolderSums {
                holder,
                late_sales: sums.late_sales,
                late_s: sums.late_s,
                late_days: sums.late_days,
                gap_s,
                gap_path_s: sums.gap_path_s,
                gap_late_s: sums.gap_late_s,
            }),
    );
    count
}
