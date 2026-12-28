use super::*;
type Commitment = (Node, Q, Option<Key>, Option<mrp_core::MrpDates>);
#[derive(Debug, Default)]
pub(super) struct History {
    released: Map<SupplyRef, Commitment>,
    totals: Map<Node, Vec<(Date, Q)>>,
    sales: Map<(Node, Date, bool), Q>,
    calc: Date,
    end: Option<Date>,
    pub observed: bool,
    pub finished: Map<Node, Vec<(Date, Q)>>,
}
#[derive(Default)]
struct Book {
    stock: Q,
    expiry: Map<Date, Q>,
    days: Map<Date, Day>,
    lots: Vec<Lot>,
}
#[derive(Default)]
struct Day {
    needs: [Q; 4],
    actual: Q,
    orders: Q,
    reserved: Q,
}
struct Catalog<'a> {
    input: &'a Input,
    policies: Map<(&'a Key, &'a Key), &'a Policy>,
    sources: Map<&'a Key, &'a Source>,
    routes: Map<(&'a Key, &'a Key), Vec<&'a Source>>,
    boms: Map<&'a Key, &'a mrp_core::BomRevisionDef>,
}
// The day of receipt is day zero for goods processing. The table of
// exceptions overrides the normal week, including exceptional openings.
fn arrival(input: &Input, o: &mrp_core::SupplyOccurrence) -> Option<Date> {
    let Some(mut d) = o.revised_eta_date.or(o.fixed_receipt_date) else {
        return o.available_date;
    };
    d = d.max(input.snapshot_date);
    if o.gr_processing_days > 0 {
        let site = input
            .sites
            .iter()
            .find(|x| x.site_location_id == o.node.site_location_id)?;
        let cal = input.calendars.iter().find(|x| x.id == site.calendar_id)?;
        let mut left = o.gr_processing_days;
        while left > 0 {
            d = d.succ_opt()?;
            if cal.workday_mask == 0 {
                d = *cal.exceptions.range(d..).find(|(_, open)| **open)?.0;
            }
            let normal = cal.workday_mask & (1 << d.weekday().num_days_from_monday()) != 0;
            if cal.exceptions.get(&d).copied().unwrap_or(normal) {
                left -= 1;
            }
        }
    }
    Some(o.available_date.map_or(d, |floor| floor.max(d)))
}
fn valid(s: &Source, d: Date) -> bool {
    s.active && s.effective_date.is_none_or(|x| x <= d) && s.expiration_date.is_none_or(|x| x >= d)
}
pub(super) fn component(q: Q, s: &Source, line: &mrp_core::BomComponentLine, allowance: bool) -> Q {
    let value = q
        .checked_mul(line.quantity_per_unit)
        .and_then(|v| v.checked_mul(line.comp_rate))
        .and_then(|v| v.checked_div(s.parent_stock_rate.unwrap_or(Q::ONE)))
        .and_then(|v| {
            v.checked_mul(if allowance {
                Q::ONE + line.scrap_allowance_rate
            } else {
                Q::ONE
            })
        });
    assert!(value.is_some(), "BOM quantity outside Decimal range");
    value.unwrap_or_default()
}
fn ceil(x: Q) -> Q {
    x.round_dp_with_strategy(6, RoundingStrategy::ToPositiveInfinity)
}
impl Catalog<'_> {
    fn policy(&self, n: &Node) -> Option<&Policy> {
        self.policies
            .get(&(&n.item_id, &n.site_location_id))
            .copied()
    }
    fn routes<'a>(&'a self, n: &'a Node) -> &'a [&'a Source] {
        self.routes
            .get(&(&n.item_id, &n.site_location_id))
            .map_or(&[], Vec::as_slice)
    }
    fn phantom(
        &self,
        books: &mut Map<Node, Book>,
        node: &Node,
        date: Date,
        units: Q,
        depth: usize,
    ) {
        if units > Q::ZERO
            && self.policy(node).is_some_and(|p| p.phantom)
            && let Some(source) = self
                .routes(node)
                .iter()
                .filter(|r| r.source_type == mrp_core::SourceType::Make && valid(r, date))
                .min_by_key(|r| r.priority)
        {
            self.parts(books, node, source, date, units, depth);
        }
    }
    fn parts(
        &self,
        books: &mut Map<Node, Book>,
        n: &Node,
        s: &Source,
        d: Date,
        q: Q,
        depth: usize,
    ) {
        assert!(depth <= self.boms.len(), "cycle in phantom BOM");
        if let Some(origin) = &s.src_site_location_id {
            let mut src = n.clone();
            src.site_location_id = origin.clone();
            books
                .entry(src.clone())
                .or_default()
                .days
                .entry(d)
                .or_default()
                .needs[3] += q;
            self.phantom(books, &src, d, q, depth + 1);
            return;
        }
        let Some(bom) = s.bom_revision_id.as_ref().and_then(|id| self.boms.get(id)) else {
            return;
        };
        for line in &bom.components {
            let mut child = n.clone();
            child.item_id = line.component_item_id.clone();
            let p = self.policy(&child);
            if !p.is_some_and(|p| p.pool_isolated) {
                child.demand_pool_id = self.input.common_pool_id.clone();
            }
            let raw = component(q, s, line, true);
            let units = if p.is_some_and(|p| p.whole_units) {
                raw.ceil()
            } else {
                let rounded = raw.round_dp_with_strategy(6, RoundingStrategy::MidpointAwayFromZero);
                if self.input.round_up_small_needs && rounded.is_zero() && raw > Q::ZERO {
                    Q::new(1, 6)
                } else {
                    rounded
                }
            };
            books
                .entry(child.clone())
                .or_default()
                .days
                .entry(d)
                .or_default()
                .needs[2] += units;
            self.phantom(books, &child, d, raw, depth + 1);
        }
    }
}
impl Audit {
    /// Rebuilds the demand and day tables from one input and its published quantities.
    pub fn plan<'a>(
        &mut self,
        s: &Input,
        lots: impl Iterator<Item = Lot>,
        requirements: impl Iterator<Item = (&'a Node, Date, Q)>,
    ) {
        self.date = s.snapshot_date;
        self.plan_date = s.snapshot_date;
        self.note("plans");
        self.rows.clear();
        self.part_sources = s
            .sources
            .iter()
            .enumerate()
            .map(|(i, r)| (r.id.clone(), i))
            .collect();
        self.part_boms = s
            .boms
            .iter()
            .enumerate()
            .map(|(i, b)| (b.id.clone(), i))
            .collect();
        self.whole = s
            .policies
            .iter()
            .filter(|p| p.whole_units)
            .map(|p| p.item_id.clone())
            .collect();
        let mut cat = Catalog {
            input: s,
            policies: s
                .policies
                .iter()
                .map(|p| ((&p.item_id, &p.site_location_id), p))
                .collect(),
            sources: s.sources.iter().map(|r| (&r.id, r)).collect(),
            routes: Map::new(),
            boms: s.boms.iter().map(|b| (&b.id, b)).collect(),
        };
        for r in &s.sources {
            cat.routes
                .entry((&r.item_id, &r.site_location_id))
                .or_default()
                .push(r);
        }
        let mut books = Map::<Node, Book>::new();
        for p in &s.policies {
            books
                .entry(Node {
                    item_id: p.item_id.clone(),
                    site_location_id: p.site_location_id.clone(),
                    demand_pool_id: s.common_pool_id.clone(),
                })
                .or_default();
        }
        for o in &s.opening_stock {
            let b = books.entry(o.node.clone()).or_default();
            b.stock += o.free_qty;
            for e in o.expiring.values() {
                if e.last_usable_date >= self.date {
                    *b.expiry.entry(e.last_usable_date).or_default() += e.free_qty;
                }
            }
        }
        let mut reserved_stock: Map<_, _> = s
            .opening_stock
            .iter()
            .flat_map(|o| o.hard_inventory.iter().map(|(id, q)| (id, *q)))
            .collect();
        let mut locked = Map::new();
        let mut held = Map::new();
        for a in &s.hard_allocations {
            let covered = match &a.supply {
                SupplyRef::HardInventory { inventory_id } => {
                    let q = reserved_stock.entry(inventory_id).or_default();
                    let used = a.open_qty.min(*q);
                    *q -= used;
                    used
                }
                SupplyRef::External { .. } => a.open_qty,
                _ => Q::ZERO,
            };
            *locked.entry(&a.demand).or_insert(Q::ZERO) += covered;
            *held.entry(&a.supply).or_insert(Q::ZERO) += a.open_qty;
        }
        let mut gross = Map::new();
        let mut forecasts = Map::<Node, Map<Date, Q>>::new();
        let mut sales = vec![];
        for r in &s.demands {
            match r.demand {
                Demand::Forecast(_) => {
                    *gross
                        .entry((r.node.clone(), r.need_date, true))
                        .or_insert(Q::ZERO) += r.quantity;
                    *forecasts
                        .entry(r.node.clone())
                        .or_default()
                        .entry(r.need_date)
                        .or_default() += r.quantity;
                    continue;
                }
                Demand::SalesOrderLine(_) | Demand::SalesOrderLineRelease(_) => sales.push(r),
                _ => (),
            }
            if r.need_date > s.calc_horizon_date {
                continue;
            }
            let day = books
                .entry(r.node.clone())
                .or_default()
                .days
                .entry(r.need_date)
                .or_default();
            let i = match r.demand {
                Demand::SalesOrderLine(_) | Demand::SalesOrderLineRelease(_) => 0,
                Demand::TransferOrderLine(_) => 3,
                _ => 2,
            };
            day.needs[i] += r.quantity;
            day.reserved += locked.get(&r.demand).copied().unwrap_or_default();
            cat.phantom(&mut books, &r.node, r.need_date, r.quantity, 0);
        }
        sales.sort_by_key(|r| (r.need_date, &r.durable_key, &r.demand));
        for r in sales {
            let mut q = r.quantity + r.fulfilled_qty;
            *gross
                .entry((r.node.clone(), r.need_date, false))
                .or_insert(Q::ZERO) += q;
            if let (Some(f), Some(p)) = (forecasts.get_mut(&r.node), cat.policy(&r.node)) {
                let d = r.need_date;
                for (_, v) in f
                    .range_mut(d - Duration::days(p.forecast_consume_back_days.into())..=d)
                    .rev()
                {
                    let used = q.min(*v);
                    *v -= used;
                    q -= used;
                    if q.is_zero() {
                        break;
                    }
                }
                if q > Q::ZERO && p.forecast_consume_fwd_days > 0 {
                    for (_, v) in f.range_mut(
                        d + Duration::days(1)
                            ..=d + Duration::days(p.forecast_consume_fwd_days.into()),
                    ) {
                        let used = q.min(*v);
                        *v -= used;
                        q -= used;
                        if q.is_zero() {
                            break;
                        }
                    }
                }
            }
        }
        for (n, f) in forecasts {
            for (d, q) in f {
                if d <= s.calc_horizon_date {
                    books
                        .entry(n.clone())
                        .or_default()
                        .days
                        .entry(d)
                        .or_default()
                        .needs[1] += q;
                    cat.phantom(&mut books, &n, d, q, 0);
                }
            }
        }
        let mut released = Map::new();
        let mut started = Set::new();
        let mut totals = Map::<Node, Vec<(Date, Q)>>::new();
        for o in &s.supplies {
            let id = SupplyRef::External {
                supply_type: o.supply_type,
                id: o.id.clone(),
            };
            let b = books.entry(o.node.clone()).or_default();
            if let Some(at) = arrival(s, o) {
                let d = s.open_order_tolerance_days.map_or(self.date, |t| {
                    (at - Duration::days(t.into())).max(self.date)
                });
                b.days.entry(d).or_default().orders +=
                    o.remaining_qty - held.get(&id).copied().unwrap_or_default();
            } else {
                self.note("uncertain receipts")
            }
            let q = o.remaining_qty + o.received_qty + o.withheld_qty;
            if o.started {
                started.insert(id.clone());
            }
            if !self.history.observed || self.history.end.is_none() {
                totals
                    .entry(o.node.clone())
                    .or_default()
                    .push((o.mrp_dates.map_or(self.date, |m| m.due), q));
            }
            released.insert(
                id,
                (o.node.clone(), q, o.item_source_id.clone(), o.mrp_dates),
            );
        }
        if self.history.observed && self.history.end.is_none() {
            self.history.finished = std::mem::take(&mut totals);
        }
        self.paper
            .locations
            .retain(|k, _| matches!(k, sim_core::ids::WorkRef::Job(_)));
        for lot in lots {
            self.paper
                .locations
                .insert(sim_core::ids::WorkRef::Planned(lot.id), lot.node.clone());
            if let Some(src) = cat.sources.get(&lot.item_source_id) {
                cat.parts(
                    &mut books,
                    &lot.node,
                    src,
                    lot.mrp_start_date.unwrap_or(lot.release_date),
                    lot.start_qty,
                    0,
                );
            }
            totals
                .entry(lot.node.clone())
                .or_default()
                .push((due(&lot), lot.quantity));
            books.entry(lot.node.clone()).or_default().lots.push(lot);
        }
        for (n, d, q) in requirements {
            books
                .entry(n.clone())
                .or_default()
                .days
                .entry(d)
                .or_default()
                .actual += q;
        }
        for (n, b) in books {
            let Some(p) = cat.policy(&n) else {
                self.note("not checked: no policy");
                continue;
            };
            if p.planning_method != PlanningMethod::Mrp {
                self.note("not checked: non MRP");
                continue;
            }
            if p.requires_engineering_def {
                self.note("not checked: engineering hold");
                continue;
            }
            if self.quiet {
                totals.entry(n.clone()).or_default();
            }
            self.note("item site pools");
            self.balance(&cat, p, n, b);
        }
        if self.quiet {
            let mut old = std::mem::take(&mut self.history);
            for (id, (n, q, src, dates)) in old.released {
                if let Some((node, qty, source, mrp)) = released.get(&id) {
                    if started.contains(&id) {
                        continue;
                    }
                    self.check("E3a", &n, self.date, q, *qty);
                    self.check(
                        "E3a",
                        &n,
                        self.date,
                        Q::ONE,
                        Q::from(u32::from(n == *node && src == *source && dates == *mrp)),
                    );
                } else if !old.observed {
                    old.finished
                        .entry(n)
                        .or_default()
                        .push((dates.map_or(self.date, |m| m.due), q));
                }
            }
            // All future comparisons include orders due through today. Fold
            // those into one entry per node before copying the live horizon.
            for (n, v) in &mut old.finished {
                let mut past = Q::ZERO;
                v.retain(|(d, q)| {
                    if *d <= self.date {
                        past += *q;
                        false
                    } else {
                        true
                    }
                });
                if !past.is_zero() {
                    v.push((self.date, past));
                }
                totals
                    .entry(n.clone())
                    .or_default()
                    .extend(v.iter().copied())
            }
            let changed = std::mem::take(&mut self.sales_changed);
            let grew = gross.iter().any(|(key, q)| {
                key.1 <= old.calc && *q > old.sales.get(key).copied().unwrap_or_default()
            });
            if old.end.is_some() && (changed || grew) {
                self.note("E2 skipped plans");
            } else if let Some(end) = old.end {
                let limit = end.min(s.display_horizon_date);
                let sum =
                    |v: &[(Date, Q)]| v.iter().filter(|x| x.0 <= limit).map(|x| x.1).sum::<Q>();
                for (n, v) in &totals {
                    let before = old.totals.get(n).map_or(Q::ZERO, |v| sum(v));
                    let now = sum(v);
                    self.check("E2", n, self.date, before, now.max(before));
                }
            }
            self.history = History {
                released,
                totals,
                sales: gross,
                calc: s.calc_horizon_date,
                end: Some(s.display_horizon_date),
                finished: old.finished,
                observed: old.observed,
            };
        }
    }
}
fn due(l: &Lot) -> Date {
    l.mrp_due_date.unwrap_or(l.receipt_date)
}
fn window(p: &Policy, s: &Input, d: Date) -> Date {
    let period = p.lot_sizing_rule == LotSizingRule::Poq;
    let width = i64::from(
        if period {
            p.period_order_days.unwrap_or(1)
        } else {
            p.combine_days
        }
        .max(1),
    );
    let offset = if !period && s.combine_start == CombineStart::Fixed {
        i64::from(d.num_days_from_ce() - 719167).rem_euclid(width)
    } else {
        0
    };
    if d < s.snapshot_date {
        d
    } else {
        d + Duration::days(width - 1 - offset)
    }
}
impl Audit {
    fn balance(&mut self, c: &Catalog, p: &Policy, n: Node, mut b: Book) {
        let s = c.input;
        let safety = if n.demand_pool_id == s.common_pool_id {
            p.safety_stock_qty
        } else {
            Q::ZERO
        };
        b.days.entry(self.date).or_default();
        for d in b.expiry.keys() {
            if let Some(next) = d.succ_opt() {
                b.days.entry(next).or_default();
            }
        }
        b.lots.sort_by_key(|l| (due(l), l.split_index, l.id));
        let mut planned = Map::new();
        for l in &b.lots {
            b.days.entry(due(l)).or_default();
            *planned.entry(due(l)).or_insert(Q::ZERO) += l.quantity;
        }
        // Stock with the earliest expiry covers unreserved needs before any lot.
        // Removing a planned receipt therefore cannot change the expired units.
        let mut q = b.stock + b.expiry.values().sum::<Q>();
        let mut rows = vec![];
        // Surplus without any lots. Overdue needs have a zero floor until today.
        let mut base = vec![];
        let mut total = Q::ZERO;
        for (&day, x) in b.days.range(..=s.calc_horizon_date) {
            let opening = q;
            let mut expired = Q::ZERO;
            while b
                .expiry
                .first_key_value()
                .is_some_and(|(last, _)| *last < day)
            {
                if let Some((_, units)) = b.expiry.pop_first() {
                    expired += units
                }
            }
            let mut take = x.needs.iter().sum::<Q>() - x.reserved;
            let lots = planned.get(&day).copied().unwrap_or_default();
            total += lots;
            q += x.orders + lots - take - expired;
            while take > Q::ZERO
                && let Some(mut e) = b.expiry.first_entry()
            {
                let used = take.min(*e.get());
                take -= used;
                *e.get_mut() -= used;
                if e.get().is_zero() {
                    e.remove();
                }
            }
            rows.push(Row {
                day,
                opening,
                open: x.orders,
                planned: lots,
                needs: x.needs,
                reserved: x.reserved,
                expired,
                closing: q,
                safety: if day < self.date { Q::ZERO } else { safety },
            });
            base.push((
                day,
                q - total - if day < self.date { Q::ZERO } else { safety },
            ));
        }
        self.rows.insert(n.clone(), rows);
        for (&day, x) in b.days.range((
            std::ops::Bound::Excluded(s.calc_horizon_date),
            std::ops::Bound::Unbounded,
        )) {
            if !x.actual.is_zero() {
                self.check("M0", &n, day, Q::ZERO, x.actual);
            }
        }
        for (i, &(day, _)) in base.iter().enumerate() {
            let x = &b.days[&day];
            self.check("M0", &n, day, x.needs.iter().sum(), x.actual);
            if p.phantom || day < self.date {
                continue;
            }
            let q = self.rows[&n][i].closing;
            if q < safety && !c.routes(&n).iter().any(|r| valid(r, day)) {
                self.note("M1 no route")
            } else if q < safety
                && day < self.date + Duration::days(p.planning_time_fence_days.into())
            {
                self.note("M1 fence")
            } else {
                self.check("M1", &n, day, safety, q.min(safety))
            }
        }
        if p.phantom {
            self.note("not checked M1-M3: phantom");
            return;
        }
        if let Some(l) = b.lots.last() {
            let min = self.rows[&n]
                .iter()
                .map(|r| r.closing - r.safety - if r.day >= due(l) { l.quantity } else { Q::ZERO })
                .min()
                .unwrap_or_default();
            self.check("M2", &n, due(l), Q::ONE, Q::from(u32::from(min < Q::ZERO)));
        }
        // The prefix of accepted lots is all the credit available to the next split.
        let mut credit = Q::ZERO;
        let mut pos = 0;
        for l in &b.lots {
            while pos < base.len() && base[pos].1 + credit >= Q::ZERO {
                pos += 1
            }
            let d = due(l);
            if l.receipt_date > d {
                self.note("late lots")
            }
            let first = base.get(pos).map(|v| v.0);
            self.check(
                "M3",
                &n,
                d,
                first.map_or(Q::ZERO, |x| x.num_days_from_ce().into()),
                l.mrp_due_date
                    .map_or(Q::ZERO, |x| x.num_days_from_ce().into()),
            );
            let mut limit = Q::ZERO;
            if let (Some(start), Some(src)) = (first, c.sources.get(&l.item_source_id)) {
                let end = window(p, s, start);
                let low = base[pos..]
                    .iter()
                    .take_while(|(day, _)| *day <= end && valid(src, *day))
                    .map(|x| x.1 + credit)
                    .min()
                    .unwrap_or(base[pos].1 + credit);
                let short = -low;
                let target = if p.lot_sizing_rule == LotSizingRule::MinMax {
                    short + p.max_stock_qty.unwrap_or(safety)
                        - if start < self.date { Q::ZERO } else { safety }
                } else {
                    short
                };
                let mut units = ceil(target * Q::ONE_HUNDRED / src.yield_pct);
                let mut why = "yield";
                if target > short {
                    why = "maximum stock"
                }
                if p.whole_units && units.fract() > Q::ZERO {
                    units = units.ceil();
                    why = "whole units"
                }
                if units < src.min_order_qty {
                    units = src.min_order_qty;
                    why = "minimum"
                }
                if let Some(m) = src.order_multiple {
                    let rounded = (units / m).ceil() * m;
                    if rounded > units {
                        why = "multiple"
                    }
                    units = rounded;
                }
                if let Some(cap) = src.max_order_qty {
                    units = units.min(cap)
                }
                if p.lot_sizing_rule == LotSizingRule::Foq {
                    units = p.fixed_order_qty.unwrap_or(units);
                    why = "fixed quantity"
                }
                let good = |q: Q| {
                    let v = q * src.yield_pct / Q::ONE_HUNDRED;
                    if p.whole_units { v.floor() } else { ceil(v) }
                };
                limit = good(units);
                self.check("M2", &n, d, good(l.start_qty), l.quantity);
                if l.quantity > short && l.quantity <= limit {
                    self.note(why)
                }
                if l.quantity > -base[pos].1 - credit && p.lot_sizing_rule == LotSizingRule::Poq {
                    self.note("period")
                }
            }
            self.check("M2", &n, d, limit, l.quantity.max(limit));
            credit += l.quantity;
        }
    }
}
