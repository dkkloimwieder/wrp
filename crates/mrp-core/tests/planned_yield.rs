//! Planned yield of make sources. Lot limits, inputs and hours use units started.

use std::collections::BTreeMap;

use mrp_core::{
    ActionType, CapacityDay, CapacityInput, CapacityOperation, DemandRef, EnabledSupply, ExtKey,
    LotSizingRule, OrderType, PlanError, PlannedOrder, PlanningMethod, PlanningResult,
    PlanningSnapshot, SupplyOccurrence, SupplyRef, WorkCenterCapacity,
    fixture::{SnapshotBuilder, day},
    plan, plan_compact, validate,
};
use rust_decimal::Decimal;

fn qty(text: &str) -> Decimal {
    text.parse()
        .unwrap_or_else(|_| unreachable!("fixture quantity must be a decimal"))
}

/// A gear made from two blanks, with one source at the given yield.
fn gear(yield_pct: i32, need: i32, due: i32) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let gear = b.item("gear");
    let blank = b.item("blank");
    let revision = b.bom(&gear);
    b.component(&revision, &blank, 2);
    b.make(&gear, &revision, 1);
    b.buy(&blank, 1);
    if need > 0 {
        b.sale(&gear, need, due);
    }
    let mut snapshot = b.build();
    snapshot.sources[0].operation_yields = vec![yield_pct.into()];
    snapshot
}

fn work(result: &PlanningResult) -> Vec<&PlannedOrder> {
    let orders = result.planned_orders.iter();
    orders.filter(|o| o.order_type == OrderType::Work).collect()
}

fn sizes(result: &PlanningResult) -> Vec<(Decimal, Decimal)> {
    let orders = work(result);
    orders.iter().map(|o| (o.start_qty, o.quantity)).collect()
}

fn fixed_batch(snapshot: &mut PlanningSnapshot, fixed: i32) {
    snapshot.policies[0].lot_sizing_rule = LotSizingRule::Foq;
    snapshot.policies[0].fixed_order_qty = Some(fixed.into());
}

#[test]
fn two_operations_obey_minimum_maximum_and_fixed_starts() -> Result<(), PlanError> {
    let mut input = gear(100, 19, 10);
    let source = &mut input.sources[0];
    source.operation_yields = vec![80.into(), 50.into()];
    source.min_order_qty = 10.into();
    source.max_order_qty = Some(20.into());
    let lots = plan(&input)?;
    assert_eq!(
        sizes(&lots),
        [
            (20.into(), 8.into()),
            (qty("17.5"), 7.into()),
            (10.into(), 4.into())
        ]
    );
    fixed_batch(&mut input, 20);
    let lots = plan(&input)?;
    assert_eq!(sizes(&lots), [(20.into(), 8.into()); 3]);
    Ok(())
}

#[test]
fn started_units_drive_the_inputs_and_the_lead_time() -> Result<(), PlanError> {
    let mut snapshot = gear(95, 100, 20);
    let source = &mut snapshot.sources[0];
    source.order_multiple = Some(Decimal::ONE);
    // The 100.7 good units take 11 days, but the 106 units started take 12.
    source.lead_time_fixed_days = Some(qty("0.5"));
    source.lead_time_per_unit_days = Some(qty("0.104"));
    let result = plan(&snapshot)?;
    assert_eq!(sizes(&result), [(106.into(), qty("100.7"))]);
    let order = work(&result)[0];
    assert_eq!(order.release_date, day(20 - 12));
    let input = result
        .requirement(&DemandRef::PlannedWorkOrder(order.id))
        .unwrap();
    assert_eq!(input.required_qty, 212.into());
    assert_eq!(result.planned_orders[1].quantity, 212.into());
    assert_eq!(result.planned_orders[1].start_qty, 212.into());
    assert!(result.actions.is_empty(), "{:?}", result.actions);
    Ok(())
}

