//! Dated routes and dependencies across source changes.

use mrp_core::{
    DemandRef, ExtKey, LotSizingRule, NodeKey, OrderType, PlanError, PlanningMethod,
    PlanningSnapshot, PoolNodeKey, SupplyRef, TriggerType,
    fixture::{SnapshotBuilder, day},
    plan, validate,
};

fn validation_error(mut s: PlanningSnapshot, node: &PoolNodeKey) -> PlanError {
    let expected = NodeKey {
        item_id: node.item_id.clone(),
        site_location_id: node.site_location_id.clone(),
    };
    let original = validate(&s);
    s.sources.reverse();
    let (Err(error), Err(reversed)) = (original, validate(&s)) else {
        unreachable!("validation must fail in both source orders");
    };
    assert_eq!(error.node(), Some(&expected));
    assert_eq!(reversed.node(), Some(&expected));
    // Compare the full diagnostic before any optional backtrace.
    assert_eq!(
        error.to_string().lines().next(),
        reversed.to_string().lines().next()
    );
    error
}

fn assert_route_context(error: &PlanError, offset: i32, sources: &[ExtKey]) {
    let message = error.to_string();
    let context = format!(" on {} with sources {sources:?}", day(offset));
    assert!(
        message
            .lines()
            .next()
            .is_some_and(|line| line.ends_with(&context)),
        "{message}"
    );
}

#[test]
fn past_due_sale_uses_the_source_effective_on_snapshot_day() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let source = b.buy(&item, 1);
    b.sale(&item, 1, -2);
    let mut s = b.build();
    s.sources[0].effective_date = Some(day(0));
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].item_source_id, source);
    assert_eq!(result.requirements[0].need_date, day(-2));
    Ok(())
}

#[test]
fn retained_input_uses_the_source_expiring_on_the_horizon() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let gear = b.item("gear");
    b.buy(&pump, 1);
    let source = b.buy(&gear, 1);
    let sale = b.sale(&pump, 1, 1);
    let job = b.work_order(&pump, 1, 3, 4, Some(1));
    b.hard_allocation(&job, &sale, 1);
    b.work_order_input(&job, &gear, 1, 3);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    s.sources[1].expiration_date = Some(day(1));
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.item_source_id, source);
    assert_eq!(order.available_date, day(3));
    Ok(())
}

#[test]
fn successor_make_without_a_revision_names_its_first_day_and_source() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    let revision = b.bom(&item);
    let make = b.make(&item, &revision, 1);
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(9));
    s.sources[1].effective_date = Some(day(10));
    s.boms.clear();
    let error = validation_error(s, &item);
    assert!(error.is_missing_route(), "{error}");
    assert_route_context(&error, 10, &[make]);
}

#[test]
fn successor_transfer_requires_a_policy_at_its_origin() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let calendar = b.calendar(127);
    let site = b.site(&calendar);
    let origin = b.item_at("gear", &site);
    b.buy(&item, 1);
    b.transfer(&item, &site, 1);
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(9));
    s.sources[1].effective_date = Some(day(10));
    s.policies.pop();
    let error = validation_error(s, &origin);
    assert!(error.is_missing_policy(), "{error}");
}

#[test]
fn gap_uses_the_last_earlier_source() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let calendar = b.calendar(127);
    let site = b.site(&calendar);
    let item = b.item_at("gear", &site);
    let first = b.buy(&item, 1);
    b.buy(&item, 2);
    b.sale(&item, 1, 10);
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(9));
    s.sources[1].effective_date = Some(day(11));
    for _ in 0..2 {
        assert_eq!(plan(&s)?.planned_orders[0].item_source_id, first);
        s.sources.reverse();
    }
    Ok(())
}

#[test]
fn overlap_uses_the_lower_source_id_on_the_only_shared_day() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let sources = [b.buy(&item, 1), b.buy(&item, 2)];
    b.sale(&item, 1, 10);
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(10));
    s.sources[1].effective_date = Some(day(10));
    let expected = sources[0].clone().min(sources[1].clone());
    for _ in 0..2 {
        validate(&s)?;
        assert_eq!(plan(&s)?.planned_orders[0].item_source_id, expected);
        s.sources.reverse();
    }
    Ok(())
}

