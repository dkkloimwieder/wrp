//! Grouping shortages and accepting the resulting receipts on the next run.

use mrp_core::{
    ExtKey, LotSizingRule, PlanError, PlanningMethod, PlanningResult, PlanningSnapshot,
    PoolNodeKey, SupplyRef,
    fixture::{SnapshotBuilder, day},
    plan,
};
use proptest::{
    prelude::*,
    test_runner::{RngSeed, TestRunner},
};
use rust_decimal::Decimal;

fn production(
    sales: &[(i32, i32)],
    receipts: &[(i32, i32)],
    make: bool,
    poq: bool,
) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    if make {
        let bom = b.bom(&item);
        b.make(&item, &bom, 1);
    } else {
        b.buy(&item, 4);
    }
    for &(qty, date) in sales {
        b.sale(&item, qty, date);
    }
    for &(qty, date) in receipts {
        b.po(&item, qty, date);
    }
    let mut s = b.build();
    if make {
        s.sources[0].lead_time_fixed_days = Some(Decimal::ZERO);
        s.sources[0].lead_time_per_unit_days = Some(Decimal::ONE);
    }
    if poq {
        s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
        s.policies[0].period_order_days = Some(7);
    }
    s
}

fn overdue(poq: bool) -> PlanningSnapshot {
    let mut s = production(&[(100, -3), (100, -2), (100, -1)], &[], true, poq);
    s.sources[0].lead_time_per_unit_days = Some(Decimal::new(1, 1));
    s
}

fn converted(mut s: PlanningSnapshot, first: &PlanningResult) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    for lot in &first.planned_orders {
        let Ok(date) = i32::try_from((lot.available_date - s.snapshot_date).num_days()) else {
            unreachable!("Fixture dates fit in a day offset");
        };
        b.po(&lot.node, lot.quantity, date);
    }
    for mut receipt in b.build().supplies {
        receipt.id = ExtKey(format!("converted-{}", receipt.id.0));
        s.supplies.push(receipt);
    }
    s
}

fn next_run(s: PlanningSnapshot, first: &PlanningResult) -> Result<PlanningResult, PlanError> {
    plan(&converted(s, first))
}

#[test]
fn row_171_overdue_dates_have_separate_work_orders() -> Result<(), PlanError> {
    for poq in [false, true] {
        let mut s = overdue(poq);
        assert_eq!(s.policies[0].combine_days, 1);
        let r = plan(&s)?;
        assert_eq!(r.planned_orders.len(), 3);
        for lot in &r.planned_orders {
            assert_eq!((lot.quantity, lot.available_date), (100.into(), day(10)));
        }
        assert_eq!(r.peggings.len(), 3);
        for (req, date) in r.requirements.iter().zip([-3, -2, -1]) {
            assert_eq!(req.need_date, day(date));
            assert!(r.pegs(req.id).any(|p| p.late
                && p.effective_avail_date == Some(day(10))
                && p.pegged_qty == 100.into()));
        }
        assert!(next_run(s.clone(), &r)?.planned_orders.is_empty());
        s.policies[0].combine_days = 0;
        let separate = plan(&s)?;
        assert_eq!(separate.planned_orders.len(), 3);
        assert!(next_run(s, &separate)?.planned_orders.is_empty());
    }
    Ok(())
}

