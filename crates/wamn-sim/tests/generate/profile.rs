//! The items, the shares and the size of the demand.

use std::collections::BTreeSet;

use chrono::NaiveDate;
use mrp_core::fixture::day;
use mrp_core::{ExtKey, PoolNodeKey};
use rust_decimal::Decimal;
use sim_core::random::Generator;
use wamn_sim::generate::catalog::Catalog;
use wamn_sim::generate::factory::Factory;
use wamn_sim::generate::orders::SalesDates;
use wamn_sim::generate::profile::DemandProfile;
use wamn_sim::generate::{DemandFault, OrderSettings, Peak, Quantity};

use crate::shop::{ShopBuilder, catalog, dec, load_settings, order_settings};

const UNIT: u128 = 1_000_000;

/// One pump that needs one hour on a work center with 70 open hours in a week.
fn one_pump(setup_s: u32) -> (ShopBuilder, PoolNodeKey) {
    let mut b = ShopBuilder::default();
    let pump = b.rows.item("PUMP");
    b.center("A", &pump.site_location_id, 70);
    b.make(&pump, &[("A", setup_s, 1)], &[]);
    (b, pump)
}

fn settings(orders: u32, percent: u32) -> OrderSettings {
    OrderSettings {
        sales_days: 7,
        ..order_settings(orders, 1, load_settings(percent))
    }
}

/// The profile of a run that has only the main part.
fn profile_of(
    catalog: &Catalog,
    factory: Option<&Factory>,
    settings: &OrderSettings,
) -> Result<DemandProfile, DemandFault> {
    let days = settings.sales_days;
    let last = day(i32::try_from(days).unwrap() - 1);
    let dates = SalesDates::new(day(0), 0, day(0), days, last).unwrap();
    DemandProfile::from_settings(catalog, factory, settings, &dates, days)
}

fn units(profile: &DemandProfile) -> Vec<u128> {
    let items = profile.sites().iter().flat_map(|site| &site.items);
    items.map(|item| item.units).collect()
}

#[test]
fn the_size_fills_the_busiest_center_exactly_to_the_target() {
    let size = |setup_s: u32, orders: u32| {
        let (b, pump) = one_pump(setup_s);
        let factory = b.build().factory();
        let settings = settings(orders, 50);
        let profile = profile_of(&catalog(&[&pump]), Some(&factory), &settings);
        units(&profile.unwrap())[0]
    };
    // Half of 70 hours at one hour for each pump.
    assert_eq!(size(0, 1), 35 * UNIT);
    // One order gives one lot with one hour of setup.
    assert_eq!(size(3_600, 1), 34 * UNIT);
    // Two orders are on 7 * (1 - (6 / 7)^2) = 13 / 7 days on average, which leaves 33.1428...
    assert_eq!(size(3_600, 2), 33_142_000);
}

#[test]
fn a_load_that_no_quantity_reaches_is_a_fault() {
    let (b, pump) = one_pump(3_600);
    let mut shop = b.build();
    let catalog = catalog(&[&pump]);
    let fault = |shop: &crate::shop::Shop, orders: u32, percent: u32| {
        let settings = settings(orders, percent);
        let factory = shop.factory();
        profile_of(&catalog, Some(&factory), &settings).unwrap_err()
    };
    // 10 pumps need 10 hours, and their orders are on 7 * (1 - (6 / 7)^10) = 5.5 days.
    let expected = DemandFault::LoadTooLow {
        work_center: "A".into(),
        site: "site".into(),
        percent: dec("22.2"),
    };
    assert_eq!(fault(&shop, 10, 20), expected);

    // 100,000 lots of 0.0001 pumps are 10 pumps for the one day with an order.
    shop.source(&pump).max_order_qty = Some(dec("0.0001"));
    for steps in shop.operations.values_mut() {
        steps[0].setup_s = Some(Decimal::ZERO);
    }
    let expected = DemandFault::LoadTooHigh {
        item: "PUMP".into(),
        percent: dec("14.2"),
    };
    assert_eq!(fault(&shop, 1, 50), expected);

    shop.centers[0].week_s = 0;
    assert_eq!(fault(&shop, 1, 50), DemandFault::NoOpenHours);
}

