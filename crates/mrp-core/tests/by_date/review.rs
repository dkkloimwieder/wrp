//! One case for each fault that a review of the plan by date found.

use mrp_core::fixture::day;
use mrp_core::plan;

use super::rules::{lot, new_lots, pumps};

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
