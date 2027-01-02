//! Counts that cross shifts, delivery dates and the close of the books.
mod common;
use common::{HOUR, PlantBuilder, step, units};
use rust_decimal::Decimal;
use sim_core::{
    fixture::{date, purchase, sale, settings},
    matrix::matrix,
    runner::{NoRunWatch, recorded_cases},
    settings::{LateVariant, Range},
    world::Opening,
};

#[test]
fn two_ready_jobs_wait_at_the_same_time() {
    let mut b = PlantBuilder::new(60);
    let items = ["A", "B", "C"].map(|s| b.item(s));
    b.station(
        "M",
        &items[0].site_location_id,
        &[(6 * HOUR, 16 * HOUR)],
        &[],
    );
    for node in &items {
        b.make(node, 1, vec![step(10, "M", 0, 10 * 3600)], &[]);
    }
    let plant = b.build(Opening {
        sales: items.iter().map(|n| sale(&n.item_id.0, n, 1, 6)).collect(),
        ..Default::default()
    });
    let r = settings(10, &["base"]);
    let data = plant.start(r.clone(), plant.costs(&r));
    recorded_cases(&data, &NoRunWatch, |_, facts| {
        let days = facts.center_days.unwrap();
        assert_eq!(days[0][5].waiting, 20 * 3600);
        assert_eq!(days[0][6].waiting, 10 * 3600);
        assert_eq!(days[0][7].waiting, 0);
    })
    .unwrap();
}

#[test]
fn zero_output_and_a_loss_before_completion() {
    for finished in [true, false] {
        let mut b = PlantBuilder::new(60);
        let a = b.item("A");
        b.station("M", &a.site_location_id, &[(0, 8 * HOUR)], &[]);
        let mut steps = vec![step(10, "M", 3600, 3600)];
        if !finished {
            steps.push(step(20, "M", 0, 80 * 3600));
        }
        b.make(&a, 1, steps, &[]);
        let plant = b.build(Opening {
            sales: vec![sale("1", &a, 4, 2)],
            ..Default::default()
        });
        let mut plant = plant;
        plant.catalog.sources[0].operation_yields = if finished {
            vec![units(50)]
        } else {
            vec![units(75), units(100)]
        };
        let mut r = settings(4, &["base"]);
        r.event_variants.random_scrap_pct = vec![Range::normal(units(100), units(100))];
        r.conditions = matrix(&r.conditions, &r.event_variants);
        let data = plant.start(r.clone(), plant.costs(&r));
        recorded_cases(&data, &NoRunWatch, |result, facts| {
            let costs = facts.cost_days.unwrap();
            let scrap = facts.scrap_days.unwrap();
            let day = scrap[0].iter().position(|d| d[0] > Decimal::ZERO).unwrap();
            // Two hours at 77.50. Half the units leave at the first of two operations.
            assert_eq!(
                scrap[0][day][0],
                if finished {
                    units(155)
                } else {
                    Decimal::new(775, 1)
                }
            );
            assert_eq!(
                costs[0][day][4],
                if finished { units(155) } else { Decimal::ZERO }
            );
            assert!(
                result
                    .charts
                    .site_days
                    .iter()
                    .all(|s| s.output_standard_cost[0].is_zero())
            );
        })
        .unwrap();
    }
}

#[test]
fn promised_day_keeps_a_missing_delivery() {
    let mut b = PlantBuilder::new(60);
    let a = b.item("A");
    b.catalog.buy(&a, 1);
    let plant = b.build(Opening {
        purchases: vec![purchase("1", &a, 1, 1), purchase("2", &a, 2, 4)],
        ..Default::default()
    });
    let mut r = settings(6, &["base"]);
    r.event_variants.late_purchases = vec![LateVariant {
        percent: units(100),
        days: Range::normal(units(3), units(3)),
    }];
    r.conditions = matrix(&r.conditions, &r.event_variants);
    let data = plant.start(r.clone(), plant.costs(&r));
    recorded_cases(&data, &NoRunWatch, |_, facts| {
        let rows = facts.purchases.unwrap().rows;
        let first = rows[&(0, date(1))][0];
        let second = rows[&(0, date(4))][0];
        assert_eq!((first.highest, second.highest), (Some(3), Some(2)));
        assert_eq!(first.values.purchase_value, Decimal::ZERO);
        assert_eq!(second.values.purchase_value, units(3));
        assert_eq!(second.values.late_days, 2);
    })
    .unwrap();
}
