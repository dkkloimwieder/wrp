//! Items and work centers that need a check, on small plants with known values.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use common::{HOUR, Plant, PlantBuilder, step, units};
use mrp_core::{ExtKey, PoolNodeKey};
use rust_decimal::Decimal;
use sim_core::charts::Charts;
use sim_core::fixture::{DAY_S, date, purchase, sale, settings};
use sim_core::item_check::ItemCheckRow;
use sim_core::late_days::LateReason;
use sim_core::matrix::matrix;
use sim_core::problems::{ItemValues, Problem, holding_cost};
use sim_core::runner::{NoRunWatch, run};
use sim_core::settings::{Change, LateVariant, Range, RunSettings};
use sim_core::world::Opening;

const ALL_DAY: &[(i64, i64)] = &[(0, DAY_S)];

/// Runs ten days with two equal or random trials.
fn charts(plant: &Plant, late_days: Option<i64>) -> Charts {
    charts_with(plant, settings(10, &["base"]), late_days)
}

fn charts_with(plant: &Plant, mut settings: RunSettings, late_days: Option<i64>) -> Charts {
    settings.trials = 2;
    let late = late_days.map(|days| LateVariant {
        percent: Decimal::ONE_HUNDRED,
        days: Range::normal(units(days), units(days)),
    });
    settings.event_variants.late_purchases = late.into_iter().collect();
    settings.conditions = matrix(&settings.conditions, &settings.event_variants);
    let basis = plant.costs(&settings);
    let demand = plant.demand(&settings);
    let mut start = plant.start(settings, basis);
    for condition in &mut start.conditions {
        condition.demand = demand.clone();
    }
    run(&start, &NoRunWatch).unwrap().charts
}

fn of<'a>(charts: &'a Charts, node: &PoolNodeKey) -> &'a ItemCheckRow {
    let mut rows = charts.item_checks.iter();
    rows.find(|row| row.item_id == node.item_id).unwrap()
}

// Test 11 of the order.
#[test]
fn stock_that_no_trial_uses_is_untouched() {
    let mut b = PlantBuilder::new(60);
    let p = b.item("P");
    b.catalog.buy(&p, 9);
    let charts = charts(
        &b.build(Opening {
            stock: vec![(p.clone(), units(50))],
            sales: vec![sale("1", &p, 30, 5)],
            ..Opening::default()
        }),
        None,
    );
    let row = of(&charts, &p);
    assert_eq!((row.untouched_qty, row.orders), (units(20), 0));
    // 50 units for five days and 20 for five days.
    assert_eq!(row.stock_qty, units(35));
    assert!(!row.made);
}

// Test 12.
#[test]
fn an_order_that_becomes_real_is_no_change_of_the_plan() {
    let mut b = PlantBuilder::new(60);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(
        &a,
        1,
        vec![step(10, "M1", 1_800, 3_600)],
        &[(&p, units(2), 0)],
    );
    b.catalog.buy(&p, 3);
    let charts = charts(
        &b.build(Opening {
            sales: vec![sale("1", &a, 4, 6), sale("2", &a, 5, 9)],
            ..Opening::default()
        }),
        None,
    );
    for (node, quantity) in [(&a, 18), (&p, 36)] {
        let row = of(&charts, node);
        assert_eq!(row.changed_qty, Decimal::ZERO, "{node:?}");
        assert!(row.planned_qty > Decimal::ZERO);
        // Two orders in each of two trials.
        assert_eq!((row.orders, row.order_qty), (4, units(quantity)));
    }
    let row = of(&charts, &a);
    assert!(row.made && row.setup_seconds == 4 * 1_800);
    // Two hours at 30 + 47.5.
    assert_eq!(row.setup_cost, units(155));
}

#[test]
fn a_late_delivery_that_delays_a_sale_counts_with_its_waiting_days() {
    let mut b = PlantBuilder::new(60);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(&a, 0, vec![step(10, "M1", 0, 3_600)], &[(&p, units(1), 0)]);
    b.catalog.buy(&p, 9);
    let charts = charts(
        &b.build(Opening {
            purchases: vec![purchase("1", &p, 1, 2)],
            sales: vec![sale("1", &a, 1, 2)],
            ..Opening::default()
        }),
        Some(6),
    );
    let row = of(&charts, &p);
    assert_eq!((row.late_deliveries, row.delaying_deliveries), (2, 2));
    // The work order waits from its release on until day 8.
    assert!(row.waiting_days >= 2 * 6, "{row:?}");
    // The sale waits on days 2 to 8.
    assert_eq!(of(&charts, &a).waiting_days, 2 * 7);
}

