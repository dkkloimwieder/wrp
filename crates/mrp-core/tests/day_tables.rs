//! Day tables of orders and needs, calculated by hand.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use mrp_core::{
    OrderType::{self, Purchase, Transfer, Work},
    PlanningResult, PlanningSnapshot, PoolNodeKey,
    fixture::{SnapshotBuilder, day},
    plan,
};
use rust_decimal::Decimal;

// Good units, MRP start day and MRP due day.
type Lot = (i32, i32, i32);

#[track_caller]
fn check(s: &PlanningSnapshot, expected: &[(&PoolNodeKey, OrderType, &[Lot])]) -> PlanningResult {
    let result = plan(s).unwrap();
    let mut wanted = Vec::new();
    for &(node, kind, lots) in expected {
        for &(qty, start, due) in lots {
            wanted.push((
                node,
                kind,
                Decimal::from(qty),
                Some(day(start)),
                Some(day(due)),
            ));
        }
    }
    let mut actual: Vec<_> = result
        .planned_orders
        .iter()
        .map(|lot| {
            (
                &lot.node,
                lot.order_type,
                lot.quantity,
                lot.mrp_start_date,
                lot.mrp_due_date,
            )
        })
        .collect();
    actual.sort();
    wanted.sort();
    assert_eq!(actual, wanted, "all planned lots");
    for lot in result
        .planned_orders
        .iter()
        .filter(|o| o.order_type == Transfer)
    {
        let demand = mrp_core::DemandRef::PlannedTransferOrder(lot.id);
        let origin = PoolNodeKey {
            site_location_id: lot.src_site_location_id.clone().unwrap(),
            ..lot.node.clone()
        };
        let needs: Vec<_> = result
            .requirements_for_demand(&demand)
            .map(|r| (&r.node, r.required_qty, r.need_date))
            .collect();
        assert_eq!(
            needs,
            [(&origin, lot.quantity, lot.mrp_start_date.unwrap())]
        );
    }
    result
}

/// Checks the balance and needs in a hand table.
///
/// A row has the day, the opening balance, the open orders, the new lots, the needs, the closing
/// balance and the safety stock. An open order is in the row of the day from which it counts.
#[track_caller]
fn balance(result: &PlanningResult, node: &PoolNodeKey, table: &[[i32; 7]]) {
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
    balance(
        &check(&s, &[(&bolt, Purchase, &[(4, 0, 0), (12, 20, 20)])]),
        &bolt,
        &on_time,
    );
    s.open_order_tolerance_days = None;
    let always = [
        [0, 0, 16, 0, 0, 16, 4],
        [10, 16, 0, 0, 12, 4, 4],
        [20, 4, 0, 16, 16, 4, 4],
    ];
    balance(
        &check(&s, &[(&bolt, Purchase, &[(16, 20, 20)])]),
        &bolt,
        &always,
    );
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
    balance(
        &check(&s, &[(&bolt, Purchase, &[(8, 2, 2)])]),
        &bolt,
        &minimum,
    );
    s.sources[0].min_order_qty = Decimal::ZERO;
    s.policies[0].combine_days = 7;
    let week = [
        [2, 0, 0, 5, 3, 2, 0],
        [6, 2, 0, 0, 2, 0, 0],
        [7, 0, 0, 2, 2, 0, 0],
    ];
    balance(
        &check(&s, &[(&bolt, Purchase, &[(5, 2, 2), (2, 7, 7)])]),
        &bolt,
        &week,
    );
}

