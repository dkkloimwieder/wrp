//! Hours that the largest parts and orders passed on to late sales.
//!
//! Remove one holder and calculate the times again. The station and the order of the work
//! stay. The schedule already takes the first possible start, so without a removal this
//! gives the stored times. Then only work with a changed input needs a new time.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::ops::Range;

use super::sales::{Supplies, late_days};
use super::shop::{Lists, Shop};
use super::sums::{Forest, choose};
use super::{
    ExplainContext, Holder, HolderKey, HolderSale, HolderSums, SaleResult, Saved, SavedSums,
};
use crate::material::Supply;
use crate::{OrderRef, SchedTime};

/// A holder without its effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Removed {
    /// The part is there when the schedule starts.
    Part(usize),
    /// The operations of the order use no station time and end when they are ready.
    Order(usize),
    /// An ejected order never moved placed work.
    Nothing,
}

/// Adds the saved values to the parts and orders with the most sales without a date and with
/// the most days late, and lists the sales behind them.
///
/// Returns the list, and whether the limit stopped the calculation.
pub(super) fn all(
    shop: &Shop<'_>,
    forest: &Forest,
    supplies: &Supplies<'_>,
    context: &ExplainContext<'_>,
    sales: &[SaleResult],
    holders: &mut [HolderSums],
) -> (Vec<HolderSale>, bool) {
    let mut behind = Vec::new();
    for (index, sale) in sales.iter().enumerate() {
        if let Some(last) = sale.last
            && sale.times.is_none_or(|times| times.late_s > 0)
        {
            let node = forest.node(last);
            behind.push((forest.range(node).start, index, node));
        }
    }
    behind.sort_unstable();
    // Only lookups use this map, so its order does not matter.
    let orders = shop.orders.iter().enumerate();
    let orders: HashMap<&OrderRef, usize> = orders.map(|(i, o)| (&o.input.order_ref, i)).collect();
    let mut recalculation = Recalculation::new(shop, context.limits.recalculated);
    let mut rows = Vec::new();
    // The parts come first. In both types, the two lists take turns, so the limit of new
    // times never leaves all late sales without a value.
    let parts = first(holders, context, |key| matches!(key, HolderKey::Part(_)));
    let others = first(holders, context, |key| matches!(key, HolderKey::Order(_)));
    for holder in parts.into_iter().chain(others) {
        let sums = &mut holders[holder];
        let (removed, nodes) = match &sums.holder {
            HolderKey::Part(part) => {
                let node = forest.node(Holder::Part(*part));
                (Removed::Part(*part), node..node + 1)
            }
            HolderKey::Order(id) => match orders.get(id) {
                Some(&order) => {
                    let nodes = shop.orders[order].operations.clone();
                    (Removed::Order(order), nodes)
                }
                None => {
                    let is_holder = |s: &Supply| matches!(s, Supply::Order(o) if o == id);
                    let Some(index) = shop.ejected.iter().position(|(_, s)| is_holder(s)) else {
                        unreachable!("an order without operations has invalid data");
                    };
                    let node = forest.node(Holder::Ejected(index));
                    (Removed::Nothing, node..node + 1)
                }
            },
            HolderKey::Operation(_) | HolderKey::Transfer(_) | HolderKey::Center(_) => {
                unreachable!("only parts and orders have saved values")
            }
        };
        let pairs = pairs(forest, &behind, nodes);
        let calculated = recalculation.remove(removed);
        let mut saved = SavedSums::default();
        for (sale, own) in pairs {
            let mut row = HolderSale {
                holder,
                sale,
                own,
                saved: None,
            };
            if calculated && let Some(times) = sales[sale].times {
                let late_s = supplies.late_s(sale, |index| recalculation.end(index));
                // A trip can end later after a clock change. That saves nothing.
                let late_s = late_s.unwrap_or(times.late_s);
                let value = Saved {
                    seconds: times.late_s.saturating_sub(late_s),
                    days: times.late_days.saturating_sub(late_days(late_s)),
                };
                let sum = if own {
                    &mut saved.own
                } else {
                    &mut saved.other
                };
                sum.seconds += value.seconds;
                sum.days += value.days;
                row.saved = Some(value);
            }
            rows.push(row);
        }
        sums.saved = calculated.then_some(saved);
    }
    rows.sort_unstable_by_key(|row: &HolderSale| (row.holder, row.sale));
    (rows, recalculation.stopped)
}

/// Returns the positions of the holders of one type that get saved values.
fn first(
    holders: &[HolderSums],
    context: &ExplainContext<'_>,
    of_type: impl Fn(&HolderKey) -> bool,
) -> Vec<usize> {
    let rows = holders.iter().enumerate();
    let (positions, values): (Vec<_>, Vec<_>) = rows
        .filter(|(_, row)| of_type(&row.holder))
        .map(|(index, row)| (index, (row.unscheduled_sales.unwrap_or(0), row.late.days)))
        .unzip();
    let chosen = choose(&values, context.limits.saved_holders);
    chosen.into_iter().map(|index| positions[index]).collect()
}

/// Lists the sales behind the nodes of one holder, and whether the holder is on the path
/// before the first wait for a station.
fn pairs(
    forest: &Forest,
    behind: &[(usize, usize, usize)],
    nodes: Range<usize>,
) -> BTreeMap<usize, bool> {
    let mut pairs = BTreeMap::new();
    for node in nodes {
        let range = forest.range(node);
        let first = behind.partition_point(|&(at, ..)| at < range.start);
        for &(_, sale, last) in behind[first..]
            .iter()
            .take_while(|&&(at, ..)| at < range.end)
        {
            *pairs.entry(sale).or_insert(false) |= forest.is_own(last, node);
        }
    }
    pairs
}

