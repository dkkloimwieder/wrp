//! Shared material at one site in one demand pool.
use crate::{
    EdgeLag, NodeKey, SchedError, SchedTime, SchedulingResult, SchedulingSnapshot, apply_lag, error,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

/// Which MRP assignments bind the scheduler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplyLinks {
    /// Only hard allocations.
    #[default]
    Shared,
    /// Every assignment.
    Fixed,
}
impl SupplyLinks {
    /// Text stored with a run.
    pub fn code(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Shared => "shared",
        }
    }

    /// Whether this assignment goes to material resolution.
    pub fn fixed(self, hard: bool) -> bool {
        hard || self == Self::Fixed
    }
}
/// Free units from outside the schedule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// Business number.
    pub name: String,
    /// Base units.
    pub qty: Decimal,
    /// First usable instant.
    pub at: SchedTime,
    /// Last usable instant.
    pub last: Option<SchedTime>,
}
/// One item, site and demand pool after hard allocations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pool {
    /// Item number for messages.
    pub item: String,
    /// Item identifier for the explanation.
    pub item_id: crate::ExtKey,
    /// Sale date, line and release positions in the explanation, and free units needed.
    #[serde(default)]
    pub sales: Vec<(SchedTime, usize, usize, Decimal)>,
    /// Reserved external receipts by sale line and release.
    #[serde(default)]
    pub reserved_sales: Vec<(usize, usize, SchedTime)>,
    /// An ejected source can explain a shortage but provides no units.
    #[serde(default)]
    pub ejected: Option<crate::material::Supply>,
    /// Stock and dated receipts.
    pub receipts: Vec<Receipt>,
    /// Consumer and units.
    pub needs: Vec<(NodeKey, Decimal)>,
    /// The first step checks these later needs before work starts.
    #[serde(default)]
    pub upfront: BTreeMap<NodeKey, NodeKey>,
    /// Producer, units and goods processing.
    pub outputs: Vec<(NodeKey, Decimal, Option<EdgeLag>)>,
}
impl Pool {
    /// Starts an empty pool.
    pub fn new(item: &str) -> Self {
        Self {
            item: item.into(),
            sales: Vec::new(),
            reserved_sales: Vec::new(),
            ejected: None,
            item_id: crate::ExtKey(item.into()),
            receipts: vec![],
            needs: vec![],
            upfront: Default::default(),
            outputs: vec![],
        }
    }
    /// Adds stock or a receipt.
    pub fn receipt(&mut self, name: &str, qty: Decimal, at: SchedTime, last: Option<SchedTime>) {
        self.receipts.push(Receipt {
            name: name.into(),
            qty,
            at,
            last,
        });
    }
    /// Adds the open units of a part or dispatch.
    pub fn need(&mut self, key: NodeKey, qty: Decimal) {
        self.needs.push((key, qty));
    }
    /// Adds the free output of a job or trip.
    pub fn output(&mut self, key: NodeKey, qty: Decimal, lag: Option<EdgeLag>) {
        self.outputs.push((key, qty, lag));
    }
}
pub(crate) fn usable(
    s: &SchedulingSnapshot,
    end: SchedTime,
    lag: Option<&EdgeLag>,
) -> Option<SchedTime> {
    let Some(lag) = lag else { return Some(end) };
    let days = match lag {
        EdgeLag::WorkingDays {
            site_day_table_id, ..
        } => s
            .site_day_tables
            .iter()
            .find(|t| &t.id == site_day_table_id)?
            .working_days
            .as_slice(),
        _ => &[],
    };
    apply_lag(end, lag, days, s.config.horizon_end_at)
}

fn add(x: &mut Decimal, q: Decimal) -> Result<(), SchedError> {
    *x = x
        .checked_add(q)
        .ok_or_else(|| error::invalid_snapshot("shared units overflow"))?;
    Ok(())
}

