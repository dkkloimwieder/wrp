//! Plan size counts rows that survive netting.
use mrp_core::{LotSizingRule, PlanningSnapshot, fixture::SnapshotBuilder, plan};
use rust_decimal::Decimal;

fn limited(snapshot: &PlanningSnapshot, limit: i64) -> PlanningSnapshot {
    let mut s = snapshot.clone();
    s.max_plan_rows = Some(limit);
    s
}

fn exceeds(snapshot: &PlanningSnapshot, limit: i64) {
    let result = plan(&limited(snapshot, limit));
    assert!(
        result.is_err_and(|error| error.is_plan_row_limit_exceeded()
            && error
                .to_string()
                .contains(&format!("max_plan_rows = {limit}"))),
        "expected max_plan_rows = {limit} to stop planning"
    );
}

#[test]
fn row_14_plan_limit_takes_precedence_when_both_limits_are_exceeded() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.sale(&item, 100_001, 7);
    let mut s = b.build();
    s.sources[0].max_order_qty = Some(Decimal::ONE);
    for capacity in [None, Some(Default::default())] {
        s.capacity = capacity;
        assert!(plan(&s).unwrap_err().is_lot_limit_exceeded());
        exceeds(&s, 5);
        exceeds(&s, 100_001);
        assert!(
            plan(&limited(&s, 100_002))
                .unwrap_err()
                .is_lot_limit_exceeded()
        );
        s.policies[0].lot_sizing_rule = LotSizingRule::Foq;
        s.policies[0].fixed_order_qty = Some(2.into());
        // Fixed batches round the split up to 100,002 lots.
        exceeds(&s, 100_002);
        assert!(
            plan(&limited(&s, 100_003))
                .unwrap_err()
                .is_lot_limit_exceeded()
        );
        s.policies[0].lot_sizing_rule = LotSizingRule::L4l;
        s.policies[0].fixed_order_qty = None;
    }
}

#[test]
fn stop_before_computing_a_component_that_would_round_to_zero() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let part = b.item("pin");
    let bom = b.bom(&item);
    b.component(&bom, &part, Decimal::new(1, 7));
    b.make(&item, &bom, 1);
    b.buy(&part, 1);
    b.sale(&item, 1, 7);
    let s = b.build();
    assert!(plan(&s).unwrap_err().is_requirement_rounded_to_zero());
    exceeds(&s, 2);
}

#[test]
fn phantom_parent_and_child_count_once_each() {
    let mut b = SnapshotBuilder::default();
    let kit = b.item("kit");
    let part = b.item("pin");
    let bom = b.bom(&kit);
    b.component(&bom, &part, 2);
    b.make(&kit, &bom, 1);
    b.buy(&part, 1);
    b.sale(&kit, 1, 7);
    let mut s = b.build();
    s.policies[0].phantom = true;
    let result = plan(&limited(&s, 3)).unwrap();
    assert_eq!(result.requirements.len(), 2);
    assert_eq!(result.planned_orders.len(), 1);
    exceeds(&s, 2);
}

#[test]
fn independent_needs_count_after_forecast_consumption_even_without_orders() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.sale(&item, 1, 7);
    b.sale(&item, 1, 8);
    b.forecast(&item, 2, 7);
    b.free_stock(&item, 2);
    let s = b.build();
    let old = serde_json::to_vec(&s).unwrap();
    assert!(!String::from_utf8_lossy(&old).contains("max_plan_rows"));
    assert_eq!(
        old,
        serde_json::to_vec(&serde_json::from_slice::<PlanningSnapshot>(&old).unwrap()).unwrap()
    );
    let with_limit = limited(&s, 2);
    let replay =
        serde_json::from_slice::<PlanningSnapshot>(&serde_json::to_vec(&with_limit).unwrap())
            .unwrap();
    assert_eq!(replay, with_limit);
    let result = plan(&replay).unwrap();
    assert_eq!(result.requirements.len(), 2);
    assert!(result.planned_orders.is_empty());
    exceeds(&s, 1);
}

#[test]
fn lookahead_and_source_trials_do_not_spend_rows() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.buy(&item, 2);
    b.sale(&item, 1, 7);
    b.sale(&item, 1, 8);
    let mut s = b.build();
    s.sources[1].priority = 2;
    s.sources[1].max_order_qty = Some(Decimal::ONE);
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(7);
    let expected = plan(&s).unwrap();
    assert_eq!(expected.planned_orders.len(), 1);
    assert_eq!(plan(&limited(&s, 3)).unwrap(), expected);
    exceeds(&s, 2);
}

#[test]
fn a_discarded_trial_can_be_larger_than_the_remaining_plan() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.buy(&item, 2);
    b.sale(&item, 10, 7);
    let mut s = b.build();
    s.sources[1].priority = 2;
    s.sources[1].max_order_qty = Some(Decimal::ONE);
    s.capacity = Some(Default::default());
    let expected = plan(&s).unwrap();
    assert_eq!(expected.planned_orders.len(), 1);
    assert_eq!(plan(&limited(&s, 2)).unwrap(), expected);
    exceeds(&s, 1);
}

#[test]
fn capped_split_preserves_the_serialized_quantity_scale() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.sale(&item, Decimal::new(925, 2), 7);
    let mut s = b.build();
    s.sources[0].min_order_qty = Decimal::new(15, 1);
    s.sources[0].max_order_qty = Some(5.into());
    let result = plan(&s).unwrap();
    assert_eq!(
        serde_json::to_string(&result.planned_orders[1].quantity).unwrap(),
        r#""4.250""#
    );
}
