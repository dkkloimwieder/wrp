//! Purchases that arrive some working days before their need.

use mrp_core::horizon::calculation_horizon;
use mrp_core::{
    CapacityInput, ExtKey, LotSizingRule, OrderType, PlanError, PlannedOrder, PlanningMethod,
    PlanningResult, PlanningSnapshot, PoolNodeKey, TriggerType,
    fixture::{SnapshotBuilder, day},
    plan,
};

const WEEKDAYS: u8 = 0b001_1111;

/// A bolt with four days from the vendor and one sale of ten units.
fn bolt(need: i32) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let item = b.item("bolt");
    b.buy(&item, 4);
    b.sale(&item, 10, need);
    b.build()
}

fn early(mut snapshot: PlanningSnapshot, days: u32) -> PlanningSnapshot {
    for policy in &mut snapshot.policies {
        policy.order_early_days = days;
    }
    snapshot
}

fn only(result: &PlanningResult) -> &PlannedOrder {
    let [order] = &result.planned_orders[..] else {
        unreachable!("one order, got {:?}", result.planned_orders)
    };
    order
}

// Test 4 of the order.
#[test]
fn row_292_a_purchase_arrives_five_working_days_before_its_need() -> Result<(), PlanError> {
    let mut snapshot = early(bolt(30), 5);
    snapshot.calendars[0].workday_mask = WEEKDAYS;
    snapshot.policies[0].gr_processing_days = 1;
    let result = plan(&snapshot)?;
    let order = only(&result);
    // Day 30 is a Wednesday. Five working days before it is the Wednesday of the week before.
    assert_eq!(order.available_date, day(23));
    assert_eq!((order.receipt_date, order.release_date), (day(22), day(16)));
    // The latest possible release is one week later, so this order is not late.
    assert_eq!(order.required_release_date, day(23));
    assert!(!order.past_due);
    assert_eq!(result.peggings[0].effective_avail_date, Some(day(23)));
    assert!(!result.peggings[0].late);
    Ok(())
}

#[test]
fn the_days_shrink_if_the_time_is_too_short() -> Result<(), PlanError> {
    for (need, available) in [(20, 15), (9, 4), (8, 4), (5, 4), (4, 4), (2, 4), (-3, 4)] {
        let without = plan(&bolt(need))?;
        let with = plan(&early(bolt(need), 5))?;
        let (without, with) = (only(&without), only(&with));
        assert_eq!(with.available_date, day(available), "need {need}");
        assert!(with.available_date <= without.available_date, "need {need}");
        assert_eq!(with.required_release_date, without.required_release_date);
        assert_eq!(with.past_due, without.past_due, "need {need}");
    }
    // A time fence is a limit too.
    let mut snapshot = early(bolt(12), 5);
    snapshot.policies[0].planning_time_fence_days = 6;
    let result = plan(&snapshot)?;
    assert_eq!(only(&result).release_date, day(6));
    Ok(())
}

#[test]
fn a_refill_of_the_safety_stock_comes_early_too() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("bolt");
    b.buy(&item, 4);
    b.free_stock(&item, 10);
    b.sale(&item, 6, 30);
    let mut snapshot = b.build();
    snapshot.policies[0].safety_stock_qty = 10.into();
    let result = plan(&early(snapshot.clone(), 5))?;
    let order = only(&result);
    assert_eq!(order.trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(order.quantity, 6.into());
    assert_eq!(
        (order.release_date, order.available_date),
        (day(21), day(25))
    );
    // A refill that is due today has no time left.
    snapshot.demands.clear();
    snapshot.opening_stock.clear();
    assert_eq!(plan(&early(snapshot.clone(), 5))?, plan(&snapshot)?);
    Ok(())
}

#[test]
fn the_dates_are_the_same_with_capacity() -> Result<(), PlanError> {
    let mut refill = bolt(30);
    refill.policies[0].safety_stock_qty = 10.into();
    let mut fenced = bolt(12);
    fenced.policies[0].planning_time_fence_days = 6;
    let mut weekdays = bolt(30);
    weekdays.calendars[0].workday_mask = WEEKDAYS;
    let needs = [30, 20, 9, 8, 5, 4, 2, -3].map(bolt);
    for snapshot in needs.into_iter().chain([refill, fenced, weekdays]) {
        let mut snapshot = early(snapshot, 5);
        let dates = |snapshot: &PlanningSnapshot| -> Result<Vec<_>, PlanError> {
            let orders = plan(snapshot)?.planned_orders.into_iter();
            let dates = orders.map(|o| (o.release_date, o.available_date, o.required_release_date));
            Ok(dates.collect())
        };
        let without = dates(&snapshot)?;
        snapshot.capacity = Some(CapacityInput::default());
        assert_eq!(dates(&snapshot)?, without);
        let result = plan(&snapshot)?;
        for peg in &result.peggings {
            let [order] = &result.planned_orders[..] else {
                continue;
            };
            assert_eq!(peg.effective_avail_date, Some(order.available_date));
        }
    }
    Ok(())
}

