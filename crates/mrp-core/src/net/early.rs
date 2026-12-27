//! Real orders with a history: their needs, their groups and their early goods.
//!
//! Early goods are in stock before the plan counted on them, and early parts left the
//! stock before the plan took them. Netting puts both back on their plan dates. The
//! rows for this never reach the output. [settle] then gives the real stock to the
//! needs that count on early goods.

use std::collections::{BTreeMap, VecDeque};

use chrono::{Days, NaiveDate};
use rust_decimal::Decimal;

use super::{
    Lineage, PlanState, lineage,
    places::{Place, merge_pegs, soft_peg},
    state::{
        DemandRank, Details, PendingDemand, PendingNodes, PoolState, RealGroup, RealPart, RealRow,
        SupplyBalance, pool_mut,
    },
};
use crate::{
    ActionTarget, DemandOccurrence, DemandRef, EnabledSupply, ExtKey, ItemPlanningPolicy,
    PastOrder, PlanError, PlanningSnapshot, PoolNodeKey, ReqId, SupplyRef, SupplyType, TriggerType,
    qty,
};

/// Orders of earlier plans by their keys in the snapshot.
#[derive(Default)]
pub(super) struct History<'a> {
    snapshot_date: Option<NaiveDate>,
    orders: BTreeMap<&'a SupplyRef, &'a PastOrder>,
    groups: Vec<(&'a PoolNodeKey, RealGroup)>,
}

/// Returns the place of a real order in the group of its planned lot.
pub(super) fn place(order: &PastOrder) -> Place {
    let origin = &order.origin;
    Place {
        first_day: origin.group.first_day,
        last_need: origin.group.first_day,
        trigger_type: origin.group.trigger_type,
        number: origin.number,
        plan_date: origin.plan_date,
    }
}

// Supply type and ID of a row that only netting sees. No real receipt has this type.
fn early_key(order: &SupplyRef) -> SupplyRef {
    SupplyRef::External {
        supply_type: SupplyType::Inventory,
        id: ExtKey(format!("early {order:?}")),
    }
}

impl<'a> History<'a> {
    pub(super) fn new(snapshot: &'a PlanningSnapshot) -> Self {
        let Some(history) = &snapshot.history else {
            return Self::default();
        };
        let policies: BTreeMap<_, _> = snapshot
            .policies
            .iter()
            .map(|p| ((&p.item_id, &p.site_location_id), p))
            .collect();
        let combined = |policy: &&ItemPlanningPolicy| policy.combine_days.max(1);
        let groups = history
            .groups
            .iter()
            .filter(|row| row.group.trigger_type == TriggerType::MrpShortage)
            .map(|row| {
                let first_day = row.group.first_day;
                let policy = policies.get(&(&row.node.item_id, &row.node.site_location_id));
                let days = policy.map_or(1, combined);
                let served_until = row
                    .group
                    .end
                    .or_else(|| first_day.checked_add_days(Days::new(days.into())))
                    .unwrap_or(NaiveDate::MAX);
                let group = RealGroup {
                    first_day,
                    end: row.group.end,
                    served_until,
                };
                (&row.node, group)
            })
            .collect();
        Self {
            snapshot_date: Some(snapshot.snapshot_date),
            orders: history
                .orders
                .iter()
                .map(|row| (&row.supply, row))
                .collect(),
            groups,
        }
    }

