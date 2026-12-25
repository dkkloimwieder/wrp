//! Finds the same planned order in two runs. The parent module describes the rule.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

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

/// The same order in both runs.
pub(super) struct Pair<'a> {
    pub(super) old: &'a OrderView,
    pub(super) new: &'a OrderView,
    /// New orders without a partner that serve needs of the old order. Each belongs to the
    /// first pair with a common need.
    pub(super) split: Vec<&'a OrderView>,
    /// Old orders without a partner that served needs of the new order.
    pub(super) joined: Vec<&'a OrderView>,
}

/// Planned orders of one item at one site.
pub(super) struct Group<'a> {
    pub(super) pairs: Vec<Pair<'a>>,
    /// Orders of the first run whose needs no order of the item serves now, and whether one
    /// of the needs is still open.
    pub(super) vanished: Vec<(&'a OrderView, bool)>,
    /// Orders of the second run whose needs no order of the item served before, and whether
    /// one of the needs was open.
    pub(super) appeared: Vec<(&'a OrderView, bool)>,
}

impl<'a> Group<'a> {
    /// Pairs the orders. The open needs are those of the item, whoever covers them.
    pub(super) fn new(
        mut old: Vec<&'a OrderView>,
        mut new: Vec<&'a OrderView>,
        open_before: Option<&BTreeSet<Arc<str>>>,
        open_after: Option<&BTreeSet<Arc<str>>>,
    ) -> Self {
        for list in [&mut old, &mut new] {
            list.sort_by_key(|order| {
                let dates = (order.receipt_date, order.release_date);
                (dates, order.quantity, order.id.as_str())
            });
        }
        // Most items keep all orders. Then the search below gives the same pairs.
        let same = |(old, new): (&&OrderView, &&OrderView)| {
            values(old) == values(new) && old.needs == new.needs
        };
        if old.len() == new.len() && old.iter().zip(&new).all(same) {
            let pairs = old.into_iter().zip(new).map(|(old, new)| Pair {
                old,
                new,
                split: Vec::new(),
                joined: Vec::new(),
            });
            return Self {
                pairs: pairs.collect(),
                vanished: Vec::new(),
                appeared: Vec::new(),
            };
        }
        // Numbers in place of the texts of the needs. Only equal numbers have a meaning.
        let mut numbers = HashMap::new();
        let mut old = Side::new(old, &mut numbers);
        let mut new = Side::new(new, &mut numbers);
        old.find_open(&numbers, open_after);
        new.find_open(&numbers, open_before);
        let mut pairing = Pairing {
            old,
            new,
            pairs: Vec::new(),
        };
        pairing.pair();
        pairing.finish(numbers.len())
    }
}

struct Row<'a> {
    order: &'a OrderView,
    /// Numbers of its needs in rising order.
    needs: Vec<usize>,
    /// Whether one of its needs is open in the other run.
    is_open: bool,
    has_partner: bool,
}

/// The orders of one run by date, quantity and identifier.
struct Side<'a>(Vec<Row<'a>>);

impl<'a> Side<'a> {
    fn new(orders: Vec<&'a OrderView>, numbers: &mut HashMap<&'a str, usize>) -> Self {
        let rows = orders.into_iter().map(|order| {
            let needs = order.needs.iter().map(|need| {
                let next = numbers.len();
                *numbers.entry(&**need).or_insert(next)
            });
            let mut needs: Vec<_> = needs.collect();
            needs.sort_unstable();
            Row {
                order,
                needs,
                is_open: false,
                has_partner: false,
            }
        });
        Self(rows.collect())
    }

    fn find_open(&mut self, numbers: &HashMap<&str, usize>, open: Option<&BTreeSet<Arc<str>>>) {
        let mut is_open = vec![false; numbers.len()];
        for (need, number) in numbers {
            is_open[*number] = open.is_some_and(|open| open.contains(*need));
        }
        for row in &mut self.0 {
            row.is_open = row.needs.iter().any(|need| is_open[*need]);
        }
    }

    /// Positions and rows of the orders without a partner.
    fn lone(&self) -> impl Iterator<Item = (usize, &Row<'a>)> {
        let rows = self.0.iter().enumerate();
        rows.filter(|(_, row)| !row.has_partner)
    }

    /// Lone rows with a need that a row of the pairs also has, by the first such pair, and
    /// the others. `pairs` has a position of the other side for each pair.
    fn owned(
        &self,
        pairs: &[usize],
        other: &Self,
        needs: usize,
    ) -> (Vec<Vec<&'a OrderView>>, Vec<(&'a OrderView, bool)>) {
        let mut owners = vec![None; needs];
        for (pair, row) in pairs.iter().enumerate() {
            for need in &other.0[*row].needs {
                owners[*need].get_or_insert(pair);
            }
        }
        let (mut owned, mut alone) = (vec![Vec::new(); pairs.len()], Vec::new());
        for (_, row) in self.lone() {
            let pairs = row.needs.iter().filter_map(|need| owners[*need]);
            match pairs.min() {
                Some(pair) => owned[pair].push(row.order),
                None => alone.push((row.order, row.is_open)),
            }
        }
        (owned, alone)
    }
}

