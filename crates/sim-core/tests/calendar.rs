//! The clock follows the local dates, and a horizon cuts calendars as the database does.

use std::collections::BTreeMap;

use mrp_core::ExtKey;
use sched_core::{
    LocalDay, PreExpandedCalendar, SchedTime, SiteDayTable, SiteWorkingDay, TimeInterval,
};
use sim_core::calendar::{ClockDay, Horizon, SimClock};
use sim_core::fixture::{DAY_S, clock, date, midnight};

const HOUR_S: i64 = 3600;

fn day(first: i64, start: i64, end: i64) -> ClockDay {
    ClockDay {
        first_midnight_at: SchedTime(first),
        local: LocalDay {
            start_at: SchedTime(start),
            end_at: SchedTime(end),
            clock_change_at: (end - start != DAY_S).then_some(SchedTime(start)),
        },
    }
}

fn site(name: &str) -> ExtKey {
    ExtKey(name.into())
}

#[test]
fn dates_and_seconds_agree_at_each_boundary() {
    let clock = clock(3, &[("site", 16 * HOUR_S)]);
    for (second, day) in [(0, 0), (DAY_S - 1, 0), (DAY_S, 1), (3 * DAY_S - 1, 2)] {
        assert_eq!(clock.date_at(SchedTime(second)).unwrap(), date(day));
    }
    assert_eq!(clock.day(date(2)).unwrap().local.start_at, midnight(2));
    assert_eq!(clock.day_index(date(2)).unwrap(), 2);
    let cutoff = clock.cutoff(&site("site"), date(1)).unwrap();
    assert_eq!(cutoff, SchedTime(DAY_S + 16 * HOUR_S));

    assert_eq!(clock.end_at(), midnight(3));
    assert!(clock.date_at(SchedTime(-1)).unwrap_err().is_outside_clock());
    assert!(clock.date_at(midnight(3)).unwrap_err().is_outside_clock());
    assert!(clock.day(date(3)).unwrap_err().is_outside_clock());
    assert!(
        clock
            .cutoff(&site("other"), date(0))
            .unwrap_err()
            .is_outside_clock()
    );
}

#[test]
fn a_date_with_two_midnights_begins_at_the_first() {
    // The clock goes back from 01:00 to 00:00 on the second date.
    let days = vec![
        day(0, 0, DAY_S + HOUR_S),
        day(DAY_S, DAY_S + HOUR_S, 2 * DAY_S + HOUR_S),
    ];
    let clock = SimClock::new(date(0), days, BTreeMap::new()).unwrap();
    assert_eq!(clock.date_at(SchedTime(DAY_S - 1)).unwrap(), date(0));
    assert_eq!(clock.date_at(SchedTime(DAY_S)).unwrap(), date(1));
    let second = clock.day(date(1)).unwrap();
    assert_eq!(second.first_midnight_at, SchedTime(DAY_S));
    assert_eq!(second.local.start_at, SchedTime(DAY_S + HOUR_S));
}

#[test]
fn a_wrong_day_table_is_an_error() {
    let new = |days| SimClock::new(date(0), days, BTreeMap::new());
    assert!(new(vec![day(0, 0, DAY_S), day(DAY_S, DAY_S, 2 * DAY_S)]).is_ok());
    // The run can start at the later of two midnights.
    assert!(new(vec![day(-HOUR_S, 0, DAY_S)]).is_ok());
    for days in [
        vec![],
        vec![day(1, 1, DAY_S)],
        vec![day(0, 0, DAY_S), day(DAY_S + 1, DAY_S + 1, 2 * DAY_S)],
        vec![day(0, 0, DAY_S), day(0, DAY_S, 2 * DAY_S)],
        vec![day(0, 0, 0)],
    ] {
        assert!(
            new(days.clone()).unwrap_err().is_invalid_clock(),
            "{days:?}"
        );
    }
    let cutoffs = BTreeMap::from([(site("site"), vec![])]);
    let error = SimClock::new(date(0), vec![day(0, 0, DAY_S)], cutoffs).unwrap_err();
    assert!(error.is_invalid_clock());
}

fn spans(list: &[(i64, i64)]) -> Vec<TimeInterval> {
    list.iter()
        .map(|&(start, end)| TimeInterval {
            start_at: SchedTime(start),
            end_at: SchedTime(end),
        })
        .collect()
}

