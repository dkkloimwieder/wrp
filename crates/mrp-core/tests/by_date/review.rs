//! One case for each fault that a review of the plan by date found.

use chrono::NaiveDate;
use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{
    ActionType, CapacityInput, PlanningResult, PlanningSnapshot, PoolNodeKey, SupplyRef, plan,
};
use rust_decimal::Decimal;

use super::plant::key;
use super::rules::{lot, motors, new_lots, pumps};

/// Date on which each need is complete, in the order of the needs.
fn coverage(result: &PlanningResult) -> Vec<Option<NaiveDate>> {
    let rows = result.requirements.iter();
    rows.map(|row| row.projected_coverage_date).collect()
}

fn on(days: &[i32]) -> Vec<Option<NaiveDate>> {
    days.iter().map(|&date| Some(day(date))).collect()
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
