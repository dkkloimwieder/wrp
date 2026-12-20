//! Check generated schedules across capacity modes, directions, shuffles and external key changes.

mod common;

use std::cell::Cell;
use std::collections::BTreeMap;

use proptest::collection::vec;
use proptest::prelude::{Just, Strategy, any, prop_oneof};
use proptest::sample::Index;
use proptest::strategy::ValueTree;
use proptest::test_runner::{
    Config, FileFailurePersistence, RngSeed, TestCaseError, TestRunner, contextualize_config,
};
use rust_decimal::Decimal;
use sched_core::fixture::{SnapshotBuilder, frozen, in_progress, op_key, operation};
use sched_core::{
    BookingPhase::{Run, Setup},
    CapacityMode, Direction, EdgeLag, ExceptionType, ExtKey, LoadTarget, LockedState,
    MaterialConstraintMode, MaterialStatus, OpKey, OperationScheduleStatus, PrecedenceEdge,
    PriorityPolicy, ResourceSelector, RunDuration, SchedError, SchedExceptionMessage,
    SchedOperation, SchedTime, SchedulingResult, SchedulingSnapshot, verify_schedule,
};

fn operations() -> impl Strategy<Value = SchedOperation> {
    let selector = prop_oneof![
        3 => proptest::sample::select(vec!["a", "b", "c"])
            .prop_map(|id| ResourceSelector::Specific(ExtKey(id.into()))),
        2 => Just(ResourceSelector::Group {
            group_id: ExtKey("group".into()),
            required_capabilities: vec![],
        }),
    ];
    let run = prop_oneof![
        1 => Just(RunDuration::FixedSeconds(0)),
        2 => (1..=12u64).prop_map(RunDuration::FixedSeconds),
        2 => (300..=3600u32).prop_map(|rate| RunDuration::RatePerHour(Decimal::from(rate))),
    ];
    let material = prop_oneof![
        3 => Just(MaterialStatus::NotRequired),
        2 => (0..=45i64).prop_map(|t| MaterialStatus::ReadyAt(SchedTime(t))),
        1 => Just(MaterialStatus::UnknownBlocked),
    ];
    (
        selector,
        run,
        prop_oneof![Just(0), 1..=8u64],
        any::<(bool, bool)>(),
        (0..=3u64, 0..=3u64, 0..=3u64),
        material,
        proptest::option::of((-5..=2i64).prop_map(SchedTime)),
    )
        .prop_map(
            |(
                selector,
                run,
                setup,
                (split_setup, split_run),
                (queue, movement, wait),
                material,
                prior,
            )| {
                // The containing route assigns unique identities and line numbers.
                let mut op = operation("", 1, selector, run);
                op.base_setup_s = setup;
                op.setup_interruptible = split_setup;
                op.run_interruptible = split_run;
                op.queue_s = queue;
                op.move_s = movement;
                op.wait_s = wait;
                op.material_status = material;
                op.prior_planned_start_at = prior;
                op
            },
        )
}

// In Infinite mode two independent orders fill the same shift and overload their target.
fn concurrent_orders(b: &mut SnapshotBuilder, grouped: bool, seconds: u32) {
    let split = i64::from(seconds);
    let cal = b.calendar("short", &[(0, split)]);
    let resource = b.resource("bench", &cal);
    let (selector, due, duration) = if grouped {
        // Bench [0,n) sorts before lathe [n,3n). The merged calendar could
        // hold 3n seconds. Only lathe can hold 2n, and two such jobs overload 3n.
        let end = seconds
            .checked_mul(3)
            .unwrap_or_else(|| unreachable!("generated shifts end by second 18"));
        let late = b.calendar("late", &[(split, i64::from(end))]);
        let lathe = b.resource("lathe", &late);
        let group = b.group("small", &[lathe, resource]);
        let whole = RunDuration::FixedSeconds(u64::from(end));
        b.order(
            "whole-shift",
            i64::from(end),
            [operation("both-shifts", 1, group.clone(), whole)],
        );
        (group, i64::from(end), end.abs_diff(seconds))
    } else {
        (ResourceSelector::Specific(resource), split, seconds)
    };
    for name in ["left", "right"] {
        let run = RunDuration::FixedSeconds(u64::from(duration));
        let job = if grouped { "late-only" } else { "bench-only" };
        b.order(name, due, [operation(job, 1, selector.clone(), run)]);
    }
}