#[test]
fn started_units_use_the_station_hours() -> Result<(), PlanError> {
    let mut snapshot = gear(95, 100, 20);
    snapshot.sources[0].order_multiple = Some(Decimal::ONE);
    let revision = snapshot.sources[0].bom_revision_id.clone().unwrap();
    let mill = ExtKey("mill".into());
    let hours = CapacityDay {
        station_s: 86_400,
        bucket_s: 86_400,
    };
    let center = WorkCenterCapacity {
        number: "Mill".into(),
        unlimited: false,
        weekly: [hours; 7],
        dates: BTreeMap::new(),
    };
    let mut input = CapacityInput::default();
    input.work_centers.insert(mill.clone(), center);
    input.routes.insert(
        revision,
        vec![CapacityOperation {
            bom_operation_id: ExtKey("cut".into()),
            work_center_id: mill,
            setup_s: 60.into(),
            run_rate: 3600.into(),
        }],
    );
    snapshot.capacity = Some(input);
    let result = plan(&snapshot)?;
    let booked: i64 = result.planned_order_loads.iter().map(|l| l.load_s).sum();
    assert_eq!(booked, 60 + 106);
    Ok(())
}

#[test]
fn fixed_batches_count_units_started() -> Result<(), PlanError> {
    let mut snapshot = gear(80, 10, 5);
    fixed_batch(&mut snapshot, 10);
    let result = plan(&snapshot)?;
    assert_eq!(sizes(&result), [(10.into(), 8.into()); 2]);
    Ok(())
}

#[test]
fn a_reorder_point_adds_one_batch() -> Result<(), PlanError> {
    let mut snapshot = gear(80, 0, 0);
    fixed_batch(&mut snapshot, 10);
    snapshot.policies[0].planning_method = PlanningMethod::Rop;
    snapshot.policies[0].reorder_point_qty = Some(5.into());
    assert_eq!(sizes(&plan(&snapshot)?), [(10.into(), 8.into())]);

    // The maximum stock is in good units.
    snapshot.policies[0].lot_sizing_rule = LotSizingRule::MinMax;
    snapshot.policies[0].max_stock_qty = Some(12.into());
    assert_eq!(sizes(&plan(&snapshot)?), [(15.into(), 12.into())]);
    Ok(())
}

#[test]
fn maximum_limits_the_starts_and_the_lots_cover_the_need() -> Result<(), PlanError> {
    for method in [LotSizingRule::L4l, LotSizingRule::Poq] {
        for combine_days in [0, 7] {
            let mut snapshot = gear(80, 100, 5);
            snapshot.policies[0].lot_sizing_rule = method;
            snapshot.policies[0].period_order_days = Some(7);
            snapshot.policies[0].combine_days = combine_days;
            snapshot.sources[0].max_order_qty = Some(50.into());
            let result = plan(&snapshot)?;
            assert_eq!(
                sizes(&result),
                [(50, 40), (50, 40), (25, 20)].map(|(s, g)| (s.into(), g.into()))
            );
        }
    }
    Ok(())
}

#[test]
fn each_source_sizes_its_lots_with_its_own_yield() -> Result<(), PlanError> {
    let mut snapshot = gear(50, 10, 5);
    snapshot.sources[0].priority = 2;
    let mut better = snapshot.sources[0].clone();
    better.id = ExtKey("better".into());
    better.priority = 1;
    better.operation_yields = vec![80.into()];
    snapshot.sources.push(better);
    assert_eq!(sizes(&plan(&snapshot)?), [(qty("12.5"), 10.into())]);
    snapshot.sources[0].priority = 1;
    snapshot.sources[2].priority = 2;
    assert_eq!(sizes(&plan(&snapshot)?), [(20.into(), 10.into())]);
    Ok(())
}

/// The planned gear lots as firm orders or as work orders with their inputs.
fn release(snapshot: &mut PlanningSnapshot, result: &PlanningResult, firm: bool) {
    let mut b = SnapshotBuilder::default();
    let node = b.item("gear");
    let blank = b.item("blank");
    let orders = work(result);
    for order in &orders {
        let supply = if firm {
            let supply = b.firm_planned_order(&node, order.quantity, 5, OrderType::Work);
            b.firm_planned_order_line(&supply, &blank, order.start_qty, 4);
            supply
        } else {
            let supply = b.work_order(&node, order.quantity, 4, 5, Some(1));
            b.work_order_input(&supply, &blank, order.start_qty, 4);
            supply
        };
        assert!(matches!(supply, SupplyRef::External { .. }));
    }
    let built = b.build();
    snapshot.supplies = built.supplies;
    for (supply, order) in snapshot.supplies.iter_mut().zip(orders) {
        assert_eq!(supply.remaining_qty, order.quantity);
        supply.start_qty = Some(order.start_qty);
        supply.start_date = Some(day(4));
        supply.remaining_run_days = Some(1);
        supply.bom_id = snapshot.sources[0].bom_id.clone();
    }
    snapshot.demands.extend(built.demands);
}