#[test]
fn a_quantity_between_two_limits_needs_no_factory() {
    let (_, pump) = one_pump(0);
    let mut settings = settings(6, 50);
    settings.quantity = Quantity::Range { min: 1, max: 10 };
    let mut catalog = catalog(&[&pump]);
    let profile = profile_of(&catalog, None, &settings).unwrap();
    // Six lines of 5.5 units on average.
    assert_eq!(units(&profile), [33 * UNIT]);
    settings.quantity = Quantity::Range {
        min: 1,
        max: 999_999_999_999,
    };
    assert!(profile_of(&catalog, None, &settings).is_ok());
    catalog.sites[0].items[0].rate = Some(12.into());
    let fault = profile_of(&catalog, None, &settings).unwrap_err();
    assert_eq!(
        fault,
        DemandFault::LargeQuantity {
            item: "PUMP".into()
        }
    );
}

#[test]
fn a_catalog_without_a_fitting_item_is_a_fault() {
    let (_, pump) = one_pump(0);
    let mut settings = settings(6, 50);
    settings.quantity = Quantity::Range { min: 1, max: 10 };
    let mut catalog = catalog(&[&pump]);
    catalog.sites[0].items[0].levels = 6;
    settings.min_levels = 7;
    let fault = profile_of(&catalog, None, &settings).unwrap_err();
    assert_eq!(fault, DemandFault::TooFewLevels { deepest: 6 });
    catalog.sites[0].items.clear();
    let fault = profile_of(&catalog, None, &settings).unwrap_err();
    assert_eq!(fault, DemandFault::NoItem);
}

/// Many products that use no common part, each with one hour on the same work center.
fn products(count: usize) -> (ShopBuilder, Vec<PoolNodeKey>) {
    let mut b = ShopBuilder::default();
    b.center("A", &ExtKey("site".into()), 100_000);
    let items = (0..count).map(|at| {
        let item = b.rows.item(&format!("ITEM-{at:03}"));
        b.make(&item, &[("A", 0, 1)], &[]);
        item
    });
    let items = items.collect();
    (b, items)
}

#[test]
fn the_first_fifth_of_the_items_has_its_share_of_the_volume() {
    for (count, percent, expected) in [
        (1, 60, 0),
        (2, 60, 1),
        (2, 40, 0),
        (3, 60, 1),
        (5, 60, 1),
        (7, 80, 1),
        (8, 80, 2),
        (400, 60, 80),
        (400, 20, 0),
    ] {
        let (b, items) = products(count);
        let factory = b.build().factory();
        let items: Vec<_> = items.iter().collect();
        let count = u32::try_from(count).unwrap();
        let mut settings = settings(count, 80);
        settings.items = count;
        let Quantity::Load(load) = &mut settings.quantity else {
            unreachable!("the settings must have a load");
        };
        load.top_items_percent = percent;
        let catalog = catalog(&items);
        let profile = profile_of(&catalog, Some(&factory), &settings);
        let profile = profile.unwrap();
        let sold = &profile.sites()[0].items;
        let top = sold.iter().filter(|item| item.is_top);
        assert_eq!(
            top.clone().count(),
            expected,
            "{count} items, {percent} percent"
        );
        let all: u128 = units(&profile).iter().sum();
        // 80 percent of 100,000 hours.
        assert!(all.abs_diff(80_000 * UNIT) <= 1_000 + u128::from(count));
        if expected == 0 {
            assert!(sold.iter().all(|item| item.units == sold[0].units));
        } else {
            let volume: u128 = top.map(|item| item.units).sum();
            // Each item rounds to a millionth of a unit.
            assert!((volume * 100).abs_diff(all * u128::from(percent)) <= 100 * u128::from(count));
        }
    }
}

#[test]
fn a_top_changes_no_average() {
    let (b, pump) = one_pump(3_600);
    let factory = b.build().factory();
    let catalog = catalog(&[&pump]);
    let mut settings = settings(20, 70);
    settings.sales_days = 90;
    let level = profile_of(&catalog, Some(&factory), &settings).unwrap();
    let Quantity::Load(load) = &mut settings.quantity else {
        unreachable!("the settings must have a load");
    };
    load.peak = Some(Peak {
        percent: 160,
        day: 45,
        length_days: 42,
    });
    load.variation_percent = 50;
    let peak = profile_of(&catalog, Some(&factory), &settings).unwrap();
    assert_eq!(peak.sites(), level.sites());
    assert_ne!(peak.curve(), level.curve());
}

