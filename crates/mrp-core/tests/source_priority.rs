//! Source priority in netting and phantom expansion.

use mrp_core::{
    ActionTarget, ActionType, DemandRef, ExtKey, LotSizingRule, OrderType, PlanError,
    PlanningMethod, PlanningResult, PlanningSnapshot, TriggerType,
    fixture::{SnapshotBuilder, day},
    plan,
};
use proptest::{prelude::*, test_runner::RngSeed};
use rust_decimal::Decimal;

#[test]
fn preferred_purchase_for_day_fifteen_and_backup_for_day_five() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let preferred = b.buy(&item, 10);
    let backup = b.buy(&item, 2);
    b.sale(&item, 1, 15);
    b.sale(&item, 1, 5);
    let mut s = b.build();
    s.sources[1].priority = 2;
    let result = plan(&s)?;
    let orders = &result.planned_orders;
    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].item_source_id, backup);
    assert_eq!(orders[0].release_date, day(3));
    assert_eq!(orders[1].item_source_id, preferred);
    assert_eq!(orders[1].release_date, day(5));
    s.sources.reverse();
    assert_eq!(plan(&s)?, result);
    Ok(())
}

#[test]
fn earliest_availability_wins_when_both_are_late() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 10);
    let backup = b.buy(&item, 5);
    b.sale(&item, 1, 1);
    let mut s = b.build();
    s.sources[1].priority = 2;
    let order = &plan(&s)?.planned_orders[0];
    assert_eq!(order.item_source_id, backup);
    assert_eq!(order.available_date, day(5));
    Ok(())
}

#[test]
fn equal_priority_prefers_earlier_availability_then_lower_id() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let daily = b.buy(&item, 1);
    let weekly = b.buy(&item, 1);
    let mondays = b.calendar(1);
    b.sale(&item, 1, 10);
    let mut s = b.build();
    s.sources[1].vendor_calendar_id = Some(mondays);
    let order = &plan(&s)?.planned_orders[0];
    assert_eq!(order.item_source_id, weekly);
    assert_eq!(order.available_date, day(7));
    s.sources[1].vendor_calendar_id = None;
    s.sources.reverse();
    assert_eq!(
        plan(&s)?.planned_orders[0].item_source_id,
        daily.min(weekly)
    );
    Ok(())
}

#[test]
fn release_before_the_fence_loses_to_an_on_time_backup() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 7);
    let backup = b.buy(&item, 2);
    b.sale(&item, 1, 10);
    let mut s = b.build();
    s.policies[0].planning_time_fence_days = 7;
    s.sources[1].priority = 2;
    let order = &plan(&s)?.planned_orders[0];
    assert_eq!(order.item_source_id, backup);
    assert_eq!(order.release_date, day(8));
    Ok(())
}

#[test]
fn production_lead_uses_the_uncovered_quantity_and_the_selected_bom() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let part = b.item("gear");
    let bom = b.bom(&item);
    b.component(&bom, &part, 2);
    let make = b.make(&item, &bom, 1);
    let buy = b.buy(&item, 2);
    b.buy(&part, 8);
    b.free_stock(&item, 4);
    b.sale(&item, 7, 5);
    b.sale(&item, 7, 6);
    let mut s = b.build();
    s.sources[0].lead_time_fixed_days = Some(0.into());
    s.sources[0].lead_time_per_unit_days = Some(1.into());
    s.sources[1].priority = 2;
    let result = plan(&s)?;
    let orders: Vec<_> = result.planned_orders_for_node(&item).collect();
    assert_eq!(orders.len(), 2);
    let work = orders[0];
    assert_eq!(work.item_source_id, make);
    assert_eq!(work.bom_revision_id, Some(bom));
    assert_eq!((work.quantity, work.release_date), (3.into(), day(2)));
    let input = result.requirement(&DemandRef::PlannedWorkOrder(work.id));
    assert_eq!(
        input.map(|r| (&r.node, r.required_qty)),
        Some((&part, 6.into()))
    );
    assert_eq!(work.projected_available_date, Some(day(11)));
    assert_eq!(orders[1].item_source_id, buy);
    assert_eq!(orders[1].order_type, OrderType::Purchase);
    assert_eq!(orders[1].quantity, 7.into());
    Ok(())
}

