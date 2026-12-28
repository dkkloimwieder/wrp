//! Tests of the ranks that the rule latest_start gives.

use proptest::prelude::RngExt;
use proptest::test_runner::{RngAlgorithm, TestRng};
use rust_decimal::Decimal;

use super::pick_order;
use crate::fixture::{SnapshotBuilder, operation};
use crate::validate::validate;
use crate::{
    Direction, ExceptionType, ExtKey, MaterialConstraintMode, NodeKey, OpKey, PriorityPolicy,
    ResourceSelector, RunDuration, SchedError, SchedTime, SchedulingSnapshot, crp, schedule,
};

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
const HORIZON_DAYS: i64 = 180;
/// Monday to Friday, 06:00 to 22:00.
const TWO_SHIFTS: u32 = 80 * 3600;
const ALWAYS: u32 = 7 * 24 * 3600;

// Day 0 is a Monday. All times count from midnight of the day of the schedule.
fn shop(today: i64) -> (SnapshotBuilder, ExtKey) {
    let mut b = SnapshotBuilder::default();
    b.config(
        Direction::Forward,
        MaterialConstraintMode::On,
        HORIZON_DAYS * DAY,
    );
    let open: Vec<_> = (0..HORIZON_DAYS)
        .filter(|day| (today + day) % 7 < 5)
        .map(|day| (day * DAY + 6 * HOUR, day * DAY + 22 * HOUR))
        .collect();
    let shifts = b.calendar("two shifts", &open);
    b.normal_week(&shifts, TWO_SHIFTS);
    let station = b.resource("station", &shifts);
    (b, station)
}

fn seconds(hours: i64) -> RunDuration {
    RunDuration::FixedSeconds((hours * HOUR).unsigned_abs())
}

// One operation for each station and its hours, with the line numbers 1, 2 and so on.
fn job(b: &mut SnapshotBuilder, name: &str, due_at: i64, steps: &[(&ExtKey, i64)]) {
    let operations = (1..).zip(steps).map(|(line, &(station, hours))| {
        let station = ResourceSelector::Specific(station.clone());
        operation(&line.to_string(), line, station, seconds(hours))
    });
    b.order(name, due_at, operations);
}

// Order and line of each operation, the first pick first.
fn ranks(s: &SchedulingSnapshot, policy: PriorityPolicy) -> Result<Vec<String>, SchedError> {
    let view = validate(s)?;
    let picks = pick_order(&view, policy, &[])?
        .into_iter()
        .filter_map(|p| match p {
            super::Pick::Work(k) => Some(k),
            super::Pick::Sale(..) => None,
        });
    Ok(picks
        .map(|node| match node {
            NodeKey::Operation(key) => {
                let order = view.orders[&key.order_ref];
                format!("{}{}", order.durable_key, key.op_id.0)
            }
            NodeKey::Transfer(id) => format!("{id:?}"),
        })
        .collect())
}

fn latest(b: SnapshotBuilder) -> Result<Vec<String>, SchedError> {
    ranks(&b.build(), PriorityPolicy::LatestStart)
}

// Order that starts first in a complete schedule.
fn starts_first(
    s: &SchedulingSnapshot,
    policy: PriorityPolicy,
) -> Result<Option<String>, SchedError> {
    let mut s = s.clone();
    s.config.capacity_mode = crate::CapacityMode::Finite;
    s.config.priority_policy = policy;
    let r = schedule(&s)?;
    let first = r
        .operations
        .iter()
        .filter(|op| op.scheduled_start_at.is_some())
        .min_by_key(|op| op.scheduled_start_at);
    Ok(first.and_then(|op| {
        let order = s.orders.iter().find(|o| o.order_ref == op.op_key.order_ref);
        order.map(|o| o.durable_key.clone())
    }))
}