#[test]
fn an_overdue_need_and_the_safety_stock_of_today() {
    let mut b = SnapshotBuilder::default();
    let gear = b.item("gear");
    b.buy(&gear, 0);
    b.sale(&gear, 3, -2);
    let mut s = b.build();
    s.policies[0].safety_stock_qty = 2.into();
    balance(
        &check(&s, &[(&gear, Purchase, &[(3, -2, -2), (2, 0, 0)])]),
        &gear,
        &[[-2, 0, 0, 3, 3, 0, 0], [0, 0, 0, 2, 0, 2, 2]],
    );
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
    balance(
        &check(&b.build(), &[(&spring, Purchase, &[(8, 4, 5), (5, 5, 6)])]),
        &spring,
        &table,
    );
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
    let result = check(
        &s,
        &[
            (&nut, Purchase, &[(5, 4, 5)]),
            (&rod, Purchase, &[(6, 4, 5)]),
        ],
    );
    balance(&result, &nut, &[[5, 0, 0, 5, 5, 0, 0]]);
    balance(&result, &rod, &[[5, 0, 0, 6, 6, 0, 0]]);
}

fn east(b: &mut SnapshotBuilder, name: &str) -> PoolNodeKey {
    let daily = b.calendar(127);
    let site = b.site(&daily);
    b.item_at(name, &site)
}

fn make_gear(b: &mut SnapshotBuilder, gear: &PoolNodeKey, bolt: Option<&PoolNodeKey>) {
    let parts = b.bom(gear);
    if let Some(bolt) = bolt {
        b.component(&parts, bolt, 2);
    }
    b.make(gear, &parts, 2);
}

#[derive(Clone, Copy)]
enum Case {
    Open,
    FixedQty,
    Period,
    Minimum,
    Reserve,
    FirstNeed,
    FixedWeek,
}

type Sales = &'static [(i32, i32)];
type Lots = &'static [Lot];

/// Sales (quantity, day), finished lots and bolt purchases for case g.
fn table(case: Case) -> (Sales, Lots, Lots) {
    use Case::*;
    match case {
        Open => (
            &[(10, 10), (6, 12)],
            &[(2, 8, 10), (6, 10, 12)],
            &[(11, 7, 10)],
        ),
        FixedQty => (
            &[(5, 10), (6, 12)],
            &[(8, 8, 10), (8, 10, 12)],
            &[(16, 5, 8), (16, 7, 10)],
        ),
        Period => (
            &[(6, 10), (8, 13), (5, 16)],
            &[(10, 8, 10), (4, 8, 13), (5, 14, 16)],
            &[(28, 5, 8), (10, 11, 14)],
        ),
        Minimum => (
            &[(9, 10), (4, 12)],
            &[(12, 8, 10), (8, 10, 12)],
            &[(24, 5, 8), (16, 7, 10)],
        ),
        Reserve => (&[(5, 10)], &[(5, 8, 10)], &[(10, 5, 8)]),
        FirstNeed => (
            &[(4, 10), (4, 14), (4, 18)],
            &[(8, 8, 10), (4, 16, 18)],
            &[(16, 5, 8), (8, 13, 16)],
        ),
        FixedWeek => (
            &[(4, 10), (4, 14), (4, 18)],
            &[(4, 8, 10), (8, 12, 14)],
            &[(8, 5, 8), (16, 9, 12)],
        ),
    }
}

fn gear_source(
    b: &mut SnapshotBuilder,
    kind: OrderType,
    with_bolts: bool,
) -> (PoolNodeKey, PoolNodeKey, Option<PoolNodeKey>) {
    let main = b.item("gear");
    let gear = if kind == Transfer {
        east(b, "gear")
    } else {
        main.clone()
    };
    let bolt = with_bolts.then(|| b.item("bolt"));
    match kind {
        Purchase => {
            b.buy(&gear, 2);
        }
        Work => make_gear(b, &gear, bolt.as_ref()),
        Transfer => {
            b.free_stock(&main, 100);
            b.transfer(&gear, &main.site_location_id, 2);
            // The origin needs a valid route even though stock covers every dispatch.
            b.buy(&main, 0);
        }
    }
    (main, gear, bolt)
}

fn open_order(b: &mut SnapshotBuilder, kind: OrderType, main: &PoolNodeKey, gear: &PoolNodeKey) {
    match kind {
        Purchase => b.po(gear, 4, 9),
        Work => b.work_order(gear, 4, 7, 9, Some(2)),
        Transfer => b.transfer_in_transit("line", gear, &main.site_location_id, 4, 9),
    };
}

