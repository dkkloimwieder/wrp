//! Milestone 2 dispatch, pins and independent verifier regressions.
mod common;

use common::{checked, keys::check_shuffle_and_replacement};
use rust_decimal::Decimal;
use sched_core::fixture::{SnapshotBuilder, frozen, in_progress, op_key, operation};
use sched_core::{
    BookingPhase::{self, Run, Setup},
    CapacityMode::{Finite, Infinite},
    Direction,
    DispatchPolicy::{self, CriticalRatio, Edd, PriorityEdd},
    EdgeLag,
    ExceptionType::{
        self, CapacityConstrained, CapacityOverload, InsufficientLeadTime, LateFinish,
        MaterialDelayed, MaterialUnavailable, NoQualifiedResource, OverdueStart, PinnedLate,
        PinnedMaterialViolation, PinnedOverlap, PinnedPrecedenceViolation, PredecessorDelayed,
        PredecessorUnscheduled, UnschedulableWindow,
    },
    ExtKey, LoadTarget,
    MaterialConstraintMode::{Off, On},
    MaterialStatus, OpKey,
    OperationScheduleStatus::{self, Pinned, Scheduled, Unscheduled},
    OrderRef, PinnedState, ResourceBooking, ResourceLoadBucket, ResourceSelector, RunDuration,
    SchedError, SchedException, SchedOperation, SchedTime, SchedulingResult, SchedulingSnapshot,
    schedule, verify_schedule,
};

fn id(name: &str) -> ExtKey {
    ExtKey(name.into())
}

fn resource(name: &str) -> LoadTarget {
    LoadTarget::Resource(id(name))
}

fn machine(name: &str) -> ResourceSelector {
    ResourceSelector::Specific(id(name))
}

fn shop(policy: DispatchPolicy) -> SnapshotBuilder {
    let mut b = SnapshotBuilder::default();
    b.config(Direction::Forward, Off, 20);
    b.finite(policy);
    let cal = b.calendar("open", &[(0, 20)]);
    b.resource("M", &cal);
    b
}

fn work(name: &str, seconds: u64) -> SchedOperation {
    operation(name, 1, machine("M"), RunDuration::FixedSeconds(seconds))
}

// Each order has one operation of the same name.
fn key(name: &str) -> OpKey {
    op_key(&OrderRef::WhatIf(id(name)), name)
}

fn pin(name: &str, start: i64, end: i64) -> SchedOperation {
    let mut op = work(name, 1);
    op.pin = Some(frozen(&id("M"), &[(Run, start, end)]));
    op
}

type Outcome<'a> = (
    &'a str,
    OperationScheduleStatus,
    Option<(i64, i64)>,
    u64,
    Option<ExceptionType>,
);
type Report<'a> = (
    ExceptionType,
    Option<&'a str>,
    Option<LoadTarget>,
    Option<i64>,
);

fn assert_plan(result: &SchedulingResult, rows: &[Outcome<'_>], reports: &[Report<'_>]) {
    assert_eq!(result.operations.len(), rows.len());
    for (op, &(name, status, window, late, reason)) in result.operations.iter().zip(rows) {
        assert_eq!(op.op_key, key(name));
        assert_eq!(
            (
                op.status,
                op.scheduled_start_s,
                op.scheduled_end_s,
                op.tardiness_seconds,
                op.blocking_reason
            ),
            (
                status,
                window.map(|w| SchedTime(w.0)),
                window.map(|w| SchedTime(w.1)),
                late,
                reason
            ),
            "{name}"
        );
    }
    assert_eq!(
        result.exceptions.len(),
        reports.len(),
        "{:?}",
        result.exceptions
    );
    for (e, (kind, name, target, time)) in result.exceptions.iter().zip(reports) {
        assert_eq!(e.exception_type, *kind);
        assert_eq!(e.op_key, name.map(key));
        assert_eq!(e.order_ref, name.map(|n| key(n).order_ref));
        assert_eq!(&e.target, target);
        assert_eq!(e.timestamp_s, time.map(SchedTime));
    }
}

fn assert_bookings(result: &SchedulingResult, segments: &[(&str, &str, BookingPhase, i64, i64)]) {
    let expected: Vec<_> = segments
        .iter()
        .map(|&(name, m, phase, start, end)| ResourceBooking {
            op_key: key(name),
            target: resource(m),
            phase,
            start_s: SchedTime(start),
            end_s: SchedTime(end),
            quantity: 1,
            req_line_number: 1,
        })
        .collect();
    assert_eq!(result.bookings, expected);
}

fn policies(policy: DispatchPolicy) -> SchedulingSnapshot {
    let mut b = shop(policy);
    b.order("A", 10, [work("A", 6)]);
    b.order("B", 8, [work("B", 4)]);
    let mut s = b.build();
    s.orders[0].priority = 5;
    s.orders[1].priority = 9;
    s
}

#[test]
fn edd_picks_the_earlier_due_date() -> Result<(), SchedError> {
    let r = checked(&policies(Edd))?;
    assert_plan(
        &r,
        &[
            ("A", Scheduled, Some((4, 10)), 0, None),
            ("B", Scheduled, Some((0, 4)), 0, None),
        ],
        &[],
    );
    assert_bookings(&r, &[("A", "M", Run, 4, 10), ("B", "M", Run, 0, 4)]);
    Ok(())
}