#[test]
fn a_calendar_is_cut_to_the_horizon_and_starts_at_zero() {
    let calendar = PreExpandedCalendar {
        calendar_id: sched_core::ExtKey("day shift".into()),
        intervals: spans(&[(0, 10), (20, 30), (40, 50), (60, 70)]),
        weekly_open_s: 40,
    };
    let cut = |now, seconds, closed: Option<i64>| {
        let horizon = Horizon::new(SchedTime(now), seconds).unwrap();
        horizon
            .calendar(&calendar, closed.map(SchedTime))
            .unwrap()
            .intervals
    };
    assert_eq!(cut(0, 100, None), calendar.intervals);
    assert_eq!(cut(10, 40, None), spans(&[(10, 20), (30, 40)]));
    assert_eq!(cut(25, 20, None), spans(&[(0, 5), (15, 20)]));
    assert_eq!(cut(30, 10, None), []);
    // A running operation or a repair closes the station.
    assert_eq!(cut(25, 20, Some(42)), spans(&[(17, 20)]));
    assert_eq!(cut(25, 20, Some(3)), cut(25, 20, None));
    assert_eq!(cut(25, 20, Some(45)), []);
    assert_eq!(cut(25, 20, Some(1_000)), []);
    // The normal week does not change with the days or with a repair.
    let horizon = Horizon::new(SchedTime(25), 20).unwrap();
    for closed in [None, Some(SchedTime(1_000))] {
        let cut = horizon.calendar(&calendar, closed).unwrap();
        assert_eq!(cut.weekly_open_s, 40);
    }
}

#[test]
fn site_and_local_days_cover_now_and_the_horizon() {
    let clock = clock(5, &[]);
    let table = SiteDayTable {
        id: sched_core::ExtKey("site".into()),
        working_days: [0, 1, 3, 4]
            .map(|day| SiteWorkingDay {
                day_start_at: midnight(day),
                day_end_at: midnight(day + 1),
                cutoff_at: SchedTime(midnight(day).0 + 60),
            })
            .to_vec(),
    };
    let two_days = u64::try_from(2 * DAY_S).unwrap();
    let horizon = Horizon::new(midnight(1), two_days).unwrap();
    let days = horizon.site_days(&table).unwrap().working_days;
    let starts: Vec<_> = days
        .iter()
        .map(|day| (day.day_start_at.0, day.cutoff_at.0))
        .collect();
    // The horizon ends at the start of day 3, so that day is still in the table.
    assert_eq!(starts, [(0, 60), (2 * DAY_S, 2 * DAY_S + 60)]);
    let local = horizon.local_days(&clock).unwrap();
    assert_eq!(local.len(), 3);
    assert_eq!((local[0].start_at.0, local[2].end_at.0), (0, 3 * DAY_S));

    // Within a day, the table keeps the day that contains the instant.
    let inside = Horizon::new(SchedTime(DAY_S + 7), 10).unwrap();
    assert_eq!(
        inside.site_days(&table).unwrap().working_days[0]
            .day_start_at
            .0,
        -7
    );
    assert_eq!(inside.local_days(&clock).unwrap()[0].start_at.0, -7);

    let past = Horizon::new(midnight(3), two_days).unwrap();
    assert!(past.local_days(&clock).unwrap_err().is_outside_clock());
}

#[test]
fn a_horizon_converts_both_ways_and_rejects_other_lengths() {
    let horizon = Horizon::new(SchedTime(100), 50).unwrap();
    assert_eq!(horizon.end_at(), SchedTime(150));
    assert_eq!(horizon.relative(SchedTime(130)).unwrap(), SchedTime(30));
    assert_eq!(horizon.absolute(SchedTime(30)).unwrap(), SchedTime(130));
    assert!(
        horizon
            .absolute(SchedTime(i64::MAX))
            .unwrap_err()
            .is_outside_clock()
    );
    assert!(
        Horizon::new(SchedTime(0), 0)
            .unwrap_err()
            .is_outside_clock()
    );
    assert!(
        Horizon::new(SchedTime(1), u64::MAX)
            .unwrap_err()
            .is_outside_clock()
    );
}
