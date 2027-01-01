//! Available and capable to promise for sales in one planning snapshot.

use crate::{
    DemandOccurrence, DemandRef, EnabledSupply, ExtKey, OrderType, PlanError, PlannedOrder,
    PlannedOrderId, PlanningResult, PlanningSnapshot, PoolNodeKey, SupplyRef,
    capacity::rated_route,
    error, plan,
    propagate::{Projected, Timing},
    qty::{checked_add as add, checked_sub as sub},
    schedule::CalendarIndex,
    shared,
};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// Choices for the stock that can be promised.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Include planned receipts and their inputs in ATP.
    pub count_planned_orders: bool,
    /// Let the sale use safety stock.
    pub promise_safety_stock: bool,
}

/// Why no date could be offered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    /// No eligible date through the display horizon passed all checks.
    Horizon,
    /// A make lot needs a route with rates.
    Unrated {
        /// Item to make.
        item: ExtKey,
        /// Revision without a rated route.
        revision: ExtKey,
    },
}

/// Offer for one requested line.
#[derive(Debug)]
pub struct Offer {
    /// Accepted date or the reason for refusal.
    pub date: Result<NaiveDate, Reason>,
    /// Free units at request time, absent beyond the display horizon.
    pub atp: Option<Decimal>,
}

/// Offers in input order and the cost of finding them.
#[derive(Debug, Default)]
pub struct Answer {
    /// One offer per sale.
    pub lines: Vec<Offer>,
    /// Calls to MRP including base plans.
    pub calculations: usize,
    /// Firm sales after the calculation horizon.
    pub skipped_firm: usize,
}

type Days = BTreeMap<NaiveDate, Decimal>;

fn credit(days: &mut Days, date: NaiveDate, qty: Decimal) -> Result<(), PlanError> {
    let units = days.entry(date).or_default();
    *units = add(*units, qty)?;
    Ok(())
}

fn safety(
    s: &PlanningSnapshot,
    node: &PoolNodeKey,
    options: Options,
) -> Result<Decimal, PlanError> {
    let policy = s
        .policies
        .iter()
        .find(|p| p.item_id == node.item_id && p.site_location_id == node.site_location_id)
        .ok_or_else(|| error::invalid_snapshot("promise item", node))?;
    Ok(
        if options.promise_safety_stock || node.demand_pool_id != s.common_pool_id {
            Decimal::ZERO
        } else {
            policy.safety_stock_qty
        },
    )
}

enum MaterialNeed<'a> {
    Kit(&'a DemandRef),
    Part(&'a crate::Requirement),
}

// Expanded leaves keep the original demand reference and the order they supply.
// A snapshot parent link alone never makes another sale a kit component.
fn material_needs<'a>(
    s: &PlanningSnapshot,
    plan: &'a PlanningResult,
) -> impl Iterator<Item = MaterialNeed<'a>> {
    let expanded: BTreeSet<_> = s
        .policies
        .iter()
        .filter(|policy| policy.phantom && !policy.requires_engineering_def)
        .map(|policy| (&policy.item_id, &policy.site_location_id))
        .collect();
    plan.requirements.iter().map(move |row| {
        if expanded.contains(&(&row.node.item_id, &row.node.site_location_id)) {
            MaterialNeed::Kit(&row.demand)
        } else {
            MaterialNeed::Part(row)
        }
    })
}

fn parts<'a>(
    s: &PlanningSnapshot,
    plan: &'a PlanningResult,
) -> impl Iterator<Item = &'a crate::Requirement> {
    material_needs(s, plan).filter_map(|need| match need {
        MaterialNeed::Kit(_) => None,
        MaterialNeed::Part(row) => Some(row),
    })
}

#[derive(Default)]
struct Stock {
    receipts: Days,
    needs: Days,
    lots: Days,
}