#[test]
fn priority_and_critical_ratio_delay_b_by_two_seconds() -> Result<(), SchedError> {
    // 5 < 9 and 10/6 < 8/4. B alone would finish at 4, before its due time of 8.
    for policy in [PriorityEdd, CriticalRatio] {
        let r = checked(&policies(policy))?;
        assert_plan(
            &r,
            &[
                ("A", Scheduled, Some((0, 6)), 0, None),
                ("B", Scheduled, Some((6, 10)), 2, Some(CapacityConstrained)),
            ],
            &[
                (CapacityConstrained, Some("B"), None, Some(10)),
                (LateFinish, Some("B"), None, Some(10)),
            ],
        );
        assert_bookings(&r, &[("A", "M", Run, 0, 6), ("B", "M", Run, 6, 10)]);
    }
    Ok(())
}

#[test]
fn critical_ratio_counts_setup_and_later_operations() -> Result<(), SchedError> {
    let mut b = shop(CriticalRatio);
    let mut first = work("cut", 1);
    first.base_setup_seconds = 2;
    let mut second = work("finish", 7);
    second.line_number = 2;
    let a = b.order("A", 18, [first, second]);
    b.order("B", 10, [work("B", 5)]);
    let mut s = b.build();
    s.orders[0].priority = 9;
    s.orders[1].priority = 5;
    // A wins at 18/(2+1+7) < 10/5 despite B's earlier due date and priority.
    // After cutting, B wins at 10/5 < 18/7.
    let r = checked(&s)?;
    assert!(r.exceptions.is_empty());
    let rows: Vec<_> = r
        .operations
        .iter()
        .map(|op| {
            assert_eq!(
                (op.status, op.tardiness_seconds, op.blocking_reason),
                (Scheduled, 0, None)
            );
            (op.op_key.clone(), op.scheduled_start_s, op.scheduled_end_s)
        })
        .collect();
    assert_eq!(
        rows,
        [
            (op_key(&a, "cut"), Some(SchedTime(0)), Some(SchedTime(3))),
            (
                op_key(&a, "finish"),
                Some(SchedTime(8)),
                Some(SchedTime(15))
            ),
            (key("B"), Some(SchedTime(3)), Some(SchedTime(8))),
        ]
    );
    let bookings: Vec<_> = r
        .bookings
        .iter()
        .map(|b| {
            assert_eq!(b.target, resource("M"));
            (b.op_key.op_id.0.as_str(), b.phase, b.start_s.0, b.end_s.0)
        })
        .collect();
    assert_eq!(
        bookings,
        [
            ("cut", Setup, 0, 2),
            ("cut", Run, 2, 3),
            ("finish", Run, 8, 15),
            ("B", Run, 3, 8)
        ]
    );
    Ok(())
}

#[test]
fn gap_before_a_pin_must_fit_the_whole_operation() -> Result<(), SchedError> {
    for (duration, split, start, end) in [(4, true, 0, 4), (6, false, 9, 15), (6, true, 9, 15)] {
        let mut b = shop(Edd);
        let mut a = work("A", duration);
        a.run_interruptible = split;
        b.order("A", 20, [a]);
        b.order("P", 20, [pin("P", 5, 9)]);
        let r = checked(&b.build())?;
        assert_plan(
            &r,
            &[
                ("A", Scheduled, Some((start, end)), 0, None),
                ("P", Pinned, Some((5, 9)), 0, None),
            ],
            &[],
        );
        assert_bookings(&r, &[("A", "M", Run, start, end), ("P", "M", Run, 5, 9)]);
    }
    Ok(())
}

#[test]
fn frozen_pin_holds_open_time_between_setup_and_run() -> Result<(), SchedError> {
    let mut b = shop(Edd);
    let mut p = work("P", 3);
    p.pin = Some(frozen(&id("M"), &[(Setup, 0, 2), (Run, 5, 8)]));
    b.order("P", 20, [p]);
    b.order("A", 20, [work("A", 3)]);
    let r = checked(&b.build())?;
    assert_plan(
        &r,
        &[
            ("A", Scheduled, Some((8, 11)), 0, None),
            ("P", Pinned, Some((0, 8)), 0, None),
        ],
        &[],
    );
    assert_bookings(
        &r,
        &[
            ("A", "M", Run, 8, 11),
            ("P", "M", Setup, 0, 2),
            ("P", "M", Run, 5, 8),
        ],
    );
    Ok(())
}

#[test]
fn zero_work_releases_urgent_successor_before_next_pick() -> Result<(), SchedError> {
    let mut b = shop(Edd);
    b.order("B", 10, [work("B", 4)]);
    b.order("Z", 20, [work("Z", 0)]);
    b.order("A", 3, [work("A", 3)]);
    b.edge(key("Z"), key("A"), EdgeLag::WallSeconds(0));
    // Z is due after B. A can win only if Z is processed before dispatch.
    let r = checked(&b.build())?;
    assert_plan(
        &r,
        &[
            ("A", Scheduled, Some((0, 3)), 0, None),
            ("B", Scheduled, Some((3, 7)), 0, None),
            ("Z", Scheduled, Some((0, 0)), 0, None),
        ],
        &[],
    );
    assert_bookings(&r, &[("A", "M", Run, 0, 3), ("B", "M", Run, 3, 7)]);
    Ok(())
}

