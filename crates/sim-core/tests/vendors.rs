//! Vendors: prices, reliability, outages, the choice between them and their results.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::{Options, Plant, PlantBuilder, units};
use mrp_core::{ExtKey, OrderType, PlanningSnapshot, PoolNodeKey, SourceType, SupplyType};
use rust_decimal::Decimal;
use sim_core::charts::VendorRow;
use sim_core::engine::RandomEvents;
use sim_core::events::{
    OrderKey, Range as DayRange, VendorDelay, VendorOutages, vendor_days_late, vendor_outage,
};
use sim_core::fixture::{date, purchase, sale, settings};
use sim_core::input::{PlanningInputs, SalesDetails, StartData, changed_inputs};
use sim_core::random::{Distribution, Trial};
use sim_core::result::{SimulationResult, validate};
use sim_core::runner::{NoRunWatch, run};
use sim_core::settings::{
    Condition, Events, LateVariant, OutageVariant, Policy, Range, STORED_DATA, VendorChoice,
};
use sim_core::vendors::{Reliability, VendorData, choose};
use sim_core::world::{OpenPurchase, Opening};

fn key(text: &str) -> ExtKey {
    ExtKey(text.into())
}

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn fixed(days: &str) -> Range {
    Range {
        low: decimal(days),
        high: decimal(days),
        distribution: Distribution::Normal,
    }
}

fn late(on_time_pct: i64, [low, likely, high]: [i64; 3]) -> Reliability {
    Reliability {
        on_time_pct: units(on_time_pct),
        days_late_low: units(low),
        days_late_likely: units(likely),
        days_late_high: units(high),
    }
}

fn trial(seed: u64) -> Trial {
    Trial { seed, number: 1 }
}

#[test]
fn a_vendor_changes_only_the_chance_and_the_days_of_a_delay() {
    let draw = |number, delay: &VendorDelay| {
        let key = OrderKey {
            item: "P",
            site: "S",
            number,
        };
        vendor_days_late(trial(5), key, *delay)
    };
    let new = |reliability: Reliability| VendorDelay::new(&reliability).unwrap();
    let (good, bad) = (new(late(90, [1, 3, 10])), new(late(70, [3, 7, 25])));
    let (mut late_good, mut late_bad) = (0, 0);
    let mut sum = 0;
    for number in 1..=4_000 {
        let (a, b) = (draw(number, &good), draw(number, &bad));
        // The same luck: an order that is late with the good vendor is later with the bad one.
        assert!(a == 0 || (a <= 10 && b > a), "{number}: {a} and {b}");
        assert!(b == 0 || (3..=25).contains(&b), "{number}: {b}");
        late_good += u32::from(a > 0);
        late_bad += u32::from(b > 0);
        sum += b;
    }
    assert!((340..=460).contains(&late_good), "{late_good}");
    assert!((1_110..=1_290).contains(&late_bad), "{late_bad}");
    // The mean of a triangle is the mean of its three values.
    let mean = f64::from(sum) / f64::from(late_bad);
    assert!((11.0..=12.4).contains(&mean), "{mean}");
    assert_eq!(draw(1, &new(late(100, [5, 5, 5]))), 0);
    // A late order is at least one day late.
    assert_eq!(draw(1, &new(late(0, [0, 0, 0]))), 1);
    let turned = VendorDelay::new(&late(90, [4, 3, 10]));
    assert!(turned.unwrap_err().is_out_of_order());
}

