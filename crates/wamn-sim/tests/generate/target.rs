//! The load of the drawn orders is near the load of the settings.

use chrono::NaiveDate;
use mrp_core::fixture::day;
use mrp_core::{ExtKey, NodeKey, PoolNodeKey};
use rust_decimal::Decimal;
use wamn_sim::generate::catalog::Catalog;
use wamn_sim::generate::load::{LoadLine, of_lines};
use wamn_sim::generate::orders::{SalesDates, generate};
use wamn_sim::generate::profile::DemandProfile;
use wamn_sim::generate::{DemandFault, LoadSettings, OrderSettings, Peak};

use crate::shop::{Shop, ShopBuilder, catalog, dec, load_settings, order_settings};

/// Products that need one hour of setup and some units for each hour on one work center.
fn products(count: usize, week_hours: u64, setup_s: u32, rate: u32) -> (Shop, Catalog) {
    let mut b = ShopBuilder::default();
    b.center("A", &ExtKey("site".into()), week_hours);
    let items = (0..count).map(|at| {
        let item = b.rows.item(&format!("ITEM-{at:03}"));
        b.make(&item, &[("A", setup_s, rate)], &[]);
        item
    });
    let items: Vec<_> = items.collect();
    let catalog = catalog(&items.iter().collect::<Vec<_>>());
    (b.build(), catalog)
}

/// 20 products that share one part with eight hours of setup.
fn shared_part() -> (Shop, Catalog) {
    let mut b = ShopBuilder::default();
    let site = ExtKey("site".into());
    b.center("A", &site, 100_000);
    b.center("B", &site, 70);
    let part = b.rows.item("PART");
    b.make(&part, &[("B", 28_800, 10)], &[]);
    let items: Vec<PoolNodeKey> = (0..20)
        .map(|at| {
            let item = b.rows.item(&format!("ITEM-{at:02}"));
            b.make(&item, &[("A", 0, 10)], &[(&part, 1)]);
            item
        })
        .collect();
    let catalog = catalog(&items.iter().collect::<Vec<_>>());
    (b.build(), catalog)
}

/// Days after the first day of the main part.
fn offset(date: &NaiveDate) -> i64 {
    (*date - day(119)).num_days()
}

/// Keeps Monday to Friday and leaves out some days of the main part.
fn weekdays(catalog: &mut Catalog, closed: std::ops::Range<i64>) {
    let days = &mut catalog.sites[0].working_days;
    days.retain(|day| offset(day).rem_euclid(7) < 5 && !closed.contains(&offset(day)));
}

/// The load of the busiest work center from the drawn lines of 90 days. The main part begins
/// on a Monday.
fn real(shop: &Shop, catalog: &Catalog, settings: &OrderSettings) -> Result<Decimal, DemandFault> {
    let factory = shop.factory();
    let dates = SalesDates::new(day(0), 0, day(119), 90, day(300)).unwrap();
    let profile = DemandProfile::from_settings(catalog, Some(&factory), settings, &dates, 209)?;
    let found = generate(catalog, &profile, settings, &dates)?;
    let lines = found
        .iter()
        .filter(|line| (0..90).contains(&offset(&line.date)));
    let lines = lines.map(|line| {
        let site = &catalog.sites[line.site];
        LoadLine {
            node: NodeKey {
                item_id: site.items[line.item].id.clone(),
                site_location_id: site.id.clone(),
            },
            day: u32::try_from(offset(&line.date)).unwrap(),
            quantity: line.base_quantity,
        }
    });
    let load = of_lines(&factory, &lines.collect::<Vec<_>>(), 90)?;
    Ok(load[0].load_pct.unwrap())
}

fn near(found: Result<Decimal, DemandFault>, target: u32, difference: &str) {
    let found = found.unwrap();
    assert!(
        (found - Decimal::from(target)).abs() <= dec(difference),
        "{found} is not near {target}"
    );
}

#[test]
fn one_order_more_than_items_does_not_double_the_setups() {
    let (shop, catalog) = products(100, 14, 3_600, 100);
    for (orders, target) in [(100, 80), (101, 80), (101, 115), (150, 120)] {
        let settings = order_settings(orders, 100, load_settings(target));
        near(real(&shop, &catalog, &settings), target, "2");
    }
}

#[test]
fn closed_days_are_no_periods() {
    let (shop, mut catalog) = shared_part();
    let settings = |target| order_settings(500, 20, load_settings(target));
    near(real(&shop, &catalog, &settings(90)), 90, "2");
    weekdays(&mut catalog, 0..0);
    for target in [80, 90] {
        near(real(&shop, &catalog, &settings(target)), target, "2");
    }
}

#[test]
fn all_lines_of_an_order_have_one_date() {
    let (shop, catalog) = shared_part();
    for seed in 1..=3 {
        for target in [80, 90] {
            let settings = OrderSettings {
                lines_per_order: 20,
                seed,
                ..order_settings(25, 20, load_settings(target))
            };
            near(real(&shop, &catalog, &settings), target, "3");
        }
    }
}

#[test]
fn items_with_one_line_do_not_all_round_in_the_same_direction() {
    let (shop, catalog) = products(100, 15, 0, 1);
    for target in [77, 78] {
        let settings = order_settings(100, 100, load_settings(target));
        near(real(&shop, &catalog, &settings), target, "1");
    }
    let (shop, catalog) = products(500, 120, 0, 1);
    for seed in 1..=4 {
        let load = LoadSettings {
            variation_percent: 20,
            top_items_percent: 60,
            ..load_settings(80)
        };
        let settings = OrderSettings {
            seed,
            ..order_settings(500, 500, load)
        };
        near(real(&shop, &catalog, &settings), 80, "2");
    }
}

#[test]
fn a_closure_of_some_weeks_keeps_the_load_of_a_top() {
    let settings = |percent| {
        let load = LoadSettings {
            peak: Some(Peak {
                percent,
                day: 45,
                length_days: 42,
            }),
            ..load_settings(80)
        };
        order_settings(900, 20, load)
    };
    for closed in [0..0, 60..90, 35..56] {
        let (shop, mut catalog) = products(20, 1_000, 0, 1);
        weekdays(&mut catalog, closed.clone());
        near(real(&shop, &catalog, &settings(160)), 80, "2");
        let high = real(&shop, &catalog, &settings(300));
        if closed.start == 60 {
            // Fewer other days are left for the units of the top.
            assert!(
                matches!(high, Err(DemandFault::PeakTooHigh { most: 270..=290 })),
                "{high:?}"
            );
        } else {
            near(high, 80, "2");
        }
    }
}

#[test]
fn a_main_part_without_work_is_a_fault_before_the_draw() {
    let (shop, mut catalog) = products(3, 100, 0, 1);
    weekdays(&mut catalog, 0..90);
    let fault = real(&shop, &catalog, &order_settings(10, 3, load_settings(80)));
    assert!(
        matches!(fault, Err(DemandFault::NoWorkingDay { .. })),
        "{fault:?}"
    );
}