fn weekday_lots(case: Case, kind: OrderType) -> (Lots, Lots) {
    use Case::*;
    match case {
        Open => (&[(2, 8, 10), (6, 9, 12)], &[(11, 4, 9)]),
        FixedQty => (&[(8, 8, 10), (8, 9, 12)], &[(16, 3, 8), (16, 4, 9)]),
        Period => (
            &[(10, 8, 10), (4, 8, 13), (5, 14, 16)],
            &[(28, 3, 8), (10, 9, 14)],
        ),
        Minimum => (&[(12, 8, 10), (8, 9, 12)], &[(24, 3, 8), (16, 4, 9)]),
        Reserve => (&[(5, 8, 10)], &[(10, 3, 8)]),
        FirstNeed => (&[(8, 8, 10), (4, 16, 18)], &[(16, 3, 8), (8, 11, 16)]),
        FixedWeek if kind == Transfer => (&[(4, 8, 10), (8, 11, 14)], &[]),
        FixedWeek => (&[(4, 8, 10), (8, 10, 14)], &[(8, 3, 8), (16, 7, 10)]),
    }
}

fn snapshot(b: SnapshotBuilder, weekdays: bool) -> PlanningSnapshot {
    let mut s = b.build();
    if weekdays {
        for calendar in &mut s.calendars {
            calendar.workday_mask = 31;
        }
    }
    s
}

fn run_case(case: Case, kind: OrderType, with_bolts: bool, weekdays: bool) {
    use Case::*;
    use mrp_core::{CombineStart, LotSizingRule, SafetyStockPolicy};
    let (sales, lots, purchases) = table(case);
    let (lots, purchases) = if weekdays {
        weekday_lots(case, kind)
    } else {
        (lots, purchases)
    };
    let mut b = SnapshotBuilder::default();
    let (main, gear, bolt) = gear_source(&mut b, kind, with_bolts);
    if let Some(part) = &bolt {
        b.buy(part, 3);
        if matches!(case, Open) {
            b.free_stock(part, 5);
        }
    }
    if matches!(case, Open) {
        b.free_stock(&gear, 4);
        open_order(&mut b, kind, &main, &gear);
    }
    if matches!(case, Reserve) {
        b.free_stock(&gear, 3);
    }
    for &(qty, date) in sales {
        b.sale(&gear, qty, date);
    }
    let mut s = snapshot(b, weekdays);
    s.open_order_tolerance_days = Some(0);
    let gear_index = s
        .policies
        .iter()
        .position(|p| p.site_location_id == gear.site_location_id && p.item_id == gear.item_id)
        .unwrap();
    let policy = &mut s.policies[gear_index];
    match case {
        Open => {}
        FixedQty => {
            policy.lot_sizing_rule = LotSizingRule::Foq;
            policy.fixed_order_qty = Some(8.into());
        }
        Period => {
            policy.lot_sizing_rule = LotSizingRule::Poq;
            policy.period_order_days = Some(5);
            s.sources[0].max_order_qty = Some(10.into());
        }
        Minimum => {
            s.sources[0].min_order_qty = 8.into();
            s.sources[0].order_multiple = Some(4.into());
        }
        Reserve => policy.safety_stock_qty = 3.into(),
        FirstNeed | FixedWeek => {
            policy.combine_days = 7;
            s.combine_start = if matches!(case, FirstNeed) {
                CombineStart::FirstNeed
            } else {
                CombineStart::Fixed
            };
        }
    }
    let mut expected = vec![(&gear, kind, lots)];
    if let Some(part) = &bolt {
        expected.push((part, Purchase, purchases));
    }
    let result = check(&s, &expected);
    if kind == Transfer {
        let mut needs: Vec<_> = result
            .requirements
            .iter()
            .filter(|r| r.node == main)
            .map(|r| (r.required_qty, r.need_date))
            .collect();
        let mut wanted: Vec<_> = lots
            .iter()
            .map(|&(qty, start, _)| (Decimal::from(qty), day(start)))
            .collect();
        needs.sort();
        wanted.sort();
        assert_eq!(needs, wanted, "origin needs");
    }
    if matches!(case, Reserve) {
        s.policies[gear_index].safety_stock_policy = SafetyStockPolicy::Hard;
        check(&s, &expected);
    }
}