#[test]
fn row_172_members_take_the_earliest_split_first() -> Result<(), PlanError> {
    for poq in [false, true] {
        for (min, multiple, expected) in [
            (0, None, [120, 120, 60]),
            (90, None, [120, 90, 90]),
            (0, Some(50), [100, 100, 100]),
        ] {
            let mut s = overdue(poq);
            for row in &mut s.demands {
                row.need_date = day(-1);
            }
            let source = &mut s.sources[0];
            source.max_order_qty = Some(120.into());
            source.min_order_qty = min.into();
            source.order_multiple = multiple.map(Into::into);
            let r = plan(&s)?;
            assert_eq!(r.planned_orders.len(), 3);
            for (lot, qty) in r.planned_orders.iter().zip(expected) {
                assert_eq!(
                    (lot.quantity, lot.release_date, lot.available_date),
                    (qty.into(), day(0), day(qty / 10))
                );
            }
            assert!(r.peggings.iter().all(|p| p.late));
            assert!(
                r.peggings
                    .windows(2)
                    .all(|pair| pair[0].effective_avail_date <= pair[1].effective_avail_date)
            );
            for req in &r.requirements {
                assert_eq!(
                    r.pegs(req.id).map(|p| p.pegged_qty).sum::<Decimal>(),
                    100.into()
                );
            }
            assert!(next_run(s, &r)?.planned_orders.is_empty());
        }
    }
    let mut s = overdue(false);
    for row in &mut s.demands {
        row.need_date = day(-1);
    }
    s.sources[0].min_order_qty = 200.into();
    let r = plan(&s)?;
    assert_eq!(r.planned_orders.len(), 1);
    assert_eq!(r.planned_orders[0].quantity, 300.into());
    assert!(next_run(s, &r)?.planned_orders.is_empty());
    Ok(())
}

#[test]
fn row_333_separating_the_next_day_reduces_total_delay_after_row_173() -> Result<(), PlanError> {
    for (days, count) in [(0, 3), (1, 2), (2, 2)] {
        let mut s = production(&[(1, 0), (1, 0), (1, 1)], &[], true, false);
        s.policies[0].combine_days = days;
        let first = plan(&s)?;
        assert_eq!(first.planned_orders.len(), count);
        if days > 0 {
            assert_eq!(first.planned_orders[0].available_date, day(2));
            assert_eq!(first.planned_orders[1].available_date, day(1));
        }
        let next = next_run(s, &first)?;
        assert!(
            next.planned_orders.is_empty(),
            "{days} days: {:?}",
            next.planned_orders
        );
    }
    Ok(())
}

#[test]
fn row_174_receipts_reduce_the_order_without_shortening_the_cutoff() -> Result<(), PlanError> {
    for days in 0..=2 {
        let mut s = production(&[(1, 0), (1, 1)], &[(1, 2)], true, false);
        s.policies[0].combine_days = days;
        let first = plan(&s)?;
        assert_eq!(first.planned_orders.len(), if days == 2 { 1 } else { 2 });
        assert_eq!(first.planned_orders[0].quantity, Decimal::ONE);
        assert!(next_run(s, &first)?.planned_orders.is_empty());
    }
    let s = production(&[(2, 0), (2, 0)], &[(1, 3)], true, false);
    let first = plan(&s)?;
    assert_eq!(first.planned_orders.len(), 1);
    assert_eq!(first.planned_orders[0].quantity, 3.into());
    assert!(next_run(s, &first)?.planned_orders.is_empty());
    Ok(())
}

#[test]
fn row_175_two_days_combine_only_inside_the_window() -> Result<(), PlanError> {
    let mut s = production(&[(2, 1), (2, 2)], &[], false, false);
    assert_eq!(plan(&s)?.planned_orders.len(), 2);
    s.policies[0].combine_days = 2;
    let r = plan(&s)?;
    assert_eq!(r.planned_orders.len(), 1);
    assert_eq!(r.planned_orders[0].quantity, 4.into());
    Ok(())
}

#[test]
fn row_176_sites_pools_and_source_changes_separate_groups() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let other = b.site(&ExtKey("daily".into()));
    let remote = b.item_at("gear", &other);
    let project = PoolNodeKey {
        demand_pool_id: ExtKey("project".into()),
        ..item.clone()
    };
    let a = b.buy(&item, 1);
    let second = b.buy(&item, 1);
    b.buy(&remote, 1);
    for node in [&item, &project, &remote] {
        b.sale(node, 1, 1);
        b.sale(node, 2, 1);
    }
    b.sale(&item, 4, 2);
    let mut s = b.build();
    s.policies[0].combine_days = 2;
    s.sources[0].expiration_date = Some(day(1));
    s.sources[1].effective_date = Some(day(2));
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 4);
    for node in [&item, &project, &remote] {
        assert!(orders.iter().any(|o| &o.node == node
            && o.quantity == 3.into()
            && (node == &remote || o.item_source_id == a)));
    }
    assert!(
        orders
            .iter()
            .any(|o| o.item_source_id == second && o.quantity == 4.into())
    );
    Ok(())
}