#[test]
fn rounding_of_the_good_units_is_no_excess() -> Result<(), PlanError> {
    for (firm, started) in [(true, false), (false, false), (false, true)] {
        let mut snapshot = gear(95, 10, 5);
        let first = plan(&snapshot)?;
        assert_eq!(sizes(&first), [(qty("10.526316"), qty("10.000001"))]);
        release(&mut snapshot, &first, firm);
        snapshot.supplies[0].started = started;
        let second = plan(&snapshot)?;
        assert!(work(&second).is_empty());
        assert!(second.actions.is_empty(), "{:?}", second.actions);
    }
    Ok(())
}

#[test]
fn rounding_of_many_lots_is_no_excess() -> Result<(), PlanError> {
    for (need, percent, max, lots) in [
        (1000, "92.35", "12.345", 88),
        (100, "95", "33.333333", 4),
        (500, "87.654321", "25", 23),
    ] {
        let mut snapshot = gear(100, need, 5);
        snapshot.sources[0].operation_yields = vec![qty(percent)];
        snapshot.sources[0].max_order_qty = Some(qty(max));
        let first = plan(&snapshot)?;
        assert_eq!(work(&first).len(), lots);
        for firm in [true, false] {
            // Lots that reach stock leave no surplus for the last open one.
            for done in [0, lots - 1] {
                let mut snapshot = snapshot.clone();
                let mut open = first.clone();
                open.planned_orders
                    .retain(|o| o.order_type == OrderType::Work);
                let built = open.planned_orders.drain(..done).map(|o| o.quantity);
                let mut b = SnapshotBuilder::default();
                let node = b.item("gear");
                b.free_stock(&node, built.sum::<Decimal>());
                if done > 0 {
                    snapshot.opening_stock = b.build().opening_stock;
                }
                release(&mut snapshot, &open, firm);
                let second = plan(&snapshot)?;
                assert!(work(&second).is_empty());
                assert!(second.actions.is_empty(), "{:?}", second.actions);
            }
        }
    }
    Ok(())
}

#[test]
fn a_fixed_batch_starts_all_its_units() -> Result<(), PlanError> {
    for method in [PlanningMethod::Mrp, PlanningMethod::Rop] {
        let need = if method == PlanningMethod::Mrp { 90 } else { 0 };
        let mut snapshot = gear(95, need, 5);
        fixed_batch(&mut snapshot, 100);
        snapshot.sources[0].max_order_qty = Some(qty("33.333333"));
        if method == PlanningMethod::Rop {
            snapshot.policies[0].planning_method = method;
            snapshot.policies[0].reorder_point_qty = Some(5.into());
        }
        let sizes = sizes(&plan(&snapshot)?);
        assert_eq!(sizes.iter().map(|s| s.0).sum::<Decimal>(), 100.into());
    }
    Ok(())
}

#[test]
fn a_real_excess_is_still_reported() -> Result<(), PlanError> {
    let mut snapshot = gear(95, 100, 5);
    snapshot.sources[0].order_multiple = Some(Decimal::ONE);
    let first = plan(&snapshot)?;
    release(&mut snapshot, &first, true);
    let second = plan(&snapshot)?;
    assert_eq!(second.actions.len(), 1);
    let message = &second.actions[0];
    assert_eq!(message.action_type, ActionType::ExcessWithinHorizon);
    assert_eq!(message.scheduled_qty, Some(qty("0.7")));
    Ok(())
}

fn job(start: i32, good: i32, received: i32, need: i32, yield_pct: i32) -> PlanningSnapshot {
    let mut snapshot = gear(yield_pct, need, 5);
    let mut b = SnapshotBuilder::default();
    let node = b.item("gear");
    b.work_order(&node, good - received, 4, 5, Some(1));
    snapshot.supplies = b.build().supplies;
    let order: &mut SupplyOccurrence = &mut snapshot.supplies[0];
    order.received_qty = received.into();
    order.start_qty = Some(start.into());
    order.bom_id = snapshot.sources[0].bom_id.clone();
    order.item_source_id = None;
    snapshot
}

