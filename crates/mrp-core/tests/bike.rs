//! Small MRP steps of the owner, each one with a table calculated by hand.
//!
//! A row has the units, the start or order day and the due day. Every day is a working day.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use mrp_core::{
    ActionType, CombineStart, ExpiringStock, ExtKey, MrpDates, OrderType, PlanningResult,
    PlanningSnapshot, PoolNodeKey,
    fixture::{SnapshotBuilder, day},
    plan,
};
use rust_decimal::Decimal;

const NAMES: [&str; 4] = ["bike", "wheel", "frame", "spoke"];
type Nodes = [PoolNodeKey; 4];

/// A bike has 2 wheels and 1 frame, and a wheel has 3 spokes. There is no stock and no order.
fn shop() -> (SnapshotBuilder, Nodes) {
    let mut b = SnapshotBuilder::default();
    let nodes = NAMES.map(|name| b.item(name));
    let [bike, wheel, frame, spoke] = &nodes;
    let parts = b.bom(bike);
    b.component(&parts, wheel, 2);
    b.component(&parts, frame, 1);
    b.make(bike, &parts, 1);
    let parts = b.bom(wheel);
    b.component(&parts, spoke, 3);
    b.make(wheel, &parts, 1);
    b.buy(frame, 3);
    b.buy(spoke, 2);
    (b, nodes)
}

/// The shop with a sale of 4 bikes on day 10.
fn base() -> (SnapshotBuilder, Nodes) {
    let (mut b, nodes) = shop();
    b.sale(&nodes[0], 4, 10);
    (b, nodes)
}

fn offset(date: chrono::NaiveDate) -> i64 {
    (date - day(0)).num_days()
}

/// Returns the day on which the only need of an item is covered.
fn covered(result: &PlanningResult, node: &PoolNodeKey) -> Option<i64> {
    let mut needs = result.requirements.iter().filter(|r| r.node == *node);
    let need = needs.next().unwrap();
    assert!(needs.next().is_none());
    need.projected_coverage_date.map(offset)
}

/// Compares all planned orders with the rows of the table.
#[track_caller]
fn check(
    s: &PlanningSnapshot,
    nodes: &Nodes,
    expected: &[(&str, i64, i64, i64)],
) -> PlanningResult {
    let result = plan(s).unwrap();
    let mut rows = Vec::new();
    for (node, name) in nodes.iter().zip(NAMES) {
        let orders = result.planned_orders_for_node(node);
        let mut orders: Vec<_> = orders
            .map(|o| {
                (
                    name,
                    o.quantity,
                    offset(o.release_date),
                    offset(o.receipt_date),
                )
            })
            .collect();
        orders.sort_by_key(|row| row.3);
        rows.extend(orders);
    }
    for (name, units, start, due) in &rows {
        println!("{name} {units} ({start}>{due})");
    }
    let expected: Vec<_> = expected
        .iter()
        .map(|&(name, units, start, due)| (name, Decimal::from(units), start, due))
        .collect();
    assert_eq!(rows, expected);
    result
}

#[test]
fn step_01_four_bikes_on_day_10() {
    let (b, nodes) = base();
    let rows = [
        ("bike", 4, 9, 10),
        ("wheel", 8, 8, 9),
        ("frame", 4, 6, 9),
        ("spoke", 24, 6, 8),
    ];
    check(&b.build(), &nodes, &rows);
}

#[test]
fn step_02_three_wheels_in_stock() {
    let (mut b, nodes) = base();
    b.free_stock(&nodes[1], 3);
    let rows = [
        ("bike", 4, 9, 10),
        ("wheel", 5, 8, 9),
        ("frame", 4, 6, 9),
        ("spoke", 15, 6, 8),
    ];
    check(&b.build(), &nodes, &rows);
}

#[test]
fn step_03_ten_spokes_on_order() {
    let (mut b, nodes) = base();
    b.free_stock(&nodes[1], 3);
    b.po(&nodes[3], 10, 5);
    let rows = [
        ("bike", 4, 9, 10),
        ("wheel", 5, 8, 9),
        ("frame", 4, 6, 9),
        ("spoke", 5, 6, 8),
    ];
    check(&b.build(), &nodes, &rows);
}