struct Pairing<'a> {
    old: Side<'a>,
    new: Side<'a>,
    /// Positions in both sides.
    pairs: Vec<(usize, usize)>,
}

impl<'a> Pairing<'a> {
    fn add(&mut self, old: usize, new: usize) {
        self.old.0[old].has_partner = true;
        self.new.0[new].has_partner = true;
        self.pairs.push((old, new));
    }

    /// Gives each lone old order the first free new order with the same key.
    fn take<K: Ord>(&mut self, key: impl Fn(&Row<'a>) -> K) {
        self.take_some(|row| Some(key(row)));
    }

    /// The same as [Self::take]. An order without a key gets no partner.
    fn take_some<K: Ord>(&mut self, key: impl Fn(&Row<'a>) -> Option<K>) {
        let mut free = BTreeMap::<_, VecDeque<usize>>::new();
        for (new, row) in self.new.lone() {
            if let Some(key) = key(row) {
                free.entry(key).or_default().push_back(new);
            }
        }
        let old = self.old.lone();
        let found = old.filter_map(|(old, row)| {
            let news = free.get_mut(&key(row)?)?;
            Some((old, news.pop_front()?))
        });
        let found: Vec<_> = found.collect();
        for (old, new) in found {
            self.add(old, new);
        }
    }

    fn pair(&mut self) {
        self.take(|row| (row.needs.clone(), values(row.order)));
        // The same orders as before can serve other needs. Nothing changed for the plant.
        let sorted = |side: &Side<'a>| {
            let mut rows: Vec<_> = side.0.iter().map(|row| values(row.order)).collect();
            rows.sort_unstable();
            rows
        };
        if sorted(&self.old) == sorted(&self.new) {
            self.take(|row| values(row.order));
            return;
        }
        self.take(|row| row.needs.clone());
        self.take_most_common();
        self.take(|row| values(row.order));
        self.take_some(|row| row.is_open.then_some(row.order.quantity));
        self.undo_exchanges();
    }

    /// Pairs the orders with the most common needs first. For equal numbers, the first old
    /// order and then the first new order come first.
    fn take_most_common(&mut self) {
        let mut users = BTreeMap::<usize, Vec<usize>>::new();
        for (new, row) in self.new.lone() {
            for need in &row.needs {
                users.entry(*need).or_default().push(new);
            }
        }
        let mut ranking = Vec::new();
        for (old, row) in self.old.lone() {
            let mut counts = BTreeMap::<usize, usize>::new();
            for new in row
                .needs
                .iter()
                .filter_map(|need| users.get(need))
                .flatten()
            {
                *counts.entry(*new).or_default() += 1;
            }
            let rows = counts.into_iter();
            ranking.extend(rows.map(|(new, count)| (Reverse(count), old, new)));
        }
        ranking.sort_unstable();
        for (_, old, new) in ranking {
            if !self.old.0[old].has_partner && !self.new.0[new].has_partner {
                self.add(old, new);
            }
        }
    }

    // Follows the values from pair to pair. If the way comes back, the orders only exchange
    // their values. Then each order gets the partner with its own values.
    fn undo_exchanges(&mut self) {
        let old = |pair: &(usize, usize)| values(self.old.0[pair.0].order);
        let new = |pair: &(usize, usize)| values(self.new.0[pair.1].order);
        let changed = |pair: &(usize, usize)| old(pair) != new(pair);
        let pairs = &mut self.pairs;
        // The old order of a pair stays, so its place in this list stays too.
        let mut places = BTreeMap::<_, Vec<usize>>::new();
        for (index, pair) in pairs.iter().enumerate() {
            places.entry(old(pair)).or_default().push(index);
        }
        for start in 0..pairs.len() {
            let mut way = vec![start];
            let mut seen = BTreeSet::from([start]);
            while let Some(&last) = way.last().filter(|last| changed(&pairs[**last])) {
                let wanted = new(&pairs[last]);
                if wanted == old(&pairs[start]) {
                    let news: Vec<_> = way.iter().map(|index| pairs[*index].1).collect();
                    for (step, new) in news.into_iter().enumerate() {
                        pairs[way[(step + 1) % way.len()]].1 = new;
                    }
                    break;
                }
                let same = places.get(&wanted).map_or(&[][..], Vec::as_slice);
                let later = &same[same.partition_point(|index| *index < start)..];
                let mut free = later.iter().filter(|index| !seen.contains(index));
                let next = free.find(|index| changed(&pairs[**index]));
                let Some(&next) = next else { break };
                seen.insert(next);
                way.push(next);
            }
        }
    }

    fn finish(self, needs: usize) -> Group<'a> {
        let (olds, news): (Vec<_>, Vec<_>) = self.pairs.iter().copied().unzip();
        let (split, appeared) = self.new.owned(&olds, &self.old, needs);
        let (joined, vanished) = self.old.owned(&news, &self.new, needs);
        let pairs = olds
            .into_iter()
            .zip(news)
            .zip(split.into_iter().zip(joined));
        let pairs = pairs.map(|((old, new), (split, joined))| Pair {
            old: self.old.0[old].order,
            new: self.new.0[new].order,
            split,
            joined,
        });
        Group {
            pairs: pairs.collect(),
            vanished,
            appeared,
        }
    }
}