    pub(super) fn order(&self, supply: &SupplyRef) -> Option<&'a PastOrder> {
        self.orders.get(supply).copied()
    }

    /// Returns a need of the snapshot on the date on which the plan first saw it.
    pub(super) fn demand(&self, row: &DemandOccurrence) -> PendingDemand<'a> {
        let key = match &row.enables_supply {
            _ if self.orders.is_empty() => None,
            Some(EnabledSupply::WorkOrder(id)) => Some((SupplyType::WorkOrder, id)),
            Some(EnabledSupply::TransferAwaitingDispatch(id)) => {
                Some((SupplyType::TransferAwaitingDispatch, id))
            }
            _ => None,
        };
        let order = key.and_then(|(supply_type, id)| {
            let id = id.clone();
            self.order(&SupplyRef::External { supply_type, id })
        });
        let mut pending = PendingDemand::from(row.clone());
        let Some(order) = order else {
            return pending;
        };
        let part = order
            .open_parts
            .iter()
            .find(|part| part.demand == row.demand);
        let row = RealRow {
            need_date: row.need_date,
            early: false,
        };
        pending.need_date = order.origin.plan_release;
        pending.priority = priority(order);
        if let Some(details) = &mut pending.details {
            details.part = Some(RealPart {
                order: Some(order),
                path: part.map_or_else(String::new, |p| lineage::part_path(&p.line_path)),
                row,
            });
        }
        pending
    }

    /// Adds the early goods, the early parts and the groups to their pools.
    pub(super) fn add_early_goods(&self, pending: &mut PendingNodes<'a>) -> Result<(), PlanError> {
        for &(node, group) in &self.groups {
            if let Some(pool) = pool_mut(pending, node) {
                pool.groups.push(group);
            }
        }
        for pool in pending.values_mut().flat_map(|pools| pools.values_mut()) {
            pool.groups.sort_unstable();
            pool.groups.dedup();
        }
        let mut changes = BTreeMap::<&PoolNodeKey, (Decimal, Decimal)>::new();
        for (supply, order) in &self.orders {
            let group = order.origin.group;
            if let Some(pool) = pool_mut(pending, &order.node) {
                let key = (group.first_day, group.trigger_type);
                let numbers = pool.numbers.entry(key).or_default();
                numbers.insert(order.origin.number);
                if group.trigger_type == TriggerType::MrpShortage {
                    let open = pool
                        .supplies
                        .get(*supply)
                        .and_then(|balance| balance.receipt);
                    let open = open.map_or(Decimal::ZERO, |receipt| receipt.remaining_qty);
                    let units = qty::checked_add(open, order.early_units)?;
                    pool.real_units.push((order.origin.plan_date, units));
                }
                if !order.early_units.is_zero() {
                    let balance = SupplyBalance {
                        remaining_qty: order.early_units,
                        netting_date: Some(order.origin.plan_date),
                        place: Some(place(order)),
                        early: true,
                        ..Default::default()
                    };
                    pool.supplies.insert(early_key(supply), balance);
                    let units = &mut changes.entry(&order.node).or_default().1;
                    *units = qty::checked_add(*units, order.early_units)?;
                }
            }
            for part in &order.early_parts {
                let Some(pool) = pool_mut(pending, &part.node) else {
                    continue;
                };
                let path = lineage::part_path(&part.line_path);
                let id = ExtKey(format!("early {supply:?}{path}"));
                let need = RealPart {
                    order: Some(order),
                    path,
                    row: RealRow {
                        need_date: order.release_date,
                        early: true,
                    },
                };
                let mut row = early_need(id, order.origin.plan_release, part.quantity, need);
                row.priority = priority(order);
                pool.demands.push(row);
                let units = &mut changes.entry(&part.node).or_default().0;
                *units = qty::checked_add(*units, part.quantity)?;
            }
        }
        let Some(today) = self.snapshot_date else {
            return Ok(());
        };
        for (node, (parts, units)) in changes {
            let Some(pool) = pool_mut(pending, node) else {
                continue;
            };
            let key = SupplyRef::AggregatedInventory(node.clone());
            let stock = pool.supplies.entry(key).or_default();
            pool.early_stock = Some(stock.remaining_qty);
            let total = qty::checked_add(stock.remaining_qty, parts)?;
            stock.remaining_qty = qty::checked_sub(total, units.min(total))?;
            if units > total {
                // Another need already took units that count only later. They are missing now.
                let missing = RealPart {
                    order: None,
                    path: String::new(),
                    row: RealRow {
                        need_date: today,
                        early: true,
                    },
                };
                let id = ExtKey("early goods".to_owned());
                let missing = early_need(id, today, qty::checked_sub(units, total)?, missing);
                pool.demands.push(missing);
            }
        }
        Ok(())
    }
}

fn priority(order: &PastOrder) -> super::state::Priority {
    let rank = if order.origin.refill_rank {
        DemandRank::SafetyStockRefill
    } else {
        DemandRank::Regular
    };
    (order.origin.priority, rank)
}

// The demand type is one that the buffer, the forecast and the messages never read as a sale.
fn early_need<'a>(
    id: ExtKey,
    need_date: NaiveDate,
    quantity: Decimal,
    part: RealPart<'a>,
) -> PendingDemand<'a> {
    PendingDemand {
        need_date,
        priority: (0, DemandRank::Regular),
        quantity,
        key: Lineage::text(String::new()),
        details: Some(Box::new(Details {
            demand: DemandRef::WorkOrderOperationLine(id),
            fulfilled_qty: Decimal::ZERO,
            enables_supply: None,
            line: None,
            phantom_parent: None,
            basis: None,
            part: Some(part),
        })),
    }
}

