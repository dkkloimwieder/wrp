//! Places of the lots in their groups, and the plan date of each lot (section 4.3).
//!
//! Netting forms the lots without the hours of other work. This file then gives each
//! lot the date of its own first need and records what the hours by date need.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{
    PlanState,
    soft::{Routes, sales_or_forecast},
    state::{DemandRank, PoolState, Priority, SupplyBalance},
};
use crate::{
    EnabledSupply, ItemPlanningPolicy, LotSizingRule, Pegging, PeggingType, PlanError,
    PlannedOrder, PlannedOrderId, PoolNodeKey, ReqId, Requirement, SupplyRef, TriggerType, error,
    qty,
};

/// Place of a planned or real lot in its group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Place {
    /// Day of the first need of the group, not before Day 0.
    pub(crate) first_day: NaiveDate,
    /// Day of the last need of the group.
    pub(crate) last_need: NaiveDate,
    pub(crate) trigger_type: TriggerType,
    /// Position in the group, from 1. It counts all splits of the group.
    pub(crate) number: u32,
    /// Date from which the lot covers needs.
    pub(crate) plan_date: NaiveDate,
}

/// What a later step or a later run needs to know about one lot.
#[derive(Debug)]
pub(crate) struct LotPlan {
    pub(crate) node: Arc<PoolNodeKey>,
    pub(crate) place: Place,
    /// Day after the last need of the group, except for period order quantity.
    pub(crate) end: Option<NaiveDate>,
    /// Release without the hours of other work.
    pub(crate) plan_release: NaiveDate,
    pub(crate) priority: i32,
    pub(crate) refill_rank: bool,
    /// Earliest real need that does not wait for a planned lot.
    pub(crate) need: Option<NaiveDate>,
    /// Whether the lot covers a sale or a forecast directly.
    pub(crate) direct: bool,
}

/// Priority that the parts of a lot inherit.
pub(super) fn priority(pool: &PoolState<'_>, order: &PlannedOrder) -> Priority {
    match pool.planned_order_priority.get(&order.id) {
        Some(&priority) => priority,
        None if order.trigger_type == TriggerType::RopTrigger => (0, DemandRank::Regular),
        // A split for a period can leave a whole lot for the floor without a peg.
        None => (0, DemandRank::SafetyStockRefill),
    }
}

/// Gives each lot the date of the first need that it covers.
///
/// The second assignment uses the order of the groups. New lots and real orders of
/// one group then have the same places in each later plan.
///
/// If the lots also restore the safety stock, all lots keep the day of their group.
pub(super) fn settle(
    routes: &Routes<'_>,
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    refills: bool,
) -> Result<(), PlanError> {
    own_dates(routes, plan, refills)?;
    assign_again(plan, pool)?;
    match_receipts(plan, pool)?;
    own_dates(routes, plan, refills)
}

// Only a lot for a shortage has a need of its own. A refill keeps its day.
fn own_dates(
    routes: &Routes<'_>,
    plan: &mut PlanState<'_>,
    refills: bool,
) -> Result<(), PlanError> {
    let before = plan.completed.len();
    let result = &mut plan.result;
    let mut first = BTreeMap::new();
    for peg in &result.peggings {
        if let SupplyRef::Planned(id) = peg.supply {
            let need = result.requirements[peg.requirement_id.slot() - before].need_date;
            first
                .entry(id)
                .and_modify(|day: &mut NaiveDate| *day = need.min(*day))
                .or_insert(need);
        }
    }
    for (order, place) in result.planned_orders.iter_mut().zip(&mut plan.places) {
        if place.trigger_type != TriggerType::MrpShortage {
            continue;
        }
        place.plan_date = place.first_day;
        let Some(&need) = first.get(&order.id).filter(|_| !refills) else {
            continue;
        };
        // An overdue need keeps its date. Its group starts on Day 0.
        place.plan_date = if need < plan.snapshot_date {
            need
        } else {
            need.max(place.first_day)
        };
        order.set_schedule(routes.lot_schedule(order, place.plan_date)?);
    }
    Ok(())
}

