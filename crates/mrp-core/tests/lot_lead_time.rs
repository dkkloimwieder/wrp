//! Production dates for make sources with routing estimates.

use mrp_core::{
    ActionTarget, ActionType, DemandRef, ExtKey, LotSizingRule, OrderType, PlanError,
    PlanningMethod, PlanningSnapshot, PoolNodeKey, SupplyRef, TriggerType,
    fixture::{SnapshotBuilder, day},
    plan,
};
use rust_decimal::Decimal;

fn assembly() -> (SnapshotBuilder, PoolNodeKey, ExtKey) {
    let mut b = SnapshotBuilder::default();
    let item = b.item("pump");
    let revision = b.bom(&item);
    b.make(&item, &revision, 1);
    (b, item, revision)
}

fn estimated(b: SnapshotBuilder) -> PlanningSnapshot {
    let mut s = b.build();
    s.sources[0].lead_time_fixed_days = Some(Decimal::new(25, 2));
    s.sources[0].lead_time_per_unit_days = Some(Decimal::new(5, 2));
    s
}

#[test]
fn twenty_four_units_at_three_per_hour_take_one_eight_hour_day() -> Result<(), PlanError> {
    let (mut b, item, _) = assembly();
    b.sale(&item, 24, 1);
    let mut s = b.build();
    let workdays = 7;
    let weekly_seconds = workdays * 8 * 3600;
    s.sources[0].lead_time_fixed_days = Some(Decimal::ZERO);
    s.sources[0].lead_time_per_unit_days =
        Decimal::from(3600 * workdays).checked_div(Decimal::from(3 * weekly_seconds));
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders[0].release_date, day(0));
    assert_eq!(orders[0].receipt_date, day(1));
    Ok(())
}

#[test]
fn same_deadline_counts_each_lots_working_days() -> Result<(), PlanError> {
    let (mut b, item, _) = assembly();
    b.sale(&item, 10, 14);
    b.sale(&item, 100, 14);
    let mut s = estimated(b);
    s.policies[0].combine_days = 0;
    s.calendars[0].workday_mask = 0b001_1111;
    let mut orders = plan(&s)?.planned_orders;
    orders.sort_by_key(|o| o.quantity);
    // Monday D14 minus ceil(0.25 + 0.05 * 10) = 1 or ceil(0.25 + 0.05 * 100) = 6 weekdays.
    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].release_date, day(11));
    assert_eq!(orders[1].release_date, day(4));
    Ok(())
}

fn ten_units_per_day(b: SnapshotBuilder) -> PlanningSnapshot {
    let mut s = b.build();
    s.sources[0].lead_time_fixed_days = Some(Decimal::ZERO);
    s.sources[0].lead_time_per_unit_days = Some(Decimal::new(1, 1));
    s
}

#[test]
fn row_141_two_sales_share_one_late_minimum_lot() -> Result<(), PlanError> {
    let (mut b, item, _) = assembly();
    b.sale(&item, 1, 1);
    b.sale(&item, 1, 1);
    let mut s = ten_units_per_day(b);
    s.sources[0].min_order_qty = 100.into();
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.quantity, 100.into());
    assert_eq!(order.available_date, day(10));
    assert_eq!(result.peggings.len(), 2);
    assert_ne!(
        result.peggings[0].requirement_id,
        result.peggings[1].requirement_id
    );
    for peg in &result.peggings {
        assert_eq!(peg.supply, SupplyRef::Planned(order.id));
        assert_eq!(peg.pegged_qty, Decimal::ONE);
    }
    Ok(())
}

#[test]
fn row_141_one_sale_of_two_units_needs_one_minimum_lot() -> Result<(), PlanError> {
    let (mut b, item, _) = assembly();
    b.sale(&item, 2, 1);
    let mut s = ten_units_per_day(b);
    s.sources[0].min_order_qty = 100.into();
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.quantity, 100.into());
    assert_eq!(order.available_date, day(10));
    assert_eq!(result.peggings.len(), 1);
    assert_eq!(result.peggings[0].supply, SupplyRef::Planned(order.id));
    assert_eq!(result.peggings[0].pegged_qty, Decimal::TWO);
    Ok(())
}