#[derive(Default, Clone)]
pub(crate) struct Profile {
    // Cumulative free units at each change.
    balance: BTreeMap<SchedTime, Decimal>,
    lots: Vec<Receipt>,
    processing: Vec<(SchedTime, SchedTime, Decimal)>,
    uses: BTreeMap<SchedTime, Decimal>,
    // For uses in time order we can continue from the last one.
    cursor: Option<Cursor>,
}

#[derive(Default, Clone)]
struct Cursor {
    next: usize,
    available: BinaryHeap<Reverse<(SchedTime, Decimal)>>,
    used: Decimal,
}
impl Cursor {
    fn consume(
        &mut self,
        lots: &[Receipt],
        at: SchedTime,
        mut need: Decimal,
    ) -> Result<Decimal, SchedError> {
        while let Some(lot) = lots.get(self.next).filter(|r| r.at <= at) {
            if let Some(last) = lot.last {
                self.available.push(Reverse((last, lot.qty)));
            }
            self.next += 1;
        }
        while need > Decimal::ZERO {
            let Some(Reverse((last, qty))) = self.available.pop() else {
                break;
            };
            if last < at {
                continue;
            }
            let take = need.min(qty);
            need -= take;
            if qty > take {
                self.available.push(Reverse((last, qty - take)));
            }
        }
        add(&mut self.used, need)?;
        Ok(self.used)
    }
}
impl Profile {
    pub fn expires_between(&self, from: SchedTime, to: SchedTime) -> bool {
        self.lots
            .iter()
            .any(|lot| lot.last.is_some_and(|t| from <= t && t < to))
    }
    pub fn new(p: &Pool, end: SchedTime) -> Result<Self, SchedError> {
        let mut a = Self::default();
        a.balance.insert(SchedTime(0), Decimal::ZERO);
        for r in &p.receipts {
            if r.at > end {
                continue;
            }
            if r.last.is_some() {
                a.lots.push(r.clone())
            } else {
                a.change(r.at.max(SchedTime(0)), r.qty)?;
            }
        }
        a.lots.sort_by_key(|r| (r.at, r.last));
        if !a.lots.is_empty() {
            a.cursor = Some(Cursor::default());
        }
        Ok(a)
    }
    pub fn produce(
        &mut self,
        key: &NodeKey,
        end: SchedTime,
        usable: Option<SchedTime>,
        q: Decimal,
    ) -> Result<(), SchedError> {
        let at = usable.unwrap_or(SchedTime(i64::MAX));
        if direct(key, end, at) {
            self.processing.push((end, at, q));
            self.processing.sort_by_key(|r| Reverse(r.1));
        }
        if usable.is_some() {
            self.change(at, q)?;
        }
        Ok(())
    }

    // Direct sales may take finished units still in processing. Deduct those
    // units from their future receipt so work cannot take them again.
    pub fn sell(&mut self, at: SchedTime, mut qty: Decimal) -> Result<(), SchedError> {
        let mut processing = std::mem::take(&mut self.processing);
        for (end, ready, q) in &mut processing {
            if *end <= at && at < *ready {
                let take = qty.min(*q);
                qty -= take;
                *q -= take;
                if ready.0 != i64::MAX {
                    self.change(*ready, -take)?;
                }
            }
        }
        self.processing = processing;
        self.take(at, qty)
    }

