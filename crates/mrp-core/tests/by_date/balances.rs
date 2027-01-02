//! Independent sums of the finished plan, including the days before the snapshot.

use super::{Features, plant, with_orders};
use chrono::NaiveDate;
use mrp_core::{
    DemandRef, ItemPlanningPolicy, ItemSource, LotSizingRule, OrderType, PlanningMethod,
    PlanningResult, PlanningSnapshot, PoolNodeKey, TriggerType, plan,
};
use rust_decimal::Decimal;
use std::collections::BTreeMap;

fn check_inputs(s: &PlanningSnapshot, result: &PlanningResult, totals: &mut [usize; 3]) {
    let mut expected = Vec::new();
    for lot in &result.planned_orders {
        match lot.order_type {
            OrderType::Purchase => totals[0] += 1,
            OrderType::Transfer => {
                totals[2] += 1;
                let origin = PoolNodeKey {
                    site_location_id: lot.src_site_location_id.clone().unwrap(),
                    ..lot.node.clone()
                };
                expected.push((
                    DemandRef::PlannedTransferOrder(lot.id),
                    None,
                    origin,
                    lot.quantity,
                ));
            }
            OrderType::Work => {
                totals[1] += 1;
                let revision = lot.bom_revision_id.as_ref().unwrap();
                let bom = s.boms.iter().find(|b| &b.id == revision).unwrap();
                for line in &bom.components {
                    let part = PoolNodeKey {
                        item_id: line.component_item_id.clone(),
                        ..lot.node.clone()
                    };
                    expected.push((
                        DemandRef::PlannedWorkOrder(lot.id),
                        Some(line.bom_operation_line_id.clone()),
                        part,
                        lot.start_qty * line.quantity_per_unit,
                    ));
                }
            }
        }
    }
    let mut actual = Vec::new();
    for r in &result.requirements {
        if matches!(
            r.demand,
            DemandRef::PlannedTransferOrder(_) | DemandRef::PlannedWorkOrder(_)
        ) {
            actual.push((
                r.demand.clone(),
                r.bom_operation_line_id.clone(),
                r.node.clone(),
                r.required_qty,
            ));
            // A phantom has its own requirement and passes it to each BOM line.
            if s.policies.iter().any(|p| {
                p.phantom
                    && p.item_id == r.node.item_id
                    && p.site_location_id == r.node.site_location_id
            }) {
                let source = s
                    .sources
                    .iter()
                    .find(|src| {
                        src.item_id == r.node.item_id
                            && src.site_location_id == r.node.site_location_id
                    })
                    .unwrap();
                let revision = source.bom_revision_id.as_ref().unwrap();
                let bom = s.boms.iter().find(|b| &b.id == revision).unwrap();
                for line in &bom.components {
                    let part = PoolNodeKey {
                        item_id: line.component_item_id.clone(),
                        ..r.node.clone()
                    };
                    expected.push((
                        r.demand.clone(),
                        Some(line.bom_operation_line_id.clone()),
                        part,
                        r.required_qty * line.quantity_per_unit,
                    ));
                }
            }
        }
    }
    expected.sort();
    actual.sort();
    assert_eq!(actual.len(), expected.len());
    for (got, want) in actual.iter().zip(expected) {
        assert_eq!(got, &want);
    }
}

// Lot limits count starts. Compare the result in good units.
fn refill_total(gap: Decimal, p: &ItemPlanningPolicy, source: &ItemSource) -> Decimal {
    if gap <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let unit = if p.whole_units {
        Decimal::ONE
    } else {
        Decimal::new(1, 6)
    };
    let step = source.order_multiple.unwrap_or(unit);
    let up = |q: Decimal| (q / step).ceil() * step;
    let low = up(source.min_order_qty).max(step);
    let high = source.max_order_qty.map(|q| (q / step).floor() * step);
    let good = |starts: Decimal| {
        let units = starts * source.item_yield() / Decimal::from(100) / unit;
        if p.whole_units {
            units.floor() * unit
        } else {
            units.ceil() * unit
        }
    };
    let fixed = p.lot_sizing_rule == LotSizingRule::Foq;
    let target = if fixed {
        p.fixed_order_qty.unwrap()
    } else {
        gap * Decimal::from(100) / source.item_yield()
    };
    let starts = up(target);
    let lots = high.map_or(Decimal::ONE, |cap| (starts / cap).ceil());
    let total = starts.max(lots * low);
    let batch = if p.whole_units && !fixed {
        let count = high.map_or(Decimal::ONE, |cap| (gap / good(cap)).ceil());
        let mut supplied = count * good(low);
        for _ in 0..usize::try_from(count).unwrap() {
            if supplied >= gap {
                break;
            }
            let needed = gap - supplied + good(low);
            let qty = up(needed * Decimal::from(100) / source.item_yield());
            supplied += good(high.map_or(qty, |cap| qty.min(cap))) - good(low);
        }
        supplied
    } else if fixed || source.order_multiple.is_some() {
        let mut remaining = total;
        let mut supplied = Decimal::ZERO;
        for left in (0..usize::try_from(lots).unwrap()).rev() {
            let available = remaining - Decimal::from(left) * low;
            let qty = high.map_or(available, |cap| available.min(cap));
            supplied += good(qty);
            remaining -= qty;
        }
        supplied
    } else {
        good(total).max(lots * good(low))
    };
    if fixed {
        (gap / batch).ceil() * batch
    } else {
        batch
    }
}

