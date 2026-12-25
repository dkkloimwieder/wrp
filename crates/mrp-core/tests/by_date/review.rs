//! One case for each fault that a review of the plan by date found.

use chrono::NaiveDate;
use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{
    ActionType, CapacityInput, LotSizingRule, PlanningMethod, PlanningResult, PlanningSnapshot,
    PoolNodeKey, SafetyStockPolicy, SupplyRef, SupplyType, plan,
};
use rust_decimal::Decimal;

use super::plant::key;
use super::rules::{Purchase, add, lot, motors, new_lots, pumps};

/// Date on which each need is complete, in the order of the needs.
fn coverage(result: &PlanningResult) -> Vec<Option<NaiveDate>> {
    let rows = result.requirements.iter();
    rows.map(|row| row.projected_coverage_date).collect()
}

fn on(days: &[i32]) -> Vec<Option<NaiveDate>> {
    days.iter().map(|&date| Some(day(date))).collect()
}

fn supply_of(result: &PlanningResult, need: usize) -> Vec<&SupplyRef> {
    let id = result.requirements[need].id;
    result.pegs(id).map(|peg| &peg.supply).collect()
}

/// Adds purchases of one item with their units and receipt days.
fn purchases(s: &mut PlanningSnapshot, item: &PoolNodeKey, rows: &[(i32, i32)]) -> Vec<SupplyRef> {
    let mut b = SnapshotBuilder::default();
    b.item(&item.item_id.0);
    let keys = rows
        .iter()
        .map(|&(units, date)| b.po(item, units, date))
        .collect();
    s.supplies.extend(b.build().supplies);
    keys
}

#[test]
fn a_period_lot_for_the_floor_stays_on_the_day_of_its_group() {
    let (mut s, pump) = pumps(&[(25, 10), (10, 60)]);
    let mut b = SnapshotBuilder::default();
    b.item("pump");
    b.free_stock(&pump, 10);
    s.opening_stock = b.build().opening_stock;
    for center in s.capacity.as_mut().unwrap().work_centers.values_mut() {
        center.weekly = center.weekly.map(|mut day| {
            day.bucket_s *= 10;
            day
        });
    }
    s.sources[0].max_order_qty = Some(Decimal::TEN);
    let policy = &mut s.policies[0];
    policy.lot_sizing_rule = LotSizingRule::Poq;
    policy.period_order_days = Some(5);
    policy.safety_stock_qty = Decimal::TEN;
    policy.safety_stock_policy = SafetyStockPolicy::Hard;
    let result = plan(&s).unwrap();
    // The lots of 10, 10 and 5 cover the sale of day 10 and restore the stock.
    let received: Vec<_> = result
        .planned_orders
        .iter()
        .map(|o| (o.quantity, o.receipt_date))
        .collect();
    let first = |units: i32| (units.into(), day(10));
    assert_eq!(received[..3], [first(10), first(10), first(5)]);
    assert_eq!(result.actions_by_type(ActionType::Shortage).count(), 0);
}

#[test]
fn a_receipt_on_time_is_no_excess_beside_a_lot_that_waits_for_hours() {
    // The lot of 20 needs ten hours, and only one hour of each day is free.
    let (mut s, pump) = pumps(&[(10, 5), (10, 9)]);
    s.sources[0].min_order_qty = 20.into();
    purchases(&mut s, &pump, &[(10, 8)]);
    let input = s.capacity.as_mut().unwrap();
    for route in input.routes.values_mut() {
        route[0].run_rate = Decimal::TWO;
    }
    input.stored_operations.push(mrp_core::StoredOperation {
        work_center_id: key("M"),
        days: (0..20).map(|date| (day(date), 7 * 3600)).collect(),
    });
    let result = plan(&s).unwrap();
    assert_eq!(result.actions_by_type(ActionType::CapacityDelay).count(), 1);
    assert_eq!(result.actions_by_type(ActionType::Cancel).count(), 0);
    let review = result
        .actions_by_type(ActionType::ReviewDisplacedReceipt)
        .next();
    assert_eq!(review.unwrap().scheduled_qty, Some(Decimal::TEN));
}

#[test]
fn a_buffer_does_not_release_a_lot_before_its_source_is_valid() {
    let (mut s, _) = pumps(&[(8, 14)]);
    s.sources[0].effective_date = Some(day(17));
    assert_eq!(new_lots(&s), [lot(8, 16, 17)]);
    s.capacity.as_mut().unwrap().capacity_buffer_days = 1;
    let result = plan(&s).unwrap();
    assert_eq!(new_lots(&s), [lot(8, 16, 17)]);
    assert_eq!(result.planned_order_loads[0].load_date, day(16));
}

