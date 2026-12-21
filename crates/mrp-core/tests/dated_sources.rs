//! Daily route coverage and dependencies across source changes.

use mrp_core::{
    ExtKey, NodeKey, PlanError, PlanningSnapshot, PoolNodeKey,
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
fn gap_names_the_first_missing_day_and_both_neighboring_sources() {
    let mut b = SnapshotBuilder::default();
    let calendar = b.calendar(127);
    let site = b.site(&calendar);
    let item = b.item_at("gear", &site);
    let sources = [b.buy(&item, 1), b.buy(&item, 2)];
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(9));
    s.sources[1].effective_date = Some(day(11));
    let error = validation_error(s, &item);
    assert!(error.is_missing_route(), "{error}");
    assert_route_context(&error, 10, &sources);
}

#[test]
fn overlap_names_both_sources_on_the_only_shared_day() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let sources = [b.buy(&item, 1), b.buy(&item, 2)];
    let mut s = b.build();
    s.sources[0].expiration_date = Some(day(10));
    s.sources[1].effective_date = Some(day(10));
    let error = validation_error(s, &item);
    assert!(error.is_ambiguous_route(), "{error}");
    assert_route_context(&error, 10, &sources);
}

#[test]
fn late_first_source_leaves_snapshot_day_uncovered() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let source = b.buy(&item, 1);
    let mut s = b.build();
    s.sources[0].effective_date = Some(day(1));
    let error = validation_error(s, &item);
    assert!(error.is_missing_route(), "{error}");
    assert_route_context(&error, 0, &[source]);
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
fn phantom_loses_its_make_route_when_a_buy_source_takes_over() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("kit");
    let revision = b.bom(&item);
    b.make(&item, &revision, 1);
    let buy = b.buy(&item, 1);
    let mut s = b.build();
    s.policies[0].phantom = true;
    s.sources[0].expiration_date = Some(day(9));
    s.sources[1].effective_date = Some(day(10));
    let error = validation_error(s, &item);
    assert!(error.is_missing_route(), "{error}");
    assert_route_context(&error, 10, &[buy]);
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