#[test]
fn all_three_splits_use_one_source_even_when_only_the_smallest_fits() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let bom = b.bom(&item);
    let make = b.make(&item, &bom, 1);
    let buy = b.buy(&item, 1);
    b.sale(&item, 10, 4);
    let mut s = b.build();
    s.sources[0].lead_time_fixed_days = Some(0.into());
    s.sources[0].lead_time_per_unit_days = Some(1.into());
    s.sources[0].max_order_qty = Some(4.into());
    s.sources[1].priority = 2;
    s.sources[1].max_order_qty = Some(4.into());
    for (date, source) in [(4, make), (3, buy)] {
        s.demands[0].need_date = day(date);
        let orders = plan(&s)?.planned_orders;
        assert_eq!(orders.len(), 3);
        for (order, quantity) in orders.iter().zip([4, 4, 2]) {
            assert_eq!(order.item_source_id, source);
            assert_eq!(order.quantity, quantity.into());
        }
    }
    Ok(())
}

#[test]
fn gap_schedules_for_the_last_earlier_day() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let first = b.buy(&item, 2);
    b.buy(&item, 1);
    b.sale(&item, 1, 10);
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(9));
    s.sources[1].effective_date = Some(day(12));
    let order = &plan(&s)?.planned_orders[0];
    assert_eq!(order.item_source_id, first);
    assert_eq!((order.release_date, order.available_date), (day(7), day(9)));
    Ok(())
}

#[test]
fn initial_gap_schedules_for_the_first_later_day() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let first = b.buy(&item, 1);
    b.sale(&item, 1, 2);
    let mut s = b.build();
    s.sources[0].effective_date = Some(day(5));
    let result = plan(&s)?;
    let order = &result.planned_orders[0];
    assert_eq!(order.item_source_id, first);
    assert_eq!((order.release_date, order.available_date), (day(4), day(5)));
    assert!(result.peggings[0].late);
    Ok(())
}

#[test]
fn reorder_selects_on_snapshot_day() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let preferred = b.buy(&item, 10);
    b.buy(&item, 2);
    b.sale(&item, 3, 12);
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(0));
    s.sources[0].min_order_qty = 5.into();
    s.sources[1].priority = 2;
    let policy = &mut s.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.lot_sizing_rule = LotSizingRule::MinMax;
    policy.reorder_point_qty = Some(1.into());
    policy.max_stock_qty = Some(3.into());
    let order = &plan(&s)?.planned_orders[0];
    assert_eq!(order.trigger_type, TriggerType::RopTrigger);
    assert_eq!(order.item_source_id, preferred);
    assert_eq!((order.quantity, order.available_date), (5.into(), day(10)));
    Ok(())
}

#[test]
fn row_134_fenced_reorder_uses_the_preferred_source() -> Result<(), PlanError> {
    let s = fenced_reorder();
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 1);
    let order = &orders[0];
    assert_eq!(order.trigger_type, TriggerType::RopTrigger);
    assert_eq!(order.item_source_id, s.sources[0].id);
    assert_eq!(
        (order.release_date, order.available_date),
        (day(7), day(17))
    );
    Ok(())
}

fn fenced_reorder() -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 10);
    b.buy(&item, 2);
    let mut s = b.build();
    s.sources[1].priority = 2;
    let policy = &mut s.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.reorder_point_qty = Some(1.into());
    policy.fixed_order_qty = Some(3.into());
    policy.planning_time_fence_days = 7;
    s
}

#[test]
fn row_135_fenced_reorder_breaks_ties_by_availability_then_id() -> Result<(), PlanError> {
    let mut s = fenced_reorder();
    s.sources[1].priority = 1;
    let order = &plan(&s)?.planned_orders[0];
    assert_eq!(order.item_source_id, s.sources[1].id);
    assert_eq!(order.available_date, day(9));

    s.sources[0].lead_time_days = 2;
    let lower = s.sources[0].id.clone().min(s.sources[1].id.clone());
    s.sources.reverse();
    assert_eq!(plan(&s)?.planned_orders[0].item_source_id, lower);
    Ok(())
}

