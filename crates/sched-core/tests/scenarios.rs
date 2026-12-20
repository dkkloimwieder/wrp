//! Functional scenarios from section 6.

mod common;
mod determinism;

use common::checked;
use rust_decimal::Decimal;
use sched_core::fixture::{SnapshotBuilder, frozen, in_progress, op_key, operation};
use sched_core::{
    BookingPhase, CapacityMode, Continuity, Direction, DispatchPolicy, EdgeLag, ExceptionType,
    ExtKey, LoadTarget, MaterialConstraintMode, MaterialStatus, OperationScheduleStatus,
    RequirementPhase, ResourceSelector, RunDuration, SchedError, SchedOperation, SchedTime,
    SchedulingResult, SchedulingSnapshot, SetupFrom, SetupMatrixEntry, schedule, verify_schedule,
};

fn key(name: &str) -> ExtKey {
    ExtKey(name.to_owned())
}

fn shop(horizon: i64) -> (SnapshotBuilder, ResourceSelector) {
    let mut b = SnapshotBuilder::default();
    b.config(Direction::Forward, MaterialConstraintMode::Off, horizon);
    let open = b.calendar("open", &[(0, horizon)]);
    let saw = b.resource("saw", &open);
    (b, ResourceSelector::Specific(saw))
}

fn fixed(name: &str, line: i32, target: &ResourceSelector, seconds: u64) -> SchedOperation {
    operation(
        name,
        line,
        target.clone(),
        RunDuration::FixedSeconds(seconds),
    )
}

fn single() -> SchedulingSnapshot {
    let (mut b, saw) = shop(10);
    b.pool("shop", &[key("saw")]);
    b.order("parts", 8, [fixed("cut", 1, &saw, 3)]);
    b.build()
}

fn unsupported(change: impl FnOnce(&mut SchedulingSnapshot)) {
    let mut input = single();
    change(&mut input);
    // Finite-only checks set the mode above. Unsupported requirement shapes
    // must also be rejected under both capacity modes.
    let modes: &[_] = match input.config.capacity_mode {
        CapacityMode::Finite => &[CapacityMode::Finite],
        CapacityMode::Infinite => &[CapacityMode::Infinite, CapacityMode::Finite],
    };
    for &mode in modes {
        input.config.capacity_mode = mode;
        match schedule(&input) {
            Err(error) => assert!(error.is_unsupported_feature(), "{error}"),
            Ok(result) => {
                let verification = verify_schedule(&input, &result);
                unreachable!(
                    "unsupported input scheduled: {result:?}, verification: {verification:?}"
                )
            }
        }
    }
}

#[test]
fn scenario_01_accepts_finite_and_both_pins() -> Result<(), SchedError> {
    use OperationScheduleStatus::{Pinned, Scheduled};
    for (pin, status, start, booked_from, end, run) in [
        (None, Scheduled, 0, 0, 3, 3),
        (Some(in_progress(&key("saw"), -1, 1)), Pinned, -1, 0, 2, 2),
        (
            Some(frozen(&key("saw"), &[(BookingPhase::Run, 1, 4)])),
            Pinned,
            1,
            1,
            4,
            3,
        ),
    ] {
        for mode in [CapacityMode::Finite, CapacityMode::Infinite] {
            let mut input = single();
            input.config.capacity_mode = mode;
            input.orders[0].operations[0].pin = pin.clone();
            let result = checked(&input)?;
            assert_eq!(windows(&result), [Some((start, end))]);
            let op = &result.operations[0];
            assert_eq!(
                (op.status, op.tardiness_seconds, op.blocking_reason),
                (status, 0, None)
            );
            assert_eq!((op.setup_seconds, op.run_seconds), (0, run));
            assert!(result.exceptions.is_empty());
            assert_eq!(
                result.bookings,
                [sched_core::ResourceBooking {
                    op_key: op_key(&input.orders[0].order_ref, "cut"),
                    req_line_number: 1,
                    target: LoadTarget::Resource(key("saw")),
                    phase: BookingPhase::Run,
                    quantity: 1,
                    start_s: SchedTime(booked_from),
                    end_s: SchedTime(end)
                }]
            );
        }
    }
    Ok(())
}