#[test]
fn gap_at_the_start_uses_the_first_later_source() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let source = b.buy(&item, 1);
    b.buy(&item, 2);
    b.sale(&item, 1, 0);
    let mut s = b.build();
    s.sources[0].effective_date = Some(day(1));
    s.sources[1].effective_date = Some(day(2));
    s.sources.reverse();
    assert_eq!(plan(&s)?.planned_orders[0].item_source_id, source);
    Ok(())
}

#[test]
fn opposite_transfers_on_disjoint_days_still_form_a_cycle() {
    let mut b = SnapshotBuilder::default();
    let calendar = b.calendar(127);
    let site = b.site(&calendar);
    let first = b.item("gear");
    let second = b.item_at("gear", &site);
    b.transfer(&first, &site, 1);
    b.buy(&first, 1);
    b.buy(&second, 1);
    b.transfer(&second, &first.site_location_id, 1);
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(9));
    s.sources[1].effective_date = Some(day(10));
    s.sources[2].expiration_date = Some(day(9));
    s.sources[3].effective_date = Some(day(10));
    let error = plan(&s).unwrap_err();
    assert!(error.is_cycle(), "{error}");
}

#[test]
fn phantom_can_use_a_make_route_that_ends_before_a_buy_route() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("kit");
    let revision = b.bom(&item);
    b.make(&item, &revision, 1);
    b.buy(&item, 1);
    b.sale(&item, 1, 10);
    let mut s = b.build();
    s.policies[0].phantom = true;
    s.sources[0].expiration_date = Some(day(9));
    s.sources[1].effective_date = Some(day(10));
    plan(&s)?;
    Ok(())
}

#[test]
fn fenced_release_keeps_the_source_valid_on_the_need_date() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let first = b.buy(&item, 1);
    b.buy(&item, 2);
    b.sale(&item, 1, 8);
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(9));
    s.sources[1].effective_date = Some(day(10));
    s.policies[0].planning_time_fence_days = 11;
    let result = plan(&s)?;
    assert_eq!(result.planned_orders[0].item_source_id, first);
    assert_eq!(result.planned_orders[0].release_date, day(11));
    Ok(())
}

fn change_on_day_ten(b: SnapshotBuilder) -> PlanningSnapshot {
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(9));
    s.sources[1].effective_date = Some(day(10));
    s
}

#[test]
fn shortages_use_the_lead_and_lot_limits_of_each_vendor() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let first = b.buy(&item, 1);
    let second = b.buy(&item, 4);
    b.sale(&item, 2, 8);
    b.sale(&item, 9, 12);
    let mut s = change_on_day_ten(b);
    s.sources[0].vendor_id = Some(ExtKey("A".into()));
    s.sources[1].vendor_id = Some(ExtKey("B".into()));
    s.sources[1].min_order_qty = 5.into();
    s.sources[1].max_order_qty = Some(8.into());
    s.sources[1].order_multiple = Some(2.into());

    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 3);
    let a = &result.planned_orders[0];
    assert_eq!(a.item_source_id, first);
    assert_eq!(a.vendor_id, s.sources[0].vendor_id);
    assert_eq!(a.quantity, 2.into());
    assert_eq!((a.release_date, a.available_date), (day(7), day(8)));
    for lot in &result.planned_orders[1..] {
        assert_eq!(lot.item_source_id, second);
        assert_eq!(lot.vendor_id, s.sources[1].vendor_id);
        assert_eq!(lot.quantity, 6.into());
        assert_eq!((lot.release_date, lot.available_date), (day(8), day(12)));
    }
    s.sources.reverse();
    assert_eq!(plan(&s)?, result);
    Ok(())
}

#[test]
fn late_receipt_beats_the_purchase_attainable_with_the_new_lead() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.buy(&item, 15);
    b.sale(&item, 2, 12);
    let receipt = b.po(&item, 2, 14);
    let result = plan(&change_on_day_ten(b))?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.peggings[0].supply, receipt);
    Ok(())
}