// This pair has a dedicated group so random routes cannot consume its early gap.
fn parallel_jobs(b: &mut SnapshotBuilder, seconds: u32) {
    let cal = b.calendar("parallel", &[(0, 36)]);
    let left = b.resource("left-machine", &cal);
    let right = b.resource("right-machine", &cal);
    let group = b.group("parallel-group", &[right, left.clone()]);
    let run = RunDuration::FixedSeconds(u64::from(seconds));
    let mut lock = operation("reserved", 1, group.clone(), run.clone());
    lock.lock = Some(frozen(&left, &[(Setup, 8, 9), (Run, 9, 12)]));
    b.order("reserved", 12, [lock]);
    // Two jobs fit in parallel. The third misses its due time only in Finite.
    for name in ["one", "two", "three"] {
        b.order(
            name,
            i64::from(seconds),
            [operation("parallel", 1, group.clone(), run.clone())],
        );
    }
}

fn snapshots() -> impl Strategy<Value = SchedulingSnapshot> {
    let lag = prop_oneof![
        (0..=10u64).prop_map(EdgeLag::WallSeconds),
        (0..=2u32).prop_map(|days| EdgeLag::WorkingDays {
            site_day_table_id: ExtKey("receiving".into()),
            days
        }),
    ];
    let order = (
        vec((operations(), 0..=7u8, 0..=28i64, 2..=5u64), 1..=4),
        0..=9i32,
        prop_oneof![
            3 => Just(None),
            1 => (-3..=0i64).prop_map(|t| Some(SchedTime(t))),
            4 => (1..=20i64).prop_map(|t| Some(SchedTime(t))),
        ],
        -3..=60i64,
        vec((any::<Index>(), any::<Index>(), lag), 0..=2),
    );
    let resource = (
        (0..=4i64, 8..=12i64, 14..=20i64, 23..=29i64, 31..=35i64),
        5..=20i64,
    );
    (
        prop_oneof![
            Just((Direction::Forward, None)),
            Just((Direction::Backward, None)),
            Just((Direction::Forward, Some(PriorityPolicy::DueDate))),
            Just((Direction::Forward, Some(PriorityPolicy::PriorityDueDate))),
            Just((Direction::Forward, Some(PriorityPolicy::CriticalRatio))),
        ],
        prop_oneof![
            Just(MaterialConstraintMode::Off),
            Just(MaterialConstraintMode::On)
        ],
        36..=50i64,
        proptest::array::uniform3(resource),
        (0..=10i64, 10..=20i64, 20..=30i64, 30..=36i64),
        vec(order, 2..=4),
        any::<[bool; 4]>(),
        proptest::option::of((any::<bool>(), 1..=6u32)),
        proptest::option::of(1..=6u32),
    )
        .prop_map(
            |(
                (direction, policy),
                mode,
                horizon,
                resources,
                (c0, c1, c2, c3),
                orders,
                membership,
                concurrent,
                parallel,
            )| {
                let mut b = SnapshotBuilder::default();
                b.config(direction, mode, horizon);
                if let Some(policy) = policy {
                    b.finite(policy);
                }
                let mut members = Vec::new();
                for (name, (windows, _)) in ["a", "b", "c"].into_iter().zip(resources) {
                    let (start, end, second, close, last) = windows;
                    let cal = b.calendar(
                        &format!("shift-{name}"),
                        &[(start, 6), (6, end), (second, close), (last, horizon)],
                    );
                    members.push(b.resource(name, &cal));
                }
                // Group capacity comes from zero to three working members.
                // The subset may be empty or contain only the closed resource.
                let closed = b.calendar("closed", &[]);
                members.push(b.resource("offline", &closed));
                let selected: Vec<_> = members
                    .into_iter()
                    .zip(membership)
                    .filter_map(|(id, include)| include.then_some(id))
                    .collect();
                b.group("group", &selected);
                b.site_day_table(
                    "receiving",
                    &[(0, 10, c0), (10, 20, c1), (20, 30, c2), (30, 36, c3)],
                );
                b.bucket("early", 0, 20);
                b.bucket("middle", 10, 30);
                b.bucket("whole", 0, horizon);

                let mut constraints = Vec::new();
                for (i, (route, priority, release, due, incoming)) in orders.into_iter().enumerate()
                {
                    let route =
                        (1..)
                            .zip(route)
                            .map(|(line, (mut op, lock_type, start, total))| {
                                op.line_number = line;
                                // Reuse operation identities across orders to exercise C16 on every shuffle.
                                op.durable_key = format!("op-{line}");
                                op.op_id = ExtKey(op.durable_key.clone());
                                let assigned = match &op.requirements[0].selector {
                                    ResourceSelector::Specific(id) => Some(id),
                                    ResourceSelector::Group { .. } => {
                                        selected.iter().find(|id| id.0 != "offline")
                                    }
                                };
                                if let Some(id) = assigned {
                                    if lock_type == 0 {
                                        // At most four seconds left. Every active first shift
                                        // includes [4,8), even at minimum availability.
                                        op.run_duration = RunDuration::FixedSeconds(total);
                                        op.lock = Some(in_progress(id, -1, 1));
                                    } else if lock_type == 1 {
                                        // End <= 33 and every horizon is at least 36.
                                        let setup_end = start
                                            .checked_add(1)
                                            .unwrap_or_else(|| unreachable!("start <= 28"));
                                        let end = start
                                            .checked_add(5)
                                            .unwrap_or_else(|| unreachable!("start <= 28"));
                                        op.lock = Some(frozen(
                                            id,
                                            &[(Setup, start, setup_end), (Run, setup_end, end)],
                                        ));
                                    }
                                }
                                op
                            });
                    b.order(&format!("order-{i}"), due, route);
                    constraints.push((priority, release, incoming));
                }
                if let Some((grouped, seconds)) = concurrent {
                    concurrent_orders(&mut b, grouped, seconds);
                }
                if let Some(seconds) = parallel {
                    parallel_jobs(&mut b, seconds);
                }
                let mut snapshot = b.build();
                for (r, (_, efficiency)) in snapshot.resources.iter_mut().zip(resources) {
                    r.efficiency_factor = Decimal::new(efficiency, 1);
                }
                let mut previous = Vec::<OpKey>::new();
                for (order, (priority, release, incoming)) in
                    snapshot.orders.iter_mut().zip(constraints)
                {
                    order.priority = priority;
                    order.earliest_start_at = release;
                    // Every route is nonempty. Only earlier orders can supply this one.
                    let current: Vec<_> = order
                        .operations
                        .iter()
                        .map(|op| op_key(&order.order_ref, &op.op_id.0))
                        .collect();
                    if !previous.is_empty() {
                        for (from, to, lag) in incoming {
                            snapshot.precedence_edges.push(PrecedenceEdge {
                                predecessor: from.get(&previous).clone(),
                                successor: to.get(&current).clone(),
                                lag,
                            });
                        }
                    }
                    previous.extend(current);
                }
                snapshot
            },
        )
}