#[test]
fn scenario_01_rejects_backward_finite() {
    unsupported(|s| {
        s.config.capacity_mode = CapacityMode::Finite;
        s.config.direction = Direction::Backward;
    });
}

#[test]
fn scenario_01_rejects_setup_aware_finite() {
    unsupported(|s| {
        s.config.capacity_mode = CapacityMode::Finite;
        s.config.dispatch_policy = DispatchPolicy::SetupAwareEdd {
            lookahead_seconds: 5,
        };
    });
}

#[test]
fn scenario_01_rejects_finite_matrix() {
    unsupported(|s| {
        s.config.capacity_mode = CapacityMode::Finite;
        s.setup_matrix.push(SetupMatrixEntry {
            resource_id: key("saw"),
            from: SetupFrom::ColdStart,
            to_family_id: key("blue"),
            setup_seconds: 9,
        });
    });
}

#[test]
fn scenario_01_rejects_secondary_requirement() {
    unsupported(|s| {
        let reqs = &mut s.orders[0].operations[0].requirements;
        let mut secondary = reqs[0].clone();
        secondary.line_number = 2;
        secondary.is_primary = false;
        reqs.push(secondary);
    });
}

#[test]
fn scenario_01_rejects_setup_only_primary() {
    unsupported(|s| s.orders[0].operations[0].requirements[0].phase = RequirementPhase::SetupOnly);
}

#[test]
fn scenario_01_rejects_run_only_primary() {
    unsupported(|s| s.orders[0].operations[0].requirements[0].phase = RequirementPhase::RunOnly);
}

#[test]
fn scenario_01_rejects_per_segment_continuity() {
    unsupported(|s| {
        s.orders[0].operations[0].requirements[0].continuity = Continuity::AnyQualifiedPerSegment;
    });
}

#[test]
fn scenario_01_rejects_required_capabilities() {
    unsupported(|s| {
        s.capabilities.push(sched_core::Capability {
            id: key("skill"),
            durable_key: "skill".into(),
        });
        s.orders[0].operations[0].requirements[0].selector = ResourceSelector::Pool {
            group_id: key("shop"),
            required_capabilities: vec![key("skill")],
        };
    });
}

#[test]
fn scenario_01_ignores_setup_families_matrix_and_dispatch() -> Result<(), SchedError> {
    let mut input = single();
    input.orders[0].operations[0].base_setup_seconds = 1;
    let baseline = checked(&input)?;
    assert_eq!(windows(&baseline), [Some((0, 4))]);
    input.orders[0].operations[0].setup_family_id = Some(key("blue"));
    input.initial_setup_families.insert(key("saw"), key("red"));
    input.setup_matrix.push(SetupMatrixEntry {
        resource_id: key("saw"),
        from: SetupFrom::Family(key("red")),
        to_family_id: key("blue"),
        setup_seconds: 9,
    });
    for policy in [
        DispatchPolicy::PriorityEdd,
        DispatchPolicy::CriticalRatio,
        DispatchPolicy::SetupAwareEdd {
            lookahead_seconds: 5,
        },
    ] {
        input.config.dispatch_policy = policy;
        assert_eq!(checked(&input)?, baseline);
    }
    Ok(())
}

fn windows(result: &SchedulingResult) -> Vec<Option<(i64, i64)>> {
    result
        .operations
        .iter()
        .map(|op| {
            op.scheduled_start_s
                .zip(op.scheduled_end_s)
                .map(|(s, e)| (s.0, e.0))
        })
        .collect()
}

fn exceptions(result: &SchedulingResult) -> Vec<(ExceptionType, Option<i64>)> {
    result
        .exceptions
        .iter()
        .map(|e| (e.exception_type, e.timestamp_s.map(|t| t.0)))
        .collect()
}

