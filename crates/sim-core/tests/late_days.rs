//! Late days of sales lines and their reasons.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

mod common;

use std::collections::BTreeMap;

use common::random_plant::{all_events, all_variants, plant, whole_plant, with_capacity};
use common::{HOUR, Options, PlantBuilder, Run, hour, step, units};
use mrp_core::{ExtKey, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::SchedTime;
use sim_core::engine::RandomEvents;
use sim_core::fixture::{DAY_S, date, purchase, sale, settings};
use sim_core::late_days::{LateLine, LateReason, StepType, days};
use sim_core::matrix::matrix;
use sim_core::random::Trial;
use sim_core::runner::{NoRunWatch, run};
use sim_core::settings::{Events, LateVariant, Range};
use sim_core::world::Opening;

const ALL_DAY: &[(i64, i64)] = &[(0, DAY_S)];
const DAY: u64 = 1_000_000;

fn random(events: &Events) -> RandomEvents {
    RandomEvents::new(Trial { seed: 1, number: 0 }, events).unwrap()
}

fn late(days: i64) -> Option<LateVariant> {
    Some(LateVariant {
        percent: Decimal::ONE_HUNDRED,
        days: Range::normal(units(days), units(days)),
    })
}

fn late_purchases(days: i64) -> RandomEvents {
    random(&Events {
        late_purchases: late(days),
        ..Events::default()
    })
}

/// Reason, item and work center or vendor with the booked days of a line.
fn reasons(line: &LateLine) -> Vec<(LateReason, String, u64)> {
    let name = |id: &Option<ExtKey>| id.as_ref().map(|id| id.0.clone());
    let rows = line.booked().into_iter();
    rows.map(|(key, micros)| (key.reason, name(&key.item_id).unwrap_or_default(), micros))
        .collect()
}

fn of<'a>(run: &'a Run, line: &str) -> &'a LateLine {
    let mut lines = run.late_lines.iter();
    lines.find(|row| row.line.0 == line).unwrap()
}