#[test]
fn an_outage_depends_only_on_the_trial_and_the_vendor() {
    let outages = |mean: &str, low, high| VendorOutages {
        mean_days: decimal(mean).try_into().unwrap(),
        days: DayRange::new(units(low), units(high), Distribution::Even).unwrap(),
    };
    let normal = outages("30", 3, 21);
    let mut sum = 0;
    for number in 1..=2_000 {
        let outage = vendor_outage(trial(5), "V1", number, normal);
        assert!((3..=21).contains(&outage.days), "{outage:?}");
        assert!(outage.gap_days >= 1);
        // The gap does not change with the length.
        let short = vendor_outage(trial(5), "V1", number, outages("30", 0, 0));
        assert_eq!((short.gap_days, short.days), (outage.gap_days, 1));
        sum += outage.gap_days;
    }
    let mean = f64::from(sum) / 2_000.0;
    assert!((28.0..=32.0).contains(&mean), "{mean}");
    let first = |seed, vendor| vendor_outage(trial(seed), vendor, 1, normal);
    assert_ne!(first(5, "V1"), first(5, "V2"));
    assert_ne!(first(5, "V1"), first(6, "V1"));
}

/// Two parts, each from its own vendor, with a purchase for almost every day.
///
/// The units of a purchase are its promised day.
fn two_vendors(last: u32) -> (Plant, [PoolNodeKey; 2]) {
    let mut b = PlantBuilder::new(150);
    let [p, q] = ["P", "Q"].map(|name| b.item(name));
    let sources = [&p, &q].map(|node| b.catalog.buy(node, 5));
    let mut purchases = Vec::new();
    for ((node, source), vendor) in [&p, &q].into_iter().zip(&sources).zip(["A", "B"]) {
        for day in 1..=last {
            let mut row = purchase(&format!("{vendor}{day:03}"), node, i64::from(day), day);
            row.vendor_id = Some(key(vendor));
            row.item_source_id = Some(source.clone());
            purchases.push(row);
        }
    }
    let plant = b.build(Opening {
        purchases,
        ..Opening::default()
    });
    (plant, [p, q])
}

fn vendor_numbers() -> VendorData {
    VendorData {
        numbers: ["A", "B", "C"]
            .map(|name| (key(name), format!("V-{name}")))
            .into(),
        ..VendorData::default()
    }
}

/// The day on which each purchase of an item arrives, by its promised day.
fn arrivals(
    plant: &Plant,
    node: &PoolNodeKey,
    replan_days: u32,
    events: &RandomEvents,
) -> BTreeMap<u32, u32> {
    let run = plant.run(&Options {
        days: 100,
        replan_days,
        events: Some(events),
        ..Options::default()
    });
    let rows = run.log.arrived.iter().filter(|row| row.3 == *node);
    let day = |at: sched_core::SchedTime| u32::try_from(at.0 / 86_400).unwrap();
    rows.map(|row| (row.4.try_into().unwrap(), day(row.0)))
        .collect()
}

#[test]
fn row_15_an_outage_delays_every_purchase_of_one_vendor() {
    let (plant, [p, q]) = two_vendors(80);
    let events = Events {
        vendor_outages: Some(OutageVariant {
            mean_days_between: units(12),
            days: fixed("6"),
        }),
        ..Events::default()
    };
    let events = RandomEvents::new(trial(4), &events).unwrap();
    let events = events.with_vendors(&Arc::new(vendor_numbers()));
    let of = |node, replan_days| arrivals(&plant, node, replan_days, &events);
    let late = |node| {
        let arrived = of(node, 1);
        assert_eq!(arrived.len(), 80);
        // Every policy sees the same outages.
        assert_eq!(of(node, 7), arrived);
        let mut outages = BTreeMap::<u32, Vec<u32>>::new();
        for (promised, arrived) in arrived.into_iter().filter(|(a, b)| a != b) {
            outages.entry(arrived).or_default().push(promised);
        }
        // All goods of an outage come together on the day after it.
        for (end, days) in &outages {
            let first = days[0];
            assert!(
                *end - first <= 6 && (first..(*end).min(81)).eq(days.iter().copied()),
                "{end}: {days:?}"
            );
        }
        assert!(outages.len() >= 2, "{outages:?}");
        outages
    };
    assert_ne!(late(&p), late(&q), "each vendor has its own outages");
}

