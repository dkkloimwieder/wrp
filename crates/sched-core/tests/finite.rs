//! Milestone 2 placement, locks and independent verifier regressions.
mod common;

use common::{checked, keys::check_shuffle_and_replacement};
use rust_decimal::Decimal;
use sched_core::fixture::{SnapshotBuilder, frozen, in_progress, op_key, operation};
use sched_core::{
    BookingPhase::{self, Run, Setup},
    CapacityMode::{Finite, Infinite},
    Direction, EdgeLag,
    ExceptionType::{
        self, CapacityConstrained, CapacityOverload, InsufficientLeadTime, LateFinish, LockedLate,
        LockedMaterialViolation, LockedOverlap, LockedPrecedenceViolation, MaterialDelayed,
        MaterialUnavailable, NoFitInHorizon, NoQualifiedResource, PastDueStart, PredecessorDelayed,
        PredecessorUnscheduled,
    },
    ExtKey, LoadTarget, LockedState,
    MaterialConstraintMode::{Off, On},
    MaterialStatus, OpKey,
    OperationScheduleStatus::{self, Locked, Scheduled, Unscheduled},
    OrderRef,
    PriorityPolicy::{self, CriticalRatio, DueDate, PriorityDueDate},
    ResourceBooking, ResourceLoadBucket, ResourceSelector, RunDuration, SchedError,
    SchedExceptionMessage, SchedOperation, SchedTime, SchedulingResult, SchedulingSnapshot,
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

fn shop(policy: PriorityPolicy) -> SnapshotBuilder {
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
    op_key(&OrderRef::WorkOrder(id(name)), name)
}

fn lock(name: &str, start: i64, end: i64) -> SchedOperation {
    let mut op = work(name, 1);
    op.lock = Some(frozen(&id("M"), &[(Run, start, end)]));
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
                op.scheduled_start_at,
                op.scheduled_end_at,
                op.late_s,
                op.status_reason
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
    for (e, (exception_type, name, target, time)) in result.exceptions.iter().zip(reports) {
        assert_eq!(e.exception_type, *exception_type);
        assert_eq!(e.op_key, name.map(key));
        assert_eq!(e.order_ref, name.map(|n| key(n).order_ref));
        assert_eq!(&e.target, target);
        assert_eq!(e.occur_at, time.map(SchedTime));
    }
}

fn assert_bookings(result: &SchedulingResult, segments: &[(&str, &str, BookingPhase, i64, i64)]) {
    let expected: Vec<_> = segments
        .iter()
        .map(|&(name, m, phase, start, end)| ResourceBooking {
            op_key: key(name),
            target: resource(m),
            phase,
            start_at: SchedTime(start),
            end_at: SchedTime(end),
            quantity: 1,
            req_line_number: 1,
        })
        .collect();
    assert_eq!(result.bookings, expected);
}

fn policies(policy: PriorityPolicy) -> SchedulingSnapshot {
    let mut b = shop(policy);
    b.order("A", 10, [work("A", 6)]);
    b.order("B", 8, [work("B", 4)]);
    let mut s = b.build();
    s.orders[0].priority = 5;
    s.orders[1].priority = 9;
    s
}

#[test]
fn due_date_schedules_the_earliest_deadline_first() -> Result<(), SchedError> {
    let r = checked(&policies(DueDate))?;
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
fn priority_and_critical_ratio_delay_b_by_two_s() -> Result<(), SchedError> {
    // 5 < 9 and 10/6 < 8/4. B alone would finish at 4, before its due time of 8.
    for policy in [PriorityDueDate, CriticalRatio] {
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
    first.base_setup_s = 2;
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
                (op.status, op.late_s, op.status_reason),
                (Scheduled, 0, None)
            );
            (
                op.op_key.clone(),
                op.scheduled_start_at,
                op.scheduled_end_at,
            )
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
            (b.op_key.op_id.0.as_str(), b.phase, b.start_at.0, b.end_at.0)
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
fn gap_before_a_lock_must_fit_the_whole_operation() -> Result<(), SchedError> {
    for (duration, split, start, end) in [(4, true, 0, 4), (6, false, 9, 15), (6, true, 9, 15)] {
        let mut b = shop(DueDate);
        let mut a = work("A", duration);
        a.run_interruptible = split;
        b.order("A", 20, [a]);
        b.order("P", 20, [lock("P", 5, 9)]);
        let r = checked(&b.build())?;
        assert_plan(
            &r,
            &[
                ("A", Scheduled, Some((start, end)), 0, None),
                ("P", Locked, Some((5, 9)), 0, None),
            ],
            &[],
        );
        assert_bookings(&r, &[("A", "M", Run, start, end), ("P", "M", Run, 5, 9)]);
    }
    Ok(())
}

#[test]
fn frozen_lock_holds_open_time_between_setup_and_run() -> Result<(), SchedError> {
    let mut b = shop(DueDate);
    let mut p = work("P", 3);
    p.lock = Some(frozen(&id("M"), &[(Setup, 0, 2), (Run, 5, 8)]));
    b.order("P", 20, [p]);
    b.order("A", 20, [work("A", 3)]);
    let r = checked(&b.build())?;
    assert_plan(
        &r,
        &[
            ("A", Scheduled, Some((8, 11)), 0, None),
            ("P", Locked, Some((0, 8)), 0, None),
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
    let mut b = shop(DueDate);
    b.order("B", 10, [work("B", 4)]);
    b.order("Z", 20, [work("Z", 0)]);
    b.order("A", 3, [work("A", 3)]);
    b.edge(key("Z"), key("A"), EdgeLag::WallSeconds(0));
    // Z is due after B. A can win only if Z is processed before selection.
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

fn group_shop() -> (SnapshotBuilder, ResourceSelector) {
    let mut b = shop(DueDate);
    let n = b.resource("N", &id("open"));
    let group = b.group("pair", &[n, id("M")]);
    (b, group)
}

#[test]
fn group_runs_two_jobs_together_and_reuses_first_member() -> Result<(), SchedError> {
    let (mut b, group) = group_shop();
    for name in ["C", "B", "A"] {
        b.order(
            name,
            20,
            [operation(
                name,
                1,
                group.clone(),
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
        [("M", 8), ("N", 4)].map(|(name, load_s)| ResourceLoadBucket {
            target: resource(name),
            bucket_id: id("shift"),
            bucket_start_at: SchedTime(0),
            bucket_end_at: SchedTime(20),
            capacity_s: 20,
            load_s
        })
    );
    Ok(())
}

#[test]
fn group_uses_the_chosen_members_efficiency_for_the_whole_job() -> Result<(), SchedError> {
    let (mut b, group) = group_shop();
    let mut op = operation("A", 1, group, RunDuration::RatePerHour(Decimal::from(400)));
    op.base_setup_s = 1;
    op.setup_family_id = Some(id("blue"));
    b.order("A", 6, [op]);
    let mut s = b.build();
    s.initial_setup_families.insert(id("N"), id("blue"));
    s.resources[1].efficiency_factor = Decimal::from(2);
    // M needs 9 run seconds. N needs ceil(3600/800) = 5 plus the base setup.
    let r = checked(&s)?;
    assert_plan(&r, &[("A", Scheduled, Some((0, 6)), 0, None)], &[]);
    assert_eq!((r.operations[0].setup_s, r.operations[0].run_s), (1, 5));
    assert_bookings(&r, &[("A", "N", Setup, 0, 1), ("A", "N", Run, 1, 6)]);
    Ok(())
}

#[test]
fn setup_holds_open_shift_tail_until_run() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    b.finite(DueDate);
    let cal = b.calendar("split", &[(0, 4), (7, 20)]);
    b.resource("M", &cal);
    let mut a = work("A", 5);
    a.base_setup_s = 2;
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
    r.operations[1].scheduled_start_at = Some(SchedTime(2));
    r.operations[1].scheduled_end_at = Some(SchedTime(4));
    r.bookings[2].start_at = SchedTime(2);
    r.bookings[2].end_at = SchedTime(4);
    assert!(matches!(verify_schedule(&s, &r), Err(e) if e.is_concurrency_violation()));
    Ok(())
}

fn reject_without(s: &SchedulingSnapshot, r: &SchedulingResult, exception_type: ExceptionType) {
    let mut removed = false;
    for (i, event) in r.exceptions.iter().enumerate() {
        if event.exception_type != exception_type {
            continue;
        }
        let mut changed = r.clone();
        changed.exceptions.remove(i);
        let check = verify_schedule(s, &changed);
        if exception_type == LockedOverlap && s.config.capacity_mode == Finite {
            assert!(
                matches!(&check, Err(e) if e.is_concurrency_violation()),
                "{exception_type:?}: {check:?}"
            );
        } else {
            assert!(
                matches!(&check, Err(e) if e.is_missing_exception()),
                "{exception_type:?}: {check:?}"
            );
        }
        removed = true;
    }
    assert!(removed, "no {exception_type:?} to remove");
}

#[test]
fn past_due_predecessor_and_unknown_material_cannot_move_a_lock() -> Result<(), SchedError> {
    let mut b = shop(DueDate);
    b.config(Direction::Forward, On, 20);
    let n = b.resource("N", &id("open"));
    let mut a = operation(
        "A",
        1,
        ResourceSelector::Specific(n),
        RunDuration::FixedSeconds(6),
    );
    a.prior_planned_start_at = Some(SchedTime(-2));
    b.order("A", 20, [a]);
    let mut p = lock("P", 4, 7);
    p.prior_planned_start_at = Some(SchedTime(-3));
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
            ("P", Locked, Some((4, 7)), 0, None),
            ("S", Scheduled, Some((7, 9)), 0, None),
        ],
        &[
            (PastDueStart, Some("A"), None, Some(-2)),
            (InsufficientLeadTime, Some("A"), None, Some(6)),
            (LockedPrecedenceViolation, Some("P"), None, Some(4)),
            (LockedMaterialViolation, Some("P"), None, Some(4)),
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
    reject_without(&s, &r, LockedPrecedenceViolation);
    reject_without(&s, &r, LockedMaterialViolation);
    Ok(())
}

#[test]
fn a_lock_stops_unscheduled_propagation() -> Result<(), SchedError> {
    let mut b = shop(DueDate);
    b.config(Direction::Forward, On, 20);
    let mut a = work("A", 3);
    a.material_status = MaterialStatus::UnknownBlocked;
    b.order("A", 20, [a]);
    let mut p = lock("P", 4, 7);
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
            ("P", Locked, Some((4, 7)), 0, None),
            ("S", Scheduled, Some((8, 10)), 0, None),
        ],
        &[
            (MaterialUnavailable, Some("A"), None, None),
            (LockedPrecedenceViolation, Some("P"), None, Some(4)),
            (LockedMaterialViolation, Some("P"), None, Some(4)),
        ],
    );
    assert_bookings(&r, &[("P", "M", Run, 4, 7), ("S", "M", Run, 8, 10)]);
    Ok(())
}

#[test]
fn overlapping_locks_report_first_nonnegative_overlap_on_both_sides() -> Result<(), SchedError> {
    for mode in [Infinite, Finite] {
        for (start, overlap) in [(-2, 0), (2, 2)] {
            let mut b = shop(DueDate);
            b.order("A", 20, [lock("A", -4, 4)]);
            b.order("B", 20, [lock("B", start, 6)]);
            let mut s = b.build();
            s.config.capacity_mode = mode;
            let r = checked(&s)?;
            assert_plan(
                &r,
                &[
                    ("A", Locked, Some((-4, 4)), 0, None),
                    ("B", Locked, Some((start, 6)), 0, None),
                ],
                &[
                    (LockedOverlap, Some("A"), Some(resource("M")), Some(overlap)),
                    (LockedOverlap, Some("B"), Some(resource("M")), Some(overlap)),
                ],
            );
            assert_bookings(&r, &[("A", "M", Run, -4, 4), ("B", "M", Run, start, 6)]);
            reject_without(&s, &r, LockedOverlap);
        }
    }
    Ok(())
}

#[test]
fn non_interruptible_remaining_work_crosses_shift_end() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    b.finite(DueDate);
    let cal = b.calendar("split", &[(0, 3), (10, 20)]);
    let m = b.resource("M", &cal);
    let mut p = work("P", 5);
    p.run_interruptible = false;
    p.base_setup_s = 4;
    // Two setup seconds already done. The run starts at 2 and continues past 3.
    let mut wip = in_progress(&m, -2, 0);
    if let LockedState::InProgress {
        setup_complete,
        elapsed_setup_s,
        ..
    } = &mut wip
    {
        *setup_complete = false;
        *elapsed_setup_s = 2;
    }
    p.lock = Some(wip);
    b.order("P", 20, [p]);
    let r = checked(&b.build())?;
    assert_plan(&r, &[("P", Locked, Some((-2, 7)), 0, None)], &[]);
    assert_eq!((r.operations[0].setup_s, r.operations[0].run_s), (2, 5));
    assert_bookings(&r, &[("P", "M", Setup, 0, 2), ("P", "M", Run, 2, 7)]);
    Ok(())
}

#[test]
fn interruptible_group_wip_uses_assigned_member_across_a_break() -> Result<(), SchedError> {
    let mut b = shop(DueDate);
    let cal = b.calendar("split", &[(0, 2), (5, 20)]);
    let n = b.resource("N", &cal);
    let group = b.group("pair", &[id("M"), n.clone()]);
    let mut p = operation("P", 1, group, RunDuration::RatePerHour(Decimal::from(400)));
    p.lock = Some(in_progress(&n, -1, 1));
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
        assert_plan(&r, &[("P", Locked, Some((-1, 8)), 0, None)], &[]);
        assert_eq!((r.operations[0].setup_s, r.operations[0].run_s), (0, 5));
        assert_bookings(&r, &[("P", "N", Run, 0, 2), ("P", "N", Run, 5, 8)]);
    }
    Ok(())
}

fn horizon_case(end: i64, lock: LockedState) -> SchedulingSnapshot {
    let mut b = SnapshotBuilder::default();
    b.finite(DueDate);
    b.config(Direction::Forward, Off, end);
    let cal = b.calendar("open", &[(0, end)]);
    b.resource("M", &cal);
    let mut p = work("P", 13);
    p.lock = Some(lock);
    b.order("P", 11, [p]);
    let mut s = b.build();
    s.orders[0].durable_key = "batch".into();
    s.orders[0].operations[0].durable_key = "polish".into();
    s
}

#[test]
fn eleven_remaining_s_fit_exactly_at_eleven() -> Result<(), SchedError> {
    let r = checked(&horizon_case(11, in_progress(&id("M"), -2, 2)))?;
    assert_plan(&r, &[("P", Locked, Some((-2, 11)), 0, None)], &[]);
    assert_eq!((r.operations[0].setup_s, r.operations[0].run_s), (0, 11));
    assert_bookings(&r, &[("P", "M", Run, 0, 11)]);
    Ok(())
}

#[test]
fn a_lock_one_second_beyond_the_horizon_is_rejected() {
    for lock in [
        in_progress(&id("M"), -2, 2),
        frozen(&id("M"), &[(Run, 0, 11)]),
    ] {
        let s = horizon_case(10, lock);
        let Err(e) = schedule(&s) else {
            unreachable!("lock shortened to fit")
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
fn late_lock_delays_its_successor_in_both_modes() -> Result<(), SchedError> {
    for mode in [Infinite, Finite] {
        let mut b = shop(DueDate);
        b.order("P", 5, [lock("P", 3, 10)]);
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
                ("P", Locked, Some((3, 10)), 5, Some(LockedLate)),
                ("S", Scheduled, Some((10, 12)), 1, Some(PredecessorDelayed)),
            ],
            &[
                (PredecessorDelayed, Some("S"), None, Some(12)),
                (LockedLate, Some("P"), None, Some(10)),
                (LateFinish, Some("P"), None, Some(10)),
                (LateFinish, Some("S"), None, Some(12)),
            ],
        );
        assert_bookings(&r, &[("P", "M", Run, 3, 10), ("S", "M", Run, 10, 12)]);
        reject_without(&s, &r, LockedLate);
        // Removing the reason as well cannot hide lateness below the order bound.
        let mut hidden = r.clone();
        hidden.operations[0].status_reason = None;
        hidden.operations[0].late_s = 0;
        hidden.exceptions.retain(|e| e.exception_type != LockedLate);
        assert!(matches!(verify_schedule(&s, &hidden), Err(e) if e.is_invalid_result()));
    }
    Ok(())
}

#[test]
fn on_time_lock_cannot_fix_insufficient_lead_time() -> Result<(), SchedError> {
    for mode in [Infinite, Finite] {
        let mut b = shop(DueDate);
        b.order("P", 5, [lock("P", 3, 5)]);
        b.order("S", 11, [work("S", 2)]);
        b.edge(key("P"), key("S"), EdgeLag::WallSeconds(0));
        let mut s = b.build();
        s.config.capacity_mode = mode;
        // Even with P on time, S's release at 10 leaves only one second.
        s.orders[1].earliest_start_at = Some(SchedTime(10));
        let r = checked(&s)?;
        assert_plan(
            &r,
            &[
                ("P", Locked, Some((3, 5)), 0, None),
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
    let mut b = shop(DueDate);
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
    let mut b = shop(DueDate);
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
fn unscheduled_reasons_follow_precedence_material_group_then_window() -> Result<(), SchedError> {
    let mut b = shop(DueDate);
    b.config(Direction::Forward, On, 20);
    let empty = b.group("empty", &[]);
    for name in ["A", "B", "C"] {
        let mut op = operation(name, 1, empty.clone(), RunDuration::FixedSeconds(3));
        if name != "C" {
            op.material_status = MaterialStatus::UnknownBlocked;
        }
        b.order(name, 20, [op]);
    }
    b.edge(key("A"), key("B"), EdgeLag::WallSeconds(0));
    b.order("D", 20, [work("D", 6)]);
    b.order("P", 20, [lock("P", 5, 16)]);
    // Neither [0,5) nor [16,20) holds D, even though the calendar alone fits it.
    let r = checked(&b.build())?;
    assert_plan(
        &r,
        &[
            ("A", Unscheduled, None, 0, Some(MaterialUnavailable)),
            ("B", Unscheduled, None, 0, Some(PredecessorUnscheduled)),
            ("C", Unscheduled, None, 0, Some(NoQualifiedResource)),
            ("D", Unscheduled, None, 0, Some(NoFitInHorizon)),
            ("P", Locked, Some((5, 16)), 0, None),
        ],
        &[
            (MaterialUnavailable, Some("A"), None, None),
            (PredecessorUnscheduled, Some("B"), None, None),
            (
                NoQualifiedResource,
                Some("C"),
                Some(LoadTarget::Group {
                    group_id: id("empty"),
                    required_capabilities: vec![],
                }),
                None,
            ),
            (NoFitInHorizon, Some("D"), None, None),
        ],
    );
    assert_bookings(&r, &[("P", "M", Run, 5, 16)]);
    assert_eq!(
        r.operations.iter().map(|o| o.run_s).collect::<Vec<_>>(),
        [3, 3, 3, 6, 11]
    );
    Ok(())
}

#[test]
fn infinite_load_clips_frozen_prefix_but_keeps_concurrent_work() -> Result<(), SchedError> {
    let (mut b, group) = group_shop();
    let mut p = operation("P", 1, group, RunDuration::FixedSeconds(1));
    p.lock = Some(frozen(&id("M"), &[(Setup, -3, 1), (Run, 1, 4)]));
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
            ("P", Locked, Some((-3, 4)), 0, None),
        ],
        &[(CapacityOverload, None, Some(resource("M")), Some(-3))],
    );
    assert_eq!((r.operations[2].setup_s, r.operations[2].run_s), (4, 3));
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
            bucket_start_at: SchedTime(-3),
            bucket_end_at: SchedTime(5),
            capacity_s: 5,
            load_s: 9
        }]
    );
    Ok(())
}

fn invalid_lock(lock: LockedState, selector: ResourceSelector, expected: fn(&SchedError) -> bool) {
    let (mut b, _) = group_shop();
    b.resource("outside", &id("open"));
    let mut p = operation("P", 1, selector, RunDuration::FixedSeconds(3));
    p.lock = Some(lock);
    b.order("P", 20, [p]);
    let s = b.build();
    let check = schedule(&s);
    assert!(
        matches!(&check, Err(e) if expected(e)),
        "{:?}: {check:?}",
        s.orders[0].operations[0].lock
    );
}

#[test]
fn frozen_window_and_bookings_must_agree() {
    let m = id("M");
    let mut wrong_start = frozen(&m, &[(Run, 1, 4)]);
    let mut wrong_end = wrong_start.clone();
    let mut wrong_quantity = wrong_start.clone();
    if let LockedState::FrozenSchedule { start_at, .. } = &mut wrong_start {
        *start_at = SchedTime(0);
    }
    if let LockedState::FrozenSchedule { end_at, .. } = &mut wrong_end {
        *end_at = SchedTime(5);
    }
    if let LockedState::FrozenSchedule { bookings, .. } = &mut wrong_quantity {
        bookings[0].quantity = 2;
    }
    for lock in [
        LockedState::FrozenSchedule {
            start_at: SchedTime(1),
            end_at: SchedTime(4),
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
        invalid_lock(lock, machine("M"), SchedError::is_invalid_snapshot);
    }
}

#[test]
fn locks_require_known_lines_and_resources() {
    for missing_line in [true, false] {
        let mut freeze = frozen(&id("M"), &[(Run, 1, 4)]);
        let mut wip = in_progress(&id("M"), -1, 1);
        if let LockedState::FrozenSchedule { bookings, .. } = &mut freeze {
            if missing_line {
                bookings[0].req_line_number = 2;
            } else {
                bookings[0].resource_id = id("missing");
            }
        }
        if let LockedState::InProgress { assignments, .. } = &mut wip {
            if missing_line {
                assignments[0].req_line_number = 2;
            } else {
                assignments[0].resource_id = id("missing");
            }
        }
        for lock in [freeze, wip] {
            invalid_lock(lock, machine("M"), SchedError::is_missing_reference);
        }
    }
}

#[test]
fn locks_require_one_eligible_resource() {
    let group = ResourceSelector::Group {
        group_id: id("pair"),
        required_capabilities: vec![],
    };
    let mut mixed = frozen(&id("M"), &[(Setup, 1, 2), (Run, 2, 4)]);
    if let LockedState::FrozenSchedule { bookings, .. } = &mut mixed {
        bookings[1].resource_id = id("N");
    }
    invalid_lock(mixed, group.clone(), SchedError::is_invalid_snapshot);
    for selector in [machine("M"), group] {
        for lock in [
            frozen(&id("outside"), &[(Run, 1, 4)]),
            in_progress(&id("outside"), -1, 1),
        ] {
            invalid_lock(lock, selector.clone(), SchedError::is_invalid_snapshot);
        }
    }
}

#[test]
fn in_progress_requires_one_assignment_and_nonfuture_start() {
    let mut none = in_progress(&id("M"), -1, 1);
    let mut two = none.clone();
    if let LockedState::InProgress { assignments, .. } = &mut none {
        assignments.clear();
    }
    if let LockedState::InProgress { assignments, .. } = &mut two {
        assignments.push(assignments[0].clone());
    }
    for lock in [none, two, in_progress(&id("M"), 1, 0)] {
        invalid_lock(lock, machine("M"), SchedError::is_invalid_snapshot);
    }
}

#[test]
fn verifier_rejects_overlapping_unlocked_jobs() -> Result<(), SchedError> {
    let s = policies(DueDate);
    let mut r = checked(&s)?;
    // A still runs six seconds and is on time, but collides with B over [3,4).
    r.operations[0].scheduled_start_at = Some(SchedTime(3));
    r.operations[0].scheduled_end_at = Some(SchedTime(9));
    r.bookings[0].start_at = SchedTime(3);
    r.bookings[0].end_at = SchedTime(9);
    assert!(matches!(verify_schedule(&s, &r), Err(e) if e.is_concurrency_violation()));
    Ok(())
}

#[test]
fn verifier_rejects_a_moved_lock_and_changed_frozen_segmentation() -> Result<(), SchedError> {
    let mut b = shop(DueDate);
    b.order("P", 20, [lock("P", 1, 5)]);
    let s = b.build();
    let mut r = checked(&s)?;
    let mut moved = r.clone();
    moved.operations[0].scheduled_start_at = Some(SchedTime(2));
    moved.operations[0].scheduled_end_at = Some(SchedTime(6));
    moved.bookings[0].start_at = SchedTime(2);
    moved.bookings[0].end_at = SchedTime(6);
    assert!(matches!(verify_schedule(&s, &moved), Err(e) if e.is_lock_violation()));
    // Same union and duration, but a frozen booking must survive unchanged.
    r.bookings.push(r.bookings[0].clone());
    r.bookings[0].end_at = SchedTime(3);
    r.bookings[1].start_at = SchedTime(3);
    assert!(matches!(verify_schedule(&s, &r), Err(e) if e.is_lock_violation()));
    Ok(())
}

#[test]
fn verifier_rejects_spurious_lock_exceptions() -> Result<(), SchedError> {
    let mut b = shop(DueDate);
    b.config(Direction::Forward, On, 20);
    b.order("P", 20, [lock("P", 1, 5)]);
    let s = b.build();
    let r = checked(&s)?;
    assert_plan(&r, &[("P", Locked, Some((1, 5)), 0, None)], &[]);
    for (exception_type, target, t) in [
        (LockedOverlap, Some(resource("M")), 1),
        (LockedPrecedenceViolation, None, 1),
        (LockedMaterialViolation, None, 1),
        (LockedLate, None, 5),
    ] {
        let mut changed = r.clone();
        changed.exceptions.push(SchedExceptionMessage {
            exception_type,
            order_ref: Some(key("P").order_ref),
            op_key: Some(key("P")),
            target,
            occur_at: Some(SchedTime(t)),
            reason: String::new(),
        });
        let check = verify_schedule(&s, &changed);
        assert!(
            matches!(&check, Err(e) if e.is_missing_exception()),
            "{exception_type:?}: {check:?}"
        );
    }
    Ok(())
}

#[test]
fn verifier_rejects_outside_group_booking() -> Result<(), SchedError> {
    let (mut b, group) = group_shop();
    b.resource("outside", &id("open"));
    b.order(
        "A",
        20,
        [operation("A", 1, group, RunDuration::FixedSeconds(3))],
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
    r.operations[0].status_reason = Some(CapacityConstrained);
    r.exceptions[0].exception_type = CapacityConstrained;
    assert!(matches!(verify_schedule(&s, &r), Err(e) if e.is_invalid_result()));
    Ok(())
}