#[test]
fn row_142_firm_order_covers_a_sale_on_the_minimum_lot_cutoff() -> Result<(), PlanError> {
    let (mut b, item, _) = assembly();
    b.sale(&item, 1, 1);
    let firm = b.firm_planned_order(&item, 100, 10, OrderType::Work);
    let mut s = ten_units_per_day(b);
    s.sources[0].min_order_qty = 100.into();
    let result = plan(&s)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.peggings.len(), 1);
    assert_eq!(result.peggings[0].supply, firm);
    assert_eq!(result.peggings[0].pegged_qty, Decimal::ONE);
    assert_eq!(result.peggings[0].effective_avail_date, Some(day(10)));
    Ok(())
}

#[test]
fn row_143_capped_make_lots_arrive_before_the_late_purchase() -> Result<(), PlanError> {
    let (mut b, item, _) = assembly();
    b.sale(&item, 100, 1);
    let SupplyRef::External { id, .. } = b.po(&item, 100, 10) else {
        unreachable!("a purchase line is an external receipt");
    };
    let mut s = ten_units_per_day(b);
    s.sources[0].max_order_qty = Some(Decimal::TEN);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 10);
    for order in &result.planned_orders {
        assert_eq!(order.quantity, Decimal::TEN);
        assert_eq!(order.release_date, day(0));
        assert_eq!(order.available_date, day(1));
    }
    assert_eq!(result.requirements[0].covered_on_time_qty, 100.into());
    assert_eq!(result.actions.len(), 1);
    let advice = &result.actions[0];
    assert_eq!(advice.target, ActionTarget::PurchaseOrderLine(id));
    assert_eq!(advice.action_type, ActionType::Cancel);
    assert_eq!(advice.scheduled_date, Some(day(10)));
    assert_eq!(advice.scheduled_qty, Some(100.into()));
    assert_eq!(advice.suggested_qty, Some(Decimal::ZERO));
    Ok(())
}

#[test]
fn row_144_purchase_on_the_fixed_lot_cutoff_covers_the_whole_sale() -> Result<(), PlanError> {
    let (mut b, item, _) = assembly();
    b.sale(&item, 120, 1);
    let purchase = b.po(&item, 120, 10);
    let mut s = ten_units_per_day(b);
    s.policies[0].lot_sizing_rule = LotSizingRule::Foq;
    s.policies[0].fixed_order_qty = Some(100.into());
    s.sources[0].min_order_qty = 60.into();
    s.sources[0].max_order_qty = Some(100.into());
    // Two fixed lots of 100 take until D10. Splitting 120 into 60 + 60 gives D6.
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 0);
    assert_eq!(result.peggings.len(), 1);
    assert_eq!(result.peggings[0].supply, purchase);
    assert_eq!(result.peggings[0].pegged_qty, 120.into());
    assert_eq!(result.peggings[0].effective_avail_date, Some(day(10)));
    Ok(())
}

#[test]
fn row_145_purchase_covers_the_shortage_through_the_fenced_minimum_lot_cutoff()
-> Result<(), PlanError> {
    // The minimum lot takes ceil(0.25 + 0.05 * 100) = 6 days. D2 + 6 + 1 = D9.
    for arrival in [5, 9, 10] {
        let (mut b, item, _) = assembly();
        b.sale(&item, 10, 1);
        let purchase = b.po(&item, 10, arrival);
        let mut s = estimated(b);
        s.sources[0].min_order_qty = 100.into();
        s.policies[0].planning_time_fence_days = 2;
        s.policies[0].gr_processing_days = 1;
        let result = plan(&s)?;
        assert_eq!(result.peggings.len(), 1);
        let peg = &result.peggings[0];
        if arrival <= 9 {
            assert!(result.planned_orders.is_empty(), "purchase on D{arrival}");
            assert_eq!(peg.supply, purchase);
            assert_eq!(peg.effective_avail_date, Some(day(arrival)));
        } else {
            assert_eq!(result.planned_orders.len(), 1);
            let order = &result.planned_orders[0];
            assert_eq!(order.quantity, 100.into());
            assert_eq!(order.required_release_date, day(-6));
            assert!(order.past_due);
            assert_eq!(order.release_date, day(2));
            assert_eq!(order.receipt_date, day(8));
            assert_eq!(order.available_date, day(9));
            assert_eq!(peg.supply, SupplyRef::Planned(order.id));
            assert_eq!(peg.effective_avail_date, Some(day(9)));
        }
        assert_eq!(peg.pegged_qty, Decimal::TEN);
        assert_eq!(result.requirements[0].covered_late_qty, 10.into());
        assert_eq!(result.requirements[0].uncovered_qty, Decimal::ZERO);
    }
    Ok(())
}