/// Returns early units to the stock if no need from their plan date on uses them.
///
/// Go back from the last date. Open orders take their needs before early units, and
/// the safety stock is one more need. A refill keeps its units.
///
/// An open order can also come earlier than planned. Its units without a need then count
/// from the expected date. [join_parts] gives them back to the order.
pub(super) fn free_unused(
    plan: &PlanState<'_>,
    pool: &mut PoolState<'_>,
    node: &PoolNodeKey,
    safety_stock_qty: Decimal,
) -> Result<(), PlanError> {
    if !pool.supplies.values().any(|row| row.early || row.ahead) {
        return Ok(());
    }
    let mut needs: Vec<_> = plan
        .result
        .requirements
        .iter()
        .map(|row| (row.need_date, pool.open_qty[&row.id]))
        .collect();
    needs.push((NaiveDate::MAX, safety_stock_qty));
    let mut dated: Vec<_> = pool
        .supplies
        .iter()
        .filter(|(_, balance)| !balance.uncertain)
        .filter_map(|(key, balance)| Some((balance.netting_date?, !balance.early, key.clone())))
        .collect();
    dated.sort_unstable();
    let mut wanted = Decimal::ZERO;
    let mut free = Decimal::ZERO;
    for (date, open, key) in dated.into_iter().rev() {
        while let Some((_, quantity)) = needs.pop_if(|(need, _)| *need >= date) {
            wanted = qty::checked_add(wanted, quantity)?;
        }
        let Some(balance) = pool.supplies.get_mut(&key) else {
            continue;
        };
        let used = wanted.min(balance.remaining_qty);
        wanted = qty::checked_sub(wanted, used)?;
        let rest = qty::checked_sub(balance.remaining_qty, used)?;
        if !(balance.early || balance.ahead) || balance.is_refill(NaiveDate::MIN) || rest.is_zero()
        {
            continue;
        }
        balance.remaining_qty = used;
        if !open {
            free = qty::checked_add(free, rest)?;
            continue;
        }
        let part = SupplyBalance {
            remaining_qty: rest,
            netting_date: balance.expected_date(),
            ..Default::default()
        };
        let part_key = early_key(&key);
        pool.supplies.insert(part_key.clone(), part);
        pool.queue.push_back(part_key.clone());
        pool.free_parts.insert(part_key, key);
    }
    let stock = SupplyRef::AggregatedInventory(node.clone());
    if !free.is_zero() {
        let balance = pool.supplies.entry(stock.clone()).or_default();
        balance.remaining_qty = qty::checked_add(balance.remaining_qty, free)?;
        if !pool.queue.contains(&stock) {
            pool.queue.push_back(stock);
        }
    }
    let supplies = &pool.supplies;
    pool.queue
        .retain(|key| !supplies[key].remaining_qty.is_zero());
    pool.sort_queue(plan.calc_horizon_date);
    Ok(())
}

/// Joins the free units of open orders with the rest of the orders.
pub(super) fn join_parts(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
) -> Result<(), PlanError> {
    let parts = std::mem::take(&mut pool.free_parts);
    if parts.is_empty() {
        return Ok(());
    }
    for peg in &mut plan.result.peggings {
        if let Some(order) = parts.get(&peg.supply) {
            peg.supply = order.clone();
        }
    }
    merge_pegs(&mut plan.result.peggings)?;
    pool.queue.retain(|key| !parts.contains_key(key));
    for (part, order) in parts {
        let rest = pool.supplies.remove(&part);
        let rest = rest.map_or(Decimal::ZERO, |balance| balance.remaining_qty);
        let Some(balance) = pool.supplies.get_mut(&order) else {
            continue;
        };
        balance.remaining_qty = qty::checked_add(balance.remaining_qty, rest)?;
        let known = pool.queue.contains(&order) || pool.beyond_horizon.contains(&order);
        if !balance.remaining_qty.is_zero() && !known {
            pool.returned.push(order);
        }
    }
    pool.sort_queue(plan.calc_horizon_date);
    Ok(())
}