#[test]
fn jobs_transfers_and_reorder_points_ignore_the_days() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let origin = b.site(&ExtKey("daily".into()));
    let frame = b.item("frame");
    let steel = b.item("steel");
    let far = b.item_at("steel", &origin);
    let nut = b.item("nut");
    let revision = b.bom(&frame);
    b.component(&revision, &steel, 1);
    b.make(&frame, &revision, 3);
    b.transfer(&steel, &origin, 2);
    b.free_stock(&far, 50);
    b.buy(&nut, 4);
    b.sale(&frame, 5, 40);
    let mut snapshot = b.build();
    snapshot.policies[2].planning_method = PlanningMethod::None;
    let policy = &mut snapshot.policies[3];
    policy.planning_method = PlanningMethod::Rop;
    policy.lot_sizing_rule = LotSizingRule::Foq;
    policy.fixed_order_qty = Some(10.into());
    policy.reorder_point_qty = Some(5.into());
    let result = plan(&snapshot)?;
    for order_type in [OrderType::Work, OrderType::Transfer, OrderType::Purchase] {
        let mut orders = result.planned_orders.iter();
        assert!(orders.any(|order| order.order_type == order_type));
    }
    assert_eq!(plan(&early(snapshot, 5))?, result);
    Ok(())
}

/// The preferred order of one source is late, or two sources have the same priority.
fn two_sources(lead_days: [u32; 2], priorities: [u32; 2], need: i32) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let item = b.item("bolt");
    for days in lead_days {
        b.buy(&item, days);
    }
    b.sale(&item, 10, need);
    let mut snapshot = b.build();
    for (source, priority) in snapshot.sources.iter_mut().zip(priorities) {
        source.priority = priority;
    }
    snapshot
}

#[test]
fn the_days_do_not_change_the_choice_of_the_source() -> Result<(), PlanError> {
    for (leads, priorities, need) in [
        // There is time for the preferred source, but not for all five days.
        ([10, 2], [1, 2], 12),
        // The preferred source is too slow in both cases.
        ([10, 2], [1, 2], 8),
        ([4, 6], [1, 1], 30),
    ] {
        let snapshot = two_sources(leads, priorities, need);
        let source = |snapshot| -> Result<ExtKey, PlanError> {
            Ok(only(&plan(snapshot)?).item_source_id.clone())
        };
        assert_eq!(source(&early(snapshot.clone(), 5))?, source(&snapshot)?);
    }
    // A job and a purchase with the same priority both meet the need. The earlier date of
    // the purchase does not count.
    let mut b = SnapshotBuilder::default();
    let item = b.item("bolt");
    let revision = b.bom(&item);
    let make = b.make(&item, &revision, 1);
    b.buy(&item, 1);
    b.sale(&item, 10, 30);
    let snapshot = early(b.build(), 5);
    assert_eq!(only(&plan(&snapshot)?).item_source_id, make);
    Ok(())
}

#[test]
fn later_plans_keep_the_early_purchase() -> Result<(), PlanError> {
    // Two needs, and a period order that covers both of them.
    let mut b = SnapshotBuilder::default();
    let item: PoolNodeKey = b.item("bolt");
    b.buy(&item, 4);
    b.sale(&item, 10, 30);
    b.sale(&item, 4, 33);
    let mut snapshot = early(b.build(), 5);
    let policy = &mut snapshot.policies[0];
    policy.lot_sizing_rule = LotSizingRule::Poq;
    policy.period_order_days = Some(7);
    let result = plan(&snapshot)?;
    let order = only(&result);
    assert_eq!(order.quantity, 14.into());
    assert_eq!(order.available_date, day(25));
    // The order is a purchase now. The next plan needs nothing else.
    let mut b = SnapshotBuilder::default();
    let item = b.item("bolt");
    b.buy(&item, 4);
    b.sale(&item, 10, 30);
    b.sale(&item, 4, 33);
    b.po(&item, 14, 25);
    let mut snapshot = early(b.build(), 5);
    snapshot.snapshot_date = day(21);
    assert!(plan(&snapshot)?.planned_orders.is_empty());
    Ok(())
}

#[test]
fn the_horizon_covers_the_early_orders_of_its_last_day() -> Result<(), PlanError> {
    let snapshot = early(bolt(30), 5);
    assert_eq!(calculation_horizon(&bolt(30), day(0), day(10))?, day(14));
    assert_eq!(calculation_horizon(&snapshot, day(0), day(10))?, day(19));
    // A part keeps its days through the lead time of its parent.
    let mut b = SnapshotBuilder::default();
    let frame = b.item("frame");
    let steel = b.item("steel");
    let revision = b.bom(&frame);
    b.component(&revision, &steel, 1);
    b.make(&frame, &revision, 7);
    b.buy(&steel, 11);
    let snapshot = early(b.build(), 5);
    assert_eq!(calculation_horizon(&snapshot, day(0), day(10))?, day(33));
    // A later day never has an earlier horizon.
    let mut snapshot = early(bolt(30), 5);
    snapshot.calendars[0].workday_mask = WEEKDAYS;
    let mut last = day(0);
    for start in 0..60 {
        let end = calculation_horizon(&snapshot, day(start), day(start + 14))?;
        assert!(end >= last, "day {start}");
        last = end;
    }
    Ok(())
}

#[test]
fn a_snapshot_without_the_days_is_written_as_before() -> Result<(), serde_json::Error> {
    let snapshot = bolt(30);
    let text = serde_json::to_string(&snapshot)?;
    assert!(!text.contains("order_early_days"));
    assert_eq!(serde_json::from_str::<PlanningSnapshot>(&text)?, snapshot);
    let snapshot = early(snapshot, 3);
    let text = serde_json::to_string(&snapshot)?;
    assert_eq!(serde_json::from_str::<PlanningSnapshot>(&text)?, snapshot);
    Ok(())
}