#[test]
fn late_days_of_a_line_and_of_a_delivery_are_values_at_90_percent() {
    // The goods come on day 8 and not on day 2. A sale of day 2 is then 5 days late and one of
    // day 6 is 1 day late.
    let late = |others: i64| {
        let mut b = PlantBuilder::new(60);
        let p = b.item("P");
        b.catalog.buy(&p, 9);
        let more = (0..others).map(|n| sale(&format!("other {n}"), &p, 1, 6));
        let sales = std::iter::once(sale("1", &p, 1, 2)).chain(more);
        let opening = Opening {
            purchases: vec![purchase("1", &p, 1 + others, 2)],
            sales: sales.collect(),
            ..Opening::default()
        };
        let row = of(&charts(&b.build(opening), Some(6)), &p).clone();
        assert_eq!(row.delivery_days_late_p90, 6);
        // The need of the ten days.
        assert_eq!(row.daily_demand, units(1 + others) / units(10));
        row.late_days_p90
    };
    // The value with the number 18 of 20, and the value with the number 17 of 18.
    assert_eq!((late(9), late(8)), (1, 5));
}

#[test]
fn ready_work_waits_for_a_busy_station_and_not_in_closed_hours() {
    let mut b = PlantBuilder::new(60);
    let [a, c] = ["A", "C"].map(|name| b.item(name));
    // Open for ten hours of each day, and day 7 is a Monday.
    b.station("M1", &a.site_location_id, &[(6 * HOUR, 16 * HOUR)], &[]);
    for node in [&a, &c] {
        b.make(node, 1, vec![step(10, "M1", 0, 30 * 3_600)], &[]);
    }
    let charts = charts(
        &b.build(Opening {
            sales: vec![sale("1", &a, 1, 6), sale("2", &c, 1, 6)],
            ..Opening::default()
        }),
        None,
    );
    let waited: Vec<_> = charts.center_weeks.iter().collect();
    let sum: u64 = waited.iter().map(|row| row.waiting_seconds[0]).sum();
    // The first order works for 30 open hours, and the second one is ready all the time.
    assert_eq!(sum, 30 * 3_600);
    assert!(
        waited
            .iter()
            .all(|row| row.waiting_seconds[0] == row.waiting_seconds[1])
    );
    assert!(
        waited
            .iter()
            .all(|row| row.held_seconds == row.waiting_seconds)
    );
    // Work starts on day 5, so 50 of its 60 hours are in the ten days of 10 hours.
    let gaps: u64 = waited.iter().map(|row| row.gap_seconds[0]).sum();
    assert_eq!(gaps, 50 * 3_600);
    // The second sale is due on day 6 and still open on day 9.
    assert_eq!(waited[0].late_days_behind, [3, 3]);
    assert_eq!(waited[1].late_days_behind, [0, 0]);
    let weeks: Vec<_> = waited.iter().map(|row| row.week).collect();
    assert!(weeks.iter().all(|week| [date(0), date(7)].contains(week)));
}

#[test]
fn a_late_sale_counts_at_each_station_whose_jobs_held_it_up() {
    let mut b = PlantBuilder::new(60);
    let [k, h, c, p] = ["K", "H", "C", "P"].map(|name| b.item(name));
    let site = k.site_location_id.clone();
    for name in ["M1", "M2", "M3"] {
        b.station(name, &site, ALL_DAY, &[]);
    }
    // K works on M2 until hour 60. Then H needs M2 for 10 hours and M1 for 84.
    b.make(&k, 3, vec![step(10, "M2", 0, 60 * 3_600)], &[]);
    let steps = vec![step(10, "M2", 0, 10 * 3_600), step(20, "M1", 0, 84 * 3_600)];
    b.make(&h, 4, steps, &[]);
    // C has its part at hour 96, its release at hour 120 and waits for H until hour 154.
    b.make(
        &c,
        0,
        vec![step(10, "M1", 0, 5 * 3_600)],
        &[(&p, units(1), 0)],
    );
    b.catalog.buy(&p, 9);
    let charts = charts(
        &b.build(Opening {
            purchases: vec![purchase("1", &p, 1, 4)],
            sales: vec![
                sale("1", &k, 1, 3),
                sale("2", &h, 1, 4),
                sale("3", &c, 1, 5),
            ],
            ..Opening::default()
        }),
        None,
    );
    // C is one day late. Its way back goes from M1 over H to the wait behind K at M2. H is
    // two days late itself and waits only at M2.
    let behind = |name: &str| {
        let rows = charts.center_weeks.iter();
        let mut rows = rows.filter(|row| row.work_center_id.0 == name);
        rows.find(|row| row.week == date(0)).unwrap().clone()
    };
    assert_eq!(behind("M1").late_days_behind, [1, 1]);
    assert_eq!(behind("M2").late_days_behind, [3, 3]);
    assert_eq!(behind("M3").late_days_behind, [0, 0]);
    assert_eq!(behind("M1").held_seconds[0], 34 * 3_600);
    assert_eq!(behind("M2").held_seconds[0], 60 * 3_600);
    assert_eq!(behind("M3").gap_seconds[0], 7 * 86_400);
}