fn non_overload_exceptions(result: &SchedulingResult) -> Vec<&SchedExceptionMessage> {
    result
        .exceptions
        .iter()
        .filter(|e| e.exception_type != ExceptionType::CapacityOverload)
        .collect()
}

fn check_other_direction(
    snapshot: &SchedulingSnapshot,
    result: &SchedulingResult,
) -> Result<Option<SchedulingResult>, SchedError> {
    if snapshot.config.capacity_mode == CapacityMode::Finite {
        return Ok(None);
    }
    let mut opposite = snapshot.clone();
    opposite.config.direction = match snapshot.config.direction {
        Direction::Forward => Direction::Backward,
        Direction::Backward => Direction::Forward,
    };
    let other = common::checked(&opposite)?;
    assert_eq!(result.operations.len(), other.operations.len());
    for (a, b) in result.operations.iter().zip(&other.operations) {
        assert_eq!(a.op_key, b.op_key);
        assert_eq!(
            (a.status, a.late_s, a.status_reason),
            (b.status, b.late_s, b.status_reason),
            "direction changed the outcome for {:?}",
            a.op_key
        );
    }
    // Canonical order lets us compare every field and preserve multiplicity.
    // Each verifier checks overloads against its own direction's bucket rows.
    assert_eq!(
        non_overload_exceptions(result),
        non_overload_exceptions(&other)
    );
    Ok(Some(other))
}

