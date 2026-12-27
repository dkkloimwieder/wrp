//! Open orders for needs that hours moved to an earlier day (section 4.3).
//!
//! The hours of other work move a planned lot to an earlier day after the netting, so its
//! parts never get a second order. An open order keeps this earlier day, and netting sees an
//! earlier need. The **plan day** of the need is the latest day without the hours of other
//! work.
//!
//! The rule: the open orders serve as many units as if each such need still had its plan day.
//! If they are not enough and the item is only bought, a need that a new lot still serves in
//! time gets the new lot. A new lot of another item can wait for parts that the netting does
//! not know yet. So no need gives such an order away.
//!
//! The units of these needs leave the netting before it starts, as a reservation does. So the
//! netting has only real dates, and all other needs, sources and groups follow the normal
//! rules. After it, a need that waits exchanges its order for units that come sooner. Orders
//! with a history have their own plan days, see [super::early].

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{
    PlanState,
    places::{merge_pegs, soft_peg},
    soft::Routes,
    state::{PoolState, raise_lot},
};
use crate::{
    ExtKey, ItemPlanningPolicy, PeggingType, PlanError, PlanningMethod, ReqId, SupplyRef,
    SupplyType, qty,
};

/// Units of an open order for a need that hours moved.
#[derive(Debug)]
pub(super) struct Kept {
    need: ReqId,
    order: SupplyRef,
    quantity: Decimal,
}

/// A need with the units that it gets from open orders.
struct Need {
    id: ReqId,
    need_date: NaiveDate,
    /// The real day, but not before Day 0.
    day: NaiveDate,
    /// Only if hours moved the need.
    plan_day: Option<NaiveDate>,
    /// Units that no order covers yet, without stock that expires in this plan.
    missing: Decimal,
    /// Units with the last day on which they can come.
    shares: Vec<(NaiveDate, Decimal)>,
}

impl Need {
    /// Takes free units that come until this day, then the first ones until the limit.
    fn take(
        &mut self,
        free: &mut Free,
        last: NaiveDate,
        limit: NaiveDate,
    ) -> Result<(), PlanError> {
        let mut day = Some(last);
        while let Some(last) = day
            && !self.missing.is_zero()
        {
            let units = free.take(last, self.missing)?;
            if !units.is_zero() {
                self.missing = qty::checked_sub(self.missing, units)?;
                self.shares.push((last, units));
            }
            day = free.next_day(last).filter(|day| *day <= limit);
        }
        Ok(())
    }

    fn give_back(&mut self, free: &mut Free) -> Result<(), PlanError> {
        for (last, units) in self.shares.drain(..) {
            free.give_back(last, units)?;
            self.missing = qty::checked_add(self.missing, units)?;
        }
        Ok(())
    }
}

/// Units of the open orders until each day that no need takes yet.
struct Free(Vec<(NaiveDate, Decimal)>);

impl Free {
    fn new(supplies: &[(NaiveDate, SupplyRef, Decimal)]) -> Result<Self, PlanError> {
        let mut days = Vec::<(NaiveDate, Decimal)>::new();
        let mut sum = Decimal::ZERO;
        for (day, _, units) in supplies {
            sum = qty::checked_add(sum, *units)?;
            match days.last_mut() {
                Some(row) if row.0 == *day => row.1 = sum,
                _ => days.push((*day, sum)),
            }
        }
        Ok(Self(days))
    }

    /// Returns the next day that can have free units.
    ///
    /// If a day has none, the days before it have none either.
    fn next_day(&self, last: NaiveDate) -> Option<NaiveDate> {
        let next = self.0.partition_point(|(day, _)| *day <= last);
        let none = self.0.iter().rposition(|(_, units)| units.is_zero());
        let next = next.max(none.map_or(0, |i| i + 1));
        self.0.get(next).map(|(day, _)| *day)
    }

    // The units of a day also count for each later day.
    fn since(&mut self, last: NaiveDate) -> &mut [(NaiveDate, Decimal)] {
        let end = self.0.partition_point(|(day, _)| *day <= last);
        match end {
            0 => &mut [],
            _ => &mut self.0[end - 1..],
        }
    }

    fn take(&mut self, last: NaiveDate, wanted: Decimal) -> Result<Decimal, PlanError> {
        let days = self.since(last);
        let units = days.iter().map(|(_, units)| *units).min();
        let units = units.unwrap_or_default().min(wanted);
        if !units.is_zero() {
            for (_, free) in days {
                *free = qty::checked_sub(*free, units)?;
            }
        }
        Ok(units)
    }

