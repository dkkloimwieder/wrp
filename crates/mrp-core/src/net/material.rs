//! Net by immutable material dates. Only the scheduler sees other work.
use super::{
    Lineage, PlanState,
    places::soft_peg,
    soft::Routes,
    state::{PendingDemand, PoolState, raise_lot},
};
use crate::{
    CombineStart, EnabledSupply, ItemPlanningPolicy, LotSizingRule, PlanError, PlannedOrderId,
    PlanningSnapshot, PoolNodeKey, ReqId, SupplyRef, TriggerType,
    qty::{checked_add as add, checked_sub as sub},
};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::collections::BTreeMap;

#[derive(Debug)]
pub(super) struct Parent {
    start: NaiveDate,
    pub scheduled: NaiveDate,
}
pub(super) type Parents = BTreeMap<EnabledSupply, Parent>;

pub(super) fn parents(snapshot: &PlanningSnapshot) -> Parents {
    let mut parents = Parents::new();
    for s in &snapshot.supplies {
        let (Some(id), Some(scheduled)) = (s.dependent_order(), s.start_date) else {
            continue;
        };
        let Some(crate::MrpDates { start, .. }) = s.mrp_dates else {
            continue;
        };
        parents.insert(id, Parent { start, scheduled });
    }
    parents
}

fn parent<'a>(row: &PendingDemand<'_>, parents: &'a Parents) -> Option<&'a Parent> {
    match row.key {
        Lineage::Planned(id, _) => {
            parents.get(&EnabledSupply::PlannedOrder(PlannedOrderId(id.get())))
        }
        _ => parents.get(row.details.as_ref()?.enables_supply.as_ref()?),
    }
}
pub(super) fn sort(pool: &mut PoolState<'_>, parents: &Parents) {
    for row in &mut pool.demands {
        if let Some(p) = parent(row, parents) {
            row.need_date = p.start;
        }
    }
    pool.demands.sort_unstable_by(|a, b| {
        // Snapshot fixtures can omit the text prefix. Keep the same order
        // as forecast:, order: and sale: even for an empty key.
        let key = |row: &PendingDemand<'_>| {
            let prefix = match row.details.as_ref().map(|d| &d.demand) {
                Some(crate::DemandRef::Forecast(_)) => 0,
                Some(
                    crate::DemandRef::SalesOrderLine(_)
                    | crate::DemandRef::SalesOrderLineRelease(_),
                ) => 2,
                _ => 1,
            };
            (row.need_date, row.priority.1, prefix)
        };
        key(a)
            .cmp(&key(b))
            .then_with(|| a.key.compare(&b.key))
            .then_with(|| a.ties().cmp(&b.ties()))
    });
}

fn peg(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    id: ReqId,
    key: &SupplyRef,
    units: Decimal,
) -> Result<(), PlanError> {
    let s = pool
        .supplies
        .get_mut(key)
        .ok_or_else(|| crate::error::internal_invariant("a queued supply has a balance"))?;
    s.remaining_qty = sub(s.remaining_qty, units)?;
    pool.open_qty.insert(id, sub(pool.open_qty[&id], units)?);
    let mut peg = soft_peg(id, key.clone(), s.expected_date(), units);
    peg.late = peg
        .effective_avail_date
        .is_some_and(|d| d > plan.result.requirements[id.slot() - plan.completed.len()].need_date);
    plan.result.peggings.push(peg);
    if let SupplyRef::Planned(lot) = key {
        raise_lot(
            &mut pool.planned_order_priority,
            *lot,
            pool.requirement_priority[&id],
        );
        if pool.future_inputs.contains(&id) {
            plan.retained_orders
                .insert(EnabledSupply::PlannedOrder(*lot));
        }
    }
    if matches!(
        key,
        SupplyRef::External {
            supply_type: crate::SupplyType::FirmPlannedOrder,
            ..
        }
    ) {
        let row = &plan.result.requirements[id.slot() - plan.completed.len()];
        if row.enables_supply.is_some() {
            plan.firm_needs.insert(id, row.need_date);
        }
    }
    pool.rework.record(id, key);
    Ok(())
}

mod by_day;
pub(super) use by_day::Peak;