fn pool_run(first: (i64, i64), second: (i64, i64), run: RunDuration) -> SchedulingSnapshot {
    let mut b = SnapshotBuilder::default();
    b.config(Direction::Forward, MaterialConstraintMode::Off, 10);
    let early = b.calendar("early", &[first]);
    let late = b.calendar("late", &[second]);
    let a = b.resource("a", &early);
    let z = b.resource("z", &late);
    let pool = b.pool("shop", &[a, z]);
    b.order("parts", 10, [operation("cut", 1, pool, run)]);
    b.bucket("all", 0, 10);
    b.build()
}

#[test]
fn scenario_02_touching_pool_shifts_cannot_share_a_run() -> Result<(), SchedError> {
    let mut input = pool_run((0, 4), (4, 8), RunDuration::FixedSeconds(6));
    for interruptible in [false, true] {
        input.orders[0].operations[0].run_interruptible = interruptible;
        let result = checked(&input)?;
        let op = &result.operations[0];
        assert_eq!(op.status, OperationScheduleStatus::Unscheduled);
        assert_eq!(op.blocking_reason, Some(ExceptionType::UnschedulableWindow));
        assert_eq!(op.run_seconds, 6);
        assert_eq!(windows(&result), [None]);
        assert!(result.bookings.is_empty());
        assert!(result.load_buckets.is_empty());
        assert_eq!(
            exceptions(&result),
            [(ExceptionType::UnschedulableWindow, None)]
        );
    }
    Ok(())
}

#[test]
fn scenario_02_pool_uses_the_member_that_can_fit_six_seconds() -> Result<(), SchedError> {
    let input = pool_run((0, 4), (0, 10), RunDuration::FixedSeconds(6));
    let result = checked(&input)?;
    assert_eq!(windows(&result), [Some((0, 6))]);
    assert_eq!(result.bookings.len(), 1);
    let run = &result.bookings[0];
    assert_eq!(
        (run.phase, run.start_s.0, run.end_s.0),
        (BookingPhase::Run, 0, 6)
    );
    assert_eq!(
        run.target,
        LoadTarget::Pool {
            group_id: key("shop"),
            required_capabilities: vec![],
        }
    );
    assert_eq!(result.load_buckets.len(), 1);
    let row = &result.load_buckets[0];
    assert_eq!(row.target, run.target);
    assert_eq!((row.load_seconds, row.capacity_seconds), (6, 14));
    assert!(result.exceptions.is_empty());
    Ok(())
}

#[test]
fn scenario_02_pool_keeps_the_earliest_finishing_member_in_backward_mode() -> Result<(), SchedError>
{
    let mut input = pool_run(
        (0, 10),
        (1, 8),
        RunDuration::RatePerHour(Decimal::from(600)),
    );
    input.resources[1].efficiency_factor = Decimal::from(2);
    // At 600 per hour a needs six seconds. At 1200 z needs three and
    // finishes at 4 despite opening later. Its last open second ends at 8.
    for (direction, expected) in [(Direction::Forward, (1, 4)), (Direction::Backward, (5, 8))] {
        input.config.direction = direction;
        let result = checked(&input)?;
        assert_eq!(windows(&result), [Some(expected)]);
        assert_eq!(result.operations[0].run_seconds, 3);
        assert_eq!(result.bookings.len(), 1);
        assert_eq!(result.load_buckets.len(), 1);
        let row = &result.load_buckets[0];
        assert_eq!(
            row.target,
            LoadTarget::Pool {
                group_id: key("shop"),
                required_capabilities: vec![],
            }
        );
        assert_eq!(result.bookings[0].target, row.target);
        assert_eq!((row.load_seconds, row.capacity_seconds), (3, 17));
        assert!(result.exceptions.is_empty());
    }
    Ok(())
}

