//! Milestone 2 placement and independent verifier regressions.
mod common;

use common::{checked, keys::check_shuffle_and_replacement};
use rust_decimal::Decimal;
use sched_core::fixture::{SnapshotBuilder, op_key, operation};
use sched_core::{
    BookingPhase::{self, Run, Setup},
    CapacityMode::{Finite, Infinite},
    Direction, EdgeLag,
    ExceptionType::{
        self, CapacityConstrained, CapacityOverload, InsufficientLeadTime, LateFinish,
        MaterialDelayed, MaterialUnavailable, NoFitInHorizon, NoQualifiedResource, PastDueStart,
        PredecessorDelayed, PredecessorUnscheduled,
    },
    ExtKey, LoadTarget,
    MaterialConstraintMode::{Off, On},
    MaterialStatus, OpKey,
    OperationScheduleStatus::{self, Scheduled, Unscheduled},
    OrderRef,
    PriorityPolicy::{self, CriticalRatio, DueDate, PriorityDueDate},
    ResourceBooking, ResourceLoadBucket, ResourceSelector, RunDuration, SchedError, SchedOperation,
    SchedTime, SchedulingResult, SchedulingSnapshot, verify_schedule,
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
fn gap_before_another_job_must_fit_the_whole_operation() -> Result<(), SchedError> {
    for (duration, split, start, end) in [(4, true, 0, 4), (6, false, 9, 15), (6, true, 9, 15)] {
        let mut b = shop(DueDate);
        let mut a = work("A", duration);
        a.run_interruptible = split;
        b.order("A", 20, [a]);
        b.config(Direction::Forward, On, 20);
        let mut p = work("P", 4);
        p.material_status = MaterialStatus::ReadyAt(SchedTime(5));
        b.order("P", 9, [p]);
        let r = checked(&b.build())?;
        assert_plan(
            &r,
            &[
                ("A", Scheduled, Some((start, end)), 0, None),
                ("P", Scheduled, Some((5, 9)), 0, None),
            ],
            &[],
        );
        assert_bookings(&r, &[("A", "M", Run, start, end), ("P", "M", Run, 5, 9)]);
    }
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

#[test]
fn past_due_start_is_reported_for_a_predecessor() -> Result<(), SchedError> {
    let mut b = shop(DueDate);
    let n = b.resource("N", &id("open"));
    let mut a = operation(
        "A",
        1,
        ResourceSelector::Specific(n),
        RunDuration::FixedSeconds(6),
    );
    a.prior_planned_start_at = Some(SchedTime(-2));
    b.order("A", 4, [a]);
    b.order("S", 20, [work("S", 2)]);
    b.edge(key("A"), key("S"), EdgeLag::WallSeconds(1));
    let r = checked(&b.build())?;
    assert_plan(
        &r,
        &[
            ("A", Scheduled, Some((0, 6)), 2, Some(InsufficientLeadTime)),
            ("S", Scheduled, Some((7, 9)), 0, None),
        ],
        &[
            (PastDueStart, Some("A"), None, Some(-2)),
            (InsufficientLeadTime, Some("A"), None, Some(6)),
            (LateFinish, Some("A"), None, Some(6)),
        ],
    );
    assert_bookings(&r, &[("A", "N", Run, 0, 6), ("S", "M", Run, 7, 9)]);
    Ok(())
}

#[test]
fn late_predecessor_delays_its_successor_in_both_modes() -> Result<(), SchedError> {
    for mode in [Infinite, Finite] {
        let mut b = shop(DueDate);
        b.config(Direction::Forward, On, 20);
        let mut p = work("P", 7);
        p.material_status = MaterialStatus::ReadyAt(SchedTime(3));
        b.order("P", 5, [p]);
        b.order("S", 11, [work("S", 2)]);
        b.edge(key("P"), key("S"), EdgeLag::WallSeconds(0));
        let mut s = b.build();
        s.config.capacity_mode = mode;
        // Without the material delay the chain would finish at 9.
        let r = checked(&s)?;
        assert_plan(
            &r,
            &[
                ("P", Scheduled, Some((3, 10)), 5, Some(InsufficientLeadTime)),
                ("S", Scheduled, Some((10, 12)), 1, Some(PredecessorDelayed)),
            ],
            &[
                (InsufficientLeadTime, Some("P"), None, Some(10)),
                (PredecessorDelayed, Some("S"), None, Some(12)),
                (LateFinish, Some("P"), None, Some(10)),
                (LateFinish, Some("S"), None, Some(12)),
            ],
        );
        assert_bookings(&r, &[("P", "M", Run, 3, 10), ("S", "M", Run, 10, 12)]);
        // Removing the reason cannot hide lateness below the order bound.
        let mut hidden = r.clone();
        hidden.operations[0].status_reason = None;
        hidden.operations[0].late_s = 0;
        hidden
            .exceptions
            .retain(|e| e.exception_type != InsufficientLeadTime);
        assert!(matches!(verify_schedule(&s, &hidden), Err(e) if e.is_invalid_result()));
    }
    Ok(())
}

#[test]
fn release_leaves_insufficient_lead_time_in_both_modes() -> Result<(), SchedError> {
    for mode in [Infinite, Finite] {
        let mut b = shop(DueDate);
        b.order("P", 5, [work("P", 2)]);
        b.order("S", 11, [work("S", 2)]);
        b.edge(key("P"), key("S"), EdgeLag::WallSeconds(0));
        let mut s = b.build();
        s.config.capacity_mode = mode;
        s.orders[0].earliest_start_at = Some(SchedTime(3));
        // Even with P on time, S's release at 10 leaves only one second.
        s.orders[1].earliest_start_at = Some(SchedTime(10));
        let r = checked(&s)?;
        assert_plan(
            &r,
            &[
                ("P", Scheduled, Some((3, 5)), 0, None),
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
    let mut p = work("P", 11);
    p.material_status = MaterialStatus::ReadyAt(SchedTime(5));
    b.order("P", 16, [p]);
    // Neither [0,5) nor [16,20) holds D, even though the calendar alone fits it.
    let r = checked(&b.build())?;
    assert_plan(
        &r,
        &[
            ("A", Unscheduled, None, 0, Some(MaterialUnavailable)),
            ("B", Unscheduled, None, 0, Some(PredecessorUnscheduled)),
            ("C", Unscheduled, None, 0, Some(NoQualifiedResource)),
            ("D", Unscheduled, None, 0, Some(NoFitInHorizon)),
            ("P", Scheduled, Some((5, 16)), 0, None),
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
fn infinite_load_counts_concurrent_work() -> Result<(), SchedError> {
    let mut b = shop(DueDate);
    let mut p = work("P", 3);
    p.base_setup_s = 1;
    b.order("P", 20, [p]);
    b.order("A", 20, [work("A", 3)]);
    b.order("B", 20, [work("B", 2)]);
    b.bucket("past", -8, 0);
    b.bucket("early", -3, 5);
    let mut s = b.build();
    s.config.capacity_mode = Infinite;
    let r = checked(&s)?;
    assert_plan(
        &r,
        &[
            ("A", Scheduled, Some((0, 3)), 0, None),
            ("B", Scheduled, Some((0, 2)), 0, None),
            ("P", Scheduled, Some((0, 4)), 0, None),
        ],
        &[(CapacityOverload, None, Some(resource("M")), Some(-3))],
    );
    assert_bookings(
        &r,
        &[
            ("A", "M", Run, 0, 3),
            ("B", "M", Run, 0, 2),
            ("P", "M", Setup, 0, 1),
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

#[test]
fn verifier_rejects_overlapping_jobs() -> Result<(), SchedError> {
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