#[test]
fn row_11_two_waiting_jobs_keep_their_order_over_30_days() -> Result<(), SchedError> {
    use PriorityPolicy::{CriticalRatio, DueDate, LatestStart};
    for today in 0..30 {
        let (mut b, station) = shop(today);
        job(&mut b, "A", (40 - today) * DAY, &[(&station, 200)]);
        job(&mut b, "B", (30 - today) * DAY, &[(&station, 20)]);
        let s = b.build();
        // Latest start A = 40 - 17.5 = 22.5 and B = 30 - 1.75 = 28.25.
        // The ratio of B gets smaller than that of A on the last day.
        let by_ratio = if today < 29 { "A" } else { "B" };
        for (policy, first) in [
            (LatestStart, "A"),
            (CriticalRatio, by_ratio),
            (DueDate, "B"),
        ] {
            let picks = ranks(&s, policy)?;
            assert_eq!(picks[0], format!("{first}1"), "{policy:?} on day {today}");
            let started = starts_first(&s, policy)?;
            assert_eq!(started.as_deref(), Some(first), "{policy:?} on day {today}");
        }
    }
    Ok(())
}

#[test]
fn a_late_job_with_more_work_goes_first() -> Result<(), SchedError> {
    use PriorityPolicy::{CriticalRatio, DueDate, LatestStart};
    let late = [(LatestStart, "Z1"), (CriticalRatio, "B1"), (DueDate, "B1")];
    let in_time = [(LatestStart, "Z1"), (CriticalRatio, "Z1"), (DueDate, "B1")];
    for (due, expected) in [(-10, late), (10, in_time)] {
        let (mut b, station) = shop(0);
        job(&mut b, "B", due * DAY, &[(&station, 20)]);
        job(&mut b, "Z", due * DAY, &[(&station, 100)]);
        let s = b.build();
        for (policy, first) in expected {
            assert_eq!(ranks(&s, policy)?[0], first, "{policy:?}, due day {due}");
        }
    }
    Ok(())
}

#[test]
fn a_later_operation_uses_the_week_of_its_own_station() -> Result<(), SchedError> {
    // A = 40 - (210 + 48) / 24 = 29.25 or 40 - (210 + 100.8) / 24 = 27.05. B = 28.25.
    for (week, expected) in [
        (ALWAYS, ["B1", "A1", "A2"]),
        (TWO_SHIFTS, ["A1", "B1", "A2"]),
    ] {
        let (mut b, station) = shop(0);
        let other = b.calendar("other", &[(0, HORIZON_DAYS * DAY)]);
        b.normal_week(&other, week);
        let second = b.resource("second", &other);
        job(&mut b, "A", 40 * DAY, &[(&station, 100), (&second, 48)]);
        job(&mut b, "B", 30 * DAY, &[(&station, 20)]);
        assert_eq!(latest(b)?, expected);
    }
    Ok(())
}

// Elapsed time of the only operation in the snapshot.
fn elapsed(s: &SchedulingSnapshot) -> Result<u64, SchedError> {
    let order = &s.orders[0];
    let key = OpKey {
        order_ref: order.order_ref.clone(),
        op_id: order.operations[0].op_id.clone(),
    };
    crp::elapsed_work_s(&validate(s)?, &key)
}

#[test]
fn the_fastest_station_with_normal_hours_counts() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    let mut stations = Vec::new();
    for (name, week) in [("a", TWO_SHIFTS), ("b", ALWAYS), ("c", 0)] {
        // Station c is open in the horizon, but only for overtime.
        let hours = b.calendar(name, &[(0, DAY)]);
        b.normal_week(&hours, week);
        stations.push(b.resource(name, &hours));
    }
    let group = b.group("group", &stations);
    let mut work = operation("work", 1, group, RunDuration::RatePerHour(Decimal::ONE));
    work.remaining_qty = Decimal::from(100);
    b.order("job", DAY, [work]);
    let mut s = b.build();
    s.resources[2].efficiency_factor = Decimal::from(10);
    assert_eq!(elapsed(&s)?, 360_000);
    s.resources[1].efficiency_factor = Decimal::new(5, 1);
    // Station a needs 756,000 s.
    assert_eq!(elapsed(&s)?, 720_000);
    s.resource_groups[0].member_resource_ids.reverse();
    assert_eq!(elapsed(&s)?, 720_000);

    // Nobody has normal hours. The first station by key gives the work, not stretched.
    for calendar in &mut s.calendars {
        calendar.weekly_open_s = 0;
    }
    s.resources[0].efficiency_factor = Decimal::from(2);
    assert_eq!(elapsed(&s)?, 180_000);
    s.resource_groups[0].member_resource_ids.clear();
    assert_eq!(elapsed(&s)?, 360_000);
    Ok(())
}