#[test]
fn row_136_immediate_refill_uses_the_fastest_source_when_both_are_late() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 10);
    let backup = b.buy(&item, 2);
    let mut s = b.build();
    s.sources[1].priority = 2;
    s.policies[0].planning_time_fence_days = 7;
    s.policies[0].safety_stock_qty = 3.into();
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 1);
    let order = &orders[0];
    assert_eq!(order.trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(order.item_source_id, backup);
    assert_eq!((order.release_date, order.available_date), (day(7), day(9)));
    Ok(())
}

#[test]
fn row_148_immediate_refill_uses_the_fastest_source_without_a_fence() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 25);
    let backup = b.buy(&item, 2);
    let mut s = b.build();
    s.sources[1].priority = 2;
    s.policies[0].safety_stock_qty = 3.into();

    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 1);
    let refill = &orders[0];
    assert_eq!(refill.trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(refill.item_source_id, backup);
    assert_eq!((refill.quantity, refill.available_date), (3.into(), day(2)));
    Ok(())
}

fn order_summary(result: &PlanningResult) -> Vec<(&ExtKey, Decimal, i64)> {
    result
        .planned_orders
        .iter()
        .map(|order| {
            let days = (order.available_date - day(0)).num_days();
            (&order.item_source_id, order.quantity, days)
        })
        .collect()
}

fn replan_with_purchases(
    mut s: PlanningSnapshot,
    first: &PlanningResult,
) -> Result<PlanningResult, PlanError> {
    let mut b = SnapshotBuilder::default();
    for order in &first.planned_orders {
        let days = (order.available_date - s.snapshot_date).num_days();
        let Ok(offset) = i32::try_from(days) else {
            unreachable!("fixture date must fit in a day offset");
        };
        b.po(&order.node, order.quantity, offset);
    }
    for (mut purchase, order) in b.build().supplies.into_iter().zip(&first.planned_orders) {
        purchase.id = ExtKey(format!("planned-{}", order.id.0));
        if let Some(vendor) = &order.vendor_id {
            purchase.vendor_id = Some(vendor.clone());
        }
        s.supplies.push(purchase);
    }
    plan(&s)
}

#[test]
fn row_149_immediate_refill_makes_the_later_purchase_redundant_on_both_runs()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 25);
    b.buy(&item, 2);
    b.po(&item, 3, 25);
    let mut s = b.build();
    s.sources[1].vendor_id = Some(ExtKey("backup".into()));
    s.sources[1].priority = 2;
    s.policies[0].safety_stock_qty = 3.into();
    let later = ActionTarget::PurchaseOrderLine(s.supplies[0].id.clone());
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let refill = &result.planned_orders[0];
    assert_eq!(refill.trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(refill.item_source_id, s.sources[1].id);
    assert_eq!((refill.quantity, refill.available_date), (3.into(), day(2)));

    let second = replan_with_purchases(s, &result)?;
    assert_eq!(order_summary(&second), []);
    for run in [&result, &second] {
        let cancels: Vec<_> = run
            .actions_by_type(ActionType::Cancel)
            .map(|a| &a.target)
            .collect();
        assert_eq!(cancels, [&later]);
    }
    Ok(())
}

#[test]
fn row_151_refill_cutoff_allows_one_maximum_lot_after_a_partial_receipt() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let bom = b.bom(&item);
    b.make(&item, &bom, 1);
    let backup = b.buy(&item, 8);
    b.po(&item, 1, 1);
    let mut s = b.build();
    s.sources[0].lead_time_fixed_days = Some(0.into());
    s.sources[0].lead_time_per_unit_days = Some(1.into());
    s.sources[0].min_order_qty = 6.into();
    s.sources[0].max_order_qty = Some(10.into());
    s.sources[1].priority = 2;
    s.policies[0].safety_stock_qty = 11.into();

    let first = plan(&s)?;
    assert_eq!(first.planned_orders.len(), 1);
    let refill = &first.planned_orders[0];
    assert_eq!(refill.trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(refill.item_source_id, backup);
    assert_eq!(
        (refill.quantity, refill.available_date),
        (10.into(), day(8))
    );
    let second = replan_with_purchases(s, &first)?;
    assert_eq!(order_summary(&second), []);
    assert!(second.actions.is_empty(), "{:?}", second.actions);
    Ok(())
}