#[test]
fn transfer_then_make_creates_separate_dispatch_and_component_needs() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let calendar = b.calendar(127);
    let site = b.site(&calendar);
    let origin = b.item_at("pump", &site);
    let part = b.item("gear");
    let bom = b.bom(&item);
    b.component(&bom, &part, 2);
    let transfer = b.transfer(&item, &site, 1);
    let make = b.make(&item, &bom, 4);
    b.buy(&origin, 1);
    b.buy(&part, 1);
    b.sale(&item, 3, 8);
    b.sale(&item, 5, 12);
    let result = plan(&change_on_day_ten(b))?;
    let moved = &result.planned_orders[0];
    let made = &result.planned_orders[1];
    assert_eq!(moved.item_source_id, transfer);
    assert_eq!(moved.order_type, OrderType::Transfer);
    assert_eq!(moved.src_site_location_id, Some(site));
    assert_eq!(made.item_source_id, make);
    assert_eq!(made.order_type, OrderType::Work);
    assert_eq!(made.bom_revision_id, Some(bom));
    assert_eq!(result.requirements.len(), 4);
    for (demand, node, qty, date) in [
        (DemandRef::PlannedTransferOrder(moved.id), origin, 3, 7),
        (DemandRef::PlannedWorkOrder(made.id), part, 10, 8),
    ] {
        let row = result.requirement(&demand);
        assert_eq!(
            row.map(|r| (&r.node, r.required_qty, r.need_date)),
            Some((&node, qty.into(), day(date)))
        );
    }
    Ok(())
}

#[test]
fn poq_uses_each_sources_multiple_and_reuses_surplus() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    let first = b.buy(&item, 2);
    let second = b.buy(&item, 3);
    b.sale(&item, 2, 12);
    b.sale(&item, 3, 15);
    let mut s = change_on_day_ten(b);
    s.sources[1].expiration_date = Some(day(13));
    s.sources[2].effective_date = Some(day(14));
    s.sources[1].order_multiple = Some(4.into());
    s.sources[2].order_multiple = Some(10.into());
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 2);
    let a = &result.planned_orders[0];
    let b = &result.planned_orders[1];
    assert_eq!(a.item_source_id, first);
    assert_eq!(
        (a.quantity, a.release_date, a.available_date),
        (4.into(), day(10), day(12))
    );
    assert_eq!(b.item_source_id, second);
    assert_eq!(
        (b.quantity, b.release_date, b.available_date),
        (10.into(), day(12), day(15))
    );
    assert_eq!(result.requirements.len(), 2);
    let pegs: Vec<_> = result
        .peggings
        .iter()
        .map(|p| (p.requirement_id, &p.supply, p.pegged_qty))
        .collect();
    let early = result.requirements[0].id;
    let late = result.requirements[1].id;
    assert_eq!(
        pegs,
        [
            (early, &SupplyRef::Planned(a.id), 2.into()),
            (late, &SupplyRef::Planned(a.id), 2.into()),
            (late, &SupplyRef::Planned(b.id), 1.into()),
        ]
    );
    Ok(())
}

#[test]
fn poq_lot_ends_at_a_changeover_to_a_shorter_lead() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let first = b.buy(&item, 15);
    let second = b.buy(&item, 1);
    b.sale(&item, 2, 8);
    b.sale(&item, 3, 12);
    let mut s = change_on_day_ten(b);
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    let result = plan(&s)?;
    let lots: Vec<_> = result
        .planned_orders
        .iter()
        .map(|o| (&o.item_source_id, o.quantity, o.available_date))
        .collect();
    assert_eq!(
        lots,
        [(&first, 2.into(), day(15)), (&second, 3.into(), day(12))]
    );
    Ok(())
}

#[test]
fn row_116_poq_lot_ends_at_a_changeover_to_a_longer_lead() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let first = b.buy(&item, 1);
    let second = b.buy(&item, 15);
    b.sale(&item, 2, 8);
    b.sale(&item, 3, 12);
    let mut s = change_on_day_ten(b);
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 2);
    let a = &result.planned_orders[0];
    let b = &result.planned_orders[1];
    assert_eq!(a.item_source_id, first);
    assert_eq!(
        (a.quantity, a.release_date, a.available_date),
        (2.into(), day(7), day(8))
    );
    assert_eq!(b.item_source_id, second);
    assert_eq!(
        (b.quantity, b.release_date, b.available_date),
        (3.into(), day(0), day(15))
    );
    let pegs: Vec<_> = result
        .pegs(result.requirements[1].id)
        .map(|p| (&p.supply, p.pegged_qty))
        .collect();
    assert_eq!(pegs, [(&SupplyRef::Planned(b.id), 3.into())]);
    Ok(())
}