#[test]
fn the_values_of_a_source_win_over_the_vendor_and_the_event() {
    let mut b = PlantBuilder::new(150);
    let nodes = ["P", "Q", "R"].map(|name| b.item(name));
    let sources = nodes.each_ref().map(|node| b.catalog.buy(node, 5));
    let purchases = nodes.iter().zip(&sources).zip(["A", "A", "B"]);
    let purchases = purchases.map(|((node, source), vendor)| {
        let mut row = purchase(&node.item_id.0, node, 4, 4);
        row.vendor_id = Some(key(vendor));
        row.item_source_id = Some(source.clone());
        row
    });
    let plant = b.build(Opening {
        purchases: purchases.collect(),
        ..Opening::default()
    });
    let vendors = Arc::new(VendorData {
        sources: [(sources[0].clone(), late(0, [5, 5, 5]))].into(),
        vendors: [(key("A"), late(0, [2, 2, 2]))].into(),
        ..vendor_numbers()
    });
    let others = LateVariant {
        percent: units(100),
        days: fixed("1"),
    };
    let days = |vendor_performance, late_purchases| {
        let events = Events {
            vendor_performance,
            late_purchases,
            ..Events::default()
        };
        let events = RandomEvents::new(trial(1), &events)
            .unwrap()
            .with_vendors(&vendors);
        nodes
            .each_ref()
            .map(|node| arrivals(&plant, node, 1, &events)[&4])
    };
    assert_eq!(days(true, Some(others)), [9, 6, 5]);
    assert_eq!(days(true, None), [9, 6, 4]);
    assert_eq!(days(false, Some(others)), [5, 5, 5]);
    assert_eq!(days(false, None), [4, 4, 4]);
}

/// A source with its type, stored priority, price, lead time and reliability.
type Offer = (SourceType, u32, i64, u32, Option<Reliability>);

/// Returns the priorities of the sources of one item after a choice.
fn priorities(offers: &[Offer], choice: VendorChoice) -> Vec<u32> {
    priorities_after(offers, choice, None)
}

/// Does the same with a source that ended before the start.
fn priorities_after(offers: &[Offer], choice: VendorChoice, ended: Option<usize>) -> Vec<u32> {
    let mut b = PlantBuilder::new(30);
    let p = b.item("P");
    let mut vendors = VendorData::default();
    let ids: Vec<_> = offers.iter().map(|_| b.catalog.buy(&p, 1)).collect();
    let plant = b.build(Opening::default());
    let mut inputs = plant.prepare(&Options::default()).inputs;
    for (id, (source_type, priority, price, lead, reliability)) in ids.iter().zip(offers) {
        let row = inputs
            .snapshot
            .sources
            .iter_mut()
            .find(|row| row.id == *id)
            .unwrap();
        (row.source_type, row.priority, row.lead_time_days) = (*source_type, *priority, *lead);
        vendors.prices.insert(id.clone(), units(*price));
        vendors
            .sources
            .extend(reliability.clone().map(|value| (id.clone(), value)));
    }
    if let Some(ended) = ended {
        let mut rows = inputs.snapshot.sources.iter_mut();
        let row = rows.find(|row| row.id == ids[ended]).unwrap();
        row.expiration_date = date(0).pred_opt();
    }
    choose(&mut inputs, choice, &vendors);
    let of = |id: &ExtKey| inputs.snapshot.sources.iter().find(|row| row.id == *id);
    ids.iter().map(|id| of(id).unwrap().priority).collect()
}