macro_rules! cases {
    ($name:ident, $case:ident, $weekdays:literal) => {
        mod $name {
            use super::*;
            #[test]
            fn purchase() {
                run_case(Case::$case, Purchase, false, $weekdays);
            }
            #[test]
            fn work() {
                run_case(Case::$case, Work, false, $weekdays);
            }
            #[test]
            fn transfer() {
                run_case(Case::$case, Transfer, false, $weekdays);
            }
            #[test]
            fn g_work_and_purchase() {
                run_case(Case::$case, Work, true, $weekdays);
            }
        }
    };
}

cases!(a, Open, false);
cases!(b, FixedQty, false);
cases!(c, Period, false);
cases!(d, Minimum, false);
cases!(e, Reserve, false);
cases!(f_first_need, FirstNeed, false);
cases!(f_fixed, FixedWeek, false);

mod weekdays {
    use super::*;
    cases!(a, Open, true);
    cases!(b, FixedQty, true);
    cases!(c, Period, true);
    cases!(d, Minimum, true);
    cases!(e, Reserve, true);
    cases!(f_first_need, FirstNeed, true);
    cases!(f_fixed, FixedWeek, true);
    #[test]
    fn h_transfer_and_work() {
        transfer_gears(Work, false, true);
    }
    #[test]
    fn i_transfer_and_purchase() {
        transfer_gears(Purchase, false, true);
    }
    #[test]
    fn j_transfer_work_and_purchase() {
        transfer_gears(Work, true, true);
    }
    #[test]
    fn k_transfer_parts() {
        transfer_parts(true);
    }
    #[test]
    fn l_shared_part() {
        shared_part(true);
    }
    #[test]
    fn m_yield() {
        gear_yield(true);
    }
    #[test]
    fn n_east_open_daily() {
        let mut b = SnapshotBuilder::default();
        let gear = b.item("gear");
        let far = east(&mut b, "gear");
        make_gear(&mut b, &gear, None);
        b.transfer(&far, &gear.site_location_id, 2);
        b.sale(&far, 5, 14);
        let mut s = b.build();
        s.calendars[0].workday_mask = 31;
        check(
            &s,
            &[
                (&far, Transfer, &[(5, 11, 14)]),
                (&gear, Work, &[(5, 9, 11)]),
            ],
        );
    }
}

fn transfer_gears(kind: OrderType, with_bolts: bool, weekdays: bool) {
    let mut b = SnapshotBuilder::default();
    let gear = b.item("gear");
    let far = east(&mut b, "gear");
    let bolt = with_bolts.then(|| b.item("bolt"));
    let transfer: Lots = if weekdays {
        &[(5, 7, 12)]
    } else {
        &[(5, 8, 12)]
    };
    let mut expected = vec![(&far, Transfer, transfer)];
    b.transfer(&far, &gear.site_location_id, 4);
    b.sale(&far, 5, 12);
    if kind == Purchase {
        b.buy(&gear, 3);
        expected.push((
            &gear,
            Purchase,
            if weekdays { &[(5, 2, 7)] } else { &[(5, 5, 8)] },
        ));
    } else {
        make_gear(&mut b, &gear, bolt.as_ref());
        expected.push((
            &gear,
            Work,
            if weekdays { &[(5, 3, 7)] } else { &[(5, 6, 8)] },
        ));
    }
    if let Some(part) = &bolt {
        b.buy(part, 3);
        expected.push((
            part,
            Purchase,
            if weekdays {
                &[(10, 0, 3)]
            } else {
                &[(10, 3, 6)]
            },
        ));
    }
    check(&snapshot(b, weekdays), &expected);
}

#[test]
fn h_transfer_and_work() {
    transfer_gears(Work, false, false);
}
#[test]
fn i_transfer_and_purchase() {
    transfer_gears(Purchase, false, false);
}
#[test]
fn j_transfer_work_and_purchase() {
    transfer_gears(Work, true, false);
}