impl Stock {
    fn read(
        s: &PlanningSnapshot,
        node: &PoolNodeKey,
        normal: &PlanningResult,
        planned: Option<&PlanningResult>,
    ) -> Result<Self, PlanError> {
        let today = s.snapshot_date;
        let mut stock = Self::default();
        let calendars = CalendarIndex::new(s)?;
        let mut dates = BTreeMap::new();
        for peg in &normal.peggings {
            if matches!(peg.supply, SupplyRef::External { .. }) {
                dates.insert(peg.supply.clone(), peg.effective_avail_date);
            }
        }
        // A surplus receipt may have no peg of its own. Project its settled inputs.
        for r in s.supplies.iter().filter(|r| r.node == *node) {
            let key = SupplyRef::External {
                supply_type: r.supply_type,
                id: r.id.clone(),
            };
            if let Some(id) = r.dependent_order()
                && !dates.contains_key(&key)
            {
                let inputs: Vec<_> = parts(s, normal)
                    .filter(|row| row.enables_supply.as_ref() == Some(&id))
                    .map(|row| {
                        (
                            row.need_date,
                            row.projected_coverage_date
                                .map_or(Projected::Unknown, Projected::On),
                        )
                    })
                    .collect();
                let ready = Timing::Existing(r)
                    .project(inputs.into_iter(), today, &calendars)?
                    .date();
                dates.insert(key, ready);
            }
        }
        if let Some(plan) = planned {
            for order in &plan.planned_orders {
                if order.node == *node
                    && let Some(date) = order.projected_available_date
                {
                    credit(&mut stock.receipts, date.max(today), order.quantity)?;
                }
            }
            for row in parts(s, plan) {
                if row.node == *node
                    && matches!(
                        row.demand,
                        DemandRef::PlannedWorkOrder(_) | DemandRef::PlannedTransferOrder(_)
                    )
                {
                    credit(&mut stock.needs, row.need_date.max(today), row.required_qty)?;
                }
            }
        }
        // Expand distant sales at the same source selection date as MRP.
        // Restore their real need dates after the kit has been expanded.
        let mut inputs = Cow::Borrowed(s);
        let mut need_dates = BTreeMap::new();
        for (index, row) in s.demands.iter().enumerate() {
            if sale(&row.demand) && row.need_date > s.calc_horizon_date {
                inputs.to_mut().demands[index].need_date = s.calc_horizon_date;
                need_dates.insert(&row.demand, row.need_date);
            }
        }
        // MRP restores scheduled dates after netting, including kit components.
        for row in parts(s, normal) {
            if row.enables_supply.is_some()
                && !matches!(row.enables_supply, Some(EnabledSupply::PlannedOrder(_)))
            {
                need_dates.insert(&row.demand, row.need_date);
            }
        }
        for pool in shared::pools(&inputs)?
            .into_iter()
            .filter(|p| p.node == *node)
        {
            for supply in pool.supplies {
                let ready = match supply.source {
                    SupplyRef::External { .. } => {
                        dates.get(&supply.source).copied().unwrap_or(supply.ready)
                    }
                    _ => Some(today),
                };
                if let Some(last) = supply.last {
                    if last < today {
                        continue;
                    }
                    credit(&mut stock.lots, last, supply.quantity)?;
                }
                if let Some(date) = ready {
                    credit(&mut stock.receipts, date.max(today), supply.quantity)?;
                }
            }
            for (row, qty) in pool.needs {
                if !matches!(row.demand, DemandRef::Forecast(_)) {
                    let date = need_dates
                        .get(&row.demand)
                        .copied()
                        .unwrap_or(row.need_date);
                    credit(&mut stock.needs, date.max(today), qty)?;
                }
            }
        }
        Ok(stock)
    }