// Peg restricted receipts before ordinary netting. Only the retained
// inputs they reach can use them, so no other need loses these units.
fn restricted(plan: &mut PlanState<'_>, pool: &mut PoolState<'_>) -> Result<(), PlanError> {
    let inputs: Vec<_> = pool.future_inputs.iter().copied().collect();
    for i in 0..pool.beyond_horizon.len() {
        let key = pool.beyond_horizon[i].clone();
        if pool.supplies[&key].netting_date <= pool.running_cutoff {
            continue;
        }
        for &id in &inputs {
            let supply = &pool.supplies[&key];
            if supply.remaining_qty.is_zero() {
                break;
            }
            let row = &plan.result.requirements[id.slot() - plan.completed.len()];
            if supply.expected_date() > Some(row.need_date) || pool.rework.circular(id, &key) {
                continue;
            }
            let take = supply.remaining_qty.min(pool.open_qty[&id]);
            if !take.is_zero() {
                peg(plan, pool, id, &key, take)?;
            }
        }
    }
    Ok(())
}

fn daily(
    plan: &PlanState<'_>,
    pool: &PoolState<'_>,
    ordinary_only: bool,
    days: i64,
    anchor: CombineStart,
) -> Result<by_day::Input, PlanError> {
    let mut input = by_day::Input::new(plan.snapshot_date, days, anchor);
    let mut jobs = BTreeMap::new();
    let expiring = pool
        .queue
        .iter()
        .any(|k| pool.supplies[k].last_usable_date.is_some());
    for r in &plan.result.requirements {
        let q = pool.open_qty[&r.id];
        let date = if expiring {
            pool.real_rows
                .get(&r.id)
                .map_or(r.need_date, |row| row.need_date)
        } else {
            r.need_date
        };
        if ordinary_only
            && date > plan.calc_horizon_date
            && !matches!(r.enables_supply, Some(EnabledSupply::PlannedOrder(_)))
        {
            continue;
        }
        if ordinary_only && !q.is_zero() {
            input.cutoff = input.cutoff.max(Some(date));
        }
        let day = input.days.entry(date).or_default();
        day.need = add(day.need, q)?;
        day.members += usize::from(!q.is_zero());
        if let Some(job) = pool.rework.inputs.get(&r.id) {
            let total = jobs.entry(job).or_insert(Decimal::ZERO);
            *total = add(*total, q)?;
        }
    }
    let mut total = Decimal::ZERO;
    let mut external = Decimal::ZERO;
    for (k, q) in pool
        .queue
        .iter()
        .map(|k| (k, pool.supplies[k].remaining_qty))
        .chain(
            pool.beyond_horizon
                .iter()
                .filter(|k| ordinary_only || pool.supplies[*k].netting_date <= pool.running_cutoff)
                .map(|k| (k, pool.supplies[k].remaining_qty)),
        )
    {
        let s = &pool.supplies[k];
        total = add(total, q)?;
        if !jobs.contains_key(k) {
            external = add(external, q)?;
        }
        let target = if let Some(last) = s.last_usable_date {
            input.expiry.entry(last).or_default()
        } else if let Some(date) = s
            .receipt
            .and_then(crate::SupplyOccurrence::material_due)
            .or(s.netting_date)
        {
            let day = input.days.entry(date).or_default();
            if s.receipt.is_some() {
                day.open = add(day.open, q)?;
            }
            &mut day.supply
        } else {
            &mut input.stock
        };
        *target = add(*target, q)?;
    }
    // At least one job must be able to start without any rework output.
    if let Some(first) = jobs.values().min() {
        input.rework = sub(*first, external)?.max(Decimal::ZERO);
    }
    for (key, q) in jobs {
        let own = pool
            .supplies
            .get(key)
            .map_or(Decimal::ZERO, |s| s.remaining_qty);
        input.rework = input.rework.max(sub(q, sub(total, own)?)?);
    }
    Ok(input)
}