#[test]
fn scenario_02_verifier_rejects_a_run_split_between_pool_members() -> Result<(), SchedError> {
    let input = pool_run((0, 4), (4, 10), RunDuration::FixedSeconds(6));
    let mut result = checked(&input)?;
    assert_eq!(windows(&result), [Some((4, 10))]);
    assert_eq!(result.bookings.len(), 1);
    // Keep the duration and bucket load. Each piece fits a different member.
    result.operations[0].scheduled_start_s = Some(SchedTime(0));
    result.operations[0].scheduled_end_s = Some(SchedTime(6));
    let mut first = result.bookings[0].clone();
    first.start_s = SchedTime(0);
    first.end_s = SchedTime(4);
    result.bookings[0].end_s = SchedTime(6);
    result.bookings.insert(0, first);
    let err = verify_schedule(&input, &result).expect_err("no member covers both pieces");
    assert!(err.is_calendar_violation(), "{err}");
    Ok(())
}

#[test]
fn scenario_02_inverse_working_day_bounds_specific_before_pool_member() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    b.config(Direction::Forward, MaterialConstraintMode::Off, 20);
    let early = b.calendar("early", &[(0, 10), (12, 16)]);
    let late = b.calendar("late", &[(15, 20)]);
    let a = b.resource("a", &early);
    let spare = b.resource("spare", &early);
    let z = b.resource("z", &late);
    let pool = b.pool("shop", &[a.clone(), spare, z]);
    let table = b.site_day_table("receiving", &[(0, 10, 2), (10, 20, 12)]);
    b.bucket("all", 0, 20);
    let cut = operation(
        "cut",
        1,
        ResourceSelector::Specific(a),
        RunDuration::RatePerHour(Decimal::from(1200)),
    );
    let mut pack = operation(
        "pack",
        1,
        pool,
        RunDuration::RatePerHour(Decimal::from(600)),
    );
    pack.run_interruptible = false;
    let first = b.order("components", 20, [cut]);
    let last = b.order("goods", 20, [pack]);
    b.edge(
        op_key(&first, "cut"),
        op_key(&last, "pack"),
        EdgeLag::WorkingDays {
            site_day_table_id: table,
            days: 1,
        },
    );
    let mut input = b.build();
    input.resources[0].efficiency_factor = Decimal::new(15, 1);
    // On a, cut takes 3600 / (1200 * 1.5) = 2 and pack takes 3600 / (600 * 1.5) = 4.
    // Only a can fit pack after the cutoff at 12. The inverse lag bounds cut at 9.
    for (direction, expected) in [
        (Direction::Forward, [(0, 2), (12, 16)]),
        (Direction::Backward, [(7, 9), (12, 16)]),
    ] {
        input.config.direction = direction;
        let result = checked(&input)?;
        assert_eq!(windows(&result), expected.map(Some));
        assert!(result.exceptions.is_empty());
        let resource = LoadTarget::Resource(key("a"));
        let pool = LoadTarget::Pool {
            group_id: key("shop"),
            required_capabilities: vec![],
        };
        let bookings: Vec<_> = result
            .bookings
            .iter()
            .map(|b| (&b.target, (b.start_s.0, b.end_s.0)))
            .collect();
        assert_eq!(bookings, [(&resource, expected[0]), (&pool, expected[1])]);
        // Each early machine contributes 14 seconds and the late machine adds 5.
        let loads: Vec<_> = result
            .load_buckets
            .iter()
            .map(|r| (&r.target, r.load_seconds, r.capacity_seconds))
            .collect();
        assert_eq!(loads, [(&resource, 2, 14), (&pool, 4, 33)]);
    }
    Ok(())
}