#[test]
fn row_152_later_refill_uses_the_source_that_can_restore_stock_on_the_sale_day()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 25);
    let backup = b.buy(&item, 2);
    b.free_stock(&item, 3);
    b.sale(&item, 2, 5);
    let mut s = b.build();
    s.sources[1].priority = 2;
    s.policies[0].safety_stock_qty = 3.into();

    let first = plan(&s)?;
    assert_eq!(first.planned_orders.len(), 1);
    let refill = &first.planned_orders[0];
    assert_eq!(refill.trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(refill.item_source_id, backup);
    assert_eq!((refill.quantity, refill.available_date), (2.into(), day(5)));
    let second = replan_with_purchases(s, &first)?;
    assert_eq!(order_summary(&second), []);
    assert!(second.actions.is_empty(), "{:?}", second.actions);
    Ok(())
}

#[test]
fn row_153_poq_purchases_cover_the_floor_and_sale_on_the_next_run() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let bom = b.bom(&item);
    b.make(&item, &bom, 1);
    b.sale(&item, 2, 2);
    let mut s = b.build();
    s.sources[0].lead_time_fixed_days = Some(0.into());
    s.sources[0].lead_time_per_unit_days = Some(Decimal::new(5, 1));
    s.sources[0].min_order_qty = 6.into();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(6);
    s.policies[0].safety_stock_qty = 8.into();

    let first = plan(&s)?;
    let second = replan_with_purchases(s, &first)?;
    assert_eq!(order_summary(&second), []);
    Ok(())
}

#[test]
fn row_154_poq_compares_sources_again_when_the_window_misses_the_first_cutoff()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let bom = b.bom(&item);
    let make = b.make(&item, &bom, 1);
    b.buy(&item, 3);
    b.sale(&item, 2, 1);
    b.sale(&item, 4, 4);
    let mut s = b.build();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    s.sources[0].lead_time_fixed_days = Some(0.into());
    s.sources[0].lead_time_per_unit_days = Some(1.into());

    // Buying six wins the window on D3, but making just two meets the D2 cutoff.
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders[0].item_source_id, make);
    assert_eq!(
        (orders[0].quantity, orders[0].available_date),
        (2.into(), day(2))
    );
    Ok(())
}

#[test]
fn row_150_immediate_refill_breaks_availability_ties_by_priority_then_id() -> Result<(), PlanError>
{
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 25);
    let first = b.buy(&item, 2);
    let second = b.buy(&item, 2);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 3.into();
    s.sources[1].priority = 3;
    s.sources[2].priority = 2;
    assert_eq!(plan(&s)?.planned_orders[0].item_source_id, second);

    s.sources[1].priority = 2;
    s.sources.reverse();
    assert_eq!(
        plan(&s)?.planned_orders[0].item_source_id,
        first.min(second)
    );
    Ok(())
}

#[test]
fn refill_selects_on_the_day_stock_falls_below_the_floor() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    let preferred = b.buy(&item, 3);
    b.free_stock(&item, 3);
    b.sale(&item, 3, 12);
    let mut s = b.build();
    s.sources[0].priority = 2;
    s.sources[1].effective_date = Some(day(12));
    s.sources[1].order_multiple = Some(4.into());
    s.policies[0].safety_stock_qty = 3.into();
    let order = &plan(&s)?.planned_orders[0];
    assert_eq!(order.trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(order.item_source_id, preferred);
    assert_eq!((order.quantity, order.release_date), (4.into(), day(9)));
    Ok(())
}