#[test]
fn row_117_poq_keeps_one_lot_when_the_source_changes_after_the_period() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let first = b.buy(&item, 1);
    b.buy(&item, 15);
    b.sale(&item, 2, 2);
    b.sale(&item, 3, 4);
    let mut s = change_on_day_ten(b);
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let lot = &result.planned_orders[0];
    assert_eq!(lot.item_source_id, first);
    assert_eq!((lot.quantity, lot.available_date), (5.into(), day(2)));
    Ok(())
}

#[test]
fn row_118_poq_combines_needs_until_the_source_changes() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let first = b.buy(&item, 1);
    let second = b.buy(&item, 1);
    b.sale(&item, 2, 8);
    b.sale(&item, 1, 9);
    b.sale(&item, 3, 12);
    let mut s = change_on_day_ten(b);
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    let result = plan(&s)?;
    let lots: Vec<_> = result
        .planned_orders
        .iter()
        .map(|o| (&o.item_source_id, o.quantity, o.available_date))
        .collect();
    assert_eq!(
        lots,
        [(&first, 3.into(), day(8)), (&second, 3.into(), day(12))]
    );
    Ok(())
}

#[test]
fn reorder_uses_snapshot_day_and_safety_stock_uses_refill_day() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let first = b.buy(&item, 13);
    let second = b.buy(&item, 1);
    b.free_stock(&item, 3);
    b.sale(&item, 3, 12);
    let mut s = change_on_day_ten(b);
    s.policies[0].planning_method = PlanningMethod::Rop;
    s.policies[0].lot_sizing_rule = LotSizingRule::MinMax;
    s.policies[0].reorder_point_qty = Some(4.into());
    s.policies[0].max_stock_qty = Some(6.into());
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let reorder = &result.planned_orders[0];
    assert_eq!(reorder.trigger_type, TriggerType::RopTrigger);
    assert_eq!(reorder.item_source_id, first);
    assert_eq!(reorder.available_date, day(13));

    s.policies[0].planning_method = PlanningMethod::Mrp;
    s.policies[0].lot_sizing_rule = LotSizingRule::L4l;
    s.policies[0].safety_stock_qty = 3.into();
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let refill = &result.planned_orders[0];
    assert_eq!(refill.trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(refill.item_source_id, second);
    assert_eq!(refill.available_date, day(12));
    Ok(())
}

#[test]
fn late_component_delays_work_by_the_selected_production_lead() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let part = b.item("gear");
    let bom = b.bom(&item);
    b.component(&bom, &part, 1);
    let first = b.make(&item, &bom, 1);
    let second = b.make(&item, &bom, 4);
    b.buy(&part, 15);
    b.sale(&item, 1, 8);
    b.sale(&item, 1, 12);
    let result = plan(&change_on_day_ten(b))?;
    let orders: Vec<_> = result.planned_orders_for_node(&item).collect();
    assert_eq!(orders.len(), 2);
    for (i, source, release, projected) in [(0, first, 7, 16), (1, second, 8, 19)] {
        let work = orders[i];
        assert_eq!(work.item_source_id, source);
        assert_eq!(work.release_date, day(release));
        let component = result.requirement(&DemandRef::PlannedWorkOrder(work.id));
        assert_eq!(
            component.and_then(|r| r.projected_coverage_date),
            Some(day(15))
        );
        assert_eq!(work.projected_available_date, Some(day(projected)));
        assert_eq!(
            result.requirements[i].projected_coverage_date,
            Some(day(projected))
        );
    }
    Ok(())
}

