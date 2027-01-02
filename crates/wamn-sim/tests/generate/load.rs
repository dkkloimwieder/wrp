//! Hours of the work centers from sales lines, compared with numbers by hand.

use mrp_core::fixture::day;
use mrp_core::{ExtKey, LotSizingRule, PoolNodeKey};
use rust_decimal::Decimal;
use wamn_sim::generate::DemandFault;
use wamn_sim::generate::load::{CenterLoad, LoadLine, of_lines};

use crate::shop::{Shop, ShopBuilder, at, dec};

/// A pump of two frames. Each item has its own work center.
fn pumps() -> (Shop, PoolNodeKey, PoolNodeKey) {
    let mut b = ShopBuilder::default();
    let [pump, frame, steel] = ["PUMP", "FRAME", "STEEL"].map(|name| b.rows.item(name));
    let site = pump.site_location_id.clone();
    b.center("A", &site, 70);
    b.center("B", &site, 35);
    b.center("IDLE", &site, 40);
    b.make(&pump, &[("A", 3_600, 10)], &[(&frame, 2)]);
    b.make(&frame, &[("B", 1_800, 20)], &[(&steel, 1)]);
    b.rows.buy(&steel, 3);
    let mut shop = b.build();
    shop.source(&pump).operation_yields = vec![80.into()];
    for bom in &mut shop.snapshot.boms {
        for line in &mut bom.components {
            if line.component_item_id == frame.item_id {
                line.component_yield_pct = dec("95.238095");
            }
        }
    }
    shop.source(&frame).max_order_qty = Some(25.into());
    shop.policy(&frame).combine_days = 5;
    (shop, pump, frame)
}

fn lines(node: &PoolNodeKey, rows: &[(u32, u32)]) -> Vec<LoadLine> {
    let rows = rows.iter().map(|(day, units)| LoadLine {
        node: at(node),
        day: *day,
        quantity: (*units).into(),
    });
    rows.collect()
}

fn hours(rows: &[CenterLoad], center: &str) -> (Decimal, Decimal) {
    let row = rows.iter().find(|row| row.work_center == center).unwrap();
    (row.run_hours, row.setup_hours)
}

#[test]
fn hours_lots_and_periods_are_those_by_hand() {
    let (shop, pump, _) = pumps();
    let sales = lines(&pump, &[(0, 8), (1, 8), (7, 4)]);
    let rows = of_lines(&shop.factory(), &sales, 10).unwrap();
    // 25 pumps start for 20 good ones, on three days. They need 52.5 frames in two periods
    // of five days, and 25 frames fill a lot. So the frames need 2.1 lots.
    let shown = |center: &str| {
        let row = rows.iter().find(|row| row.work_center == center).unwrap();
        let numbers = [row.run_hours, row.setup_hours, row.open_hours];
        (numbers, row.load_pct.unwrap())
    };
    assert_eq!(shown("A"), (["2.5", "3", "100"].map(dec), dec("5.5")));
    // 2.625 and 1.05 hours of 50.
    assert_eq!(shown("B"), (["2.6", "1.1", "50"].map(dec), dec("7.4")));
    assert_eq!(shown("IDLE").1, Decimal::ZERO);
    let order: Vec<_> = rows.iter().map(|row| row.work_center.as_str()).collect();
    assert_eq!(order, ["B", "A", "IDLE"]);
    assert_eq!(
        (rows[0].name.as_str(), rows[0].site.as_str()),
        ("Name of B", "site")
    );
}

#[test]
fn the_rules_of_an_item_decide_about_its_lots() {
    // The setup of the frame has 100 hours, and 20 pumps on two days need 52.5 frames.
    let lots = |change: &dyn Fn(&mut Shop, &PoolNodeKey)| {
        let (mut shop, pump, frame) = pumps();
        shop.source(&frame).max_order_qty = None;
        for steps in shop
            .operations
            .values_mut()
            .filter(|steps| steps[0].work_center_id.0 == "B")
        {
            steps[0].setup_s = Some(360_000.into());
        }
        change(&mut shop, &frame);
        let sales = lines(&pump, &[(0, 10), (1, 10)]);
        let rows = of_lines(&shop.factory(), &sales, 10).unwrap();
        hours(&rows, "B").1 / Decimal::ONE_HUNDRED
    };
    // Both days are in one period of five days.
    assert_eq!(lots(&|_, _| ()), Decimal::ONE);
    // Without combined days, each day has its order.
    assert_eq!(
        lots(&|shop, frame| shop.policy(frame).combine_days = 0),
        Decimal::TWO
    );
    let period = |days: Option<u32>| {
        move |shop: &mut Shop, frame: &PoolNodeKey| {
            let policy = shop.policy(frame);
            policy.lot_sizing_rule = LotSizingRule::Poq;
            policy.period_order_days = days;
        }
    };
    assert_eq!(lots(&period(Some(1))), Decimal::TWO);
    assert_eq!(lots(&period(Some(7))), Decimal::ONE);
    // A minimum of 50 allows only 1.05 lots on two days.
    let least = |shop: &mut Shop, frame: &PoolNodeKey| {
        shop.policy(frame).combine_days = 0;
        shop.source(frame).min_order_qty = 50.into();
    };
    assert_eq!(lots(&least), dec("1.05"));
    // A maximum of 12 with a multiple of 5 gives lots of 10.
    let most = |shop: &mut Shop, frame: &PoolNodeKey| {
        shop.source(frame).max_order_qty = Some(12.into());
        shop.source(frame).order_multiple = Some(5.into());
    };
    assert_eq!(lots(&most), dec("5.25"));
    let fixed = |shop: &mut Shop, frame: &PoolNodeKey| {
        let policy = shop.policy(frame);
        policy.lot_sizing_rule = LotSizingRule::Foq;
        policy.fixed_order_qty = Some(21.into());
    };
    assert_eq!(lots(&fixed), dec("2.5"));
}

