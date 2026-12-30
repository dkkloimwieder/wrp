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

fn check_orders(s: &PlanningSnapshot, expected: &[(usize, i32, i32, i32, i32)]) {
    let r = plan(s).unwrap();
    let offset = |d: chrono::NaiveDate| (d - day(0)).num_days();
    let actual: Vec<_> = r
        .planned_orders
        .iter()
        .map(|o| {
            let source = s
                .sources
                .iter()
                .position(|v| v.id == o.item_source_id)
                .unwrap();
            (
                source,
                o.quantity,
                offset(o.release_date),
                offset(o.mrp_due_date.unwrap()),
                offset(o.available_date),
            )
        })
        .collect();
    assert_eq!(
        actual,
        expected
            .iter()
            .map(|&(i, q, r, d, a)| (i, q.into(), r.into(), d.into(), a.into()))
            .collect::<Vec<_>>()
    );
    for o in &r.planned_orders {
        assert!(r.requirements.iter().any(|n| {
            Some(n.need_date) == o.mrp_due_date
                && r.pegs(n.id)
                    .any(|p| p.supply == SupplyRef::Planned(o.id) && p.pegged_qty == o.quantity)
        }));
    }
}

#[test]
#[ignore = "wrp-btb.16: protecting the earlier delivery conflicts with row 173"]
fn fixed_group_keeps_the_first_delivery() {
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
    check_orders(&s, &[(0, 1, 0, 0, 0), (1, 1, 0, 1, 10)]);
}

#[test]
fn shorter_poq_uses_the_uncovered_quantity() {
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
    check_orders(&s, &[(0, 2, 0, 0, 2), (0, 1, 2, 3, 3), (0, 5, 0, 4, 5)]);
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

fn check_units(needs: &[i32], foq: bool) {
    // With maximum or fixed quantity 1, each unit needs one purchase
    // from the only vendor, released D2 for D3. Each sale gets its own count.
    let s = units(needs, foq);
    let r = plan(&s).unwrap();
    assert_eq!(
        r.planned_orders.len(),
        usize::try_from(needs.iter().sum::<i32>()).unwrap()
    );
    assert!(r.planned_orders.iter().all(|o| o.quantity == Decimal::ONE
        && o.item_source_id == s.sources[0].id
        && o.release_date == day(2)
        && o.mrp_due_date == Some(day(3))));
    for (n, &q) in r.requirements.iter().zip(needs) {
        assert_eq!(r.pegs(n.id).count(), usize::try_from(q).unwrap());
    }
}

#[test]
fn one_large_need_with_a_neighbor() {
    // 10,001 + 1 = 10,002. Both totals fit even without a second need.
    check_units(&[10_001, 1], false);
    check_units(&[10_001], false);
}

#[test]
fn fixed_quantity_one() {
    // 6,000 + 6,000 = 12,000 purchases.
    check_units(&[6000, 6000], true);
}

#[test]
fn single_at_limit() {
    check_units(&[100_000], false);
}
#[test]
fn several_at_limit() {
    check_units(&[50_000, 50_000], true);
}
#[test]
fn single_over_limit() {
    assert!(plan(&units(&[100_001], false)).is_err_and(|e| {
        eprintln!("{e}");
        e.is_lot_limit_exceeded()
    }));
}
#[test]
fn several_over_limit() {
    assert!(plan(&units(&[50_000, 50_001], true)).is_err_and(|e| {
        eprintln!("{e}");
        e.is_lot_limit_exceeded()
    }));
}