#[test]
fn row_177_the_backup_can_deliver_the_whole_group_sooner() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let bom = b.bom(&item);
    b.make(&item, &bom, 1);
    let backup = b.buy(&item, 3);
    b.sale(&item, 2, 0);
    b.sale(&item, 2, 0);
    let mut s = b.build();
    s.sources[0].lead_time_fixed_days = Some(Decimal::ZERO);
    s.sources[0].lead_time_per_unit_days = Some(Decimal::ONE);
    s.sources[1].priority = 2;
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].item_source_id, backup);
    assert_eq!(orders[0].quantity, 4.into());
    Ok(())
}

#[test]
fn row_178_the_next_need_starts_a_new_split_at_the_limit() -> Result<(), PlanError> {
    let mut s = production(&[(5000, 0), (5000, 0), (1, 0)], &[], false, false);
    s.sources[0].max_order_qty = Some(Decimal::ONE);
    let orders = plan(&s)?.planned_orders;
    assert_eq!(orders.len(), 10_001);
    assert_eq!(orders[9999].split_index, 10_000);
    assert_eq!(orders[10000].split_index, 1);
    Ok(())
}

#[test]
fn row_179_the_group_replenishes_the_floor_once() -> Result<(), PlanError> {
    for poq in [false, true] {
        let mut s = production(&[(2, 0), (2, 0)], &[], false, poq);
        s.policies[0].safety_stock_qty = 3.into();
        let r = plan(&s)?;
        assert_eq!(r.planned_orders.len(), if poq { 1 } else { 2 });
        assert_eq!(
            r.planned_orders.iter().map(|o| o.quantity).sum::<Decimal>(),
            7.into()
        );
    }
    Ok(())
}

#[test]
fn row_180_shuffling_sales_and_receipts_keeps_the_same_pegs() -> Result<(), PlanError> {
    let mut s = production(&[(2, 0), (3, 0), (4, 0)], &[(1, 1), (2, 3)], true, false);
    let r = plan(&s)?;
    assert_eq!(r.planned_orders.len(), 1);
    s.demands.reverse();
    s.supplies.reverse();
    assert_eq!(plan(&s)?, r);
    Ok(())
}

#[test]
fn row_182_fixed_lots_and_reorder_points_ignore_the_window() -> Result<(), PlanError> {
    for (method, rule) in [
        (PlanningMethod::Mrp, LotSizingRule::Foq),
        (PlanningMethod::Rop, LotSizingRule::Foq),
        (PlanningMethod::Rop, LotSizingRule::MinMax),
    ] {
        let mut s = production(&[(2, 0), (3, 0)], &[], false, false);
        let p = &mut s.policies[0];
        p.planning_method = method;
        p.lot_sizing_rule = rule;
        p.reorder_point_qty = Some(1.into());
        p.fixed_order_qty = (rule == LotSizingRule::Foq).then_some(3.into());
        p.max_stock_qty = Some(10.into());
        let r = plan(&s)?;
        assert!(!r.planned_orders.is_empty());
        s.policies[0].combine_days = 0;
        assert_eq!(plan(&s)?, r);
    }
    Ok(())
}

#[test]
fn old_snapshots_keep_separate_needs() -> serde_json::Result<()> {
    let mut value = serde_json::to_value(overdue(false))?;
    let Some(policy) = value["policies"][0].as_object_mut() else {
        unreachable!("The fixture has one policy");
    };
    assert_eq!(policy.remove("combine_days"), Some(1.into()));
    let snapshot: PlanningSnapshot = serde_json::from_value(value)?;
    assert_eq!(snapshot.policies[0].combine_days, 0);
    Ok(())
}

