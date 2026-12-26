//! The dates, the numbers and the quantities of the generated orders.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::ExtKey;
use mrp_core::fixture::day;
use rust_decimal::Decimal;
use wamn_sim::generate::catalog::Catalog;
use wamn_sim::generate::factory::Factory;
use wamn_sim::generate::load::{LoadLine, of_lines};
use wamn_sim::generate::orders::{SalesDates, SalesLine, Shape, choose, generate};
use wamn_sim::generate::profile::DemandProfile;
use wamn_sim::generate::{DemandFault, LoadSettings, MAX_LINES, OrderSettings, Peak, Quantity};

use crate::shop::{ShopBuilder, catalog, days, digest, load_settings, order_settings, sale_item};

/// A factory with 20 products on two work centers, and its catalog.
fn factory() -> (Factory, Catalog) {
    let mut b = ShopBuilder::default();
    let site = ExtKey("site".into());
    b.center("A", &site, 2_000);
    b.center("B", &site, 2_000);
    let part = b.rows.item("PART");
    b.make(&part, &[("B", 600, 60)], &[]);
    let items = (0..20).map(|at| {
        let item = b.rows.item(&format!("ITEM-{at:02}"));
        b.make(&item, &[("A", 1_800, 4)], &[(&part, 2)]);
        item
    });
    let items: Vec<_> = items.collect();
    let sold: Vec<_> = items.iter().collect();
    (b.build().factory(), catalog(&sold))
}

const RANGE: Quantity = Quantity::Range { min: 1, max: 10 };

fn seasonal() -> LoadSettings {
    LoadSettings {
        peak: Some(Peak {
            percent: 160,
            day: 45,
            length_days: 42,
        }),
        variation_percent: 20,
        top_items_percent: 60,
        ..load_settings(70)
    }
}

/// Dates of a run with a warm-up of 120 days, 90 counted days and sales from the first day.
fn dates(last: i32) -> SalesDates {
    SalesDates::new(day(0), 0, day(120), 90, day(last)).unwrap()
}

fn draw(catalog: &Catalog, settings: &OrderSettings, dates: &SalesDates) -> Vec<SalesLine> {
    let (factory, _) = factory();
    let profile =
        DemandProfile::from_settings(catalog, Some(&factory), settings, dates, 210).unwrap();
    generate(catalog, &profile, settings, dates).unwrap()
}

fn in_main(line: &SalesLine) -> bool {
    (day(120)..day(210)).contains(&line.date)
}

#[test]
fn the_main_part_has_the_same_orders_as_the_demo_endpoint() {
    let (_, catalog) = factory();
    let mut settings = order_settings(60, 7, load_settings(80));
    (settings.quantity, settings.lines_per_order, settings.seed) = (RANGE, 3, 9);
    let found = draw(&catalog, &settings, &dates(400));
    // The endpoint makes these two calls with the same numbers.
    let choice = choose(&catalog.sites[0].items, 1, 7, 9).unwrap();
    let items = choice.items().to_vec();
    let shape = Shape {
        spans: vec![90; 7],
        range: 90,
        customers: 3,
        orders: 60,
        lines: 3,
        quantity: (1, 10),
    };
    let expected = choice.draw(shape).flat_map(|order| {
        let items = items.clone();
        (1..).zip(order.lines).map(move |(line, row)| SalesLine {
            site: 0,
            order: format!("SIM-site-{}", order.number),
            line,
            customer: order.customer,
            item: items[row.item],
            date: day(120 + i32::try_from(row.day).unwrap()),
            quantity: row.quantity,
            base_quantity: row.quantity.into(),
        })
    });
    let main: Vec<_> = found.into_iter().filter(in_main).collect();
    assert_eq!(main, expected.collect::<Vec<_>>());
}

