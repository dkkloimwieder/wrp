//! Items with whole units. Orders and part needs are whole, other items keep fractions.

use mrp_core::{
    ActionType, DemandRef, ExpiringStock, ExtKey, LotSizingRule, OrderType, PlanError,
    PlanningMethod, PlanningResult, PlanningSnapshot, PoolNodeKey, catalog_faults,
    fixture::{SnapshotBuilder, day},
    plan, validate,
};
use rust_decimal::Decimal;

fn qty(text: &str) -> Decimal {
    text.parse()
        .unwrap_or_else(|_| unreachable!("fixture quantity must be a decimal"))
}

/// A part with its name, its units for one parent and its whole units.
type Part<'a> = (&'a str, &'a str, bool);

/// A pump with one line for each part, and a sale of these units on Day 9.
fn pump(parts: &[Part<'_>], units: i32, whole: bool) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let revision = b.bom(&pump);
    let mut nodes = Vec::<PoolNodeKey>::new();
    for (name, per_unit, whole) in parts {
        let node = nodes.iter().find(|node| node.item_id.0 == *name).cloned();
        let node = node.unwrap_or_else(|| {
            let node = b.item(name);
            b.buy(&node, 1);
            nodes.push(node.clone());
            node
        });
        b.component(&revision, &node, qty(per_unit));
        if *whole {
            b.whole(&node);
        }
    }
    b.make(&pump, &revision, 1);
    if whole {
        b.whole(&pump);
    }
    b.sale(&pump, units, 9);
    b.build()
}

fn needs(result: &PlanningResult, item: &str) -> Vec<Decimal> {
    let rows = result.requirements.iter();
    let rows = rows.filter(|row| row.node.item_id.0 == item);
    rows.map(|row| row.required_qty).collect()
}

fn orders(result: &PlanningResult, item: &str) -> Vec<(Decimal, Decimal)> {
    let rows = result.planned_orders.iter();
    let rows = rows.filter(|row| row.node.item_id.0 == item);
    rows.map(|row| (row.start_qty, row.quantity)).collect()
}

fn equal(units: i32) -> (Decimal, Decimal) {
    (units.into(), units.into())
}

#[test]
fn the_need_of_a_whole_part_rounds_up_after_the_allowance() -> Result<(), PlanError> {
    let mut s = pump(&[("motor", "1", true), ("grease", "1", false)], 4, true);
    for line in &mut s.boms[0].components {
        line.component_yield_pct = qty("98.039216");
    }
    let result = plan(&s)?;
    assert_eq!(needs(&result, "motor"), [5.into()]);
    assert_eq!(orders(&result, "motor"), [equal(5)]);
    assert_eq!(needs(&result, "grease"), [qty("4.08")]);
    assert_eq!(orders(&result, "grease"), [(qty("4.08"), qty("4.08"))]);
    Ok(())
}

#[test]
fn each_order_and_each_line_rounds_once() -> Result<(), PlanError> {
    let half = ("bracket", "0.5", true);
    let result = plan(&pump(&[half], 3, true))?;
    assert_eq!(needs(&result, "bracket"), [2.into()]);

    let mut s = pump(&[half], 6, true);
    s.sources[1].max_order_qty = Some(3.into());
    let result = plan(&s)?;
    assert_eq!(orders(&result, "pump"), [equal(3), equal(3)]);
    assert_eq!(needs(&result, "bracket"), [2.into(), 2.into()]);

    let result = plan(&pump(&[half, half], 3, true))?;
    assert_eq!(needs(&result, "bracket"), [2.into(), 2.into()]);
    Ok(())
}

#[test]
fn units_of_lines_and_parents_convert_before_the_rounding() -> Result<(), PlanError> {
    // One dozen bolts for five pumps.
    for (units, bolts) in [(4, 10), (5, 12)] {
        let mut s = pump(&[("bolt", "1", true)], units, true);
        s.boms[0].components[0].comp_rate = 12.into();
        s.sources[1].parent_stock_rate = Some(5.into());
        assert_eq!(needs(&plan(&s)?, "bolt"), [bolts.into()]);
    }
    // One bolt for three pumps. A third has no exact decimal.
    for (units, bolts) in [(3, 1), (4, 2), (300, 100), (301, 101)] {
        let mut s = pump(&[("bolt", "1", true)], units, true);
        s.sources[1].parent_stock_rate = Some(3.into());
        assert_eq!(needs(&plan(&s)?, "bolt"), [bolts.into()]);
    }
    // A stored rate counts as it is.
    let s = pump(&[("bolt", "0.333334", true)], 300, true);
    assert_eq!(needs(&plan(&s)?, "bolt"), [101.into()]);
    Ok(())
}

#[test]
fn the_type_of_the_part_decides() -> Result<(), PlanError> {
    let mut s = pump(&[("lid", "1", true), ("resin", "0.7", false)], 1, false);
    s.demands[0].quantity = qty("4.5");
    let result = plan(&s)?;
    assert_eq!(orders(&result, "pump"), [(qty("4.5"), qty("4.5"))]);
    assert_eq!(needs(&result, "lid"), [5.into()]);
    assert_eq!(needs(&result, "resin"), [qty("3.15")]);
    Ok(())
}

#[test]
fn a_tiny_need_of_a_whole_part_is_one_unit() -> Result<(), PlanError> {
    let s = pump(&[("label", "0.0000001", true)], 1, true);
    assert_eq!(needs(&plan(&s)?, "label"), [Decimal::ONE]);
    Ok(())
}

#[test]
fn a_part_below_a_phantom_rounds_once() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let [pump, kit, bolt] = ["pump", "kit", "bolt"].map(|name| b.item(name));
    let parts = b.bom(&kit);
    b.component(&parts, &bolt, 2);
    let revision = b.bom(&pump);
    b.component(&revision, &kit, qty("1.02"));
    b.make(&pump, &revision, 1);
    b.make(&kit, &parts, 0);
    b.buy(&bolt, 1);
    for node in [&pump, &kit, &bolt] {
        b.whole(node);
    }
    b.sale(&pump, 4, 9);
    let mut s = b.build();
    s.policies[1].phantom = true;
    let result = plan(&s)?;
    // 4 pumps need 4.08 kits and 8.16 bolts. Rounding the kits first gives 10 bolts.
    assert_eq!(needs(&result, "kit"), [5.into()]);
    assert_eq!(needs(&result, "bolt"), [9.into()]);
    Ok(())
}