#[test]
fn a_station_that_cannot_hold_the_run_does_not_count() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    let shut = b.calendar("shut", &[]);
    b.normal_week(&shut, ALWAYS);
    let open = b.calendar("open", &[(0, DAY)]);
    b.normal_week(&open, ALWAYS);
    let good = b.resource("a", &open);
    let slow = b.resource("b", &shut);
    let group = b.group("group", &[slow, good]);
    let mut work = operation("work", 1, group, RunDuration::RatePerHour(Decimal::ONE));
    work.remaining_qty = Decimal::from(u64::MAX / 3600);
    b.order("job", DAY, [work]);
    let mut s = b.build();
    let seconds = elapsed(&s)?;
    // At half speed the seconds exceed u64.
    s.resources[1].efficiency_factor = Decimal::new(5, 1);
    assert_eq!(elapsed(&s)?, seconds);
    Ok(())
}

#[test]
fn setup_and_run_round_up_once() -> Result<(), SchedError> {
    for (setup, run, expected) in [(0, 1, 3), (1, 0, 3), (1, 1, 5), (0, 72_000, 151_200)] {
        let (mut b, station) = shop(0);
        let station = ResourceSelector::Specific(station);
        let mut work = operation("work", 1, station, RunDuration::FixedSeconds(run));
        work.base_setup_s = setup;
        b.order("job", DAY, [work]);
        assert_eq!(elapsed(&b.build())?, expected, "setup {setup}, run {run}");
    }
    Ok(())
}

#[test]
fn equal_values_use_the_due_time_and_then_the_key() -> Result<(), SchedError> {
    let (mut b, station) = shop(0);
    // Both have day 20. Job B is due first.
    job(&mut b, "A", 27 * DAY, &[(&station, 80)]);
    job(&mut b, "B", 21 * DAY + 18 * HOUR, &[(&station, 20)]);
    job(&mut b, "D", 60 * DAY, &[(&station, 20)]);
    job(&mut b, "C", 60 * DAY, &[(&station, 20)]);
    let mut s = b.build();
    let expected = ["B1", "A1", "C1", "D1"];
    assert_eq!(ranks(&s, PriorityPolicy::LatestStart)?, expected);
    s.orders.reverse();
    assert_eq!(ranks(&s, PriorityPolicy::LatestStart)?, expected);
    Ok(())
}

#[test]
fn only_the_normal_week_counts() -> Result<(), SchedError> {
    let (mut b, station) = shop(0);
    let other = b.calendar("other", &[(0, HORIZON_DAYS * DAY)]);
    b.normal_week(&other, ALWAYS);
    let second = b.resource("second", &other);
    job(&mut b, "A", 40 * DAY, &[(&station, 200)]);
    job(&mut b, "B", 30 * DAY, &[(&station, 20)]);
    job(&mut b, "C", 31 * DAY, &[(&second, 60)]);
    let mut s = b.build();
    let expected = ["A1", "B1", "C1"];
    assert_eq!(ranks(&s, PriorityPolicy::LatestStart)?, expected);

    let normal = s.calendars[0].intervals.clone();
    // Closed in the first week, then overtime at night, then closed for ever.
    s.calendars[0].intervals.drain(..5);
    assert_eq!(ranks(&s, PriorityPolicy::LatestStart)?, expected);
    s.calendars[0].intervals = normal;
    for span in &mut s.calendars[0].intervals {
        span.end_at = SchedTime(span.end_at.0 + 2 * HOUR);
    }
    assert_eq!(ranks(&s, PriorityPolicy::LatestStart)?, expected);
    s.calendars[0].intervals.clear();
    assert_eq!(ranks(&s, PriorityPolicy::LatestStart)?, expected);

    // The normal week does change them. A = 40 - 200 / 24 = 31.67.
    s.calendars[0].weekly_open_s = ALWAYS;
    let changed = ranks(&s, PriorityPolicy::LatestStart)?;
    assert_eq!(changed, ["C1", "B1", "A1"]);
    Ok(())
}