/// Two sites. The second one sells the pump of the first one, and each one has own work.
#[test]
fn all_sites_share_one_total_and_only_the_busiest_center_reaches_the_target() {
    let mut b = ShopBuilder::default();
    let calendar = b.rows.calendar(127);
    let far = b.rows.site(&calendar);
    let pump = b.rows.item("PUMP");
    let far_pump = b.rows.item_at("PUMP", &far);
    let valve = b.rows.item_at("VALVE", &far);
    b.center("HERE", &ExtKey("site".into()), 100);
    b.center("FAR", &far, 100);
    b.make(&pump, &[("HERE", 0, 1)], &[]);
    b.rows.transfer(&far_pump, &pump.site_location_id, 2);
    b.make(&valve, &[("FAR", 0, 1)], &[]);
    let factory = b.build().factory();
    let catalog = catalog(&[&pump, &far_pump, &valve]);
    let mut settings = settings(3, 60);
    settings.items = 5;
    let profile = profile_of(&catalog, Some(&factory), &settings).unwrap();
    // The first site makes the pumps of both sites, so each item has 30 of its 60 hours.
    assert_eq!(profile.sites().len(), 2);
    assert_eq!(units(&profile), [30 * UNIT; 3]);
}

/// The orders of the main part in the numbers of the test.
struct Orders {
    count: u32,
    lines: u32,
    days: u32,
    /// Working days of the main part.
    working: Vec<u32>,
}

/// A random factory in the numbers of the test, to calculate its load a second time.
struct Plant {
    goods: Vec<Good>,
    week_hours: Vec<u64>,
}

struct Good {
    yield_pct: u32,
    period: u32,
    largest: Option<u32>,
    smallest: Option<u32>,
    steps: Vec<(usize, u32, u32)>,
    parts: Vec<(usize, u32)>,
}

fn below(random: &mut Generator, limit: u32) -> u32 {
    u32::try_from(random.next_u64() % u64::from(limit)).unwrap()
}

fn plant(random: &mut Generator) -> Plant {
    let count = 5 + below(random, 6);
    let goods = (0..count).map(|at| {
        let made = at < 2 || at + 2 < count && below(random, 3) > 0;
        let later = count - at - 1;
        let steps = if made { 1 + below(random, 2) } else { 0 };
        let parts = if made {
            1 + below(random, later.min(3))
        } else {
            0
        };
        let mut parts: Vec<_> = (0..parts)
            .map(|_| {
                let part = at + 1 + below(random, later);
                (part as usize, 1 + below(random, 3))
            })
            .collect();
        parts.sort_unstable();
        parts.dedup_by_key(|part| part.0);
        Good {
            yield_pct: if made {
                [100, 90, 75][below(random, 3) as usize]
            } else {
                100
            },
            period: 1 + below(random, 7),
            largest: [None, Some(10), Some(40)][below(random, 3) as usize],
            smallest: [None, Some(4)][below(random, 2) as usize],
            steps: (0..steps)
                .map(|_| {
                    let center = below(random, 3) as usize;
                    (center, below(random, 4) * 3_600, 2 + below(random, 40))
                })
                .collect(),
            parts,
        }
    });
    Plant {
        goods: goods.collect(),
        week_hours: (0..3).map(|_| u64::from(15 + below(random, 100))).collect(),
    }
}

impl Plant {
    fn shop(&self) -> (ShopBuilder, Vec<PoolNodeKey>) {
        let mut b = ShopBuilder::default();
        let site = ExtKey("site".into());
        for (at, hours) in self.week_hours.iter().enumerate() {
            b.center(["A", "B", "C"][at], &site, *hours);
        }
        let nodes: Vec<_> = (0..self.goods.len())
            .map(|at| b.rows.item(&format!("ITEM-{at:02}")))
            .collect();
        for (good, node) in self.goods.iter().zip(&nodes) {
            if good.steps.is_empty() {
                b.rows.buy(node, 3);
                continue;
            }
            let steps = good.steps.iter();
            let steps: Vec<_> = steps
                .map(|(center, setup, rate)| (["A", "B", "C"][*center], *setup, *rate))
                .collect();
            let parts = good.parts.iter();
            let parts: Vec<_> = parts.map(|(part, units)| (&nodes[*part], *units)).collect();
            b.make(node, &steps, &parts);
        }
        (b, nodes)
    }