/// Pumps of a source with this yield.
fn lossy(yield_pct: i32, units: i32) -> PlanningSnapshot {
    let mut s = pump(&[("motor", "1", true)], units, true);
    s.sources[1].operation_yields = vec![yield_pct.into()];
    s
}

#[test]
fn a_yield_starts_the_smallest_whole_number() -> Result<(), PlanError> {
    let result = plan(&lossy(95, 100))?;
    assert_eq!(orders(&result, "pump"), [(106.into(), 100.into())]);
    assert_eq!(orders(&result, "motor"), [equal(106)]);
    Ok(())
}

#[test]
fn a_fixed_batch_counts_its_whole_good_units() -> Result<(), PlanError> {
    let mut s = lossy(95, 19);
    s.policies[0].lot_sizing_rule = LotSizingRule::Foq;
    s.policies[0].fixed_order_qty = Some(10.into());
    assert_eq!(orders(&plan(&s)?, "pump"), [(10.into(), 9.into()); 3]);

    // No good unit is left of one unit started.
    s.policies[0].fixed_order_qty = Some(Decimal::ONE);
    let source = s.sources[1].id.clone();
    let error = plan(&s).unwrap_err();
    assert!(error.is_infeasible_lot(), "{error}");
    assert_eq!(error.item_source_id(), Some(&source));
    let faults = catalog_faults(&s)?;
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0].record.as_ref(), Some(&source));
    assert!(faults[0].error.is_infeasible_lot());

    // The last lot of this batch also has one unit and no good one.
    s.policies[0].fixed_order_qty = Some(11.into());
    s.sources[1].max_order_qty = Some(10.into());
    assert!(plan(&s).unwrap_err().is_infeasible_lot());
    s.sources[1].operation_yields = vec![100.into()];
    assert_eq!(orders(&plan(&s)?, "pump").len(), 4);
    Ok(())
}

