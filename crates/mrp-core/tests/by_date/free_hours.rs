//! With free hours, the plan by date must be as good as the plan without capacity.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::fixture::day;
use mrp_core::{
    DemandRef, ExtKey, LotSizingRule, PlanningResult, PlanningSnapshot, PoolNodeKey,
    SafetyStockPolicy, SourceType, SupplyType, plan,
};
use rust_decimal::Decimal;

use super::plant::{Features, Random, key, plant};
use super::with_orders;

/// Makes some open orders overdue or late against their first date.
fn delay_orders(seed: u64, s: &mut PlanningSnapshot) {
    let mut g = Random(seed * 13 + 7);
    for row in &mut s.supplies {
        let Some(date) = row.fixed_receipt_date else {
            continue;
        };
        match g.take(4) {
            0 => {
                let days = chrono::Days::new(u64::try_from(1 + g.take(20)).unwrap());
                row.wanted_date = Some(date);
                row.fixed_receipt_date = Some(date + days);
            }
            1 if row.supply_type == SupplyType::PurchaseOrderLine => {
                row.fixed_receipt_date = Some(day(-1 - g.take(5)));
            }
            _ => {}
        }
        row.available_date = row.fixed_receipt_date;
    }
}

/// Returns the items whose lots cover a period and also restore the safety stock.
fn period_refills(s: &PlanningSnapshot) -> BTreeSet<(ExtKey, ExtKey)> {
    let rows = s
        .policies
        .iter()
        .filter(|row| row.lot_sizing_rule == LotSizingRule::Poq && !row.safety_stock_qty.is_zero());
    rows.map(|row| (row.item_id.clone(), row.site_location_id.clone()))
        .collect()
}

/// Sells each item directly, so no item waits for a part or a transfer.
fn separate_items(seed: u64, s: &mut PlanningSnapshot) {
    for bom in &mut s.boms {
        bom.components.clear();
    }
    s.demands.retain(|row| row.enables_supply.is_none());
    let refills = period_refills(s);
    for source in &mut s.sources {
        // Capacity gives each lot of a group its own day, but not if the lots of a period
        // also restore the safety stock. A group of one lot leaves only the differences
        // that are wrong.
        if !refills.contains(&(source.item_id.clone(), source.site_location_id.clone())) {
            source.max_order_qty = None;
        }
        if source.source_type == SourceType::Transfer {
            source.source_type = SourceType::Buy;
            source.src_site_location_id = None;
            source.vendor_id = Some(key("vendor"));
        }
    }
    let mut g = Random(seed * 37 + 11);
    let template = s.demands[0].clone();
    for policy in &mut s.policies {
        policy.phantom = false;
        policy.safety_stock_policy = SafetyStockPolicy::Hard;
        for i in 0..2 + g.take(6) {
            let mut row = template.clone();
            row.node.item_id = policy.item_id.clone();
            row.node.site_location_id = policy.site_location_id.clone();
            let id = format!("{} {} {i}", policy.item_id.0, policy.site_location_id.0);
            row.durable_key = format!("sale:{id}");
            row.demand = DemandRef::SalesOrderLine(key(&id));
            row.quantity = (1 + g.take(14)).into();
            row.need_date = day(g.take(50));
            s.demands.push(row);
        }
    }
}

type Units = BTreeMap<PoolNodeKey, Decimal>;

/// Adds the units that are missing below the floor of each item over the days.
fn missing_units(s: &PlanningSnapshot, result: &PlanningResult) -> Units {
    let mut moves = BTreeMap::<PoolNodeKey, BTreeMap<NaiveDate, Decimal>>::new();
    let mut add = |node: &PoolNodeKey, date: NaiveDate, quantity: Decimal| {
        let rows = moves.entry(node.clone()).or_default();
        *rows.entry(date.max(day(0))).or_default() += quantity;
    };
    for row in &s.opening_stock {
        add(&row.node, day(0), row.free_qty);
    }
    for row in &s.supplies {
        if let Some(date) = row.fixed_receipt_date {
            add(&row.node, date, row.remaining_qty);
        }
    }
    for row in &result.planned_orders {
        add(&row.node, row.available_date, row.quantity);
    }
    for row in result.requirements.iter() {
        add(&row.node, row.need_date, -row.required_qty);
    }
    let policies = s.policies.iter();
    let floors: BTreeMap<_, _> = policies
        .map(|row| ((&row.item_id, &row.site_location_id), row.safety_stock_qty))
        .collect();
    let mut total = Units::new();
    for (node, rows) in moves {
        let floor = floors[&(&node.item_id, &node.site_location_id)];
        let (mut stock, mut missing) = (Decimal::ZERO, Decimal::ZERO);
        for date in day(0).iter_days().take(150) {
            stock += rows.get(&date).copied().unwrap_or_default();
            missing += (floor - stock).max(Decimal::ZERO);
        }
        total.insert(node, missing);
    }
    total
}

/// Adds the units that come after their need, times the days.
fn late_units(result: &PlanningResult) -> Units {
    let mut total = Units::new();
    for row in result.requirements.iter() {
        for peg in result.pegs(row.id) {
            let date = peg.effective_avail_date.unwrap_or(row.need_date);
            let days = (date - row.need_date).num_days().max(0);
            *total.entry(row.node.clone()).or_default() += peg.pegged_qty * Decimal::from(days);
        }
    }
    total
}

/// Returns the items with more late units or more missing stock than without capacity.
///
/// Without capacity, a combined lot can come before its first need and hide a late order.
/// So the missing stock counts only for items with a safety stock. Lots of one period
/// with different sizes have different lead times, so their late units do not count.
pub fn worse_items(seed: u64, features: &str, late_orders: bool) -> Vec<String> {
    let mut s = with_orders(seed, plant(seed, Features(features)));
    if late_orders {
        delay_orders(seed, &mut s);
    }
    separate_items(seed, &mut s);
    let input = s.capacity.as_mut().unwrap();
    for center in input.work_centers.values_mut() {
        center.unlimited = true;
    }
    let with = plan(&s).unwrap();
    s.capacity = None;
    let without = plan(&s).unwrap();
    let refills = period_refills(&s);
    let floors = s.policies.iter();
    let floors: BTreeSet<_> = floors
        .filter(|row| !row.safety_stock_qty.is_zero())
        .map(|row| (row.item_id.clone(), row.site_location_id.clone()))
        .collect();
    let mut worse = Vec::new();
    for (name, new, old) in [
        (
            "missing",
            missing_units(&s, &with),
            missing_units(&s, &without),
        ),
        ("late", late_units(&with), late_units(&without)),
    ] {
        for (node, units) in new {
            let known = old.get(&node).copied().unwrap_or_default();
            let item_site = (node.item_id.clone(), node.site_location_id.clone());
            let counts = if name == "late" {
                !refills.contains(&item_site)
            } else {
                floors.contains(&item_site)
            };
            if counts && units > known {
                let (item, site) = (&node.item_id.0, &node.site_location_id.0);
                worse.push(format!(
                    "seed {seed} {features}: {item} {site} {name} {known} -> {units}"
                ));
            }
        }
    }
    worse
}