#[test]
fn phantom_explodes_the_bom_on_each_need_date() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let kit = b.item("kit");
    let gear = b.item("gear");
    let bolt = b.item("bolt");
    let first = b.bom(&kit);
    let second = b.bom(&kit);
    b.component(&first, &gear, 2);
    b.component(&second, &bolt, 3);
    b.make(&kit, &first, 1);
    b.make(&kit, &second, 1);
    b.buy(&gear, 1);
    b.buy(&bolt, 1);
    b.sale(&kit, 1, 9);
    b.sale(&kit, 1, 10);
    let mut s = change_on_day_ten(b);
    s.policies[0].phantom = true;
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 2);
    for (node, qty, date) in [(gear, 2, 9), (bolt, 3, 10)] {
        let mut lots = result.planned_orders_for_node(&node);
        assert_eq!(
            lots.next().map(|o| (o.quantity, o.available_date)),
            Some((qty.into(), day(date)))
        );
        assert!(lots.next().is_none());
    }
    Ok(())
}

#[test]
fn purchase_advice_matches_the_vendor_on_the_receipt_day() -> Result<(), PlanError> {
    for (scheduled, quantity, suggested) in [(8, 3, 13), (10, 8, 11)] {
        let mut b = SnapshotBuilder::default();
        let item = b.item("gear");
        b.buy(&item, 1);
        b.buy(&item, 2);
        b.po(&item, 12, scheduled);
        b.sale(&item, 3, 13);
        let fridays = b.calendar(0b001_0000);
        let mut s = change_on_day_ten(b);
        s.sources[0].vendor_id = Some(ExtKey("A".into()));
        s.sources[1].vendor_id = Some(ExtKey("B".into()));
        s.supplies[0].vendor_id = s.sources[1].vendor_id.clone();
        s.sources[0].min_order_qty = 10.into();
        s.sources[1].min_order_qty = 5.into();
        s.sources[1].order_multiple = Some(4.into());
        s.sources[1].vendor_calendar_id = Some(fridays.clone());
        s.supplies[0].vendor_calendar_id = Some(fridays);

        let result = plan(&s)?;
        assert_eq!(result.actions.len(), 2);
        assert_eq!(result.actions[0].suggested_qty, Some(quantity.into()));
        assert_eq!(result.actions[1].suggested_date, Some(day(suggested)));
        s.sources.reverse();
        assert_eq!(plan(&s)?, result);
    }
    Ok(())
}

#[test]
fn expired_make_source_keeps_the_firm_dates_and_frozen_component()
-> Result<(), Box<dyn std::error::Error>> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let gear = b.item("gear");
    let bom = b.bom(&pump);
    b.component(&bom, &gear, 99);
    let expired = b.make(&pump, &bom, 2);
    b.buy(&pump, 1);
    b.buy(&gear, 1);
    let firm = b.firm_planned_order(&pump, 2, 6, OrderType::Work);
    let frozen = b.firm_planned_order_line(&firm, &gear, 5, 4);
    let sale = b.sale(&pump, 2, 6);
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(-1));
    s.supplies[0].start_date = Some(day(4));
    s.supplies[0].remaining_run_days = Some(2);
    s.supplies[0].item_source_id = Some(expired.clone());
    let restored: PlanningSnapshot = serde_json::from_value(serde_json::to_value(&s)?)?;
    assert_eq!(restored.supplies[0].item_source_id, Some(expired));

    let result = plan(&restored)?;
    let demand = result.requirement(&sale).ok_or("missing sale")?;
    assert_eq!(demand.projected_coverage_date, Some(day(6)));
    assert_eq!(
        result.pegs(demand.id).next().map(|p| &p.supply),
        Some(&firm)
    );
    let input = result.requirement(&frozen).ok_or("missing frozen line")?;
    assert_eq!((input.required_qty, input.need_date), (5.into(), day(4)));
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].node, gear);
    Ok(())
}