// These cases have one pool and only sales. The same requirements keep the same IDs.
// Count each receipt once, less anything already assigned before the cutoff fell.
fn shorter_cutoff_limit(
    before: &PlanningSnapshot,
    after: &PlanningSnapshot,
    next: &PlanningResult,
) -> Result<Decimal, PlanError> {
    let old = mrp_core::fixture::group_cutoffs(before)?;
    let new = mrp_core::fixture::group_cutoffs(after)?;
    let mut lost = Decimal::ZERO;
    for receipt in &after.supplies {
        let Some(date) = receipt.available_date else {
            continue;
        };
        let Some(row) = next.requirements.iter().find(|row| {
            old.get(&row.id).is_some_and(|d| date <= *d)
                && new.get(&row.id).is_some_and(|d| *d < date)
        }) else {
            continue;
        };
        let taken: Decimal = next
            .peggings
            .iter()
            .filter(|p| {
                p.requirement_id < row.id
                    && matches!(&p.supply, SupplyRef::External { id, .. } if *id == receipt.id)
            })
            .map(|p| p.pegged_qty)
            .sum();
        lost += receipt.remaining_qty - taken;
    }
    if lost.is_zero() {
        return Ok(lost);
    }
    let bounds = mrp_core::lot_sizing::validate(&before.sources[0])?;
    let lots = bounds.split(bounds.starts_for(lost)?)?;
    Ok(lots.iter().map(|lot| lot.good).sum())
}

fn total(result: &PlanningResult) -> Decimal {
    result.planned_orders.iter().map(|o| o.quantity).sum()
}