#[test]
fn the_error_names_the_order_without_a_good_unit() {
    let mut s = lossy(99, 60);
    let source = s.sources[1].id.0.clone();
    let text = |s: &PlanningSnapshot| {
        let error = plan(s).unwrap_err();
        assert!(error.is_infeasible_lot(), "{error}");
        assert_eq!(error.item_source_id().map(|id| &id.0), Some(&source));
        let text = error.to_string();
        text.lines().next().unwrap_or_default().to_owned()
    };
    let reason = format!(
        "an order that starts 1 gives no whole good unit at a yield of 99 percent for source {source}"
    );
    s.sources[1].max_order_qty = Some(Decimal::ONE);
    assert_eq!(text(&s), reason);
    s.sources[1].max_order_qty = Some(50.into());
    s.policies[0].lot_sizing_rule = LotSizingRule::Foq;
    s.policies[0].fixed_order_qty = Some(101.into());
    assert_eq!(text(&s), format!("fixed_order_qty 101: {reason}"));
}

#[test]
fn a_fixed_batch_must_fit_only_the_sources_of_a_plan() -> Result<(), PlanError> {
    let mut s = lossy(99, 60);
    s.policies[0].lot_sizing_rule = LotSizingRule::Foq;
    s.policies[0].fixed_order_qty = Some(101.into());
    s.sources[1].max_order_qty = Some(50.into());
    assert!(plan(&s).unwrap_err().is_infeasible_lot());

    let mut held = s.clone();
    held.policies[0].requires_engineering_def = true;
    assert_eq!(orders(&plan(&held)?, "pump"), []);
    let mut unplanned = s.clone();
    unplanned.policies[0].planning_method = PlanningMethod::None;
    assert_eq!(orders(&plan(&unplanned)?, "pump"), []);

    let mut expired = s.sources[1].clone();
    expired.id = ExtKey("expired".into());
    expired.expiration_date = Some(day(-1));
    s.sources[1].max_order_qty = None;
    s.sources.push(expired);
    assert_eq!(orders(&plan(&s)?, "pump"), [(101.into(), 99.into())]);
    Ok(())
}

#[test]
fn a_reorder_fills_the_maximum_stock_with_whole_good_units() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let node = b.item("pump");
    b.free_stock(&node, 12);
    let mut s = lossy(95, 1);
    s.demands.clear();
    s.opening_stock = b.build().opening_stock;
    s.policies[0].planning_method = PlanningMethod::Rop;
    s.policies[0].lot_sizing_rule = LotSizingRule::MinMax;
    s.policies[0].reorder_point_qty = Some(12.into());
    // 38 good units need exactly 40 starts, and 39 need 41.05.
    for (most, start, good) in [(50, 40, 38), (51, 42, 39)] {
        s.policies[0].max_stock_qty = Some(most.into());
        assert_eq!(orders(&plan(&s)?, "pump"), [(start.into(), good.into())]);
    }
    Ok(())
}

#[test]
fn advice_for_an_open_job_gives_whole_good_units() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let node = b.item("pump");
    b.work_order(&node, 100, 8, 9, Some(1));
    let mut s = lossy(95, 90);
    s.supplies = b.build().supplies;
    s.supplies[0].start_qty = Some(106.into());
    s.supplies[0].bom_id = s.sources[1].bom_id.clone();
    s.sources[1].order_multiple = Some(Decimal::ONE);
    // 95.4 starts round up to 96, which give 90.57 good units.
    let result = plan(&s)?;
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].action_type, ActionType::DecreaseQty);
    assert_eq!(result.actions[0].suggested_qty, Some(90.into()));
    Ok(())
}

