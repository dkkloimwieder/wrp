//! Stops of stations come from the calendar alone.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use rust_decimal::Decimal;
use sched_core::{SchedTime, TimeInterval};
use sim_core::events::{MeanHours, Range, StationStops, station_stop};
use sim_core::fixture::DAY_S;
use sim_core::random::{Distribution, Trial};
use sim_core::stations::StationStopList;

const TRIAL: Trial = Trial { seed: 7, number: 3 };

fn hours(tenths: i64) -> Decimal {
    Decimal::new(tenths, 1)
}

fn stops(mean: i64) -> StationStops {
    StationStops {
        mean_open: MeanHours::new(hours(mean)).unwrap(),
        repair: Range::new(hours(1), hours(400), Distribution::Normal).unwrap(),
    }
}

fn calendar(shifts: &[(i64, i64)], days: i64) -> Vec<TimeInterval> {
    (0..days)
        .flat_map(|day| {
            shifts.iter().map(move |&(from, to)| TimeInterval {
                start_at: SchedTime(day * DAY_S + from),
                end_at: SchedTime(day * DAY_S + to),
            })
        })
        .collect()
}

#[test]
fn row_35_a_stop_counts_open_seconds_from_the_last_repair() {
    for shifts in [
        &[(0, DAY_S)][..],
        &[(21_600, 50_400)],
        &[(0, 7_200), (7_200, 10_800), (72_000, DAY_S)],
    ] {
        let calendar = calendar(shifts, 60);
        let open = |at: i64| {
            let shift = calendar.iter().find(|shift| at < shift.end_at.0);
            shift.is_some_and(|shift| shift.start_at.0 <= at)
        };
        let list: Vec<_> = StationStopList::new(TRIAL, "A/M1", stops(80), &calendar).collect();
        assert!(list.len() > 5);
        // Count every single second, with no knowledge of the shifts.
        let mut at = 0;
        for (number, stop) in (1..).zip(&list) {
            let known = station_stop(TRIAL, "A/M1", number, stops(80));
            let mut rest = known.open_s;
            while rest > 0 || !open(at) {
                rest -= u64::from(open(at));
                at += 1;
            }
            assert_eq!(stop.start_at.0, at, "stop {number}");
            at += i64::try_from(known.repair_s).unwrap();
            assert_eq!(stop.end_at.0, at, "repair {number}");
        }
    }
}

#[test]
fn row_35_equal_codes_at_two_sites_have_other_stops() {
    let calendar = calendar(&[(0, DAY_S)], 60);
    let list = |key| StationStopList::new(TRIAL, key, stops(80), &calendar).collect::<Vec<_>>();
    assert_eq!(list("A/M1"), list("A/M1"));
    assert_ne!(list("A/M1"), list("B/M1"));
}

#[test]
fn a_station_without_open_time_never_stops() {
    assert_eq!(
        StationStopList::new(TRIAL, "M1", stops(80), &[]).next(),
        None
    );
}