fn pool_shop() -> (SnapshotBuilder, ResourceSelector) {
    let mut b = shop(Edd);
    let n = b.resource("N", &id("open"));
    let pool = b.pool("pair", &[n, id("M")]);
    (b, pool)
}

#[test]
fn pool_runs_two_jobs_together_and_reuses_first_member() -> Result<(), SchedError> {
    let (mut b, pool) = pool_shop();
    for name in ["C", "B", "A"] {
        b.order(
            name,
            20,
            [operation(
                name,
                1,
                pool.clone(),
                RunDuration::FixedSeconds(4),
            )],
        );
    }
    b.bucket("shift", 0, 20);
    let r = check_shuffle_and_replacement(b.build(), [10; 32])?;
    assert_plan(
        &r,
        &[
            ("A", Scheduled, Some((0, 4)), 0, None),
            ("B", Scheduled, Some((0, 4)), 0, None),
            ("C", Scheduled, Some((4, 8)), 0, None),
        ],
        &[],
    );
    assert_bookings(
        &r,
        &[
            ("A", "M", Run, 0, 4),
            ("B", "N", Run, 0, 4),
            ("C", "M", Run, 4, 8),
        ],
    );
    assert_eq!(
        r.load_buckets,
        [("M", 8), ("N", 4)].map(|(name, load_seconds)| ResourceLoadBucket {
            target: resource(name),
            bucket_id: id("shift"),
            bucket_start_s: SchedTime(0),
            bucket_end_s: SchedTime(20),
            capacity_seconds: 20,
            load_seconds
        })
    );
    Ok(())
}

#[test]
fn pool_uses_the_chosen_members_efficiency_for_the_whole_job() -> Result<(), SchedError> {
    let (mut b, pool) = pool_shop();
    let mut op = operation("A", 1, pool, RunDuration::RatePerHour(Decimal::from(400)));
    op.base_setup_seconds = 1;
    op.setup_family_id = Some(id("blue"));
    b.order("A", 6, [op]);
    let mut s = b.build();
    s.initial_setup_families.insert(id("N"), id("blue"));
    s.resources[1].efficiency_factor = Decimal::from(2);
    // M needs 9 run seconds. N needs ceil(3600/800) = 5 plus the base setup.
    let r = checked(&s)?;
    assert_plan(&r, &[("A", Scheduled, Some((0, 6)), 0, None)], &[]);
    assert_eq!(
        (r.operations[0].setup_seconds, r.operations[0].run_seconds),
        (1, 5)
    );
    assert_bookings(&r, &[("A", "N", Setup, 0, 1), ("A", "N", Run, 1, 6)]);
    Ok(())
}

#[test]
fn setup_holds_open_shift_tail_until_run() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    b.finite(Edd);
    let cal = b.calendar("split", &[(0, 4), (7, 20)]);
    b.resource("M", &cal);
    let mut a = work("A", 5);
    a.base_setup_seconds = 2;
    a.run_interruptible = false;
    b.order("A", 12, [a]);
    b.order("B", 20, [work("B", 2)]);
    // [2,4) is open but belongs to A until its five-second run fits.
    let s = b.build();
    let mut r = checked(&s)?;
    assert_plan(
        &r,
        &[
            ("A", Scheduled, Some((0, 12)), 0, None),
            ("B", Scheduled, Some((12, 14)), 0, None),
        ],
        &[],
    );
    assert_bookings(
        &r,
        &[
            ("A", "M", Setup, 0, 2),
            ("A", "M", Run, 7, 12),
            ("B", "M", Run, 12, 14),
        ],
    );
    r.operations[1].scheduled_start_s = Some(SchedTime(2));
    r.operations[1].scheduled_end_s = Some(SchedTime(4));
    r.bookings[2].start_s = SchedTime(2);
    r.bookings[2].end_s = SchedTime(4);
    assert!(matches!(verify_schedule(&s, &r), Err(e) if e.is_concurrency_violation()));
    Ok(())
}

fn reject_without(s: &SchedulingSnapshot, r: &SchedulingResult, kind: ExceptionType) {
    let mut removed = false;
    for (i, event) in r.exceptions.iter().enumerate() {
        if event.exception_type != kind {
            continue;
        }
        let mut changed = r.clone();
        changed.exceptions.remove(i);
        let check = verify_schedule(s, &changed);
        if kind == PinnedOverlap && s.config.capacity_mode == Finite {
            assert!(
                matches!(&check, Err(e) if e.is_concurrency_violation()),
                "{kind:?}: {check:?}"
            );
        } else {
            assert!(
                matches!(&check, Err(e) if e.is_missing_exception()),
                "{kind:?}: {check:?}"
            );
        }
        removed = true;
    }
    assert!(removed, "no {kind:?} to remove");
}

