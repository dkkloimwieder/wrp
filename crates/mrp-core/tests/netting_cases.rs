//! Source changes in a group and the daily lot count.
use mrp_core::{
    LotSizingRule, PlanningSnapshot, SupplyRef,
    fixture::{SnapshotBuilder, day},
    plan,
};
use rust_decimal::Decimal;

fn short_plan(b: SnapshotBuilder) -> PlanningSnapshot {
    let mut s = b.build();
    s.display_horizon_date = day(20);
    s.calc_horizon_date = day(30);
    s.open_order_tolerance_days = Some(5);
    s
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn check_orders(s: &PlanningSnapshot, expected: &[(usize, i32, i32, i32, i32)]) -> TestResult {
    let r = plan(s)?;
    assert_eq!(r.planned_orders.len(), expected.len());
    for (o, &(source, units, release, due, arrival)) in r.planned_orders.iter().zip(expected) {
        assert_eq!(o.item_source_id, s.sources[source].id);
        assert_eq!(o.quantity, Decimal::from(units));
        assert_eq!(o.release_date, day(release));
        assert_eq!(o.mrp_due_date, Some(day(due)));
        assert_eq!(o.available_date, day(arrival));
        assert!(r.requirements.iter().any(|n| {
            Some(n.need_date) == o.mrp_due_date
                && r.pegs(n.id)
                    .any(|p| p.supply == SupplyRef::Planned(o.id) && p.pegged_qty == o.quantity)
        }));
    }
    Ok(())
}

#[test]
fn fixed_group_keeps_the_first_delivery() -> TestResult {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    b.buy(&item, 10);
    b.sale(&item, 1, 0);
    b.sale(&item, 2, 1);
    b.po(&item, 1, 6);
    let mut s = short_plan(b);
    s.policies[0].combine_days = 7;
    s.sources[0].expiration_date = Some(day(0));
    s.sources[0].max_order_qty = Some(1.into());
    s.sources[1].min_order_qty = 1.into();
    s.sources[1].order_multiple = Some(1.into());
    // D0 needs 1 from A immediately (release and due D0). The D6 PO counts
    // from D1, leaving 2 - 1 = 1 for B, released D0, due D1, arriving D10.
    check_orders(&s, &[(0, 1, 0, 0, 0), (1, 1, 0, 1, 10)])
}

#[test]
fn only_combine_days_stops_when_the_first_source_expires() -> TestResult {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let bom = b.bom(&item);
    b.make(&item, &bom, 1);
    let backup = b.buy(&item, 0);
    for d in 1..=3 {
        b.sale(&item, 1, d);
    }
    let mut s = short_plan(b);
    s.sources[0].lead_time_fixed_days = Some(Decimal::ZERO);
    s.sources[0].lead_time_per_unit_days = Some(Decimal::ONE);
    s.sources[0].expiration_date = Some(day(2));
    s.sources[1].priority = 2;
    let check = |snapshot: &PlanningSnapshot, expected: &[(i32, i32)]| -> TestResult {
        let orders = plan(snapshot)?.planned_orders;
        assert_eq!(orders.len(), expected.len());
        for (order, &(units, d)) in orders.iter().zip(expected) {
            assert_eq!(order.item_source_id, backup);
            assert_eq!(order.quantity, Decimal::from(units));
            assert_eq!(order.release_date, day(d));
            assert_eq!(order.mrp_due_date, Some(day(d)));
            assert_eq!(order.available_date, day(d));
        }
        Ok(())
    };
    // Making one by D1 wins on priority. Only the backup can deliver two by D1.
    s.policies[0].combine_days = 7;
    check(&s, &[(2, 1), (1, 3)])?;

    // POQ lets the backup compete for all three days.
    s.policies[0].combine_days = 1;
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(7);
    check(&s, &[(3, 1)])
}

#[test]
fn shorter_poq_uses_the_uncovered_quantity() -> TestResult {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let bom = b.bom(&item);
    b.make(&item, &bom, 1);
    b.buy(&item, 6);
    b.sale(&item, 10, 0);
    b.sale(&item, 1, 3);
    b.sale(&item, 5, 4);
    b.po(&item, 8, 2);
    let mut s = short_plan(b);
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(7);
    s.sources[0].lead_time_fixed_days = Some(Decimal::ZERO);
    s.sources[0].lead_time_per_unit_days = Some(Decimal::ONE);
    s.sources[0].max_order_qty = Some(9.into());
    s.sources[1].min_order_qty = 2.into();
    s.sources[1].order_multiple = Some(2.into());
    // Buying 8 takes 6 days. Making 10 - 8 = 2 for D0 takes D0 to D2.
    // Make 1 for D3 on D2 and 5 for D4 on D0 (ready D5). Combining
    // the last two would make D3 wait until D6.
    check_orders(&s, &[(0, 2, 0, 0, 2), (0, 1, 2, 3, 3), (0, 5, 0, 4, 5)])
}

fn units(needs: &[i32], foq: bool) -> PlanningSnapshot {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    for &q in needs {
        b.sale(&item, q, 3);
    }
    let mut s = short_plan(b);
    if foq {
        s.policies[0].lot_sizing_rule = LotSizingRule::Foq;
        s.policies[0].fixed_order_qty = Some(Decimal::ONE);
    } else {
        s.sources[0].max_order_qty = Some(Decimal::ONE);
    }
    s
}

fn check_units(needs: &[i32], foq: bool) -> TestResult {
    // With maximum or fixed quantity 1, each unit needs one purchase
    // from the only vendor, released D2 for D3. Each sale gets its own count.
    let s = units(needs, foq);
    let r = plan(&s)?;
    assert_eq!(
        r.planned_orders.len(),
        usize::try_from(needs.iter().sum::<i32>())?
    );
    assert!(r.planned_orders.iter().all(|o| o.quantity == Decimal::ONE
        && o.item_source_id == s.sources[0].id
        && o.release_date == day(2)
        && o.mrp_due_date == Some(day(3))));
    assert_eq!(r.requirements.len(), needs.len());
    for (n, &q) in r.requirements.iter().zip(needs) {
        assert_eq!(r.pegs(n.id).count(), usize::try_from(q)?);
    }
    Ok(())
}

#[test]
fn one_large_need_with_a_neighbor() -> TestResult {
    // 10,001 + 1 = 10,002. Both totals fit even without a second need.
    check_units(&[10_001, 1], false)?;
    check_units(&[10_001], false)
}

#[test]
fn fixed_quantity_one() -> TestResult {
    // 6,000 + 6,000 = 12,000 purchases.
    check_units(&[6000, 6000], true)
}

#[test]
fn single_at_limit() -> TestResult {
    check_units(&[100_000], false)
}

#[test]
fn several_at_limit() -> TestResult {
    check_units(&[50_000, 50_000], true)
}

#[test]
fn single_over_limit() {
    assert!(plan(&units(&[100_001], false)).is_err_and(|e| e.is_lot_limit_exceeded()));
}

#[test]
fn several_over_limit() {
    assert!(plan(&units(&[50_000, 50_001], true)).is_err_and(|e| e.is_lot_limit_exceeded()));
}

#[test]
fn pools_share_the_daily_limit() {
    let mut s = units(&[50_000, 50_001], false);
    s.demands[1].node.demand_pool_id = mrp_core::ExtKey("project".into());
    assert!(plan(&s).is_err_and(|e| e.is_lot_limit_exceeded()));
}

#[test]
fn separate_due_days_have_separate_limits() -> TestResult {
    let mut s = units(&[50_000, 50_001], false);
    s.policies[0].combine_days = 7;
    s.demands[1].need_date = day(4);
    let r = plan(&s)?;
    assert_eq!(r.planned_orders.len(), 100_001);
    assert_eq!(
        r.planned_orders
            .iter()
            .filter(|o| o.mrp_due_date == Some(day(3)))
            .count(),
        50_000
    );
    assert_eq!(
        r.planned_orders
            .iter()
            .filter(|o| o.mrp_due_date == Some(day(4)))
            .count(),
        50_001
    );
    Ok(())
}

#[test]
fn poq_deadline_uses_both_minimum_lots() -> TestResult {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    let bom = b.bom(&item);
    b.make(&item, &bom, 1);
    b.buy(&item, 7);
    for (date, q) in [(0, 11), (1, 2), (2, 1)] {
        b.sale(&item, q, date);
    }
    let mut s = short_plan(b);
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(7);
    let a = &mut s.sources[0];
    a.min_order_qty = 6.into();
    a.max_order_qty = Some(10.into());
    a.lead_time_fixed_days = Some(Decimal::ZERO);
    a.lead_time_per_unit_days = Some(Decimal::ONE);
    // D0 alone takes 6 + 6, both released D0 and ready D6 before buying on D7.
    // The spare unit covers half of D1. One more make lot of 6 due D1
    // covers the rest of D1 and D2, also released D0 and ready D6.
    let r = plan(&s)?;
    assert_eq!(r.planned_orders.len(), 3);
    for (o, d) in r.planned_orders.iter().zip([0, 0, 1]) {
        assert_eq!(o.item_source_id, s.sources[0].id);
        assert_eq!(
            (o.quantity, o.release_date, o.mrp_due_date, o.available_date),
            (6.into(), day(0), Some(day(d)), day(6))
        );
    }
    Ok(())
}

#[test]
fn grouped_surplus_counts_on_the_first_due_day() -> TestResult {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    b.sale(&item, 1, 0);
    b.sale(&item, 300_002, 1);
    let mut s = short_plan(b);
    s.sources[0].max_order_qty = Some(3.into());
    s.policies[0].combine_days = 7;
    // One purchase of 3 released and due D0 leaves 2 for D1.
    // The other 300,000 need 100,000 purchases of 3 released and due D1.
    let r = plan(&s)?;
    assert_eq!(r.planned_orders.len(), 100_001);
    for (i, o) in r.planned_orders.iter().enumerate() {
        let date = day(i32::from(i != 0));
        assert_eq!(
            (o.quantity, o.release_date, o.mrp_due_date),
            (3.into(), date, Some(date))
        );
    }
    Ok(())
}

#[test]
fn unused_vendor_spends_no_lots() -> TestResult {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 1);
    b.buy(&item, 2);
    b.sale(&item, 100_001, 3);
    let mut s = short_plan(b);
    s.sources[1].max_order_qty = Some(1.into());
    s.sources[1].priority = 2;
    // A supplies all 100,001 in one purchase released D2 and due D3.
    check_orders(&s, &[(0, 100_001, 2, 3, 3)])
}