#[test]
fn period_choice_times_each_sources_lot_at_the_first_need() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let bom = b.bom(&item);
    let make = b.make(&item, &bom, 1);
    let buy = b.buy(&item, 2);
    b.sale(&item, 2, 5);
    b.sale(&item, 4, 7);
    let mut s = b.build();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    s.sources[0].lead_time_fixed_days = Some(0.into());
    s.sources[0].lead_time_per_unit_days = Some(1.into());
    s.sources[1].priority = 2;
    s.sources[1].expiration_date = Some(day(5));
    // Making six would be late for day five. The purchase can only cover the first need.
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].item_source_id, buy);
    assert_eq!(orders[0].quantity, 2.into());
    assert_eq!(orders[1].item_source_id, make);
    assert_eq!(orders[1].quantity, 4.into());
    Ok(())
}

#[test]
fn period_keeps_later_needs_while_the_chosen_source_is_valid() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let preferred = b.buy(&item, 2);
    let backup = b.buy(&item, 1);
    b.sale(&item, 2, 8);
    b.sale(&item, 3, 11);
    let mut s = b.build();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(7);
    s.sources[0].expiration_date = Some(day(12));
    s.sources[1].priority = 2;

    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].item_source_id, preferred);
    assert_eq!(orders[0].quantity, 5.into());

    s.demands[1].need_date = day(13);
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].item_source_id, preferred);
    assert_eq!(orders[0].quantity, 2.into());
    assert_eq!(orders[1].item_source_id, backup);
    assert_eq!(orders[1].quantity, 3.into());

    // The backup keeps day eleven even though the preferred source could now deliver.
    s.demands[1].need_date = day(11);
    s.sources[0].lead_time_days = 10;
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].item_source_id, backup);
    assert_eq!(orders[0].quantity, 5.into());
    Ok(())
}

#[test]
fn row_137_poq_stops_when_a_faster_source_can_cover_the_later_need() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let slow = b.buy(&item, 15);
    let fast = b.buy(&item, 1);
    b.sale(&item, 2, 8);
    b.sale(&item, 3, 12);
    let mut s = b.build();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    s.sources[1].effective_date = Some(day(10));

    let orders = plan(&s)?.planned_orders;
    let lots: Vec<_> = orders
        .iter()
        .map(|order| (&order.item_source_id, order.quantity, order.available_date))
        .collect();
    assert_eq!(
        lots,
        [(&slow, 2.into(), day(15)), (&fast, 3.into(), day(12))]
    );
    Ok(())
}

#[test]
fn row_139_poq_refill_checks_only_the_quantity_left_after_stock() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let slow = b.buy(&item, 5);
    let bom = b.bom(&item);
    b.make(&item, &bom, 1);
    b.free_stock(&item, 1);
    b.sale(&item, 5, 4);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 3.into();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    s.sources[1].effective_date = Some(day(3));
    s.sources[1].lead_time_fixed_days = Some(0.into());
    s.sources[1].lead_time_per_unit_days = Some(1.into());

    // Four units can be made by D4. The D5 refill covers only the gap in stock.
    let refill = &plan(&s)?.planned_orders[0];
    assert_eq!(refill.trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(refill.item_source_id, slow);
    assert_eq!(refill.quantity, 2.into());
    Ok(())
}

#[test]
fn row_138_poq_keeps_later_needs_through_the_cutoff() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let first = b.buy(&item, 8);
    b.buy(&item, 1);
    b.sale(&item, 2, 8);
    b.sale(&item, 1, 9);
    b.sale(&item, 3, 12);
    let mut s = b.build();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    s.sources[1].effective_date = Some(day(10));

    for (lead, available) in [(8, day(8)), (12, day(12))] {
        s.sources[0].lead_time_days = lead;
        let orders = plan(&s)?.planned_orders;
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].item_source_id, first);
        assert_eq!(orders[0].quantity, 6.into());
        assert_eq!(orders[0].available_date, available);
    }

    // One day past the D12 cutoff, only D9 still joins the D8 lot.
    s.sources[0].lead_time_days = 13;
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders[0].quantity, 3.into());
    Ok(())
}

