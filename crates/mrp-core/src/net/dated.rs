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
        (a.need_date, a.priority, key(a))
            .cmp(&(b.need_date, b.priority, key(b)))
            .then_with(|| a.key.below_order().cmp(&b.key.below_order()))
            .then_with(|| a.key.compare(&b.key))
            .then_with(|| a.ties().cmp(&b.ties()))
    });
}

#[derive(Clone, Copy)]
struct Need {
    id: Option<ReqId>,
    day: NaiveDate,
    units: Decimal,
}

fn together(first: NaiveDate, day: NaiveDate, days: i64, anchor: CombineStart) -> bool {
    if days == 0 {
        return false;
    }
    match anchor {
        CombineStart::FirstNeed => (day - first).num_days() < days,
        CombineStart::Fixed => {
            let block = |d: NaiveDate| {
                ((d - chrono::DateTime::UNIX_EPOCH.date_naive()).num_days() - 4).div_euclid(days)
            };
            block(first) == block(day)
        }
    }
}

// Count only the portion of expiring stock that can serve the dated demand.
// Safety has first claim today, even before overdue requirements.
fn allowance(
    pool: &PoolState<'_>,
    needs: &[Need],
    keys: &[SupplyRef],
) -> Result<Decimal, PlanError> {
    let mut total = needs
        .iter()
        .try_fold(Decimal::ZERO, |q, n| add(q, n.units))?;
    let mut used = Decimal::ZERO;
    let mut eligible = Decimal::ZERO;
    let mut dates = needs.iter().peekable();
    for key in keys {
        let s = &pool.supplies[key];
        if let Some(last) = s.last_usable_date {
            while let Some(n) = dates.next_if(|n| n.day <= last) {
                eligible = add(eligible, n.units)?;
            }
            used = add(used, s.remaining_qty)?.min(eligible);
        } else {
            total = sub(total, s.remaining_qty)?;
        }
    }
    Ok(sub(total, used)?.max(Decimal::ZERO))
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

// Shortages wait only for the end of their window. Each split starts with
// its own first uncovered need, even when several splits release together.
#[derive(Default)]
struct Group {
    needs: Vec<Need>,
    units: Decimal,
}

impl Group {
    fn flush(
        &mut self,
        plan: &mut PlanState<'_>,
        pool: &mut PoolState<'_>,
        node: &PoolNodeKey,
        routes: &Routes<'_>,
        free: &mut Vec<(SupplyRef, Decimal)>,
        allowed: &mut Decimal,
    ) -> Result<(), PlanError> {
        let Some(first) = self.needs.first() else {
            return Ok(());
        };
        let trigger = if first.id.is_none() {
            TriggerType::SafetyStockRefill
        } else {
            TriggerType::MrpShortage
        };
        let start = plan.result.planned_orders.len();
        routes.dated_lots(
            plan,
            pool,
            node,
            first.day..=self.needs[self.needs.len() - 1].day,
            self.units,
            trigger,
        )?;
        let mut needs = self.needs.drain(..).peekable();
        for i in start..plan.result.planned_orders.len() {
            let order = &mut plan.result.planned_orders[i];
            let due = needs.peek().map_or(plan.places[i].last_need, |n| n.day);
            routes.date_lot(order, due)?;
            let key = SupplyRef::Planned(order.id);
            let mut left = order.quantity;
            *allowed = sub(*allowed, left)?.max(Decimal::ZERO);
            while let Some(n) = needs.peek_mut() {
                let units = left.min(n.units);
                if let Some(id) = n.id {
                    peg(plan, pool, id, &key, units)?;
                }
                left = sub(left, units)?;
                n.units = sub(n.units, units)?;
                if n.units.is_zero() {
                    needs.next();
                }
                if left.is_zero() {
                    break;
                }
            }
            if left > Decimal::ZERO {
                free.push((key, left));
            }
        }
        if needs.next().is_some() {
            return Err(crate::error::internal_invariant(
                "lot sizes must cover the full shortage",
            ));
        }
        self.units = Decimal::ZERO;
        Ok(())
    }
}

pub(super) fn run(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    node: &PoolNodeKey,
    policy: &ItemPlanningPolicy,
    routes: Option<&Routes<'_>>,
    common: bool,
    anchor: CombineStart,
) -> Result<(), PlanError> {
    let mut needs = Vec::new();
    if common && policy.safety_stock_qty > Decimal::ZERO && policy.mrp_enabled() {
        needs.push(Need {
            id: None,
            day: plan.snapshot_date,
            units: policy.safety_stock_qty,
        });
    }
    needs.extend(
        plan.result
            .requirements
            .iter()
            .map(|r| Need {
                id: Some(r.id),
                day: r.need_date,
                units: pool.open_qty[&r.id],
            })
            .filter(|n| !n.units.is_zero()),
    );
    let mut keys: Vec<_> = pool
        .queue
        .iter()
        .chain(&pool.beyond_horizon)
        .cloned()
        .collect();
    let due = |key: &SupplyRef| {
        let s = &pool.supplies[key];
        s.receipt
            .and_then(|r| r.mrp_dates.map(|d| d.due).or(r.available_date))
            .or(s.netting_date)
    };
    keys.sort_by_key(|key| {
        let s = &pool.supplies[key];
        (
            due(key),
            s.last_usable_date.unwrap_or(NaiveDate::MAX),
            s.durable_key,
            key.clone(),
        )
    });
    let mut allowed = allowance(pool, &needs, &keys)?;
    let mut dates: BTreeMap<_, _> = keys.iter().map(|key| (key.clone(), due(key))).collect();
    let mut balances: BTreeMap<_, _> = keys
        .iter()
        .map(|k| (k.clone(), pool.supplies[k].remaining_qty))
        .collect();
    let mut real = BTreeMap::new();
    let mut reserved = Vec::new();
    let mut group = Group::default();
    let days = if policy.lot_sizing_rule == LotSizingRule::Poq {
        i64::from(policy.period_order_days.unwrap_or(0))
    } else {
        routes.map_or(0, Routes::group_days)
    };
    let replenish = routes.filter(|_| policy.mrp_enabled());
    let mut surplus = Vec::new();
    for mut n in needs {
        if let Some(routes) = replenish
            && let Some(first) = group.needs.first()
            && (first.id.is_none()
                || !together(first.day, n.day, days, anchor)
                || (anchor == CombineStart::FirstNeed
                    && first.day < plan.snapshot_date
                    && first.day != n.day)
                || !routes.common_source(first.day, n.day))
        {
            group.flush(plan, pool, node, routes, &mut surplus, &mut allowed)?;
            for (key, units) in surplus.drain(..) {
                let SupplyRef::Planned(id) = key else {
                    continue;
                };
                let i = id.slot() - plan.result.planned_orders[0].id.slot();
                dates.insert(key.clone(), plan.result.planned_orders[i].mrp_due_date);
                balances.insert(key.clone(), units);
                let pos = keys.partition_point(|k| dates[k] <= dates[&key]);
                keys.insert(pos, key);
            }
        }
        for key in &keys {
            if n.units.is_zero() {
                break;
            }
            let left = balances
                .get_mut(key)
                .ok_or_else(|| crate::error::internal_invariant("a queued supply has a balance"))?;
            if left.is_zero()
                || pool.supplies[key]
                    .last_usable_date
                    .is_some_and(|last| last < n.day)
                || n.id.is_some_and(|id| pool.rework.circular(id, key))
            {
                continue;
            }
            if dates[key] > Some(n.day)
                && let Some(routes) = replenish
            {
                let gap = sub(allowed, group.units)?.max(Decimal::ZERO).min(n.units);
                if gap > Decimal::ZERO
                    && routes
                        .first_new_lot(plan.snapshot_date, gap)
                        .is_some_and(|day| {
                            day <= n.day || Some(day) < pool.supplies[key].expected_date()
                        })
                {
                    group.needs.push(Need { units: gap, ..n });
                    group.units = add(group.units, gap)?;
                    n.units = sub(n.units, gap)?;
                    if n.units.is_zero() {
                        break;
                    }
                }
            }
            let units = n.units.min(*left);
            *left = sub(*left, units)?;
            n.units = sub(n.units, units)?;
            if let Some(id) = n.id {
                if matches!(key, SupplyRef::Planned(_)) || !pool.rework.inputs.is_empty() {
                    peg(plan, pool, id, key, units)?;
                } else {
                    let share = real.entry((id, n.day)).or_insert(Decimal::ZERO);
                    *share = add(*share, units)?;
                }
            } else if policy.safety_stock_policy == crate::SafetyStockPolicy::Hard {
                // A soft floor gets what remains after real needs take the earliest supply.
                reserved.push((key.clone(), units));
                let s = pool.supplies.get_mut(key).ok_or_else(|| {
                    crate::error::internal_invariant("a queued supply has a balance")
                })?;
                s.remaining_qty = sub(s.remaining_qty, units)?;
            }
        }
        if n.units > Decimal::ZERO && replenish.is_some() {
            // No usable supply remains. A rework job can count in the total
            // without being able to supply its own input.
            group.units = add(group.units, n.units)?;
            group.needs.push(n);
        }
    }
    if let Some(routes) = replenish {
        group.flush(plan, pool, node, routes, &mut surplus, &mut allowed)?;
    }
    keys.retain(|key| !matches!(key, SupplyRef::Planned(_)));
    keys.sort_by_key(|k| {
        let s = &pool.supplies[k];
        (
            s.expected_date(),
            s.last_usable_date.unwrap_or(NaiveDate::MAX),
            s.durable_key,
            k.clone(),
        )
    });
    for ((id, day), mut units) in real {
        for key in &keys {
            let s = &pool.supplies[key];
            if s.remaining_qty.is_zero() || s.last_usable_date.is_some_and(|last| last < day) {
                continue;
            }
            let take = units.min(s.remaining_qty);
            peg(plan, pool, id, key, take)?;
            units = sub(units, take)?;
            if units.is_zero() {
                break;
            }
        }
        if !units.is_zero() {
            return Err(crate::error::internal_invariant(
                "real supply must cover its netted share",
            ));
        }
    }
    if let (Some(routes), Some(parents)) = (routes, &mut plan.parents) {
        for order in &mut plan.result.planned_orders {
            if order.mrp_due_date.is_none() {
                routes.date_lot(order, plan.snapshot_date)?;
            }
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
    for (key, units) in reserved {
        let s = pool
            .supplies
            .get_mut(&key)
            .ok_or_else(|| crate::error::internal_invariant("a floor reservation has a supply"))?;
        s.remaining_qty = add(s.remaining_qty, units)?;
    }
    pool.remove_spent_lots(1);
    Ok(())
}