pub(super) fn run(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    node: &PoolNodeKey,
    policy: &ItemPlanningPolicy,
    routes: Option<&Routes<'_>>,
    common: bool,
    (anchor, tolerance): (CombineStart, u32),
) -> Result<(), PlanError> {
    let safety = if common && policy.mrp_enabled() {
        policy.safety_stock_qty
    } else {
        Decimal::ZERO
    };
    let arrival = |date, units, trigger| {
        let routes = routes?;
        if trigger == TriggerType::SafetyStockRefill {
            routes.first_refill(date, units)
        } else {
            routes.first_new_lot(date, units)
        }
    };
    if !pool.beyond_horizon.is_empty() {
        // Only ordinary shortages can extend the shared pool. Use Step A
        // with every candidate visible to discover how far its searches reach.
        if let Some(routes) = routes
            && policy.mrp_enabled()
            && (plan.with_capacity || routes.group_days() > 0)
        {
            let mut probe = daily(plan, pool, true, 0, anchor)?;
            probe.cutoff = probe.cutoff.max(Some(plan.calc_horizon_date));
            // Without capacity only a shortage of material extends the
            // shared cutoff. The floor can still use receipts inside it.
            if plan.with_capacity {
                probe.safety = safety;
            }
            probe.tolerance = tolerance;
            probe.run(arrival, |_, _| true, |peaks, _, _| Ok(vec![peaks[0].units]))?;
            pool.running_cutoff = probe.cutoff;
        }
        restricted(plan, pool)?;
    }
    if let Some(routes) = routes {
        if policy.mrp_enabled() {
            let days = if policy.lot_sizing_rule == LotSizingRule::Poq {
                i64::from(policy.period_order_days.unwrap_or(0))
            } else {
                routes.group_days()
            };

            let anchor = if policy.lot_sizing_rule == LotSizingRule::Poq {
                CombineStart::FirstNeed
            } else {
                anchor
            };
            let mut input = daily(plan, pool, false, days, anchor)?;
            input.safety = safety;
            input.tolerance = tolerance;
            #[cfg(feature = "test-util")]
            if plan.trace.as_ref().is_some_and(|(n, _)| n == node) {
                input.trace = Some(String::new());
            }
            let start = plan.result.planned_orders.len();
            let lots = input.run(
                arrival,
                |a, b| routes.common_source(a, b),
                |peaks, members, t| {
                    let i = plan.result.planned_orders.len();
                    routes.group_lots(plan, pool, node, peaks, members, t)?;
                    Ok(plan.result.planned_orders[i..]
                        .iter()
                        .map(|o| o.quantity)
                        .collect())
                },
            )?;
            #[cfg(feature = "test-util")]
            if let (Some(text), Some((_, out))) = (input.trace, &mut plan.trace) {
                out.push_str(&text);
            }
            for (lot, o) in lots.iter().zip(&mut plan.result.planned_orders[start..]) {
                debug_assert_eq!((lot.units, lot.trigger), (o.quantity, o.trigger_type));
                debug_assert!(lot.group <= lot.due);
                routes.date_lot(o, lot.due)?;
            }
        }
        for order in &mut plan.result.planned_orders {
            if order.mrp_due_date.is_none() {
                routes.date_lot(order, plan.snapshot_date)?;
            }
            plan.parents.insert(
                EnabledSupply::PlannedOrder(order.id),
                Parent {
                    start: order.mrp_start_date.unwrap_or(order.release_date),
                    scheduled: order.release_date,
                },
            );
        }
    }
    assign(plan, pool)
}

// Step B. Stock comes first. Real orders win ties on the material date.
fn assign(plan: &mut PlanState<'_>, pool: &mut PoolState<'_>) -> Result<(), PlanError> {
    let mut available: Vec<_> = pool
        .queue
        .iter()
        .chain(pool.distant_floor_supply().map(|(k, _)| k))
        .map(|k| (k.clone(), pool.supplies[k].remaining_qty))
        .collect();
    available.sort_by_key(|(k, _)| {
        let s = &pool.supplies[k];
        let date = match k {
            SupplyRef::Planned(id) => {
                plan.result.planned_orders[id.slot() - plan.result.planned_orders[0].id.slot()]
                    .mrp_due_date
            }
            _ => s
                .receipt
                .and_then(crate::SupplyOccurrence::material_due)
                .or(s.netting_date),
        };
        (
            date,
            matches!(k, SupplyRef::Planned(_)),
            s.last_usable_date.unwrap_or(NaiveDate::MAX),
            s.expected_date(),
            s.durable_key,
            k.clone(),
        )
    });
    let mut first = 0;
    for i in 0..plan.result.requirements.len() {
        let r = &plan.result.requirements[i];
        let (id, date) = (r.id, r.need_date);
        let mut need = pool.open_qty[&id];
        for (key, left) in &mut available[first..] {
            if need.is_zero() {
                break;
            }
            if left.is_zero()
                || pool.supplies[key].last_usable_date.is_some_and(|last| {
                    last < pool.real_rows.get(&id).map_or(date, |row| row.need_date)
                })
                || pool.rework.circular(id, key)
            {
                continue;
            }
            let take = need.min(*left);
            peg(plan, pool, id, key, take)?;
            *left = sub(*left, take)?;
            need = sub(need, take)?;
        }
        while first < available.len() && available[first].1.is_zero() {
            first += 1;
        }
    }
    pool.queue
        .retain(|k| !pool.supplies[k].remaining_qty.is_zero());
    Ok(())
}