// Prefer a one-second shift across a positive release. If no such operation
// exists, move any scheduled operation to one second before its lower bound.
fn check_early_start_mutation(s: &SchedulingSnapshot, result: &SchedulingResult) -> bool {
    let candidate = result
        .operations
        .iter()
        .enumerate()
        .filter_map(|(index, op)| {
            if op.status != OperationScheduleStatus::Scheduled {
                return None;
            }
            let start = op.scheduled_start_at?;
            let order = s
                .orders
                .iter()
                .find(|o| o.order_ref == op.op_key.order_ref)?;
            let bound = order
                .earliest_start_at
                .unwrap_or(SchedTime(0))
                .max(SchedTime(0));
            Some((index, start, bound))
        })
        .max_by_key(|(_, start, bound)| (bound.0 > 0, start == bound));
    let Some((index, start, bound)) = candidate else {
        return false;
    };
    let mut changed = result.clone();
    let op = &mut changed.operations[index];
    let shift = start
        .0
        .checked_sub(bound.0)
        .and_then(|d| d.checked_add(1))
        .unwrap_or_else(|| unreachable!("generated start and bound are within the small horizon"));
    let earlier = |t: SchedTime| {
        SchedTime(
            t.0.checked_sub(shift)
                .unwrap_or_else(|| unreachable!("shifted times are at least -1")),
        )
    };
    op.scheduled_start_at = Some(earlier(start));
    op.scheduled_end_at = op.scheduled_end_at.map(earlier);
    for booking in &mut changed.bookings {
        if booking.op_key == op.op_key {
            booking.start_at = earlier(booking.start_at);
            booking.end_at = earlier(booking.end_at);
        }
    }
    // Finite occupancy is checked before precedence, so a move onto the previous
    // job reports the collision. Every other check comes after order precedence.
    let op = &result.operations[index];
    let moved = changed.operations[index].scheduled_start_at..op.scheduled_start_at;
    let target = result.bookings.iter().find(|b| b.op_key == op.op_key);
    let collides = s.config.capacity_mode == CapacityMode::Finite
        && target.is_some_and(|own| {
            result.operations.iter().any(|o| {
                o.op_key != op.op_key
                    && o.scheduled_start_at < moved.end
                    && o.scheduled_end_at > moved.start
                    && result
                        .bookings
                        .iter()
                        .any(|b| b.op_key == o.op_key && b.target == own.target)
            })
        });
    let check = verify_schedule(s, &changed);
    assert!(
        matches!(&check, Err(e) if e.is_precedence_violation()
            || (collides && e.is_concurrency_violation())),
        "{:?}: {check:?}",
        result.operations[index].op_key
    );
    true
}

