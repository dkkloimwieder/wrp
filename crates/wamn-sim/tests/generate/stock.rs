//! The opening stock from the average need.

use std::collections::BTreeMap;

use mrp_core::fixture::day;
use mrp_core::{ExtKey, LotSizingRule, PlanningMethod, PoolNodeKey};
use rust_decimal::Decimal;
use sim_core::random::{EventType, Trial, draw};
use wamn_sim::generate::load::{LoadLine, of_lines};
use wamn_sim::generate::orders::{self, SalesDates};
use wamn_sim::generate::profile::{DemandProfile, GivenSale};
use wamn_sim::generate::stock::{Stock, generate};
use wamn_sim::generate::{DemandFault, StockSettings};

use crate::shop::{
    Shop, ShopBuilder, at, catalog, dec, digest, load_settings, order_settings, stock_settings,
};

fn sale(node: &PoolNodeKey, offset: i32, units: &str) -> GivenSale {
    GivenSale {
        node: at(node),
        is_common: true,
        date: day(offset),
        quantity: dec(units),
    }
}

fn stock(shop: &Shop, sales: &[GivenSale], settings: &StockSettings) -> Stock {
    let profile = DemandProfile::from_sales(sales).unwrap();
    generate(&shop.factory(), &shop.snapshot, &profile, settings).unwrap()
}

/// Units by the item and the site.
fn units(stock: &Stock) -> BTreeMap<String, Decimal> {
    let rows = stock.rows.iter().map(|row| {
        let name = format!("{} {}", row.node.item_id.0, row.node.site_location_id.0);
        (name, row.units)
    });
    rows.collect()
}

fn expected(rows: &[(&str, &str)]) -> BTreeMap<String, Decimal> {
    let rows = rows
        .iter()
        .map(|(name, units)| ((*name).to_owned(), dec(units)));
    rows.collect()
}

struct Chain {
    shop: Shop,
    pump: PoolNodeKey,
    motor: PoolNodeKey,
    wire: PoolNodeKey,
    bolt: PoolNodeKey,
    far: ExtKey,
}

/// Two pumps start for one good one. A pump has a motor and two kits of four bolts, and a
/// kit is a phantom. A motor has three wires with an allowance of ten percent, and the other
/// site sends the wire.
fn chain() -> Chain {
    let mut b = ShopBuilder::default();
    let calendar = b.rows.calendar(127);
    let far = b.rows.site(&calendar);
    let [pump, motor, kit, bolt, wire] =
        ["PUMP", "MOTOR", "KIT", "BOLT", "WIRE"].map(|name| b.rows.item(name));
    let far_wire = b.rows.item_at("WIRE", &far);
    b.center("A", &pump.site_location_id, 70);
    b.make(&pump, &[("A", 0, 10)], &[(&motor, 1), (&kit, 2)]);
    b.make(&motor, &[("A", 0, 10)], &[(&wire, 3)]);
    b.make(&kit, &[], &[(&bolt, 4)]);
    b.rows.buy(&bolt, 3);
    b.rows.transfer(&wire, &far, 2);
    b.rows.buy(&far_wire, 5);
    let mut shop = b.build();
    shop.policy(&kit).phantom = true;
    shop.source(&pump).operation_yields = vec![50.into()];
    for bom in &mut shop.snapshot.boms {
        for line in &mut bom.components {
            if line.component_item_id == wire.item_id {
                line.component_yield_pct = dec("90.909091");
            }
        }
    }
    Chain {
        shop,
        pump,
        motor,
        wire,
        bolt,
        far,
    }
}

impl Chain {
    /// 100 pumps in ten days, so 10 good pumps on each day.
    fn sales(&self) -> Vec<GivenSale> {
        vec![sale(&self.pump, 5, "20"), sale(&self.pump, 14, "80")]
    }
}