    pub fn change(&mut self, t: SchedTime, q: Decimal) -> Result<(), SchedError> {
        let prev = self
            .balance
            .range(..t)
            .next_back()
            .map_or(Decimal::ZERO, |(_, q)| *q);
        self.balance.entry(t).or_insert(prev);
        for v in self.balance.range_mut(t..).map(|(_, v)| v) {
            add(v, q)?;
        }
        Ok(())
    }
    pub fn take(&mut self, t: SchedTime, q: Decimal) -> Result<(), SchedError> {
        if self.lots.is_empty() {
            return self.change(t, -q);
        }
        if q < Decimal::ZERO
            || self
                .uses
                .last_key_value()
                .is_some_and(|(&last, _)| last > t)
        {
            self.cursor = None;
        } else if let Some(cursor) = &mut self.cursor
            && cursor.consume(&self.lots, t, q)? > Self::stock(&self.balance, t)
        {
            self.cursor = None;
        }
        add(self.uses.entry(t).or_default(), q)
    }
    fn stock(balance: &BTreeMap<SchedTime, Decimal>, at: SchedTime) -> Decimal {
        balance
            .range(..=at)
            .next_back()
            .map_or(Decimal::ZERO, |(_, v)| *v)
    }
    fn shortage(&self, t: SchedTime, q: Decimal) -> Result<Decimal, SchedError> {
        if let Some(cursor) = &self.cursor
            && self
                .uses
                .last_key_value()
                .is_none_or(|(&last, _)| t >= last)
        {
            let used = cursor.clone().consume(&self.lots, t, q)?;
            return Ok((used - Self::stock(&self.balance, t)).max(Decimal::ZERO));
        }
        let mut cursor = Cursor::default();
        let mut short = Decimal::ZERO;
        let uses = self
            .uses
            .range(..t)
            .chain(std::iter::once((&t, &q)))
            .chain(self.uses.range(t..));
        for (&at, &amount) in uses {
            let used = cursor.consume(&self.lots, at, amount)?;
            short = short.max(used - Self::stock(&self.balance, at));
        }
        Ok(short)
    }
    pub fn first(
        &self,
        from: SchedTime,
        q: Decimal,
        sale: bool,
    ) -> Result<Result<SchedTime, Decimal>, SchedError> {
        let direct = sale && !self.processing.is_empty();
        if direct || !self.lots.is_empty() {
            let shortage = |t| {
                if !direct {
                    return self.shortage(t, q);
                }
                let mut trial = self.clone();
                trial.sell(t, q)?;
                if trial.lots.is_empty() {
                    Ok(-trial
                        .balance
                        .range(t..)
                        .map(|(_, v)| *v)
                        .min()
                        .unwrap_or_default()
                        .min(Decimal::ZERO))
                } else {
                    trial.cursor = None;
                    trial.shortage(t, Decimal::ZERO)
                }
            };
            let mut missing = shortage(from)?;
            if missing.is_zero() {
                return Ok(Ok(from));
            }
            let mut times = Vec::new();
            times.extend(self.balance.range(from..).map(|(&t, _)| t));
            times.extend(self.lots.iter().map(|r| r.at).filter(|t| *t >= from));
            if direct {
                times.extend(self.processing.iter().map(|r| r.0));
            }
            times.sort_unstable();
            times.dedup();
            for t in times.into_iter().filter(|t| *t > from) {
                let short = shortage(t)?;
                if short.is_zero() {
                    return Ok(Ok(t));
                }
                missing = missing.min(short);
            }
            return Ok(Err(missing));
        }
        let mut next = None;
        for (&at, &free) in self.balance.iter().rev() {
            if free < q {
                return Ok(next.ok_or(q - free));
            }
            if at <= from {
                return Ok(Ok(from));
            }
            next = Some(at);
        }
        Ok(Ok(from))
    }
}

type SaleReceipts = Vec<(crate::material::Supply, Option<SchedTime>)>;

fn direct(key: &NodeKey, finish: SchedTime, at: SchedTime) -> bool {
    matches!(key, NodeKey::Operation(_)) && finish < at
}