// Each need keeps its covered quantity. Only the supplies behind it change.
fn assign_again(plan: &mut PlanState<'_>, pool: &mut PoolState<'_>) -> Result<(), PlanError> {
    let result = &mut plan.result;
    let mut covered = BTreeMap::<ReqId, Decimal>::new();
    let before = plan.completed.len();
    let mut first = BTreeMap::<SupplyRef, NaiveDate>::new();
    let mut amounts: BTreeMap<SupplyRef, Decimal> = pool
        .queue
        .iter()
        .map(|key| (key.clone(), pool.supplies[key].remaining_qty))
        .collect();
    let mut pegs = Vec::with_capacity(result.peggings.len());
    for peg in std::mem::take(&mut result.peggings) {
        let fixed = pool.rework.inputs.contains_key(&peg.requirement_id);
        if peg.pegging_type == PeggingType::Hard || fixed {
            pegs.push(peg);
            continue;
        }
        if matches!(peg.supply, SupplyRef::External { .. }) {
            let need = result.requirements[peg.requirement_id.slot() - before].need_date;
            let day = first.entry(peg.supply.clone()).or_insert(need);
            *day = need.min(*day);
        }
        let total = covered.entry(peg.requirement_id).or_default();
        *total = qty::checked_add(*total, peg.pegged_qty)?;
        let total = match amounts.entry(peg.supply) {
            std::collections::btree_map::Entry::Occupied(row) => row.into_mut(),
            std::collections::btree_map::Entry::Vacant(row) => {
                // A spent supply has no rest. A distant one keeps its rest for others.
                row.insert(Decimal::ZERO)
            }
        };
        *total = qty::checked_add(*total, peg.pegged_qty)?;
    }
    let queued: BTreeSet<_> = pool.queue.drain(..).collect();
    let mut order: Vec<_> = amounts
        .into_iter()
        .map(|(key, amount)| {
            let balance = &pool.supplies[&key];
            let place = balance.place;
            let position = (
                // A late order stays before the new lots with the need that it covers.
                place.map(|p| p.first_day).or_else(|| {
                    let date = balance.netting_date?;
                    Some(first.get(&key).map_or(date, |need| date.min(*need)))
                }),
                balance.last_usable_date.unwrap_or(NaiveDate::MAX),
                place.map(|p| (p.trigger_type, p.number)),
                // Of two late orders, the first one to arrive comes first.
                balance.expected_date().filter(|_| place.is_none()),
                matches!(key, SupplyRef::Planned(_)),
                balance.durable_key,
                key,
            );
            (position, amount)
        })
        .collect();
    order.sort_unstable();
    let mut next = 0;
    for row in &result.requirements {
        let Some(mut open) = covered.remove(&row.id) else {
            continue;
        };
        while !open.is_zero() {
            let Some(((_, expiry, .., key), amount)) = order.get_mut(next) else {
                return Err(error::internal_invariant(
                    "the second assignment must cover what the first one covered",
                ));
            };
            // Needs are chronological, so no later need can use an expired lot.
            if amount.is_zero() || *expiry < row.need_date {
                next += 1;
                continue;
            }
            let take = open.min(*amount);
            open = qty::checked_sub(open, take)?;
            *amount = qty::checked_sub(*amount, take)?;
            let expected = pool.supplies[key].expected_date();
            pegs.push(soft_peg(row.id, key.clone(), expected, take));
        }
    }
    if !pool.rework.inputs.is_empty() {
        merge_pegs(&mut pegs)?;
    }
    result.peggings = pegs;
    let rest: Vec<_> = order
        .into_iter()
        .map(|((.., key), amount)| (key, amount))
        .collect();
    for (key, amount) in rest {
        let Some(balance) = pool.supplies.get_mut(&key) else {
            return Err(error::internal_invariant(
                "an assigned supply has a balance",
            ));
        };
        if pool.beyond_horizon.contains(&key) {
            balance.remaining_qty = qty::checked_add(balance.remaining_qty, amount)?;
        } else {
            balance.remaining_qty = amount;
            if amount > Decimal::ZERO && !queued.contains(&key) {
                pool.returned.push(key);
            } else if amount > Decimal::ZERO {
                pool.queue.push_back(key);
            }
        }
    }
    pool.sort_queue(plan.calc_horizon_date);
    Ok(())
}