#[test]
fn overdue_predecessor_and_unknown_material_cannot_move_a_pin() -> Result<(), SchedError> {
    let mut b = shop(Edd);
    b.config(Direction::Forward, On, 20);
    let n = b.resource("N", &id("open"));
    let mut a = operation(
        "A",
        1,
        ResourceSelector::Specific(n),
        RunDuration::FixedSeconds(6),
    );
    a.prior_planned_start_s = Some(SchedTime(-2));
    b.order("A", 20, [a]);
    let mut p = pin("P", 4, 7);
    p.prior_planned_start_s = Some(SchedTime(-3));
    p.material_status = MaterialStatus::UnknownBlocked;
    b.order("P", 20, [p]);
    b.order("S", 20, [work("S", 2)]);
    b.edge(key("A"), key("P"), EdgeLag::WallSeconds(0));
    b.edge(key("P"), key("S"), EdgeLag::WallSeconds(0));
    // P's fixed start bounds A's latest finish at 4, even with both orders due at 20.
    let s = b.build();
    let r = checked(&s)?;
    assert_plan(
        &r,
        &[
            ("A", Scheduled, Some((0, 6)), 2, Some(InsufficientLeadTime)),
            ("P", Pinned, Some((4, 7)), 0, None),
            ("S", Scheduled, Some((7, 9)), 0, None),
        ],
        &[
            (OverdueStart, Some("A"), None, Some(-2)),
            (InsufficientLeadTime, Some("A"), None, Some(6)),
            (PinnedPrecedenceViolation, Some("P"), None, Some(4)),
            (PinnedMaterialViolation, Some("P"), None, Some(4)),
        ],
    );
    assert_bookings(
        &r,
        &[
            ("A", "N", Run, 0, 6),
            ("P", "M", Run, 4, 7),
            ("S", "M", Run, 7, 9),
        ],
    );
    reject_without(&s, &r, PinnedPrecedenceViolation);
    reject_without(&s, &r, PinnedMaterialViolation);
    Ok(())
}

#[test]
fn a_pin_stops_unscheduled_propagation() -> Result<(), SchedError> {
    let mut b = shop(Edd);
    b.config(Direction::Forward, On, 20);
    let mut a = work("A", 3);
    a.material_status = MaterialStatus::UnknownBlocked;
    b.order("A", 20, [a]);
    let mut p = pin("P", 4, 7);
    p.material_status = MaterialStatus::ReadyAt(SchedTime(5));
    b.order("P", 20, [p]);
    b.order("S", 20, [work("S", 2)]);
    b.edge(key("A"), key("P"), EdgeLag::WallSeconds(0));
    b.edge(key("P"), key("S"), EdgeLag::WallSeconds(1));
    let r = checked(&b.build())?;
    assert_plan(
        &r,
        &[
            ("A", Unscheduled, None, 0, Some(MaterialUnavailable)),
            ("P", Pinned, Some((4, 7)), 0, None),
            ("S", Scheduled, Some((8, 10)), 0, None),
        ],
        &[
            (MaterialUnavailable, Some("A"), None, None),
            (PinnedPrecedenceViolation, Some("P"), None, Some(4)),
            (PinnedMaterialViolation, Some("P"), None, Some(4)),
        ],
    );
    assert_bookings(&r, &[("P", "M", Run, 4, 7), ("S", "M", Run, 8, 10)]);
    Ok(())
}

#[test]
fn overlapping_pins_report_first_nonnegative_overlap_on_both_sides() -> Result<(), SchedError> {
    for mode in [Infinite, Finite] {
        for (start, overlap) in [(-2, 0), (2, 2)] {
            let mut b = shop(Edd);
            b.order("A", 20, [pin("A", -4, 4)]);
            b.order("B", 20, [pin("B", start, 6)]);
            let mut s = b.build();
            s.config.capacity_mode = mode;
            let r = checked(&s)?;
            assert_plan(
                &r,
                &[
                    ("A", Pinned, Some((-4, 4)), 0, None),
                    ("B", Pinned, Some((start, 6)), 0, None),
                ],
                &[
                    (PinnedOverlap, Some("A"), Some(resource("M")), Some(overlap)),
                    (PinnedOverlap, Some("B"), Some(resource("M")), Some(overlap)),
                ],
            );
            assert_bookings(&r, &[("A", "M", Run, -4, 4), ("B", "M", Run, start, 6)]);
            reject_without(&s, &r, PinnedOverlap);
        }
    }
    Ok(())
}

#[test]
fn non_interruptible_remaining_work_crosses_shift_end() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    b.finite(Edd);
    let cal = b.calendar("split", &[(0, 3), (10, 20)]);
    let m = b.resource("M", &cal);
    let mut p = work("P", 5);
    p.run_interruptible = false;
    p.base_setup_seconds = 4;
    // Two setup seconds already done. The run starts at 2 and continues past 3.
    let mut wip = in_progress(&m, -2, 0);
    if let PinnedState::InProgress {
        setup_complete,
        elapsed_setup_seconds,
        ..
    } = &mut wip
    {
        *setup_complete = false;
        *elapsed_setup_seconds = 2;
    }
    p.pin = Some(wip);
    b.order("P", 20, [p]);
    let r = checked(&b.build())?;
    assert_plan(&r, &[("P", Pinned, Some((-2, 7)), 0, None)], &[]);
    assert_eq!(
        (r.operations[0].setup_seconds, r.operations[0].run_seconds),
        (2, 5)
    );
    assert_bookings(&r, &[("P", "M", Setup, 0, 2), ("P", "M", Run, 2, 7)]);
    Ok(())
}