#[test]
fn the_main_part_has_the_orders_of_the_settings_and_the_others_go_on() {
    let (_, catalog) = factory();
    let settings = order_settings(50, 20, seasonal());
    let found = draw(&catalog, &settings, &dates(400));
    assert_eq!(found.iter().filter(|line| in_main(line)).count(), 50);
    let first = found.iter().map(|line| line.date).min().unwrap();
    let last = found.iter().map(|line| line.date).max().unwrap();
    assert!(first >= day(0) && first < day(20) && last <= day(400) && last > day(380));
    // The rate stays the same before and after the main part.
    let before = found.iter().filter(|line| line.date < day(120)).count();
    assert!((50..85).contains(&before), "{before}");
    let numbers: BTreeSet<_> = found.iter().map(|line| (&line.order, line.line)).collect();
    assert_eq!(numbers.len(), found.len());
    for line in &found {
        let number = line.order.strip_prefix("SIM-site-").unwrap();
        let early = number.strip_prefix('E');
        let number: u32 = early.unwrap_or(number).parse().unwrap();
        // The first earlier part ends on the day before the main part.
        let part = match early {
            Some(_) => -1 - i64::from((number - 1) / 50),
            None => i64::from((number - 1) / 50),
        };
        let start = (line.date - day(120)).num_days().div_euclid(90);
        assert_eq!(start, part, "{line:?}");
    }
}

#[test]
fn another_end_of_the_run_changes_no_order() {
    let (_, catalog) = factory();
    let settings = order_settings(50, 20, seasonal());
    let long = draw(&catalog, &settings, &dates(700));
    let short = draw(&catalog, &settings, &dates(333));
    let expected = long.iter().filter(|line| line.date <= day(333));
    assert_eq!(
        short.iter().collect::<Vec<_>>(),
        expected.collect::<Vec<_>>()
    );
    // A later first sale leaves out orders and changes none.
    let later = SalesDates::new(day(0), 35, day(120), 90, day(333)).unwrap();
    let later = draw(&catalog, &settings, &later);
    let expected = short.iter().filter(|line| line.date >= day(35));
    assert_eq!(
        later.iter().collect::<Vec<_>>(),
        expected.collect::<Vec<_>>()
    );
}

#[test]
fn no_order_is_later_than_4382_days_after_the_start() {
    let (_, catalog) = factory();
    let mut settings = order_settings(500, 20, load_settings(70));
    settings.sales_days = 4_382;
    let mut catalog = catalog;
    catalog.sites[0].working_days = days(0, 20_000);
    let dates = SalesDates::new(day(0), 0, day(120), 4_382, day(9_000)).unwrap();
    let found = draw(&catalog, &settings, &dates);
    let last = found.iter().map(|line| line.date).max().unwrap();
    assert!(last <= day(4_382) && last > day(4_300));
}

#[test]
fn a_closed_time_is_a_fault_only_in_the_main_part() {
    let (factory, mut catalog) = factory();
    let mut settings = order_settings(20, 20, load_settings(60));
    settings.sales_days = 1;
    // Work on five days, and no work in the second week.
    let working = |day: &NaiveDate| {
        use chrono::Datelike;
        let week = (*day - mrp_core::fixture::day(0)).num_days().div_euclid(7);
        day.weekday().num_days_from_monday() < 5 && week != 1
    };
    catalog.sites[0].working_days.retain(working);
    let draw = |counted: i32| {
        let dates = SalesDates::new(day(0), 0, day(counted), 1, day(40)).unwrap();
        let profile = DemandProfile::from_settings(&catalog, Some(&factory), &settings, &dates, 41);
        generate(&catalog, &profile?, &settings, &dates)
    };
    let found = draw(21).unwrap();
    let dates: BTreeSet<_> = found.iter().map(|line| line.date).collect();
    let expected = days(0, 40).into_iter().filter(working);
    assert_eq!(dates, expected.collect());
    // Saturday of the third week.
    let fault = draw(19).unwrap_err();
    assert!(
        matches!(fault, DemandFault::NoWorkingDay { .. }),
        "{fault:?}"
    );
}

