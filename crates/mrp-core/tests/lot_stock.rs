//! Free lot stock in chronological netting.

use mrp_core::{
    ActionTarget, ActionType, ExpiringStock, ExtKey, LotSizingRule, PeggingType, PlanError,
    PlanningMethod, PlanningSnapshot, SafetyStockPolicy, SupplyRef, TriggerType,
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
fn a_job_cannot_use_a_part_after_expiry() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let part = b.item("part");
    let product = b.item("product");
    b.buy(&product, 1);
    b.buy(&part, 1);
    b.free_stock(&part, 0);
    let job = b.work_order(&product, 1, 6, 7, Some(1));
    b.work_order_input(&job, &part, 1, 6);
    let mut s = b.build();
    s.supplies[0].mrp_dates = Some(mrp_core::MrpDates {
        start: day(2),
        due: day(3),
    });
    let lot = add_lot(&mut s, "old", 1, 3);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    assert!(result.peggings.iter().all(|p| p.supply != lot));
    Ok(())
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
fn only_the_early_sale_uses_the_lot() -> Result<(), Box<dyn std::error::Error>> {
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
    assert_eq!(result.actions.len(), 1);
    let message = &result.actions[0];
    assert_eq!(message.node, s.opening_stock[0].node);
    assert_eq!(serde_json::to_value(message.action_type)?, "expiring_stock");
    assert_eq!(
        message.target,
        ActionTarget::LotInventory(ExtKey("A".into()))
    );
    assert_eq!(message.scheduled_date, Some(day(5)));
    assert_eq!(message.scheduled_qty, Some(6.into()));
    assert_eq!(message.suggested_date, None);
    assert_eq!(message.suggested_qty, None);
    assert!(message.reason.contains("Lot A"));
    assert!(message.reason.contains("6 units"));
    assert!(message.reason.contains(&day(5).to_string()));
    Ok(())
}

#[test]
fn expiry_triggers_a_hard_shortage_and_refill_without_demand() -> Result<(), PlanError> {
    let mut s = snapshot(0, &[]);
    add_lot(&mut s, "A", 10, 5);
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;
    s.policies[0].safety_stock_qty = 10.into();
    for (lead, recovery) in [(1, 6), (8, 8)] {
        s.sources[0].lead_time_days = lead;
        let result = plan(&s)?;
        let shortages: Vec<_> = result.actions_by_type(ActionType::Shortage).collect();
        assert_eq!(shortages.len(), 1);
        let shortage = shortages[0];
        assert_eq!(shortage.target, ActionTarget::ItemSitePool);
        assert_eq!(shortage.scheduled_date, Some(day(6)));
        assert_eq!(shortage.scheduled_qty, Some(10.into()));
        assert_eq!(shortage.suggested_date, Some(day(recovery)));
        assert_eq!(result.planned_orders.len(), 1);
        let refill = &result.planned_orders[0];
        assert_eq!(refill.trigger_type, TriggerType::SafetyStockRefill);
        assert_eq!(refill.quantity, 10.into());
        assert_eq!(refill.available_date, day(recovery));
        assert_eq!(refill.projected_available_date, Some(day(recovery)));
    }
    Ok(())
}

#[test]
fn fully_consumed_lot_does_not_reopen_the_refill_cutoff() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    let bom = b.bom(&item);
    b.make(&item, &bom, 1);
    b.free_stock(&item, 0);
    b.sale(&item, 10, 0);
    b.po(&item, 9, 1);
    b.po(&item, 1, 10);
    let mut s = b.build();
    let lot = add_lot(&mut s, "A", 10, 0);
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;
    s.policies[0].safety_stock_qty = 10.into();
    s.sources[0].lead_time_fixed_days = Some(0.into());
    s.sources[0].lead_time_per_unit_days = Some(1.into());

    // On day 0 both receipts fall within the ten-day lead time. Rechecking
    // on day 1 would shorten the cutoff to one day and duplicate the last unit.
    let result = plan(&s)?;
    assert_eq!(result.peggings[0].supply, lot);
    assert_eq!(result.peggings[0].pegged_qty, 10.into());
    assert_eq!(result.planned_orders, []);
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].action_type, ActionType::Shortage);
    assert_eq!(result.actions[0].suggested_date, Some(day(10)));
    Ok(())
}

#[test]
fn phantom_reports_unused_lot_without_shortage_or_receipt_advice() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let kit = b.item("kit");
    let part = b.item("part");
    let bom = b.bom(&kit);
    b.component(&bom, &part, 1);
    b.make(&kit, &bom, 1);
    b.buy(&part, 1);
    b.free_stock(&kit, 0);
    b.sale(&kit, 2, 3);
    b.po(&kit, 4, 1);
    let mut s = b.build();
    s.policies[0].phantom = true;
    add_lot(&mut s, "A", 7, 5);

    let result = plan(&s)?;
    assert_eq!(result.actions.len(), 1);
    let message = &result.actions[0];
    assert_eq!(message.node, kit);
    assert_eq!(message.action_type, ActionType::ExpiringStock);
    assert_eq!(
        message.target,
        ActionTarget::LotInventory(ExtKey("A".into()))
    );
    assert_eq!(message.scheduled_date, Some(day(5)));
    assert_eq!(message.scheduled_qty, Some(7.into()));
    Ok(())
}

#[test]
fn expiry_on_the_display_horizon_is_reported_but_one_day_later_is_silent() -> Result<(), PlanError>
{
    let mut s = snapshot(0, &[]);
    s.display_horizon_date = day(6);
    add_lot(&mut s, "A", 2, 5);
    add_lot(&mut s, "B", 3, 6);
    let result = plan(&s)?;
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].action_type, ActionType::ExpiringStock);
    assert_eq!(result.actions[0].scheduled_date, Some(day(5)));
    assert_eq!(result.actions[0].scheduled_qty, Some(2.into()));
    Ok(())
}

#[test]
fn expiry_protects_the_receipt_even_after_the_lot_leaves_the_queue() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("part");
    b.buy(&item, 1);
    b.free_stock(&item, 0);
    b.po(&item, 16, 3);
    b.sale(&item, 4, 7);
    let mut s = b.build();
    add_lot(&mut s, "A", 10, 5);
    s.policies[0].safety_stock_policy = SafetyStockPolicy::Hard;
    s.policies[0].safety_stock_qty = 10.into();
    let result = plan(&s)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.actions.len(), 2);
    assert_eq!(result.actions[0].action_type, ActionType::DecreaseQty);
    assert!(matches!(
        result.actions[0].target,
        ActionTarget::PurchaseOrderLine(_)
    ));
    assert_eq!(result.actions[0].suggested_qty, Some(14.into()));
    assert_eq!(result.actions[1].action_type, ActionType::ExpiringStock);
    assert_eq!(result.actions[1].scheduled_date, Some(day(5)));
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
