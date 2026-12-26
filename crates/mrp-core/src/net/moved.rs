//! Open orders for needs that hours moved to an earlier day (section 4.3).
//!
//! The hours of other work move a planned lot to an earlier day after the netting, so its
//! parts never get a second order. An open order keeps this earlier day, and netting sees an
//! earlier need. The **plan day** of the need is the latest day without the hours of other
//! work.
//!
//! The rule: before such a need gets a new lot, it keeps an open order that comes by its plan
//! day. It takes an order that nobody else uses. If there is none and the item is only bought,
//! it takes one from a need that hours did not move and that a new lot still serves in time.
//! A new lot of another item can wait for parts that the netting does not know yet. So no need
//! gives such an order away.
//!
//! These units leave the netting before it starts, as a reservation does. So the netting has
//! only real dates, and all other needs, sources and groups follow the normal rules. Orders
//! with a history have their own plan days, see [super::early].

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{
    PlanState,
    places::{merge_pegs, soft_peg},
    soft::Routes,
    state::PoolState,
};
use crate::{
    ItemPlanningPolicy, PeggingType, PlanError, PlanningMethod, ReqId, SupplyRef, SupplyType, qty,
};

/// Units of an open order for a need that they reach after its real day.
#[derive(Debug)]
pub(super) struct Kept {
    need: ReqId,
    order: SupplyRef,
    quantity: Decimal,
}

/// Free units of the stock or of one receipt. The stock has the first possible day.
struct Supply {
    day: NaiveDate,
    last_day: NaiveDate,
    key: SupplyRef,
    units: Decimal,
}

/// Units that a need uses from this day on in the plan without the rule.
struct Used {
    day: NaiveDate,
    units: Decimal,
    /// Real day of a need that has its units in time and that hours did not move.
    ///
    /// Only such a need can change to a new lot. A new lot for a need that hours moved would
    /// again be a second order.
    can_change: Option<NaiveDate>,
}

/// Units that a need misses on its real day.
struct Missing {
    need: ReqId,
    day: NaiveDate,
    /// Only if hours moved the need.
    plan_day: Option<NaiveDate>,
    /// Last receipt that comes before a new lot.
    limit: NaiveDate,
    units: Decimal,
}

/// Records the latest release of each open order that still meets its first need.
///
/// The safety stock is the first need of a pool. So an order is needed at the latest when the
/// units before it no longer cover the safety stock, also if only a later sale uses the order.
/// A reorder has no need date. MRP starts it at once and hours only make it later.
pub(super) fn plan_releases(
    plan: &mut PlanState<'_>,
    pool: &PoolState<'_>,
    routes: &Routes<'_>,
    policy: &ItemPlanningPolicy,
    safety_stock_qty: Decimal,
) -> Result<(), PlanError> {
    let open = |key: &SupplyRef| {
        let balance = &pool.supplies[key];
        let receipt = balance.receipt.filter(|_| balance.place.is_none())?;
        Some((receipt, receipt.dependent_order()?))
    };
    let unknown = policy.planning_method == PlanningMethod::Rop;
    if !plan.with_capacity || unknown || !pool.supplies.keys().any(|key| open(key).is_some()) {
        return Ok(());
    }
    let before = plan.completed.len();
    let plan_day = |id: ReqId| {
        let real = plan.result.requirements[id.slot() - before].need_date;
        pool.plan_days.get(&id).copied().unwrap_or(real)
    };
    let mut first = BTreeMap::<&SupplyRef, NaiveDate>::new();
    let mut needs = BTreeMap::<NaiveDate, Decimal>::new();
    let mut units = BTreeMap::<&SupplyRef, Decimal>::new();
    for peg in &plan.result.peggings {
        let need = plan_day(peg.requirement_id);
        let day = first.entry(&peg.supply).or_insert(need);
        *day = need.min(*day);
        if peg.pegging_type == PeggingType::Soft {
            for total in [
                needs.entry(need).or_default(),
                units.entry(&peg.supply).or_default(),
            ] {
                *total = qty::checked_add(*total, peg.pegged_qty)?;
            }
        }
    }
    if safety_stock_qty > Decimal::ZERO {
        let real = pool
            .supplies
            .iter()
            .filter(|(key, balance)| !balance.uncertain && !matches!(key, SupplyRef::Planned(_)));
        let mut real: Vec<_> = real
            .map(|(key, balance)| (balance.netting_date, balance.durable_key, key))
            .collect();
        real.sort_unstable();
        // Stock that nobody uses before it expires leaves on the next day.
        for (_, _, key) in &real {
            let balance = &pool.supplies[*key];
            if let Some(next) = balance.last_usable_date.and_then(|last| last.succ_opt()) {
                let units = needs.entry(next).or_default();
                *units = qty::checked_add(*units, balance.remaining_qty)?;
            }
        }
        let mut needs = needs.into_iter().peekable();
        // Units that the supplies before an order leave above the safety stock.
        let mut left = qty::checked_sub(Decimal::ZERO, safety_stock_qty)?;
        for (_, _, key) in real {
            while let Some((_, quantity)) = needs.next_if(|(_, quantity)| *quantity <= left) {
                left = qty::checked_sub(left, quantity)?;
            }
            let need = if left < Decimal::ZERO {
                Some(plan.snapshot_date)
            } else {
                needs.peek().map(|(day, _)| *day)
            };
            if let Some(need) = need {
                let day = first.entry(key).or_insert(need);
                *day = need.min(*day);
            }
            let pegged = units.get(key).copied().unwrap_or_default();
            left = qty::checked_add(left, pool.supplies[key].remaining_qty)?;
            left = qty::checked_add(left, pegged)?;
        }
    }
    for (key, need) in first {
        if let Some((receipt, order)) = open(key)
            && let Some(release) = routes.plan_release(receipt, need)
        {
            plan.plan_releases.insert(order, release);
        }
    }
    Ok(())
}