#[test]
fn reduction_advice_rounds_the_units_started() -> Result<(), PlanError> {
    // 9 good units need 11.25 starts, which the multiple rounds up to 20.
    let mut snapshot = job(20, 16, 0, 9, 80);
    snapshot.sources[0].order_multiple = Some(10.into());
    let result = plan(&snapshot)?;
    assert!(result.actions.is_empty(), "{:?}", result.actions);

    // The order keeps its own yield after an edit of the source.
    snapshot.sources[0].operation_yields = vec![50.into()];
    let result = plan(&snapshot)?;
    assert!(result.actions.is_empty(), "{:?}", result.actions);

    // 8 good units need one multiple of 10 starts.
    let mut snapshot = job(20, 16, 0, 8, 80);
    snapshot.sources[0].order_multiple = Some(10.into());
    let result = plan(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].action_type, ActionType::DecreaseQty);
    assert_eq!(result.actions[0].scheduled_qty, Some(16.into()));
    assert_eq!(result.actions[0].suggested_qty, Some(8.into()));
    Ok(())
}

#[test]
fn reduction_advice_adds_the_built_units_first() -> Result<(), PlanError> {
    // 8 built and 9 needed are 17 good units, 21.25 starts and 30 with the multiple.
    let mut snapshot = job(40, 32, 8, 9, 80);
    snapshot.sources[0].order_multiple = Some(10.into());
    let result = plan(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].scheduled_qty, Some(24.into()));
    assert_eq!(result.actions[0].suggested_qty, Some((24 - 8).into()));
    Ok(())
}

/// Stock of 5, a reorder point of 5 and a fixed quantity of 10.
fn reorder(sources: &[(&str, u32, u32, i32)]) -> PlanningSnapshot {
    let mut snapshot = gear(100, 0, 0);
    let mut b = SnapshotBuilder::default();
    let node = b.item("gear");
    b.free_stock(&node, 5);
    snapshot.opening_stock = b.build().opening_stock;
    fixed_batch(&mut snapshot, 10);
    snapshot.policies[0].planning_method = PlanningMethod::Rop;
    snapshot.policies[0].reorder_point_qty = Some(5.into());
    let template = snapshot.sources.remove(0);
    for &(id, priority, lead, yield_pct) in sources {
        let mut source = template.clone();
        source.id = ExtKey(id.into());
        source.priority = priority;
        source.lead_time_days = lead;
        source.operation_yields = vec![yield_pct.into()];
        snapshot.sources.push(source);
    }
    snapshot
}

#[test]
fn reorder_level_keeps_the_batch_of_an_equal_priority_source() -> Result<(), PlanError> {
    // The faster source b supplies 10 good units. The yield of a would allow only 5.
    for (sources, good) in [
        (&[("a", 1, 10, 50), ("b", 1, 2, 100)][..], 10),
        (&[("a", 1, 2, 50), ("b", 2, 10, 100)][..], 5),
    ] {
        let mut snapshot = reorder(sources);
        let first = plan(&snapshot)?;
        assert_eq!(sizes(&first), [(10.into(), good.into())]);
        release(&mut snapshot, &first, false);
        if good == 10 {
            snapshot.supplies[0].start_qty = None;
        }
        let second = plan(&snapshot)?;
        assert!(work(&second).is_empty());
        assert!(second.actions.is_empty(), "{:?}", second.actions);
    }

    // The least preferred source does not set the level.
    let mut snapshot = reorder(&[("a", 1, 2, 50), ("b", 2, 10, 100)]);
    snapshot.supplies = job(10, 10, 0, 0, 100).supplies;
    snapshot.supplies[0].start_qty = None;
    let result = plan(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].suggested_qty, Some(5.into()));
    Ok(())
}