#[test]
fn capped_lots_explode_at_their_own_release_dates() -> Result<(), PlanError> {
    let (mut b, item, revision) = assembly();
    let child = b.item("motor");
    b.component(&revision, &child, 1);
    b.buy(&child, 0);
    b.free_stock(&child, 230);
    b.sale(&item, 230, 3);
    let mut s = estimated(b);
    s.sources[0].max_order_qty = Some(100.into());
    let result = plan(&s)?;
    // ceil(0.25 + 0.05 * 100) = 6, ceil(0.25 + 0.05 * 30) = 2.
    assert_eq!(result.planned_orders.len(), 3);
    for (order, (qty, required, release, receipt)) in
        result
            .planned_orders
            .iter()
            .zip([(100, -3, 0, 6), (100, -3, 0, 6), (30, 1, 1, 3)])
    {
        assert_eq!(order.quantity, qty.into());
        assert_eq!(order.required_release_date, day(required));
        assert_eq!(order.release_date, day(release));
        assert_eq!(order.available_date, day(receipt));
        assert!(
            result
                .requirements
                .iter()
                .any(|row| row.demand == DemandRef::PlannedWorkOrder(order.id)
                    && row.need_date == day(release))
        );
        assert!(
            result
                .peggings
                .iter()
                .any(|peg| peg.supply == SupplyRef::Planned(order.id)
                    && peg.effective_avail_date == Some(day(receipt)))
        );
    }
    assert_eq!(result.requirements[0].covered_on_time_qty, 30.into());
    assert_eq!(result.requirements[0].covered_late_qty, 200.into());
    Ok(())
}

#[test]
fn split_reorder_lots_finish_before_the_shutdown() -> Result<(), PlanError> {
    let mut s = assembly().0.build();
    let policy = &mut s.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.reorder_point_qty = Some(Decimal::ZERO);
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.fixed_order_qty = Some(4.into());
    s.sources[0].max_order_qty = Some(2.into());
    s.sources[0].lead_time_fixed_days = Some(Decimal::ZERO);
    s.sources[0].lead_time_per_unit_days = Some(Decimal::ONE);
    for d in 3..=368 {
        s.calendars[0].exceptions.insert(day(d), false);
    }
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 2);
    for order in orders {
        assert_eq!(order.quantity, 2.into());
        assert_eq!(order.available_date, day(2));
    }
    Ok(())
}

#[test]
fn reorder_uses_the_final_lot_size() -> Result<(), PlanError> {
    let mut rop = estimated(assembly().0);
    let policy = &mut rop.policies[0];
    policy.planning_method = PlanningMethod::Rop;
    policy.reorder_point_qty = Some(Decimal::ZERO);
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.fixed_order_qty = Some(10.into());
    rop.sources[0].min_order_qty = 100.into();
    let orders = plan(&rop)?.planned_orders;
    // D0 + ceil(0.25 + 0.05 * 100) = D6.
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].trigger_type, TriggerType::RopTrigger);
    assert_eq!(orders[0].quantity, 100.into());
    assert_eq!(orders[0].available_date, day(6));
    Ok(())
}