// Lots with one need day all need their parts on one day here, but the hours by date
// place the lot with the lowest number last. So the first receipt belongs to the lot with
// the highest number, and new lots belong to the lowest numbers. A history gives each real
// order its own number. Without one, the planned receipt shows this place. Otherwise the
// first real order goes to the last lot, and MRP pulls a new lot to the old place.
fn match_receipts(plan: &mut PlanState<'_>, pool: &PoolState<'_>) -> Result<(), PlanError> {
    let result = &mut plan.result;
    let has_place = |key: &SupplyRef| pool.supplies[key].place.is_some();
    // The free units of an order with a history have no receipt of their own here.
    let no_place = |key: &SupplyRef| pool.supplies[key].receipt.is_some() && !has_place(key);
    if !result.peggings.iter().any(|peg| no_place(&peg.supply)) {
        return Ok(());
    }
    let of_lot =
        |row: &&Requirement| matches!(row.enables_supply, Some(EnabledSupply::PlannedOrder(_)));
    let day = |row: &Requirement| (row.need_date, pool.requirement_priority[&row.id]);
    let mut pegs = Vec::with_capacity(result.peggings.len());
    let mut by_need = BTreeMap::<ReqId, Vec<Pegging>>::new();
    for peg in std::mem::take(&mut result.peggings) {
        // Stock has no date, so it stays with its need.
        let dated = has_place(&peg.supply) || no_place(&peg.supply);
        if peg.pegging_type == PeggingType::Hard || !dated {
            pegs.push(peg);
        } else {
            by_need.entry(peg.requirement_id).or_default().push(peg);
        }
    }
    for rows in result.requirements.chunk_by(|a, b| day(a) == day(b)) {
        let mut needs = Vec::new();
        let mut supplies = Vec::new();
        for row in rows.iter().filter(of_lot) {
            let mut open = Decimal::ZERO;
            for peg in by_need.remove(&row.id).into_iter().flatten() {
                open = qty::checked_add(open, peg.pegged_qty)?;
                supplies.push((peg.supply, peg.pegged_qty));
            }
            needs.push((row.id, open));
        }
        supplies.sort_by_key(|(key, _)| {
            no_place(key).then(|| Reverse(pool.supplies[key].expected_date()))
        });
        let mut supplies = supplies.into_iter();
        let mut rest = supplies.next();
        for (id, mut open) in needs {
            while !open.is_zero() {
                let Some((key, amount)) = &mut rest else {
                    return Err(error::internal_invariant(
                        "the supplies of a day must cover its needs again",
                    ));
                };
                let take = open.min(*amount);
                open = qty::checked_sub(open, take)?;
                *amount = qty::checked_sub(*amount, take)?;
                pegs.push(soft_peg(
                    id,
                    key.clone(),
                    pool.supplies[key].expected_date(),
                    take,
                ));
                if amount.is_zero() {
                    rest = supplies.next();
                }
            }
        }
    }
    pegs.extend(by_need.into_values().flatten());
    merge_pegs(&mut pegs)?;
    result.peggings = pegs;
    Ok(())
}