#[test]
fn the_need_and_the_stock_of_a_chain_are_those_by_hand() {
    let chain = chain();
    let found = stock(&chain.shop, &chain.sales(), &stock_settings(2));
    let far = &chain.far.0;
    // Each day needs 10 pumps, 20 motors, 160 bolts and 66 wires at both sites. The lead
    // times are 1, 1, 3, 2 and 5 days, and two more days follow.
    let rows = [
        ("PUMP site", "30"),
        ("MOTOR site", "60"),
        ("BOLT site", "800"),
        ("WIRE site", "264"),
        (&format!("WIRE {far}"), "462"),
    ];
    assert_eq!(units(&found), expected(&rows));
    assert!(found.rows.iter().all(|row| row.cover_days.is_some()));
    let bolt = found
        .rows
        .iter()
        .find(|row| row.node == at(&chain.bolt))
        .unwrap();
    assert_eq!(bolt.cover_days, Some(5));
    assert_eq!(found.longest_lead_days, 5);
    let counts = (
        found.items_without_stock,
        found.not_planned,
        found.other_pool,
    );
    assert_eq!(counts, (0, 0, 0));

    // Without the lead times it is simply two days of demand.
    let days = StockSettings {
        cover_lead_time: false,
        ..stock_settings(2)
    };
    let rows = [
        ("PUMP site", "20"),
        ("MOTOR site", "40"),
        ("BOLT site", "320"),
        ("WIRE site", "132"),
        (&format!("WIRE {far}"), "132"),
    ];
    let found = stock(&chain.shop, &chain.sales(), &days);
    assert_eq!(units(&found), expected(&rows));
    assert_eq!(found.longest_lead_days, 5);
}

#[test]
fn a_part_of_a_lead_time_in_the_calendar_counts() {
    let mut chain = chain();
    let week = chain.shop.snapshot.sites[0].calendar_id.clone();
    for calendar in &mut chain.shop.snapshot.calendars {
        if calendar.id == week {
            calendar.workday_mask = 0b1_1111;
        }
    }
    chain.shop.policy(&chain.bolt).gr_processing_days = 1;
    // Four working days from a Tuesday end on the next Monday.
    let found = stock(&chain.shop, &chain.sales(), &stock_settings(0));
    assert_eq!(units(&found)["BOLT site"], dec("960"));
    // The estimate of a make source depends on the policy, so it changes nothing.
    let source = chain.shop.source(&chain.motor);
    source.lead_time_fixed_days = Some(30.into());
    source.lead_time_per_unit_days = Some(1.into());
    assert_eq!(
        stock(&chain.shop, &chain.sales(), &stock_settings(0)),
        found
    );
}

#[test]
fn items_that_mrp_does_not_plan_have_no_stock() {
    let mut chain = chain();
    chain.shop.policy(&chain.motor).planning_method = PlanningMethod::None;
    chain.shop.policy(&chain.bolt).requires_engineering_def = true;
    let found = stock(&chain.shop, &chain.sales(), &stock_settings(2));
    let names: Vec<_> = units(&found).into_keys().collect();
    let far = format!("WIRE {}", chain.far.0);
    assert_eq!(names, ["PUMP site", "WIRE site", far.as_str()]);
    assert_eq!((found.not_planned, found.items_without_stock), (2, 0));
}

#[test]
fn the_safety_stock_comes_on_top_and_needs_no_sale() {
    let mut chain = chain();
    chain.shop.policy(&chain.bolt).safety_stock_qty = 7.into();
    let found = stock(&chain.shop, &chain.sales(), &stock_settings(2));
    assert_eq!(units(&found)["BOLT site"], dec("807"));
    let found = stock(&chain.shop, &[], &stock_settings(2));
    assert_eq!(units(&found), expected(&[("BOLT site", "7")]));
    assert_eq!(found.rows[0].cover_days, None);
    assert_eq!(found.longest_lead_days, 0);
}

#[test]
fn a_single_large_sale_gives_no_stock_for_many_weeks() {
    let chain = chain();
    let found = stock(
        &chain.shop,
        &[sale(&chain.pump, 40, "100")],
        &stock_settings(20),
    );
    assert_eq!(units(&found)["PUMP site"], dec("100"));
    assert_eq!(units(&found)["MOTOR site"], dec("200"));
}

#[test]
fn a_project_has_no_stock_but_its_common_parts_have() {
    let mut chain = chain();
    chain.shop.policy(&chain.motor).pool_isolated = true;
    let mut sales = chain.sales();
    for sale in &mut sales {
        sale.is_common = false;
    }
    let found = stock(&chain.shop, &sales, &stock_settings(2));
    let names: Vec<_> = units(&found).into_keys().collect();
    let far = format!("WIRE {}", chain.far.0);
    assert_eq!(names, ["BOLT site", "WIRE site", far.as_str()]);
    // The pump and its motor keep the pool of the project.
    assert_eq!((found.other_pool, found.items_without_stock), (2, 0));
}

