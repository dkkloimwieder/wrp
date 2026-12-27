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
    key: (PoolNodeKey, NaiveDate, NaiveDate),
    pub scheduled: NaiveDate,
}
pub(super) type Parents = BTreeMap<EnabledSupply, Parent>;

pub(super) fn parents(snapshot: &PlanningSnapshot) -> Parents {
    let mut parents = Parents::new();
    for s in &snapshot.supplies {
        let (Some(id), Some(scheduled)) = (s.dependent_order(), s.start_date) else {
            continue;
        };
        let Some(crate::MrpDates { start, due }) = s.mrp_dates else {
            continue;
        };
        parents.insert(
            id,
            Parent {
                key: (s.node.clone(), due, start),
                scheduled,
            },
        );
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

// Only a receipt within reach of a retained need or a new lot enters the pool.
fn horizon(
    plan: &PlanState<'_>,
    pool: &mut PoolState<'_>,
    routes: Option<&Routes<'_>>,
    safety: Decimal,
) -> Result<(), PlanError> {
    if pool.beyond_horizon.is_empty() {
        return Ok(());
    }
    let mut free = Decimal::ZERO;
    let mut supply = pool
        .queue
        .iter()
        .chain(&pool.beyond_horizon)
        .map(|k| &pool.supplies[k])
        .peekable();
    let mut needs = BTreeMap::new();
    for row in &plan.result.requirements {
        let date = pool
            .real_rows
            .get(&row.id)
            .map_or(row.need_date, |r| r.need_date);
        if date > plan.calc_horizon_date
            && !matches!(row.enables_supply, Some(EnabledSupply::PlannedOrder(_)))
        {
            continue;
        }
        let q = needs.entry(date).or_insert(Decimal::ZERO);
        *q = add(*q, pool.open_qty[&row.id])?;
    }
    needs.entry(plan.snapshot_date).or_default();
    let mut cutoff = plan.calc_horizon_date;
    for (date, units) in needs {
        while let Some(s) = supply.next_if(|s| s.netting_date <= Some(date)) {
            if s.last_usable_date.is_none_or(|end| end >= date) {
                free = add(free, s.remaining_qty)?;
            }
        }
        if date == plan.snapshot_date && plan.with_capacity && safety > free {
            let gap = sub(safety, free)?;
            pool.refill_receipt_date = routes.and_then(|routes| routes.first_refill(date, gap));
        }
        if date > cutoff && !units.is_zero() {
            cutoff = date;
        }
        if units > free
            && let Some(routes) = routes
            && (plan.with_capacity || routes.group_days() > 0)
            && let Some(day) = routes.first_new_lot(date, sub(units, free)?)
        {
            cutoff = cutoff.max(day);
        }
        free = sub(free, units)?.max(Decimal::ZERO);
    }
    pool.running_cutoff = Some(cutoff);
    Ok(())
}

// A receipt outside the ordinary cutoff can count only for retained inputs
// that it can reach. Keep the unused balance out of the stock projection.
struct Distant {
    key: SupplyRef,
    units: Decimal,
    retained_only: bool,
    reserved: Vec<(NaiveDate, Decimal)>,
}
fn distant(plan: &PlanState<'_>, pool: &PoolState<'_>) -> Result<Vec<Distant>, PlanError> {
    let mut rows = Vec::new();
    let cutoff = pool.running_cutoff.max(pool.refill_receipt_date);
    let mut inputs = pool.future_inputs.iter().peekable();
    let mut used = Decimal::ZERO;
    for key in &pool.beyond_horizon {
        let supply = &pool.supplies[key];
        let mut units = supply.remaining_qty;
        let mut reserved = Vec::new();
        if supply.netting_date > cutoff {
            let mut taken = Decimal::ZERO;
            while let Some(&id) = inputs.peek() {
                let row = &plan.result.requirements[id.slot() - plan.completed.len()];
                if supply.netting_date <= Some(row.need_date) {
                    let take = units.min(sub(pool.open_qty[id], used)?);
                    reserved.push((row.need_date, take));
                    taken = add(taken, take)?;
                    units = sub(units, take)?;
                    used = add(used, take)?;
                    if units.is_zero() {
                        break;
                    }
                }
                inputs.next();
                used = Decimal::ZERO;
            }
            units = taken;
        }
        if !units.is_zero() {
            rows.push(Distant {
                key: key.clone(),
                units,
                reserved,
                retained_only: supply.netting_date > cutoff,
            });
        }
    }
    Ok(rows)
}

fn daily(
    plan: &PlanState<'_>,
    pool: &PoolState<'_>,
    distant: &[Distant],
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
        let day = input.days.entry(date).or_default();
        day.need = add(day.need, q)?;
        if let Some(job) = pool.rework.inputs.get(&r.id) {
            let total = jobs.entry(job).or_insert(Decimal::ZERO);
            *total = add(*total, q)?;
        }
    }
    // A distant receipt covers only its retained inputs.
    for receipt in distant {
        for &(date, units) in &receipt.reserved {
            let day = input.days.entry(date).or_default();
            day.need = sub(day.need, units)?;
        }
    }
    let mut total = Decimal::ZERO;
    let mut external = Decimal::ZERO;
    for (k, q) in pool
        .queue
        .iter()
        .map(|k| (k, pool.supplies[k].remaining_qty))
        .chain(
            distant
                .iter()
                .filter(|s| !s.retained_only)
                .map(|s| (&s.key, s.units)),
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
    horizon(plan, pool, routes, safety)?;
    let distant = distant(plan, pool)?;
    if let Some(routes) = routes {
        if policy.mrp_enabled() {
            let days = if policy.lot_sizing_rule == LotSizingRule::Poq {
                i64::from(policy.period_order_days.unwrap_or(0))
            } else {
                routes.group_days()
            };

            let mut input = daily(plan, pool, &distant, days, anchor)?;
            input.safety = safety;
            input.tolerance = tolerance;
            #[cfg(feature = "test-util")]
            if plan.trace.as_ref().is_some_and(|(n, _)| n == node) {
                input.trace = Some(String::new());
            }
            let start = plan.result.planned_orders.len();
            let lots = input.run(
                |date, units, trigger| {
                    if trigger == TriggerType::SafetyStockRefill {
                        routes.first_refill(date, units)
                    } else {
                        routes.first_new_lot(date, units)
                    }
                },
                |a, b| routes.common_source(a, b),
                |a, b, q, t| {
                    let i = plan.result.planned_orders.len();
                    routes.group_lots(plan, pool, node, a..=b, q, t)?;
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
                    key: (
                        node.clone(),
                        order.mrp_due_date.unwrap_or(plan.snapshot_date),
                        order.mrp_start_date.unwrap_or(order.release_date),
                    ),
                    scheduled: order.release_date,
                },
            );
        }
    }
    assign(plan, pool, distant)
}

// Step B. Stock comes first. Real orders win ties on the material date.
fn assign(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    distant: Vec<Distant>,
) -> Result<(), PlanError> {
    let mut available: Vec<_> = pool
        .queue
        .iter()
        .map(|k| (k.clone(), pool.supplies[k].remaining_qty, false))
        .chain(
            distant
                .iter()
                .map(|s| (s.key.clone(), s.units, s.retained_only)),
        )
        .collect();
    available.sort_by_key(|(k, _, _)| {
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
            s.durable_key,
            k.clone(),
        )
    });
    let mut first = 0;
    for i in 0..plan.result.requirements.len() {
        let r = &plan.result.requirements[i];
        let (id, date) = (r.id, r.need_date);
        let mut need = pool.open_qty[&id];
        for (key, left, restricted) in &mut available[first..] {
            if need.is_zero() {
                break;
            }
            if left.is_zero()
                || (*restricted
                    && (!pool.future_inputs.contains(&id)
                        || pool.supplies[key].netting_date > Some(date)))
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
    for (key, left, restricted) in available {
        if restricted && !left.is_zero() {
            pool.retained_left.push((key, left));
        }
    }
    pool.queue
        .retain(|k| !pool.supplies[k].remaining_qty.is_zero());
    Ok(())
}
