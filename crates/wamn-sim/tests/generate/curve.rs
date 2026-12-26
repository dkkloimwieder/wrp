//! The curve with one smooth top.

use sim_core::random::Generator;
use wamn_sim::generate::profile::{Curve, highest_peak};
use wamn_sim::generate::{DemandFault, Peak};

/// Millionths of a percent in one percent.
const PERCENT: u64 = 1_000_000;

fn peak(percent: u32, day: u32, length_days: u32) -> Peak {
    Peak {
        percent,
        day,
        length_days,
    }
}

/// Days of the main part on which one site works.
fn all(days: u32) -> Vec<u32> {
    vec![1; usize::try_from(days).unwrap()]
}

fn below(random: &mut Generator, limit: u32) -> u32 {
    u32::try_from(random.next_u64() % u64::from(limit)).unwrap()
}

#[test]
fn a_top_of_160_percent_leaves_80_percent_for_the_other_days() {
    let curve = Curve::new(&peak(160, 45, 42), &all(90)).unwrap();
    assert_eq!(curve.at(45), 160 * PERCENT);
    // A separate program calculated these fractions: the low level is 80.118352... percent.
    let low = curve.at(0);
    assert_eq!(low, 80_118_352);
    // The top has 21 days on each side, and the ends have the low level already.
    for day in [-500, 24, 66, 89, 4_000] {
        assert_eq!(curve.at(day), low, "day {day}");
    }
    assert!(curve.at(25) > low && curve.at(65) > low);
    for distance in 0..30 {
        assert_eq!(curve.at(45 - distance), curve.at(45 + distance));
        assert!(curve.at(45 + distance) >= curve.at(46 + distance));
    }
}

#[test]
fn the_average_of_the_main_part_is_100_percent() {
    let mut random = Generator::new(11);
    let mut checked = 0;
    while checked < 1_000 {
        let days = 1 + below(&mut random, 4_382);
        let (day, length) = (below(&mut random, days), 7 + below(&mut random, 3_644));
        let most = highest_peak(day, length, &all(days)).min(500);
        if most <= 100 {
            continue;
        }
        let top = peak(101 + below(&mut random, most - 100), day, length);
        let curve = Curve::new(&top, &all(days)).unwrap();
        let sum: u64 = (0..days).map(|day| curve.at(day.into())).sum();
        let expected = 100 * PERCENT * u64::from(days);
        // Each day rounds by half a millionth of a percent.
        assert!(
            sum.abs_diff(expected) <= u64::from(days),
            "{top:?} in {days} days"
        );
        assert_eq!(curve.at(day.into()), u64::from(top.percent) * PERCENT);
        checked += 1;
    }
}

#[test]
fn a_top_that_needs_less_than_no_demand_is_refused_with_the_limit() {
    for (day, length, days, most) in [
        (45, 42, 90, 401),
        (45, 180, 90, 118),
        (15, 42, 30, 140),
        (0, 42, 90, 769),
        (89, 42, 90, 769),
        (0, 42, 1, 100),
    ] {
        assert_eq!(
            highest_peak(day, length, &all(days)),
            most,
            "{length} in {days}"
        );
        let curve = Curve::new(&peak(most, day, length), &all(days)).unwrap();
        let least = (0..days).map(|day| curve.at(day.into())).min();
        // One percent more would take the lowest day below zero.
        assert!(least < Some(100 * PERCENT) || most == 100);
        let fault = Curve::new(&peak(most + 1, day, length), &all(days)).unwrap_err();
        assert_eq!(fault, DemandFault::PeakTooHigh { most });
    }
}

#[test]
fn the_top_can_begin_before_the_main_part_and_end_after_it() {
    let first = Curve::new(&peak(200, 0, 42), &all(90)).unwrap();
    assert_eq!(first.at(0), 200 * PERCENT);
    assert!(first.at(-10) > first.at(-21) && first.at(-10) == first.at(10));
    let last = Curve::new(&peak(200, 89, 42), &all(90)).unwrap();
    assert!(last.at(95) > last.at(110) && last.at(110) == last.at(0));
    // A length above the main part leaves only the upper piece of the curve.
    let long = Curve::new(&peak(110, 45, 180), &all(90)).unwrap();
    assert!(long.at(0) < 100 * PERCENT && long.at(-30) < long.at(0));
}

#[test]
fn a_top_of_100_percent_is_level() {
    let curve = Curve::new(&peak(100, 3, 42), &all(90)).unwrap();
    assert_eq!(curve, Curve::level());
    assert_eq!(curve.at(3), 100 * PERCENT);
}

#[test]
fn the_average_counts_each_day_once_for_each_site_that_works() {
    // Two sites work on five days, and one of them closes for the last 30 days.
    let works = |day: u32| u32::from(day % 7 < 5);
    let sites: Vec<_> = (0..90)
        .map(|day| works(day) * (1 + u32::from(day < 60)))
        .collect();
    let curve = Curve::new(&peak(160, 45, 42), &sites).unwrap();
    let average = |curve: &Curve| {
        let days = (0..).zip(&sites);
        let sum: u64 = days
            .map(|(day, sites)| curve.at(day) * u64::from(*sites))
            .sum();
        sum.abs_diff(100 * PERCENT * u64::from(sites.iter().sum::<u32>()))
    };
    assert!(average(&curve) <= 200, "{}", average(&curve));
    assert_eq!(curve.at(45), 160 * PERCENT);
    let calendar = Curve::new(&peak(160, 45, 42), &all(90)).unwrap();
    assert!(calendar.at(0) > curve.at(0));

    // Nobody works while the top lasts, so all working days have the same demand.
    let closed: Vec<_> = (0..90)
        .map(|day| u32::from(!(20..70).contains(&day)))
        .collect();
    assert_eq!(highest_peak(45, 42, &closed), u32::MAX);
    let curve = Curve::new(&peak(500, 45, 42), &closed).unwrap();
    assert_eq!((curve.at(0), curve.at(80)), (100 * PERCENT, 100 * PERCENT));
}
