//! Small scheduler steps of the owner, each one with a table calculated by hand.
//!
//! The press and the bench are open from 08:00 to 16:00 on every day. A wheel takes one hour and a
//! bike two hours.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use rust_decimal::Decimal;
use sched_core::{
    Direction, MaterialConstraintMode, NodeKey, PriorityPolicy, ResourceSelector, RunDuration,
    SchedTime, SchedulingSnapshot,
    fixture::{SnapshotBuilder, op_key, operation},
    schedule,
    shared::Pool,
    verify_schedule,
};

const HOUR: i64 = 3_600;
const DAY: i64 = 24 * HOUR;

/// Returns the seconds of an hour if the schedule begins at midnight of the day `now`.
fn at(now: i64, day: i64, hour: i64) -> i64 {
    (day - now) * DAY + hour * HOUR
}

/// Two jobs on one station with their units, their hours for one unit and their due days.
fn two_jobs(now: i64, units: i64, hours: i64, due: [i64; 2]) -> (SchedulingSnapshot, [NodeKey; 2]) {
    let mut b = SnapshotBuilder::default();
    b.config(Direction::Forward, MaterialConstraintMode::On, 7 * DAY);
    b.finite(PriorityPolicy::DueDate);
    let open = b.daily_shifts("open", 7, &[(8 * HOUR, 16 * HOUR)]).unwrap();
    let station = b.resource("station", &open);
    let mut n = 0;
    let jobs = due.map(|day| {
        n += 1;
        let station = ResourceSelector::Specific(station.clone());
        let run = RunDuration::RatePerHour(Decimal::ONE / Decimal::from(hours));
        let mut step = operation("make", 1, station, run);
        step.remaining_qty = units.into();
        let order = b.order(&format!("job {n}"), at(now, day, 0), [step]);
        NodeKey::Operation(op_key(&order, "make"))
    });
    (b.build(), jobs)
}

/// Compares the start and the end of job 1 and of job 2.
#[track_caller]
fn check(s: &SchedulingSnapshot, expected: [(i64, i64); 2]) {
    let result = schedule(s).unwrap();
    verify_schedule(s, &result).unwrap();
    let rows: Vec<_> = result
        .operations
        .iter()
        .map(|o| {
            println!(
                "{:?} {:?} {:?}",
                o.op_key.order_ref, o.scheduled_start_at, o.scheduled_end_at
            );
            (
                o.scheduled_start_at.unwrap().0,
                o.scheduled_end_at.unwrap().0,
            )
        })
        .collect();
    assert_eq!(rows, expected);
}

#[test]
fn step_10_the_earlier_due_day_goes_first_on_one_press() {
    let (s, _) = two_jobs(8, 8, 1, [10, 9]);
    check(
        &s,
        [(at(8, 9, 8), at(8, 9, 16)), (at(8, 8, 8), at(8, 8, 16))],
    );
}

#[test]
fn step_11_the_urgent_job_takes_the_wheels_in_stock() {
    let (mut s, jobs) = two_jobs(9, 4, 2, [12, 10]);
    let mut wheels = Pool::new("wheel");
    wheels.receipt("stock", 8.into(), SchedTime(0), None);
    wheels.receipt("wheel job", 8.into(), SchedTime(at(9, 11, 0)), None);
    let mut frames = Pool::new("frame");
    frames.receipt("stock", 8.into(), SchedTime(0), None);
    for job in jobs {
        wheels.need(job.clone(), 8.into());
        frames.need(job, 4.into());
    }
    s.pools = vec![wheels, frames];
    check(
        &s,
        [(at(9, 11, 8), at(9, 11, 16)), (at(9, 9, 8), at(9, 9, 16))],
    );
}

#[test]
fn step_20_a_missing_part_blocks_only_the_second_step() {
    let (mut s, _) = two_jobs(0, 1, 4, [1, 2]);
    let mut finish = s.orders[0].operations[0].clone();
    finish.op_id = sched_core::ExtKey("finish".into());
    finish.durable_key = "finish".into();
    finish.line_number = 2;
    finish.material_status = sched_core::MaterialStatus::UnknownBlocked;
    s.orders[0].operations.push(finish);
    let result = schedule(&s).unwrap();
    verify_schedule(&s, &result).unwrap();
    let slots: Vec<_> = result
        .operations
        .iter()
        .map(|op| op.scheduled_start_at.zip(op.scheduled_end_at))
        .collect();
    let slot = |h| Some((SchedTime(h * HOUR), SchedTime((h + 4) * HOUR)));
    assert_eq!(slots, [slot(8), None, slot(12)]);
}