#[test]
fn ready_work_that_is_no_job_yet_waits_too() {
    let mut b = PlantBuilder::new(60);
    let [k, c] = ["K", "C"].map(|name| b.item(name));
    b.station("M1", &k.site_location_id, ALL_DAY, &[]);
    // K works on M1 until after the last day. Without a release ahead, C stays a planned order.
    b.make(&k, 1, vec![step(10, "M1", 0, 300 * 3_600)], &[]);
    b.make(&c, 1, vec![step(10, "M1", 0, 3_600)], &[]);
    let plant = b.build(Opening {
        sales: vec![sale("1", &k, 1, 1), sale("2", &c, 1, 4)],
        ..Opening::default()
    });
    let charts = charts(&plant, None);
    let booked = charts.late_reasons.iter();
    let booked = booked.filter(|row| row.key.reason == LateReason::StationWait);
    assert_eq!(booked.count(), 1, "{:?}", charts.late_reasons);
    let rows = charts.center_weeks.iter();
    let waited: u64 = rows.clone().map(|row| row.waiting_seconds[0]).sum();
    let held: u64 = rows.clone().map(|row| row.held_seconds[0]).sum();
    // C can start on day 3, and the run ends with day 9.
    assert_eq!((waited, held), (7 * 86_400, 7 * 86_400));
    let behind: u64 = rows.map(|row| row.late_days_behind[0]).sum();
    // The sale of C is due on day 4.
    assert_eq!(behind, 5);
}

#[test]
fn a_site_that_only_gets_a_made_item_does_not_make_it() {
    let mut b = PlantBuilder::new(60);
    let a = b.item("A");
    let origin = b.site(&[], 0);
    let there = b.catalog.item_at("A", &origin);
    b.station("M1", &origin, ALL_DAY, &[]);
    b.make(&there, 1, vec![step(10, "M1", 0, 3_600)], &[]);
    b.catalog.transfer(&a, &origin, 1);
    let charts = charts(
        &b.build(Opening {
            sales: vec![sale("1", &a, 4, 6)],
            ..Opening::default()
        }),
        None,
    );
    let made = |site: &ExtKey| {
        let mut rows = charts.item_checks.iter();
        let row = rows.find(|row| row.site_location_id == *site).unwrap();
        (row.orders, row.made)
    };
    assert_eq!(made(&a.site_location_id), (2, false));
    assert_eq!(made(&origin), (2, true));
}

#[test]
fn sales_that_the_last_plan_did_not_know_are_no_change_of_the_plan() {
    let mut b = PlantBuilder::new(60);
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(&a, 4, vec![step(10, "M1", 0, 60)], &[(&p, units(1), 0)]);
    b.catalog.buy(&p, 0);
    let sales = (8..60).map(|day| sale(&day.to_string(), &a, 10, day));
    let plant = b.build(Opening {
        sales: sales.collect(),
        ..Opening::default()
    });
    let mut settings = settings(28, &["base"]);
    settings.max_extra_days = 0;
    settings.policies[0].replan_days = 7;
    settings.conditions[0].sales_known_days = Some(Change::Set(14));
    let charts = charts_with(&plant, settings, None);
    for node in [&a, &p] {
        let row = of(&charts, node);
        assert_eq!(row.changed_qty, Decimal::ZERO, "{row:?}");
        assert!(row.planned_qty > Decimal::ZERO);
    }
}

/// 30 orders of 300 units in 10 trials of 90 days, with 2 hours of setup at 80.
fn lots() -> ItemValues {
    ItemValues {
        made: true,
        trials: 10,
        days: 90,
        standard_cost: units(500),
        holding_cost_pct: units(20),
        orders: 30,
        order_qty: units(9_000),
        setup_cost: units(4_800),
        ..ItemValues::default()
    }
}

#[test]
fn each_problem_has_its_limit() {
    // 160 of setup and 1,232.88 of holding cost for each lot.
    assert_eq!(lots().problems().unwrap(), [Problem::LotSize]);
    let good = |setup| ItemValues {
        setup_cost: units(setup),
        ..lots()
    };
    // A quarter of the holding cost is 308.22 for each of the 30 lots.
    assert_eq!(good(9_247).problems().unwrap().len(), 0);
    assert_eq!(good(9_246).problems().unwrap(), [Problem::LotSize]);
    let bought = ItemValues {
        made: false,
        ..lots()
    };
    assert_eq!(bought.problems().unwrap(), []);
    let risky = |delaying| ItemValues {
        late_deliveries: 8,
        delaying_deliveries: delaying,
        late_days: units(3),
        planned_qty: units(100),
        changed_qty: units(51),
        untouched_qty: units(1),
        ..bought.clone()
    };
    let all = [
        Problem::TooLittleStock,
        Problem::SupplyRisk,
        Problem::TooMuchStock,
        Problem::UnstablePlan,
    ];
    assert_eq!(risky(2).problems().unwrap(), all);
    assert!(!risky(1).problems().unwrap().contains(&Problem::SupplyRisk));
    let few = |orders| ItemValues { orders, ..risky(2) };
    assert_eq!(few(10).problems().unwrap(), all);
    assert_eq!(
        few(9).problems().unwrap(),
        [Problem::TooMuchStock, Problem::NotEnoughData]
    );
}

#[test]
fn a_year_of_holding_cost_has_365_days() {
    let cost = holding_cost(units(10_000), units(20), 90).unwrap();
    assert_eq!(cost.round_dp(6).to_string(), "493.150685");
}