#[test]
fn scenario_02_missing_inverse_keeps_the_tardy_forward_window() -> Result<(), SchedError> {
    let (mut b, saw) = shop(20);
    let table = b.site_day_table("receiving", &[(0, 10, 2), (10, 20, 12)]);
    let a = b.order("components", 20, [fixed("cut", 1, &saw, 3)]);
    let c = b.order("goods", 13, [fixed("pack", 1, &saw, 2)]);
    b.edge(
        op_key(&a, "cut"),
        op_key(&c, "pack"),
        EdgeLag::WorkingDays {
            site_day_table_id: table,
            days: 1,
        },
    );
    let mut input = b.build();
    // Pack needs to start at 11. No nonnegative finish for cut makes that
    // cutoff, so its latest finish is zero, even though pack starts at 12.
    for direction in [Direction::Forward, Direction::Backward] {
        input.config.direction = direction;
        let result = checked(&input)?;
        assert_eq!(windows(&result), [Some((0, 3)), Some((12, 14))]);
        assert_eq!(result.operations[0].tardiness_seconds, 3);
        assert_eq!(result.operations[1].tardiness_seconds, 1);
        assert_eq!(
            exceptions(&result),
            [
                (ExceptionType::InsufficientLeadTime, Some(3)),
                (ExceptionType::InsufficientLeadTime, Some(14)),
                (ExceptionType::LateFinish, Some(14)),
            ]
        );
    }
    Ok(())
}

fn cut_and_inspect(wait_seconds: u64) -> SchedulingSnapshot {
    let (mut b, saw) = shop(10);
    let mut cut = fixed("cut", 1, &saw, 3);
    cut.wait_seconds = wait_seconds;
    b.order("parts", 20, [cut, fixed("inspect", 2, &saw, 0)]);
    b.build()
}

#[test]
fn scenario_02_backward_keeps_zero_work_at_the_horizon() -> Result<(), SchedError> {
    let mut input = cut_and_inspect(0);
    assert_eq!(windows(&checked(&input)?), [Some((0, 3)), Some((3, 3))]);
    input.config.direction = Direction::Backward;
    let result = checked(&input)?;
    assert_eq!(windows(&result), [Some((7, 10)), Some((10, 10))]);
    assert_eq!(
        result.operations[1].status,
        OperationScheduleStatus::Scheduled
    );
    assert!(result.exceptions.is_empty());
    Ok(())
}

#[test]
fn scenario_07_wall_lag_is_inverted_from_inspection_at_the_horizon() -> Result<(), SchedError> {
    let mut input = cut_and_inspect(2);
    assert_eq!(windows(&checked(&input)?), [Some((0, 3)), Some((5, 5))]);
    input.config.direction = Direction::Backward;
    let result = checked(&input)?;
    // Inspect at 10 leaves two seconds of passive wait after cut finishes at 8.
    assert_eq!(windows(&result), [Some((5, 8)), Some((10, 10))]);
    assert!(result.exceptions.is_empty());
    Ok(())
}

#[test]
fn scenario_02_backward_keeps_material_delay_on_the_waiting_operation() -> Result<(), SchedError> {
    let (mut builder, saw) = shop(13);
    let mut b = fixed("b", 2, &saw, 5);
    b.material_status = MaterialStatus::ReadyAt(SchedTime(8));
    let order = builder.order("parts", 10, [fixed("a", 1, &saw, 2), b]);
    let mut input = builder.build();
    input.config.material_mode = MaterialConstraintMode::On;
    // Five seconds of work on b leave a until second 5, even though b waits until 8.
    for (direction, first) in [(Direction::Forward, (0, 2)), (Direction::Backward, (3, 5))] {
        input.config.direction = direction;
        let result = checked(&input)?;
        assert_eq!(windows(&result), [Some(first), Some((8, 13))]);
        assert_eq!(result.operations[0].tardiness_seconds, 0);
        assert_eq!(result.operations[0].blocking_reason, None);
        assert_eq!(result.operations[1].tardiness_seconds, 3);
        assert_eq!(
            result.operations[1].blocking_reason,
            Some(ExceptionType::MaterialDelayed)
        );
        assert_eq!(
            exceptions(&result),
            [
                (ExceptionType::MaterialDelayed, Some(13)),
                (ExceptionType::LateFinish, Some(13)),
            ]
        );
        for e in &result.exceptions {
            assert_eq!(e.op_key, Some(op_key(&order, "b")));
        }
    }
    Ok(())
}