#[test]
fn step_04_safety_stock_of_two_wheels() {
    let (mut b, nodes) = base();
    b.free_stock(&nodes[1], 3);
    b.po(&nodes[3], 10, 5);
    let mut s = b.build();
    s.policies[1].safety_stock_qty = 2.into();
    let rows = [
        ("bike", 4, 9, 10),
        ("wheel", 7, 8, 9),
        ("frame", 4, 6, 9),
        ("spoke", 11, 6, 8),
    ];
    check(&s, &nodes, &rows);
}

#[test]
fn step_05_a_second_sale_on_day_12() {
    let (mut b, nodes) = base();
    b.sale(&nodes[0], 2, 12);
    let rows = [
        ("bike", 4, 9, 10),
        ("bike", 2, 11, 12),
        ("wheel", 8, 8, 9),
        ("wheel", 4, 10, 11),
        ("frame", 4, 6, 9),
        ("frame", 2, 8, 11),
        ("spoke", 24, 6, 8),
        ("spoke", 12, 8, 10),
    ];
    check(&b.build(), &nodes, &rows);
}

#[test]
fn step_06_seven_days_combined_from_the_first_need() {
    let (mut b, nodes) = base();
    b.sale(&nodes[0], 2, 12);
    let mut s = b.build();
    s.combine_start = CombineStart::FirstNeed;
    for policy in &mut s.policies {
        policy.combine_days = 7;
    }
    let rows = [
        ("bike", 6, 9, 10),
        ("wheel", 12, 8, 9),
        ("frame", 6, 6, 9),
        ("spoke", 36, 6, 8),
    ];
    check(&s, &nodes, &rows);
}

#[test]
fn step_07_real_frames_come_three_days_late() {
    let (mut b, nodes) = base();
    b.po(&nodes[2], 4, 12);
    let rows = [("bike", 4, 9, 10), ("wheel", 8, 8, 9), ("spoke", 24, 6, 8)];
    let result = check(&b.build(), &nodes, &rows);
    let late = result.actions.iter();
    let mut late = late.filter(|a| a.action_type == ActionType::RescheduleIn);
    let frames = late.next().unwrap();
    assert_eq!(frames.node, nodes[2]);
    assert_eq!(frames.scheduled_date, Some(day(12)));
    assert_eq!(frames.suggested_date, Some(day(9)));
    assert!(late.next().is_none());
    assert_eq!(covered(&result, &nodes[0]), Some(13));
}

#[test]
fn step_08_the_plan_stays_while_the_work_goes_on() {
    // Day 6, after ordering.
    let (mut b, nodes) = base();
    b.po(&nodes[2], 4, 9);
    b.po(&nodes[3], 24, 8);
    let mut s = b.build();
    s.snapshot_date = day(6);
    check(&s, &nodes, &[("bike", 4, 9, 10), ("wheel", 8, 8, 9)]);
    // Day 8, the wheel job took its spokes.
    let (mut b, nodes) = base();
    b.po(&nodes[2], 4, 9);
    b.work_order(&nodes[1], 8, 8, 9, Some(1));
    let mut s = b.build();
    s.snapshot_date = day(8);
    check(&s, &nodes, &[("bike", 4, 9, 10)]);
    // Day 9, the bike job took its wheels and frames.
    let (mut b, nodes) = base();
    b.work_order(&nodes[0], 4, 9, 10, Some(1));
    let mut s = b.build();
    s.snapshot_date = day(9);
    check(&s, &nodes, &[]);
    // Day 10, the bikes are in stock.
    let (mut b, nodes) = base();
    b.free_stock(&nodes[0], 4);
    let mut s = b.build();
    s.snapshot_date = day(10);
    let result = check(&s, &nodes, &[]);
    assert_eq!(result.actions, []);
}