/// New times of the work that changes after a removal.
struct Recalculation<'a> {
    shop: &'a Shop<'a>,
    successors: Lists<usize>,
    /// Work that needs each part.
    users: Vec<Vec<usize>>,
    /// Operations that can still get a new time in all removals together.
    left: usize,
    stopped: bool,
    round: usize,
    /// Round in which each work got its new end.
    changed: Vec<usize>,
    ends: Vec<SchedTime>,
    queued: Vec<usize>,
}

impl<'a> Recalculation<'a> {
    fn new(shop: &'a Shop<'a>, limit: usize) -> Self {
        let count = shop.windows.len();
        let mut successors = vec![Vec::new(); count];
        let mut users = vec![Vec::new(); shop.parts.len()];
        for index in (0..count).filter(|&index| shop.windows[index].is_ok()) {
            for edge in shop.edges(index) {
                successors[edge.from].push(index);
            }
            for part in shop.dates(index).iter().filter_map(|(part, _)| *part) {
                users[part].push(index);
            }
        }
        Self {
            shop,
            successors: Lists::collect(successors.into_iter()),
            users,
            left: limit,
            stopped: false,
            round: 0,
            changed: vec![0; count],
            ends: vec![SchedTime(0); count],
            queued: vec![0; count],
        }
    }

    /// Returns the end of work after the last removal.
    fn end(&self, index: usize) -> Option<SchedTime> {
        if self.changed[index] == self.round {
            return Some(self.ends[index]);
        }
        self.shop.end(index)
    }

    /// Calculates the times without a holder. Returns false if the limit stops it.
    ///
    /// After that, no other holder gets a value.
    fn remove(&mut self, removed: Removed) -> bool {
        if self.stopped {
            return false;
        }
        self.round += 1;
        // Each input ends before the work starts, or was placed before it at the same time.
        let mut queue = BinaryHeap::new();
        match removed {
            Removed::Part(part) => {
                for index in self.users[part].clone() {
                    self.push(&mut queue, index);
                }
            }
            Removed::Order(order) => {
                for index in self.shop.orders[order].operations.clone() {
                    self.push(&mut queue, index);
                    if let Some(next) = self.next(index, removed) {
                        self.push(&mut queue, next);
                    }
                }
            }
            Removed::Nothing => {}
        }
        while let Some(Reverse((_, _, index))) = queue.pop() {
            if self.left == 0 {
                self.stopped = true;
                return false;
            }
            self.left -= 1;
            // Without a possible time, the work keeps its stored one.
            let end = self.time(index, removed).or(self.shop.end(index));
            let Some(end) = end.filter(|&end| Some(end) != self.shop.end(index)) else {
                continue;
            };
            self.changed[index] = self.round;
            self.ends[index] = end;
            for position in 0..self.successors.get(index).len() {
                let next = self.successors.get(index)[position];
                self.push(&mut queue, next);
            }
            if !self.is_removed(index, removed)
                && let Some(next) = self.next(index, removed)
            {
                self.push(&mut queue, next);
            }
        }
        true
    }

    fn push(&mut self, queue: &mut BinaryHeap<Reverse<(SchedTime, usize, usize)>>, index: usize) {
        if let Ok((start_at, _)) = self.shop.windows[index]
            && self.queued[index] != self.round
        {
            self.queued[index] = self.round;
            queue.push(Reverse((start_at, self.shop.rank[index], index)));
        }
    }

    fn is_removed(&self, index: usize, removed: Removed) -> bool {
        let order = self.shop.operations.get(index).map(|op| op.order);
        order.is_some_and(|order| removed == Removed::Order(order))
    }

    /// Returns the next operation on the same station that still uses it.
    fn next(&self, index: usize, removed: Removed) -> Option<usize> {
        let (station, position) = self.shop.operations.get(index)?.place?;
        let queue = &self.shop.stations[station].queue[position + 1..];
        let mut queue = queue.iter().copied();
        queue.find(|&next| !self.is_removed(next, removed))
    }

    /// Returns the new end of one operation or transfer.
    fn time(&self, index: usize, removed: Removed) -> Option<SchedTime> {
        let mut ready_at = SchedTime(0);
        self.shop.conditions(
            index,
            |from| self.end(from),
            |condition| {
                let holder = condition.holder;
                if !matches!((removed, holder), (Removed::Part(a), Some(Holder::Part(b))) if a == b)
                {
                    ready_at = ready_at.max(condition.at);
                }
            },
        )?;
        let Some(operation) = self.shop.operations.get(index) else {
            return Some(self.shop.trip(index, ready_at)?.arrival_at);
        };
        if self.is_removed(index, removed) {
            return Some(ready_at);
        }
        if let Some((station, position)) = operation.place {
            let queue = &self.shop.stations[station].queue[..position];
            let mut queue = queue.iter().rev().copied();
            if let Some(before) = queue.find(|&before| !self.is_removed(before, removed)) {
                ready_at = ready_at.max(self.end(before)?);
            }
        }
        self.shop.place(index, ready_at).map(|(_, end_at)| end_at)
    }
}