#[test]
fn interruptible_pool_wip_uses_assigned_member_across_a_break() -> Result<(), SchedError> {
    let mut b = shop(Edd);
    let cal = b.calendar("split", &[(0, 2), (5, 20)]);
    let n = b.resource("N", &cal);
    let pool = b.pool("pair", &[id("M"), n.clone()]);
    let mut p = operation("P", 1, pool, RunDuration::RatePerHour(Decimal::from(400)));
    p.pin = Some(in_progress(&n, -1, 1));
    b.order("P", 20, [p]);
    let mut s = b.build();
    s.resources[1].efficiency_factor = Decimal::from(2);
    // Remaining quantity already excludes completed work. N needs ceil(3600/800)
    // = 5 open seconds, including three after the break.
    for (mode, direction) in [
        (Finite, Direction::Forward),
        (Infinite, Direction::Forward),
        (Infinite, Direction::Backward),
    ] {
        s.config.capacity_mode = mode;
        s.config.direction = direction;
        let r = checked(&s)?;
        assert_plan(&r, &[("P", Pinned, Some((-1, 8)), 0, None)], &[]);
        assert_eq!(
            (r.operations[0].setup_seconds, r.operations[0].run_seconds),
            (0, 5)
        );
        assert_bookings(&r, &[("P", "N", Run, 0, 2), ("P", "N", Run, 5, 8)]);
    }
    Ok(())
}

fn horizon_case(end: i64, pin: PinnedState) -> SchedulingSnapshot {
    let mut b = SnapshotBuilder::default();
    b.finite(Edd);
    b.config(Direction::Forward, Off, end);
    let cal = b.calendar("open", &[(0, end)]);
    b.resource("M", &cal);
    let mut p = work("P", 13);
    p.pin = Some(pin);
    b.order("P", 11, [p]);
    let mut s = b.build();
    s.orders[0].durable_key = "batch".into();
    s.orders[0].operations[0].durable_key = "polish".into();
    s
}

#[test]
fn eleven_remaining_seconds_fit_exactly_at_eleven() -> Result<(), SchedError> {
    let r = checked(&horizon_case(11, in_progress(&id("M"), -2, 2)))?;
    assert_plan(&r, &[("P", Pinned, Some((-2, 11)), 0, None)], &[]);
    assert_eq!(
        (r.operations[0].setup_seconds, r.operations[0].run_seconds),
        (0, 11)
    );
    assert_bookings(&r, &[("P", "M", Run, 0, 11)]);
    Ok(())
}

#[test]
fn a_pin_one_second_beyond_the_horizon_is_rejected() {
    for pin in [
        in_progress(&id("M"), -2, 2),
        frozen(&id("M"), &[(Run, 0, 11)]),
    ] {
        let s = horizon_case(10, pin);
        let Err(e) = schedule(&s) else {
            unreachable!("pin shortened to fit")
        };
        assert!(e.is_invalid_snapshot(), "{e}");
        let message = e.to_string();
        assert!(
            message.contains("batch")
                && message.contains("polish")
                && message
                    .split(|c: char| !c.is_ascii_digit())
                    .any(|n| n == "1"),
            "{message}"
        );
        let empty = SchedulingResult {
            operations: vec![],
            bookings: vec![],
            load_buckets: vec![],
            exceptions: vec![],
        };
        assert!(matches!(verify_schedule(&s, &empty), Err(e) if e.is_invalid_snapshot()));
    }
}

#[test]
fn late_pin_delays_its_successor_in_both_modes() -> Result<(), SchedError> {
    for mode in [Infinite, Finite] {
        let mut b = shop(Edd);
        b.order("P", 5, [pin("P", 3, 10)]);
        b.order("S", 11, [work("S", 2)]);
        b.edge(key("P"), key("S"), EdgeLag::WallSeconds(0));
        let mut s = b.build();
        s.config.capacity_mode = mode;
        // S's latest start is 9. P's deadline is min(5,9) = 5.
        // Only the lead-time test uses 5 + 2 = 7 instead of 10 + 2 = 12.
        let r = checked(&s)?;
        assert_plan(
            &r,
            &[
                ("P", Pinned, Some((3, 10)), 5, Some(PinnedLate)),
                ("S", Scheduled, Some((10, 12)), 1, Some(PredecessorDelayed)),
            ],
            &[
                (PredecessorDelayed, Some("S"), None, Some(12)),
                (PinnedLate, Some("P"), None, Some(10)),
                (LateFinish, Some("P"), None, Some(10)),
                (LateFinish, Some("S"), None, Some(12)),
            ],
        );
        assert_bookings(&r, &[("P", "M", Run, 3, 10), ("S", "M", Run, 10, 12)]);
        reject_without(&s, &r, PinnedLate);
        // Removing the reason as well cannot hide lateness below the order bound.
        let mut hidden = r.clone();
        hidden.operations[0].blocking_reason = None;
        hidden.operations[0].tardiness_seconds = 0;
        hidden.exceptions.retain(|e| e.exception_type != PinnedLate);
        assert!(matches!(verify_schedule(&s, &hidden), Err(e) if e.is_invalid_result()));
    }
    Ok(())
}

