//! Shared material at one site in one demand pool.
use crate::{
    EdgeLag, NodeKey, SchedError, SchedTime, SchedulingResult, SchedulingSnapshot, apply_lag, error,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
    /// An ejected source can explain a shortage but provides no units.
    #[serde(default)]
    pub ejected: Option<crate::material::Supply>,
    /// Stock and dated receipts.
    pub receipts: Vec<Receipt>,
    /// Consumer, units and MRP need time.
    pub needs: Vec<(NodeKey, Decimal, SchedTime)>,
    /// Producer, units and goods processing.
    pub outputs: Vec<(NodeKey, Decimal, Option<EdgeLag>)>,
}
impl Pool {
    /// Starts an empty pool.
    pub fn new(item: &str) -> Self {
        Self {
            item: item.into(),
            sales: Vec::new(),
            ejected: None,
            item_id: crate::ExtKey(item.into()),
            receipts: vec![],
            needs: vec![],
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
    pub fn need(&mut self, key: NodeKey, qty: Decimal, at: SchedTime) {
        self.needs.push((key, qty, at));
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

#[derive(Default)]
pub(crate) struct Profile {
    // Cumulative free units at each change.
    balance: BTreeMap<SchedTime, Decimal>,
    lots: Vec<Receipt>,
    uses: BTreeMap<SchedTime, Decimal>,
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
        a.lots.sort_by_key(|r| r.last);
        Ok(a)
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
        add(self.uses.entry(t).or_default(), q)
    }
    // Replay expiring lots in order of use, with the earliest expiry first.
    fn shortage(&self, t: SchedTime, q: Decimal) -> Result<Decimal, SchedError> {
        let mut uses = self.uses.clone();
        add(uses.entry(t).or_default(), q)?;
        let mut lots = self.lots.clone();
        let mut used = Decimal::ZERO;
        let mut short = Decimal::ZERO;
        for (at, mut need) in uses {
            for lot in &mut lots {
                if lot.at <= at && Some(at) <= lot.last {
                    let take = need.min(lot.qty);
                    need -= take;
                    lot.qty -= take;
                }
            }
            add(&mut used, need)?;
            let stock = self
                .balance
                .range(..=at)
                .next_back()
                .map_or(Decimal::ZERO, |(_, v)| *v);
            short = short.max(used - stock);
        }
        Ok(short)
    }
    pub fn first(
        &self,
        from: SchedTime,
        q: Decimal,
    ) -> Result<Result<SchedTime, Decimal>, SchedError> {
        if !self.lots.is_empty() {
            let mut times = vec![from];
            times.extend(self.balance.range(from..).map(|(&t, _)| t));
            times.extend(self.lots.iter().map(|r| r.at).filter(|t| *t >= from));
            times.sort_unstable();
            let mut missing = q;
            for t in times {
                let short = self.shortage(t, q)?;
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

/// Free units left for sales and the first instant of each transfer.
#[derive(Debug, Default)]
pub struct Replay {
    /// Operations that supplied a dispatch.
    pub suppliers: BTreeMap<crate::TransferRef, Vec<crate::OpKey>>,
    /// Operations that took goods from an arrival.
    pub users: BTreeMap<crate::TransferRef, Vec<crate::OpKey>>,
    pub(crate) dispatch: BTreeMap<crate::TransferRef, SchedTime>,
    pub(crate) sales: BTreeMap<(usize, usize), crate::material::Supply>,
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
            .filter_map(|(k, q, _)| Some((windows.get(k)?.0, k, *q)))
            .collect();
        uses.sort_unstable();
        for (at, key, mut qty) in uses {
            // Placement can reserve earlier units for waiting work. A later
            // receipt can therefore set the dispatch even if replay uses stock.
            if let NodeKey::Transfer(id) = key
                && let Some(t) = lots.iter().map(|(r, _, _)| r.at).filter(|&t| t <= at).max()
            {
                let limit = replay.dispatch.entry(id.clone()).or_insert(SchedTime(0));
                *limit = (*limit).max(t);
            }
            for (r, _, maker) in &mut lots {
                if r.qty > Decimal::ZERO && r.at <= at && r.last.is_none_or(|last| at <= last) {
                    match (maker.as_deref(), key) {
                        (Some(NodeKey::Operation(op)), NodeKey::Transfer(id)) => replay
                            .suppliers
                            .entry(id.clone())
                            .or_default()
                            .push(op.clone()),
                        (Some(NodeKey::Transfer(id)), NodeKey::Operation(op)) => {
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
            }
            if qty > Decimal::ZERO {
                return Err(error::material_violation(format!(
                    "{} lacks {qty} at {}",
                    p.item, at.0
                )));
            }
        }
        // Each sale can use the balance left by all scheduled work.
        let mut sales = p.sales.clone();
        sales.sort_unstable();
        for (date, line, release, mut qty) in sales {
            let mut chosen = None;
            for (r, source, _) in &mut lots {
                if r.qty.is_zero() || r.last.is_some_and(|last| last < date) {
                    continue;
                }
                let take = qty.min(r.qty);
                qty -= take;
                r.qty -= take;
                if *source != Supply::External {
                    chosen = Some(source.clone());
                }
                if qty.is_zero() {
                    break;
                }
            }
            if !qty.is_zero() {
                chosen = Some(p.ejected.clone().unwrap_or(Supply::External));
            }
            if let Some(source) = chosen {
                replay.sales.insert((line, release), source);
            }
        }
    }
    Ok(replay)
}

/// Indexes the operation that consumes a part and the node that supplies it.
#[derive(Debug, Default)]
pub struct Nodes {
    first: BTreeMap<crate::OrderRef, NodeKey>,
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
                if context.scope == MaterialScope::Operation || context.started.contains(id) {
                    nodes.steps.insert(key.clone());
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