#[test]
fn scenario_02_pool_material_delay_keeps_the_predecessor_on_time() -> Result<(), SchedError> {
    let (mut b, saw) = shop(10);
    let early = b.calendar("early", &[(0, 3)]);
    let late = b.calendar("late", &[(5, 10)]);
    let first = b.resource("a", &early);
    let second = b.resource("b", &late);
    let pool = b.pool("shop", &[first, second]);
    let mut q = fixed("q", 1, &pool, 1);
    q.material_status = MaterialStatus::ReadyAt(SchedTime(4));
    let op = b.order("op", 10, [fixed("p", 1, &saw, 1)]);
    let oq = b.order("oq", 4, [q]);
    b.edge(op_key(&op, "p"), op_key(&oq, "q"), EdgeLag::WallSeconds(0));
    let mut input = b.build();
    input.config.material_mode = MaterialConstraintMode::On;
    // Member a can run q from 2 to 3, but only b opens after material arrives.
    for (direction, p) in [(Direction::Forward, (0, 1)), (Direction::Backward, (1, 2))] {
        input.config.direction = direction;
        let result = checked(&input)?;
        assert_eq!(windows(&result), [Some(p), Some((5, 6))]);
        assert_eq!(result.operations[0].tardiness_seconds, 0);
        assert_eq!(result.operations[0].blocking_reason, None);
        assert_eq!(result.operations[1].tardiness_seconds, 2);
        assert_eq!(
            result.operations[1].blocking_reason,
            Some(ExceptionType::MaterialDelayed)
        );
    }
    Ok(())
}

#[test]
fn scenario_02_pool_setup_and_specific_run_count_open_seconds() -> Result<(), SchedError> {
    let (mut b, saw) = shop(4);
    let spare = b.resource("spare", &key("open"));
    let pool = b.pool("shop", &[key("saw"), spare]);
    let mut cut = fixed("cut", 1, &saw, 1);
    cut.setup_family_id = Some(key("blue"));
    let mut trim = fixed("trim", 2, &pool, 2);
    trim.base_setup_seconds = 1;
    b.order("parts", 4, [cut, trim]);
    b.bucket("all", 0, 4);
    let result = checked(&b.build())?;
    assert_eq!(windows(&result), [Some((0, 1)), Some((1, 4))]);
    let loads: Vec<_> = result
        .load_buckets
        .iter()
        .map(|row| (row.load_seconds, row.capacity_seconds))
        .collect();
    assert_eq!(loads, [(1, 4), (3, 8)]);
    Ok(())
}

#[test]
fn scenario_02_overload_and_tardy_forward_fallback() -> Result<(), SchedError> {
    let (mut b, _) = shop(8);
    let spare = b.resource("spare", &key("open"));
    let pool = b.pool("shop", &[key("saw"), spare]);
    for (order, name) in [("a", "cut"), ("b", "trim"), ("c", "split")] {
        b.order(order, 3, [fixed(name, 1, &pool, 4)]);
    }
    b.bucket("first", 0, 4);
    let mut input = b.build();
    for direction in [Direction::Forward, Direction::Backward] {
        input.config.direction = direction;
        let result = checked(&input)?;
        assert_eq!(windows(&result), [Some((0, 4)); 3]);
        for op in &result.operations {
            assert_eq!(op.tardiness_seconds, 1);
            assert_eq!(
                op.blocking_reason,
                Some(ExceptionType::InsufficientLeadTime)
            );
        }
        assert_eq!(result.load_buckets.len(), 1);
        let load = &result.load_buckets[0];
        assert_eq!((load.load_seconds, load.capacity_seconds), (12, 8));
        assert_eq!(
            exceptions(&result),
            [
                (ExceptionType::InsufficientLeadTime, Some(4)),
                (ExceptionType::InsufficientLeadTime, Some(4)),
                (ExceptionType::InsufficientLeadTime, Some(4)),
                (ExceptionType::CapacityOverload, Some(0)),
                (ExceptionType::LateFinish, Some(4)),
                (ExceptionType::LateFinish, Some(4)),
                (ExceptionType::LateFinish, Some(4)),
            ]
        );
        let overload = &result.exceptions[3];
        assert_eq!(
            overload.target,
            Some(LoadTarget::Pool {
                group_id: key("shop"),
                required_capabilities: vec![],
            })
        );
        for (op, late) in result.operations.iter().zip(&result.exceptions[4..]) {
            assert_eq!(late.op_key.as_ref(), Some(&op.op_key));
        }
    }
    Ok(())
}