#[test]
fn on_time_pin_cannot_fix_insufficient_lead_time() -> Result<(), SchedError> {
    for mode in [Infinite, Finite] {
        let mut b = shop(Edd);
        b.order("P", 5, [pin("P", 3, 5)]);
        b.order("S", 11, [work("S", 2)]);
        b.edge(key("P"), key("S"), EdgeLag::WallSeconds(0));
        let mut s = b.build();
        s.config.capacity_mode = mode;
        // Even with P on time, S's release at 10 leaves only one second.
        s.orders[1].earliest_start_s = Some(SchedTime(10));
        let r = checked(&s)?;
        assert_plan(
            &r,
            &[
                ("P", Pinned, Some((3, 5)), 0, None),
                (
                    "S",
                    Scheduled,
                    Some((10, 12)),
                    1,
                    Some(InsufficientLeadTime),
                ),
            ],
            &[
                (InsufficientLeadTime, Some("S"), None, Some(12)),
                (LateFinish, Some("S"), None, Some(12)),
            ],
        );
        assert_bookings(&r, &[("P", "M", Run, 3, 5), ("S", "M", Run, 10, 12)]);
    }
    Ok(())
}

#[test]
fn material_delay_is_attributed_to_the_waiting_job() -> Result<(), SchedError> {
    let mut b = shop(Edd);
    b.config(Direction::Forward, On, 20);
    let mut a = work("A", 3);
    a.material_status = MaterialStatus::ReadyAt(SchedTime(5));
    b.order("A", 6, [a]);
    let r = checked(&b.build())?;
    assert_plan(
        &r,
        &[("A", Scheduled, Some((5, 8)), 2, Some(MaterialDelayed))],
        &[
            (MaterialDelayed, Some("A"), None, Some(8)),
            (LateFinish, Some("A"), None, Some(8)),
        ],
    );
    Ok(())
}

#[test]
fn capacity_delay_propagates_without_a_second_wait() -> Result<(), SchedError> {
    let mut b = shop(Edd);
    b.order("A", 4, [work("A", 4)]);
    b.order("B", 10, [work("B", 4)]);
    b.order("C", 8, [work("C", 2)]);
    b.edge(key("B"), key("C"), EdgeLag::WallSeconds(0));
    // B's latest finish is 8 - 2 = 6. With no contention B and C finish at 4 and 6.
    let r = checked(&b.build())?;
    assert_plan(
        &r,
        &[
            ("A", Scheduled, Some((0, 4)), 0, None),
            ("B", Scheduled, Some((4, 8)), 2, Some(CapacityConstrained)),
            ("C", Scheduled, Some((8, 10)), 2, Some(PredecessorDelayed)),
        ],
        &[
            (PredecessorDelayed, Some("C"), None, Some(10)),
            (CapacityConstrained, Some("B"), None, Some(8)),
            (LateFinish, Some("C"), None, Some(10)),
        ],
    );
    Ok(())
}

#[test]
fn unscheduled_reasons_follow_precedence_material_pool_then_window() -> Result<(), SchedError> {
    let mut b = shop(Edd);
    b.config(Direction::Forward, On, 20);
    let empty = b.pool("empty", &[]);
    for name in ["A", "B", "C"] {
        let mut op = operation(name, 1, empty.clone(), RunDuration::FixedSeconds(3));
        if name != "C" {
            op.material_status = MaterialStatus::UnknownBlocked;
        }
        b.order(name, 20, [op]);
    }
    b.edge(key("A"), key("B"), EdgeLag::WallSeconds(0));
    b.order("D", 20, [work("D", 6)]);
    b.order("P", 20, [pin("P", 5, 16)]);
    // Neither [0,5) nor [16,20) holds D, even though the calendar alone fits it.
    let r = checked(&b.build())?;
    assert_plan(
        &r,
        &[
            ("A", Unscheduled, None, 0, Some(MaterialUnavailable)),
            ("B", Unscheduled, None, 0, Some(PredecessorUnscheduled)),
            ("C", Unscheduled, None, 0, Some(NoQualifiedResource)),
            ("D", Unscheduled, None, 0, Some(UnschedulableWindow)),
            ("P", Pinned, Some((5, 16)), 0, None),
        ],
        &[
            (MaterialUnavailable, Some("A"), None, None),
            (PredecessorUnscheduled, Some("B"), None, None),
            (
                NoQualifiedResource,
                Some("C"),
                Some(LoadTarget::Pool {
                    group_id: id("empty"),
                    required_capabilities: vec![],
                }),
                None,
            ),
            (UnschedulableWindow, Some("D"), None, None),
        ],
    );
    assert_bookings(&r, &[("P", "M", Run, 5, 16)]);
    assert_eq!(
        r.operations
            .iter()
            .map(|o| o.run_seconds)
            .collect::<Vec<_>>(),
        [3, 3, 3, 6, 11]
    );
    Ok(())
}