    // Record the closing stock and the units that would expire unused that night.
    fn balances(
        &self,
        s: &PlanningSnapshot,
    ) -> Result<BTreeMap<NaiveDate, (Decimal, Decimal)>, PlanError> {
        let mut rows = BTreeMap::new();
        let mut balance = Decimal::ZERO;
        let mut used = Decimal::ZERO;
        let mut days: BTreeSet<_> = s
            .snapshot_date
            .iter_days()
            .take_while(|d| *d <= s.calc_horizon_date)
            .collect();
        days.extend(
            self.needs
                .keys()
                .chain(self.receipts.keys())
                .chain(self.lots.keys())
                .copied(),
        );
        for day in days {
            let need = self.needs.get(&day).copied().unwrap_or_default();
            let receipt = self.receipts.get(&day).copied().unwrap_or_default();
            balance = sub(add(balance, receipt)?, need)?;
            used = add(used, need)?;
            let lot = self.lots.get(&day).copied().unwrap_or_default();
            let taken = used.min(lot);
            used = sub(used, taken)?;
            let loss = sub(lot, taken)?;
            rows.insert(day, (balance, loss));
            balance = sub(balance, loss)?;
        }
        Ok(rows)
    }
}

/// Returns the units free each day for the given item, site and pool.
///
/// # Errors
/// Returns input, planning and arithmetic errors.
pub fn atp(
    s: &PlanningSnapshot,
    node: &PoolNodeKey,
    options: Options,
) -> Result<BTreeMap<NaiveDate, Decimal>, PlanError> {
    available(s, node, options, &plan(s)?)
}

fn available(
    s: &PlanningSnapshot,
    node: &PoolNodeKey,
    options: Options,
    normal: &PlanningResult,
) -> Result<Days, PlanError> {
    let floor = safety(s, node, options)?;
    let planned = if options.count_planned_orders {
        let mut copy = s.clone();
        // A sale can name the forecast as its parent.
        for row in &mut copy.demands {
            if matches!(row.demand, DemandRef::Forecast(_)) {
                row.quantity = Decimal::ZERO;
            }
        }
        Some(plan(&copy)?)
    } else {
        None
    };
    let stock = Stock::read(s, node, normal, planned.as_ref())?;
    let mut free = Days::new();
    let mut next = None;
    for (day, (balance, loss)) in stock.balances(s)?.into_iter().rev() {
        let mut units = sub(balance, floor)?.max(Decimal::ZERO);
        // Taking units that would expire tonight cannot hurt tomorrow.
        if let Some(limit) = next {
            units = units.min(add(limit, loss)?);
        }
        next = Some(units);
        if day <= s.display_horizon_date {
            free.insert(day, units);
        }
    }
    Ok(free)
}

fn sale(id: &DemandRef) -> bool {
    matches!(
        id,
        DemandRef::SalesOrderLine(_) | DemandRef::SalesOrderLineRelease(_)
    )
}