    fn give_back(&mut self, last: NaiveDate, units: Decimal) -> Result<(), PlanError> {
        if !units.is_zero() {
            for (_, free) in self.since(last) {
                *free = qty::checked_add(*free, units)?;
            }
        }
        Ok(())
    }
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
        // New lots count too. A refill of this run can cover the shortage before the order.
        let supplies = pool
            .supplies
            .iter()
            .filter(|(_, balance)| !balance.uncertain);
        let mut supplies: Vec<_> = supplies
            .map(|(key, balance)| (balance.netting_date, balance.durable_key, key))
            .collect();
        supplies.sort_unstable();
        // Stock that nobody uses before it expires leaves on the next day.
        for (_, _, key) in &supplies {
            let balance = &pool.supplies[*key];
            if let Some(next) = balance.last_usable_date.and_then(|last| last.succ_opt()) {
                let units = needs.entry(next).or_default();
                *units = qty::checked_add(*units, balance.remaining_qty)?;
            }
        }
        let mut needs = needs.into_iter().peekable();
        // Units that the supplies before an order leave above the safety stock.
        let mut left = qty::checked_sub(Decimal::ZERO, safety_stock_qty)?;
        for (_, _, key) in supplies {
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

/// Takes the needs that hours moved, with their open orders, out of the netting.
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
    let (supplies, mut needs) = supplies_and_needs(plan, pool)?;
    let mut free = Free::new(&supplies)?;
    // The last day of a late receipt that the netting uses in place of a new lot.
    let mut first_lots = BTreeMap::new();
    let mut limits = Vec::with_capacity(needs.len());
    for need in &needs {
        let lot = first_lots.entry((need.need_date, need.missing));
        let lot = lot.or_insert_with(|| routes.first_new_lot(need.need_date, need.missing));
        limits.push(lot.unwrap_or(need.day).max(need.day));
    }
    // The safety stock is a need too. A refill of today comes on this day.
    let refill = routes.first_refill(plan.snapshot_date, safety_stock_qty);
    let refill = refill.unwrap_or(plan.snapshot_date);
    let floor = (refill, safety_stock_qty);
    // First give the units to the needs by their real days, as the netting does.
    for (need, limit) in needs.iter_mut().zip(&limits) {
        need.take(&mut free, need.day, *limit)?;
    }
    let mut safety_stock = wait(&mut needs, &mut free, &limits, routes, floor)?;
    if safety_stock.is_none() && !routes.all_bought() {
        // The production time of a new lot depends on its units, and the netting makes one lot for
        // a group of needs. So other needs can take the orders. A lead time has no such effect.
        for need in &mut needs {
            need.give_back(&mut free)?;
        }
        let groups = take_in_groups(&mut needs, &mut free, routes)?;
        for (limit, group) in limits.iter_mut().zip(groups) {
            *limit = group.max(*limit);
        }
        safety_stock = wait(&mut needs, &mut free, &limits, routes, floor)?;
    }
    let Some(safety_stock) = safety_stock else {
        return Ok(Vec::new());
    };
    let kept = assign(
        &supplies,
        (refill, safety_stock),
        safety_stock < safety_stock_qty,
        &needs,
    )?;
    for row in &kept {
        let open = pool.open_qty.entry(row.need).or_default();
        *open = qty::checked_sub(*open, row.quantity)?;
        if let Some(balance) = pool.supplies.get_mut(&row.order) {
            balance.remaining_qty = qty::checked_sub(balance.remaining_qty, row.quantity)?;
        }
    }
    let supplies = &pool.supplies;
    pool.queue
        .retain(|key| !supplies[key].remaining_qty.is_zero());
    Ok(kept)
}

/// Gives the units to the needs in the order and the groups of the netting.
///
/// Returns the last day of a late receipt for each need.
fn take_in_groups(
    needs: &mut [Need],
    free: &mut Free,
    routes: &Routes<'_>,
) -> Result<Vec<NaiveDate>, PlanError> {
    for need in &mut *needs {
        need.take(free, need.day, need.day)?;
    }
    let mut limits = Vec::with_capacity(needs.len());
    let mut last = NaiveDate::MIN;
    while let Some(first) = needs.get(limits.len()) {
        let (start, day) = (limits.len(), first.day);
        let mut end = start + 1;
        if !first.missing.is_zero() {
            let days = routes.group_days();
            let later = &needs[end..];
            end += later.partition_point(|need| (need.day - day).num_days() < days);
            let mut units = Decimal::ZERO;
            for need in &needs[start..end] {
                units = qty::checked_add(units, need.missing)?;
            }
            let lot = routes.first_new_lot(first.need_date, units).unwrap_or(day);
            last = if days > 0 { last.max(lot) } else { lot };
        }
        for need in &mut needs[start..end] {
            let limit = last.max(need.day);
            need.take(free, need.day, limit)?;
            limits.push(limit);
        }
    }
    Ok(limits)
}

/// Lets the needs that hours moved wait for later units.
///
/// Returns the units of the safety stock, or none if this has no use.
fn wait(
    needs: &mut [Need],
    free: &mut Free,
    limits: &[NaiveDate],
    routes: &Routes<'_>,
    (refill, safety_stock_qty): (NaiveDate, Decimal),
) -> Result<Option<Decimal>, PlanError> {
    let before: Vec<_> = needs.iter().map(|need| need.missing).collect();
    let safety_stock_before = free.take(refill, safety_stock_qty)?;
    free.give_back(refill, safety_stock_before)?;
    // Each need that can wait keeps as many units. A new lot can replace an order in time. The
    // first needs go first, so the new lots are for the last ones.
    for (need, limit) in needs.iter_mut().zip(limits) {
        if let Some(plan_day) = need.plan_day {
            need.give_back(free)?;
            need.take(free, plan_day, *limit)?;
        }
    }
    for (need, limit) in needs.iter_mut().zip(limits) {
        if need.plan_day.is_none() && routes.all_bought() && *limit == need.day {
            need.give_back(free)?;
        }
    }
    let first_later = needs.partition_point(|need| need.day < refill);
    let (first, later) = needs.split_at_mut(first_later);
    for (need, limit) in first.iter_mut().zip(limits) {
        need.take(free, need.plan_day.unwrap_or(need.day), *limit)?;
    }
    let safety_stock = free.take(refill, safety_stock_qty)?;
    for (need, limit) in later.iter_mut().zip(&limits[first_later..]) {
        need.take(free, need.plan_day.unwrap_or(need.day), *limit)?;
    }
    // Without fewer new units, only these needs and the safety stock are a reason to wait.
    let mut gains = safety_stock > safety_stock_before;
    let mut change = qty::checked_sub(safety_stock_before, safety_stock)?;
    for (need, before) in needs.iter().zip(before) {
        gains |= need.plan_day.is_some() && need.missing < before;
        change = qty::checked_add(change, qty::checked_sub(need.missing, before)?)?;
    }
    if gains || change < Decimal::ZERO {
        return Ok(Some(safety_stock));
    }
    free.give_back(refill, safety_stock)?;
    Ok(None)
}

type Supplies = Vec<(NaiveDate, SupplyRef, Decimal)>;

// Stock that expires in this plan serves the needs of its days first, as in the netting. It
// needs a refill in any case, so it is no safety stock.
fn supplies_and_needs(
    plan: &PlanState<'_>,
    pool: &PoolState<'_>,
) -> Result<(Supplies, Vec<Need>), PlanError> {
    let mut supplies = Vec::with_capacity(pool.queue.len());
    let mut expiring = Vec::new();
    for key in &pool.queue {
        let balance = &pool.supplies[key];
        match balance.last_usable_date {
            Some(last) if last < plan.calc_horizon_date => {
                expiring.push((last, balance.remaining_qty));
            }
            _ => {
                let day = balance.netting_date.unwrap_or(NaiveDate::MIN);
                supplies.push((day, key.clone(), balance.remaining_qty));
            }
        }
    }
    let mut needs = Vec::new();
    let rows = plan.result.requirements.iter();
    for row in rows.filter(|row| !pool.rework.inputs.contains_key(&row.id)) {
        let day = row.need_date.max(plan.snapshot_date);
        needs.push(Need {
            id: row.id,
            need_date: row.need_date,
            day,
            plan_day: pool.plan_days.get(&row.id).copied(),
            missing: pool.open_qty[&row.id],
            shares: Vec::new(),
        });
    }
    needs.sort_by_key(|need| need.day);
    for need in &mut needs {
        for (_, rest) in expiring.iter_mut().filter(|(last, _)| *last >= need.day) {
            let units = need.missing.min(*rest);
            need.missing = qty::checked_sub(need.missing, units)?;
            *rest = qty::checked_sub(*rest, units)?;
        }
    }
    Ok((supplies, needs))
}

// The need with the first last day gets the first units. If a need that hours moved or the
// safety stock still misses units, the other needs keep theirs too. Otherwise the new lot could
// take their place.
fn assign(
    supplies: &Supplies,
    safety_stock: (NaiveDate, Decimal),
    refill: bool,
    needs: &[Need],
) -> Result<Vec<Kept>, PlanError> {
    let mut shares = vec![(safety_stock.0, None, safety_stock.1)];
    for need in needs {
        let own = need.shares.iter();
        shares.extend(own.map(|(last, units)| (*last, Some(need), *units)));
    }
    shares.sort_by_key(|(last, need, _)| {
        let need = need.map(|need| (need.plan_day >= Some(*last), need.day));
        (*last, need)
    });
    let mut moved = needs.iter().filter(|need| need.plan_day.is_some());
    let keep_all = refill || moved.any(|need| !need.missing.is_zero());
    let mut supplies = supplies.iter().map(|(_, key, units)| (key, *units));
    let mut supply = supplies.next();
    let mut kept = Vec::new();
    for (_, need, mut open) in shares {
        while !open.is_zero()
            && let Some((key, units)) = &mut supply
        {
            let quantity = open.min(*units);
            open = qty::checked_sub(open, quantity)?;
            *units = qty::checked_sub(*units, quantity)?;
            if let Some(need) = need.filter(|need| keep_all || need.plan_day.is_some())
                && !quantity.is_zero()
            {
                kept.push(Kept {
                    need: need.id,
                    order: (*key).clone(),
                    quantity,
                });
            }
            if units.is_zero() {
                supply = supplies.next();
            }
        }
    }
    Ok(kept)
}

/// Names the orders in place of their free parts, before [super::early::join_parts].
pub(super) fn join_parts(pool: &PoolState<'_>, kept: &mut [Kept]) {
    for row in kept {
        if let Some(order) = pool.free_parts.get(&row.order) {
            row.order = order.clone();
        }
    }
}

/// Units that a need can get in place of its late order, by the day on which they come.
#[derive(Default)]
struct Sooner {
    free: BTreeSet<(Option<NaiveDate>, SupplyRef)>,
    /// Positions of other pegs by the day of their units and the day of their need.
    used: BTreeMap<Option<NaiveDate>, BTreeSet<(NaiveDate, usize)>>,
}

/// Adds the pegs of the kept orders after the netting.
///
/// A need that waits for its order takes units that come sooner. Free units come first, also
/// those of the safety stock and of new lots. Then come the units of a later need, if the
/// order still serves this need in time.
pub(super) fn add_pegs(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    routes: Option<&Routes<'_>>,
    mut kept: Vec<Kept>,
) -> Result<(), PlanError> {
    if kept.is_empty() {
        return Ok(());
    }
    kept.sort_by(|a, b| (a.need, &a.order).cmp(&(b.need, &b.order)));
    let before = plan.completed.len();
    let rows = std::mem::take(&mut plan.result.requirements);
    let day_of = |id: ReqId| rows[id.slot() - before].need_date;
    // A new lot counts from the day of its group, but it can come later.
    let orders = &plan.result.planned_orders;
    let arrival = |pool: &PoolState<'_>, key: &SupplyRef| match key {
        SupplyRef::Planned(id) => Some(orders[id.slot() - orders[0].id.slot()].available_date),
        key => pool.supplies[key].expected_date(),
    };
    let mut pegs = std::mem::take(&mut plan.result.peggings);
    let mut late = Vec::new();
    for row in kept {
        let expected = arrival(pool, &row.order);
        let peg = soft_peg(row.need, row.order, expected, row.quantity);
        if expected > Some(day_of(row.need)) {
            late.push(peg);
        } else {
            pegs.push(peg);
        }
    }
    let queued: BTreeSet<_> = pool.queue.iter().cloned().collect();
    let mut sooner = Sooner::default();
    for key in &queued {
        let day = arrival(pool, key);
        sooner.free.insert((day, key.clone()));
    }
    for (i, peg) in pegs.iter().enumerate() {
        let own_input = pool.rework.inputs.contains_key(&peg.requirement_id);
        if peg.pegging_type == PeggingType::Soft && !own_input {
            let day = arrival(pool, &peg.supply);
            let used = sooner.used.entry(day).or_default();
            used.insert((day_of(peg.requirement_id), i));
        }
    }
    let bought = routes.is_some_and(Routes::all_bought);
    let mut returned = BTreeSet::new();
    let mut checked = NaiveDate::MIN;
    for mut peg in late {
        let id = peg.requirement_id;
        let need = day_of(id);
        let order = peg.effective_avail_date;
        let moved = pool.plan_days.contains_key(&id);
        if need > checked {
            // The needs come in the order of their days, so expired stock has no more use.
            let last = |key: &SupplyRef| pool.supplies[key].last_usable_date;
            sooner
                .free
                .retain(|(_, key)| last(key).is_none_or(|last| last >= need));
            checked = need;
        }
        let usable = |pool: &PoolState<'_>, key: &SupplyRef| {
            // A new purchase can still come sooner. The hours of a new job can be taken.
            let new_job = matches!(key, SupplyRef::Planned(_)) && !bought;
            let last = pool.supplies[key].last_usable_date;
            last.is_none_or(|last| last >= need) && (!new_job || arrival(pool, key) <= Some(need))
        };
        while !peg.pegged_qty.is_zero() {
            let mut free = sooner.free.iter().take_while(|(day, _)| *day < order);
            let free = free.find(|(_, key)| usable(pool, key)).cloned();
            let mut used = sooner.used.range(..order);
            let used = used.find_map(|(day, others)| {
                let (other, i) = *others.last()?;
                (Some(other) >= order && usable(pool, &pegs[i].supply)).then_some((*day, other, i))
            });
            let on = |day: Option<NaiveDate>| day.max(Some(need));
            let free = free.filter(|(day, _)| used.is_none_or(|(other, ..)| on(*day) <= on(other)));
            let key;
            let quantity;
            if let Some((day, free)) = free {
                let rest = pool.supplies[&free].remaining_qty;
                quantity = rest.min(peg.pegged_qty);
                if quantity == rest {
                    sooner.free.remove(&(day, free.clone()));
                }
                change(pool, &free, |rest| qty::checked_sub(rest, quantity))?;
                change(pool, &peg.supply, |rest| qty::checked_add(rest, quantity))?;
                sooner.free.insert((order, peg.supply.clone()));
                returned.insert(peg.supply.clone());
                key = free;
            } else if let Some((day, other, i)) = used {
                quantity = pegs[i].pegged_qty.min(peg.pegged_qty);
                pegs[i].pegged_qty = qty::checked_sub(pegs[i].pegged_qty, quantity)?;
                if pegs[i].pegged_qty.is_zero()
                    && let Some(others) = sooner.used.get_mut(&day)
                {
                    others.remove(&(other, i));
                }
                key = pegs[i].supply.clone();
                let others = sooner.used.entry(order).or_default();
                others.insert((other, pegs.len()));
                let other = pegs[i].requirement_id;
                pegs.push(soft_peg(other, peg.supply.clone(), order, quantity));
            } else {
                break;
            }
            peg.pegged_qty = qty::checked_sub(peg.pegged_qty, quantity)?;
            if let SupplyRef::Planned(lot) = key {
                let priority = pool.requirement_priority[&id];
                raise_lot(&mut pool.planned_order_priority, lot, priority);
            }
            let day = arrival(pool, &key);
            if day > Some(need) && moved {
                keep_firm_order(&mut plan.kept_firm_orders, &key);
            }
            pegs.push(soft_peg(id, key, day, quantity));
        }
        if !peg.pegged_qty.is_zero() {
            if moved {
                keep_firm_order(&mut plan.kept_firm_orders, &peg.supply);
            }
            pegs.push(peg);
        }
    }
    pegs.retain(|peg| !peg.pegged_qty.is_zero());
    merge_pegs(&mut pegs)?;
    plan.result.peggings = pegs;
    plan.result.requirements = rows;
    let supplies = &pool.supplies;
    pool.queue
        .retain(|key| !supplies[key].remaining_qty.is_zero());
    let free = returned.difference(&queued);
    let free = free.filter(|key| !supplies[*key].remaining_qty.is_zero());
    pool.returned.extend(free.cloned());
    pool.sort_queue(plan.calc_horizon_date);
    Ok(())
}

// Changes the free units of a supply.
fn change(
    pool: &mut PoolState<'_>,
    key: &SupplyRef,
    change: impl Fn(Decimal) -> Result<Decimal, PlanError>,
) -> Result<(), PlanError> {
    if let Some(balance) = pool.supplies.get_mut(key) {
        balance.remaining_qty = change(balance.remaining_qty)?;
    }
    Ok(())
}

// MRP plans no other order for the need, so a frozen order gets a message too.
fn keep_firm_order(kept: &mut BTreeSet<ExtKey>, order: &SupplyRef) {
    if let SupplyRef::External { supply_type, id } = order
        && *supply_type == SupplyType::FirmPlannedOrder
    {
        kept.insert(id.clone());
    }
}