#[test]
fn row_183_converted_orders_cover_random_sales() -> Result<(), Box<dyn std::error::Error>> {
    let mut runner = TestRunner::new(ProptestConfig {
        rng_seed: RngSeed::Fixed(183),
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let cases = (
        prop::collection::vec((1..=12, -2..=10), 1..=7),
        prop::collection::vec((1..=12, 0..=14), 0..=4),
        any::<bool>(),
        any::<bool>(),
        prop::option::of(1i32..=4),
        0i32..=6,
        prop::option::of(10i32..=20),
        10i32..=30,
        0i32..=6,
    );
    // Finish the paired sample even when a case fails the quantity check.
    let results = std::cell::Cell::new(([0u32; 4], [0u32; 4], 0u32));
    runner.run(
        &cases,
        |(sales, receipts, make, poq, multiple, minimum, maximum, horizon, floor)| {
            let mut s = production(&sales, &receipts, make, poq);
            s.display_horizon_date = day(10);
            s.calc_horizon_date = day(horizon);
            s.policies[0].safety_stock_qty = floor.into();
            s.sources[0].min_order_qty = minimum.into();
            s.sources[0].max_order_qty = maximum.map(Into::into);
            s.sources[0].order_multiple = multiple.map(Into::into);
            let (mut repeats, mut failures, mut new_at_one) = results.get();
            let mut baseline = false;
            for (i, days) in (0..=3).enumerate() {
                s.policies[0].combine_days = days;
                let after = converted(s.clone(), &plan(&s)?);
                let next = plan(&after)?;
                if next.planned_orders.is_empty() {
                    continue;
                }
                repeats[i] += 1;
                if days == 0 {
                    // Count every baseline failure. Each repeat must beat a later
                    // receipt or replace one outside the ordinary queue.
                    baseline = true;
                    prop_assert!(make);
                    for lot in &next.planned_orders {
                        let end = lot.available_date.min(s.calc_horizon_date);
                        prop_assert!(after.supplies.iter().any(|r| r.available_date > Some(end)));
                    }
                    continue;
                }
                if days == 1 && !baseline {
                    new_at_one += 1;
                }
                let limit = shorter_cutoff_limit(&s, &after, &next)?;
                if total(&next) > limit {
                    failures[i] += 1;
                    if failures[i] == 1 {
                        eprintln!(
                            "Window {days} ordered {}. Lost supply allows {limit}. \
                             Sales {sales:?}, receipts {receipts:?}, make {make}, POQ {poq}, \
                             floor {floor}, horizon {horizon}, minimum {minimum}, \
                             maximum {maximum:?}, multiple {multiple:?}.",
                            total(&next)
                        );
                    }
                }
            }
            results.set((repeats, failures, new_at_one));
            Ok(())
        },
    )?;
    let (repeats, failures, new_at_one) = results.get();
    eprintln!("Repeat orders for windows 0 to 3 {repeats:?}. New at 1 {new_at_one}.");
    assert!(repeats[1] <= repeats[0]);
    assert_eq!(
        &failures[1..],
        &[0; 3],
        "Repeat orders above the cutoff allowance for windows 1 to 3"
    );
    Ok(())
}

#[test]
fn row_184_groups_use_distant_receipts_and_only_suggest_moving_them_in() -> Result<(), PlanError> {
    use mrp_core::{ActionType, OrderType};
    for qty in [2, 4] {
        let mut b = SnapshotBuilder::default();
        let item = b.item("gear");
        let origin = b.site(&ExtKey("daily".into()));
        let other = b.item_at("gear", &origin);
        b.buy(&other, 0);
        b.free_stock(&other, 2);
        let bom = b.bom(&item);
        b.make(&item, &bom, 1);
        b.sale(&item, 6, 0);
        b.sale(&item, 6, 0);
        let supplies = [
            b.po(&item, 2, 12),
            b.po_release(&item, 2, 12),
            b.work_order(&item, 2, 0, 12, Some(12)),
            b.firm_planned_order(&item, 2, 12, OrderType::Work),
            b.transfer_in_transit("sent", &item, &origin, 2, 12),
            b.transfer_awaiting_dispatch("move", &item, &origin, 2, 0, 12)
                .0,
        ];
        let mut s = b.build();
        s.display_horizon_date = day(10);
        s.calc_horizon_date = day(11);
        s.sources[1].lead_time_fixed_days = Some(Decimal::ZERO);
        s.sources[1].lead_time_per_unit_days = Some(Decimal::ONE);
        s.supplies[0].remaining_qty = qty.into();
        s.supplies[0].durable_key = "zz-last".into();
        s.retained_orders
            .extend(s.supplies.iter().filter_map(|r| r.dependent_order()));
        let r = plan(&s)?;
        assert!(r.planned_orders.is_empty());
        for supply in supplies {
            assert_eq!(
                r.peggings
                    .iter()
                    .filter(|p| p.supply == supply)
                    .map(|p| p.pegged_qty)
                    .sum::<Decimal>(),
                2.into()
            );
        }
        assert!(r.actions.iter().all(|a| !matches!(
            a.action_type,
            ActionType::Cancel
                | ActionType::ExcessWithinHorizon
                | ActionType::DecreaseQty
                | ActionType::RescheduleOut
        )));
        assert!(r.actions_by_type(ActionType::RescheduleIn).any(|a| a.target
            == mrp_core::ActionTarget::PurchaseOrderLine(s.supplies[0].id.clone())
            && a.scheduled_qty == Some(qty.into())
            && a.suggested_date == Some(day(0))));
    }
    Ok(())
}

#[test]
fn row_185_surplus_through_the_running_cutoff_restores_the_floor() -> Result<(), PlanError> {
    let mut s = production(&[(1, 0), (1, 0)], &[], true, true);
    s.sources[0].max_order_qty = Some(2.into());
    s.policies[0].safety_stock_qty = Decimal::ONE;
    let first = plan(&s)?;
    assert_eq!(total(&first), 3.into());
    assert!(next_run(s, &first)?.planned_orders.is_empty());
    Ok(())
}

#[test]
fn row_186_split_limit_names_the_component() {
    let mut b = SnapshotBuilder::default();
    let parent = b.item("pump");
    let child = b.item("gear");
    let bom = b.bom(&parent);
    b.component(&bom, &child, 6000);
    b.make(&parent, &bom, 1);
    b.buy(&child, 1);
    b.sale(&parent, 1, 1);
    b.sale(&parent, 1, 1);
    let mut s = b.build();
    s.sources[1].max_order_qty = Some(Decimal::ONE);
    assert!(plan(&s).is_err_and(|e| e.is_lot_limit_exceeded()
        && e.to_string().contains("gear")
        && e.node().is_some_and(|node| node.item_id == child.item_id)));
}

#[test]
fn row_187_a_later_refill_does_not_hide_a_distant_purchase() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let bom = b.bom(&item);
    let initial = b.make(&item, &bom, 1);
    b.make(&item, &bom, 1);
    b.sale(&item, 3, 1);
    let purchase = b.po(&item, 5, 3);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(2);
    s.policies[0].safety_stock_qty = 2.into();
    s.sources[0].expiration_date = Some(day(0));
    s.sources[1].effective_date = Some(day(1));
    for (source, days) in s.sources.iter_mut().zip([3, 1]) {
        source.lead_time_fixed_days = Some(Decimal::ZERO);
        source.lead_time_per_unit_days = Some(days.into());
    }

    let r = plan(&s)?;
    assert_eq!(r.peggings[0].supply, purchase);
    assert_eq!(r.peggings[0].pegged_qty, 3.into());
    assert_eq!(r.planned_orders.len(), 1);
    let refill = &r.planned_orders[0];
    assert_eq!(refill.item_source_id, initial);
    assert_eq!((refill.quantity, refill.available_date), (2.into(), day(6)));
    Ok(())
}

#[test]
fn row_188_moving_a_distant_purchase_preserves_the_reserve() -> Result<(), PlanError> {
    use mrp_core::{ActionTarget, ActionType};

    for duration in [4, 5] {
        let mut b = SnapshotBuilder::default();
        let gear = b.item("gear");
        let bom = b.bom(&gear);
        b.make(&gear, &bom, 1);
        b.sale(&gear, 4, 0);
        b.po(&gear, 4, 1);
        b.work_order(&gear, 2, 0, 2, Some(duration));
        let purchase = b.po(&gear, 3, 4);
        let pump = b.item("pump");
        b.buy(&pump, 1);
        let sale = b.sale(&pump, 1, 2);
        let job = b.work_order(&pump, 1, 6, 7, Some(1));
        b.hard_allocation(&job, &sale, 1);
        let input = b.work_order_input(&job, &gear, 1, 6);
        b.hard_allocation(&purchase, &input, 1);
        let mut s = b.build();
        s.display_horizon_date = day(2);
        s.calc_horizon_date = day(3);
        s.policies[0].safety_stock_qty = 2.into();
        s.sources[0].lead_time_fixed_days = Some(Decimal::ZERO);
        s.sources[0].lead_time_per_unit_days = Some(Decimal::ONE);

        let r = plan(&s)?;
        assert!(r.planned_orders.is_empty());
        let purchase_target = ActionTarget::PurchaseOrderLine(s.supplies[2].id.clone());
        let advice = r
            .actions_by_type(ActionType::RescheduleOut)
            .find(|a| a.target == purchase_target);
        assert_eq!(advice.is_some(), duration == 4);
        if let Some(message) = advice {
            assert_eq!(message.suggested_date, Some(day(6)));
            let job_target = ActionTarget::WorkOrder(s.supplies[1].id.clone());
            assert!(
                r.actions.iter().all(|a| {
                    a.target != job_target
                        || !matches!(a.action_type, ActionType::Cancel | ActionType::DecreaseQty)
                }),
                "{:?}",
                r.actions
            );
        }
    }
    Ok(())
}

#[test]
fn row_189_a_partial_distant_receipt_keeps_the_poq_refill_cutoff() -> Result<(), PlanError> {
    let mut s = production(&[(4, 0), (1, 3)], &[(5, 4)], true, true);
    s.display_horizon_date = day(2);
    s.calc_horizon_date = day(3);
    s.policies[0].safety_stock_qty = 3.into();
    let r = plan(&s)?;
    assert_eq!(r.planned_orders.len(), 1);
    let refill = &r.planned_orders[0];
    assert_eq!((refill.quantity, refill.available_date), (3.into(), day(3)));
    Ok(())
}

#[test]
fn row_329_only_the_same_overdue_date_joins() -> Result<(), PlanError> {
    for poq in [false, true] {
        let s = production(&[(2, -2), (3, -2), (4, -1), (1, 0)], &[], true, poq);
        let result = plan(&s)?;
        let sizes: Vec<_> = result
            .planned_orders
            .iter()
            .map(|lot| lot.quantity)
            .collect();
        assert_eq!(sizes, [Decimal::from(5), 4.into(), 1.into()]);
    }
    Ok(())
}

#[test]
fn row_330_the_first_units_can_use_stock_without_waiting_for_the_rest() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let x = b.item("X");
    let p = b.item("P");
    let bom = b.bom(&x);
    b.component(&bom, &p, 1);
    b.make(&x, &bom, 1);
    b.buy(&p, 5);
    b.free_stock(&p, 11);
    b.sale(&x, 11, 2);
    b.sale(&x, 4, 6);
    let y = b.item("Y");
    b.buy(&y, 1);
    b.sale(&y, 2, 4);
    b.sale(&y, 3, 6);
    let mut s = b.build();
    for policy in &mut s.policies {
        policy.combine_days = 7;
    }
    for last in [Some(day(6)), None] {
        if last.is_none() {
            for policy in &mut s.policies {
                if policy.item_id == p.item_id {
                    policy.planning_method = PlanningMethod::None;
                }
            }
        }
        let result = plan(&s)?;
        let dates: Vec<_> = result
            .requirements
            .iter()
            .filter(|r| r.node == x)
            .map(|r| r.projected_coverage_date)
            .collect();
        assert_eq!(dates, [Some(day(2)), last]);
        assert_eq!(
            result
                .planned_orders
                .iter()
                .filter(|lot| lot.node == y)
                .count(),
            1
        );
    }
    Ok(())
}