/// Records the lots of a pool, the needs behind them and the links between lots.
pub(super) fn record(
    plan: &mut PlanState<'_>,
    pool: &PoolState<'_>,
    node: &Arc<PoolNodeKey>,
    policy: &ItemPlanningPolicy,
    refills: bool,
) {
    let before = plan.completed.len();
    let Some(first) = plan.result.planned_orders.first().map(|order| order.id) else {
        return;
    };
    let mut ends = BTreeMap::<_, NaiveDate>::new();
    for place in &plan.places {
        let end = ends
            .entry((place.first_day, place.trigger_type))
            .or_insert(place.last_need);
        *end = place.last_need.max(*end);
    }
    let period = policy.lot_sizing_rule == LotSizingRule::Poq;
    for (order, place) in plan.result.planned_orders.iter().zip(&plan.places) {
        let (priority, rank) = priority(pool, order);
        let last = ends[&(place.first_day, place.trigger_type)];
        plan.lots.push(LotPlan {
            node: node.clone(),
            place: *place,
            end: last.succ_opt().filter(|_| !period),
            plan_release: order.release_date,
            priority,
            refill_rank: rank == DemandRank::SafetyStockRefill,
            // A reorder lot has no need date and takes Day 0.
            need: match place.trigger_type {
                TriggerType::MrpShortage => refills.then_some(place.first_day),
                TriggerType::SafetyStockRefill | TriggerType::RopTrigger => Some(place.first_day),
            },
            direct: false,
        });
    }
    if !plan.with_capacity {
        return;
    }
    let mut link = |row: &crate::Requirement, id: PlannedOrderId| {
        let lot = &mut plan.lots[id.slot()];
        if lot.place.trigger_type == TriggerType::RopTrigger {
            return;
        }
        if let Some(EnabledSupply::PlannedOrder(parent)) = row.enables_supply {
            plan.links.push((parent, id));
            return;
        }
        let real = pool.real_rows.get(&row.id);
        let need = real.map_or(row.need_date, |real| real.need_date);
        lot.need = Some(lot.need.map_or(need, |day| day.min(need)));
    };
    for peg in &plan.result.peggings {
        if let SupplyRef::Planned(id) = peg.supply {
            link(
                &plan.result.requirements[peg.requirement_id.slot() - before],
                id,
            );
        }
    }
    // A refill belongs to the needs of its day.
    let refills = plan.places.iter().zip(first.0..);
    for (place, id) in
        refills.filter(|(place, _)| place.trigger_type == TriggerType::SafetyStockRefill)
    {
        let rows = &plan.result.requirements;
        let start = rows.partition_point(|row| row.need_date < place.first_day);
        for row in rows[start..]
            .iter()
            .take_while(|row| row.need_date == place.first_day)
        {
            link(row, PlannedOrderId(id));
        }
    }
    for peg in &plan.result.peggings {
        if let SupplyRef::Planned(id) = peg.supply {
            let row = &plan.result.requirements[peg.requirement_id.slot() - before];
            plan.lots[id.slot()].direct |= sales_or_forecast(row);
        }
    }
}

/// Gives earlier receipts to needs that would wait for a late refill or a late order.
///
/// A refill or reorder lot counts from its day and a late order from its first date,
/// also if they arrive later. So they can take a need from a receipt that comes before
/// them. This changes only the pegs of the output. No lot changes, and the links for
/// the hours by date stay.
pub(super) fn prefer_receipts(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
) -> Result<(), PlanError> {
    let before = plan.completed.len();
    let rows = &plan.result.requirements;
    let need = |id: ReqId| rows[id.slot() - before].need_date;
    let reserve = |key: &SupplyRef| {
        let place = pool.supplies[key].place;
        place.is_some_and(|place| place.trigger_type != TriggerType::MrpShortage)
    };
    // A new lot counts from its day, but only its schedule has the arrival.
    let orders = &plan.result.planned_orders;
    let arrival = |key: &SupplyRef| match key {
        SupplyRef::Planned(id) => Some(orders[id.slot() - orders[0].id.slot()].available_date),
        key => pool.supplies[key].expected_date(),
    };
    let soft = |peg: &Pegging| {
        peg.pegging_type == PeggingType::Soft
            && !pool.rework.inputs.contains_key(&peg.requirement_id)
    };
    let pegs = &mut plan.result.peggings;
    let late: Vec<_> = (0..pegs.len())
        .filter_map(|i| {
            let peg = &pegs[i];
            let ready = arrival(&peg.supply);
            let refill = reserve(&peg.supply);
            let late = soft(peg)
                && (refill || pool.supplies[&peg.supply].later_date.is_some())
                && ready > Some(need(peg.requirement_id));
            late.then_some((i, ready, refill))
        })
        .collect();
    if late.is_empty() {
        return Ok(());
    }
    // Receipts by date, either behind a later need or free.
    let receipt = |key: &SupplyRef| {
        let real = matches!(key, SupplyRef::External { .. }) && !pool.supplies[key].early;
        (real && !reserve(key)).then(|| pool.supplies[key].expected_date())?
    };
    let used = pegs.iter().enumerate().filter_map(|(i, peg)| {
        soft(peg)
            .then(|| receipt(&peg.supply))
            .flatten()
            .map(|date| (date, peg.supply.clone(), Some(i)))
    });
    let free = pool.queue.iter().chain(&pool.beyond_horizon);
    let free = free.filter_map(|key| Some((receipt(key)?, key.clone(), None)));
    let mut receipts: Vec<_> = used.chain(free).collect();
    receipts.sort_unstable();
    let mut added = Vec::new();
    for (i, ready, refill) in late {
        let (id, supply) = (pegs[i].requirement_id, pegs[i].supply.clone());
        let sooner = receipts
            .iter()
            .take_while(|(date, _, _)| Some(*date) < ready);
        for (date, key, other) in sooner {
            let open = pegs[i].pegged_qty;
            if open.is_zero() {
                break;
            }
            let quantity = match other {
                Some(j) => {
                    // A need gives its receipt away for a refill that is still on time. A
                    // later need that waits anyway lets an earlier one go first.
                    let other = pegs[*j].requirement_id;
                    let on_time = refill && Some(need(other)) >= ready;
                    let waits = !refill && id < other && need(other) < *date;
                    if !on_time && !waits {
                        continue;
                    }
                    open.min(pegs[*j].pegged_qty)
                }
                None => open.min(pool.supplies[key].remaining_qty),
            };
            if quantity.is_zero() {
                continue;
            }
            pegs[i].pegged_qty = qty::checked_sub(open, quantity)?;
            added.push(soft_peg(id, key.clone(), Some(*date), quantity));
            if let Some(j) = other {
                let later = &mut pegs[*j];
                later.pegged_qty = qty::checked_sub(later.pegged_qty, quantity)?;
                added.push(soft_peg(
                    later.requirement_id,
                    supply.clone(),
                    ready,
                    quantity,
                ));
            } else {
                move_rest(pool, key, &supply, quantity)?;
            }
        }
    }
    pegs.extend(added);
    pegs.retain(|peg| !peg.pegged_qty.is_zero());
    merge_pegs(pegs)?;
    let supplies = &pool.supplies;
    for queue in [&mut pool.queue, &mut pool.beyond_horizon] {
        queue.retain(|key| !supplies[key].remaining_qty.is_zero());
    }
    pool.sort_queue(plan.calc_horizon_date);
    Ok(())
}