/// One A needs one P and one hour of M1. The purchase of P has the promised day 2.
fn one_part(b: &mut PlantBuilder, need_day: u32) -> (PoolNodeKey, Opening) {
    let [a, p] = ["A", "P"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    b.make(&a, 0, vec![step(10, "M1", 0, 3_600)], &[(&p, units(1), 0)]);
    b.catalog.buy(&p, 9);
    let opening = Opening {
        purchases: vec![purchase("1", &p, 1, 2)],
        sales: vec![sale("1", &a, 1, need_day)],
        ..Opening::default()
    };
    (a, opening)
}

// Test 5 of the analysis of late sales.
#[test]
fn a_late_purchase_has_all_late_days_of_its_sale() {
    let events = late_purchases(6);
    let mut b = PlantBuilder::new(60);
    let (_, opening) = one_part(&mut b, 2);
    let run = b.build(opening).run(&Options {
        days: 12,
        events: Some(&events),
        ..Options::default()
    });
    let line = of(&run, "1");
    assert_eq!((line.late_days, line.shipped_at), (6, Some(hour(8, 1))));
    assert_eq!(
        reasons(line),
        [(LateReason::LateDelivery, "P".into(), 6 * DAY)]
    );
    let booked = line.booked();
    let key = booked.keys().next().unwrap();
    assert_eq!(key.vendor_id, Some(ExtKey("vendor".into())));
    let [bought, work] = &line.steps[..] else {
        unreachable!("two steps, got {:?}", line.steps)
    };
    assert_eq!(
        (bought.step, work.step),
        (StepType::Purchase, StepType::Work)
    );
    assert_eq!(
        (bought.normal_end_at, bought.end_at),
        (Some(hour(2, 0)), hour(8, 0))
    );
    assert_eq!((work.start_at, work.end_at), (Some(hour(8, 0)), hour(8, 1)));
}

// Test 6.
#[test]
fn work_that_waits_for_its_station_has_the_days_at_the_station() {
    let mut b = PlantBuilder::new(60);
    let [a, c] = ["A", "C"].map(|name| b.item(name));
    b.station("M1", &a.site_location_id, ALL_DAY, &[]);
    for node in [&a, &c] {
        b.make(node, 2, vec![step(10, "M1", 0, 60 * 3_600)], &[]);
    }
    let run = b
        .build(Opening {
            sales: vec![sale("1", &a, 1, 2), sale("2", &c, 1, 2)],
            ..Opening::default()
        })
        .run(&Options::default());
    let [line] = &run.late_lines[..] else {
        unreachable!("one late line, got {:?}", run.late_lines)
    };
    assert_eq!((&*line.line.0, line.late_days), ("2", 2));
    assert_eq!(
        reasons(line),
        [(LateReason::StationWait, String::new(), 2 * DAY)]
    );
    assert!(line.steps.iter().all(|row| row.operation.is_some()));
}

// Tests 7 and 8.
#[test]
fn a_late_purchase_and_a_wait_share_the_late_days() {
    let events = late_purchases(5);
    for (busy_days, need_day, expected) in [
        (
            Some(9),
            2,
            vec![
                (5 * DAY, LateReason::LateDelivery),
                (2 * DAY, LateReason::StationWait),
            ],
        ),
        (None, 4, vec![(3 * DAY, LateReason::LateDelivery)]),
    ] {
        let mut b = PlantBuilder::new(60);
        let (_, mut opening) = one_part(&mut b, need_day);
        if let Some(days) = busy_days {
            let z = b.item("Z");
            b.make(&z, 0, vec![step(10, "M1", 0, days * 86_400)], &[]);
            opening.sales.push(sale("0", &z, 1, 0));
        }
        let run = b.build(opening).run(&Options {
            days: 12,
            events: Some(&events),
            ..Options::default()
        });
        let line = of(&run, "1");
        let found = reasons(line).into_iter();
        let found: Vec<_> = found.map(|(reason, _, days)| (days, reason)).collect();
        assert_eq!(found, expected);
    }
}

// Test 9.
#[test]
fn an_order_that_started_too_late_has_the_rest() {
    let mut b = PlantBuilder::new(60);
    let p = b.item("P");
    b.catalog.buy(&p, 6);
    let run = b
        .build(Opening {
            // Goods that leave at midnight of day 6 leave on day 5.
            sales: vec![sale("1", &p, 1, 1)],
            ..Opening::default()
        })
        .run(&Options::default());
    let line = of(&run, "1");
    assert_eq!(line.late_days, 4);
    assert_eq!(
        reasons(line),
        [(LateReason::StartedTooLate, "P".into(), 4 * DAY)]
    );
}

#[test]
fn a_short_wait_before_a_weekend_has_the_complete_delay() {
    let mut b = PlantBuilder::new(60);
    let [long, short] = ["A", "Z"].map(|name| b.item(name));
    let shift = [(6 * HOUR, 22 * HOUR)];
    b.station("M1", &long.site_location_id, &shift, &[5, 6, 12, 13]);
    b.make(&long, 0, vec![step(10, "M1", 0, 15 * 3_600)], &[]);
    b.make(&short, 0, vec![step(10, "M1", 0, 4 * 3_600)], &[]);
    let run = b
        .build(Opening {
            sales: vec![sale("1", &long, 1, 4), sale("2", &short, 1, 4)],
            ..Opening::default()
        })
        .run(&Options::default());
    // Z works from 21 to 22 o'clock on Friday and until 9 o'clock on Monday.
    let line = of(&run, "2");
    assert_eq!((line.late_days, line.shipped_at), (3, Some(hour(7, 9))));
    assert_eq!(
        reasons(line),
        [(LateReason::StationWait, String::new(), 3 * DAY)]
    );
}

#[test]
fn an_open_line_has_its_days_until_the_end_of_the_run() {
    let events = late_purchases(30);
    let mut b = PlantBuilder::new(60);
    let (_, opening) = one_part(&mut b, 1);
    let run = b.build(opening).run(&Options {
        release_days: 7,
        events: Some(&events),
        ..Options::default()
    });
    let line = of(&run, "1");
    assert_eq!((line.late_days, line.shipped_at), (8, None));
    assert_eq!(
        reasons(line),
        [(LateReason::LateDelivery, "P".into(), 8 * DAY)]
    );
}

#[test]
fn a_late_transfer_belongs_to_its_item_and_origin() {
    let events = random(&Events {
        late_transfers: late(3),
        ..Events::default()
    });
    let mut b = PlantBuilder::new(60);
    let p = b.item("P");
    let origin = b.site(&[], 0);
    let there = b.catalog.item_at("P", &origin);
    b.catalog.transfer(&p, &origin, 2);
    b.catalog.buy(&there, 9);
    let run = b
        .build(Opening {
            stock: vec![(there, units(1))],
            // On time, the goods leave at midnight after day 1.
            sales: vec![sale("1", &p, 1, 1)],
            ..Opening::default()
        })
        .run(&Options {
            events: Some(&events),
            ..Options::default()
        });
    let line = of(&run, "1");
    assert_eq!(line.late_days, 3);
    let booked = line.booked();
    let (key, micros) = booked.iter().next().unwrap();
    assert_eq!((key.reason, *micros), (LateReason::LateTransfer, 3 * DAY));
    assert_eq!(key.origin_site_location_id, Some(origin));
    assert_eq!((booked.len(), &key.item_id), (1, &Some(p.item_id)));
}

// Test 10.
#[test]
fn the_booked_days_of_every_line_are_its_late_days_in_random_plants() {
    let mut found = BTreeMap::new();
    let mut open = 0;
    for seed in 0..80 {
        for of_seed in [plant, whole_plant] {
            let (mut plant, mut options) = of_seed(seed);
            if seed % 2 == 0 {
                with_capacity(&mut plant);
            }
            let events = RandomEvents::new(Trial { seed, number: 1 }, &all_events()).unwrap();
            options.events = (seed % 5 > 0).then_some(&events);
            options.short_production = seed % 3 == 0;
            let run = plant.run(&options);
            let last_day = date(options.days - 1);
            let mut late = BTreeMap::new();
            for sale in run.world.sales() {
                let need_date = sale.order.need_date;
                let day = match sale.shipped_at {
                    Some(at) => plant.clock.date_at(SchedTime(at.0 - 1)),
                    None => Ok(last_day),
                };
                // A shipment at the first second has no day before it.
                let days = day.map_or(0, |day| (day - need_date).num_days());
                if days > 0 && need_date <= last_day {
                    late.insert(sale.order.line.clone(), (days, sale.shipped_at));
                }
            }
            assert_eq!(late.len(), run.late_lines.len(), "seed {seed}");
            for line in &run.late_lines {
                let known = late[&line.line];
                assert_eq!((i64::from(line.late_days), line.shipped_at), known);
                assert_eq!(
                    line.booked().values().sum::<u64>(),
                    u64::from(line.late_days) * DAY
                );
                open += u32::from(line.shipped_at.is_none());
                for row in &line.steps {
                    assert!(row.start_at.is_none_or(|at| at <= row.end_at), "{row:?}");
                }
                let ends = line.steps.iter().map(|row| row.end_at);
                assert!(ends.is_sorted(), "seed {seed}: {:?}", line.steps);
                for key in line.booked().into_keys() {
                    *found.entry(key.reason).or_insert(0) += 1;
                }
            }
        }
    }
    assert!(open > 50);
    for reason in LateReason::ALL {
        assert!(
            found.get(&reason).is_some_and(|count| *count > 3),
            "{found:?}"
        );
    }
}

#[test]
fn the_sums_and_the_worst_trials_do_not_depend_on_the_threads() {
    for seed in 0..6 {
        let (plant, _) = plant(seed);
        let results = [1, 8].map(|threads| {
            let mut settings = settings(10, &["base", "weekly"]);
            settings.policies[1].replan_days = 5;
            settings.trials = 4;
            settings.threads = Some(threads);
            settings.event_variants = all_variants();
            settings.conditions = matrix(&settings.conditions, &settings.event_variants);
            let basis = plant.costs(&settings);
            run(&plant.start(settings, basis), &NoRunWatch).unwrap()
        });
        assert_eq!(
            results[0].charts.late_reasons,
            results[1].charts.late_reasons
        );
        assert_eq!(results[0].charts.late_lines, results[1].charts.late_lines);
    }
}

#[test]
fn days_have_six_places() {
    assert_eq!(days(2_142_857).to_string(), "2.142857");
    assert_eq!(days(3 * DAY).to_string(), "3");
}