#[test]
fn generator_coverage() -> Result<(), Box<dyn std::error::Error>> {
    let mut runner = TestRunner::new(Config {
        rng_seed: RngSeed::Fixed(137),
        ..Config::default()
    });
    let strategy = snapshots();
    let mut counts = BTreeMap::new();
    let mut hit = |event: &'static str| {
        let count = counts.entry(event).or_insert(0usize);
        *count = count
            .checked_add(1)
            .unwrap_or_else(|| unreachable!("bounded sample count overflow"));
    };
    for _ in 0..512 {
        let s = strategy
            .new_tree(&mut runner)
            .map_err(|e| e.to_string())?
            .current();
        let result = common::checked(&s)?;
        let other = check_other_direction(&s, &result)?;
        for op in s.orders.iter().flat_map(|o| &o.operations) {
            match op.lock {
                Some(LockedState::FrozenSchedule { .. }) => hit("frozen"),
                Some(LockedState::InProgress { .. }) => hit("in progress"),
                None => {}
            }
        }
        for e in &result.exceptions {
            match e.exception_type {
                ExceptionType::LockedOverlap => hit("locked overlap"),
                ExceptionType::LockedPrecedenceViolation => hit("locked precedence"),
                ExceptionType::LockedMaterialViolation => hit("locked material"),
                ExceptionType::LockedLate => hit("locked late"),
                ExceptionType::CapacityConstrained => hit("capacity constrained"),
                _ => {}
            }
        }
        if s.config.capacity_mode == CapacityMode::Finite {
            hit(match s.config.priority_policy {
                PriorityPolicy::DueDate => "finite DueDate",
                PriorityPolicy::PriorityDueDate => "finite PriorityDueDate",
                PriorityPolicy::CriticalRatio => "finite CriticalRatio",
                PriorityPolicy::SetupAwareDueDate { .. } => {
                    unreachable!("unsupported policy generated")
                }
            });
            let jobs: Vec<_> = result
                .bookings
                .iter()
                .filter(|b| {
                    b.op_key.op_id.0 == "parallel" && matches!(b.target, LoadTarget::Resource(_))
                })
                .collect();
            if jobs.iter().any(|a| {
                jobs.iter()
                    .any(|b| a.target != b.target && a.start_at < b.end_at && b.start_at < a.end_at)
            }) {
                hit("parallel group bookings");
            }
            if result.bookings.iter().any(|lock| {
                lock.op_key.op_id.0 == "reserved"
                    && lock.phase == Setup
                    && jobs
                        .iter()
                        .any(|b| b.target == lock.target && b.end_at <= lock.start_at)
            }) {
                hit("gap before lock");
            }
        }
        if check_early_start_mutation(&s, &result) {
            hit("early start mutation");
        }
        // Equality alone could be a coincidence, e.g. the calendar opens at release.
        for (i, order) in s.orders.iter().enumerate() {
            let Some(release) = order.earliest_start_at.filter(|t| t.0 > 0) else {
                continue;
            };
            let mut relaxed = s.clone();
            relaxed.orders[i].earliest_start_at = None;
            let earlier = common::checked(&relaxed)?;
            for (op, alternative) in result.operations.iter().zip(&earlier.operations) {
                if op.op_key.order_ref == order.order_ref
                    && op.scheduled_start_at == Some(release)
                    && alternative.scheduled_start_at.is_some_and(|t| t < release)
                {
                    assert_eq!(op.op_key, alternative.op_key);
                    hit("held by order release");
                }
            }
        }
        for op in &result.operations {
            // These independent fixed runs have no material or release delay.
            // A start at n proves the 2n run used lathe, second by durable key.
            if op.op_key.op_id.0 == "late-only" && op.status == OperationScheduleStatus::Scheduled {
                let split = SchedTime(i64::try_from(op.run_s / 2)?);
                assert_eq!(op.scheduled_start_at, Some(split));
                hit("group chose second member by durable key");
            }
            if op.status != OperationScheduleStatus::Unscheduled {
                continue;
            }
            match op.status_reason {
                Some(ExceptionType::MaterialUnavailable) => hit("material"),
                Some(ExceptionType::PredecessorUnscheduled) => hit("predecessor"),
                Some(ExceptionType::NoFitInHorizon) => {
                    hit("window");
                    if op.op_key.op_id.0 == "both-shifts" {
                        hit("merged calendar fits but no single member does");
                    }
                }
                Some(ExceptionType::NoQualifiedResource) => {
                    // Only the randomly populated group can have no availability.
                    if s.resource_groups[0].member_resource_ids.is_empty() {
                        hit("empty group");
                    } else {
                        hit("every member closed");
                    }
                }
                reason => unreachable!("unexpected unscheduled reason {reason:?}"),
            }
        }
        for row in &result.load_buckets {
            if matches!(row.target, LoadTarget::Group { .. })
                && row.capacity_s > row.bucket_end_at.0.abs_diff(row.bucket_start_at.0)
            {
                hit("parallel group capacity");
            }
            if row.load_s > row.capacity_s {
                match row.target {
                    LoadTarget::Resource(_) => hit("resource overload"),
                    LoadTarget::Group { .. } => hit("group overload"),
                }
            }
        }
        for edge in &s.precedence_edges {
            if matches!(edge.lag, EdgeLag::WorkingDays { .. }) {
                hit("working days");
            }
        }
        if let Some(other) = other
            && s.config.direction == Direction::Backward
        {
            for (later, earlier) in result.operations.iter().zip(&other.operations) {
                if let (Some(b), Some(f)) = (later.scheduled_start_at, earlier.scheduled_start_at)
                    && b > f
                {
                    hit("moved backward");
                }
            }
        }
    }
    eprintln!("512 snapshots with seed 137: {counts:?}");
    for event in [
        "finite DueDate",
        "finite PriorityDueDate",
        "finite CriticalRatio",
        "frozen",
        "in progress",
        "locked overlap",
        "locked precedence",
        "locked material",
        "locked late",
        "capacity constrained",
        "parallel group bookings",
        "gap before lock",
        "material",
        "predecessor",
        "window",
        "empty group",
        "every member closed",
        "merged calendar fits but no single member does",
        "group chose second member by durable key",
        "resource overload",
        "group overload",
        "parallel group capacity",
        "working days",
        "moved backward",
        "held by order release",
        "early start mutation",
    ] {
        assert!(
            counts.get(event).copied().unwrap_or_default() >= 2,
            "too few occurrences of {event}: {counts:?}"
        );
    }
    Ok(())
}

#[test]
fn schedules_verify_and_are_shuffle_invariant() -> Result<(), Box<dyn std::error::Error>> {
    let config = contextualize_config(Config {
        cases: 256,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
            "tests/property.regressions",
        ))),
        ..Config::default()
    });
    let cases = config.cases;
    let successes = Cell::new(0u32);
    let mut runner = TestRunner::new(config);
    runner.run(&(snapshots(), any::<[u8; 32]>()), |(snapshot, seed)| {
        // By construction all generated inputs are valid, even if work cannot fit.
        let result = common::keys::check_shuffle_and_replacement(snapshot.clone(), seed)?;
        check_other_direction(&snapshot, &result)?;
        check_early_start_mutation(&snapshot, &result);
        successes.set(
            successes
                .get()
                .checked_add(1)
                .ok_or_else(|| TestCaseError::fail("case counter overflow"))?,
        );
        Ok(())
    })?;
    assert!(
        cases > 0 && successes.get() >= cases,
        "verified {} of {cases} cases",
        successes.get()
    );
    Ok(())
}