#[test]
fn scenario_07_rejects_cutoff_before_the_selected_day() {
    let outcomes = [0, 1].map(|days| {
        let (mut b, saw) = shop(50);
        let table = b.site_day_table("receiving", &[(0, 10, 5), (20, 30, 15), (40, 50, 45)]);
        let parts = b.order("a", 50, [fixed("cut", 1, &saw, 12)]);
        let goods = b.order("b", 50, [fixed("pack", 1, &saw, 1)]);
        b.edge(
            op_key(&parts, "cut"),
            op_key(&goods, "pack"),
            EdgeLag::WorkingDays {
                site_day_table_id: table,
                days,
            },
        );
        let input = b.build();
        schedule(&input).map(|result| {
            assert!(verify_schedule(&input, &result).is_ok());
            windows(&result)
        })
    });
    assert!(
        outcomes
            .iter()
            .all(|r| matches!(r, Err(e) if e.is_invalid_snapshot())),
        "days 0 and 1: {outcomes:?}"
    );
}

#[test]
fn scenario_07_saturday_overtime_to_monday_then_past_tuesday_holiday() -> Result<(), SchedError> {
    let (mut b, saw) = shop(60);
    // Ten seconds per model day. Friday, Monday and Wednesday receive goods.
    let table = b.site_day_table("receiving", &[(0, 10, 2), (30, 40, 32), (50, 60, 52)]);
    let a = b.order("a", 60, [fixed("cut", 1, &saw, 3)]);
    let b_ref = b.order("b", 60, [fixed("trim", 1, &saw, 2)]);
    let c = b.order("c", 56, [fixed("pack", 1, &saw, 1)]);
    let lag = EdgeLag::WorkingDays {
        site_day_table_id: table,
        days: 1,
    };
    b.edge(op_key(&a, "cut"), op_key(&b_ref, "trim"), lag.clone());
    b.edge(op_key(&b_ref, "trim"), op_key(&c, "pack"), lag);
    let mut input = b.build();
    input.orders[0].earliest_start_s = Some(SchedTime(10));
    assert_eq!(
        windows(&checked(&input)?),
        [Some((10, 13)), Some((32, 34)), Some((52, 53))]
    );
    input.config.direction = Direction::Backward;
    // Latest finishes are one second before Wednesday and Monday start.
    assert_eq!(
        windows(&checked(&input)?),
        [Some((26, 29)), Some((47, 49)), Some((55, 56))]
    );
    Ok(())
}

#[test]
fn scenario_07_passive_wait_move_and_queue_cross_closed_time() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    let cal = b.calendar("split", &[(0, 3), (7, 15)]);
    let saw = ResourceSelector::Specific(b.resource("saw", &cal));
    let mut cut = fixed("cut", 1, &saw, 2);
    cut.wait_seconds = 3;
    cut.move_seconds = 2;
    let mut trim = fixed("trim", 2, &saw, 2);
    trim.queue_seconds = 1;
    b.order("parts", 11, [trim, cut]);
    let mut input = b.build();
    let forward = checked(&input)?;
    assert_eq!(windows(&forward), [Some((0, 2)), Some((8, 10))]);
    assert_eq!(forward.bookings.len(), 2);
    input.config.direction = Direction::Backward;
    assert_eq!(windows(&checked(&input)?), [Some((1, 3)), Some((9, 11))]);
    Ok(())
}