#[test]
fn k_transfer_parts() {
    transfer_parts(false);
}

fn transfer_parts(weekdays: bool) {
    let mut b = SnapshotBuilder::default();
    let bolt = b.item("bolt");
    let gear = east(&mut b, "gear");
    let far = b.item_at("bolt", &gear.site_location_id);
    b.buy(&bolt, 3);
    b.transfer(&far, &bolt.site_location_id, 1);
    make_gear(&mut b, &gear, Some(&far));
    b.sale(&gear, 5, 12);
    check(
        &snapshot(b, weekdays),
        &[
            (
                &gear,
                Work,
                if weekdays {
                    &[(5, 9, 12)]
                } else {
                    &[(5, 10, 12)]
                },
            ),
            (
                &far,
                Transfer,
                if weekdays {
                    &[(10, 8, 9)]
                } else {
                    &[(10, 9, 10)]
                },
            ),
            (
                &bolt,
                Purchase,
                if weekdays {
                    &[(10, 3, 8)]
                } else {
                    &[(10, 6, 9)]
                },
            ),
        ],
    );
}

#[test]
fn l_shared_part() {
    shared_part(false);
}

fn shared_part(weekdays: bool) {
    let mut b = SnapshotBuilder::default();
    let [pump, gear, bolt] = ["pump", "gear", "bolt"].map(|name| b.item(name));
    let parts = b.bom(&pump);
    b.component(&parts, &gear, 1);
    b.component(&parts, &bolt, 3);
    b.make(&pump, &parts, 1);
    make_gear(&mut b, &gear, Some(&bolt));
    b.buy(&bolt, 3);
    b.sale(&pump, 4, 10);
    check(
        &snapshot(b, weekdays),
        &[
            (&pump, Work, &[(4, 9, 10)]),
            (&gear, Work, &[(4, 7, 9)]),
            (
                &bolt,
                Purchase,
                if weekdays {
                    &[(8, 2, 7), (12, 4, 9)]
                } else {
                    &[(8, 4, 7), (12, 6, 9)]
                },
            ),
        ],
    );
}

#[test]
fn m_yield() {
    gear_yield(false);
}

fn gear_yield(weekdays: bool) {
    let mut b = SnapshotBuilder::default();
    let gear = b.item("gear");
    let bolt = b.item("bolt");
    make_gear(&mut b, &gear, Some(&bolt));
    b.buy(&bolt, 3);
    b.sale(&gear, 8, 10);
    let mut s = snapshot(b, weekdays);
    s.sources[0].operation_yields = vec![80.into()];
    let result = check(
        &s,
        &[
            (&gear, Work, &[(8, 8, 10)]),
            (
                &bolt,
                Purchase,
                if weekdays {
                    &[(20, 3, 8)]
                } else {
                    &[(20, 5, 8)]
                },
            ),
        ],
    );
    assert_eq!(
        result
            .planned_orders_for_node(&gear)
            .next()
            .unwrap()
            .start_qty,
        Decimal::from(10)
    );
}

fn reorder(
    kind: OrderType,
    stock: i32,
    sale: Option<(i32, i32)>,
    fixed: bool,
    expected: Option<i32>,
) {
    use mrp_core::{LotSizingRule, PlanningMethod};
    for later in [false, true] {
        let mut b = SnapshotBuilder::default();
        let (main, gear, _) = gear_source(&mut b, kind, false);
        b.free_stock(&gear, stock);
        if let Some((qty, date)) = sale {
            b.sale(&gear, qty, date);
        } else {
            open_order(&mut b, kind, &main, &gear);
        }
        if later {
            b.sale(&gear, 30, 20);
        }
        let mut s = b.build();
        let p = s
            .policies
            .iter_mut()
            .find(|p| p.site_location_id == gear.site_location_id)
            .unwrap();
        p.planning_method = PlanningMethod::Rop;
        p.reorder_point_qty = Some(8.into());
        if fixed {
            p.lot_sizing_rule = LotSizingRule::Foq;
            p.fixed_order_qty = Some(10.into());
        } else {
            p.lot_sizing_rule = LotSizingRule::MinMax;
            p.max_stock_qty = Some(20.into());
        }
        let result = plan(&s).unwrap();
        let actual: Vec<_> = result
            .planned_orders
            .iter()
            .map(|o| (&o.node, o.order_type, o.quantity))
            .collect();
        let wanted = expected.map(|qty| (&gear, kind, Decimal::from(qty)));
        assert_eq!(actual, wanted.as_slice(), "{kind:?}, later sale {later}");
    }
}