/// Items without parts, each with a sale of these units on one day.
fn bought(count: usize, quantity: &str, whole: bool) -> (Shop, Vec<GivenSale>) {
    let mut b = ShopBuilder::default();
    let sales = (0..count).map(|at| {
        let item = b.rows.item(&format!("ITEM-{at:04}"));
        b.rows.buy(&item, 1);
        if whole {
            b.rows.whole(&item);
        }
        sale(&item, 0, quantity)
    });
    let sales = sales.collect();
    (b.build(), sales)
}

#[test]
fn the_rest_of_a_whole_item_is_the_chance_of_one_more_unit() {
    let (shop, sales) = bought(1_000, "3.42", true);
    let factory = shop.factory();
    let profile = DemandProfile::from_sales(&sales).unwrap();
    let mut more = 0;
    for seed in 0..100 {
        let settings = StockSettings {
            seed,
            ..stock_settings(5)
        };
        let found = generate(&factory, &shop.snapshot, &profile, &settings).unwrap();
        assert_eq!(found.rows.len(), 1_000);
        for row in &found.rows {
            assert!([3, 4].map(Decimal::from).contains(&row.units));
            more += u32::from(row.units == Decimal::from(4));
        }
    }
    assert!((41_500..42_500).contains(&more), "{more}");

    // Nobody counts kilograms.
    let (shop, sales) = bought(3, "3.42", false);
    let found = stock(&shop, &sales, &stock_settings(5));
    assert!(found.rows.iter().all(|row| row.units == dec("3.42")));
    // An item that everybody sells in whole units has whole units too.
    let (shop, sales) = bought(200, "3", false);
    let settings = StockSettings {
        min_stock_percent: 50,
        max_stock_percent: 50,
        ..stock_settings(5)
    };
    let found = stock(&shop, &sales, &settings);
    assert!(found.rows.iter().all(|row| row.units.is_integer()));
}

#[test]
fn slow_items_without_a_unit_are_counted() {
    let (shop, sales) = bought(1_000, "0.1", true);
    let found = stock(&shop, &sales, &stock_settings(5));
    assert_eq!(found.rows.len() + found.items_without_stock, 1_000);
    assert!(
        (70..130).contains(&found.rows.len()),
        "{}",
        found.rows.len()
    );
}

#[test]
fn shares_and_empty_items_change_only_what_they_name() {
    let (shop, sales) = bought(2_000, "1000", true);
    let with = |low: u32, high: u32, empty: u32| {
        let settings = StockSettings {
            min_stock_percent: low,
            max_stock_percent: high,
            empty_items_percent: empty,
            ..stock_settings(5)
        };
        units(&stock(&shop, &sales, &settings))
    };
    let all = with(100, 100, 0);
    assert!(all.len() == 2_000 && all.values().all(|units| *units == Decimal::ONE_THOUSAND));
    let low = with(30, 60, 0);
    let range = Decimal::from(300)..=Decimal::from(600);
    assert!(low.values().all(|units| range.contains(units)));
    // Each whole percent is equally likely, so the average is 45.
    let sum: Decimal = low.values().sum();
    assert!((sum / Decimal::from(20_000) - dec("45")).abs() < Decimal::ONE);
    let some = with(30, 60, 10);
    assert!((1_750..1_850).contains(&some.len()), "{}", some.len());
    assert!(some.iter().all(|(item, units)| low[item] == *units));
    let fewer = with(30, 60, 40);
    assert!(fewer.keys().all(|item| some.contains_key(item)));
    assert_eq!(with(30, 60, 100).len(), 0);
    assert_eq!(with(200, 200, 0)["ITEM-0000 site"], Decimal::from(2_000));
}