#[test]
fn scenario_07_overflow_blocks_only_the_affected_operation() -> Result<(), SchedError> {
    let (mut b, saw) = shop(10);
    let table = b.site_day_table("last", &[(0, 10, 2)]);
    let a = b.order("a", 10, [fixed("cut", 1, &saw, 4)]);
    let c = b.order("b", 10, [fixed("pack", 1, &saw, 2)]);
    b.order("c", 10, [fixed("other", 1, &saw, 1)]);
    let pack = op_key(&c, "pack");
    b.edge(op_key(&a, "cut"), pack.clone(), EdgeLag::WallSeconds(7));
    let mut input = b.build();
    for lag in [
        EdgeLag::WallSeconds(7), // lag passes horizon
        EdgeLag::WallSeconds(5), // lag fits but work does not
        EdgeLag::WorkingDays {
            site_day_table_id: table,
            days: 1,
        },
    ] {
        input.precedence_edges[0].lag = lag;
        let result = checked(&input)?;
        assert_eq!(windows(&result), [Some((0, 4)), None, Some((0, 1))]);
        let held = &result.operations[1];
        assert_eq!(held.status, OperationScheduleStatus::Unscheduled);
        assert_eq!(
            held.blocking_reason,
            Some(ExceptionType::UnschedulableWindow)
        );
        assert_eq!(
            exceptions(&result),
            [(ExceptionType::UnschedulableWindow, None)]
        );
        assert_eq!(result.exceptions[0].op_key.as_ref(), Some(&pack));
    }
    Ok(())
}

#[test]
fn scenario_12_material_and_inter_order_supply_constrain_by_maximum() -> Result<(), SchedError> {
    let (mut b, saw) = shop(20);
    let mut cut = fixed("cut", 1, &saw, 2);
    cut.material_status = MaterialStatus::ReadyAt(SchedTime(5));
    let mut pack = fixed("pack", 1, &saw, 1);
    pack.material_status = MaterialStatus::ReadyAt(SchedTime(8));
    let a = b.order("a", 20, [cut]);
    let c = b.order("b", 8, [pack, fixed("ship", 2, &saw, 1)]);
    b.edge(
        op_key(&a, "cut"),
        op_key(&c, "pack"),
        EdgeLag::WallSeconds(2),
    );
    let mut input = b.build();
    let off = checked(&input)?;
    assert_eq!(windows(&off), [Some((0, 2)), Some((4, 5)), Some((5, 6))]);
    input.config.material_mode = MaterialConstraintMode::On;
    let on = checked(&input)?;
    assert_eq!(windows(&on), [Some((5, 7)), Some((9, 10)), Some((10, 11))]);
    assert_eq!(
        exceptions(&on),
        [
            (ExceptionType::MaterialDelayed, Some(7)),
            (ExceptionType::PredecessorDelayed, Some(10)),
            (ExceptionType::PredecessorDelayed, Some(11)),
            (ExceptionType::LateFinish, Some(11)),
        ]
    );
    input.orders[0].operations[0].material_status = MaterialStatus::UnknownBlocked;
    let held = checked(&input)?;
    assert_eq!(windows(&held), [None; 3]);
    assert!(held.bookings.is_empty());
    assert_eq!(
        exceptions(&held),
        [
            (ExceptionType::MaterialUnavailable, None),
            (ExceptionType::PredecessorUnscheduled, None),
            (ExceptionType::PredecessorUnscheduled, None),
        ]
    );
    for (op, exception) in held.operations.iter().zip(&held.exceptions) {
        assert_eq!(op.status, OperationScheduleStatus::Unscheduled);
        assert_eq!(op.blocking_reason, Some(exception.exception_type));
        assert_eq!(exception.op_key.as_ref(), Some(&op.op_key));
    }
    input.config.material_mode = MaterialConstraintMode::Off;
    assert_eq!(checked(&input)?, off);
    Ok(())
}