#[test]
fn safety_stock_nets_receipts_before_sizing_the_refill() -> Result<(), PlanError> {
    let (mut b, item, _) = assembly();
    b.po(&item, 90, 5);
    let mut refill = estimated(b);
    refill.policies[0].safety_stock_qty = 100.into();
    refill.sources[0].min_order_qty = 30.into();
    let orders = plan(&refill)?.planned_orders;
    // D5 is within the 100-unit gap's six days. D0 + ceil(0.25 + 0.05 * 30) = D2.
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(orders[0].quantity, 30.into());
    assert_eq!(orders[0].available_date, day(2));
    Ok(())
}

#[test]
fn late_input_moves_completion_by_the_planned_quantity() -> Result<(), PlanError> {
    let (mut b, item, revision) = assembly();
    let motor = b.item("motor");
    b.component(&revision, &motor, 1);
    b.buy(&motor, 10);
    b.sale(&item, 10, 8);
    let mut s = estimated(b);
    s.sources[0].min_order_qty = 100.into();
    s.policies[0].gr_processing_days = 1;
    let result = plan(&s)?;
    let order = &result.planned_orders[0];
    // Motor on D10 + ceil(0.25 + 0.05 * 100) + 1 processing day = D17.
    assert_eq!(order.projected_available_date, Some(day(17)));
    assert_eq!(order.available_date, day(8));
    assert_eq!(
        result.requirements[0].projected_coverage_date,
        Some(day(17))
    );
    Ok(())
}

fn two_late_receipts(
    mut b: SnapshotBuilder,
    item: &PoolNodeKey,
) -> (PlanningSnapshot, SupplyRef, SupplyRef) {
    let first = b.po(item, 2, 1);
    let second = b.po(item, 6, 2);
    let mut s = estimated(b);
    // With 0.25 days of setup, six units take 1.15 days (D2) and four take 0.85 (D1).
    s.sources[0].lead_time_per_unit_days = Some(Decimal::new(15, 2));
    (s, first, second)
}

#[test]
fn late_receipts_keep_the_six_unit_need_cutoff() -> Result<(), PlanError> {
    let (mut b, item, _) = assembly();
    b.sale(&item, 6, 0);
    let (s, first, second) = two_late_receipts(b, &item);
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 0);
    assert_eq!(result.peggings.len(), 2);
    assert_eq!(result.peggings[0].supply, first);
    assert_eq!(result.peggings[0].pegged_qty, 2.into());
    assert_eq!(result.peggings[1].supply, second);
    assert_eq!(result.peggings[1].pegged_qty, 4.into());
    Ok(())
}

#[test]
fn late_receipts_keep_the_six_unit_refill_cutoff() -> Result<(), PlanError> {
    let (b, item, _) = assembly();
    let (mut s, _, _) = two_late_receipts(b, &item);
    s.policies[0].safety_stock_qty = 6.into();
    assert_eq!(plan(&s)?.planned_orders.len(), 0);
    Ok(())
}

#[test]
fn a_large_late_receipt_still_leaves_time_for_the_next_receipt() -> Result<(), PlanError> {
    let (mut b, item, _) = assembly();
    b.sale(&item, 100, 0);
    let first = b.po(&item, 90, 2);
    let second = b.po(&item, 10, 4);
    let result = plan(&estimated(b))?;
    // Both receipts fall within the six days needed to make 100 units.
    assert!(result.peggings.iter().any(|peg| peg.supply == first));
    assert!(result.peggings.iter().any(|peg| peg.supply == second));
    assert!(result.planned_orders.is_empty());
    Ok(())
}

#[test]
fn unrepresentable_lead_names_the_source() {
    let (mut b, item, _) = assembly();
    b.sale(&item, 2, 0);
    let mut s = estimated(b);
    for (fixed, rate) in [
        (Decimal::from(u32::MAX), Decimal::new(1, 1)),
        (Decimal::MAX, Decimal::ONE),
        (Decimal::ZERO, Decimal::MAX),
    ] {
        s.sources[0].lead_time_fixed_days = Some(fixed);
        s.sources[0].lead_time_per_unit_days = Some(rate);
        assert!(plan(&s).is_err_and(|e| e.to_string().contains(&s.sources[0].id.0)));
    }
}