#[test]
fn a_purchase_with_a_late_promise_does_not_take_the_need_of_another_one() {
    for capacity in [false, true] {
        for sold_before in [false, true] {
            let sales: &[_] = if sold_before {
                &[(10, 5), (10, 8)]
            } else {
                &[(10, 8)]
            };
            let (mut s, motor) = motors(sales, 1);
            if !capacity {
                s.capacity = None;
            }
            let keys = purchases(&mut s, &motor, &[(10, 20), (10, 8)]);
            s.supplies[0].wanted_date = Some(day(5));
            let result = plan(&s).unwrap();
            assert!(result.planned_orders.is_empty());
            if sold_before {
                // The sale of day 5 keeps the purchase that somebody placed for it.
                assert_eq!(coverage(&result), on(&[20, 8]));
            } else {
                assert_eq!(coverage(&result), on(&[8]));
                assert_eq!(supply_of(&result, 0), [&keys[1]]);
                let cancel: Vec<_> = result.actions_by_type(ActionType::Cancel).collect();
                assert_eq!(cancel.len(), 1);
                assert_eq!(cancel[0].scheduled_date, Some(day(20)));
            }
        }
    }
}

#[test]
fn of_two_late_orders_for_one_day_the_first_need_gets_the_first_receipt() {
    for capacity in [false, true] {
        let (mut s, motor) = motors(&[(10, 5), (10, 6)], 1);
        if !capacity {
            s.capacity = None;
        }
        purchases(&mut s, &motor, &[(10, 12), (10, 8)]);
        for row in &mut s.supplies {
            row.wanted_date = Some(day(5));
        }
        let result = plan(&s).unwrap();
        assert!(result.planned_orders.is_empty());
        assert_eq!(coverage(&result), on(&[8, 12]), "{capacity}");
    }
}

#[test]
fn an_earlier_need_gets_the_next_receipt_if_all_needs_wait() {
    for capacity in [false, true] {
        let (mut s, motor) = motors(&[(10, 5), (10, 6)], 1);
        if !capacity {
            s.capacity = None;
        }
        let keys = purchases(&mut s, &motor, &[(10, 12), (10, 8)]);
        s.sources[0].lead_time_days = 20;
        // Only the later purchase has a first date.
        s.supplies[0].wanted_date = Some(day(5));
        let result = plan(&s).unwrap();
        assert!(result.planned_orders.is_empty());
        assert_eq!(supply_of(&result, 0), [&keys[1]]);
        assert_eq!(coverage(&result), on(&[8, 12]), "{capacity}");
    }
}

#[test]
fn a_refill_or_reorder_leaves_a_late_order_to_its_need() {
    // A new lot takes 20 days. The order comes three days late, or it is overdue.
    for (need, receipt, processing, covered) in [(5, 8, 0, 8), (0, -1, 2, 2), (1, -1, 2, 2)] {
        for reorder in [false, true] {
            for capacity in [false, true] {
                let (mut s, motor) = motors(&[(10, need)], 1);
                if !capacity {
                    s.capacity = None;
                }
                s.sources[0].lead_time_days = 20;
                let policy = &mut s.policies[0];
                policy.gr_processing_days = processing;
                if reorder {
                    policy.planning_method = PlanningMethod::Rop;
                    policy.lot_sizing_rule = LotSizingRule::Foq;
                    policy.fixed_order_qty = Some(20.into());
                    policy.reorder_point_qty = Some(15.into());
                } else {
                    policy.safety_stock_qty = Decimal::TEN;
                }
                let keys = purchases(&mut s, &motor, &[(10, receipt)]);
                s.supplies[0].gr_processing_days = processing;
                let result = plan(&s).unwrap();
                assert_eq!(result.planned_orders.len(), 1);
                assert_eq!(
                    supply_of(&result, 0),
                    [&keys[0]],
                    "{need} {reorder} {capacity}"
                );
                assert_eq!(coverage(&result), on(&[covered]));
            }
        }
    }
}

#[test]
fn an_overdue_order_stays_with_its_need_beside_a_new_lot() {
    for receipt in [-1, 1] {
        let need = receipt;
        for capacity in [false, true] {
            let (mut s, motor) = motors(&[(10, need), (5, need + 2)], 1);
            if !capacity {
                s.capacity = None;
            }
            s.sources[0].lead_time_days = 20;
            s.policies[0].gr_processing_days = 2;
            purchases(&mut s, &motor, &[(10, receipt)]);
            s.supplies[0].gr_processing_days = 2;
            s.supplies[0].available_date = (receipt > 0).then(|| day(receipt + 2));
            let ready = receipt.max(0) + 2;
            let result = plan(&s).unwrap();
            assert_eq!(coverage(&result), on(&[ready, 22]), "{receipt} {capacity}");
        }
    }
}

#[test]
fn an_overdue_firm_order_gets_no_second_order_after_less_processing() {
    for capacity in [None, Some(CapacityInput::default())] {
        let (mut s, motor) = motors(&[(10, 2)], 1);
        s.capacity = capacity;
        s.sources[0].lead_time_days = 1;
        purchases(&mut s, &motor, &[(10, -1)]);
        // The order keeps the three days of processing from its plan.
        s.supplies[0].gr_processing_days = 3;
        s.supplies[0].available_date = Some(day(2));
        let result = plan(&s).unwrap();
        assert!(result.planned_orders.is_empty());
        assert_eq!(coverage(&result), on(&[3]));
    }
}

