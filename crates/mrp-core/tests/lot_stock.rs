//! Free lot stock in chronological netting.

use mrp_core::{
    ExpiringStock, ExtKey, LotSizingRule, PeggingType, PlanError, PlanningMethod, PlanningSnapshot,
    SupplyRef,
    fixture::{SnapshotBuilder, day},
    plan,
};

fn snapshot(free: i32, sales: &[(i32, i32)]) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.buy(&item, 1);
    b.free_stock(&item, free);
    for &(qty, date) in sales {
        b.sale(&item, qty, date);
    }
    b.build()
}

fn add_lot(s: &mut PlanningSnapshot, id: &str, qty: i32, last_day: i32) -> SupplyRef {
    let stock = &mut s.opening_stock[0];
    let lot_id = ExtKey(id.into());
    stock.expiring.insert(
        lot_id.clone(),
        ExpiringStock {
            free_qty: qty.into(),
            last_usable_date: day(last_day),
        },
    );
    SupplyRef::LotInventory {
        node: stock.node.clone(),
        lot_id,
    }
}

#[test]
fn soft_pegs_use_expiry_then_lot_id_then_aggregate() -> Result<(), PlanError> {
    for (first, second, last_day) in [("A", "B", 10), ("B", "A", 10), ("A", "B", 5)] {
        let mut s = snapshot(10, &[(7, 3)]);
        let a = add_lot(&mut s, first, 2, 5);
        let b = add_lot(&mut s, second, 3, last_day);
        let free = SupplyRef::AggregatedInventory(s.opening_stock[0].node.clone());
        let result = plan(&s)?;
        let pegs: Vec<_> = result
            .peggings
            .iter()
            .map(|peg| {
                assert_eq!(peg.pegging_type, PeggingType::Soft);
                assert_eq!(peg.effective_avail_date, None);
                (&peg.supply, peg.pegged_qty)
            })
            .collect();
        assert_eq!(pegs, [(&a, 2.into()), (&b, 3.into()), (&free, 2.into())]);
    }
    Ok(())
}

#[test]
fn sale_after_last_usable_day_needs_a_planned_order() -> Result<(), PlanError> {
    let mut s = snapshot(0, &[(10, 7)]);
    let lot = add_lot(&mut s, "A", 10, 5);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.quantity, 10.into());
    assert_eq!(result.peggings.len(), 1);
    assert_eq!(result.peggings[0].supply, SupplyRef::Planned(order.id));
    assert_eq!(result.peggings[0].pegged_qty, 10.into());

    s.demands[0].need_date = day(5);
    let last_day = plan(&s)?;
    assert!(last_day.planned_orders.is_empty());
    assert_eq!(last_day.peggings[0].supply, lot);
    Ok(())
}

#[test]
fn only_the_early_sale_uses_the_lot() -> Result<(), PlanError> {
    let mut s = snapshot(0, &[(4, 3), (4, 7)]);
    let lot = add_lot(&mut s, "A", 10, 5);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.quantity, 4.into());
    assert_eq!(result.peggings.len(), 2);
    for (i, (date, supply)) in [(3, lot), (7, SupplyRef::Planned(order.id))]
        .into_iter()
        .enumerate()
    {
        let peg = &result.peggings[i];
        assert_eq!(result.requirements[i].need_date, day(date));
        assert_eq!(peg.requirement_id, result.requirements[i].id);
        assert_eq!(peg.supply, supply);
        assert_eq!(peg.pegged_qty, 4.into());
        assert_eq!(peg.pegging_type, PeggingType::Soft);
    }
    Ok(())
}

#[test]
fn reorder_counts_lot_stock_on_the_snapshot_date() -> Result<(), PlanError> {
    let mut s = snapshot(0, &[]);
    add_lot(&mut s, "A", 6, 0);
    let policy = &mut s.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.reorder_point_qty = Some(5.into());
    policy.lot_sizing_rule = LotSizingRule::MinMax;
    policy.max_stock_qty = Some(10.into());
    assert!(plan(&s)?.planned_orders.is_empty());
    Ok(())
}

#[test]
fn missing_expiring_field_plans_like_an_empty_map() -> Result<(), Box<dyn std::error::Error>> {
    let s = snapshot(3, &[(7, 3)]);
    let result = plan(&s)?;

    // Three on hand leave four to buy with one day of lead time.
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.order_type, mrp_core::OrderType::Purchase);
    assert_eq!(order.quantity, 4.into());
    assert_eq!(order.required_release_date, day(2));
    assert_eq!(order.release_date, day(2));
    assert_eq!(order.available_date, day(3));

    assert_eq!(result.requirements.len(), 1);
    let sale = &result.requirements[0];
    assert_eq!(sale.demand, s.demands[0].demand);
    assert_eq!(sale.need_date, day(3));
    assert_eq!(sale.required_qty, 7.into());
    assert_eq!(sale.covered_on_time_qty, 7.into());

    let stock = SupplyRef::AggregatedInventory(s.opening_stock[0].node.clone());
    let purchase = SupplyRef::Planned(order.id);
    assert_eq!(result.peggings.len(), 2);
    for (peg, (supply, qty)) in result.peggings.iter().zip([(stock, 3), (purchase, 4)]) {
        assert_eq!(peg.requirement_id, sale.id);
        assert_eq!(peg.pegging_type, PeggingType::Soft);
        assert_eq!(peg.supply, supply);
        assert_eq!(peg.pegged_qty, qty.into());
        assert!(!peg.late);
    }
    assert_eq!(result.actions, []);

    let json = serde_json::to_value(&s)?;
    assert!(json["opening_stock"][0].get("expiring").is_none());
    assert_eq!(plan(&serde_json::from_value(json)?)?, result);
    Ok(())
}

#[test]
fn a_free_lot_cannot_back_a_hard_allocation() {
    let mut s = snapshot(0, &[(1, 3)]);
    let supply = add_lot(&mut s, "A", 1, 5);
    s.hard_allocations.push(mrp_core::HardAllocation {
        allocation_line_id: ExtKey("allocation".into()),
        supply,
        demand: s.demands[0].demand.clone(),
        open_qty: 1.into(),
    });
    assert!(
        plan(&s).is_err_and(|e| matches!(e.invalid_snapshot(), Some(("allocation supply", _))))
    );
}

#[test]
fn refill_excludes_expired_stock_even_when_a_sale_is_fully_reserved() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.buy(&item, 1);
    let reserved = b.hard_inventory(&item, 1);
    let sale = b.sale(&item, 1, 6);
    b.hard_allocation(&reserved, &sale, 1);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 3.into();
    add_lot(&mut s, "A", 3, 5);

    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let refill = &result.planned_orders[0];
    assert_eq!(
        refill.trigger_type,
        mrp_core::TriggerType::SafetyStockRefill
    );
    assert_eq!(refill.available_date, day(6));
    assert_eq!(refill.quantity, 3.into());
    Ok(())
}