#[test]
fn row_16_a_choice_reorders_only_the_purchase_sources() {
    use SourceType::{Buy, Make};
    use VendorChoice::{Cheapest, Fastest, MostReliable, Stored};
    let (normal, cheap) = (Some(late(90, [1, 3, 10])), Some(late(70, [3, 7, 25])));
    let offers = [
        (Buy, 2, 10, 4, normal.clone()),
        (Buy, 5, 9, 4, cheap.clone()),
        (Buy, 6, 12, 2, None),
    ];
    assert_eq!(priorities(&offers, Stored), [2, 5, 6]);
    assert_eq!(priorities(&offers, Cheapest), [2, 1, 3]);
    assert_eq!(priorities(&offers, Fastest), [2, 3, 1]);
    // The order stays, so the numbers stay. A vendor without values comes last.
    assert_eq!(priorities(&offers, MostReliable), [2, 5, 6]);
    let turned = [
        (Buy, 1, 10, 4, None),
        (Buy, 2, 9, 4, cheap),
        (Buy, 3, 12, 2, normal),
    ];
    assert_eq!(priorities(&turned, MostReliable), [3, 2, 1]);
    // A make source keeps its place between the purchase sources.
    let made = [
        (Buy, 1, 10, 1, None),
        (Make, 2, 1, 1, None),
        (Buy, 3, 9, 1, None),
    ];
    assert_eq!(priorities(&made, Cheapest), [3, 2, 1]);
    // An equal stored priority does not hide the cheaper vendor.
    let equal = [(Buy, 1, 10, 1, None), (Buy, 1, 9, 1, None)];
    assert_eq!(priorities(&equal, Cheapest), [2, 1]);
    // Two equal sources stay equal, so MRP still takes the earlier date.
    let two = [
        (Buy, 1, 10, 1, None),
        (Buy, 1, 10, 1, None),
        (Buy, 2, 9, 1, None),
    ];
    assert_eq!(priorities(&two, Cheapest), [2, 2, 1]);
    assert_eq!(priorities(&two[..2], Cheapest), [1, 1]);
}

/// Part P from vendor A for 10 or from vendor B for 9, and part R from vendor A with stock.
fn two_offers(choices: &[(&str, VendorChoice)], prices: Option<[i64; 2]>) -> (StartData, ExtKey) {
    let mut b = PlantBuilder::new(90);
    let [p, r] = ["P", "R"].map(|name| b.item(name));
    let first = b.catalog.buy(&p, 5);
    let second = b.catalog.buy(&p, 5);
    b.catalog.buy(&r, 5);
    let mut plant = b.build(Opening {
        stock: vec![(r.clone(), units(6))],
        sales: vec![sale("1", &p, 10, 12)],
        ..Opening::default()
    });
    for row in &mut plant.catalog.sources {
        let other = row.id == second;
        row.vendor_id = Some(key(if other { "B" } else { "A" }));
        row.priority = if other { 2 } else { 1 };
    }
    let names: Vec<_> = choices.iter().map(|(name, _)| *name).collect();
    let mut settings = settings(20, &names);
    for (policy, (_, choice)) in settings.policies.iter_mut().zip(choices) {
        policy.vendor_choice = *choice;
    }
    settings.trials = 2;
    // Without a price of the source, each item costs 3.
    let prices = prices.unwrap_or_default().map(units);
    let prices: BTreeMap<_, _> = [first.clone(), second].into_iter().zip(prices).collect();
    let prices: BTreeMap<_, _> = prices
        .into_iter()
        .filter(|(_, price)| !price.is_zero())
        .collect();
    let basis = plant.costs_with_prices(&settings, prices.clone());
    let mut data = plant.start(settings, basis);
    data.vendors = Arc::new(VendorData {
        prices,
        ..vendor_numbers()
    });
    (data, first)
}

fn completed(data: &StartData) -> SimulationResult {
    let result = run(data, &NoRunWatch).unwrap();
    validate(&result).unwrap();
    result
}

fn vendor<'a>(result: &'a SimulationResult, policy: u32, vendor: &str) -> &'a VendorRow {
    let mut rows = result.charts.vendors.iter();
    let found = rows.find(|row| row.policy_number == policy && row.vendor_id == key(vendor));
    found.unwrap()
}

