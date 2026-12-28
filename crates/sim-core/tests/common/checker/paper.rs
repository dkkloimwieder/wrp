use super::*;
use sched_core::{
    EdgeLag, ExtKey, LoadTarget, NodeKey, OpKey, SchedTime, SchedulingResult,
    SchedulingSnapshot as Snapshot, TransferRef,
};
use sim_core::ids::{JobId, WorkRef};
pub type Slot = (i64, i64, Option<ExtKey>);
#[derive(Default, Debug)]
pub(super) struct Paper {
    pub now: i64,
    pub ops: Map<(WorkRef, usize), Slot>,
    pub shipping: Map<TransferRef, Node>,
    pub trips: Map<TransferRef, (i64, i64)>,
    pub customers: Map<usize, Node>,
    pub sales: Map<usize, i64>,
    pub previous: Map<(JobId, usize), (i64, i64)>,
    pub started: Set<JobId>,
    pub pending: Map<(WorkRef, usize), Node>,
    pub aliases: Map<WorkRef, WorkRef>,
    pub locations: Map<WorkRef, Node>,
}
fn lag(s: &Snapshot, t: i64, l: Option<&EdgeLag>) -> Option<i64> {
    match l {
        None => Some(t),
        Some(EdgeLag::WallSeconds(v)) => t.checked_add(i64::try_from(*v).ok()?),
        Some(EdgeLag::WorkingDays {
            site_day_table_id,
            days,
        }) => {
            let table = &s
                .site_day_tables
                .iter()
                .find(|v| v.id == *site_day_table_id)?
                .working_days;
            let i = if *days == 0 {
                table.partition_point(|d| d.day_end_at.0 <= t)
            } else {
                table.partition_point(|d| d.day_start_at.0 <= t) + usize::try_from(*days).ok()? - 1
            };
            Some(t.max(table.get(i)?.cutoff_at.0))
        }
    }
}
impl Audit {
    pub(super) fn missing(&mut self) {
        if self.quiet {
            let missed: Vec<_> = self
                .paper
                .trips
                .iter()
                .filter(|(_, pair)| pair.0 < self.paper.now)
                .filter_map(|(id, pair)| Some((self.paper.shipping.get(id)?.clone(), pair.0)))
                .collect();
            for (node, t) in missed {
                self.check("E1", &node, self.date, t.into(), (-1).into());
            }
            for (id, t) in std::mem::take(&mut self.paper.sales) {
                if t < self.paper.now
                    && let Some(n) = self.paper.customers.get(&id).cloned()
                {
                    self.check("E1", &n, self.date, t.into(), (-1).into());
                }
            }
            for (k, n) in std::mem::take(&mut self.paper.pending) {
                if let Some((t, _, _)) = self.paper.ops.get(&k)
                    && *t < self.paper.now
                {
                    self.check("E1", &n, self.date, (*t).into(), (-1).into());
                }
            }
        }
    }
    pub(super) fn paper(&mut self, s: &Snapshot, r: &SchedulingResult) {
        self.note("schedules");
        self.missing();
        let now = self.paper.now;
        let mut times = Map::new();
        let mut stations = Map::new();
        let mut intervals = vec![];
        let mut nodes = Map::new();
        let mut previous = Map::new();
        for b in &r.bookings {
            if let LoadTarget::Resource(id) = &b.target {
                stations.insert(&b.op_key, id);
                intervals.push((id, b.start_at, b.end_at, &b.op_key))
            }
        }
        for o in &r.operations {
            if let (Some(a), Some(b)) = (o.scheduled_start_at, o.scheduled_end_at) {
                times.insert(NodeKey::Operation(o.op_key.clone()), (a.0, b.0));
            }
        }
        self.paper.ops.clear();
        let previous_trips = std::mem::take(&mut self.paper.trips);
        self.paper.shipping.clear();
        self.paper.sales.clear();
        for o in &s.orders {
            let Some(work) = WorkRef::from_order_ref(&o.order_ref) else {
                continue;
            };
            let n = self
                .paper
                .locations
                .get(&work)
                .cloned()
                .unwrap_or_else(|| Node {
                    item_id: Key(o.item_id.0.clone()),
                    site_location_id: Key(o.site_location_id.0.clone()),
                    demand_pool_id: Key(String::new()),
                });
            let mut end = 0;
            for (i, op) in o.operations.iter().enumerate() {
                let k = OpKey {
                    order_ref: o.order_ref.clone(),
                    op_id: op.op_id.clone(),
                };
                nodes.insert(k.clone(), n.clone());
                if let Some(&(a, b)) = times.get(&NodeKey::Operation(k.clone())) {
                    self.check("S1", &n, self.date, end.into(), end.min(a).into());
                    end = b;
                    let slot = (now + a, now + b, stations.get(&k).copied().cloned());
                    if self.quiet
                        && let WorkRef::Job(id) = work
                        && !self.paper.started.contains(&id)
                    {
                        if let Some(&(x, y)) = self.paper.previous.get(&(id, i)) {
                            self.check("E3b", &n, self.date, x.into(), slot.0.into());
                            self.check("E3b", &n, self.date, y.into(), slot.1.into());
                        }
                        previous.insert((id, i), (slot.0, slot.1));
                    }
                    self.paper.ops.insert((work, i), slot);
                    if self.quiet {
                        self.paper.pending.insert((work, i), n.clone());
                    }
                } else {
                    end = i64::MAX
                }
            }
        }
        self.paper.previous = previous;
        intervals.sort();
        let mut busy = Map::<_, i64>::new();
        for (id, a, b, k) in intervals {
            let end = busy.entry(id).or_default();
            if let Some(n) = nodes.get(k) {
                self.check("S1", n, self.date, (*end).into(), a.0.min(*end).into());
            }
            *end = (*end).max(b.0);
        }
        for t in &s.transfers {
            let node = Node {
                item_id: Key(t.item_id.0.clone()),
                site_location_id: Key(t.dst_site_location_id.0.clone()),
                demand_pool_id: self
                    .input
                    .as_ref()
                    .map_or_else(|| Key(String::new()), |s| s.common_pool_id.clone()),
            };
            self.paper.shipping.insert(t.transfer_ref.clone(), node);
        }
        for t in &r.transfers {
            if let (Some(a), Some(b)) = (t.dispatch_at, t.arrival_at) {
                if self.quiet
                    && matches!(t.transfer_ref, TransferRef::TransferOrderLine(_))
                    && let Some(&(x, y)) = previous_trips.get(&t.transfer_ref)
                    && let Some(n) = self.paper.shipping.get(&t.transfer_ref).cloned()
                {
                    self.check("E3b", &n, self.date, x.into(), (now + a.0).into());
                    self.check("E3b", &n, self.date, y.into(), (now + b.0).into());
                }
                times.insert(NodeKey::Transfer(t.transfer_ref.clone()), (a.0, b.0));
                self.paper
                    .trips
                    .insert(t.transfer_ref.clone(), (now + a.0, now + b.0));
            }
        }
        // A precedence edge can connect different jobs or a transfer and a job.
        for edge in &s.precedence_edges {
            let Some(&(start, _)) = times.get(&edge.successor) else {
                continue;
            };
            let node = match &edge.successor {
                NodeKey::Operation(k) => nodes.get(k),
                NodeKey::Transfer(k) => self.paper.shipping.get(k),
            };
            if let Some(n) = node.cloned() {
                let ready = times
                    .get(&edge.predecessor)
                    .and_then(|(_, end)| lag(s, *end, Some(&edge.lag)))
                    .unwrap_or(i64::MAX);
                self.check("S1", &n, self.date, ready.into(), start.min(ready).into());
            }
        }
        let sales: Map<_, _> = r
            .sale_times
            .iter()
            .map(|&(i, j, t)| ((i, j), t.0))
            .collect();
        let mut incomplete = Set::new();
        for pool in &s.pools {
            for (_, i, j, _) in &pool.sales {
                if !sales.contains_key(&(*i, *j)) {
                    incomplete.insert(*i);
                }
            }
            for (i, j, _) in &pool.reserved_sales {
                if !sales.contains_key(&(*i, *j)) {
                    incomplete.insert(*i);
                }
            }
        }
        for (&(i, _), &t) in &sales {
            if !incomplete.contains(&i) {
                let at = self.paper.sales.entry(i).or_insert(now + t);
                *at = (*at).max(now + t);
            }
        }
        let items: Map<_, _> = self
            .rows
            .keys()
            .map(|n| (n.item_id.0.clone(), n.clone()))
            .collect();
        for pool in &s.pools {
            let customer = pool
                .sales
                .iter()
                .find_map(|(_, id, _, _)| self.paper.customers.get(id));
            let supplier = pool.outputs.iter().find_map(|(key, _, _)| match key {
                NodeKey::Operation(k) => nodes.get(k),
                NodeKey::Transfer(k) => self.paper.shipping.get(k),
            });
            let n = customer
                .or(supplier)
                .or_else(|| items.get(&pool.item_id.0))
                .cloned()
                .unwrap_or_else(|| Node {
                    item_id: Key(pool.item_id.0.clone()),
                    site_location_id: Key(pool.item.clone()),
                    demand_pool_id: Key(pool.item.clone()),
                });
            let mut changes = vec![];
            for x in &pool.receipts {
                changes.push((x.at.0, false, x.last, x.qty))
            }
            for (k, q, l) in &pool.outputs {
                if let Some(&(_, b)) = times.get(k)
                    && let Some(t) = lag(s, b, l.as_ref())
                {
                    changes.push((t, false, None, *q))
                }
            }
            for (k, q) in &pool.needs {
                if let Some(&(a, _)) = times.get(k) {
                    changes.push((a, true, None, *q))
                }
            }
            for &(_, i, j, q) in &pool.sales {
                if let Some(&t) = sales.get(&(i, j)) {
                    changes.push((t, true, None, q))
                }
            }
            changes.sort();
            let mut stock = Map::<SchedTime, Q>::new();
            for (t, used, last, mut q) in changes {
                if !used {
                    *stock
                        .entry(last.unwrap_or(SchedTime(i64::MAX)))
                        .or_default() += q;
                    continue;
                }
                while q > Q::ZERO
                    && let Some(mut e) = stock.first_entry()
                {
                    if e.key().0 < t {
                        e.remove();
                        continue;
                    }
                    let take = q.min(*e.get());
                    q -= take;
                    *e.get_mut() -= take;
                    if e.get().is_zero() {
                        e.remove();
                    }
                }
                self.check("S1", &n, self.date, Q::ZERO, -q);
            }
        }
    }
}