    /// The highest load in percent, from the definition and without the code of the module.
    ///
    /// Each order has one or both of the two sold items.
    fn load(&self, sold: &[(usize, Decimal)], orders: &Orders) -> Decimal {
        let days = Decimal::from(orders.days);
        let mut need = vec![Decimal::ZERO; self.goods.len()];
        let mut sellers = vec![0_u32; self.goods.len()];
        for (item, units) in sold {
            need[*item] += units;
            // Follow every path from the sold item, and count it once for each part.
            let mut open = vec![*item];
            let mut seen = vec![false; self.goods.len()];
            while let Some(at) = open.pop() {
                if !std::mem::replace(&mut seen[at], true) {
                    sellers[at] += 1;
                    open.extend(self.goods[at].parts.iter().map(|part| part.0));
                }
            }
        }
        let mut hours = vec![Decimal::ZERO; self.week_hours.len()];
        for (at, good) in self.goods.iter().enumerate() {
            let started = need[at] * Decimal::ONE_HUNDRED / Decimal::from(good.yield_pct);
            for (part, units) in &good.parts {
                need[*part] += started * Decimal::from(*units);
            }
            if started.is_zero() {
                continue;
            }
            let periods = orders.working.iter().map(|day| day / good.period);
            let periods = Decimal::from(periods.collect::<BTreeSet<_>>().len());
            // Both items of an order have one date.
            let with_item = match (orders.lines, sellers[at]) {
                (1, 1) => Decimal::from(orders.count) / Decimal::TWO,
                _ => orders.count.into(),
            };
            let mut empty = Decimal::ONE - with_item.fract() / periods;
            for _ in 0..u32::try_from(with_item.floor()).unwrap() {
                empty *= Decimal::ONE - Decimal::ONE / periods;
            }
            let mut lots = periods * (Decimal::ONE - empty);
            if let Some(largest) = good.largest {
                lots = lots.max(started / Decimal::from(largest));
            }
            if let Some(smallest) = good.smallest {
                lots = lots.min(started / Decimal::from(smallest));
            }
            lots = lots.max(Decimal::ONE);
            for (center, setup, rate) in &good.steps {
                hours[*center] += started / Decimal::from(*rate);
                hours[*center] += lots * Decimal::from(*setup) / Decimal::from(3_600);
            }
        }
        let loads = hours
            .iter()
            .zip(&self.week_hours)
            .map(|(hours, week)| hours * Decimal::from(700) / (Decimal::from(*week) * days));
        loads.max().unwrap()
    }
}

#[test]
fn a_thousandth_of_a_unit_more_passes_the_target_in_150_random_plants() {
    let mut random = Generator::new(46);
    let (mut sized, mut refused) = (0, 0);
    while sized < 150 {
        let plant = plant(&mut random);
        let (b, nodes) = plant.shop();
        let mut shop = b.build();
        for (good, node) in plant.goods.iter().zip(&nodes) {
            shop.policy(node).combine_days = good.period;
            let source = shop.source(node);
            source.operation_yields =
                vec![Decimal::ONE_HUNDRED; good.steps.len().saturating_sub(1)];
            source.operation_yields.push(good.yield_pct.into());
            source.max_order_qty = good.largest.map(Decimal::from);
            source.min_order_qty = good.smallest.unwrap_or(0).into();
        }
        let factory = shop.factory();
        let target = [60, 80, 95][below(&mut random, 3) as usize];
        let days = 20 + below(&mut random, 100);
        let settings = OrderSettings {
            sales_days: days,
            lines_per_order: 1 + below(&mut random, 2),
            ..order_settings(2 + below(&mut random, 80), 2, load_settings(target))
        };
        let mut catalog = catalog(&[&nodes[0], &nodes[1]]);
        let open_days = 3 + below(&mut random, 5);
        let offset = |date: &NaiveDate| (*date - day(0)).num_days();
        let working = &mut catalog.sites[0].working_days;
        working.retain(|date| offset(date).rem_euclid(7) < open_days.into());
        let main = working.iter().map(offset);
        let main = main.filter(|day| (0..i64::from(days)).contains(day));
        let orders = Orders {
            count: settings.orders,
            lines: settings.lines_per_order,
            days,
            working: main.map(|day| u32::try_from(day).unwrap()).collect(),
        };
        let lines = Decimal::from(settings.orders * settings.lines_per_order) / Decimal::TWO;
        let load =
            |units: &dyn Fn(usize) -> Decimal| plant.load(&[(0, units(0)), (1, units(1))], &orders);
        // Two divisions of the same numbers can differ in the last digit.
        let limit = Decimal::from(target) + dec("0.000000000001");
        let profile = profile_of(&catalog, Some(&factory), &settings);
        match profile {
            Ok(profile) => {
                let sold = &profile.sites()[0].items;
                let units = |item: usize| {
                    let row = sold.iter().find(|row| row.item == item).unwrap();
                    Decimal::from(row.units) / Decimal::from(UNIT)
                };
                assert!(load(&units) <= limit, "{}", load(&units));
                let more = load(&|item| units(item) + dec("0.001"));
                assert!(more > Decimal::from(target), "{more}");
                sized += 1;
            }
            Err(DemandFault::LoadTooLow { .. }) => {
                assert!(load(&|_| lines) > Decimal::from(target));
                refused += 1;
            }
            Err(fault) => unreachable!("{fault:?}"),
        }
    }
    assert!(refused > 5, "{refused} plants were too small");
}