#[test]
fn row_140_poq_keeps_both_splits_on_time_for_the_first_need() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let bom = b.bom(&item);
    b.make(&item, &bom, 1);
    b.sale(&item, 10, 8);
    b.sale(&item, 2, 9);
    let mut s = b.build();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    let source = &mut s.sources[0];
    source.lead_time_fixed_days = Some(0.into());
    source.lead_time_per_unit_days = Some(1.into());
    source.min_order_qty = 6.into();
    source.max_order_qty = Some(10.into());

    let orders = plan(&s)?.planned_orders;
    let lots: Vec<_> = orders
        .iter()
        .map(|order| (order.quantity, order.available_date))
        .collect();
    assert_eq!(lots, [(6.into(), day(8)), (6.into(), day(8))]);
    Ok(())
}

#[test]
fn row_146_shortened_poq_window_falls_back_when_the_resized_lot_misses_a_cutoff()
-> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let bom = b.bom(&item);
    let make = b.make(&item, &bom, 1);
    let buy = b.buy(&item, 1);
    b.sale(&item, 4, 1);
    let second = b.sale(&item, 6, 2);
    b.sale(&item, 2, 3);
    let mut s = b.build();
    // The D3 purchase distinguishes a shorter window from surplus used later.
    s.policies[0].combine_days = 0;
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    s.sources[0].lead_time_fixed_days = Some(0.into());
    s.sources[0].lead_time_per_unit_days = Some(1.into());
    s.sources[0].min_order_qty = 6.into();
    s.sources[0].max_order_qty = Some(10.into());
    s.sources[1].effective_date = Some(day(3));

    // Dropping D3 would turn two sixes into a single ten, past D2's D6 cutoff.
    let result = plan(&s)?;
    let lots: Vec<_> = result
        .planned_orders
        .iter()
        .map(|order| (&order.item_source_id, order.quantity, order.available_date))
        .collect();
    assert_eq!(
        lots,
        [
            (&make, 6.into(), day(6)),
            (&make, 6.into(), day(6)),
            (&buy, 2.into(), day(3)),
        ]
    );
    assert_eq!(
        result
            .requirement(&second)
            .and_then(|r| r.projected_coverage_date),
        Some(day(6))
    );
    Ok(())
}

#[test]
fn row_147_shortened_poq_window_checks_the_first_need_after_merging_splits() -> Result<(), PlanError>
{
    // Removing D3 changes two lots of 6 to one of 9.
    check_first_need_cutoff(2)
}

#[test]
fn row_147_shortened_poq_window_checks_the_first_need_with_unchanged_lots() -> Result<(), PlanError>
{
    // Removing D3 leaves a lot of 9 because the order multiple is 3.
    check_first_need_cutoff(1)
}

fn check_first_need_cutoff(third_qty: i32) -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let bom = b.bom(&item);
    let make = b.make(&item, &bom, 1);
    let buy = b.buy(&item, 1);
    b.sale(&item, 1, 1);
    b.sale(&item, 7, 2);
    b.sale(&item, third_qty, 3);
    let mut s = b.build();
    // The D3 purchase distinguishes a shorter window from surplus used later.
    s.policies[0].combine_days = 0;
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(5);
    s.sources[0].lead_time_fixed_days = Some(0.into());
    s.sources[0].lead_time_per_unit_days = Some(1.into());
    s.sources[0].min_order_qty = 6.into();
    s.sources[0].max_order_qty = Some(9.into());
    s.sources[0].order_multiple = Some(3.into());
    s.sources[1].effective_date = Some(day(3));

    // A lot of 9 meets the second need's D9 cutoff but misses the first one's D6 cutoff.
    let orders = plan(&s)?.planned_orders;
    let lots: Vec<_> = orders
        .iter()
        .map(|order| (&order.item_source_id, order.quantity, order.available_date))
        .collect();
    assert_eq!(
        lots,
        [
            (&make, 6.into(), day(6)),
            (&make, 6.into(), day(6)),
            (&buy, third_qty.into(), day(3)),
        ]
    );
    Ok(())
}