#[test]
fn row_14_each_purchase_has_the_price_of_its_source() {
    let choices = [
        ("stored", VendorChoice::Stored),
        ("cheapest", VendorChoice::Cheapest),
    ];
    let (data, _) = two_offers(&choices, Some([10, 9]));
    let stored = data.bases[0].snapshot.clone();
    let result = completed(&data);
    assert_eq!(data.bases[0].snapshot, stored, "the stored data stays");
    assert_eq!(result.charts.vendors.len(), 4);
    let none = vec![0, 0];
    let money = |number| vec![units(number); 2];
    let a = vendor(&result, 1, "A");
    assert_eq!(
        (&a.orders, &a.deliveries, &a.on_time),
        (&vec![1, 1], &vec![1, 1], &vec![1, 1])
    );
    assert_eq!(
        (&a.purchase_value, &a.price_difference),
        (&money(100), &money(10))
    );
    assert_eq!((a.sold_items, &a.late_days), (1, &none));
    let b = vendor(&result, 1, "B");
    assert_eq!((b.sold_items, &b.orders, &b.deliveries), (0, &none, &none));
    assert_eq!((&b.purchase_value, &b.stock_value), (&money(0), &money(0)));
    let (a, b) = (vendor(&result, 2, "A"), vendor(&result, 2, "B"));
    assert_eq!((a.sold_items, &a.orders), (0, &none));
    assert_eq!((b.sold_items, &b.orders), (1, &vec![1, 1]));
    assert_eq!(
        (&b.purchase_value, &b.price_difference),
        (&money(90), &money(0))
    );
    // Nobody orders R, so its stock belongs to its first vendor. Six units cost 3 each.
    assert!(
        a.stock_value.iter().all(|value| *value == units(18)),
        "{a:?}"
    );
    // The estimated cost keeps the stored priority, so the lower price is a difference.
    let cause = |policy: usize| result.cases[policy].trials()[0].cause_source_received;
    assert_eq!((cause(0), cause(1)), (units(0), units(-10)));
}

#[test]
fn equal_prices_of_the_sources_change_nothing() {
    let choice = [("stored", VendorChoice::Stored)];
    let of = |prices| completed(&two_offers(&choice, prices).0);
    let empty = of(None);
    assert_eq!(of(Some([3, 3])), empty);
    assert_ne!(of(Some([4, 4])), empty);
}

#[test]
fn a_missing_delivery_is_late_until_the_end() {
    let (mut data, first) = two_offers(&[("stored", VendorChoice::Stored)], Some([10, 9]));
    data.settings.event_variants.vendor_performance = vec![true];
    data.settings.conditions =
        sim_core::matrix::matrix(&data.settings.conditions, &data.settings.event_variants);
    let mut results = Vec::new();
    for days in [3, 30] {
        data.vendors = Arc::new(VendorData {
            sources: [(first.clone(), late(0, [days, days, days]))].into(),
            ..vendor_numbers()
        });
        let result = completed(&data);
        let row = vendor(&result, 1, "A").clone();
        assert_eq!((&row.deliveries, &row.on_time), (&vec![1, 1], &vec![0, 0]));
        results.push((row.late_days, row.purchase_value));
    }
    // The goods are due on day 12, and the 20 counted days end before day 20.
    let money = |number| vec![units(number); 2];
    assert_eq!(results, [(vec![3, 3], money(100)), (vec![8, 8], money(0))]);
}

#[test]
fn a_source_that_is_not_valid_takes_no_place() {
    use SourceType::{Buy, Make};
    let offers = [
        (Buy, 1, 10, 1, None),
        (Make, 2, 1, 1, None),
        (Buy, 3, 1, 1, None),
    ];
    // Vendor A stays before the make source, because the cheaper vendor has ended.
    let after = priorities_after(&offers, VendorChoice::Cheapest, Some(2));
    assert!(after[0] < after[1], "{after:?}");
}

/// Reads an open purchase of an item with two sources, for day 3.
fn opened(edit: impl FnOnce(&mut PlanningSnapshot, [&ExtKey; 2])) -> (OpenPurchase, [ExtKey; 2]) {
    let mut b = PlantBuilder::new(30);
    let p = b.item("P");
    let ids = [5, 5].map(|lead| b.catalog.buy(&p, lead));
    b.catalog.po(&p, 4, 3);
    let mut snapshot = b.catalog.build();
    for (row, priority) in snapshot.sources.iter_mut().zip(1..) {
        row.priority = priority;
    }
    edit(&mut snapshot, ids.each_ref());
    let inputs = PlanningInputs::new(snapshot, &SalesDetails::default(), Vec::new());
    (inputs.unwrap().opening.purchases.remove(0), ids)
}