/// Takes the units of open orders for needs that hours moved out of the netting.
pub(super) fn keep_orders(
    plan: &PlanState<'_>,
    pool: &mut PoolState<'_>,
    routes: &Routes<'_>,
    safety_stock_qty: Decimal,
) -> Result<Vec<Kept>, PlanError> {
    if plan.plan_releases.is_empty() || !routes.plans_by_need() {
        return Ok(Vec::new());
    }
    for row in &plan.result.requirements {
        let order = row.enables_supply.as_ref();
        if let Some(&day) = order.and_then(|order| plan.plan_releases.get(order))
            && day > row.need_date.max(plan.snapshot_date)
        {
            pool.plan_days.insert(row.id, day);
        }
    }
    if pool.plan_days.is_empty() {
        return Ok(Vec::new());
    }
    let mut kept = Vec::new();
    // A new lot for the smaller rest of a need can come sooner. The netting then refuses a
    // late receipt that it took before. Another need can also miss its units now. So look
    // again until no need keeps an order.
    loop {
        let supplies = free_supplies(plan, pool, safety_stock_qty)?;
        let mut plain = Plain::new(plan, pool, routes, &supplies)?;
        let mut found = plain.keep(&supplies)?;
        if found.is_empty() && !plain.missing.is_empty() && routes.all_bought() {
            plain.used.retain(|row| {
                let need = row.can_change;
                let new_lot = need.and_then(|need| routes.first_new_lot(need, row.units));
                new_lot.is_none_or(|day| day > row.day)
            });
            found = plain.keep(&supplies)?;
        }
        if found.is_empty() {
            return Ok(kept);
        }
        for row in &found {
            let open = pool.open_qty.entry(row.need).or_default();
            *open = qty::checked_sub(*open, row.quantity)?;
            if let Some(balance) = pool.supplies.get_mut(&row.order) {
                balance.remaining_qty = qty::checked_sub(balance.remaining_qty, row.quantity)?;
            }
        }
        let supplies = &pool.supplies;
        pool.queue
            .retain(|key| !supplies[key].remaining_qty.is_zero());
        kept.append(&mut found);
    }
}

// All units in their order, but the safety stock stays in stock. Without enough units, MRP
// plans the refill of today. Stock that expires in this plan needs a refill in any case, so
// the needs use it first.
fn free_supplies(
    plan: &PlanState<'_>,
    pool: &PoolState<'_>,
    safety_stock_qty: Decimal,
) -> Result<Vec<Supply>, PlanError> {
    let rows = pool.queue.iter().map(|key| {
        let balance = &pool.supplies[key];
        Supply {
            day: balance.netting_date.unwrap_or(NaiveDate::MIN),
            last_day: balance.last_usable_date.unwrap_or(NaiveDate::MAX),
            key: key.clone(),
            units: balance.remaining_qty,
        }
    });
    let mut supplies: Vec<_> = rows.collect();
    let mut open = safety_stock_qty;
    let count = supplies.partition_point(|supply| supply.day <= plan.snapshot_date);
    let stock = supplies[..count].iter_mut().rev();
    for supply in stock.filter(|supply| supply.last_day >= plan.calc_horizon_date) {
        let take = open.min(supply.units);
        open = qty::checked_sub(open, take)?;
        supply.units = qty::checked_sub(supply.units, take)?;
    }
    Ok(supplies)
}