#[test]
fn each_site_has_its_own_seed() {
    let (_, one) = factory();
    let mut two = one.clone();
    let mut second = two.sites[0].clone();
    (second.id, second.number) = (ExtKey("far".into()), "zone".into());
    // The number decides about the position, and a site without an item has none.
    let mut empty = second.clone();
    (empty.number, empty.items) = ("empty".into(), Vec::new());
    two.sites = vec![second, empty, two.sites.remove(0)];
    let mut settings = order_settings(40, 6, load_settings(70));
    settings.quantity = RANGE;
    let alone = draw(&one, &settings, &dates(300));
    let both = draw(&two, &settings, &dates(300));
    let part = |number: &str| {
        let lines = both
            .iter()
            .filter(|line| two.sites[line.site].number == number);
        let lines = lines.cloned();
        lines
            .map(|line| SalesLine { site: 0, ..line })
            .collect::<Vec<_>>()
    };
    assert_eq!(part("site"), alone);
    assert_eq!(part("empty"), []);
    let dates = |lines: &[SalesLine]| lines.iter().map(|line| line.date).collect::<Vec<_>>();
    assert_ne!(dates(&part("zone")), dates(&alone));
    settings.seed = 2;
    let next = draw(&one, &settings, &self::dates(300));
    assert_eq!(dates(&part("zone")), dates(&next));
}

#[test]
fn a_site_with_fewer_items_uses_all_of_them() {
    let (_, mut catalog) = factory();
    catalog.sites[0].items.truncate(3);
    let mut settings = order_settings(10, 50, load_settings(70));
    settings.lines_per_order = 5;
    let found = draw(&catalog, &settings, &dates(300));
    let main = found.iter().filter(|line| in_main(line));
    // Ten orders with three lines each.
    assert_eq!(main.clone().count(), 30);
    assert_eq!(main.map(|line| line.item).collect::<BTreeSet<_>>().len(), 3);
}

#[test]
fn a_line_has_the_normal_quantity_of_its_item_and_the_variation() {
    let (_, catalog) = factory();
    let quantities = |spread: u32| {
        let mut load = load_settings(80);
        load.variation_percent = spread;
        let settings = order_settings(400, 20, load);
        draw(&catalog, &settings, &dates(300))
    };
    let rows = |lines: &[SalesLine]| {
        let mut items = BTreeMap::<_, Vec<_>>::new();
        for line in lines.iter().filter(|line| in_main(line)) {
            items.entry(line.item).or_default().push(line.quantity);
        }
        items
    };
    let level = quantities(0);
    for (item, lines) in rows(&level) {
        let (low, high) = (lines.iter().min().unwrap(), lines.iter().max().unwrap());
        assert!(high - low <= 1, "item {item}: {lines:?}");
    }
    let normal = rows(&level);
    let wide = quantities(100);
    for (item, lines) in rows(&wide) {
        let normal = normal[&item][0];
        let mut range = lines.iter();
        assert!(
            range.all(|units| (1..=2 * normal + 2).contains(units)),
            "{lines:?} of {normal}"
        );
        assert!(
            lines.iter().any(|units| *units > normal * 3 / 2),
            "{item}: {lines:?}"
        );
    }
    // Only the quantities change.
    let facts = |lines: Vec<SalesLine>| {
        let facts = lines.into_iter().map(|line| SalesLine {
            quantity: 0,
            base_quantity: Decimal::ZERO,
            ..line
        });
        facts.collect::<Vec<_>>()
    };
    assert_eq!(facts(level), facts(wide));
}

#[test]
fn all_lines_of_the_top_items_have_their_units_together() {
    let (factory, catalog) = factory();
    let mut settings = order_settings(400, 20, load_settings(80));
    if let Quantity::Load(load) = &mut settings.quantity {
        load.top_items_percent = 60;
    }
    let profile =
        DemandProfile::from_settings(&catalog, Some(&factory), &settings, &dates(300), 210)
            .unwrap();
    let found = generate(&catalog, &profile, &settings, &dates(300)).unwrap();
    for is_top in [true, false] {
        let items = profile.sites()[0].items.iter();
        let items: Vec<_> = items.filter(|item| item.is_top == is_top).collect();
        let expected: u128 = items.iter().map(|item| item.units).sum();
        let lines = found
            .iter()
            .filter(|line| in_main(line) && items.iter().any(|item| line.item == item.item));
        let units = u128::from(lines.map(|line| line.quantity).sum::<u64>()) * 1_000_000;
        assert!(units.abs_diff(expected) <= 500_000, "{units} {expected}");
    }
}