#[test]
fn a_firm_purchase_keeps_its_source_and_gets_its_vendor() {
    let (purchase, [_, second]) = opened(|snapshot, [_, second]| {
        snapshot.sources[1].vendor_id = Some(key("B"));
        let row = &mut snapshot.supplies[0];
        row.supply_type = SupplyType::FirmPlannedOrder;
        row.firm_planned_order_type = Some(OrderType::Purchase);
        (row.item_source_id, row.vendor_id) = (Some(second.clone()), None);
    });
    assert_eq!(purchase.item_source_id, Some(second));
    assert_eq!(purchase.vendor_id, Some(key("B")));
}

#[test]
fn an_open_purchase_uses_the_valid_source_of_its_vendor() {
    let (before, [first, _]) = opened(|_, _| {});
    assert_eq!(before.item_source_id, Some(first));
    let (ended, [_, second]) = opened(|snapshot, _| {
        snapshot.sources[0].expiration_date = date(0).pred_opt();
    });
    assert_eq!(ended.item_source_id, Some(second));
    let (later, [_, second]) = opened(|snapshot, _| {
        snapshot.sources[0].effective_date = Some(date(2));
    });
    assert_eq!(later.item_source_id, Some(second));
}

#[test]
fn an_open_purchase_is_late_only_after_its_promised_date() {
    let (mut data, first) = two_offers(&[("stored", VendorChoice::Stored)], Some([10, 9]));
    let node = data.bases[0].opening.sales[0].node.clone();
    let mut open = purchase("open", &node, 5, 8);
    // Somebody needs the goods two days before the vendor promised them.
    open.wanted_date = Some(date(6));
    open.vendor_id = Some(key("A"));
    open.item_source_id = Some(first);
    Arc::get_mut(&mut data.bases[0]).unwrap().opening.purchases = vec![open];
    let result = completed(&data);
    let row = vendor(&result, 1, "A");
    assert_eq!(row.deliveries, [2, 2]);
    assert_eq!((&row.on_time, &row.late_days), (&vec![2, 2], &vec![0, 0]));
}

#[test]
fn a_calculated_reorder_point_uses_the_chosen_vendor() {
    // Vendor A needs 3 days. Vendor B needs 20 days and is cheaper.
    let values = |first: usize, vendor_choice| {
        let mut b = PlantBuilder::new(90);
        let p = b.item("P");
        let ids = [3, 20].map(|lead| b.catalog.buy(&p, lead));
        let sales = (0..30).map(|day| sale(&format!("{day:02}"), &p, 10, day));
        let mut plant = b.build(Opening {
            sales: sales.collect(),
            ..Opening::default()
        });
        for row in &mut plant.catalog.sources {
            row.priority = if row.id == ids[first] { 1 } else { 2 };
        }
        let vendors = VendorData {
            prices: ids.into_iter().zip([units(10), units(9)]).collect(),
            ..VendorData::default()
        };
        let settings = settings(30, &["one"]);
        let policy = Policy {
            vendor_choice,
            item_settings: serde_json::from_str(r#"{"planning_method": {"set": "rop"}}"#).unwrap(),
            ..Policy::new("one")
        };
        let condition = Condition::new(STORED_DATA);
        let items = (&plant.context(), &plant.demand(&settings));
        let changed = changed_inputs(&plant.inputs(), &policy, &condition, 1, items, &vendors);
        let row = changed.unwrap().0.snapshot.policies.remove(0);
        (row.reorder_point_qty.unwrap(), row.fixed_order_qty.unwrap())
    };
    let (near, far) = (
        values(0, VendorChoice::Stored),
        values(1, VendorChoice::Stored),
    );
    assert!(far.0 > near.0, "{far:?} {near:?}");
    assert_eq!(values(0, VendorChoice::Cheapest), far);
    assert_eq!(values(1, VendorChoice::Fastest), near);
}