/// The needs with their supplies by date, if no need kept an order.
#[derive(Default)]
struct Plain {
    used: Vec<Used>,
    missing: Vec<Missing>,
    /// Needs that still wait for a receipt.
    waiting: VecDeque<Missing>,
    /// Free units by their last day.
    stock: VecDeque<(NaiveDate, Decimal)>,
}

impl Plain {
    // Gives the supplies to the needs by their real days. A need without units takes a later
    // receipt only if this comes before a new lot, as in the netting.
    fn new(
        plan: &PlanState<'_>,
        pool: &PoolState<'_>,
        routes: &Routes<'_>,
        supplies: &[Supply],
    ) -> Result<Self, PlanError> {
        let mut plain = Self::default();
        let today = plan.snapshot_date;
        // On one day, the needs that can wait come last.
        let mut needs: Vec<_> = plan.result.requirements.iter().collect();
        needs.sort_by_key(|row| {
            let plan_day = pool.plan_days.get(&row.id).copied();
            (row.need_date.max(today), plan_day)
        });
        let mut later = supplies.iter().peekable();
        for row in needs {
            let units = pool.open_qty[&row.id];
            if units.is_zero() {
                continue;
            }
            let day = row.need_date.max(today);
            while let Some(supply) = later.next_if(|supply| supply.day <= day) {
                plain.receive(supply)?;
            }
            let plan_day = pool.plan_days.get(&row.id).copied();
            let can_change = plan_day.is_none().then_some(row.need_date);
            let open = plain.take(day, units, can_change)?;
            if !open.is_zero() {
                let limit = later.peek().and(routes.first_new_lot(row.need_date, open));
                plain.waiting.push_back(Missing {
                    need: row.id,
                    day,
                    plan_day,
                    limit: limit.unwrap_or(day),
                    units: open,
                });
            }
        }
        for supply in later {
            plain.receive(supply)?;
        }
        plain.missing.extend(plain.waiting.drain(..));
        // An empty plan day is before each day.
        plain
            .missing
            .retain(|row| row.plan_day > Some(row.day) && !row.units.is_zero());
        plain.missing.sort_by_key(|row| row.day);
        Ok(plain)
    }

    fn receive(&mut self, supply: &Supply) -> Result<(), PlanError> {
        let mut units = supply.units;
        while !units.is_zero()
            && let Some(row) = self.waiting.front_mut()
        {
            if row.limit >= supply.day {
                let take = units.min(row.units);
                units = qty::checked_sub(units, take)?;
                row.units = qty::checked_sub(row.units, take)?;
                self.used.push(Used {
                    day: supply.day,
                    units: take,
                    can_change: None,
                });
            }
            if !units.is_zero() {
                self.missing.extend(self.waiting.pop_front());
            }
        }
        // Only stock expires, so all receipts share one row.
        match self.stock.back_mut() {
            Some((last_day, sum)) if *last_day == supply.last_day => {
                *sum = qty::checked_add(*sum, units)?;
            }
            _ => self.stock.push_back((supply.last_day, units)),
        }
        Ok(())
    }

    /// Takes the units that are there on this day, and returns the open rest.
    fn take(
        &mut self,
        day: NaiveDate,
        units: Decimal,
        can_change: Option<NaiveDate>,
    ) -> Result<Decimal, PlanError> {
        while self.stock.pop_front_if(|(last, _)| *last < day).is_some() {}
        let mut open = units;
        while !open.is_zero()
            && let Some((_, quantity)) = self.stock.front_mut()
        {
            let take = open.min(*quantity);
            open = qty::checked_sub(open, take)?;
            *quantity = qty::checked_sub(*quantity, take)?;
            if quantity.is_zero() {
                self.stock.pop_front();
            }
        }
        self.used.push(Used {
            day,
            units: qty::checked_sub(units, open)?,
            can_change,
        });
        Ok(open)
    }