/// Changes one quantity of the snapshot.
type Change = fn(&mut PlanningSnapshot, Decimal);

/// An item with stock, open orders, a reservation and sales. All quantities are whole.
fn bolts(whole: bool) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let bolt = b.item("bolt");
    b.buy(&bolt, 1);
    if whole {
        b.whole(&bolt);
    }
    b.free_stock(&bolt, 1);
    let locked = b.hard_inventory(&bolt, 9);
    b.blocked_inventory(&bolt, 3);
    b.po(&bolt, 4, 2);
    b.work_order(&bolt, 5, 1, 3, Some(1));
    let sale = b.sale(&bolt, 9, 5);
    b.forecast(&bolt, 3, 30);
    b.hard_allocation(&locked, &sale, 2);
    let mut s = b.build();
    s.supplies[1].start_qty = Some(6.into());
    let lot = ExpiringStock {
        last_usable_date: day(20),
        free_qty: Decimal::TWO,
    };
    s.opening_stock[0]
        .expiring
        .insert(ExtKey("lot".into()), lot);
    let inactive = s.sources[0].clone();
    s.sources.push(inactive);
    s.sources[1].id = ExtKey("old".into());
    s.sources[1].active = false;
    s
}

#[test]
fn each_stored_fraction_of_a_whole_item_is_an_error() -> Result<(), PlanError> {
    let cases: [(&str, &str, Change); 19] = [
        ("fixed_order_qty", "site", |s, q| {
            s.policies[0].fixed_order_qty = Some(q);
        }),
        ("safety_stock_qty", "site", |s, q| {
            s.policies[0].safety_stock_qty = q;
        }),
        ("reorder_point_qty", "site", |s, q| {
            s.policies[0].reorder_point_qty = Some(q);
        }),
        ("max_stock_qty", "site", |s, q| {
            s.policies[0].max_stock_qty = Some(q);
        }),
        ("min_order_qty", "source-1", |s, q| {
            s.sources[0].min_order_qty = q;
        }),
        ("max_order_qty", "source-1", |s, q| {
            s.sources[0].max_order_qty = Some(q);
        }),
        ("order_multiple", "source-1", |s, q| {
            s.sources[0].order_multiple = Some(q);
        }),
        ("order_multiple", "old", |s, q| {
            s.sources[1].order_multiple = Some(q);
        }),
        ("quantity", "sale-6", |s, q| s.demands[0].quantity = q),
        ("fulfilled_qty", "sale-6", |s, q| {
            s.demands[0].fulfilled_qty = q;
        }),
        ("quantity", "forecast-7", |s, q| s.demands[1].quantity = q),
        ("remaining_qty", "po-4", |s, q| {
            s.supplies[0].remaining_qty = q;
        }),
        ("received_qty", "po-4", |s, q| {
            s.supplies[0].received_qty = q;
        }),
        ("withheld_qty", "po-4", |s, q| {
            s.supplies[0].withheld_qty = q;
        }),
        ("start_qty", "job-5", |s, q| {
            s.supplies[1].start_qty = Some(q);
        }),
        ("free_qty", "site", |s, q| s.opening_stock[0].free_qty = q),
        ("free_qty", "lot", |s, q| {
            for lot in s.opening_stock[0].expiring.values_mut() {
                lot.free_qty = q;
            }
        }),
        ("quantity", "inventory-3", |s, q| {
            s.blocked_inventory[0].quantity = q;
        }),
        ("open_qty", "allocation-8", |s, q| {
            s.hard_allocations[0].open_qty = q;
        }),
    ];
    validate(&bolts(true))?;
    for (field, record, change) in cases {
        let mut s = bolts(true);
        change(&mut s, qty("2.5"));
        let error = plan(&s).unwrap_err();
        assert!(error.is_fraction(), "{field}: {error}");
        let (found, value, item, name) = error.fraction().unwrap();
        assert_eq!((found, value, &item.0[..]), (field, qty("2.5"), "bolt"));
        assert!(name.contains(record), "{field}: {name}");
        let text = error.to_string();
        let begin = format!("{field} is 2.5 for {name}, but item bolt has whole units");
        assert!(text.starts_with(&begin), "{text}");

        // A whole number is valid, also with zeros after the point.
        let mut s = bolts(true);
        change(&mut s, qty("2.000"));
        validate(&s)?;
        // An item of another type has no such rule.
        let mut s = bolts(false);
        change(&mut s, qty("2.5"));
        validate(&s)?;
    }
    // Individually reserved stock has its own list.
    let mut s = bolts(true);
    for quantity in s.opening_stock[0].hard_inventory.values_mut() {
        *quantity = qty("9.5");
    }
    let error = plan(&s).unwrap_err();
    assert!(error.to_string().contains("inventory-2"), "{error}");
    Ok(())
}