/// Tries eligible dates in order and keeps each accepted sale firm.
///
/// # Errors
/// Returns an error for missing capacity, invalid sales or a planning failure.
pub fn ctp(
    snapshot: &PlanningSnapshot,
    lines: &[DemandOccurrence],
    firm: &BTreeSet<DemandRef>,
    options: Options,
) -> Result<Answer, PlanError> {
    if snapshot.capacity.is_none() {
        return Err(error::invalid_snapshot("promise capacity", None::<()>));
    }
    let mut s = snapshot.clone();
    let mut answer = Answer::default();
    let mut protected = firm.clone();
    for row in &s.demands {
        if !sale(&row.demand) || !protected.contains(&row.demand) {
            continue;
        }
        let foreign = s.scope_subsidiary_id.as_ref().is_some_and(|scope| {
            s.sites.iter().any(|site| {
                site.site_location_id == row.node.site_location_id && &site.subsidiary_id != scope
            })
        });
        if row.quantity.is_zero() || foreign {
            protected.remove(&row.demand);
        } else if row.need_date > s.calc_horizon_date {
            protected.remove(&row.demand);
            answer.skipped_firm += 1;
        }
    }
    let calendars = CalendarIndex::new(snapshot)?;
    for line in lines {
        if !sale(&line.demand)
            || line.quantity <= Decimal::ZERO
            || s.demands.iter().any(|d| d.demand == line.demand)
        {
            return Err(error::invalid_snapshot("new sale", &line.demand));
        }
        let start = line.need_date.max(s.snapshot_date);
        let site = calendars.site(&line.node.site_location_id)?;
        let days: Vec<_> = start
            .iter_days()
            .take_while(|d| *d <= s.display_horizon_date)
            .filter(|&day| day == line.need_date || site.is_working_day(day))
            .collect();
        let base = plan(&s)?;
        let free = available(&s, &line.node, options, &base)?
            .get(&start)
            .copied();
        answer.calculations += usize::from(options.count_planned_orders);
        let before = Links::new(&s, &base);
        answer.calculations += 1;
        let mut limits = BTreeMap::new();
        for id in &protected {
            let row = s
                .demands
                .iter()
                .find(|r| &r.demand == id && sale(id))
                .ok_or_else(|| error::invalid_snapshot("firm sale", id))?;
            limits.insert(
                id,
                row.need_date
                    .max(before.coverage(id).unwrap_or(row.need_date)),
            );
        }
        let floor = safety(&s, &line.node, options)?;
        let minimum = if floor > Decimal::ZERO {
            Stock::read(&s, &line.node, &base, Some(&base))?
                .balances(&s)?
                .into_iter()
                .filter(|(day, _)| *day <= s.calc_horizon_date)
                .map(|(day, (qty, _))| (day, qty.min(floor)))
                .collect()
        } else {
            Days::new()
        };
        s.demands.push(line.clone());
        let index = s.demands.len() - 1;
        let mut reason = Reason::Horizon;
        let mut found = None;
        for day in days {
            s.demands[index].need_date = day;
            let result = plan(&s)?;
            answer.calculations += 1;
            match good(&s, &s.demands[index], &result, &before, &limits, &minimum)? {
                Ok(()) => {
                    found = Some(day);
                    break;
                }
                Err(why) => {
                    if why != Reason::Horizon {
                        reason = why;
                    }
                }
            }
        }
        if let Some(day) = found {
            s.demands[index].need_date = day;
            protected.insert(line.demand.clone());
        } else {
            s.demands.pop();
        }
        answer.lines.push(Offer {
            date: found.ok_or(reason),
            atp: free,
        });
    }
    Ok(answer)
}

// The same demand reference also identifies the leaves of an expanded kit.
struct Links<'a> {
    plan: &'a PlanningResult,
    orders: BTreeMap<&'a DemandRef, Vec<PlannedOrderId>>,
    late: BTreeSet<PlannedOrderId>,
    sales: BTreeMap<&'a DemandRef, Option<NaiveDate>>,
}

impl<'a> Links<'a> {
    fn new(s: &PlanningSnapshot, plan: &'a PlanningResult) -> Self {
        let mut orders = BTreeMap::<_, Vec<_>>::new();
        for peg in &plan.peggings {
            if let SupplyRef::Planned(id) = peg.supply {
                orders
                    .entry(&plan.requirements[peg.requirement_id.slot()].demand)
                    .or_default()
                    .push(id);
            }
        }
        let mut late = BTreeSet::new();
        let mut sales = BTreeMap::new();
        for need in material_needs(s, plan) {
            let row = match need {
                MaterialNeed::Kit(id) => {
                    // An empty kit is ready today. Never replace a part's unknown date.
                    if sale(id) {
                        sales.entry(id).or_insert(Some(s.snapshot_date));
                    }
                    continue;
                }
                MaterialNeed::Part(row) => row,
            };
            if sale(&row.demand) {
                // A single uncovered part leaves the whole sale uncovered.
                let date = row.projected_coverage_date;
                sales
                    .entry(&row.demand)
                    .and_modify(|last: &mut Option<NaiveDate>| {
                        *last = last.zip(date).map(|(a, b)| a.max(b));
                    })
                    .or_insert(date);
            }
            if let Some(EnabledSupply::PlannedOrder(id)) = row.enables_supply
                && row
                    .projected_coverage_date
                    .is_none_or(|date| date > plan.planned_orders[id.slot()].release_date)
            {
                late.insert(id);
            }
        }
        Self {
            plan,
            orders,
            late,
            sales,
        }
    }

