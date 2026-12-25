//! One case for each fault that a review of the plan by date found.

use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{ActionType, PlanningSnapshot, PoolNodeKey, SupplyRef, plan};
use rust_decimal::Decimal;

use super::plant::key;
use super::rules::{lot, new_lots, pumps};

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