#[test]
fn receipt_limits_and_calendar_follow_physical_arrival_before_processing() -> Result<(), PlanError>
{
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.buy(&item, 1);
    b.po(&item, 12, 9);
    b.sale(&item, 3, 13);
    let fridays = b.calendar(0b001_0000);
    let mut s = change_on_day_ten(b);
    s.sources[0].vendor_calendar_id = Some(fridays);
    s.sources[0].min_order_qty = 7.into();
    s.sources[1].vendor_id = Some(ExtKey("other".into()));
    s.policies[0].planning_time_fence_days = 10;
    s.policies[0].gr_processing_days = 1;
    s.supplies[0].gr_processing_days = 1;
    s.supplies[0].available_date = Some(day(10));

    for revised in [false, true] {
        if revised {
            s.supplies[0].fixed_receipt_date = Some(day(10));
            s.supplies[0].available_date = Some(day(11));
            s.supplies[0].revised_eta_date = Some(day(9));
        }
        let result = plan(&s)?;
        assert_eq!(result.actions.len(), 2);
        assert_eq!(result.actions[0].scheduled_date, Some(day(10)));
        assert_eq!(result.actions[0].suggested_qty, Some(7.into()));
        assert_eq!(result.actions[1].suggested_date, Some(day(11)));
    }
    Ok(())
}

#[test]
fn unplanned_node_uses_only_the_matching_vendor_for_purchase_limits() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.buy(&item, 2);
    b.po(&item, 12, 3);
    b.sale(&item, 3, 3);
    let mut s = b.build();
    s.policies[0].planning_method = PlanningMethod::None;
    s.sources[0].vendor_id = Some(ExtKey("A".into()));
    s.sources[1].vendor_id = Some(ExtKey("B".into()));
    s.supplies[0].vendor_id = s.sources[1].vendor_id.clone();
    s.sources[1].min_order_qty = 7.into();
    assert_eq!(plan(&s)?.actions[0].suggested_qty, Some(7.into()));
    s.sources[0].vendor_id = s.sources[1].vendor_id.clone();
    assert_eq!(plan(&s)?.actions[0].suggested_qty, Some(3.into()));
    Ok(())
}

#[test]
fn reserved_purchase_after_the_horizon_uses_its_own_vendor_calendar() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.buy(&item, 2);
    let po = b.po(&item, 3, 12);
    let sale = b.sale(&item, 3, 6);
    b.hard_allocation(&po, &sale, 3);
    let fridays = b.calendar(0b001_0000);
    let mut s = change_on_day_ten(b);
    s.display_horizon_date = day(8);
    s.calc_horizon_date = day(9);
    s.sources[0].vendor_id = Some(ExtKey("other".into()));
    s.sources[1].vendor_calendar_id = Some(fridays);
    let result = plan(&s)?;
    assert_eq!(result.actions[0].scheduled_date, Some(day(12)));
    assert_eq!(result.actions[0].suggested_date, Some(day(4)));
    Ok(())
}

fn check_gear_parts(split: bool) -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let gear = b.item("gear");
    let bolt = b.item("bolt");
    let bom = b.bom(&gear);
    b.component(&bom, &bolt, 1);
    b.make(&gear, &bom, 2);
    if split {
        b.sale(&gear, 10, 10);
        b.sale(&gear, 10, 14);
    } else {
        b.make(&gear, &bom, 2);
        b.sale(&gear, 10, 12);
    }
    b.buy(&bolt, 3);
    let mut s = b.build();
    let (start, count, units) = if split {
        s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
        s.policies[0].period_order_days = Some(7);
        s.sources[0].max_order_qty = Some(10.into());
        (8, 2, 20)
    } else {
        s.sources[0].expiration_date = Some(day(8));
        s.sources[1].effective_date = Some(day(20));
        (6, 1, 10)
    };
    let result = plan(&s)?;
    let orders = |node: &PoolNodeKey| {
        result
            .planned_orders_for_node(node)
            .map(|o| (o.quantity, o.release_date, o.available_date))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        orders(&gear),
        vec![(10.into(), day(start), day(start + 2)); count]
    );
    assert_eq!(orders(&bolt), [(units.into(), day(start - 3), day(start))]);
    assert!(result.peggings.iter().all(|p| !p.late));
    assert_eq!(
        result
            .actions_by_type(mrp_core::ActionType::LateComponent)
            .count(),
        0
    );
    Ok(())
}

#[test]
fn gear_parts_for_split_poq() -> Result<(), PlanError> {
    check_gear_parts(true)
}

#[test]
fn gear_parts_for_source_gap() -> Result<(), PlanError> {
    check_gear_parts(false)
}