/// Gives the real stock to the needs that count on early goods and drops all early rows.
///
/// Early parts took real units, so the orders that netting planned for them are left.
/// The needs whose units they took get these orders.
pub(super) fn settle(
    plan: &mut PlanState<'_>,
    pool: &mut PoolState<'_>,
    node: &PoolNodeKey,
    first_action: usize,
) -> Result<(), PlanError> {
    let Some(stock_qty) = pool.early_stock.take() else {
        return Ok(());
    };
    let stock = SupplyRef::AggregatedInventory(node.clone());
    let mut waiting = BTreeMap::<ReqId, Decimal>::new();
    let mut left = BTreeMap::<SupplyRef, Decimal>::new();
    let mut pegs = Vec::with_capacity(plan.result.peggings.len());
    for peg in std::mem::take(&mut plan.result.peggings) {
        let from_stock = peg.supply == stock || pool.supplies[&peg.supply].early;
        let for_early = pool
            .real_rows
            .get(&peg.requirement_id)
            .is_some_and(|row| row.early);
        let total = match (from_stock, for_early) {
            (true, true) => continue,
            (false, false) => {
                pegs.push(peg);
                continue;
            }
            (true, false) => waiting.entry(peg.requirement_id).or_default(),
            (false, true) => left.entry(peg.supply).or_default(),
        };
        *total = qty::checked_add(*total, peg.pegged_qty)?;
    }
    pool.supplies.retain(|_, balance| !balance.early);
    let mut supplies = VecDeque::from([(stock, stock_qty)]);
    let mut orders: Vec<_> = left
        .into_iter()
        .map(|(key, quantity)| (pool.supplies[&key].netting_date, key, quantity))
        .collect();
    orders.sort_unstable();
    supplies.extend(orders.into_iter().map(|(_, key, quantity)| (key, quantity)));

    let before = plan.completed.len();
    let mut needs: Vec<_> = waiting
        .into_iter()
        .map(|(id, quantity)| {
            let row = &plan.result.requirements[id.slot() - before];
            let real = pool.real_rows.get(&id).map(|real| real.need_date);
            (real.unwrap_or(row.need_date), id, quantity)
        })
        .collect();
    needs.sort_unstable();
    for (_, id, mut open) in needs {
        while !open.is_zero() {
            let next = supplies
                .iter()
                .position(|(key, _)| !pool.rework.circular(id, key));
            let Some((i, (key, quantity))) = next.and_then(|i| Some((i, supplies.get_mut(i)?)))
            else {
                // The needs of an item without new lots can lose their units.
                let total = pool.open_qty.entry(id).or_default();
                *total = qty::checked_add(*total, open)?;
                break;
            };
            let take = open.min(*quantity);
            if !take.is_zero() {
                open = qty::checked_sub(open, take)?;
                *quantity = qty::checked_sub(*quantity, take)?;
                let expected = pool.supplies[key].expected_date();
                pool.rework.record(id, key);
                pegs.push(soft_peg(id, key.clone(), expected, take));
            }
            if quantity.is_zero() {
                supplies.remove(i);
            }
        }
    }
    pool.queue.retain(|key| {
        !matches!(key, SupplyRef::AggregatedInventory(_)) && pool.supplies.contains_key(key)
    });
    if let Some(balance) = pool
        .supplies
        .get_mut(&SupplyRef::AggregatedInventory(node.clone()))
    {
        balance.remaining_qty = Decimal::ZERO;
    }
    for (key, quantity) in supplies {
        if quantity.is_zero() {
            continue;
        }
        let balance = pool.supplies.entry(key.clone()).or_default();
        balance.remaining_qty = qty::checked_add(balance.remaining_qty, quantity)?;
        if !pool.queue.contains(&key) && !pool.beyond_horizon.contains(&key) {
            pool.returned.push(key);
        }
    }
    pool.sort_queue(plan.calc_horizon_date);
    merge_pegs(&mut pegs)?;
    plan.result.peggings = pegs;
    drop_rows(plan, pool, first_action);
    Ok(())
}

// Requirement IDs are positions, so the rows after a dropped one get new IDs.
fn drop_rows(plan: &mut PlanState<'_>, pool: &mut PoolState<'_>, first_action: usize) {
    let mut ids = BTreeMap::new();
    let mut next = ReqId::from_slot(plan.completed.len());
    let keys = std::mem::take(&mut plan.keys);
    let rows = std::mem::take(&mut plan.result.requirements);
    for (mut row, key) in rows.into_iter().zip(keys) {
        if pool.real_rows.get(&row.id).is_some_and(|real| real.early) {
            continue;
        }
        ids.insert(row.id, next);
        row.id = next;
        next.0 += 1;
        plan.keys.push(key);
        plan.result.requirements.push(row);
    }
    plan.rows.next_requirement = next;
    for peg in &mut plan.result.peggings {
        peg.requirement_id = ids[&peg.requirement_id];
    }
    for action in &mut plan.result.actions[first_action..] {
        if let ActionTarget::Requirement(id) = &mut action.target {
            *id = ids[id];
        }
    }
    let known = |id: &ReqId| ids.get(id).copied();
    let open = std::mem::take(&mut pool.open_qty);
    pool.open_qty = open
        .into_iter()
        .filter_map(|(id, quantity)| Some((known(&id)?, quantity)))
        .collect();
    let own = std::mem::take(&mut pool.rework.inputs);
    pool.rework.inputs = own
        .into_iter()
        .filter_map(|(id, job)| Some((known(&id)?, job)))
        .collect();
    let real = std::mem::take(&mut pool.real_rows);
    pool.real_rows = real
        .into_iter()
        .filter_map(|(id, row)| Some((known(&id)?, row)))
        .collect();
}