// Moves free units between two supplies of one pool.
fn move_rest(
    pool: &mut PoolState<'_>,
    from: &SupplyRef,
    to: &SupplyRef,
    quantity: Decimal,
) -> Result<(), PlanError> {
    let mut change = |key, change: &dyn Fn(Decimal) -> Result<Decimal, PlanError>| {
        let balance: Option<&mut SupplyBalance<'_>> = pool.supplies.get_mut(key);
        let balance =
            balance.ok_or_else(|| error::internal_invariant("a pegged supply has a balance"))?;
        balance.remaining_qty = change(balance.remaining_qty)?;
        Ok::<_, PlanError>(())
    };
    change(from, &|rest| qty::checked_sub(rest, quantity))?;
    change(to, &|rest| qty::checked_add(rest, quantity))?;
    if !pool.queue.contains(to) && !pool.beyond_horizon.contains(to) {
        pool.returned.push(to.clone());
        pool.sort_queue(NaiveDate::MAX);
    }
    Ok(())
}

/// Returns a soft peg. Propagation settles whether it is late.
pub(super) fn soft_peg(
    requirement_id: ReqId,
    supply: SupplyRef,
    effective_avail_date: Option<NaiveDate>,
    pegged_qty: Decimal,
) -> Pegging {
    Pegging {
        requirement_id,
        pegging_type: PeggingType::Soft,
        allocation_line_id: None,
        supply,
        effective_avail_date,
        supply_uncertain: false,
        pegged_qty,
        late: false,
    }
}

/// Sorts the pegs, hard before soft, and joins the soft pegs of a need to one supply.
pub(super) fn merge_pegs(pegs: &mut Vec<Pegging>) -> Result<(), PlanError> {
    pegs.sort_by_key(|peg| {
        let soft = peg.pegging_type == PeggingType::Soft;
        (soft, soft.then_some(peg.requirement_id))
    });
    let mut merged = Vec::<Pegging>::with_capacity(pegs.len());
    for peg in pegs.drain(..) {
        let same = merged
            .iter_mut()
            .rev()
            .take_while(|other| {
                other.pegging_type == PeggingType::Soft
                    && other.requirement_id == peg.requirement_id
            })
            .find(|other| other.supply == peg.supply);
        match same {
            Some(other) => {
                other.pegged_qty = qty::checked_add(other.pegged_qty, peg.pegged_qty)?;
            }
            None => merged.push(peg),
        }
    }
    *pegs = merged;
    Ok(())
}