    fn coverage(&self, id: &DemandRef) -> Option<NaiveDate> {
        self.sales.get(id).copied().flatten()
    }

    fn follow(&self, root: &DemandRef, seen: &mut BTreeSet<PlannedOrderId>) {
        let mut pending = vec![root.clone()];
        while let Some(demand) = pending.pop() {
            if let Some(ids) = self.orders.get(&demand) {
                for &id in ids {
                    if seen.insert(id) {
                        match self.plan.planned_orders[id.slot()].order_type {
                            OrderType::Work => pending.push(DemandRef::PlannedWorkOrder(id)),
                            OrderType::Transfer => {
                                pending.push(DemandRef::PlannedTransferOrder(id))
                            }
                            OrderType::Purchase => {}
                        }
                    }
                }
            }
        }
    }
}

fn same(a: &PlannedOrder, b: &PlannedOrder) -> bool {
    a.node.item_id == b.node.item_id
        && a.node.site_location_id == b.node.site_location_id
        && a.item_source_id == b.item_source_id
        && a.quantity == b.quantity
        && a.mrp_start_date == b.mrp_start_date
        && a.mrp_due_date == b.mrp_due_date
        && a.release_date == b.release_date
}

fn good(
    s: &PlanningSnapshot,
    line: &DemandOccurrence,
    result: &PlanningResult,
    before: &Links<'_>,
    limits: &BTreeMap<&DemandRef, NaiveDate>,
    minimum: &Days,
) -> Result<Result<(), Reason>, PlanError> {
    let links = Links::new(s, result);
    let mut seen = BTreeSet::new();
    links.follow(&line.demand, &mut seen);
    for id in &seen {
        let order = &result.planned_orders[id.slot()];
        if order.order_type == OrderType::Work
            && let Some(source) = s.sources.iter().find(|x| x.id == order.item_source_id)
            && rated_route(s, source).is_none()
            && let Some(revision) = &order.bom_revision_id
        {
            return Ok(Err(Reason::Unrated {
                item: order.node.item_id.clone(),
                revision: revision.clone(),
            }));
        }
    }
    let covered = |id: &DemandRef, limit: NaiveDate| links.coverage(id).is_some_and(|d| d <= limit);
    if !covered(&line.demand, line.need_date) {
        return Ok(Err(Reason::Horizon));
    }
    for (id, limit) in limits {
        if !covered(id, *limit) {
            return Ok(Err(Reason::Horizon));
        }
        let mut old = BTreeSet::new();
        before.follow(id, &mut old);
        if old.is_disjoint(&before.late) {
            links.follow(id, &mut seen);
        }
    }
    let mut matches: Vec<_> = before
        .late
        .iter()
        .map(|id| &before.plan.planned_orders[id.slot()])
        .collect();
    for id in seen.intersection(&links.late) {
        let order = &result.planned_orders[id.slot()];
        let Some(i) = matches.iter().position(|old| same(old, order)) else {
            return Ok(Err(Reason::Horizon));
        };
        matches.swap_remove(i);
    }
    if !minimum.is_empty() {
        let balances = Stock::read(s, &line.node, result, Some(result))?.balances(s)?;
        if minimum.iter().any(|(day, units)| balances[day].0 < *units) {
            return Ok(Err(Reason::Horizon));
        }
    }
    Ok(Ok(()))
}