#[test]
fn the_days_are_between_the_two_limits() {
    let (shop, mut sales) = bought(2_000, "1", true);
    // Sales over 100 days, so nothing limits the days of an item.
    let last = sales.iter().map(|sale| GivenSale {
        date: day(99),
        quantity: 99.into(),
        ..sale.clone()
    });
    let last: Vec<_> = last.collect();
    sales.extend(last);
    let settings = StockSettings {
        min_cover_days: 2,
        max_cover_days: 10,
        ..stock_settings(0)
    };
    let found = stock(&shop, &sales, &settings);
    let mut counts = BTreeMap::<_, u32>::new();
    for row in &found.rows {
        *counts.entry(row.cover_days.unwrap()).or_default() += 1;
    }
    // One day of lead time.
    let days: Vec<_> = counts.keys().copied().collect();
    assert_eq!(days, (3..=11).collect::<Vec<_>>());
    assert!(
        counts.values().all(|count| (160..290).contains(count)),
        "{counts:?}"
    );
}

#[test]
fn a_stock_above_the_numbers_of_the_database_names_the_item() {
    let (shop, _) = bought(1, "1", true);
    let item = shop.snapshot.policies[0].item_id.clone();
    let node = PoolNodeKey {
        item_id: item,
        site_location_id: ExtKey("site".into()),
        demand_pool_id: ExtKey("common".into()),
    };
    let profile = DemandProfile::from_sales(&[sale(&node, 0, "1000000000000")]).unwrap();
    let fault = generate(
        &shop.factory(),
        &shop.snapshot,
        &profile,
        &stock_settings(1),
    );
    let item = "ITEM-0000".into();
    assert_eq!(fault.unwrap_err(), DemandFault::LargeQuantity { item });
}

/// The orders and the stock of a chain from one load.
fn both(shop: &Shop, sold: &[&PoolNodeKey], seeds: (u64, u64)) -> (Vec<String>, Stock) {
    let factory = shop.factory();
    let catalog = catalog(sold);
    let mut load = load_settings(80);
    (load.variation_percent, load.top_items_percent) = (20, 60);
    let mut settings = order_settings(100, 5, load);
    settings.seed = seeds.0;
    let dates = SalesDates::new(day(0), 0, day(120), 90, day(400)).unwrap();
    let profile = DemandProfile::from_settings(&catalog, Some(&factory), &settings, &dates, 210);
    let profile = profile.unwrap();
    let orders = orders::generate(&catalog, &profile, &settings, &dates).unwrap();
    let stock_settings = StockSettings {
        min_cover_days: 2,
        max_cover_days: 10,
        min_stock_percent: 30,
        max_stock_percent: 60,
        empty_items_percent: 10,
        seed: seeds.1,
        cover_lead_time: true,
    };
    let stock = generate(&factory, &shop.snapshot, &profile, &stock_settings).unwrap();
    (
        orders.iter().map(|line| format!("{line:?}")).collect(),
        stock,
    )
}

#[test]
fn another_order_of_the_rows_gives_the_same_orders_and_stock() {
    let Chain {
        mut shop,
        pump,
        motor,
        wire,
        ..
    } = chain();
    // The wire at the site is a part that it can sell too.
    let first = both(&shop, &[&pump, &motor, &wire], (1, 1));
    shop.reverse();
    let second = both(&shop, &[&wire, &pump, &motor], (1, 1));
    assert_eq!(first, second);
    // A new item without a need changes no other stock.
    let mut rows = shop.snapshot.policies[0].clone();
    rows.item_id = ExtKey("AAA".into());
    let mut source = shop
        .snapshot
        .sources
        .iter()
        .find(|row| row.vendor_id.is_some());
    let mut source = source.take().unwrap().clone();
    (source.id, source.item_id) = (ExtKey("new source".into()), rows.item_id.clone());
    source.site_location_id = rows.site_location_id.clone();
    rows.safety_stock_qty = 5.into();
    rows.lot_sizing_rule = LotSizingRule::L4l;
    shop.snapshot.policies.insert(0, rows);
    shop.snapshot.sources.push(source);
    let mut third = both(&shop, &[&pump, &motor, &wire], (1, 1));
    third.1.rows.retain(|row| row.node.item_id.0 != "AAA");
    assert_eq!(first, third);
}