#[test]
fn the_weeks_show_the_highest_average_of_two_and_of_six_weeks() {
    let mut b = ShopBuilder::default();
    let pump = b.rows.item("PUMP");
    let site = pump.site_location_id.clone();
    b.center("A", &site, 100);
    b.make(&pump, &[("A", 0, 1)], &[]);
    let factory = b.build().factory();
    // Hours of each of nine weeks, and 90 hours in the incomplete last one.
    let weeks = [10, 10, 40, 60, 20, 10, 10, 10, 10, 90];
    let sales: Vec<_> = (0..)
        .zip(weeks)
        .map(|(week, units)| (week * 7 + 1, units))
        .collect();
    let sales = lines(&pump, &sales);
    let rows = of_lines(&factory, &sales, 65).unwrap();
    assert_eq!(rows[0].run_hours, 270.into());
    assert_eq!(rows[0].top_2_weeks_pct, Some(50.into()));
    assert_eq!(rows[0].top_6_weeks_pct, Some(25.into()));
    // With three weeks, all of them count for the six weeks.
    let rows = of_lines(&factory, &sales[..3], 21).unwrap();
    assert_eq!(rows[0].top_6_weeks_pct, Some(20.into()));
    assert_eq!(rows[0].top_2_weeks_pct, Some(25.into()));
    // Without a complete week, the value of all days counts.
    let rows = of_lines(&factory, &sales[..1], 5).unwrap();
    assert_eq!(rows[0].load_pct, rows[0].top_6_weeks_pct);
}

#[test]
fn a_center_without_open_hours_has_no_load() {
    let (mut shop, pump, _) = pumps();
    shop.centers[1].week_s = 0;
    let rows = of_lines(&shop.factory(), &lines(&pump, &[(0, 8)]), 10).unwrap();
    let last = rows.last().unwrap();
    assert_eq!((last.work_center.as_str(), last.load_pct), ("B", None));
    assert!(last.run_hours > Decimal::ZERO);
}

#[test]
fn more_lots_than_mrp_allows_are_refused() {
    let (mut shop, pump, frame) = pumps();
    shop.source(&frame).max_order_qty = Some(1.into());
    // 40,000 pumps start 50,000 and need 105,000 frames on one day.
    let fault = of_lines(&shop.factory(), &lines(&pump, &[(0, 40_000)]), 10).unwrap_err();
    assert_eq!(
        fault,
        DemandFault::LargeQuantity {
            item: "FRAME".into()
        }
    );
    assert!(of_lines(&shop.factory(), &lines(&pump, &[(0, 38_000)]), 10).is_ok());
}

#[test]
fn only_the_source_with_the_first_priority_counts() {
    let mut b = ShopBuilder::default();
    let far = {
        let calendar = b.rows.calendar(127);
        b.rows.site(&calendar)
    };
    let pump = b.rows.item("PUMP");
    let far_pump = b.rows.item_at("PUMP", &far);
    b.center("HERE", &ExtKey("site".into()), 100);
    b.center("FAR", &far, 100);
    b.make(&pump, &[("HERE", 0, 1)], &[]);
    b.make(&far_pump, &[("FAR", 0, 1)], &[]);
    b.rows.transfer(&pump, &far, 2);
    let mut shop = b.build();
    let load = |shop: &Shop| {
        let rows = of_lines(&shop.factory(), &lines(&pump, &[(0, 7)]), 7).unwrap();
        (hours(&rows, "HERE").0, hours(&rows, "FAR").0)
    };
    for row in &mut shop.snapshot.sources {
        row.priority = if row.src_site_location_id.is_some() {
            2
        } else {
            1
        };
    }
    assert_eq!(load(&shop), (7.into(), Decimal::ZERO));
    for row in &mut shop.snapshot.sources {
        row.priority = 3 - row.priority;
    }
    assert_eq!(load(&shop), (Decimal::ZERO, 7.into()));
    // On the first day, only the transfer is valid.
    for row in &mut shop.snapshot.sources {
        if row.src_site_location_id.is_none() && row.site_location_id.0 == "site" {
            (row.priority, row.effective_date) = (1, Some(day(1)));
        }
    }
    assert_eq!(load(&shop), (Decimal::ZERO, 7.into()));
}

#[test]
fn dated_load_checks_each_day_inside_the_period() {
    let (mut shop, _, frame) = pumps();
    shop.source(&frame).max_order_qty = Some(1.into());
    shop.policy(&frame).combine_days = 7;
    // 50,000 and 50,001 unit lots each fit their day.
    assert!(
        of_lines(
            &shop.factory(),
            &lines(&frame, &[(0, 50_000), (1, 50_001)]),
            7
        )
        .is_ok()
    );
}

#[test]
fn a_light_day_cannot_hide_an_overloaded_day() {
    let (mut shop, _, frame) = pumps();
    shop.source(&frame).max_order_qty = Some(1.into());
    shop.policy(&frame).combine_days = 1;
    // D0 alone needs 100,001 unit lots even though D1 needs only one.
    assert_eq!(
        of_lines(&shop.factory(), &lines(&frame, &[(0, 100_001), (1, 1)]), 7),
        Err(DemandFault::LargeQuantity {
            item: "FRAME".into()
        })
    );
}