#[test]
fn an_item_on_engineering_hold_needs_no_source_for_its_reorder_level() -> Result<(), PlanError> {
    let mut snapshot = reorder(&[]);
    snapshot.policies[0].requires_engineering_def = true;
    snapshot.supplies = job(20, 20, 0, 0, 100).supplies;
    snapshot.supplies[0].start_qty = None;
    let result = plan(&snapshot)?;
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].suggested_qty, Some(10.into()));
    Ok(())
}

#[test]
fn compact_and_full_results_are_equal() -> Result<(), Box<dyn std::error::Error>> {
    let mut snapshot = gear(95, 100, 5);
    snapshot.sources[0].max_order_qty = Some(qty("33.333333"));
    let full = plan(&snapshot)?;
    let compact = plan_compact(&snapshot)?;
    assert_eq!(
        serde_json::to_string(&full)?,
        serde_json::to_string(&compact)?
    );
    for (order, view) in full.planned_orders.iter().zip(compact.planned_orders()) {
        assert_eq!(
            (order.quantity, order.start_qty),
            (view.quantity, view.start_qty)
        );
    }
    let good: Decimal = work(&full).iter().map(|o| o.quantity).sum();
    assert!(good >= 100.into() && work(&full).len() == 4);
    assert_eq!(
        serde_json::from_str::<PlanningResult>(&serde_json::to_string(&compact)?)?,
        full
    );

    // A result without start quantities has equal quantities.
    let mut old = serde_json::to_value(&plan(&gear(100, 10, 5))?)?;
    old["planned_orders"][0]
        .as_object_mut()
        .ok_or("order must be an object")?
        .remove("start_qty");
    let old: PlanningResult = serde_json::from_value(old)?;
    assert_eq!(old.planned_orders[0].start_qty, 10.into());
    Ok(())
}

#[test]
fn old_snapshots_read_as_a_whole_yield() -> Result<(), Box<dyn std::error::Error>> {
    let whole = gear(100, 10, 5);
    let json = serde_json::to_string(&whole)?;
    assert!(!json.contains("\"yield_pct\"") && !json.contains("start_qty"));
    assert_eq!(serde_json::from_str::<PlanningSnapshot>(&json)?, whole);
    let partial = gear(95, 10, 5);
    let json = serde_json::to_string(&partial)?;
    assert_eq!(serde_json::from_str::<PlanningSnapshot>(&json)?, partial);
    Ok(())
}

#[test]
fn a_yield_must_be_positive_and_belong_to_a_make_source() {
    for (index, yield_pct) in [(0, "0"), (0, "-1"), (0, "100.1"), (1, "99")] {
        let mut snapshot = gear(100, 10, 5);
        snapshot.sources[index].operation_yields = vec![qty(yield_pct)];
        let error = validate(&snapshot).unwrap_err();
        assert_eq!(
            error.invalid_snapshot().map(|e| e.0),
            Some("operation_yield_pct")
        );
    }
}

#[test]
fn a_phantom_must_have_a_whole_yield() {
    let mut snapshot = gear(90, 10, 5);
    snapshot.policies[0].phantom = true;
    let error = validate(&snapshot).unwrap_err();
    assert!(error.is_phantom_yield());
    assert_eq!(error.item_source_id(), Some(&snapshot.sources[0].id));
    assert_eq!(error.node().map(|n| n.item_id.0.as_str()), Some("gear"));
    let text = error.to_string();
    assert!(
        text.contains("gear") && text.contains(&snapshot.sources[0].id.0),
        "{text}"
    );
    snapshot.sources[0].operation_yields = vec![100.into()];
    assert!(validate(&snapshot).is_ok());
}

#[test]
fn a_transfer_of_an_assembly_keeps_equal_quantities() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let origin = b.site(&ExtKey("daily".into()));
    let here = b.item("gear");
    let there = b.item_at("gear", &origin);
    let revision = b.bom(&there);
    let made = b.make(&there, &revision, 1);
    b.transfer(&here, &origin, 2);
    b.sale(&here, 10, 9);
    let mut snapshot = b.build();
    let source = snapshot.sources.iter_mut().find(|s| s.id == made).unwrap();
    source.operation_yields = vec![80.into()];
    let result = plan(&snapshot)?;
    let transfer = &result.planned_orders[0];
    assert_eq!(transfer.order_type, OrderType::Transfer);
    assert_eq!(
        (transfer.start_qty, transfer.quantity),
        (10.into(), 10.into())
    );
    let need = result.requirement(&DemandRef::PlannedTransferOrder(transfer.id));
    assert_eq!(need.unwrap().required_qty, 10.into());
    assert_eq!(
        need.unwrap().enables_supply,
        Some(EnabledSupply::PlannedOrder(transfer.id))
    );
    assert_eq!(sizes(&result), [(qty("12.5"), 10.into())]);
    Ok(())
}

