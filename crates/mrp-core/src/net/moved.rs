//! Needs of open orders that only the hours of other work moved to an earlier day.
//!
//! The hours of other work move a planned lot to an earlier day after the netting, so its
//! parts never get a second order. An open order keeps this earlier day. Netting must not
//! read it as an earlier need, so it uses the latest day without other work instead. The
//! output has the real day. Orders with a history have their own plan days, see
//! [super::early].

use std::collections::{BTreeMap, VecDeque};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{
    PlanState,
    soft::Routes,
    state::{PendingDemand, PoolState, RealPart, RealRow},
};
use crate::{ItemPlanningPolicy, PeggingType, PlanError, SupplyRef, SupplyType, qty};

/// Records the latest release of each open order that still meets its first need.
pub(super) fn plan_releases(plan: &mut PlanState<'_>, pool: &PoolState<'_>, routes: &Routes<'_>) {
    if !plan.with_capacity {
        return;
    }
    let before = plan.completed.len();
    let mut first = BTreeMap::<&SupplyRef, NaiveDate>::new();
    for peg in &plan.result.peggings {
        let id = peg.requirement_id;
        let row = &plan.result.requirements[id.slot() - before];
        // A need that has its units keeps its real day, but hours moved it too.
        let real = pool.real_rows.get(&id);
        let need = real.and_then(|real| real.plan_day).unwrap_or(row.need_date);
        let day = first.entry(&peg.supply).or_insert(need);
        *day = need.min(*day);
    }
    for (key, need) in first {
        let balance = &pool.supplies[key];
        if let (None, Some(receipt)) = (balance.place, balance.receipt)
            && let Some(order) = receipt.dependent_order()
            && let Some(release) = routes.plan_release(receipt, need)
        {
            plan.plan_releases.insert(order, release);
        }
    }
}

/// Moves the needs that wait for an open order to their plan days, and returns whether it did.
///
/// A need that has its units on its real day stays there. If its day moves, another need
/// takes these units, and MRP orders too early for the open order. This also protects an order
/// for the safety stock that later covers a distant sale, so it needs no exception.
pub(super) fn move_needs(
    plan: &PlanState<'_>,
    pool: &mut PoolState<'_>,
    policy: &ItemPlanningPolicy,
) -> Result<bool, PlanError> {
    if plan.plan_releases.is_empty() || !policy.mrp_enabled() || policy.phantom {
        return Ok(false);
    }
    let today = plan.snapshot_date;
    let plan_day = |row: &PendingDemand<'_>| {
        let details = row.details.as_deref()?;
        let release = plan.plan_releases.get(details.enables_supply.as_ref()?)?;
        let day = plan.calc_horizon_date.min(*release);
        (day > row.need_date.max(today)).then_some(day)
    };
    // On one day, the needs that cannot move take their units first.
    let rows = pool.demands.iter().enumerate();
    let mut needs: Vec<_> = rows
        .map(|(i, row)| (row.need_date.max(today), plan_day(row), i))
        .collect();
    if needs.iter().all(|(_, later, _)| later.is_none()) {
        return Ok(false);
    }
    needs.sort_unstable();
    let mut open: Vec<_> = pool.demands.iter().map(|row| row.quantity).collect();
    let mut supplies = free_supplies(pool, &mut open)?;
    let mut units = VecDeque::<(NaiveDate, Decimal)>::new();
    // Units of a later supply that an earlier need still waits for.
    let mut missing = Decimal::ZERO;
    let mut moved = false;
    for (day, later, i) in needs {
        while let Some((_, last, quantity)) = supplies.pop_front_if(|row| row.0 <= Some(day)) {
            let late = missing.min(quantity);
            missing = qty::checked_sub(missing, late)?;
            units.push_back((last, qty::checked_sub(quantity, late)?));
        }
        units.retain(|(last, _)| *last >= day);
        let mut need = open[i];
        let mut have = Decimal::ZERO;
        for (_, quantity) in &units {
            have = qty::checked_add(have, *quantity)?;
        }
        let row = &mut pool.demands[i];
        if later.is_some()
            && let Some(details) = &mut row.details
        {
            details.part = Some(RealPart {
                order: None,
                path: String::new(),
                row: RealRow {
                    need_date: row.need_date,
                    early: false,
                    plan_day: later,
                },
            });
        }
        if let Some(later) = later
            && have < need
        {
            row.need_date = later;
            moved = true;
            continue;
        }
        for (_, quantity) in &mut units {
            let take = need.min(*quantity);
            need = qty::checked_sub(need, take)?;
            *quantity = qty::checked_sub(*quantity, take)?;
        }
        missing = qty::checked_add(missing, need)?;
    }
    Ok(moved)
}

/// First day, last day and units of a supply without its reservations.
type FreeUnits = (Option<NaiveDate>, NaiveDate, Decimal);

// Takes the reservations also off the open units of the needs.
fn free_supplies(
    pool: &PoolState<'_>,
    open: &mut [Decimal],
) -> Result<VecDeque<FreeUnits>, PlanError> {
    let mut rows = BTreeMap::new();
    if !pool.allocations.is_empty() {
        for (i, row) in pool.demands.iter().enumerate() {
            rows.extend(row.snapshot().map(|details| (&details.demand, i)));
        }
    }
    let mut reserved = BTreeMap::<&SupplyRef, Decimal>::new();
    for allocation in &pool.allocations {
        let units = reserved.entry(&allocation.supply).or_default();
        *units = qty::checked_add(*units, allocation.open_qty)?;
        if let Some(&i) = rows.get(&allocation.demand) {
            open[i] = qty::checked_sub(open[i], allocation.open_qty)?;
        }
    }
    let mut supplies = Vec::with_capacity(pool.supplies.len());
    for (key, balance) in &pool.supplies {
        // The units of a reservation in stock never serve another need.
        if balance.uncertain || matches!(key, SupplyRef::HardInventory { .. }) {
            continue;
        }
        let taken = reserved.get(key).copied().unwrap_or_default();
        let last = balance.last_usable_date.unwrap_or(NaiveDate::MAX);
        let units = qty::checked_sub(balance.remaining_qty, taken)?;
        supplies.push((balance.netting_date, last, units));
    }
    supplies.sort_unstable();
    Ok(supplies.into())
}

/// Records the firm orders that come too late for the real day of a moved need.
///
/// MRP plans no new order for such a need, so somebody must know that the order is late.
pub(super) fn keep_firm_orders(plan: &mut PlanState<'_>, pool: &PoolState<'_>) {
    for peg in &plan.result.peggings {
        let SupplyRef::External { supply_type, id } = &peg.supply else {
            continue;
        };
        if *supply_type == SupplyType::FirmPlannedOrder
            && peg.pegging_type == PeggingType::Soft
            && let Some(row) = pool.real_rows.get(&peg.requirement_id)
            && row.plan_day.is_some()
            && pool.supplies[&peg.supply].expected_date() > Some(row.need_date)
        {
            plan.kept_firm_orders.insert(id.clone());
        }
    }
}
