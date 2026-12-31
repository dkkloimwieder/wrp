//! Net by immutable material dates. Only the scheduler sees other work.
use super::{
    Lineage, PlanState,
    places::soft_peg,
    soft::Routes,
    state::{PendingDemand, PoolState, SupplyBalance, raise_lot},
};
use crate::{
    CombineStart, EnabledSupply, ItemPlanningPolicy, LotSizingRule, PlanError, PlannedOrderId,
    PlanningSnapshot, PoolNodeKey, ReqId, SupplyRef,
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
        // Requirement IDs carry this order into fixed supply links.
        let key = |row: &PendingDemand<'_>| {
            let prefix = match row.details.as_ref().map(|d| &d.demand) {
                Some(crate::DemandRef::Forecast(_)) => 3,
                Some(
                    crate::DemandRef::SalesOrderLine(_)
                    | crate::DemandRef::SalesOrderLineRelease(_),
                ) => 2,
                _ => 1,
            };
            (row.need_date, prefix == 3, row.priority.1, prefix)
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

/// Returns the last usable day of a lot that expires within the calculation horizon.
fn expiry(s: &SupplyBalance<'_>, horizon: NaiveDate) -> Option<NaiveDate> {
    s.last_usable_date.filter(|last| *last < horizon)
}

/// Returns the arrival minus the tolerance. Stock has no date, and without a tolerance an open
/// order counts from the start.
fn counted_from(s: &SupplyBalance<'_>, tolerance: Option<u32>) -> Option<NaiveDate> {
    s.expected_date().map(|date| {
        tolerance
            .and_then(|days| date.checked_sub_days(chrono::Days::new(days.into())))
            .unwrap_or(NaiveDate::MIN)
    })
}

fn daily(
    plan: &PlanState<'_>,
    pool: &PoolState<'_>,
    tolerance: Option<u32>,
    days: i64,
    anchor: CombineStart,
) -> Result<by_day::Input, PlanError> {
    let mut input = by_day::Input::new(plan.snapshot_date, days, anchor);
    let mut jobs = BTreeMap::new();
    for r in &plan.result.requirements {
        let q = pool.open_qty[&r.id];
        let day = input.days.entry(r.need_date).or_default();
        day.need = add(day.need, q)?;
        // The scheduled date only decides if a lot is still usable.
        let used = pool
            .real_rows
            .get(&r.id)
            .map_or(r.need_date, |row| row.need_date);
        let units = input.uses.entry(used).or_default();
        *units = add(*units, q)?;
        if let Some(job) = pool.rework.inputs.get(&r.id) {
            let total = jobs.entry(job).or_insert(Decimal::ZERO);
            *total = add(*total, q)?;
        }
    }
    let mut total = Decimal::ZERO;
    let mut external = Decimal::ZERO;
    for k in &pool.queue {
        let s = &pool.supplies[k];
        let q = s.remaining_qty;
        total = add(total, q)?;
        if !jobs.contains_key(k) {
            external = add(external, q)?;
        }
        let target = if let Some(last) = expiry(s, plan.calc_horizon_date) {
            input.expiry.entry(last).or_default()
        } else if let Some(start) = counted_from(s, tolerance) {
            &mut input.days.entry(start).or_default().supply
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
    (anchor, tolerance): (CombineStart, Option<u32>),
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

            let anchor = if policy.lot_sizing_rule == LotSizingRule::Poq {
                CombineStart::FirstNeed
            } else {
                anchor
            };
            let mut input = daily(plan, pool, tolerance, days, anchor)?;
            input.safety = safety;
            #[cfg(feature = "test-util")]
            if plan.trace.as_ref().is_some_and(|(n, _)| n == node) {
                input.trace = Some(String::new());
            }
            let start = plan.result.planned_orders.len();
            let lots = input.run(
                plan,
                |plan, first, t| routes.group_window(node, first, t, &plan.rows),
                |plan, peaks, t, first| {
                    let i = plan.result.planned_orders.len();
                    routes.group_lots(plan, pool, node, peaks, t, first)?;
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
    assign(plan, pool, tolerance)
}

// Step B. Stock comes first. Real orders win ties on the material date.
fn assign(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    tolerance: Option<u32>,
) -> Result<(), PlanError> {
    let mut available: Vec<_> = pool
        .queue
        .iter()
        .map(|k| (k.clone(), pool.supplies[k].remaining_qty))
        .collect();
    available.sort_by_key(|(k, _)| {
        let s = &pool.supplies[k];
        let date = match k {
            SupplyRef::Planned(id) => {
                plan.result.planned_orders[id.slot() - plan.result.planned_orders[0].id.slot()]
                    .mrp_due_date
            }
            // The date from which the calculation counts the units of an open order.
            _ if tolerance.is_some() => counted_from(s, tolerance),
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
    // Each link holds the next live balance. The last slot is the head.
    // Bypass exhausted balances even when an earlier one must stay for
    // a different use date or a different rework job.
    let head = available.len();
    let mut next: Vec<_> = (1..=head).chain([0]).collect();
    for i in 0..plan.result.requirements.len() {
        let r = &plan.result.requirements[i];
        let (id, date) = (r.id, r.need_date);
        let mut need = pool.open_qty[&id];
        let mut previous = head;
        while !need.is_zero() && next[previous] != head {
            let current = next[previous];
            let (key, left) = &mut available[current];
            #[cfg(test)]
            costs::VISITS.with(|n| n.set(n.get() + 1));
            if expiry(&pool.supplies[key], plan.calc_horizon_date).is_some_and(|last| {
                last < pool.real_rows.get(&id).map_or(date, |row| row.need_date)
            }) || pool.rework.circular(id, key)
            {
                previous = current;
                continue;
            }
            let take = need.min(*left);
            peg(plan, pool, id, key, take)?;
            *left = sub(*left, take)?;
            need = sub(need, take)?;
            if left.is_zero() {
                next[previous] = next[current];
            }
        }
    }
    pool.queue
        .retain(|k| !pool.supplies[k].remaining_qty.is_zero());
    pool.finish_queue();
    Ok(())
}

#[cfg(test)]
pub(super) mod costs {
    use crate::{
        ExpiringStock, ExtKey, LotSizingRule, PlanError,
        fixture::{SnapshotBuilder, day},
        plan,
    };
    use rust_decimal::Decimal;
    use std::cell::Cell;
    thread_local! {
        pub static MOVES: Cell<usize> = const { Cell::new(0) };
        pub static VISITS: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn alternating_arrivals_do_not_shift_the_queue_per_lot() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("gear");
        let bom = b.bom(&item);
        b.make(&item, &bom, 1);
        b.sale(&item, 1500, 0);
        let mut s = b.build();
        s.calc_horizon_date = day(30);
        s.display_horizon_date = day(20);
        s.policies[0].lot_sizing_rule = LotSizingRule::Foq;
        s.policies[0].fixed_order_qty = Some(3.into());
        let a = &mut s.sources[0];
        a.min_order_qty = 1.into();
        a.max_order_qty = Some(2.into());
        a.lead_time_fixed_days = Some(Decimal::ZERO);
        a.lead_time_per_unit_days = Some(Decimal::ONE);
        // 500 batches of 3 make 500 pairs of 2 and 1 due and released D0, arriving D2 and D1.
        MOVES.set(0);
        let r = plan(&s)?;
        assert_eq!(r.planned_orders.len(), 1000);
        assert!(MOVES.get() <= 1000, "{} shifts", MOVES.get());
        Ok(())
    }

    #[test]
    fn expired_stock_does_not_force_rescans_of_spent_orders() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let item = b.item("gear");
        b.buy(&item, 1);
        b.free_stock(&item, 0);
        for _ in 0..1000 {
            b.sale(&item, 1, 3);
        }
        let mut s = b.build();
        s.calc_horizon_date = day(30);
        s.display_horizon_date = day(20);
        s.sources[0].max_order_qty = Some(1.into());
        s.opening_stock[0].expiring.insert(
            ExtKey("A".into()),
            ExpiringStock {
                free_qty: Decimal::ONE,
                last_usable_date: day(0),
            },
        );
        // Each D3 sale takes one new purchase released D2. The expired unit cannot help.
        VISITS.set(0);
        let r = plan(&s)?;
        assert_eq!(r.peggings.len(), 1000);
        assert!(VISITS.get() <= 2000, "{} visits", VISITS.get());
        Ok(())
    }
}