/// Supply links from the scheduled takes of work and sales.
#[derive(Debug, Default)]
pub struct Replay {
    /// Operations that supplied a dispatch.
    pub suppliers: BTreeMap<crate::TransferRef, Vec<crate::OpKey>>,
    /// Operations that took goods from an arrival.
    pub users: BTreeMap<crate::TransferRef, Vec<crate::OpKey>>,
    pub(crate) consumers: std::collections::BTreeSet<NodeKey>,
    pub(crate) sales: BTreeMap<(usize, usize), SaleReceipts>,
}
/// Replays shared supplies in time order.
///
/// # Errors
/// Returns a material violation when a consumer lacks units.
pub fn replay(s: &SchedulingSnapshot, r: &SchedulingResult) -> Result<Replay, SchedError> {
    use crate::material::Supply;
    let mut replay = Replay::default();
    if s.pools.is_empty() {
        return Ok(replay);
    }
    let mut windows = BTreeMap::new();
    for o in &r.operations {
        if let Some(w) = o.scheduled_start_at.zip(o.scheduled_end_at) {
            windows.insert(NodeKey::Operation(o.op_key.clone()), w);
        }
    }
    for o in &r.transfers {
        if let Some(w) = o.dispatch_at.zip(o.arrival_at) {
            windows.insert(NodeKey::Transfer(o.transfer_ref.clone()), w);
        }
    }
    let positions: BTreeMap<_, _> = r
        .placement_order
        .iter()
        .enumerate()
        .map(|(i, k)| (k, i))
        .collect();
    let times: BTreeMap<_, _> = r.sale_times.iter().map(|&(l, j, t)| ((l, j), t)).collect();
    for p in &s.pools {
        let mut lots: Vec<_> = p
            .receipts
            .iter()
            .cloned()
            .map(|r| (r, Supply::External, None))
            .collect();
        for (key, q, lag) in &p.outputs {
            let source = match key {
                NodeKey::Operation(op) => Supply::Order(op.order_ref.clone()),
                NodeKey::Transfer(id) => Supply::Transfer(id.clone()),
            };
            let at = windows
                .get(key)
                .and_then(|w| usable(s, w.1, lag.as_ref()))
                .unwrap_or(SchedTime(i64::MAX));
            lots.push((
                Receipt {
                    name: String::new(),
                    qty: *q,
                    at,
                    last: None,
                },
                source,
                Some(key),
            ));
        }
        lots.sort_by_key(|(r, k, _)| (r.last.is_none(), r.last, r.at, k.clone()));
        let mut uses: Vec<_> = p
            .needs
            .iter()
            .filter_map(|(k, q)| Some((windows.get(k)?.0, Some(k), None, *q)))
            .collect();
        for &(line, release, at) in &p.reserved_sales {
            replay
                .sales
                .entry((line, release))
                .or_default()
                .push((Supply::External, Some(at)));
        }
        for &(date, line, release, qty) in &p.sales {
            let id = (line, release);
            if let Some(&at) = times.get(&id) {
                if at < date.max(SchedTime(0)) {
                    return Err(error::material_violation("early sale"));
                }
                uses.push((at, None, Some(id), qty));
            } else {
                replay
                    .sales
                    .entry(id)
                    .or_default()
                    .push((p.ejected.clone().unwrap_or(Supply::External), None));
            }
        }
        // At one instant, finish zero length work before starting longer work.
        let order = |k: &NodeKey| {
            let (start, end) = windows[k];
            (start != end, positions.get(k))
        };
        uses.sort_by_key(|(at, k, _, _)| (*at, k.is_none(), k.map(order), *k));
        replay
            .consumers
            .extend(p.needs.iter().map(|(k, _)| k.clone()));
        replay.consumers.extend(p.upfront.values().cloned());
        for (at, key, sale, mut qty) in uses {
            let finished = |maker: Option<&NodeKey>, ready| {
                maker.is_some_and(|k| {
                    windows
                        .get(k)
                        .is_some_and(|w| w.1 <= at && direct(k, w.1, ready) && at < ready)
                })
            };
            if sale.is_some() {
                lots.sort_by_key(|(r, k, m)| {
                    (
                        !finished(*m, r.at),
                        Reverse(if finished(*m, r.at) {
                            r.at
                        } else {
                            SchedTime(0)
                        }),
                        r.last.is_none(),
                        r.last,
                        r.at,
                        k.clone(),
                    )
                });
            }
            for (r, source, maker) in &mut lots {
                if r.qty.is_zero()
                    || (r.at > at && !(sale.is_some() && finished(*maker, r.at)))
                    || r.last.is_some_and(|last| at > last)
                {
                    continue;
                }
                // At a zero length step, take inputs before returning output.
                if let Some(source) = *maker
                    && windows.get(source).is_some_and(|w| w.0 == at)
                    && key.is_some_and(|k| order(source) >= order(k))
                {
                    continue;
                }
                if let Some(id) = sale {
                    replay
                        .sales
                        .entry(id)
                        .or_default()
                        .push((source.clone(), (*source == Supply::External).then_some(at)));
                }
                match (maker.as_deref(), key) {
                    (Some(NodeKey::Operation(op)), Some(NodeKey::Transfer(id))) => replay
                        .suppliers
                        .entry(id.clone())
                        .or_default()
                        .push(op.clone()),
                    (Some(NodeKey::Transfer(id)), Some(NodeKey::Operation(op))) => {
                        replay.users.entry(id.clone()).or_default().push(op.clone())
                    }
                    _ => {}
                }
                let take = qty.min(r.qty);
                qty -= take;
                r.qty -= take;
                if qty.is_zero() {
                    break;
                }
            }
            if qty > Decimal::ZERO {
                return Err(error::material_violation(format!(
                    "{} lacks {qty} at {}",
                    p.item, at.0
                )));
            }
        }
    }
    Ok(replay)
}