#[test]
fn infinite_load_clips_frozen_prefix_but_keeps_concurrent_work() -> Result<(), SchedError> {
    let (mut b, pool) = pool_shop();
    let mut p = operation("P", 1, pool, RunDuration::FixedSeconds(1));
    p.pin = Some(frozen(&id("M"), &[(Setup, -3, 1), (Run, 1, 4)]));
    b.order("P", 20, [p]);
    b.order("A", 20, [work("A", 3)]);
    b.order("B", 20, [work("B", 2)]);
    b.bucket("early", -3, 5);
    let mut s = b.build();
    s.config.capacity_mode = Infinite;
    let r = checked(&s)?;
    assert_plan(
        &r,
        &[
            ("A", Scheduled, Some((0, 3)), 0, None),
            ("B", Scheduled, Some((0, 2)), 0, None),
            ("P", Pinned, Some((-3, 4)), 0, None),
        ],
        &[(CapacityOverload, None, Some(resource("M")), Some(-3))],
    );
    assert_eq!(
        (r.operations[2].setup_seconds, r.operations[2].run_seconds),
        (4, 3)
    );
    assert_bookings(
        &r,
        &[
            ("A", "M", Run, 0, 3),
            ("B", "M", Run, 0, 2),
            ("P", "M", Setup, -3, 1),
            ("P", "M", Run, 1, 4),
        ],
    );
    // 3 + 2 + (1 + 3) booked seconds against five open seconds.
    assert_eq!(
        r.load_buckets,
        [ResourceLoadBucket {
            target: resource("M"),
            bucket_id: id("early"),
            bucket_start_s: SchedTime(-3),
            bucket_end_s: SchedTime(5),
            capacity_seconds: 5,
            load_seconds: 9
        }]
    );
    Ok(())
}

fn invalid_pin(pin: PinnedState, selector: ResourceSelector, expected: fn(&SchedError) -> bool) {
    let (mut b, _) = pool_shop();
    b.resource("outside", &id("open"));
    let mut p = operation("P", 1, selector, RunDuration::FixedSeconds(3));
    p.pin = Some(pin);
    b.order("P", 20, [p]);
    let s = b.build();
    let check = schedule(&s);
    assert!(
        matches!(&check, Err(e) if expected(e)),
        "{:?}: {check:?}",
        s.orders[0].operations[0].pin
    );
}

#[test]
fn frozen_window_and_bookings_must_agree() {
    let m = id("M");
    let mut wrong_start = frozen(&m, &[(Run, 1, 4)]);
    let mut wrong_end = wrong_start.clone();
    let mut wrong_quantity = wrong_start.clone();
    if let PinnedState::FrozenSchedule { start_s, .. } = &mut wrong_start {
        *start_s = SchedTime(0);
    }
    if let PinnedState::FrozenSchedule { end_s, .. } = &mut wrong_end {
        *end_s = SchedTime(5);
    }
    if let PinnedState::FrozenSchedule { bookings, .. } = &mut wrong_quantity {
        bookings[0].quantity = 2;
    }
    for pin in [
        PinnedState::FrozenSchedule {
            start_s: SchedTime(1),
            end_s: SchedTime(4),
            bookings: vec![],
        },
        frozen(&m, &[(Run, -4, 0)]),
        frozen(&m, &[(Run, -4, -1)]),
        frozen(&m, &[(Run, 2, 2)]),
        frozen(&m, &[(Run, 3, 2)]),
        frozen(&m, &[(Setup, 0, 3), (Run, 2, 4)]),
        wrong_start,
        wrong_end,
        wrong_quantity,
    ] {
        invalid_pin(pin, machine("M"), SchedError::is_invalid_snapshot);
    }
}

#[test]
fn pins_require_known_lines_and_resources() {
    for missing_line in [true, false] {
        let mut freeze = frozen(&id("M"), &[(Run, 1, 4)]);
        let mut wip = in_progress(&id("M"), -1, 1);
        if let PinnedState::FrozenSchedule { bookings, .. } = &mut freeze {
            if missing_line {
                bookings[0].req_line_number = 2;
            } else {
                bookings[0].resource_id = id("missing");
            }
        }
        if let PinnedState::InProgress { assignments, .. } = &mut wip {
            if missing_line {
                assignments[0].req_line_number = 2;
            } else {
                assignments[0].resource_id = id("missing");
            }
        }
        for pin in [freeze, wip] {
            invalid_pin(pin, machine("M"), SchedError::is_missing_reference);
        }
    }
}

#[test]
fn pins_require_one_eligible_resource() {
    let pool = ResourceSelector::Pool {
        group_id: id("pair"),
        required_capabilities: vec![],
    };
    let mut mixed = frozen(&id("M"), &[(Setup, 1, 2), (Run, 2, 4)]);
    if let PinnedState::FrozenSchedule { bookings, .. } = &mut mixed {
        bookings[1].resource_id = id("N");
    }
    invalid_pin(mixed, pool.clone(), SchedError::is_invalid_snapshot);
    for selector in [machine("M"), pool] {
        for pin in [
            frozen(&id("outside"), &[(Run, 1, 4)]),
            in_progress(&id("outside"), -1, 1),
        ] {
            invalid_pin(pin, selector.clone(), SchedError::is_invalid_snapshot);
        }
    }
}