#[test]
fn no_generator_changes_the_numbers_of_another_one() {
    let chain = chain();
    let sold = [&chain.pump, &chain.motor];
    let (orders, stock) = both(&chain.shop, &sold, (1, 1));
    let (same_orders, other_stock) = both(&chain.shop, &sold, (1, 2));
    assert_eq!(orders, same_orders);
    assert_ne!(stock, other_stock);
    // The same profile gives the same need, but the seed of the orders chooses the top item.
    let (other_orders, _) = both(&chain.shop, &sold, (2, 1));
    assert_ne!(orders, other_orders);

    // A later generator draws with its own name and reads the same profile.
    let trial = Trial { seed: 1, number: 0 };
    let texts = ["forecasts", "PUMP", "site"];
    let _ = draw(trial, EventType::Generated, &texts, 0, 0).next_u64();
    assert_eq!(
        both(&chain.shop, &sold, (1, 1)),
        (orders.clone(), stock.clone())
    );

    // These digests must stay, or a copy of a stored run gets other orders or another stock.
    let rows = stock.rows.iter().map(|row| format!("{row:?}"));
    assert_eq!(
        (digest(orders), digest(rows)),
        (17_647_314_364_301_416_054, 4_743_684_126_929_976_572)
    );
}

/// A pump of a motor of an axle of a bar. The third argument changes the motor.
fn four_levels(
    ids: [&str; 4],
    change: impl FnOnce(&mut Shop, &PoolNodeKey),
) -> (Shop, PoolNodeKey) {
    let mut b = ShopBuilder::default();
    let [pump, motor, axle, bar] = ids.map(|name| b.rows.item(name));
    let steel = b.rows.item("STEEL");
    b.center("A", &pump.site_location_id, 70);
    b.center("C", &pump.site_location_id, 70);
    b.make(&pump, &[("A", 0, 10)], &[(&motor, 1)]);
    b.make(&motor, &[("A", 0, 10)], &[(&axle, 1)]);
    b.make(&axle, &[("A", 0, 10)], &[(&bar, 1)]);
    b.make(&bar, &[("C", 0, 10)], &[(&steel, 1)]);
    b.rows.buy(&steel, 5);
    let mut shop = b.build();
    change(&mut shop, &motor);
    (shop, pump)
}

// The graph of MRP has no edge below such an item, so its order depends on the keys.
#[test]
fn the_need_below_an_item_that_mrp_does_not_plan_does_not_depend_on_the_keys() {
    let not_planned = |shop: &mut Shop, motor: &PoolNodeKey| {
        shop.policy(motor).planning_method = PlanningMethod::None;
    };
    let on_hold = |shop: &mut Shop, motor: &PoolNodeKey| {
        let policy = shop.policy(motor);
        (policy.phantom, policy.requires_engineering_def) = (true, true);
    };
    let changes: [fn(&mut Shop, &PoolNodeKey); 2] = [not_planned, on_hold];
    for change in changes {
        for ids in [["P", "Q", "R", "S"], ["S", "R", "Q", "P"]] {
            let (shop, pump) = four_levels(ids, change);
            let sales = [sale(&pump, 0, "50"), sale(&pump, 9, "50")];
            let found = units(&stock(&shop, &sales, &stock_settings(2)));
            let [pump_id, motor, axle, bar] = ids.map(|id| format!("{id} site"));
            let rows = [&pump_id, &axle, &bar].map(|name| found[name]);
            assert_eq!(rows, [30, 30, 30].map(Decimal::from), "{ids:?}");
            assert_eq!(found["STEEL site"], dec("70"));
            assert!(!found.contains_key(&motor));
            let line = LoadLine {
                node: at(&pump),
                day: 0,
                quantity: 100.into(),
            };
            let load = of_lines(&shop.factory(), &[line], 10).unwrap();
            let bar = load.iter().find(|row| row.work_center == "C").unwrap();
            assert_eq!(bar.run_hours, Decimal::TEN, "{ids:?}");
        }
    }
}

#[test]
fn a_sold_item_without_a_source_counts_as_not_planned() {
    let mut b = ShopBuilder::default();
    let item = b.rows.item("ITEM");
    let mut shop = b.build();
    shop.policy(&item).planning_method = PlanningMethod::None;
    let found = stock(&shop, &[sale(&item, 0, "10")], &stock_settings(2));
    assert_eq!((found.rows.len(), found.not_planned), (0, 1));
    // Without a sale, nobody misses its stock.
    let found = stock(&shop, &[], &stock_settings(2));
    assert_eq!(found.not_planned, 0);
}