#[test]
fn row_331_same_day_parts_of_different_parents_can_finish_separately() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let part = b.item("part");
    let raw = b.item("raw");
    let bom = b.bom(&part);
    b.component(&bom, &raw, 1);
    b.make(&part, &bom, 1);
    b.buy(&raw, 6);
    b.free_stock(&raw, 1);
    for name in ["A", "B"] {
        let x = b.item(name);
        let bom = b.bom(&x);
        b.component(&bom, &part, 1);
        b.make(&x, &bom, 1);
        b.sale(&x, 1, 3);
    }
    let mut s = b.build();
    for capacity in [None, Some(mrp_core::CapacityInput::default())] {
        s.capacity = capacity;
        let result = plan(&s)?;
        let mut dates: Vec<_> = result
            .requirements
            .iter()
            .filter(|r| r.enables_supply.is_none())
            .map(|r| r.projected_coverage_date)
            .collect();
        dates.sort();
        assert_eq!(dates, [Some(day(3)), Some(day(8))]);
    }
    Ok(())
}

#[test]
fn row_332_a_tie_keeps_the_joined_purchase() -> Result<(), PlanError> {
    let mut s = production(&[(1, 1), (1, 2)], &[], false, false);
    s.policies[0].combine_days = 2;
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(2));
    Ok(())
}

#[test]
fn no_second_pass_without_a_late_need_or_without_combination() -> Result<(), PlanError> {
    for (days, first) in [(2, 5), (0, 1)] {
        let mut s = production(&[(1, first), (1, first + 1)], &[], false, false);
        s.policies[0].combine_days = days;
        let mut passes = 0;
        mrp_core::fixture::plan_with_stages(&s, |stage| passes += usize::from(stage == "net"))?;
        assert_eq!(passes, 1);
    }
    Ok(())
}
