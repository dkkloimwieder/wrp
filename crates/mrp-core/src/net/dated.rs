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
    key: (PoolNodeKey, NaiveDate, NaiveDate, Decimal),
    pub scheduled: NaiveDate,
}
pub(super) type Parents = BTreeMap<EnabledSupply, Parent>;

pub(super) fn parents(snapshot: &PlanningSnapshot) -> Result<Option<Parents>, PlanError> {
    if snapshot.netting.present() {
        return Ok(None);
    }
    let mut parents = Parents::new();
    for s in &snapshot.supplies {
        let (Some(id), Some(scheduled)) = (s.dependent_order(), s.start_date) else {
            continue;
        };
        let start = s.mrp_dates.map_or(scheduled, |d| d.start);
        let due = s
            .mrp_dates
            .map(|d| d.due)
            .or(s.available_date)
            .unwrap_or(start);
        let units = match s.start_qty {
            Some(q) => q,
            None => add(add(s.remaining_qty, s.received_qty)?, s.withheld_qty)?,
        };
        parents.insert(
            id,
            Parent {
                key: (s.node.clone(), due, start, units),
                scheduled,
            },
        );
    }
    Ok(Some(parents))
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
            row.need_date = p.key.2;
        }
    }
    pool.demands.sort_unstable_by(|a, b| {
        let key = |row: &PendingDemand<'_>| {
            parent(row, parents).map(|p| {
                let planned = matches!(row.key, Lineage::Planned(..))
                    || row.details.as_ref().is_some_and(|d| {
                        matches!(d.enables_supply, Some(EnabledSupply::PlannedOrder(_)))
                    });
                (&p.key, planned)
            })
        };
        (a.need_date, key(a))
            .cmp(&(b.need_date, key(b)))
            .then_with(|| a.key.below_order().cmp(&b.key.below_order()))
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
    plan.result
        .peggings
        .push(soft_peg(id, key.clone(), s.expected_date(), units));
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
    if let SupplyRef::External {
        supply_type: crate::SupplyType::FirmPlannedOrder,
        id,
    } = key
    {
        plan.kept_firm_orders.insert(id.clone());
    }
    pool.rework.record(id, key);
    Ok(())
}

mod by_day;

fn daily(
    plan: &PlanState<'_>,
    pool: &PoolState<'_>,
    days: i64,
    anchor: CombineStart,
) -> Result<by_day::Input, PlanError> {
    let mut input = by_day::Input::new(plan.snapshot_date, days, anchor);
    let mut jobs = BTreeMap::new();
    for r in &plan.result.requirements {
        let q = pool.open_qty[&r.id];
        let day = input.days.entry(r.need_date).or_default();
        day.need = add(day.need, q)?;
        if let Some(job) = pool.rework.inputs.get(&r.id) {
            let total = jobs.entry(job).or_insert(Decimal::ZERO);
            *total = add(*total, q)?;
        }
    }
    let mut total = Decimal::ZERO;
    let mut external = Decimal::ZERO;
    for k in pool.queue.iter().chain(&pool.beyond_horizon) {
        let s = &pool.supplies[k];
        let q = s.remaining_qty;
        total = add(total, q)?;
        if !jobs.contains_key(k) {
            external = add(external, q)?;
        }
        let target = if let Some(last) = s.last_usable_date {
            input.expiry.entry(last).or_default()
        } else if let Some(date) = s
            .receipt
            .and_then(|r| r.mrp_dates.map(|d| d.due).or(r.available_date))
            .or(s.netting_date)
        {
            let day = input.days.entry(date).or_default();
            if s.receipt.is_some_and(|r| r.mrp_dates.is_some()) {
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
    if let Some(routes) = routes {
        if policy.mrp_enabled() {
            let days = if policy.lot_sizing_rule == LotSizingRule::Poq {
                i64::from(policy.period_order_days.unwrap_or(0))
            } else {
                routes.group_days()
            };
            let mut input = daily(plan, pool, days, anchor)?;
            input.safety = safety;
            input.tolerance = tolerance;
            #[cfg(feature = "test-util")]
            if plan.trace.as_ref().is_some_and(|(n, _)| n == node) {
                input.trace = Some(String::new());
            }
            let start = plan.result.planned_orders.len();
            let lots = input.run(
                |a, b| routes.common_source(a, b),
                |a, b, q, t| {
                    let i = plan.result.planned_orders.len();
                    routes.dated_lots(plan, pool, node, a..=b, q, t)?;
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
            if let Some(parents) = &mut plan.parents {
                parents.insert(
                    EnabledSupply::PlannedOrder(order.id),
                    Parent {
                        key: (
                            node.clone(),
                            order.mrp_due_date.unwrap_or(plan.snapshot_date),
                            order.mrp_start_date.unwrap_or(order.release_date),
                            order.start_qty,
                        ),
                        scheduled: order.release_date,
                    },
                );
            }
        }
    }
    assign(plan, pool, safety)
}

// Step B. Stock comes first. Real orders win ties on the material date.
fn assign(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    mut floor: Decimal,
) -> Result<(), PlanError> {
    let mut keys: Vec<_> = pool
        .queue
        .iter()
        .chain(&pool.beyond_horizon)
        .cloned()
        .collect();
    keys.sort_by_key(|k| {
        let s = &pool.supplies[k];
        let date = match k {
            SupplyRef::Planned(id) => {
                plan.result.planned_orders[id.slot() - plan.result.planned_orders[0].id.slot()]
                    .mrp_due_date
            }
            _ => s
                .receipt
                .and_then(|r| r.mrp_dates.map(|d| d.due).or(r.available_date))
                .or(s.netting_date),
        };
        (
            date,
            matches!(k, SupplyRef::Planned(_)),
            s.last_usable_date.unwrap_or(NaiveDate::MAX),
            s.durable_key,
            k.clone(),
        )
    });
    let mut available = Vec::new();
    for k in keys {
        let left = pool.supplies[&k].remaining_qty;
        let keep = floor.min(left);
        floor = sub(floor, keep)?;
        if left > keep {
            available.push((k, sub(left, keep)?));
        }
    }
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
                || pool.supplies[key]
                    .last_usable_date
                    .is_some_and(|last| last < date)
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
    pool.remove_spent_lots(1);
    Ok(())
}