#[test]
fn the_catalog_names_each_fraction() -> Result<(), PlanError> {
    let mut s = bolts(true);
    s.policies[0].safety_stock_qty = qty("2.5");
    s.sources[0].max_order_qty = Some(qty("7.5"));
    let faults = catalog_faults(&s)?;
    let fields: Vec<_> = faults.iter().filter_map(|f| f.error.fraction()).collect();
    let fields: Vec<_> = fields.iter().map(|(field, ..)| *field).collect();
    assert_eq!(fields, ["safety_stock_qty", "max_order_qty"]);
    Ok(())
}

#[test]
fn all_rows_of_an_item_agree_about_whole_units() {
    let mut mixed = bolts(true);
    mixed.sources[0].whole_units = false;
    let mut sites = SnapshotBuilder::default();
    let other = sites.site(&ExtKey("daily".into()));
    for node in [sites.item("bolt"), sites.item_at("bolt", &other)] {
        sites.buy(&node, 1);
    }
    let mut sites = sites.build();
    sites.policies[1].whole_units = true;
    for snapshot in [mixed, sites] {
        let error = validate(&snapshot).unwrap_err();
        let (field, item) = error.invalid_snapshot().unwrap();
        assert_eq!(field, "whole_units");
        assert!(item.contains("bolt"));
    }
}

#[test]
fn old_snapshots_have_no_whole_units() -> Result<(), Box<dyn std::error::Error>> {
    let json = serde_json::to_string(&bolts(false))?;
    assert!(!json.contains("whole_units"));
    let snapshot = serde_json::from_str::<PlanningSnapshot>(&json)?;
    assert_eq!(snapshot, bolts(false));
    let json = serde_json::to_string(&bolts(true))?;
    assert_eq!(
        serde_json::from_str::<PlanningSnapshot>(&json)?,
        bolts(true)
    );
    Ok(())
}

#[test]
fn a_transfer_copies_the_whole_units() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let origin = b.site(&ExtKey("daily".into()));
    let here = b.item("pump");
    let there = b.item_at("pump", &origin);
    let revision = b.bom(&there);
    b.transfer(&here, &origin, 2);
    b.make(&there, &revision, 1);
    b.whole(&here);
    b.sale(&here, 10, 9);
    let mut s = b.build();
    s.sources[1].operation_yields = vec![80.into()];
    let result = plan(&s)?;
    let rows: Vec<_> = result.planned_orders.iter().collect();
    assert_eq!(rows[0].order_type, OrderType::Transfer);
    let need = result.requirement(&DemandRef::PlannedTransferOrder(rows[0].id));
    assert_eq!(need.map(|row| row.required_qty), Some(10.into()));
    assert_eq!(
        (rows[1].start_qty, rows[1].quantity),
        (13.into(), 10.into())
    );
    Ok(())
}
