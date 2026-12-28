use super::*;
use mrp_core::PlannedOrderId;
use sched_core::{SchedTime, TransferRef, Trip, material::MaterialScope};
use sim_core::{
    SimError,
    engine::Observer,
    ids::{JobId, PurchaseId, SaleId, SupplyKey, TransferId, WorkRef},
    world::{Job, OperationRun, OperationStatus, ProcessingLot, Purchase, Transfer, World},
};
type ResultOf<T> = Result<T, SimError>;
/// Delegates each event and compares the resulting state with the event ledger.
#[derive(Debug)]
pub struct Floor<O> {
    pub inner: O,
    pub watch: Watch,
    stock: Map<Node, Q>,
    busy: Map<sched_core::ExtKey, (JobId, usize)>,
    taken: Set<(JobId, usize)>,
    ends: Map<(JobId, usize), i64>,
    arrivals: Map<TransferId, i64>,
    aliases: Map<TransferId, TransferRef>,
    pub random_parts: Option<sim_core::settings::Range>,
    pub made: Set<(Key, Key)>,
    scrap: Map<JobId, Q>,
    pub scope: MaterialScope,
}
fn balance(w: &World, n: &Node) -> Q {
    let x = w.stock().balance(n);
    x.usable() + x.processing()
}
impl<O> Floor<O> {
    /// Opens the ledger from the initial world.
    pub fn new(inner: O, watch: Watch, w: &World) -> Self {
        {
            let mut a = watch.0.borrow_mut();
            a.history.observed = true;
            for (&id, job) in w.jobs() {
                a.paper
                    .locations
                    .insert(WorkRef::Job(id), (*job.node).clone());
            }
            for (id, sale) in w.sales().iter().enumerate() {
                a.paper.customers.insert(id, sale.order.node.clone());
            }
        }
        Self {
            inner,
            watch,
            stock: w
                .stock()
                .iter()
                .map(|(n, _)| (n.clone(), balance(w, n)))
                .collect(),
            busy: Map::new(),
            taken: Set::new(),
            ends: Map::new(),
            arrivals: Map::new(),
            aliases: Map::new(),
            random_parts: None,
            made: Set::new(),
            scrap: Map::new(),
            scope: MaterialScope::Operation,
        }
    }
    /// Records the material scope and the items made here.
    pub fn factory(&mut self, f: &sim_core::input::FactoryData, scope: MaterialScope) {
        self.scope = scope;
        self.made = f
            .made_items
            .iter()
            .map(|k| (k.item_id.clone(), k.site_location_id.clone()))
            .collect();
    }
    // Orders that start and finish between two snapshots still count in E2.
    fn ordered(&self, n: &Node, q: Q, dates: Option<mrp_core::MrpDates>) {
        let mut a = self.watch.0.borrow_mut();
        if a.quiet {
            let d = dates.map_or(a.date, |m| m.due);
            a.history
                .finished
                .entry(n.clone())
                .or_default()
                .push((d, q));
        }
    }
    /// Posts one signed stock movement and reconciles the balance.
    pub fn flow(&mut self, w: &World, n: &Node, q: Q) {
        let expected = self.stock.entry(n.clone()).or_default();
        *expected += q;
        let mut a = self.watch.0.borrow_mut();
        let d = a.date;
        let actual = balance(w, n);
        a.check("F1", n, d, *expected, actual);
        a.check(
            "F1",
            n,
            d,
            Q::ZERO,
            w.stock().balance(n).usable().min(Q::ZERO),
        );
    }
    fn reconcile(&mut self, w: &World) {
        for n in self
            .stock
            .keys()
            .chain(w.stock().iter().map(|(n, _)| n))
            .collect::<Set<_>>()
        {
            let mut a = self.watch.0.borrow_mut();
            let d = a.date;
            a.check(
                "F1",
                n,
                d,
                self.stock.get(n).copied().unwrap_or_default(),
                balance(w, n),
            );
        }
    }
    /// Compares a shipment with the schedule in force.
    pub fn sale(&self, n: &Node, id: SaleId, t: SchedTime) {
        let expected = self.watch.0.borrow_mut().paper.sales.remove(&id.0);
        self.time(n, expected, t.0);
    }
    fn time(&self, n: &Node, t: Option<i64>, actual: i64) {
        let mut a = self.watch.0.borrow_mut();
        if a.quiet {
            let d = a.date;
            a.check("E1", n, d, t.unwrap_or(-1).into(), actual.into());
        }
    }
    /// Checks the station, route and times at the start of work.
    pub fn start(
        &mut self,
        n: &Node,
        id: JobId,
        i: usize,
        run: &OperationRun,
        previous: Option<i64>,
    ) {
        let mut a = self.watch.0.borrow_mut();
        let d = a.date;
        if let Some(station) = &run.station {
            let old = self.busy.insert(station.clone(), (id, i));
            a.check("F3", n, d, Q::ZERO, u32::from(old.is_some()).into());
        }
        if i > 0 {
            let end = previous.unwrap_or(i64::MAX);
            a.check("F4", n, d, end.into(), end.min(run.start_at.0).into());
        }
        a.paper.started.insert(id);
        if a.quiet {
            let job = WorkRef::Job(id);
            let key = if a.paper.ops.contains_key(&(job, i)) {
                job
            } else {
                a.paper.aliases.get(&job).copied().unwrap_or(job)
            };
            a.paper.pending.remove(&(key, i));
            let (x, y, station) = a
                .paper
                .ops
                .get(&(key, i))
                .cloned()
                .unwrap_or((-1, -1, None));
            a.check("E1", n, d, x.into(), run.start_at.0.into());
            a.check("E1", n, d, y.into(), run.end_at.0.into());
            a.check("E1", n, d, Q::ONE, u32::from(station == run.station).into());
            self.ends.insert((id, i), y);
        }
    }
}
impl<O: Observer> Observer for Floor<O> {
    fn advance(&mut self, t: SchedTime) -> ResultOf<()> {
        self.watch.0.borrow_mut().paper.now = t.0;
        self.inner.advance(t)
    }
    fn close(&mut self, w: &World) -> ResultOf<()> {
        self.reconcile(w);
        {
            let mut a = self.watch.0.borrow_mut();
            a.missing();
            let now = a.paper.now;
            let d = a.date;
            if a.quiet {
                for (&id, &at) in &self.arrivals {
                    if at <= now
                        && let Some(t) = w.transfers().get(&id)
                    {
                        a.check("E1", &t.node, d, at.into(), (-1).into());
                    }
                }
            }
        }

        self.inner.close(w)
    }
    fn check(&self, w: &World) -> ResultOf<()> {
        self.inner.check(w)
    }
    fn change_sales(&mut self, d: Date, w: &mut World) -> bool {
        let changed = self.inner.change_sales(d, w);
        if changed {
            let mut a = self.watch.0.borrow_mut();
            a.sales_changed = true;
            a.paper.customers = w
                .sales()
                .iter()
                .enumerate()
                .map(|(i, s)| (i, s.order.node.clone()))
                .collect();
        }
        changed
    }
    fn planned(&mut self, w: &World) {
        self.reconcile(w);
        self.inner.planned(w)
    }
    fn scheduled(&mut self, w: &World) {
        self.reconcile(w);
        self.inner.scheduled(w)
    }
    fn reduced(&mut self, k: SupplyKey) {
        self.inner.reduced(k)
    }
    fn place_purchase(
        &mut self,
        w: &mut World,
        l: PlannedOrderId,
        d: Date,
    ) -> ResultOf<PurchaseId> {
        let id = self.inner.place_purchase(w, l, d)?;
        let o = &w.purchases()[&id];
        self.ordered(&o.node, o.quantity, o.mrp_dates);
        Ok(id)
    }
    fn receive_purchase(
        &mut self,
        w: &mut World,
        id: PurchaseId,
        t: SchedTime,
    ) -> ResultOf<Purchase> {
        let p = self.inner.receive_purchase(w, id, t)?;
        self.flow(w, &p.node, p.quantity);
        Ok(p)
    }
    fn order_transfer(&mut self, w: &mut World, l: PlannedOrderId) -> ResultOf<TransferId> {
        let id = self.inner.order_transfer(w, l)?;
        let o = &w.ordered()[&id];
        self.ordered(&o.node, o.quantity, o.mrp_dates);
        self.aliases.insert(
            id,
            TransferRef::PlannedOrder(sched_core::ExtKey(format!("{:012}", l.0))),
        );
        Ok(id)
    }
    fn dispatch(&mut self, w: &mut World, id: TransferId, trip: Trip) -> ResultOf<()> {
        let o = &w.ordered()[&id];
        let mut n = (*o.node).clone();
        n.site_location_id = o.origin_site_location_id.clone();
        let q = o.quantity;
        let times = {
            let mut a = self.watch.0.borrow_mut();
            let trips = &mut a.paper.trips;
            let alias = self.aliases.remove(&id);
            trips
                .remove(&id.transfer_ref())
                .or_else(|| alias.and_then(|k| trips.remove(&k)))
        };
        self.time(&n, times.map(|x| x.0), trip.dispatch_at.0);
        if let Some((_, t)) = times {
            self.arrivals.insert(id, t);
        }
        self.inner.dispatch(w, id, trip)?;
        self.flow(w, &n, -q);
        Ok(())
    }
    fn receive_transfer(
        &mut self,
        w: &mut World,
        id: TransferId,
        t: SchedTime,
    ) -> ResultOf<Transfer> {
        let x = self.inner.receive_transfer(w, id, t)?;
        if let Some(at) = self.arrivals.remove(&id) {
            let now = self.watch.0.borrow().paper.now;
            self.time(&x.node, Some(at), now);
        }
        self.flow(w, &x.node, x.quantity);
        Ok(x)
    }
    fn release(&mut self, w: &mut World, k: SupplyKey) -> ResultOf<ProcessingLot> {
        let x = self.inner.release(w, k)?;
        self.flow(w, &x.node, Q::ZERO);
        Ok(x)
    }
    fn create_job(&mut self, w: &mut World, l: PlannedOrderId) -> ResultOf<JobId> {
        let id = self.inner.create_job(w, l)?;
        let j = &w.jobs()[&id];
        self.ordered(&j.node, j.quantity, j.mrp_dates);
        let mut a = self.watch.0.borrow_mut();
        a.paper
            .aliases
            .insert(WorkRef::Job(id), WorkRef::Planned(l));
        a.paper
            .locations
            .insert(WorkRef::Job(id), (*w.jobs()[&id].node).clone());
        Ok(id)
    }
    fn take_parts(
        &mut self,
        w: &mut World,
        id: JobId,
        i: usize,
        scope: MaterialScope,
    ) -> ResultOf<Vec<usize>> {
        let rows = self.inner.take_parts(w, id, i, scope)?;
        let job = &w.jobs()[&id];
        let mut changes = Map::new();
        for &j in &rows {
            let line = &job.lines[j];
            let mut a = self.watch.0.borrow_mut();
            let d = a.date;
            a.check(
                "F2",
                &line.node,
                d,
                Q::ONE,
                u32::from(self.taken.insert((id, j))).into(),
            );
            let range = self.random_parts.as_ref().filter(|_| {
                !self.made.contains(&(
                    line.node.item_id.clone(),
                    line.node.site_location_id.clone(),
                ))
            });
            let expected = if let Some(base) = a.part(job, line, self.random_parts.is_none()) {
                part_quantity(
                    base,
                    line.before,
                    a.whole.contains(&line.node.item_id),
                    range,
                    line.needed,
                )
            } else {
                a.note("F2 missing BOM path");
                -Q::ONE
            };
            a.check("F2", &line.node, d, expected, line.needed);
            *changes.entry(&line.node).or_insert(Q::ZERO) -= line.needed;
        }
        for (n, q) in changes {
            self.flow(w, n, q)
        }
        Ok(rows)
    }
    fn start_operation(
        &mut self,
        w: &mut World,
        id: JobId,
        i: usize,
        run: OperationRun,
    ) -> ResultOf<()> {
        let job = &w.jobs()[&id];
        let prev = i
            .checked_sub(1)
            .and_then(|j| match &job.operations[j].status {
                OperationStatus::Done(x) => Some(x.end_at.0),
                _ => None,
            });
        for (j, l) in job
            .lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.operation == i || (i == 0 && self.scope == MaterialScope::Order))
        {
            let mut a = self.watch.0.borrow_mut();
            let d = a.date;
            a.check(
                "F2",
                &l.node,
                d,
                l.needed,
                if l.taken && (self.taken.contains(&(id, j)) || l.before > Q::ZERO) {
                    l.needed
                } else {
                    Q::ZERO
                },
            );
        }
        self.start(&job.node, id, i, &run, prev);
        self.inner.start_operation(w, id, i, run)
    }
    fn end_operation(&mut self, w: &mut World, id: JobId, i: usize) -> ResultOf<()> {
        if let OperationStatus::Running(run) = &w.jobs()[&id].operations[i].status
            && let Some(station) = &run.station
        {
            self.busy.remove(station);
        }
        if let Some(end) = self.ends.remove(&(id, i)) {
            let now = self.watch.0.borrow().paper.now;
            self.time(&w.jobs()[&id].node, Some(end), now)
        }
        self.inner.end_operation(w, id, i)
    }
    fn scrapped(&mut self, w: &World, id: JobId, q: Q) -> ResultOf<()> {
        *self.scrap.entry(id).or_default() += q;
        self.inner.scrapped(w, id, q)
    }
    fn finish_job(&mut self, w: &mut World, id: JobId, q: Q, t: SchedTime) -> ResultOf<Job> {
        let j = self.inner.finish_job(w, id, q, t)?;
        let lost = self.scrap.remove(&id).unwrap_or_default();
        if lost > Q::ZERO {
            let mut a = self.watch.0.borrow_mut();
            let d = a.date;
            a.check("F1", &j.node, d, j.start_qty, q + lost);
        }
        for (i, line) in j.lines.iter().enumerate() {
            let took = self.taken.remove(&(id, i));
            if q > Q::ZERO && !took && !line.taken {
                let mut a = self.watch.0.borrow_mut();
                let d = a.date;
                a.check("F2", &line.node, d, line.needed, Q::ZERO);
            }
        }
        {
            let mut a = self.watch.0.borrow_mut();
            a.paper.aliases.remove(&WorkRef::Job(id));
            a.paper.locations.remove(&WorkRef::Job(id));
            a.paper.started.remove(&id);
        }
        self.flow(w, &j.node, q);
        Ok(j)
    }
    fn ship(&mut self, w: &mut World, id: SaleId, t: SchedTime) -> ResultOf<Q> {
        let o = &w.sales()[id.0].order;
        let n = o.node.clone();
        let q = o.quantity;
        self.sale(&n, id, t);
        let v = self.inner.ship(w, id, t)?;
        self.flow(w, &n, -q);
        Ok(v)
    }
    fn stop_station(
        &mut self,
        w: &mut World,
        s: &sched_core::ExtKey,
        t: SchedTime,
    ) -> ResultOf<()> {
        self.inner.stop_station(w, s, t)
    }
}
impl Audit {
    fn part(&self, job: &Job, line: &sim_core::world::JobLine, allowance: bool) -> Option<Q> {
        let s = self.input.as_ref()?;
        let mut source = &s.sources[*self.part_sources.get(&job.item_source_id)?];
        let mut q = line.units;
        for (i, path) in line.path.iter().enumerate() {
            let bom = &s.boms[*self.part_boms.get(source.bom_revision_id.as_ref()?)?];
            let part = bom.components.iter().find(|p| p.durable_key == **path)?;
            q = material::component(q, source, part, allowance);
            if i + 1 < line.path.len() {
                source = s.sources.iter().find(|x| {
                    x.item_id == part.component_item_id
                        && x.site_location_id == job.node.site_location_id
                })?;
            }
        }
        Some(q)
    }
}

// Clamp only the expected value. The comparison retains the original draw.
/// Returns the closest legal use to a draw, after rounding once per BOM line.
pub fn part_quantity(
    base: Q,
    before: Q,
    whole: bool,
    range: Option<&sim_core::settings::Range>,
    actual: Q,
) -> Q {
    let rounded = |pct: Q| {
        let q = base * (Q::ONE_HUNDRED + pct) / Q::ONE_HUNDRED;
        let units = if whole {
            q.ceil()
        } else {
            q.round_dp_with_strategy(6, RoundingStrategy::MidpointAwayFromZero)
        };
        (units - before).max(Q::ZERO)
    };
    match range {
        Some(r) => actual.clamp(rounded(r.low), rounded(r.high)),
        None => rounded(Q::ZERO),
    }
}