#[test]
fn operation_and_component_hand_cases() -> Result<(), PlanError> {
    for (case, need, start, plates, covers, good) in [
        ("M1", 19, "20", "20", None, "19"),
        ("M2", 171, "200", "200", Some("190"), "171"),
        ("M3", 171, "200", "200", Some("200"), "171"),
        ("M4", 171, "200", "200", Some("190"), "171"),
        ("M5", 10, "12", "12", Some("12"), "10"),
        ("M6", 10, "10.526316", "5.370569", None, "10.000001"),
    ] {
        let mut b = SnapshotBuilder::default();
        let gear = b.item("gear");
        let plate = b.item("plate");
        let rev = b.bom(&gear);
        b.make(&gear, &rev, 1);
        b.buy(&plate, 0);
        b.component(&rev, &plate, 1);
        if covers.is_some() {
            let cover = b.item("cover");
            b.buy(&cover, 0);
            b.component(&rev, &cover, 1);
            if case == "M5" {
                b.whole(&cover);
                b.whole(&plate);
                b.whole(&gear);
            }
        }
        b.sale(&gear, need, 10);
        let mut input = b.build();
        let source = &mut input.sources[0];
        source.operation_yields = vec![95.into()];
        let lines = &mut input.boms[0].components;
        if covers.is_some() {
            source.operation_yields.push(90.into());
            lines[1].operation_index = 1;
            if matches!(case, "M3" | "M5") {
                lines[1].component_yield_pct = 95.into();
            }
        }
        if case == "M6" {
            lines[0].quantity_per_unit = qty("0.5");
            lines[0].component_yield_pct = 98.into();
        }
        if case == "M4" {
            let mut capacity = CapacityInput::default();
            let center = ExtKey("shop".into());
            let day = CapacityDay {
                station_s: 86400,
                bucket_s: 86400,
            };
            capacity.work_centers.insert(
                center.clone(),
                WorkCenterCapacity {
                    number: "shop".into(),
                    unlimited: false,
                    weekly: [day; 7],
                    dates: BTreeMap::new(),
                },
            );
            capacity.routes.insert(
                rev.clone(),
                ["press", "bench"]
                    .map(|name| CapacityOperation {
                        bom_operation_id: ExtKey(name.into()),
                        work_center_id: center.clone(),
                        setup_s: 0.into(),
                        run_rate: 10.into(),
                    })
                    .to_vec(),
            );
            input.capacity = Some(capacity);
        }
        let result = plan(&input)?;
        assert_eq!(sizes(&result), [(qty(start), qty(good))], "{case}");
        let need = |item: &str| {
            result
                .requirements
                .iter()
                .find(|r| r.node.item_id.0 == item)
                .map(|r| r.required_qty)
        };
        assert_eq!(need("plate"), Some(qty(plates)), "{case}");
        assert_eq!(need("cover"), covers.map(qty), "{case}");
        if case == "M4" {
            let seconds = |step: &str| {
                result
                    .planned_order_loads
                    .iter()
                    .filter(|l| l.bom_operation_id.0 == step)
                    .map(|l| l.load_s)
                    .sum::<i64>()
            };
            assert_eq!((seconds("press"), seconds("bench")), (72000, 68400));
        }
    }
    Ok(())
}

#[test]
fn product_rounds_after_every_operation_and_rejects_zero() {
    let mut input = gear(100, 1, 10);
    let source = &mut input.sources[0];
    source.operation_yields.clear();
    assert_eq!(source.item_yield(), qty("100"));
    source.operation_yields = vec![qty("0.000001"), qty("50"), qty("50")];
    assert_eq!(source.item_yield(), qty("0.000001"));
    source.operation_yields.push(qty("49"));
    assert!(validate(&input).is_err());
}