#[test]
fn free_units_of_an_open_order_serve_a_new_earlier_need() {
    for capacity in [false, true] {
        for (sales, ordered, minimum) in [
            // Ninety of a hundred units have no need, and a new sale comes on day 15.
            (&[(10, 20), (10, 15)][..], 100, 100),
            // The only sale moved from day 20 to day 15.
            (&[(10, 15)], 10, 0),
        ] {
            let (mut s, motor) = motors(sales, 0);
            if !capacity {
                s.capacity = None;
            }
            s.snapshot_date = day(12);
            s.sources[0].min_order_qty = minimum.into();
            add(
                &mut s,
                &motor,
                &Purchase {
                    ordered,
                    early: 0,
                    dates: (20, 20, 21),
                },
            );
            s.supplies[0].fixed_receipt_date = Some(day(13));
            s.supplies[0].available_date = Some(day(13));
            let result = plan(&s).unwrap();
            assert!(
                result.planned_orders.is_empty(),
                "{:?}",
                result.planned_orders
            );
            assert_eq!(coverage(&result), vec![Some(day(13)); sales.len()]);
            // One need has one peg to the order, also if it takes both parts of it.
            assert_eq!(result.peggings.len(), sales.len());
        }
        // The order keeps its place if its need is still there.
        let (mut s, motor) = motors(&[(10, 20), (10, 15)], 0);
        s.snapshot_date = day(12);
        add(
            &mut s,
            &motor,
            &Purchase {
                ordered: 10,
                early: 0,
                dates: (20, 20, 21),
            },
        );
        s.supplies[0].fixed_receipt_date = Some(day(13));
        s.supplies[0].available_date = Some(day(13));
        assert_eq!(new_lots(&s), [lot(10, 12, 15)]);
    }
}

#[test]
fn after_scrap_only_the_missing_units_are_ordered() {
    // The needs are 69 units, and 65 units are in stock or come today.
    for capacity in [false, true] {
        for orders in [&[10, 7][..], &[17]] {
            let (mut s, motor) = motors(&[(56, 0), (13, 6)], 0);
            if !capacity {
                s.capacity = None;
            }
            s.sources[0].lead_time_days = 0;
            let mut b = SnapshotBuilder::default();
            b.item(&motor.item_id.0);
            b.free_stock(&motor, 48);
            s.opening_stock = b.build().opening_stock;
            for (i, &ordered) in orders.iter().enumerate() {
                add(
                    &mut s,
                    &motor,
                    &Purchase {
                        ordered,
                        early: 0,
                        dates: (6, 6, 7),
                    },
                );
                let past = &mut s.history.as_mut().unwrap().orders[i];
                past.supply = SupplyRef::External {
                    supply_type: SupplyType::PurchaseOrderLine,
                    id: key(&format!("order {i}")),
                };
                past.origin.number = u32::try_from(i + 1).unwrap();
                let order = s.supplies.last_mut().unwrap();
                order.id = key(&format!("order {i}"));
                order.durable_key = format!("order {i}");
                order.fixed_receipt_date = Some(day(0));
                order.available_date = Some(day(0));
            }
            // Both orders belong to one group.
            s.history.as_mut().unwrap().groups.truncate(1);
            assert_eq!(new_lots(&s), [lot(4, 0, 0)], "{capacity} {orders:?}");
        }
    }
}

#[test]
fn free_units_wait_for_the_plan_date_if_the_order_comes_as_planned() {
    // Limited hours can place a lot two days before its need. This is no change.
    for (planned, units) in [(15, 10), (18, 5)] {
        let (mut s, motor) = motors(&[(10, 17), (10, 18)], 0);
        s.snapshot_date = day(14);
        add(
            &mut s,
            &motor,
            &Purchase {
                ordered: 15,
                early: 0,
                dates: (18, 18, 19),
            },
        );
        s.supplies[0].fixed_receipt_date = Some(day(15));
        s.supplies[0].available_date = Some(day(15));
        let order = &mut s.history.as_mut().unwrap().orders[0];
        order.origin.available_date = Some(day(planned));
        assert_eq!(new_lots(&s).len(), 1);
        assert_eq!(plan(&s).unwrap().planned_orders[0].quantity, units.into());
    }
}

#[test]
fn a_hold_reports_only_real_needs_after_early_parts() {
    let (mut s, motor) = motors(&[(10, 9)], 0);
    s.policies[0].requires_engineering_def = true;
    s.snapshot_date = day(8);
    super::rules::add_closed_job(&mut s, &motor, 10, (18, 12));
    let result = plan(&s).unwrap();
    assert_eq!(result.requirements.len(), 1);
    assert_eq!(result.requirements[0].uncovered_qty, Decimal::TEN);
    let holds: Vec<_> = result
        .actions_by_type(ActionType::EngineeringHold)
        .collect();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].scheduled_qty, Some(Decimal::TEN));
    assert_eq!(holds[0].scheduled_date, Some(day(9)));
}