#[test]
fn an_order_without_a_due_time_goes_last_on_every_day() -> Result<(), SchedError> {
    use PriorityPolicy::{CriticalRatio, DueDate, LatestStart, PriorityDueDate};
    for today in 0..30 {
        let (mut b, station) = shop(today);
        // The due time is the end of the horizon, so it moves with each day.
        let end = HORIZON_DAYS * DAY;
        job(&mut b, "U", end, &[(&station, 1600)]);
        job(&mut b, "V", end, &[(&station, 20)]);
        job(&mut b, "W", end, &[(&station, 100)]);
        // Latest start 45 - 1.75 = 43.25.
        job(&mut b, "B", (45 - today) * DAY, &[(&station, 20)]);
        let mut s = b.build();
        // As a due time, day 180 gives U the latest start 40 on day 0 and 44 on day 4.
        let first = if today < 4 { "U1" } else { "B1" };
        assert_eq!(ranks(&s, LatestStart)?[0], first, "day {today}");

        let others = [DueDate, PriorityDueDate, CriticalRatio];
        let before: Result<Vec<_>, _> = others.iter().map(|rule| ranks(&s, *rule)).collect();
        for order in &mut s.orders[..3] {
            order.without_due_time = true;
        }
        let picks = ranks(&s, LatestStart)?;
        assert_eq!(picks, ["B1", "U1", "W1", "V1"], "day {today}");
        let after: Result<Vec<_>, _> = others.iter().map(|rule| ranks(&s, *rule)).collect();
        assert_eq!(
            after?, before?,
            "another rule reads the flag on day {today}"
        );
    }
    Ok(())
}

#[test]
fn an_old_snapshot_has_neither_field() -> Result<(), Box<dyn std::error::Error>> {
    let (mut b, station) = shop(0);
    job(&mut b, "A", DAY, &[(&station, 1)]);
    let mut s = b.build();
    let mut text = serde_json::to_value(&s)?;
    let order = text["orders"][0].as_object().ok_or("no order")?;
    assert!(!order.contains_key("without_due_time"));
    let calendar = text["calendars"][0].as_object_mut().ok_or("no calendar")?;
    assert!(calendar.remove("weekly_open_s").is_some());
    s.calendars[0].weekly_open_s = 0;
    assert_eq!(serde_json::from_value::<SchedulingSnapshot>(text)?, s);
    s.orders[0].without_due_time = true;
    let text = serde_json::to_string(&s)?;
    assert_eq!(serde_json::from_str::<SchedulingSnapshot>(&text)?, s);
    Ok(())
}

#[test]
fn work_without_time_has_the_same_rank_rule() -> Result<(), SchedError> {
    let (mut b, station) = shop(0);
    job(&mut b, "A", -DAY, &[(&station, 200)]);
    job(&mut b, "B", 90 * DAY, &[(&station, 0)]);
    assert_eq!(latest(b)?, ["A1", "B1"]);
    Ok(())
}

#[test]
fn very_large_work_does_not_overflow() -> Result<(), SchedError> {
    let (mut b, station) = shop(0);
    let huge = |line| {
        let station = ResourceSelector::Specific(station.clone());
        let run = RunDuration::FixedSeconds(u64::MAX);
        let mut op = operation(&format!("{line}"), line, station, run);
        op.base_setup_s = u64::MAX;
        op
    };
    b.order("A", i64::MAX, [huge(1), huge(2)]);
    b.order("B", i64::MIN, [huge(1), huge(2)]);
    job(&mut b, "C", 0, &[(&station, 1)]);
    b.finite(PriorityPolicy::LatestStart);
    let s = b.build();
    let expected = ["B1", "B2", "A1", "A2", "C1"];
    assert_eq!(ranks(&s, PriorityPolicy::LatestStart)?, expected);
    let r = schedule(&s)?;
    for (op, reason) in r.operations.iter().zip([
        Some(ExceptionType::NoFitInHorizon),
        Some(ExceptionType::PredecessorUnscheduled),
        Some(ExceptionType::NoFitInHorizon),
        Some(ExceptionType::PredecessorUnscheduled),
    ]) {
        assert_eq!(op.status_reason, reason, "{:?}", op.op_key);
        assert_eq!(op.scheduled_start_at, None);
    }
    assert!(r.operations[4].scheduled_start_at.is_some());
    Ok(())
}