#[test]
fn step_09_the_wheel_job_gave_seven_wheels() {
    let (mut b, nodes) = base();
    b.free_stock(&nodes[1], 7);
    b.free_stock(&nodes[2], 4);
    let mut s = b.build();
    s.snapshot_date = day(9);
    // The spokes come on day 11, so the wheel is ready on day 12 and the bikes on day 13.
    let rows = [("bike", 4, 9, 10), ("wheel", 1, 9, 10), ("spoke", 3, 9, 11)];
    let result = check(&s, &nodes, &rows);
    for (node, ready) in [(&nodes[3], 11), (&nodes[1], 12), (&nodes[0], 13)] {
        let order = result.planned_orders_for_node(node).next().unwrap();
        assert_eq!(order.projected_available_date, Some(day(ready)));
    }
    assert_eq!(covered(&result, &nodes[0]), Some(13));
}

/// Puts all free units of a stock row into one lot with a last usable day.
fn expires(s: &mut PlanningSnapshot, node: &PoolNodeKey, last: i32) {
    let mut rows = s.opening_stock.iter_mut();
    let stock = rows.find(|row| row.node == *node).unwrap();
    let lot = ExpiringStock {
        free_qty: std::mem::take(&mut stock.free_qty),
        last_usable_date: day(last),
    };
    stock.expiring.insert(ExtKey("lot".into()), lot);
}

#[test]
fn step_14_late_frames_with_a_tolerance_of_zero_days() {
    let (mut b, nodes) = base();
    b.po(&nodes[2], 4, 12);
    let mut s = b.build();
    s.open_order_tolerance_days = Some(0);
    s.supplies[0].mrp_dates = Some(MrpDates {
        start: day(6),
        due: day(9),
    });
    let rows = [
        ("bike", 4, 9, 10),
        ("wheel", 8, 8, 9),
        ("frame", 4, 6, 9),
        ("spoke", 24, 6, 8),
    ];
    let result = check(&s, &nodes, &rows);
    // The bikes take the new frames. The late ones are left over.
    assert_eq!(covered(&result, &nodes[0]), Some(10));
}

#[test]
fn step_15_a_later_schedule_only_decides_if_a_lot_is_usable() {
    let a = [("wheel", 7, 8, 9), ("frame", 4, 6, 9), ("spoke", 21, 6, 8)];
    let c = [
        ("wheel", 7, 8, 9),
        ("wheel", 1, 10, 11),
        ("frame", 4, 6, 9),
        ("spoke", 21, 6, 8),
        ("spoke", 3, 8, 10),
    ];
    for (last, rows) in [(None, &a[..]), (Some(30), &a), (Some(10), &c)] {
        let (mut b, nodes) = base();
        let job = b.firm_planned_order(&nodes[0], 4, 13, OrderType::Work);
        b.firm_planned_order_line(&job, &nodes[1], 8, 12);
        b.firm_planned_order_line(&job, &nodes[2], 4, 12);
        b.free_stock(&nodes[1], 1);
        let mut s = b.build();
        s.supplies[0].start_date = Some(day(12));
        s.supplies[0].mrp_dates = Some(MrpDates {
            start: day(9),
            due: day(10),
        });
        if let Some(last) = last {
            expires(&mut s, &nodes[1], last);
        }
        println!("last usable day {last:?}");
        check(&s, &nodes, rows);
    }
}

#[test]
fn step_16_expiry_after_the_horizon_does_not_count() {
    let a = [("bike", 4, 9, 10), ("frame", 4, 6, 9)];
    let b = [
        ("bike", 4, 9, 10),
        ("wheel", 2, 100, 101),
        ("frame", 4, 6, 9),
        ("spoke", 6, 98, 100),
    ];
    for (last, rows) in [(365, &a[..]), (100, &b)] {
        let (mut b, nodes) = base();
        b.free_stock(&nodes[1], 20);
        let mut s = b.build();
        assert_eq!(s.calc_horizon_date, day(180));
        s.policies[1].safety_stock_qty = 2.into();
        expires(&mut s, &nodes[1], last);
        println!("last usable day {last}");
        check(&s, &nodes, rows);
    }
}