#[derive(Default, Debug)]
struct Day {
    receipts: Decimal,
    refill: Decimal,
    lots: Vec<Decimal>,
    needs: Decimal,
}

#[derive(Default, Debug)]
struct Counts {
    items: usize,
    after_today: usize,
    phantoms: usize,
    reorder: usize,
    days: usize,
    lots: [usize; 3],
    past: usize,
    short: usize,
    together: usize,
    alone: usize,
    refills: usize,
    split_refills: usize,
}

fn balances(seed: u64, s: &PlanningSnapshot, result: &PlanningResult, counts: &mut Counts) {
    assert!(s.blocked_inventory.is_empty() && s.hard_allocations.is_empty());
    assert!(
        result
            .requirements
            .iter()
            .all(|r| r.node.demand_pool_id == s.common_pool_id)
    );
    assert!(
        result
            .planned_orders
            .iter()
            .all(|lot| lot.node.demand_pool_id == s.common_pool_id)
    );

    let starts: BTreeMap<_, _> = result
        .planned_orders
        .iter()
        .map(|o| (o.id, o.mrp_start_date.unwrap()))
        .collect();
    for p in &s.policies {
        if p.phantom {
            counts.phantoms += 1;
            continue;
        }
        if p.planning_method == PlanningMethod::Rop {
            counts.reorder += 1;
            continue;
        }
        counts.items += 1;
        let node = PoolNodeKey {
            item_id: p.item_id.clone(),
            site_location_id: p.site_location_id.clone(),
            demand_pool_id: s.common_pool_id.clone(),
        };
        let mut events = BTreeMap::<NaiveDate, Day>::new();
        events.entry(s.snapshot_date).or_default();
        let mut refills = Vec::new();
        for lot in result.planned_orders_for_node(&node) {
            let due = lot.mrp_due_date.unwrap();
            counts.past += usize::from(due < s.snapshot_date);
            counts.lots[match lot.order_type {
                OrderType::Purchase => 0,
                OrderType::Work => 1,
                OrderType::Transfer => 2,
            }] += 1;
            let row = events.entry(due).or_default();
            if due == s.snapshot_date && lot.trigger_type == TriggerType::SafetyStockRefill {
                row.refill += lot.quantity;
                refills.push(lot);
            } else {
                row.lots.push(lot.quantity);
            }
        }
        for r in result.requirements.iter().filter(|r| r.node == node) {
            let date = match r.demand {
                DemandRef::PlannedTransferOrder(id) | DemandRef::PlannedWorkOrder(id) => {
                    starts[&id]
                }
                _ => r.need_date,
            };
            events.entry(date).or_default().needs += r.required_qty;
        }
        let mut stock = Decimal::ZERO;
        for opening in s.opening_stock.iter().filter(|row| row.node == node) {
            assert!(opening.hard_inventory.is_empty() && opening.expiring.is_empty());
            stock += opening.free_qty;
        }
        let mut orders = Decimal::ZERO;
        for order in s.supplies.iter().filter(|row| row.node == node) {
            if let Some(days) = s.open_order_tolerance_days {
                let date = order.available_date.unwrap() - chrono::Days::new(days.into());
                counts.after_today += usize::from(date > s.snapshot_date);
                events.entry(date).or_default().receipts += order.remaining_qty;
            } else {
                orders += order.remaining_qty;
            }
        }
        // Walk backwards from the final balance. Each event represents all
        // days up to (but excluding) the next event.
        let mut balance = stock
            + orders
            + events
                .values()
                .map(|r| r.receipts + r.refill + r.lots.iter().sum::<Decimal>() - r.needs)
                .sum::<Decimal>();
        let mut end = s.calc_horizon_date.succ_opt().unwrap();
        let mut minimum = Decimal::MAX;
        let before = (counts.short, counts.together, counts.alone);
        for (&date, row) in events.iter().rev() {
            let days = usize::try_from((end - date).num_days()).unwrap();
            counts.days += days;
            let floor = if date < s.snapshot_date {
                Decimal::ZERO
            } else {
                p.safety_stock_qty
            };
            if balance < floor {
                counts.short += days;
            }
            minimum = minimum.min(balance);
            let closing = balance;
            balance -= row.refill + row.lots.iter().sum::<Decimal>();
            if date == s.snapshot_date
                && let Some(first) = refills.first()
            {
                counts.refills += refills.len();
                counts.split_refills += usize::from(refills.len() > 1);
                let source = s
                    .sources
                    .iter()
                    .find(|src| src.id == first.item_source_id)
                    .unwrap();
                let gap = p.safety_stock_qty - (balance + row.needs);
                let expected = refill_total(gap, p, source);
                if gap <= Decimal::ZERO || row.refill != expected {
                    counts.alone += 1;
                    eprintln!(
                        "seed {seed} item {} gap {gap} expected {expected} actual {} count {} min {} max {:?} multiple {:?} yield {}",
                        p.item_id.0,
                        row.refill,
                        refills.len(),
                        source.min_order_qty,
                        source.max_order_qty,
                        source.order_multiple,
                        source.item_yield()
                    );
                }
            }
            if !row.lots.is_empty() || !row.refill.is_zero() {
                counts.together += usize::from(balance >= p.safety_stock_qty);
                counts.alone += row
                    .lots
                    .iter()
                    .filter(|&&q| minimum - q >= p.safety_stock_qty)
                    .count();
                // Earlier lots include this due date with all its receipts.
                minimum = closing;
            }
            balance += row.needs - row.receipts;
            end = date;
        }
        if before != (counts.short, counts.together, counts.alone) {
            eprintln!(
                "seed {seed}, {node:?}, stock {stock}, orders {orders}, safety {}, {events:?}",
                p.safety_stock_qty
            );
        }
    }
}