#[test]
fn the_top_of_the_curve_gives_more_load_and_the_same_average() {
    let (factory, catalog) = factory();
    let load = |peak: Option<Peak>| {
        let settings = order_settings(
            900,
            20,
            LoadSettings {
                peak,
                ..load_settings(70)
            },
        );
        let found = draw(&catalog, &settings, &dates(300));
        let lines = found
            .iter()
            .filter(|line| in_main(line))
            .map(|line| LoadLine {
                node: mrp_core::NodeKey {
                    item_id: catalog.sites[line.site].items[line.item].id.clone(),
                    site_location_id: catalog.sites[line.site].id.clone(),
                },
                day: u32::try_from((line.date - day(120)).num_days()).unwrap(),
                quantity: line.base_quantity,
            });
        of_lines(&factory, &lines.collect::<Vec<_>>(), 90)
            .unwrap()
            .remove(0)
    };
    let (level, peak) = (load(None), load(seasonal().peak));
    let near = |found: Option<Decimal>, low: i64, high: i64| {
        let found = found.unwrap();
        assert!(
            found >= low.into() && found <= high.into(),
            "{found} from {low} to {high}"
        );
    };
    near(level.load_pct, 68, 73);
    near(peak.load_pct, 68, 73);
    near(level.top_2_weeks_pct, 70, 88);
    // The curve alone gives 86 percent over six weeks and 108 over two weeks.
    near(peak.top_6_weeks_pct, 80, 93);
    near(peak.top_2_weeks_pct, 98, 118);
}

#[test]
fn too_many_lines_and_no_customer_are_faults() {
    let (factory, mut catalog) = factory();
    let mut settings = order_settings(25_001, 20, load_settings(80));
    settings.quantity = RANGE;
    let fault = |catalog: &Catalog, settings: &OrderSettings| {
        let dates = &dates(209);
        let profile = DemandProfile::from_settings(catalog, Some(&factory), settings, dates, 210);
        generate(catalog, &profile.unwrap(), settings, dates).unwrap_err()
    };
    // Two earlier parts, the main part and one later part that begins on day 210.
    settings.orders = 33_334;
    let lines = 100_002;
    assert!(lines > MAX_LINES);
    let expected = DemandFault::TooManyLines { lines, sites: 1 };
    assert_eq!(fault(&catalog, &settings), expected);
    catalog.customers.clear();
    assert_eq!(fault(&catalog, &settings), DemandFault::NoCustomer);
}

#[test]
fn a_sales_unit_of_several_pieces_gives_whole_base_quantities() {
    let (factory, mut catalog) = factory();
    for item in &mut catalog.sites[0].items {
        item.rate = Some(12.into());
    }
    let settings = order_settings(100, 20, load_settings(80));
    let profile =
        DemandProfile::from_settings(&catalog, Some(&factory), &settings, &dates(300), 210)
            .unwrap();
    let found = generate(&catalog, &profile, &settings, &dates(300)).unwrap();
    for line in &found {
        assert_eq!(line.base_quantity, Decimal::from(line.quantity * 12));
    }
}

// A change of the numbers means that a copy of a stored run gets other orders. An update of
// rand can do it. Raise the version of the engine then.
#[test]
fn the_orders_of_a_fixed_catalog_keep_their_digest() {
    let (_, mut catalog) = factory();
    for (at, number) in ["SPARE-1", "SPARE-2"].into_iter().enumerate() {
        let mut item = sale_item(number);
        (item.is_part, item.levels) = (true, at as u64 + 1);
        item.id = ExtKey("PART".into());
        catalog.sites[0].items.push(item);
    }
    let digest = |quantity: Quantity| {
        let mut settings = order_settings(50, 21, load_settings(70));
        settings.quantity = quantity;
        let found = draw(&catalog, &settings, &dates(400));
        digest(found.iter().map(|line| format!("{line:?}")))
    };
    let steady = LoadSettings {
        peak: None,
        load_percent: 80,
        ..seasonal()
    };
    let found = [RANGE, Quantity::Load(steady), Quantity::Load(seasonal())].map(digest);
    let expected = [
        9_139_727_076_539_902_007,
        13_365_279_084_628_498_969,
        4_476_885_191_963_268_029,
    ];
    assert_eq!(found, expected);
}
