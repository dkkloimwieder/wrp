//! Day tables of one item, calculated by hand.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use mrp_core::{
    PlanningResult, PlanningSnapshot, PoolNodeKey,
    fixture::{SnapshotBuilder, day},
    plan,
};
use rust_decimal::Decimal;

/// Compares the lots and the needs of a plan with a table.
///
/// A row has the day, the opening balance, the open orders, the new lots, the needs, the closing
/// balance and the safety stock. An open order is in the row of the day from which it counts.
#[track_caller]
fn check(s: &PlanningSnapshot, node: &PoolNodeKey, table: &[[i32; 7]]) -> PlanningResult {
    let result = plan(s).unwrap();
    let rows = |column: usize| -> Vec<_> {
        let rows = table.iter().filter(|row| row[column] != 0);
        rows.map(|row| (day(row[0]), Decimal::from(row[column])))
            .collect()
    };
    for (row, next) in table.iter().zip(&table[1..]) {
        assert_eq!(row[5], next[1], "the table is wrong after day {}", row[0]);
    }
    for [day, opening, orders, lots, needs, closing, safety] in table {
        assert_eq!(
            opening + orders + lots - needs,
            *closing,
            "day {day} of the table"
        );
        assert!(closing >= safety, "day {day} of the table");
    }
    let lots = result.planned_orders_for_node(node);
    let mut lots: Vec<_> = lots
        .map(|lot| (lot.mrp_due_date.unwrap(), lot.quantity))
        .collect();
    lots.sort();
    assert_eq!(lots, rows(3), "lots");
    let needs = result.requirements.iter().filter(|r| r.node == *node);
    let mut needs: Vec<_> = needs.map(|r| (r.need_date, r.required_qty)).collect();
    needs.sort();
    assert_eq!(needs, rows(4), "needs");
    result
}

#[test]
fn an_order_counts_from_its_arrival_or_from_the_first_day() {
    let mut b = SnapshotBuilder::default();
    let bolt = b.item("bolt");
    b.buy(&bolt, 0);
    b.po(&bolt, 16, 6);
    b.sale(&bolt, 12, 10);
    b.sale(&bolt, 16, 20);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 4.into();
    s.open_order_tolerance_days = Some(0);
    let on_time = [
        [0, 0, 0, 4, 0, 4, 4],
        [6, 4, 16, 0, 0, 20, 4],
        [10, 20, 0, 0, 12, 8, 4],
        [20, 8, 0, 12, 16, 4, 4],
    ];
    check(&s, &bolt, &on_time);
    s.open_order_tolerance_days = None;
    let always = [
        [0, 0, 16, 0, 0, 16, 4],
        [10, 16, 0, 0, 12, 4, 4],
        [20, 4, 0, 16, 16, 4, 4],
    ];
    check(&s, &bolt, &always);
}

#[test]
fn a_minimum_lot_and_a_fixed_week() {
    let mut b = SnapshotBuilder::default();
    let bolt = b.item("bolt");
    b.buy(&bolt, 0);
    b.sale(&bolt, 3, 2);
    b.sale(&bolt, 2, 6);
    b.sale(&bolt, 2, 7);
    let mut s = b.build();
    s.sources[0].min_order_qty = 8.into();
    let minimum = [
        [2, 0, 0, 8, 3, 5, 0],
        [6, 5, 0, 0, 2, 3, 0],
        [7, 3, 0, 0, 2, 1, 0],
    ];
    check(&s, &bolt, &minimum);
    s.sources[0].min_order_qty = Decimal::ZERO;
    s.policies[0].combine_days = 7;
    let week = [
        [2, 0, 0, 5, 3, 2, 0],
        [6, 2, 0, 0, 2, 0, 0],
        [7, 0, 0, 2, 2, 0, 0],
    ];
    check(&s, &bolt, &week);
}

#[test]
fn an_overdue_need_and_the_safety_stock_of_today() {
    let mut b = SnapshotBuilder::default();
    let gear = b.item("gear");
    b.buy(&gear, 0);
    b.sale(&gear, 3, -2);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 2.into();
    check(&s, &gear, &[[-2, 0, 0, 3, 3, 0, 0], [0, 0, 0, 2, 0, 2, 2]]);
}

#[test]
fn a_sale_uses_the_forecast_and_its_reserved_stock() {
    let mut b = SnapshotBuilder::default();
    let spring = b.item("spring");
    b.buy(&spring, 1);
    let sale = b.sale(&spring, 10, 5);
    b.forecast(&spring, 5, 2);
    b.forecast(&spring, 4, 4);
    b.forecast(&spring, 6, 6);
    let stock = b.hard_inventory(&spring, 2);
    b.hard_allocation(&stock, &sale, 2);
    // The sale of 10 uses the forecasts of 4 and 5 before it and 1 of the 6 after it.
    let table = [[5, 2, 0, 8, 10, 0, 0], [6, 0, 0, 5, 5, 0, 0]];
    check(&b.build(), &spring, &table);
}

#[test]
fn a_sale_of_a_phantom_needs_its_parts() {
    let mut b = SnapshotBuilder::default();
    let [kit, nut, rod] = ["kit", "nut", "rod"].map(|name| b.item(name));
    b.buy(&nut, 1);
    b.buy(&rod, 1);
    b.whole(&nut);
    let parts = b.bom(&kit);
    b.component(&parts, &nut, Decimal::new(15, 1));
    b.component(&parts, &rod, 2);
    b.make(&kit, &parts, 0);
    b.sale(&kit, 3, 5);
    let mut s = b.build();
    s.policies[0].phantom = true;
    // 3 kits need 4.5 nuts, which are 5 whole units.
    check(&s, &nut, &[[5, 0, 0, 5, 5, 0, 0]]);
    check(&s, &rod, &[[5, 0, 0, 6, 6, 0, 0]]);
}
