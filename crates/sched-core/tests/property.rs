//! Check generated schedules across directions, input shuffles and early-start mutations.

mod common;

use std::cell::Cell;
use std::collections::BTreeMap;

use proptest::collection::vec;
use proptest::prelude::{Just, Strategy, any, prop_assert_eq, prop_oneof};
use proptest::sample::Index;
use proptest::strategy::ValueTree;
use proptest::test_runner::{
    Config, FileFailurePersistence, RngSeed, TestCaseError, TestRunner, contextualize_config,
};
use rust_decimal::Decimal;
use sched_core::fixture::{SnapshotBuilder, op_key, operation};
use sched_core::{
    Direction, EdgeLag, ExceptionType, ExtKey, LoadTarget, MaterialConstraintMode, MaterialStatus,
    OpKey, OperationScheduleStatus, PrecedenceEdge, ResourceSelector, RunDuration, SchedError,
    SchedException, SchedOperation, SchedTime, SchedulingResult, SchedulingSnapshot,
    verify_schedule,
};

fn operations() -> impl Strategy<Value = SchedOperation> {
    let selector = prop_oneof![
        3 => proptest::sample::select(vec!["a", "b", "c"])
            .prop_map(|id| ResourceSelector::Specific(ExtKey(id.into()))),
        2 => Just(ResourceSelector::Pool {
            group_id: ExtKey("pool".into()),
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
                op.base_setup_seconds = setup;
                op.setup_interruptible = split_setup;
                op.run_interruptible = split_run;
                op.queue_seconds = queue;
                op.move_seconds = movement;
                op.wait_seconds = wait;
                op.material_status = material;
                op.prior_planned_start_s = prior;
                op
            },
        )
}

// Two independent orders fill the same shift and overload their target.
fn concurrent_orders(b: &mut SnapshotBuilder, pooled: bool, seconds: u32) {
    let split = i64::from(seconds);
    let cal = b.calendar("short", &[(0, split)]);
    let resource = b.resource("bench", &cal);
    let (selector, due, duration) = if pooled {
        // Bench [0,n) sorts before lathe [n,3n). The merged calendar could
        // hold 3n seconds. Only lathe can hold 2n, and two such jobs overload 3n.
        let end = seconds
            .checked_mul(3)
            .unwrap_or_else(|| unreachable!("generated shifts end by second 18"));
        let late = b.calendar("late", &[(split, i64::from(end))]);
        let lathe = b.resource("lathe", &late);
        let pool = b.pool("small", &[lathe, resource]);
        let whole = RunDuration::FixedSeconds(u64::from(end));
        b.order(
            "whole-shift",
            i64::from(end),
            [operation("both-shifts", 1, pool.clone(), whole)],
        );
        (pool, i64::from(end), end.abs_diff(seconds))
    } else {
        (ResourceSelector::Specific(resource), split, seconds)
    };
    for name in ["left", "right"] {
        let run = RunDuration::FixedSeconds(u64::from(duration));
        let job = if pooled { "late-only" } else { "bench-only" };
        b.order(name, due, [operation(job, 1, selector.clone(), run)]);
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
        vec(operations(), 1..=4),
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
        prop_oneof![Just(Direction::Forward), Just(Direction::Backward)],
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
    )
        .prop_map(
            |(
                direction,
                mode,
                horizon,
                resources,
                (c0, c1, c2, c3),
                orders,
                membership,
                concurrent,
            )| {
                let mut b = SnapshotBuilder::default();
                b.config(direction, mode, horizon);
                let mut members = Vec::new();
                for (name, (windows, _)) in ["a", "b", "c"].into_iter().zip(resources) {
                    let (start, end, second, close, last) = windows;
                    let cal = b.calendar(
                        &format!("shift-{name}"),
                        &[(start, 6), (6, end), (second, close), (last, horizon)],
                    );
                    members.push(b.resource(name, &cal));
                }
                // Pool capacity comes from zero to three working members.
                // The subset may be empty or contain only the closed resource.
                let closed = b.calendar("closed", &[]);
                members.push(b.resource("offline", &closed));
                let selected: Vec<_> = members
                    .into_iter()
                    .zip(membership)
                    .filter_map(|(id, include)| include.then_some(id))
                    .collect();
                b.pool("pool", &selected);
                b.site_day_table(
                    "receiving",
                    &[(0, 10, c0), (10, 20, c1), (20, 30, c2), (30, 36, c3)],
                );
                b.bucket("early", 0, 20);
                b.bucket("middle", 10, 30);
                b.bucket("whole", 0, horizon);

                let mut constraints = Vec::new();
                for (i, (mut route, release, due, incoming)) in orders.into_iter().enumerate() {
                    for (line, op) in (1..).zip(&mut route) {
                        op.line_number = line;
                        // Reuse operation identities across orders to exercise C16 on every shuffle.
                        op.durable_key = format!("op-{line}");
                        op.op_id = ExtKey(op.durable_key.clone());
                    }
                    b.order(&format!("order-{i}"), due, route);
                    constraints.push((release, incoming));
                }
                if let Some((pooled, seconds)) = concurrent {
                    concurrent_orders(&mut b, pooled, seconds);
                }
                let mut snapshot = b.build();
                for (r, (_, efficiency)) in snapshot.resources.iter_mut().zip(resources) {
                    r.efficiency_factor = Decimal::new(efficiency, 1);
                }
                let mut previous = Vec::<OpKey>::new();
                for (order, (release, incoming)) in snapshot.orders.iter_mut().zip(constraints) {
                    order.earliest_start_s = release;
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

fn non_overload_exceptions(result: &SchedulingResult) -> Vec<&SchedException> {
    result
        .exceptions
        .iter()
        .filter(|e| e.exception_type != ExceptionType::CapacityOverload)
        .collect()
}

// Return the generated direction first so the mutation and shuffle still use it.
fn checked_both_directions(
    snapshot: &SchedulingSnapshot,
) -> Result<(SchedulingResult, SchedulingResult), SchedError> {
    let result = common::checked(snapshot)?;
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
            (a.status, a.tardiness_seconds, a.blocking_reason),
            (b.status, b.tardiness_seconds, b.blocking_reason),
            "direction changed the outcome for {:?}",
            a.op_key
        );
    }
    // Canonical order lets us compare every field and preserve multiplicity.
    // Each verifier checks overloads against its own direction's bucket rows.
    assert_eq!(
        non_overload_exceptions(&result),
        non_overload_exceptions(&other)
    );
    Ok((result, other))
}

// Prefer a one-second shift across a positive release. If no such operation
// exists, move any scheduled operation to one second before its lower bound.
fn check_early_start_mutation(s: &SchedulingSnapshot, result: &SchedulingResult) -> bool {
    let candidate = result
        .operations
        .iter()
        .enumerate()
        .filter_map(|(index, op)| {
            let start = op.scheduled_start_s?;
            let order = s
                .orders
                .iter()
                .find(|o| o.order_ref == op.op_key.order_ref)?;
            let bound = order
                .earliest_start_s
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
    op.scheduled_start_s = Some(earlier(start));
    op.scheduled_end_s = op.scheduled_end_s.map(earlier);
    for booking in &mut changed.bookings {
        if booking.op_key == op.op_key {
            booking.start_s = earlier(booking.start_s);
            booking.end_s = earlier(booking.end_s);
        }
    }
    // Placement and bucket checks may also fail, but order precedence is checked first.
    let check = verify_schedule(s, &changed);
    assert!(
        matches!(&check, Err(e) if e.is_precedence_violation()),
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
        let (result, other) = checked_both_directions(&s)?;
        if check_early_start_mutation(&s, &result) {
            hit("early start mutation");
        }
        // Equality alone could be a coincidence, e.g. the calendar opens at release.
        for (i, order) in s.orders.iter().enumerate() {
            let Some(release) = order.earliest_start_s.filter(|t| t.0 > 0) else {
                continue;
            };
            let mut relaxed = s.clone();
            relaxed.orders[i].earliest_start_s = None;
            let earlier = common::checked(&relaxed)?;
            for (op, alternative) in result.operations.iter().zip(&earlier.operations) {
                if op.op_key.order_ref == order.order_ref
                    && op.scheduled_start_s == Some(release)
                    && alternative.scheduled_start_s.is_some_and(|t| t < release)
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
                let split = SchedTime(i64::try_from(op.run_seconds / 2)?);
                assert_eq!(op.scheduled_start_s, Some(split));
                hit("pool chose second member by durable key");
            }
            if op.status != OperationScheduleStatus::Unscheduled {
                continue;
            }
            match op.blocking_reason {
                Some(ExceptionType::MaterialUnavailable) => hit("material"),
                Some(ExceptionType::PredecessorUnscheduled) => hit("predecessor"),
                Some(ExceptionType::UnschedulableWindow) => {
                    hit("window");
                    if op.op_key.op_id.0 == "both-shifts" {
                        hit("merged calendar fits but no single member does");
                    }
                }
                Some(ExceptionType::NoQualifiedResource) => {
                    // Only the randomly populated pool can have no availability.
                    if s.resource_groups[0].member_resource_ids.is_empty() {
                        hit("empty pool");
                    } else {
                        hit("every member closed");
                    }
                }
                reason => unreachable!("unexpected unscheduled reason {reason:?}"),
            }
        }
        for row in &result.load_buckets {
            if matches!(row.target, LoadTarget::Pool { .. })
                && row.capacity_seconds > row.bucket_end_s.0.abs_diff(row.bucket_start_s.0)
            {
                hit("parallel pool capacity");
            }
            if row.load_seconds > row.capacity_seconds {
                match row.target {
                    LoadTarget::Resource(_) => hit("resource overload"),
                    LoadTarget::Pool { .. } => hit("pool overload"),
                }
            }
        }
        for edge in &s.precedence_edges {
            if matches!(edge.lag, EdgeLag::WorkingDays { .. }) {
                hit("working days");
            }
        }
        if s.config.direction == Direction::Backward {
            for (later, earlier) in result.operations.iter().zip(&other.operations) {
                if let (Some(b), Some(f)) = (later.scheduled_start_s, earlier.scheduled_start_s)
                    && b > f
                {
                    hit("moved backward");
                }
            }
        }
    }
    eprintln!("512 snapshots with seed 137: {counts:?}");
    for event in [
        "material",
        "predecessor",
        "window",
        "empty pool",
        "every member closed",
        "merged calendar fits but no single member does",
        "pool chose second member by durable key",
        "resource overload",
        "pool overload",
        "parallel pool capacity",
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
    runner.run(&(snapshots(), any::<[u8; 32]>()), |(mut snapshot, seed)| {
        // By construction all generated inputs are valid, even if work cannot fit.
        let (result, _) = checked_both_directions(&snapshot)?;
        check_early_start_mutation(&snapshot, &result);
        successes.set(
            successes
                .get()
                .checked_add(1)
                .ok_or_else(|| TestCaseError::fail("case counter overflow"))?,
        );
        common::shuffle(&mut snapshot, seed);
        prop_assert_eq!(common::checked(&snapshot)?, result);
        Ok(())
    })?;
    assert!(
        cases > 0 && successes.get() >= cases,
        "verified {} of {cases} cases",
        successes.get()
    );
    Ok(())
}
