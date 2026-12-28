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
    /// Consumer, units and MRP need time.
    pub needs: Vec<(NodeKey, Decimal, SchedTime)>,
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

#[derive(Default, Clone)]
pub(crate) struct Profile {
    // Cumulative free units at each change.
    balance: BTreeMap<SchedTime, Decimal>,
    lots: Vec<Receipt>,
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
    // A short final balance cannot improve by adding claims.
    pub fn can_cover(&self, qty: Decimal) -> bool {
        !self.lots.is_empty()
            || self
                .balance
                .last_key_value()
                .is_some_and(|(_, q)| *q >= qty)
    }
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
    ) -> Result<Result<SchedTime, Decimal>, SchedError> {
        if !self.lots.is_empty() {
            let mut missing = self.shortage(from, q)?;
            if missing.is_zero() {
                return Ok(Ok(from));
            }
            let mut times = Vec::new();
            times.extend(self.balance.range(from..).map(|(&t, _)| t));
            times.extend(self.lots.iter().map(|r| r.at).filter(|t| *t >= from));
            times.sort_unstable();
            times.dedup();
            for t in times.into_iter().filter(|t| *t > from) {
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

type SaleReceipts = Vec<(crate::material::Supply, Option<SchedTime>)>;

/// Free units left for sales and the first instant of each transfer.
#[derive(Debug, Default)]
pub struct Replay {
    /// Operations that supplied a dispatch.
    pub suppliers: BTreeMap<crate::TransferRef, Vec<crate::OpKey>>,
    /// Operations that took goods from an arrival.
    pub users: BTreeMap<crate::TransferRef, Vec<crate::OpKey>>,
    pub(crate) short: std::collections::BTreeSet<NodeKey>,
    pub(crate) contested: std::collections::BTreeSet<crate::TransferRef>,
    pub(crate) dispatch: BTreeMap<crate::TransferRef, SchedTime>,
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
    let mut check = BTreeMap::new();
    let mut shortages = std::collections::BTreeSet::new();
    for o in &r.operations {
        if o.status_reason == Some(crate::ExceptionType::MaterialUnavailable) {
            shortages.insert(NodeKey::Operation(o.op_key.clone()));
        }
    }
    // Earlier waiting transfers can claim stock without a placement.
    for p in &s.pools {
        let trips = p.needs.iter().filter_map(|(k, _, _)| match k {
            NodeKey::Transfer(id) => Some(id),
            _ => None,
        });
        if trips.clone().take(2).count() == 2 {
            replay.contested.extend(trips.cloned());
        }
    }
    for t in &r.transfers {
        let key = NodeKey::Transfer(t.transfer_ref.clone());
        if t.status_reason == Some(crate::ExceptionType::MaterialUnavailable) {
            shortages.insert(key);
        } else if (t.dispatch_at.is_some() && !replay.contested.contains(&t.transfer_ref))
            || t.status_reason == Some(crate::ExceptionType::NoFitInHorizon)
        {
            check.insert(key, Vec::new());
        }
    }
    for key in &shortages {
        check.insert(key.clone(), Vec::new());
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
        // At one instant, finish zero length work before starting longer work.
        let order = |k: &NodeKey| {
            let (start, end) = windows[k];
            (start != end, positions.get(k))
        };
        uses.sort_unstable_by_key(|(at, k, _)| (*at, order(k), *k));
        // Remove the candidate's own use from the final balance.
        let mut amounts = BTreeMap::new();
        for (key, q, _) in &p.needs {
            if let Some(first) = p.upfront.get(key) {
                check.entry(first.clone()).or_default();
                add(amounts.entry(first).or_default(), *q)?;
            }
        }
        for (key, q, _) in &p.needs {
            if check.contains_key(key) {
                add(amounts.entry(key).or_default(), *q)?;
            }
        }
        if !amounts.is_empty() {
            let base = Profile::new(p, s.config.horizon_end_at)?;
            let mut final_balance: Option<std::rc::Rc<Profile>> = None;
            for (key, q) in amounts {
                if shortages.contains(key)
                    && let Some(balance) = &final_balance
                {
                    check
                        .entry(key.clone())
                        .or_default()
                        .push((std::rc::Rc::clone(balance), q));
                    continue;
                }
                // Later picks cannot change the check at a start or dispatch.
                let known = |other: &NodeKey| {
                    shortages.contains(key)
                        || positions
                            .get(key)
                            .is_none_or(|i| positions.get(other) < Some(i))
                };
                let mut free = base.clone();
                for (lot, _, maker) in &lots {
                    if maker.is_some_and(known) && lot.at != SchedTime(i64::MAX) {
                        free.change(lot.at, lot.qty)?;
                    }
                }
                for &(at, user, units) in &uses {
                    if known(user) && user != key && p.upfront.get(user) != Some(key) {
                        free.take(at, units)?;
                    }
                }
                let free = std::rc::Rc::new(free);
                if shortages.contains(key) {
                    final_balance = Some(free.clone());
                }
                check.entry(key.clone()).or_default().push((free, q));
            }
        }
        for (at, key, mut qty) in uses {
            for (r, _, maker) in &mut lots {
                if r.qty.is_zero() || r.at > at || r.last.is_some_and(|last| at > last) {
                    continue;
                }
                // At a zero length step, take inputs before returning output.
                if let Some(source) = *maker
                    && windows.get(source).is_some_and(|w| w.0 == at)
                    && order(source) >= order(key)
                {
                    continue;
                }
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
            if qty > Decimal::ZERO {
                return Err(error::material_violation(format!(
                    "{} lacks {qty} at {}",
                    p.item, at.0
                )));
            }
        }
        // Each sale can use the balance left by all scheduled work.
        // A direct sale counts production at its finish.
        for (lot, _, maker) in &mut lots {
            if let Some(key @ NodeKey::Operation(_)) = *maker
                && let Some(w) = windows.get(key)
            {
                lot.at = w.1;
            }
        }
        lots.sort_by_key(|(r, k, _)| (r.last.is_none(), r.last, r.at, k.clone()));
        for &(line, release, at) in &p.reserved_sales {
            replay
                .sales
                .entry((line, release))
                .or_default()
                .push((Supply::External, Some(at)));
        }
        let mut sales = p.sales.clone();
        sales.sort_unstable();
        for (date, line, release, mut qty) in sales {
            let chosen = replay.sales.entry((line, release)).or_default();
            for (r, source, _) in &mut lots {
                if r.qty.is_zero() || r.last.is_some_and(|last| last < date) {
                    continue;
                }
                let take = qty.min(r.qty);
                qty -= take;
                r.qty -= take;
                chosen.push((
                    source.clone(),
                    (*source == Supply::External).then_some(r.at),
                ));
                if qty.is_zero() {
                    break;
                }
            }
            if !qty.is_zero() {
                chosen.push((p.ejected.clone().unwrap_or(Supply::External), None));
            }
        }
    }
    if check.values().any(|parts| !parts.is_empty()) {
        let view = crate::validate::validate(s)?;
        let horizon = s.config.horizon_end_at;
        let resources: BTreeMap<_, _> = r.bookings.iter().map(|b| (&b.op_key, &b.target)).collect();
        let mut busy = BTreeMap::<_, Vec<_>>::new();
        for o in &r.operations {
            if let Some(&(start_at, end_at)) = windows.get(&NodeKey::Operation(o.op_key.clone()))
                && let Some(crate::LoadTarget::Resource(id)) = resources.get(&o.op_key).copied()
            {
                busy.entry(id)
                    .or_default()
                    .push(crate::TimeInterval { start_at, end_at });
            }
        }
        for intervals in busy.values_mut() {
            intervals.sort_by_key(|w| w.start_at);
        }
        for (key, parts) in check {
            if parts.is_empty() {
                continue;
            }
            let Some(mut at) = crate::crp::earliest_without_material(&view, &key, horizon, |k| {
                windows.get(k).map(|w| w.1)
            }) else {
                continue;
            };
            let status = match &key {
                NodeKey::Operation(op) => view.operations[op].material_status,
                NodeKey::Transfer(id) => view.transfers[id].material_status,
            };
            if let crate::MaterialStatus::ReadyAt(t) = status {
                at = at.max(t);
            }
            loop {
                let from = at;
                let mut short = false;
                for (profile, q) in &parts {
                    match profile.first(at, *q)? {
                        Ok(t) => at = t,
                        Err(_) => {
                            short = true;
                            break;
                        }
                    }
                }
                if short {
                    if windows.contains_key(&key) {
                        return Err(error::material_violation("parts missing at start"));
                    }
                    replay.short.insert(key);
                    break;
                }
                if at != from {
                    continue;
                }
                if let NodeKey::Transfer(id) = &key {
                    replay.dispatch.insert(id.clone(), at);
                    if let Some(trip) =
                        crate::transfer::route(&view, view.transfers[id]).first_trip(at)
                        && trip.dispatch_at > at
                    {
                        at = trip.dispatch_at;
                        continue;
                    }
                } else if let Some(&(start, _)) = windows.get(&key) {
                    if at > start {
                        return Err(error::material_violation("parts arrived after order start"));
                    }
                    if start > at {
                        at = start;
                        continue;
                    }
                } else if let NodeKey::Operation(op) = &key {
                    let first = crate::crp::projections(&view, op)?
                        .into_iter()
                        .filter_map(|p| {
                            let w = p.place(crate::Direction::Forward, at)?;
                            crate::finite::avoid_collisions(
                                p,
                                w,
                                busy.get(p.resource_id).map_or(&[], Vec::as_slice),
                            )
                            .map(|w| w.start_at)
                        })
                        .min();
                    if let Some(t) = first
                        && t > at
                    {
                        at = t;
                        continue;
                    }
                }
                break;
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
    pub fn need(&self, p: &mut Pool, key: NodeKey, qty: Decimal, date: SchedTime) {
        if let Some(first) = self.upfront.get(&key) {
            p.upfront.insert(key.clone(), first.clone());
        }
        p.need(key, qty, date);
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
