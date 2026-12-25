//! Finds the same planned order in two runs. The parent module describes the rule.

use std::collections::BTreeSet;

use chrono::NaiveDate;
use mrp_core::OrderType;
use rust_decimal::Decimal;

use super::OrderView;

pub(super) type Values<'a> = (OrderType, &'a str, Decimal, NaiveDate, NaiveDate);

/// Returns the values that a planned order must keep.
pub(super) fn values(order: &OrderView) -> Values<'_> {
    (
        order.order_type,
        &order.source,
        order.quantity,
        order.release_date,
        order.receipt_date,
    )
}

/// Counts the needs that both orders serve.
fn common(a: &OrderView, b: &OrderView) -> usize {
    a.needs.intersection(&b.needs).count()
}

fn has(open: Option<&BTreeSet<String>>, order: &OrderView) -> bool {
    open.is_some_and(|open| !open.is_disjoint(&order.needs))
}

// Planned orders of one item at one site.
pub(super) struct Group<'a> {
    old: Vec<&'a OrderView>,
    new: Vec<&'a OrderView>,
    pub(super) pairs: Vec<(&'a OrderView, &'a OrderView)>,
    // Open needs of the item in both runs, whoever covers them.
    open_before: Option<&'a BTreeSet<String>>,
    open_after: Option<&'a BTreeSet<String>>,
}

impl<'a> Group<'a> {
    pub(super) fn new(
        mut old: Vec<&'a OrderView>,
        mut new: Vec<&'a OrderView>,
        open_before: Option<&'a BTreeSet<String>>,
        open_after: Option<&'a BTreeSet<String>>,
    ) -> Self {
        for list in [&mut old, &mut new] {
            list.sort_by_key(|order| {
                let dates = (order.receipt_date, order.release_date);
                (dates, order.quantity, order.id.as_str())
            });
        }
        let mut group = Self {
            old,
            new,
            pairs: Vec::new(),
            open_before,
            open_after,
        };
        group.pair();
        group
    }

    /// Whether a need of this order is still open in the second run.
    pub(super) fn is_open(&self, old: &OrderView) -> bool {
        has(self.open_after, old)
    }

    /// Whether a need of this order was open in the first run.
    pub(super) fn was_open(&self, new: &OrderView) -> bool {
        has(self.open_before, new)
    }

    /// Orders of the first run whose needs no order of the item serves now.
    pub(super) fn vanished(&self) -> Vec<&'a OrderView> {
        let mut lone = self.lone(&self.old, |(old, _)| old);
        lone.retain(|old| self.pairs.iter().all(|(_, new)| common(old, new) == 0));
        lone
    }

    /// Orders of the second run whose needs no order of the item served before.
    pub(super) fn appeared(&self) -> Vec<&'a OrderView> {
        let mut lone = self.lone(&self.new, |(_, new)| new);
        lone.retain(|new| self.pairs.iter().all(|(old, _)| common(old, new) == 0));
        lone
    }

    fn lone(
        &self,
        list: &[&'a OrderView],
        side: impl Fn(&(&'a OrderView, &'a OrderView)) -> &'a OrderView,
    ) -> Vec<&'a OrderView> {
        let taken: BTreeSet<_> = self
            .pairs
            .iter()
            .map(|pair| side(pair).id.as_str())
            .collect();
        let free = list
            .iter()
            .filter(|order| !taken.contains(order.id.as_str()));
        free.copied().collect()
    }

    fn take(&mut self, matches: impl Fn(&OrderView, &OrderView) -> bool) {
        for old in self.lone(&self.old, |(old, _)| old) {
            let new = self.lone(&self.new, |(_, new)| new);
            if let Some(new) = new.into_iter().find(|new| matches(old, new)) {
                self.pairs.push((old, new));
            }
        }
    }

    fn pair(&mut self) {
        self.take(|old, new| old.needs == new.needs && values(old) == values(new));
        // The same orders as before can serve other needs. Nothing changed for the plant.
        let sorted = |orders: &[&'a OrderView]| {
            let mut rows: Vec<_> = orders.iter().map(|order| values(order)).collect();
            rows.sort();
            rows
        };
        if sorted(&self.old) == sorted(&self.new) {
            self.take(|old, new| values(old) == values(new));
            return;
        }
        self.take(|old, new| old.needs == new.needs);
        loop {
            let old = self.lone(&self.old, |(old, _)| old);
            let new = self.lone(&self.new, |(_, new)| new);
            let mut best: Option<(usize, &OrderView, &OrderView)> = None;
            for old in old {
                for new in &new {
                    let count = common(old, new);
                    if count > best.map_or(0, |(count, ..)| count) {
                        best = Some((count, old, *new));
                    }
                }
            }
            let Some((_, old, new)) = best else { break };
            self.pairs.push((old, new));
        }
        self.take(|old, new| values(old) == values(new));
        let (before, after) = (self.open_before, self.open_after);
        self.take(|old, new| old.quantity == new.quantity && has(after, old) && has(before, new));
        self.undo_exchanges();
    }

    // Follows the values from pair to pair. If the way comes back, the orders only exchange
    // their values. Then each order gets the partner with its own values.
    fn undo_exchanges(&mut self) {
        let changed = |(old, new): &(&OrderView, &OrderView)| values(old) != values(new);
        let mut start = 0;
        while start < self.pairs.len() {
            let mut way = vec![start];
            while let Some(&last) = way.last().filter(|last| changed(&self.pairs[**last])) {
                let wanted = values(self.pairs[last].1);
                if wanted == values(self.pairs[start].0) {
                    let news: Vec<_> = way.iter().map(|index| self.pairs[*index].1).collect();
                    for (step, new) in news.into_iter().enumerate() {
                        self.pairs[way[(step + 1) % way.len()]].1 = new;
                    }
                    break;
                }
                let next = (start..self.pairs.len()).find(|index| {
                    let pair = &self.pairs[*index];
                    !way.contains(index) && changed(pair) && values(pair.0) == wanted
                });
                let Some(next) = next else { break };
                way.push(next);
            }
            start += 1;
        }
    }

    // New orders without a partner that serve needs of this one. Each belongs to one pair.
    pub(super) fn splits<'b>(
        &'b self,
        main: &'b OrderView,
    ) -> impl Iterator<Item = &'a OrderView> + 'b {
        let lone = self.lone(&self.new, |(_, new)| new);
        lone.into_iter().filter(move |new| {
            let owner = self.pairs.iter().find(|(old, _)| common(old, new) > 0);
            owner.is_some_and(|(_, partner)| partner.id == main.id)
        })
    }

    pub(super) fn joins<'b>(
        &'b self,
        main: &'b OrderView,
    ) -> impl Iterator<Item = &'a OrderView> + 'b {
        let lone = self.lone(&self.old, |(old, _)| old);
        lone.into_iter().filter(move |old| {
            let owner = self.pairs.iter().find(|(_, new)| common(old, new) > 0);
            owner.is_some_and(|(partner, _)| partner.id == main.id)
        })
    }
}