#[test]
fn fastest_source_sets_the_cutoff_for_a_late_receipt() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 25);
    let backup = b.buy(&item, 2);
    b.sale(&item, 3, 10);
    let receipt = b.po(&item, 3, 20);
    let mut s = b.build();
    s.sources[1].priority = 2;

    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].item_source_id, backup);
    assert_eq!(orders[0].available_date, day(10));

    s.sources[1].active = false;
    let result = plan(&s)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.peggings[0].supply, receipt);
    assert!(result.peggings[0].late);
    Ok(())
}

#[test]
fn fastest_source_sets_the_refill_cutoff() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 25);
    b.buy(&item, 2);
    b.po(&item, 3, 20);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 3.into();
    s.sources[1].priority = 2;

    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(orders[0].quantity, 3.into());

    // Neither source can be scheduled before day 21 in this initial gap.
    for source in &mut s.sources {
        source.effective_date = Some(day(21));
    }
    assert!(plan(&s)?.planned_orders.is_empty());
    Ok(())
}

#[test]
fn phantom_explodes_the_preferred_make_bom_then_breaks_ties_by_id() -> Result<(), PlanError> {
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
    b.sale(&kit, 1, 10);
    let mut s = b.build();
    s.policies[0].phantom = true;
    s.sources[0].priority = 2;
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].node, bolt);
    assert_eq!(orders[0].quantity, 3.into());

    s.sources[0].priority = 1;
    s.sources.reverse();
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].node, gear);
    assert_eq!(orders[0].quantity, 2.into());
    Ok(())
}

#[derive(Debug)]
struct BuySource {
    lead: u32,
    priority: u32,
    minimum: u32,
    maximum: Option<u32>,
}

fn buy_source() -> impl Strategy<Value = BuySource> {
    let bounds = prop::sample::select(vec![0u32, 3, 6])
        .prop_flat_map(|min| (Just(min), prop::option::of(min.max(1)..=12)));
    (1u32..=12, 1u32..=2, bounds).prop_map(|(lead, priority, (minimum, maximum))| BuySource {
        lead,
        priority,
        minimum,
        maximum,
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        rng_seed: RngSeed::Fixed(137),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn row_155_planned_purchases_prevent_new_orders_on_the_next_run(
        sources in prop::collection::vec(buy_source(), 1..=3),
        sizing in prop_oneof![
            Just((LotSizingRule::L4l, None, None)),
            (1u32..=6).prop_map(|days| (LotSizingRule::Poq, None, Some(days))),
            (1u32..=12).prop_map(|qty| (LotSizingRule::Foq, Some(qty), None)),
        ],
        floor in 0u32..=12,
        fence in 0u32..=3,
        sales in prop::collection::vec((1u32..=12, 0i32..=18), 0..=3),
        purchases in prop::collection::vec((1u32..=12, 0i32..=18), 0..=2),
    ) {
        let mut b = SnapshotBuilder::default();
        let item = b.item("gear");
        for source in &sources {
            b.buy(&item, source.lead);
        }
        for (qty, date) in sales {
            b.sale(&item, qty, date);
        }
        for (qty, date) in purchases {
            b.po(&item, qty, date);
        }
        let mut s = b.build();
        for (source, input) in s.sources.iter_mut().zip(sources) {
            source.priority = input.priority;
            source.min_order_qty = input.minimum.into();
            source.max_order_qty = input.maximum.map(Into::into);
        }
        let policy = &mut s.policies[0];
        policy.lot_sizing_rule = sizing.0;
        policy.fixed_order_qty = sizing.1.map(Into::into);
        policy.period_order_days = sizing.2;
        policy.safety_stock_qty = floor.into();
        policy.planning_time_fence_days = fence;

        let first = plan(&s)?;
        let second = replan_with_purchases(s, &first)?;
        prop_assert!(second.planned_orders.is_empty(),
            "orders (source, quantity, day) on first run {:?}, second run {:?}",
            order_summary(&first), order_summary(&second));
    }
}