macro_rules! reorder_case {
    ($name:ident,$stock:expr,$sale:expr,$fixed:expr,$expected:expr) => {
        mod $name {
            use super::*;
            #[test]
            fn purchase() {
                reorder(Purchase, $stock, $sale, $fixed, $expected);
            }
            #[test]
            fn work() {
                reorder(Work, $stock, $sale, $fixed, $expected);
            }
            #[test]
            fn transfer() {
                reorder(Transfer, $stock, $sale, $fixed, $expected);
            }
        }
    };
}

reorder_case!(reorder_below, 5, Some((6, 10)), false, Some(15));
reorder_case!(reorder_at_point, 9, Some((1, 0)), false, Some(12));
reorder_case!(reorder_above, 9, Some((6, 10)), false, None);
reorder_case!(reorder_fixed, 5, Some((6, 10)), true, Some(10));
reorder_case!(reorder_open, 5, None, false, None);

fn tolerance(kind: OrderType, days: Option<u32>, lot: Lot) {
    let mut b = SnapshotBuilder::default();
    let (main, gear, _) = gear_source(&mut b, kind, false);
    match kind {
        Purchase => b.po(&gear, 10, 12),
        Work => b.work_order(&gear, 10, 10, 12, Some(2)),
        Transfer => b.transfer_in_transit("line", &gear, &main.site_location_id, 10, 12),
    };
    b.sale(&gear, 6, 8);
    b.sale(&gear, 6, 14);
    let mut s = b.build();
    s.open_order_tolerance_days = days;
    check(&s, &[(&gear, kind, &[lot])]);
}

macro_rules! tolerance_cases {
    ($name:ident,$days:expr,$lot:expr) => {
        mod $name {
            use super::*;
            #[test]
            fn purchase() {
                tolerance(Purchase, $days, $lot);
            }
            #[test]
            fn work() {
                tolerance(Work, $days, $lot);
            }
            #[test]
            fn transfer() {
                tolerance(Transfer, $days, $lot);
            }
        }
    };
}
tolerance_cases!(tolerance_none, None, (2, 12, 14));
tolerance_cases!(tolerance_zero, Some(0), (6, 6, 8));
tolerance_cases!(tolerance_three, Some(3), (6, 6, 8));
tolerance_cases!(tolerance_four, Some(4), (2, 12, 14));

#[test]
fn safety_stock_alone_with_a_maximum_lot() {
    for kind in [Purchase, Work, Transfer] {
        let mut b = SnapshotBuilder::default();
        let (_, gear, _) = gear_source(&mut b, kind, false);
        let mut s = b.build();
        let policy = s
            .policies
            .iter_mut()
            .find(|p| p.site_location_id == gear.site_location_id)
            .unwrap();
        policy.safety_stock_qty = 10.into();
        s.sources[0].lead_time_days = 0;
        s.sources[0].max_order_qty = Some(4.into());
        let result = check(&s, &[(&gear, kind, &[(4, 0, 0), (4, 0, 0), (2, 0, 0)])]);
        let mut lots = Vec::new();
        for lot in result.planned_orders.iter() {
            assert_eq!(lot.trigger_type, mrp_core::TriggerType::SafetyStockRefill);
            lots.push((lot.split_index, lot.quantity));
        }
        lots.sort();
        assert_eq!(lots, [(1, 4.into()), (2, 4.into()), (3, 2.into())]);
    }
}