fn audit(plants: fn(u64) -> PlanningSnapshot, capacity: bool, tolerance: Option<u32>) {
    let mut affected = 0;
    let mut totals = [0; 3];
    let mut all_past = 0;
    let mut counts = Counts::default();
    for seed in 0..100 {
        let mut s = plants(seed);
        s.open_order_tolerance_days = tolerance;
        if let Some(days) = tolerance {
            let cutoff = s.snapshot_date + chrono::Days::new(days.into());
            affected += s
                .supplies
                .iter()
                .filter(|r| r.available_date.unwrap() > cutoff)
                .count();
        }
        if !capacity {
            s.capacity = None;
        }
        assert_eq!(s.capacity.is_some(), capacity);
        let result = plan(&s).unwrap();
        if capacity {
            assert!(
                result
                    .planned_order_loads
                    .iter()
                    .any(|load| load.load_s > 0),
                "seed {seed}"
            );
        }
        all_past += result
            .planned_orders
            .iter()
            .filter(|lot| lot.mrp_due_date.unwrap() < s.snapshot_date)
            .count();
        check_inputs(&s, &result, &mut totals);
        balances(seed, &s, &result, &mut counts);
    }
    if tolerance.is_some() {
        assert!(counts.after_today > 0);
    }
    eprintln!(
        "{affected} affected, all orders {totals:?}, {all_past} past, balance checks {counts:?}"
    );
    assert!(totals.iter().chain(&counts.lots).all(|&n| n > 0));
    assert_eq!((counts.short, counts.together, counts.alone), (0, 0, 0));
}

pub(super) fn set_a(seed: u64) -> PlanningSnapshot {
    plant(
        seed,
        Features(if seed.is_multiple_of(2) {
            "psltv"
        } else {
            "psltvf"
        }),
    )
}

pub(super) fn set_b(seed: u64) -> PlanningSnapshot {
    let sets = [
        "pslt", "psltv", "slty", "lz", "psltf", "sltrk", "pltvLk", "",
    ];
    with_orders(
        seed,
        plant(seed, Features(sets[usize::try_from(seed % 8).unwrap()])),
    )
}

#[test]
fn shortage_plants() {
    audit(set_a, false, None);
}
#[test]
fn shortage_plants_with_capacity() {
    audit(set_a, true, None);
}
#[test]
fn plants_with_orders() {
    audit(set_b, false, None);
}
#[test]
fn plants_with_orders_and_capacity() {
    audit(set_b, true, None);
}

#[test]
fn tolerance_0() {
    audit(set_b, false, Some(0));
}

#[test]
fn tolerance_0_with_capacity() {
    audit(set_b, true, Some(0));
}

#[test]
fn tolerance_5() {
    audit(set_b, false, Some(5));
}

#[test]
fn tolerance_5_with_capacity() {
    audit(set_b, true, Some(5));
}