#[test]
fn in_progress_requires_one_assignment_and_nonfuture_start() {
    let mut none = in_progress(&id("M"), -1, 1);
    let mut two = none.clone();
    if let PinnedState::InProgress { assignments, .. } = &mut none {
        assignments.clear();
    }
    if let PinnedState::InProgress { assignments, .. } = &mut two {
        assignments.push(assignments[0].clone());
    }
    for pin in [none, two, in_progress(&id("M"), 1, 0)] {
        invalid_pin(pin, machine("M"), SchedError::is_invalid_snapshot);
    }
}

#[test]
fn verifier_rejects_overlapping_non_pinned_jobs() -> Result<(), SchedError> {
    let s = policies(Edd);
    let mut r = checked(&s)?;
    // A still runs six seconds and is on time, but collides with B over [3,4).
    r.operations[0].scheduled_start_s = Some(SchedTime(3));
    r.operations[0].scheduled_end_s = Some(SchedTime(9));
    r.bookings[0].start_s = SchedTime(3);
    r.bookings[0].end_s = SchedTime(9);
    assert!(matches!(verify_schedule(&s, &r), Err(e) if e.is_concurrency_violation()));
    Ok(())
}

#[test]
fn verifier_rejects_a_moved_pin_and_changed_frozen_segmentation() -> Result<(), SchedError> {
    let mut b = shop(Edd);
    b.order("P", 20, [pin("P", 1, 5)]);
    let s = b.build();
    let mut r = checked(&s)?;
    let mut moved = r.clone();
    moved.operations[0].scheduled_start_s = Some(SchedTime(2));
    moved.operations[0].scheduled_end_s = Some(SchedTime(6));
    moved.bookings[0].start_s = SchedTime(2);
    moved.bookings[0].end_s = SchedTime(6);
    assert!(matches!(verify_schedule(&s, &moved), Err(e) if e.is_pin_violation()));
    // Same union and duration, but a frozen booking must survive unchanged.
    r.bookings.push(r.bookings[0].clone());
    r.bookings[0].end_s = SchedTime(3);
    r.bookings[1].start_s = SchedTime(3);
    assert!(matches!(verify_schedule(&s, &r), Err(e) if e.is_pin_violation()));
    Ok(())
}

#[test]
fn verifier_rejects_spurious_pin_exceptions() -> Result<(), SchedError> {
    let mut b = shop(Edd);
    b.config(Direction::Forward, On, 20);
    b.order("P", 20, [pin("P", 1, 5)]);
    let s = b.build();
    let r = checked(&s)?;
    assert_plan(&r, &[("P", Pinned, Some((1, 5)), 0, None)], &[]);
    for (kind, target, t) in [
        (PinnedOverlap, Some(resource("M")), 1),
        (PinnedPrecedenceViolation, None, 1),
        (PinnedMaterialViolation, None, 1),
        (PinnedLate, None, 5),
    ] {
        let mut changed = r.clone();
        changed.exceptions.push(SchedException {
            exception_type: kind,
            order_ref: Some(key("P").order_ref),
            op_key: Some(key("P")),
            target,
            timestamp_s: Some(SchedTime(t)),
            reason: String::new(),
        });
        let check = verify_schedule(&s, &changed);
        assert!(
            matches!(&check, Err(e) if e.is_missing_exception()),
            "{kind:?}: {check:?}"
        );
    }
    Ok(())
}

#[test]
fn verifier_rejects_outside_pool_booking() -> Result<(), SchedError> {
    let (mut b, pool) = pool_shop();
    b.resource("outside", &id("open"));
    b.order(
        "A",
        20,
        [operation("A", 1, pool, RunDuration::FixedSeconds(3))],
    );
    let s = b.build();
    let mut r = checked(&s)?;
    r.bookings[0].target = resource("outside");
    assert!(matches!(verify_schedule(&s, &r), Err(e) if e.is_capability_violation()));
    Ok(())
}

#[test]
fn verifier_rejects_capacity_constrained_in_infinite_mode() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    let cal = b.calendar("open", &[(0, 20)]);
    b.resource("M", &cal);
    b.order("A", 2, [work("A", 3)]);
    let s = b.build();
    let mut r = checked(&s)?;
    assert_plan(
        &r,
        &[("A", Scheduled, Some((0, 3)), 1, Some(InsufficientLeadTime))],
        &[
            (InsufficientLeadTime, Some("A"), None, Some(3)),
            (LateFinish, Some("A"), None, Some(3)),
        ],
    );
    r.operations[0].blocking_reason = Some(CapacityConstrained);
    r.exceptions[0].exception_type = CapacityConstrained;
    assert!(matches!(verify_schedule(&s, &r), Err(e) if e.is_invalid_result()));
    Ok(())
}