    // Gives the free units to the needs that miss some. A unit goes to the first plan day, so
    // most needs get an order. Of equal plan days, the job with the first hours gets it.
    fn keep(&self, supplies: &[Supply]) -> Result<Vec<Kept>, PlanError> {
        let mut missing: Vec<_> = self.missing.iter().map(|row| (row, row.units)).collect();
        let mut next = 0;
        let mut open = BTreeSet::new();
        let mut kept = Vec::new();
        for (supply, mut units) in supplies.iter().zip(free_units(supplies, &self.used)?) {
            while let Some((row, _)) = missing.get(next).filter(|(row, _)| row.day < supply.day) {
                open.insert((row.plan_day, row.day, next));
                next += 1;
            }
            while !units.is_zero()
                && let Some(&(plan_day, day, slot)) = open.first()
            {
                let (row, rest) = &mut missing[slot];
                if plan_day >= Some(supply.day) {
                    let quantity = units.min(*rest);
                    units = qty::checked_sub(units, quantity)?;
                    *rest = qty::checked_sub(*rest, quantity)?;
                    kept.push(Kept {
                        need: row.need,
                        order: supply.key.clone(),
                        quantity,
                    });
                }
                if plan_day < Some(supply.day) || rest.is_zero() {
                    open.remove(&(plan_day, day, slot));
                }
            }
        }
        Ok(kept)
    }
}

// Each need takes the last supply that is in time. So the first ones stay free.
fn free_units(supplies: &[Supply], used: &[Used]) -> Result<Vec<Decimal>, PlanError> {
    let mut free: Vec<_> = supplies.iter().map(|supply| supply.units).collect();
    let mut used: Vec<_> = used.iter().map(|row| (row.day, row.units)).collect();
    used.sort_unstable();
    let mut end = supplies.len();
    for (day, mut units) in used.into_iter().rev() {
        while !units.is_zero() && end > 0 {
            let slot = end - 1;
            if supplies[slot].day > day || free[slot].is_zero() {
                end = slot;
                continue;
            }
            let take = units.min(free[slot]);
            units = qty::checked_sub(units, take)?;
            free[slot] = qty::checked_sub(free[slot], take)?;
        }
    }
    Ok(free)
}

/// Adds the pegs of the kept orders after the netting.
///
/// Units that stayed free and are there before the order serve the need instead. This can be
/// the safety stock. The order then fills it again.
pub(super) fn add_pegs(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    mut kept: Vec<Kept>,
) -> Result<(), PlanError> {
    if kept.is_empty() {
        return Ok(());
    }
    kept.sort_by(|a, b| (a.need, &a.order).cmp(&(b.need, &b.order)));
    let before = plan.completed.len();
    let queued: BTreeSet<_> = pool.queue.iter().cloned().collect();
    let real = pool.queue.iter();
    let real = real.filter(|key| !matches!(key, SupplyRef::Planned(_)));
    let mut free: VecDeque<_> = real.cloned().collect();
    let mut returned = BTreeSet::new();
    for mut row in kept {
        let need = plan.result.requirements[row.need.slot() - before].need_date;
        let expected = pool.supplies[&row.order].expected_date();
        while !row.quantity.is_zero()
            && let Some(key) = free.front()
            && pool.supplies[key].expected_date() < expected
        {
            let balance = &pool.supplies[key];
            let usable = balance.last_usable_date.is_none_or(|last| last >= need);
            let take = row.quantity.min(balance.remaining_qty);
            if !usable || take.is_zero() {
                free.pop_front();
                continue;
            }
            row.quantity = qty::checked_sub(row.quantity, take)?;
            let date = balance.expected_date();
            if date > Some(need) {
                keep_firm_order(plan, key);
            }
            let peg = soft_peg(row.need, key.clone(), date, take);
            plan.result.peggings.push(peg);
            if let Some(balance) = pool.supplies.get_mut(key) {
                balance.remaining_qty = qty::checked_sub(balance.remaining_qty, take)?;
            }
            if let Some(order) = pool.supplies.get_mut(&row.order) {
                order.remaining_qty = qty::checked_add(order.remaining_qty, take)?;
            }
            returned.insert(row.order.clone());
        }
        if row.quantity.is_zero() {
            continue;
        }
        keep_firm_order(plan, &row.order);
        let peg = soft_peg(row.need, row.order, expected, row.quantity);
        plan.result.peggings.push(peg);
    }
    merge_pegs(&mut plan.result.peggings)?;
    let supplies = &pool.supplies;
    pool.queue
        .retain(|key| !supplies[key].remaining_qty.is_zero());
    pool.returned.extend(returned.difference(&queued).cloned());
    pool.sort_queue(plan.calc_horizon_date);
    Ok(())
}

// MRP plans no other order for the need, so a frozen order gets a message too.
fn keep_firm_order(plan: &mut PlanState<'_>, order: &SupplyRef) {
    if let SupplyRef::External { supply_type, id } = order
        && *supply_type == SupplyType::FirmPlannedOrder
    {
        plan.kept_firm_orders.insert(id.clone());
    }
}