// The same plant and jobs on a later day. Quantities, routes and shifts stay equal.
fn random_day(case: u32, today: i64) -> SchedulingSnapshot {
    let mut seed = [0; 32];
    seed[..4].copy_from_slice(&case.to_le_bytes());
    let mut rng = TestRng::from_seed(RngAlgorithm::ChaCha, &seed);
    let mut b = SnapshotBuilder::default();
    b.config(
        Direction::Forward,
        MaterialConstraintMode::Off,
        HORIZON_DAYS * DAY,
    );
    let mut stations = Vec::new();
    for name in ["a", "b", "c", "d"] {
        let (days, hours) = (rng.random_range(0..=7), rng.random_range(1..=24));
        let open: Vec<_> = (0..HORIZON_DAYS)
            .filter(|day| (today + day) % 7 < days)
            .map(|day| (day * DAY, day * DAY + hours * HOUR))
            .collect();
        let shifts = b.calendar(name, &open);
        let week =
            u32::try_from(days * hours * HOUR).unwrap_or_else(|e| unreachable!("a week fits: {e}"));
        b.normal_week(&shifts, week);
        stations.push(b.resource(name, &shifts));
    }
    let mut selectors: Vec<_> = stations
        .iter()
        .map(|id| ResourceSelector::Specific(id.clone()))
        .collect();
    selectors.push(b.group("pair", &stations[..2]));
    selectors.push(b.group("all", &stations));
    for name in ["J", "K", "L", "M", "N", "O"] {
        let steps: Vec<_> = (1..=rng.random_range(1..=4))
            .map(|line| {
                let selector = selectors[rng.random_range(0..selectors.len())].clone();
                let rate = RunDuration::RatePerHour(Decimal::from(rng.random_range(1..=20)));
                let mut op = operation(&line.to_string(), line, selector, rate);
                op.remaining_qty = Decimal::from(rng.random_range(0..=900));
                op.base_setup_s = rng.random_range(0..=7200);
                op
            })
            .collect();
        let due_at = rng.random_range(-20 * DAY..=60 * DAY);
        b.order(name, due_at - today * DAY, steps);
    }
    let mut s = b.build();
    for resource in &mut s.resources {
        resource.efficiency_factor = Decimal::new(rng.random_range(5..=20), 1);
    }
    for order in &mut s.orders {
        if rng.random_range(0..4) == 0 {
            order.due_at = s.config.horizon_end_at;
            order.without_due_time = true;
        }
    }
    s
}

#[test]
fn days_that_pass_never_change_the_ranks_of_random_jobs() -> Result<(), SchedError> {
    let mut changed_by_ratio = 0;
    for case in 0..200 {
        let first = random_day(case, 0);
        let expected = ranks(&first, PriorityPolicy::LatestStart)?;
        for today in [1, 6, 17, 60] {
            let mut later = random_day(case, today);
            later.orders.reverse();
            later.resources.reverse();
            for group in &mut later.resource_groups {
                group.member_resource_ids.reverse();
            }
            let later_ranks = ranks(&later, PriorityPolicy::LatestStart)?;
            assert_eq!(later_ranks, expected, "case {case}, day {today}");
            let ratio = PriorityPolicy::CriticalRatio;
            if ranks(&later, ratio)? != ranks(&first, ratio)? {
                changed_by_ratio += 1;
            }
        }
    }
    assert!(changed_by_ratio > 100, "{changed_by_ratio} of 800 changed");
    Ok(())
}