/// Indexes the operation that consumes a part and the node that supplies it.
#[derive(Debug, Default)]
pub struct Nodes {
    first: BTreeMap<crate::OrderRef, NodeKey>,
    upfront: BTreeMap<NodeKey, NodeKey>,
    steps: std::collections::BTreeSet<NodeKey>,
    makers: BTreeMap<crate::material::Supply, NodeKey>,
}
impl Nodes {
    /// Applies order scope only to jobs without progress.
    pub fn new(s: &SchedulingSnapshot, context: &crate::material::MaterialContext<'_>) -> Self {
        use crate::material::{MaterialScope, Supply};
        let mut nodes = Self::default();
        for o in &s.orders {
            let id = &o.order_ref;
            for op in &o.operations {
                let key = NodeKey::Operation(crate::OpKey {
                    order_ref: id.clone(),
                    op_id: op.op_id.clone(),
                });
                nodes.first.entry(id.clone()).or_insert_with(|| key.clone());
                nodes.steps.insert(key.clone());
                if context.scope == MaterialScope::Order
                    && !context.started.contains(id)
                    && key != nodes.first[id]
                {
                    nodes.upfront.insert(key.clone(), nodes.first[id].clone());
                }
                nodes.makers.insert(Supply::Order(id.clone()), key);
            }
        }
        for t in &s.transfers {
            nodes.makers.insert(
                Supply::Transfer(t.transfer_ref.clone()),
                NodeKey::Transfer(t.transfer_ref.clone()),
            );
        }
        nodes
    }
    /// Adds a need at its step and checks it at the start under order scope.
    pub fn need(&self, p: &mut Pool, key: NodeKey, qty: Decimal) {
        if let Some(first) = self.upfront.get(&key) {
            p.upfront.insert(key.clone(), first.clone());
        }
        p.need(key, qty);
    }
    /// Returns the step or dispatch which takes the units.
    pub fn consumer(&self, c: crate::material::Consumer) -> Option<NodeKey> {
        use crate::material::{Consumer, Supply};
        match c {
            Consumer::Transfer(t) => self.maker(&Supply::Transfer(t)),
            Consumer::Order(id, op) => {
                if let Some(op_id) = op {
                    let k = NodeKey::Operation(crate::OpKey {
                        order_ref: id.clone(),
                        op_id,
                    });
                    if self.steps.contains(&k) {
                        return Some(k);
                    }
                }
                self.first.get(&id).cloned()
            }
        }
    }
    /// Returns the final operation or trip of a scheduled supply.
    pub fn maker(&self, s: &crate::material::Supply) -> Option<NodeKey> {
        self.makers.get(s).cloned()
    }
}
