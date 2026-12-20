//! Independent checks against raw inputs in both capacity modes (section 4.5).
//!
//! Return the first error in this order:
//! 1. Check snapshot inputs before result coverage. Resolve lock references
//!    before checking lock horizons, in order of durable order key and line.
//! 2. Compare locks by booking in both modes. In finite mode, keep unlocked
//!    bookings out of lock windows and all other bookings out of each
//!    unlocked operation's window on the same resource from time zero.
//! 3. For each unlocked operation, check the order's earliest start (at
//!    least zero) before status, `late_s` and reason agreement, bookings,
//!    calendar coverage, assignment policy, phase order and envelope.
//! 4. Edge precedence using snapshot lock windows, then material, then group
//!    availability and durations.
//! 5. Integrity of all locks, then locked lateness, sparse load rows from zero
//!    and the full multiset of exceptions.
//!
//! The verifier does not recompute latest finishes. Each latest finish
//! is at or before the order's due time, even for a nonfinal operation.
//!
//! Use identity order for result checks and phase then time within each
//! operation. Explicit edges supplement routing edges, including parallel
//! constraints. Check lags by successor, predecessor, then wall seconds before working days
//! (table and count). Check predecessor status after all lags. Result vector
//! order never determines which check fails.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;

use crate::{
    AssignmentPolicy, BookingPhase, CapacityMode, Direction, EdgeLag, ExceptionType, ExtKey,
    LoadBucketDef, LoadTarget, LockedState, MaterialConstraintMode, MaterialStatus, OpKey,
    OperationScheduleStatus, PrecedenceEdge, PriorityPolicy, RequirementPhase, ResourceBooking,
    ResourceSelector, RunDuration, SchedError, SchedOperation, SchedTime, ScheduledOperation,
    SchedulingResult, SchedulingSnapshot, SiteWorkingDay, TimeInterval, duration, error, intervals,
};

/// Checks the proposed result without calling validation or either scheduling pass.
///
/// Resolve references, calendars and dependencies directly from the snapshot.
/// Only interval and duration primitives are shared with placement. Check
/// phase unions, assignment policy, envelopes, durations and blocking constraints.
/// A finite group booking must name the same member throughout. Infinite
/// group bookings need one member that satisfies every placement check.
/// Frozen segments must match exactly. Work in progress may be segmented
/// differently if each phase preserves the same disjoint union.
/// Check `late_s` against the due-time lower bound and match all exceptions
/// by type, order, operation, target, timestamp and count. Ignore reason text.
/// Do not search for placements or infer selection order, waiting, latest
/// finishes, the exact value of `late_s` or root causes.
///
/// # Errors
///
/// Use [SchedError::is_invalid_snapshot] for malformed snapshot data and
/// [SchedError::is_invalid_result] for malformed results or wrong statuses.
/// A changed lock gives [SchedError::is_lock_violation]. Finite contention
/// or an unreported finite lock overlap gives [SchedError::is_concurrency_violation].
pub(crate) fn verify_schedule(
    snapshot: &SchedulingSnapshot,
    result: &SchedulingResult,
) -> Result<(), SchedError> {
    let config = &snapshot.config;
    let finite = config.capacity_mode == CapacityMode::Finite;
    if finite {
        if config.direction == Direction::Backward {
            return Err(error::unsupported_feature("backward finite scheduling"));
        }
        if matches!(
            config.priority_policy,
            PriorityPolicy::SetupAwareDueDate { .. }
        ) {
            return Err(error::unsupported_feature("setup-aware selection"));
        }
        if !snapshot.setup_matrix.is_empty() {
            return Err(error::unsupported_feature("finite setup matrix"));
        }
    }
    if config.horizon_end_at <= SchedTime(0) {
        return Err(error::invalid_snapshot("nonpositive scheduling horizon"));
    }
    let buckets = index(&snapshot.load_buckets, |b| &b.bucket_id, "bucket")?;
    if buckets.values().any(|b| b.start_at >= b.end_at) {
        return Err(error::invalid_snapshot("empty or reversed load bucket"));
    }
    let targets = projections(snapshot)?;
    let (mut ops, edges) = routing(snapshot, result, &targets)?;
    for booking in &result.bookings {
        let op = ops
            .get_mut(&booking.op_key)
            .ok_or_else(|| error::missing_reference("booking for unknown operation"))?;
        op.bookings.push(booking);
    }
    let overlaps = check_concurrency(&mut ops, result, finite)?;
    for op in ops.values_mut().filter(|op| op.lock.is_none()) {
        check_order_start(op)?;
        op.check_placement(config.horizon_end_at, finite)?;
    }
    let precedence = check_precedence(config.horizon_end_at, &ops, edges)?;
    let material_on = config.material_mode == MaterialConstraintMode::On;
    for op in ops.values().filter(|op| op.lock.is_none()) {
        if material_on {
            op.check_material()?;
        } else if op.blocked_by(ExceptionType::MaterialUnavailable) {
            return Err(error::invalid_result(format!(
                "material unavailable with material constraints off for {:?}",
                op.row.op_key
            )));
        }
    }
    for op in ops.values().filter(|op| op.lock.is_none()) {
        op.check_work()?;
    }
    for op in ops.values() {
        if let Some(lock) = &op.lock {
            lock.check(op)?;
        }
    }
    for op in ops.values() {
        if let Some(lock) = &op.lock {
            op.check_lateness(lock.end_at, finite)?;
        }
    }
    check_buckets(buckets, result, &targets)?;
    check_exceptions(&ops, result, &overlaps, &precedence, material_on)
}

fn index<'a, T, K: Ord>(
    rows: &'a [T],
    key: impl Fn(&'a T) -> &'a K,
    name: &str,
) -> Result<BTreeMap<&'a K, &'a T>, SchedError> {
    let map: BTreeMap<_, _> = rows.iter().map(|row| (key(row), row)).collect();
    if map.len() != rows.len() {
        return Err(error::duplicate_key(name));
    }
    Ok(map)
}

#[derive(Clone, Copy)]
struct Member<'a> {
    id: &'a ExtKey,
    durable_key: &'a str,
    calendar: &'a [TimeInterval],
    efficiency: Decimal,
}

struct Projection<'a> {
    // A specific target has one member. Groups use durable key order (C5).
    members: Vec<Member<'a>>,
}

impl Projection<'_> {
    fn capacity(&self, bucket: TimeInterval) -> Result<u64, SchedError> {
        // Distinct resources can share a calendar and each contributes its open time.
        self.members.iter().try_fold(0_u64, |sum, member| {
            sum.checked_add(intervals::open_s(member.calendar, bucket))
                .ok_or_else(|| error::invalid_duration("bucket capacity exceeds u64"))
        })
    }
}

fn projections(
    snapshot: &SchedulingSnapshot,
) -> Result<BTreeMap<LoadTarget, Projection<'_>>, SchedError> {
    let calendars = index(&snapshot.calendars, |c| &c.calendar_id, "calendar")?;
    for calendar in calendars.values() {
        let mut end = SchedTime(0);
        for window in &calendar.intervals {
            if window.start_at < end
                || window.end_at <= window.start_at
                || window.end_at > snapshot.config.horizon_end_at
            {
                return Err(error::invalid_snapshot("invalid availability intervals"));
            }
            end = window.end_at;
        }
    }
    let mut targets = BTreeMap::new();
    let mut members = BTreeMap::new();
    for (id, resource) in index(&snapshot.resources, |r| &r.id, "resource")? {
        let calendar = calendars
            .get(&resource.calendar_id)
            .ok_or_else(|| error::missing_reference("resource calendar"))?;
        let member = Member {
            id,
            durable_key: &resource.durable_key,
            calendar: &calendar.intervals,
            efficiency: duration::efficiency(&resource.durable_key, resource.efficiency_factor)?,
        };
        members.insert(id, member);
        targets.insert(
            LoadTarget::Resource(id.clone()),
            Projection {
                members: vec![member],
            },
        );
    }
    for (id, group) in index(&snapshot.resource_groups, |g| &g.id, "group")? {
        let mut group_members = Vec::new();
        for member_id in group.member_resource_ids.iter().collect::<BTreeSet<_>>() {
            let &member = members
                .get(member_id)
                .ok_or_else(|| error::missing_reference("group member"))?;
            group_members.push(member);
        }
        group_members.sort_by_key(|member| member.durable_key);
        targets.insert(
            LoadTarget::Group {
                group_id: id.clone(),
                required_capabilities: vec![],
            },
            Projection {
                members: group_members,
            },
        );
    }
    Ok(targets)
}

struct Operation<'a> {
    order_key: &'a str,
    input: &'a SchedOperation,
    lock: Option<Lock<'a>>,
    row: &'a ScheduledOperation,
    earliest_start_at: SchedTime,
    due_at: SchedTime,
    late_finish: bool,
    target: &'a LoadTarget,
    candidates: Vec<&'a Member<'a>>,
    bookings: Vec<&'a ResourceBooking>,
    setup_s: u64,
    run_s: u64,
}

fn primary_target(op: &SchedOperation) -> Result<LoadTarget, SchedError> {
    if op.requirements.len() > 1 {
        return Err(error::unsupported_feature("secondary requirements"));
    }
    let Some(req) = op.requirements.first() else {
        return Err(error::invalid_snapshot("missing primary requirement"));
    };
    if req.phase != RequirementPhase::SetupAndRun
        || req.assignment_policy != AssignmentPolicy::SameResource
    {
        return Err(error::unsupported_feature(
            "requirement phase or assignment policy",
        ));
    }
    if !req.is_primary || req.quantity != 1 {
        return Err(error::invalid_snapshot("expected one primary unit"));
    }
    match &req.selector {
        ResourceSelector::Specific(id) => Ok(LoadTarget::Resource(id.clone())),
        ResourceSelector::Group {
            group_id,
            required_capabilities,
        } if required_capabilities.is_empty() => Ok(LoadTarget::Group {
            group_id: group_id.clone(),
            required_capabilities: vec![],
        }),
        ResourceSelector::Group { .. } => Err(error::unsupported_feature("required capabilities")),
    }
}

type Operations<'a> = BTreeMap<OpKey, Operation<'a>>;
type Edge<'a> = (PrecedenceEdge, &'a [SiteWorkingDay]);

fn routing<'a>(
    snapshot: &'a SchedulingSnapshot,
    result: &'a SchedulingResult,
    targets: &'a BTreeMap<LoadTarget, Projection<'a>>,
) -> Result<(Operations<'a>, Vec<Edge<'a>>), SchedError> {
    let mut inputs = BTreeMap::new();
    let mut locks = Vec::new();
    let mut edges: Vec<Edge<'_>> = Vec::new();
    let orders = index(&snapshot.orders, |o| &o.order_ref, "order")?;
    let mut orders: Vec<_> = orders.into_values().collect();
    orders.sort_unstable_by_key(|o| &o.durable_key);
    for order in orders {
        let mut previous: Option<(OpKey, &SchedOperation)> = None;
        let lines = index(&order.operations, |op| &op.line_number, "routing line")?;
        let final_line = lines.keys().next_back().copied();
        for input in lines.into_values() {
            let key = OpKey {
                order_ref: order.order_ref.clone(),
                op_id: input.op_id.clone(),
            };
            duration::check_run(&order.durable_key, input)?;
            let (target, projection) = targets
                .get_key_value(&primary_target(input)?)
                .ok_or_else(|| error::missing_reference(format!("primary target of {key:?}")))?;
            if inputs.contains_key(&key) {
                return Err(error::duplicate_key(format!("operation {key:?}")));
            }
            if let Some(state) = &input.lock {
                let resource =
                    lock_resource(input, state, &order.durable_key, projection, targets)?;
                locks.push((key.clone(), input, state, &order.durable_key, resource));
            }
            if let Some((predecessor, pred)) = previous {
                let lag = pred
                    .wait_s
                    .checked_add(pred.move_s)
                    .and_then(|t| t.checked_add(input.queue_s))
                    .ok_or_else(|| error::invalid_duration("routing lag exceeds u64"))?;
                edges.push((
                    PrecedenceEdge {
                        predecessor,
                        successor: key.clone(),
                        lag: EdgeLag::WallSeconds(lag),
                    },
                    &[],
                ));
            }
            previous = Some((key.clone(), input));
            let is_final = Some(&input.line_number) == final_line;
            inputs.insert(key, (order, input, target, projection, is_final));
        }
    }
    let tables = index(&snapshot.site_day_tables, |t| &t.id, "site day table")?;
    for edge in &snapshot.precedence_edges {
        if !inputs.contains_key(&edge.predecessor) || !inputs.contains_key(&edge.successor) {
            return Err(error::missing_reference("precedence operation"));
        }
        let days = match &edge.lag {
            EdgeLag::WallSeconds(_) => &[][..],
            EdgeLag::WorkingDays {
                site_day_table_id, ..
            } => tables
                .get(site_day_table_id)
                .ok_or_else(|| error::missing_reference("working day table"))?
                .working_days
                .as_slice(),
        };
        edges.push((edge.clone(), days));
    }
    // Section 4.1 puts lock horizons after references, in routing order.
    let mut expected = BTreeMap::new();
    for (key, input, state, order, resource) in locks {
        let lock = expected_lock(
            input,
            state,
            order,
            resource,
            snapshot.config.horizon_end_at,
        )?;
        expected.insert(key, lock);
    }

    let mut rows = index(&result.operations, |r| &r.op_key, "operation result")?;
    let mut ops = BTreeMap::new();
    for (key, (order, input, target, projection, is_final)) in inputs {
        let row = rows
            .remove(&key)
            .ok_or_else(|| error::invalid_result(format!("no result for {key:?}")))?;
        let lock = expected.remove(&key);
        ops.insert(
            key,
            Operation {
                order_key: &order.durable_key,
                input,
                lock,
                row,
                earliest_start_at: order
                    .earliest_start_at
                    .unwrap_or(SchedTime(0))
                    .max(SchedTime(0)),
                due_at: order.due_at,
                late_finish: is_final && row.scheduled_end_at.is_some_and(|end| end > order.due_at),
                target,
                candidates: projection.members.iter().collect(),
                bookings: vec![],
                setup_s: 0,
                run_s: 0,
            },
        );
    }
    if !rows.is_empty() {
        return Err(error::invalid_result("result for unknown operation"));
    }
    Ok((ops, edges))
}

struct Lock<'a> {
    target: &'a LoadTarget,
    start_at: SchedTime,
    end_at: SchedTime,
    setup: Vec<TimeInterval>,
    run: Vec<TimeInterval>,
}

fn lock_resource<'a>(
    op: &SchedOperation,
    state: &LockedState,
    order: &str,
    projection: &'a Projection<'a>,
    targets: &'a BTreeMap<LoadTarget, Projection<'a>>,
) -> Result<(&'a LoadTarget, &'a Member<'a>), SchedError> {
    let invalid = || error::invalid_snapshot(format!("{order}/{}: invalid lock", op.durable_key));
    let reference = |line, id: &ExtKey| {
        if line != op.requirements[0].line_number {
            return Err(error::missing_reference("lock requirement"));
        }
        targets
            .get_key_value(&LoadTarget::Resource(id.clone()))
            .map(|(target, _)| target)
            .ok_or_else(|| error::missing_reference("lock resource"))
    };
    let (id, target) = match state {
        LockedState::FrozenSchedule { bookings, .. } => {
            let (first, rest) = bookings.split_first().ok_or_else(invalid)?;
            let target = reference(first.req_line_number, &first.resource_id)?;
            let mut same_resource = true;
            for b in rest {
                if b.resource_id != first.resource_id || b.req_line_number != first.req_line_number
                {
                    reference(b.req_line_number, &b.resource_id)?;
                    same_resource = false;
                }
            }
            if !same_resource {
                return Err(invalid());
            }
            (&first.resource_id, target)
        }
        LockedState::InProgress { assignments, .. } => {
            let [assignment] = assignments.as_slice() else {
                return Err(invalid());
            };
            let id = &assignment.resource_id;
            (id, reference(assignment.req_line_number, id)?)
        }
    };
    let assigned = projection
        .members
        .iter()
        .find(|m| m.id == id)
        .ok_or_else(invalid)?;
    Ok((target, assigned))
}

fn expected_lock<'a>(
    op: &SchedOperation,
    state: &LockedState,
    order: &str,
    (target, assigned): (&'a LoadTarget, &Member<'_>),
    horizon: SchedTime,
) -> Result<Lock<'a>, SchedError> {
    let invalid = || error::invalid_snapshot(format!("{order}/{}: invalid lock", op.durable_key));
    let missing = |seconds: u128| {
        error::invalid_snapshot(format!(
            "{order}/{}: lock exceeds horizon, {seconds} seconds missing",
            op.durable_key
        ))
    };
    let lock = match state {
        LockedState::FrozenSchedule {
            start_at,
            end_at,
            bookings,
        } => {
            let mut sorted: Vec<_> = bookings.iter().collect();
            sorted.sort_unstable_by_key(|b| (b.start_at, b.end_at));
            if sorted[0].start_at != *start_at || *end_at <= SchedTime(0) {
                return Err(invalid());
            }
            let mut lock = Lock {
                target,
                start_at: *start_at,
                end_at: *end_at,
                setup: vec![],
                run: vec![],
            };
            let mut previous = *start_at;
            for b in sorted {
                if b.quantity != 1 || b.start_at < previous || b.start_at >= b.end_at {
                    return Err(invalid());
                }
                previous = b.end_at;
                let segments = match b.phase {
                    BookingPhase::Setup => &mut lock.setup,
                    BookingPhase::Run => &mut lock.run,
                };
                segments.push(TimeInterval {
                    start_at: b.start_at,
                    end_at: b.end_at,
                });
            }
            if previous != *end_at {
                return Err(invalid());
            }
            if *end_at > horizon {
                return Err(missing(end_at.0.abs_diff(horizon.0).into()));
            }
            lock
        }
        LockedState::InProgress {
            actual_started_at,
            setup_complete,
            elapsed_setup_s,
            elapsed_run_s,
            ..
        } => {
            if *actual_started_at > SchedTime(0) {
                return Err(invalid());
            }
            let setup_s = if *setup_complete {
                0
            } else {
                op.base_setup_s.saturating_sub(*elapsed_setup_s)
            };
            let run_s = match op.run_duration {
                RunDuration::FixedSeconds(total) => total.saturating_sub(*elapsed_run_s),
                RunDuration::RatePerHour(_) => duration::run_s(order, op, assigned.efficiency)?,
            };
            // A continuous calendar models a wall-clock remainder, including
            // a run that starts during a shift break.
            let wall = [TimeInterval {
                start_at: SchedTime(0),
                end_at: horizon,
            }];
            let phase = |from, seconds: u64, interruptible: bool, following: u64| {
                let calendar = if interruptible {
                    assigned.calendar
                } else {
                    &wall
                };
                intervals::project_forward(calendar, from, seconds, true).ok_or_else(|| {
                    let available = intervals::open_s(
                        calendar,
                        TimeInterval {
                            start_at: from,
                            end_at: horizon,
                        },
                    );
                    let short = seconds.checked_sub(available).unwrap_or_else(|| {
                        unreachable!("open time would have held the remaining phase")
                    });
                    missing(u128::from(short) + u128::from(following))
                })
            };
            let setup = phase(SchedTime(0), setup_s, op.setup_interruptible, run_s)?;
            let after_setup = setup.last().map_or(SchedTime(0), |b| b.end_at);
            let run = phase(after_setup, run_s, op.run_interruptible, 0)?;
            let end = run.last().map_or(after_setup, |b| b.end_at);
            Lock {
                target,
                start_at: *actual_started_at,
                end_at: end,
                setup,
                run,
            }
        }
    };
    Ok(lock)
}

impl Lock<'_> {
    fn check(&self, op: &Operation<'_>) -> Result<(), SchedError> {
        let row = op.row;
        let changed = || {
            error::lock_violation(format!(
                "row or bookings differ from lock for {:?}",
                row.op_key
            ))
        };
        if row.status != OperationScheduleStatus::Locked
            || row.scheduled_start_at != Some(self.start_at)
            || row.scheduled_end_at != Some(self.end_at)
        {
            return Err(changed());
        }
        let mut setup = Vec::new();
        let mut run = Vec::new();
        for b in &op.bookings {
            if b.req_line_number != op.input.requirements[0].line_number
                || b.quantity != 1
                || &b.target != self.target
                || b.start_at >= b.end_at
            {
                return Err(changed());
            }
            let segments = match b.phase {
                BookingPhase::Setup => &mut setup,
                BookingPhase::Run => &mut run,
            };
            segments.push(TimeInterval {
                start_at: b.start_at,
                end_at: b.end_at,
            });
        }
        let span = TimeInterval {
            start_at: self.start_at,
            end_at: self.end_at,
        };
        for (mut actual, expected, seconds) in [
            (setup, &self.setup, row.setup_s),
            (run, &self.run, row.run_s),
        ] {
            actual.sort_unstable();
            if matches!(op.input.lock, Some(LockedState::InProgress { .. })) {
                if actual.windows(2).any(|w| w[0].end_at > w[1].start_at) {
                    return Err(changed());
                }
                actual = intervals::union(&actual, &[]);
            }
            if &actual != expected || intervals::overlap_s(expected, span)? != seconds {
                return Err(changed());
            }
        }
        Ok(())
    }
}

// A lock can use only one resource. Keep the first overlap per operation.
type Overlaps<'a> = BTreeMap<&'a OpKey, (&'a LoadTarget, SchedTime)>;

fn check_concurrency<'a>(
    ops: &mut Operations<'a>,
    result: &SchedulingResult,
    finite: bool,
) -> Result<Overlaps<'a>, SchedError> {
    // Merge lock windows only for checking unlocked bookings. LockedOverlap
    // still depends on the individual bookings in the sweep below.
    let mut lock_windows = BTreeMap::<_, Vec<_>>::new();
    if finite {
        for lock in ops.values().filter_map(|op| op.lock.as_ref()) {
            let start_at = lock.start_at.max(SchedTime(0));
            if start_at < lock.end_at {
                lock_windows
                    .entry(lock.target)
                    .or_default()
                    .push(TimeInterval {
                        start_at,
                        end_at: lock.end_at,
                    });
            }
        }
        for windows in lock_windows.values_mut() {
            windows.sort_unstable();
            *windows = intervals::union(windows, &[]);
        }
    }
    let mut holds = BTreeMap::<_, Vec<_>>::new();
    for op in ops.values_mut() {
        let key = &op.row.op_key;
        if let Some(lock) = &op.lock {
            // Use the fixed snapshot bookings. Check 6 compares the result
            // with these bookings after precedence, material and duration.
            for b in lock.setup.iter().chain(&lock.run) {
                if b.end_at > SchedTime(0) {
                    holds.entry(lock.target).or_default().push((
                        b.start_at.max(SchedTime(0)),
                        b.end_at,
                        key,
                        true,
                    ));
                }
            }
        } else if finite && op.row.status == OperationScheduleStatus::Scheduled {
            op.bookings
                .sort_unstable_by_key(|b| (b.start_at, b.end_at, &b.target));
            let Some(&first) = op.bookings.first() else {
                continue;
            };
            // Resolve the member before charging occupancy to a resource.
            // With zero work there is no booking and no member to resolve.
            if matches!(op.target, LoadTarget::Group { .. }) {
                op.candidates
                    .retain(|m| matches!(&first.target, LoadTarget::Resource(id) if id == m.id));
                op.target = &first.target;
            }
            if op.candidates.is_empty() || op.bookings.iter().any(|b| &b.target != op.target) {
                return Err(error::capability_violation(format!(
                    "expected one resource for {key:?}"
                )));
            }
            // Check the bookings themselves even if a reported envelope
            // is too short. Check 1b later requires exact agreement.
            let mut start = op.row.scheduled_start_at.unwrap_or(first.start_at);
            let mut end = op.row.scheduled_end_at.unwrap_or(first.end_at);
            let mut previous = SchedTime(0);
            let windows = lock_windows.get(op.target);
            for b in &op.bookings {
                let from = b.start_at.max(SchedTime(0));
                if from >= b.end_at {
                    continue;
                }
                if from < previous {
                    return Err(error::concurrency_violation(format!(
                        "overlapping bookings for {key:?}"
                    )));
                }
                let segment = TimeInterval {
                    start_at: from,
                    end_at: b.end_at,
                };
                if windows.is_some_and(|w| intervals::open_s(w, segment) > 0) {
                    return Err(error::concurrency_violation(format!(
                        "booking for {key:?} overlaps a lock window on {:?}",
                        op.target
                    )));
                }
                previous = b.end_at;
                start = start.min(b.start_at);
                end = end.max(b.end_at);
            }
            let start = start.max(SchedTime(0));
            if start < end {
                holds
                    .entry(op.target)
                    .or_default()
                    .push((start, end, key, false));
            }
        }
    }
    let mut overlaps = BTreeMap::new();
    for (target, mut spans) in holds {
        spans.sort_unstable();
        // Only the latest end is needed. Any other active lock already
        // overlapped that lock or its predecessor when the later one began.
        let mut active = None;
        for (start, end, key, locked) in spans {
            if let Some((until, other, other_locked)) = active
                && start < until
            {
                if !(locked && other_locked) {
                    return Err(error::concurrency_violation(format!(
                        "overlapping operations on {target:?}"
                    )));
                }
                overlaps.entry(other).or_insert((target, start));
                overlaps.entry(key).or_insert((target, start));
                if until >= end {
                    continue;
                }
            }
            active = Some((end, key, locked));
        }
    }
    if finite && !overlaps.is_empty() {
        // Check 1a requires a report for both operations on this resource.
        // The exception multiset checks the timestamp, order and count.
        let reported: BTreeSet<_> = result
            .exceptions
            .iter()
            .filter(|e| e.exception_type == ExceptionType::LockedOverlap)
            .filter_map(|e| Some((e.op_key.as_ref()?, e.target.as_ref()?)))
            .collect();
        if overlaps
            .iter()
            .any(|(&key, &(target, _))| !reported.contains(&(key, target)))
        {
            return Err(error::concurrency_violation("unreported locked overlap"));
        }
    }
    Ok(overlaps)
}

impl Operation<'_> {
    fn check_lateness(&self, end_at: SchedTime, finite: bool) -> Result<(), SchedError> {
        let row = self.row;
        let valid = match row.status_reason {
            None => row.late_s == 0,
            Some(reason) if row.late_s > 0 => {
                if self.lock.is_some() {
                    reason == ExceptionType::LockedLate
                } else {
                    matches!(
                        reason,
                        ExceptionType::InsufficientLeadTime
                            | ExceptionType::MaterialDelayed
                            | ExceptionType::PredecessorDelayed
                    ) || (finite && reason == ExceptionType::CapacityConstrained)
                }
            }
            Some(_) => false,
        };
        if !valid || (end_at > self.due_at && row.late_s < end_at.0.abs_diff(self.due_at.0)) {
            return Err(error::invalid_result(format!(
                "late_s or status reason for {:?}",
                row.op_key
            )));
        }
        Ok(())
    }

    fn blocked_by(&self, reason: ExceptionType) -> bool {
        self.row.status == OperationScheduleStatus::Unscheduled
            && self.row.status_reason == Some(reason)
    }

    fn check_placement(&mut self, horizon: SchedTime, finite: bool) -> Result<(), SchedError> {
        let row = self.row;
        let invalid = || error::invalid_result(format!("status or envelope of {:?}", row.op_key));
        let (start, end) = match (row.status, row.scheduled_start_at, row.scheduled_end_at) {
            (OperationScheduleStatus::Scheduled, Some(s), Some(e)) if s <= e => {
                self.check_lateness(e, finite)?;
                (s, e)
            }
            (OperationScheduleStatus::Unscheduled, None, None)
                if self.bookings.is_empty()
                    && row.late_s == 0
                    && matches!(
                        row.status_reason,
                        Some(
                            ExceptionType::PredecessorUnscheduled
                                | ExceptionType::MaterialUnavailable
                                | ExceptionType::NoQualifiedResource
                                | ExceptionType::NoFitInHorizon
                        )
                    ) =>
            {
                return Ok(());
            }
            _ => return Err(invalid()),
        };

        self.bookings.sort_unstable_by_key(|b| {
            (
                b.phase,
                b.start_at,
                b.end_at,
                b.req_line_number,
                b.quantity,
                &b.target,
            )
        });
        let mut setup = Vec::new();
        let mut run = Vec::new();
        for b in &self.bookings {
            if b.start_at >= b.end_at {
                return Err(error::calendar_violation(format!(
                    "empty or reversed segment for {:?}",
                    row.op_key
                )));
            }
            let req = &self.input.requirements[0]; // Established by primary_target.
            if b.req_line_number != req.line_number || b.quantity != req.quantity {
                return Err(error::invalid_result(format!(
                    "booking line or quantity for {:?}",
                    row.op_key
                )));
            }
            if &b.target != self.target {
                return Err(error::capability_violation(format!(
                    "wrong target for {:?}",
                    row.op_key
                )));
            }
            let segment = TimeInterval {
                start_at: b.start_at,
                end_at: b.end_at,
            };
            match b.phase {
                BookingPhase::Setup => setup.push(segment),
                BookingPhase::Run => run.push(segment),
            }
        }

        // Each phase is sorted by start. Union would hide a double booking.
        for phase in [&setup, &run] {
            if phase
                .windows(2)
                .any(|pair| pair[0].end_at > pair[1].start_at)
            {
                return Err(error::setup_violation(format!(
                    "overlapping bookings in one phase for {:?}",
                    row.op_key
                )));
            }
        }
        let setup = intervals::union(&setup, &[]);
        let run = intervals::union(&run, &[]);
        // Check both phases for containment before testing idle time. Touching
        // windows on one member cover a segment even across a shift boundary.
        self.candidates.retain(|member| {
            setup.iter().chain(&run).all(|segment| {
                intervals::open_s(member.calendar, *segment)
                    == segment.end_at.0.abs_diff(segment.start_at.0)
            })
        });
        if self.candidates.is_empty() && !self.bookings.is_empty() {
            return Err(error::calendar_violation(format!(
                "outside calendar for {:?}",
                row.op_key
            )));
        }
        self.setup_s = self.check_phase(&setup, self.input.setup_interruptible)?;
        self.run_s = self.check_phase(&run, self.input.run_interruptible)?;
        if let (Some(last), Some(first)) = (setup.last(), run.first())
            && last.end_at > first.start_at
        {
            return Err(error::setup_violation(format!(
                "setup ends after run starts for {:?}",
                row.op_key
            )));
        }
        // Check placement using booked work. Check 5 independently verifies
        // its duration against the operation and the reported seconds.
        if let Some(last) = setup.last() {
            self.candidates.retain(|member| {
                intervals::project_forward(
                    member.calendar,
                    last.end_at,
                    self.run_s,
                    self.input.run_interruptible,
                )
                .as_deref()
                    == Some(run.as_slice())
            });
            if self.candidates.is_empty() {
                return Err(error::idle_time_violation(format!(
                    "avoidable delay after setup for {:?}",
                    row.op_key
                )));
            }
        }
        match (setup.first().or(run.first()), run.last().or(setup.last())) {
            (Some(first), Some(last)) if first.start_at == start && last.end_at == end => {}
            (None, None) if start == end && (SchedTime(0)..=horizon).contains(&start) => {}
            _ => return Err(invalid()),
        }
        Ok(())
    }

    fn check_phase(
        &mut self,
        segments: &[TimeInterval],
        interruptible: bool,
    ) -> Result<u64, SchedError> {
        let (Some(first), Some(last)) = (segments.first(), segments.last()) else {
            return Ok(0);
        };
        let span = TimeInterval {
            start_at: first.start_at,
            end_at: last.end_at,
        };
        let booked = intervals::overlap_s(segments, span)?;
        // Once the union is contained, equal lengths prove full open-time coverage.
        self.candidates
            .retain(|member| booked == intervals::open_s(member.calendar, span));
        if (!interruptible && segments.len() != 1) || self.candidates.is_empty() {
            return Err(error::idle_time_violation(format!(
                "gap in phase for {:?}",
                self.row.op_key
            )));
        }
        Ok(booked)
    }

    fn check_material(&self) -> Result<(), SchedError> {
        let row = self.row;
        if self.blocked_by(ExceptionType::PredecessorUnscheduled) {
            return Ok(());
        }
        let blocked = self.input.material_status == MaterialStatus::UnknownBlocked;
        let reported = self.blocked_by(ExceptionType::MaterialUnavailable);
        if blocked != reported
            || matches!(
                (self.input.material_status, row.scheduled_start_at),
                (MaterialStatus::ReadyAt(ready), Some(start)) if start < ready
            )
        {
            return Err(error::material_violation(format!(
                "material readiness for {:?}",
                row.op_key
            )));
        }
        Ok(())
    }

    fn check_work(&self) -> Result<(), SchedError> {
        let row = self.row;
        let empty_group = matches!(self.target, LoadTarget::Group { .. })
            && self
                .candidates
                .iter()
                .all(|member| member.calendar.is_empty());
        if !self.blocked_by(ExceptionType::PredecessorUnscheduled)
            && !self.blocked_by(ExceptionType::MaterialUnavailable)
            && empty_group != self.blocked_by(ExceptionType::NoQualifiedResource)
        {
            return Err(error::invalid_result(format!(
                "group availability for {:?}",
                row.op_key
            )));
        }
        if !self.run_matches()?
            || row.setup_s != self.input.base_setup_s
            || (row.status == OperationScheduleStatus::Scheduled
                && (self.setup_s != row.setup_s || self.run_s != row.run_s))
        {
            return Err(error::setup_violation(format!(
                "setup or run duration for {:?}",
                row.op_key
            )));
        }
        Ok(())
    }

    fn run_matches(&self) -> Result<bool, SchedError> {
        let matches = |efficiency| {
            duration::run_s(self.order_key, self.input, efficiency)
                .map(|seconds| seconds == self.row.run_s)
        };
        if self.row.status == OperationScheduleStatus::Unscheduled {
            // Placement did not filter the members. C5 includes empty calendars.
            return matches(
                self.candidates
                    .first()
                    .map_or(Decimal::ONE, |m| m.efficiency),
            );
        }
        // An overflow on one member cannot rule out a match on another.
        let mut outcome = Ok(false);
        for member in &self.candidates {
            match matches(member.efficiency) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(error) => outcome = Err(error),
            }
        }
        outcome
    }
}

fn edge_key(edge: &PrecedenceEdge) -> (&OpKey, &OpKey, Option<&ExtKey>, u64) {
    let (table, delay) = match &edge.lag {
        EdgeLag::WallSeconds(seconds) => (None, *seconds),
        EdgeLag::WorkingDays {
            site_day_table_id,
            days,
        } => (Some(site_day_table_id), u64::from(*days)),
    };
    (&edge.successor, &edge.predecessor, table, delay)
}

// Use the operation envelope even for zero work, which has no bookings.
fn check_order_start(op: &Operation<'_>) -> Result<(), SchedError> {
    if op.row.status == OperationScheduleStatus::Scheduled
        && let Some(start) = op.row.scheduled_start_at
        && start < op.earliest_start_at
    {
        return Err(error::precedence_violation(format!(
            "start before the order's earliest start for {:?}",
            op.row.op_key
        )));
    }
    Ok(())
}

fn check_precedence<'a>(
    horizon: SchedTime,
    ops: &'a Operations<'_>,
    mut edges: Vec<Edge<'_>>,
) -> Result<BTreeSet<&'a OpKey>, SchedError> {
    let mut violations = BTreeSet::new();
    edges.sort_unstable_by(|(a, _), (b, _)| edge_key(a).cmp(&edge_key(b)));
    let mut blocked = BTreeSet::new();
    for (edge, days) in edges {
        let pred = &ops[&edge.predecessor];
        let succ = &ops[&edge.successor];
        let end = pred
            .lock
            .as_ref()
            .map(|p| p.end_at)
            .or(pred.row.scheduled_end_at);
        let Some(end) = end else {
            blocked.insert(&succ.row.op_key);
            continue;
        };
        let start = succ
            .lock
            .as_ref()
            .map(|p| p.start_at)
            .or(succ.row.scheduled_start_at);
        if let Some(start) = start
            && duration::apply_lag(end, &edge.lag, days, horizon).is_none_or(|bound| start < bound)
        {
            if succ.lock.is_some() {
                violations.insert(&succ.row.op_key);
                continue;
            }
            return Err(error::precedence_violation(format!(
                "lag from {:?} to {:?}",
                edge.predecessor, edge.successor
            )));
        }
    }
    for (key, op) in ops {
        if op.lock.is_some() {
            if blocked.contains(key) {
                violations.insert(key);
            }
        } else if blocked.contains(key) != op.blocked_by(ExceptionType::PredecessorUnscheduled) {
            return Err(error::precedence_violation(format!(
                "predecessor status for {key:?}"
            )));
        }
    }
    Ok(violations)
}

fn check_buckets(
    buckets: BTreeMap<&ExtKey, &LoadBucketDef>,
    result: &SchedulingResult,
    targets: &BTreeMap<LoadTarget, Projection<'_>>,
) -> Result<(), SchedError> {
    let mut rows = BTreeMap::new();
    for row in &result.load_buckets {
        if rows.insert((&row.target, &row.bucket_id), row).is_some() {
            return Err(error::load_bucket_mismatch("duplicate load row"));
        }
    }
    // C3 guarantees unit quantity. Keep coincident bookings separate for C11.
    let mut bookings = BTreeMap::<_, Vec<_>>::new();
    for b in &result.bookings {
        if b.end_at <= SchedTime(0) {
            continue;
        }
        bookings.entry(&b.target).or_default().push(TimeInterval {
            start_at: b.start_at.max(SchedTime(0)),
            end_at: b.end_at,
        });
    }
    for bucket in buckets.values() {
        let window = TimeInterval {
            start_at: bucket.start_at,
            end_at: bucket.end_at,
        };
        for (target, segments) in &bookings {
            let load = intervals::overlap_s(segments, window)?;
            if load == 0 {
                continue;
            }
            let capacity = targets[*target].capacity(window)?;
            let mismatch =
                || error::load_bucket_mismatch(format!("{target:?} in {:?}", bucket.bucket_id));
            let row = rows
                .remove(&(*target, &bucket.bucket_id))
                .ok_or_else(mismatch)?;
            if row.bucket_start_at != window.start_at
                || row.bucket_end_at != window.end_at
                || row.load_s != load
                || row.capacity_s != capacity
            {
                return Err(mismatch());
            }
        }
    }
    if !rows.is_empty() {
        return Err(error::load_bucket_mismatch("unexpected load row"));
    }
    Ok(())
}

fn check_exceptions(
    ops: &Operations<'_>,
    result: &SchedulingResult,
    overlaps: &Overlaps<'_>,
    precedence: &BTreeSet<&OpKey>,
    material_on: bool,
) -> Result<(), SchedError> {
    use ExceptionType::{CapacityOverload, LateFinish, NoQualifiedResource, PastDueStart};

    let mut expected = Vec::new();
    for (key, op) in ops {
        let mut report = |exception_type, target, time| {
            expected.push((
                exception_type,
                Some(&key.order_ref),
                Some(key),
                target,
                time,
            ));
        };
        if op.late_finish {
            report(LateFinish, None, op.row.scheduled_end_at);
        }
        if let Some(lock) = &op.lock {
            if let Some(&(target, time)) = overlaps.get(key) {
                report(ExceptionType::LockedOverlap, Some(target), Some(time));
            }
            if precedence.contains(key) {
                report(
                    ExceptionType::LockedPrecedenceViolation,
                    None,
                    Some(lock.start_at),
                );
            }
            if material_on
                && (op.input.material_status == MaterialStatus::UnknownBlocked
                    || matches!(op.input.material_status, MaterialStatus::ReadyAt(t) if t > lock.start_at))
            {
                report(
                    ExceptionType::LockedMaterialViolation,
                    None,
                    Some(lock.start_at),
                );
            }
        } else if let Some(start) = op.input.prior_planned_start_at
            && start < SchedTime(0)
        {
            report(PastDueStart, None, Some(start));
        }
        if let Some(reason) = op.row.status_reason {
            let target = (reason == NoQualifiedResource).then_some(op.target);
            // Placement checked that unscheduled rows have no finish time.
            report(reason, target, op.row.scheduled_end_at);
        }
    }
    for row in &result.load_buckets {
        if row.load_s > row.capacity_s {
            expected.push((
                CapacityOverload,
                None,
                None,
                Some(&row.target),
                Some(row.bucket_start_at),
            ));
        }
    }
    let mut actual: Vec<_> = result
        .exceptions
        .iter()
        .map(|e| {
            (
                e.exception_type,
                e.order_ref.as_ref(),
                e.op_key.as_ref(),
                e.target.as_ref(),
                e.occur_at,
            )
        })
        .collect();
    // Distinct overloaded buckets can share a target and start time.
    expected.sort_unstable();
    actual.sort_unstable();
    if expected != actual {
        return Err(error::missing_exception("exception fields or count differ"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::verify_schedule;
    use crate::{
        BookingPhase, CapacityMode, Direction, EdgeLag, ExceptionType, ExtKey, LoadTarget,
        LockedAssignment, LockedBooking, LockedState, MaterialConstraintMode, MaterialStatus,
        OpKey, OperationScheduleStatus, PrecedenceEdge, PriorityPolicy, ResourceBooking,
        ResourceLoadBucket, ResourceSelector, RunDuration, SchedError, SchedExceptionMessage,
        SchedTime, ScheduledOperation, SchedulingResult, SchedulingSnapshot, SetupFrom,
        SetupMatrixEntry,
        fixture::{SnapshotBuilder, frozen as freeze, in_progress, op_key, operation},
    };
    use rust_decimal::Decimal;

    fn scheduled(key: &OpKey, start: i64, end: i64, setup: u64, run: u64) -> ScheduledOperation {
        ScheduledOperation {
            op_key: key.clone(),
            scheduled_start_at: Some(SchedTime(start)),
            scheduled_end_at: Some(SchedTime(end)),
            setup_s: setup,
            run_s: run,
            late_s: 0,
            status: OperationScheduleStatus::Scheduled,
            status_reason: None,
        }
    }

    fn held(key: &OpKey, reason: ExceptionType) -> ScheduledOperation {
        ScheduledOperation {
            op_key: key.clone(),
            scheduled_start_at: None,
            scheduled_end_at: None,
            setup_s: 0,
            run_s: 1,
            late_s: 0,
            status: OperationScheduleStatus::Unscheduled,
            status_reason: Some(reason),
        }
    }

    fn booking(
        key: &OpKey,
        target: &LoadTarget,
        phase: BookingPhase,
        start: i64,
        end: i64,
    ) -> ResourceBooking {
        ResourceBooking {
            op_key: key.clone(),
            req_line_number: 1,
            target: target.clone(),
            phase,
            quantity: 1,
            start_at: SchedTime(start),
            end_at: SchedTime(end),
        }
    }

    fn bucket(
        target: &LoadTarget,
        id: &ExtKey,
        end: i64,
        load: u64,
        capacity: u64,
    ) -> ResourceLoadBucket {
        ResourceLoadBucket {
            target: target.clone(),
            bucket_id: id.clone(),
            bucket_start_at: SchedTime(1),
            bucket_end_at: SchedTime(end),
            load_s: load,
            capacity_s: capacity,
        }
    }

    fn overload(target: &LoadTarget) -> SchedExceptionMessage {
        SchedExceptionMessage {
            exception_type: ExceptionType::CapacityOverload,
            order_ref: None,
            op_key: None,
            target: Some(target.clone()),
            occur_at: Some(SchedTime(1)),
            reason: String::new(),
        }
    }

    fn blocked(key: &OpKey, exception_type: ExceptionType) -> SchedExceptionMessage {
        SchedExceptionMessage {
            exception_type,
            order_ref: Some(key.order_ref.clone()),
            op_key: Some(key.clone()),
            target: None,
            occur_at: None,
            reason: String::new(),
        }
    }

    fn timed(key: &OpKey, exception_type: ExceptionType, seconds: i64) -> SchedExceptionMessage {
        SchedExceptionMessage {
            occur_at: Some(SchedTime(seconds)),
            ..blocked(key, exception_type)
        }
    }

    fn baseline() -> (SchedulingSnapshot, SchedulingResult) {
        use BookingPhase::{Run, Setup};
        use ExceptionType::{MaterialUnavailable, PredecessorUnscheduled};
        let mut builder = SnapshotBuilder::default();
        builder.config(Direction::Forward, MaterialConstraintMode::On, 20);
        let shifts = builder.calendar("shifts", &[(0, 4), (6, 10)]);
        let bridge = builder.calendar("bridge", &[(1, 8)]);
        let saw = builder.resource("saw", &shifts);
        let spare = builder.resource("spare", &bridge);
        let backup = builder.resource("backup", &bridge);
        let group = builder.group("shop", &[saw.clone(), spare, backup]);
        let specific = ResourceSelector::Specific(saw.clone());
        let machine = LoadTarget::Resource(saw);
        let shop = LoadTarget::Group {
            group_id: ExtKey("shop".into()),
            required_capabilities: vec![],
        };
        let short = builder.bucket("short", 1, 4);
        let long = builder.bucket("long", 1, 7);
        builder.bucket("unused", 10, 12);

        // At half speed the saw needs ceil(3600 / 800) = 5 seconds.
        let mut cut = operation(
            "cut",
            10,
            specific.clone(),
            RunDuration::RatePerHour(1600.into()),
        );
        cut.base_setup_s = 2;
        cut.wait_s = 1;
        cut.move_s = 1;
        let mut mark = operation("mark", 20, specific.clone(), RunDuration::FixedSeconds(0));
        mark.queue_s = 1;
        let order = builder.order("parts", 20, [mark, cut]);
        let cut = op_key(&order, "cut");
        let mark = op_key(&order, "mark");
        let table = builder.site_day_table("days", &[(0, 10, 1), (10, 20, 12)]);
        builder.edge(
            cut.clone(),
            mark.clone(),
            EdgeLag::WorkingDays {
                site_day_table_id: table,
                days: 1,
            },
        );
        builder.edge(cut.clone(), mark.clone(), EdgeLag::WallSeconds(1));

        let mut mill = operation("mill", 1, group, RunDuration::RatePerHour(550.into()));
        mill.material_status = MaterialStatus::ReadyAt(SchedTime(1));
        mill.run_interruptible = false;
        let mill = op_key(&builder.order("grouped", 20, [mill]), "mill");
        let trim = operation("trim", 1, specific.clone(), RunDuration::FixedSeconds(4));
        let trim = op_key(&builder.order("other", 20, [trim]), "trim");
        let mut hold = operation("hold", 1, specific.clone(), RunDuration::FixedSeconds(1));
        hold.material_status = MaterialStatus::UnknownBlocked;
        let mut wait = operation("wait", 2, specific, RunDuration::FixedSeconds(1));
        wait.material_status = MaterialStatus::UnknownBlocked;
        let chain = builder.order("blocked", 20, [hold, wait]);
        let hold = op_key(&chain, "hold");
        let wait = op_key(&chain, "wait");

        let mut snapshot = builder.build();
        snapshot.resources[0].efficiency_factor = Decimal::new(5, 1);
        let result = SchedulingResult {
            operations: vec![
                scheduled(&cut, 0, 9, 2, 5),
                scheduled(&mark, 12, 12, 0, 0),
                scheduled(&mill, 1, 8, 0, 7),
                scheduled(&trim, 0, 4, 0, 4),
                held(&hold, MaterialUnavailable),
                held(&wait, PredecessorUnscheduled),
            ],
            bookings: vec![
                booking(&cut, &machine, Setup, 0, 2),
                booking(&cut, &machine, Run, 2, 4),
                booking(&cut, &machine, Run, 6, 9),
                booking(&mill, &shop, Run, 1, 8),
                booking(&trim, &machine, Run, 0, 4),
            ],
            // Saw and trim overlap for three seconds inside both buckets.
            // Spare and backup each cover the mill and add three and six seconds.
            load_buckets: vec![
                bucket(&machine, &short, 4, 6, 3),
                bucket(&machine, &long, 7, 7, 4),
                bucket(&shop, &short, 4, 3, 9),
                bucket(&shop, &long, 7, 6, 16),
            ],
            exceptions: vec![
                blocked(&hold, MaterialUnavailable),
                blocked(&wait, PredecessorUnscheduled),
                overload(&machine),
                overload(&machine),
            ],
        };
        (snapshot, result)
    }

    #[test]
    fn specific_setup_and_run_across_shifts() -> Result<(), SchedError> {
        let (snapshot, result) = baseline();
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn duplicate_non_interruptible_booking() {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("open", &[(0, 1)]);
        let id = b.resource("saw", &cal);
        let mut op = operation(
            "cut",
            1,
            ResourceSelector::Specific(id.clone()),
            RunDuration::FixedSeconds(1),
        );
        op.run_interruptible = false;
        let key = op_key(&b.order("parts", 1, [op]), "cut");
        let run = booking(&key, &LoadTarget::Resource(id), BookingPhase::Run, 0, 1);
        let result = SchedulingResult {
            operations: vec![scheduled(&key, 0, 1, 0, 1)],
            bookings: vec![run.clone(), run],
            load_buckets: vec![],
            exceptions: vec![],
        };
        let check = verify_schedule(&b.build(), &result);
        assert!(
            matches!(&check, Err(e) if e.is_setup_violation()),
            "{check:?}"
        );
    }

    #[test]
    fn overlapping_phase_bookings_fail_before_bucket_checks() {
        for index in [0, 2] {
            let (s, mut result) = baseline();
            let mut extra = result.bookings[index].clone();
            extra.start_at = if index == 0 {
                SchedTime(1)
            } else {
                SchedTime(7)
            };
            result.bookings.push(extra);
            let check = verify_schedule(&s, &result);
            assert!(
                matches!(&check, Err(e) if e.is_setup_violation()),
                "{check:?}"
            );
        }
    }

    #[test]
    fn group_rejects_a_run_across_members() {
        let (mut snapshot, result) = group_run(&[(0, 4)], &[(4, 8)]);
        for interruptible in [false, true] {
            snapshot.orders[0].operations[0].run_interruptible = interruptible;
            let check = verify_schedule(&snapshot, &result);
            assert!(
                matches!(&check, Err(e) if e.is_calendar_violation()),
                "{check:?}"
            );
        }
    }

    // One unit at 600 per hour takes six seconds at nominal efficiency.
    fn group_run(a: &[(i64, i64)], b: &[(i64, i64)]) -> (SchedulingSnapshot, SchedulingResult) {
        let mut builder = SnapshotBuilder::default();
        let first = builder.calendar("first", a);
        let second = builder.calendar("second", b);
        let a = builder.resource("a", &first);
        let b = builder.resource("b", &second);
        let group = builder.group("shop", &[a, b]);
        let op = operation("cut", 1, group, RunDuration::RatePerHour(600.into()));
        let key = op_key(&builder.order("parts", 20, [op]), "cut");
        let target = LoadTarget::Group {
            group_id: ExtKey("shop".into()),
            required_capabilities: vec![],
        };
        let result = SchedulingResult {
            operations: vec![scheduled(&key, 0, 6, 0, 6)],
            bookings: vec![booking(&key, &target, BookingPhase::Run, 0, 6)],
            load_buckets: vec![],
            exceptions: vec![],
        };
        (builder.build(), result)
    }

    #[test]
    fn group_requires_setup_and_run_on_one_member() {
        let (mut snapshot, mut result) = group_run(&[(0, 2)], &[(2, 8)]);
        snapshot.orders[0].operations[0].base_setup_s = 2;
        let run = &mut result.bookings[0];
        run.start_at = SchedTime(2);
        run.end_at = SchedTime(8);
        result.operations[0] = scheduled(&run.op_key, 0, 8, 2, 6);
        let setup = booking(&run.op_key, &run.target, BookingPhase::Setup, 0, 2);
        result.bookings.push(setup);
        let check = verify_schedule(&snapshot, &result);
        assert!(
            matches!(&check, Err(e) if e.is_calendar_violation()),
            "{check:?}"
        );
    }

    #[test]
    fn group_uses_the_covering_members_efficiency() -> Result<(), SchedError> {
        let (mut snapshot, result) = group_run(&[(0, 4)], &[(0, 10)]);
        verify_schedule(&snapshot, &result)?;
        // Only the second member covers [0,6), but at half speed it needs 12 seconds.
        snapshot.resources[1].efficiency_factor = Decimal::new(5, 1);
        let check = verify_schedule(&snapshot, &result);
        assert!(
            matches!(&check, Err(e) if e.is_setup_violation()),
            "{check:?}"
        );
        Ok(())
    }

    #[test]
    fn group_accepts_a_match_after_another_members_duration_overflows() -> Result<(), SchedError> {
        let (mut snapshot, result) = group_run(&[(0, 6)], &[(0, 6)]);
        // 600 times MAX overflows, but the second member needs exactly six seconds.
        snapshot.resources[0].efficiency_factor = Decimal::MAX;
        verify_schedule(&snapshot, &result)?;
        snapshot.resource_groups[0].member_resource_ids.pop();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_duration()));
        Ok(())
    }

    #[test]
    fn group_accepts_the_faster_member_in_both_directions() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = group_run(&[(0, 10)], &[(0, 10)]);
        snapshot.resources[1].efficiency_factor = Decimal::TWO;
        for (direction, start, end) in [(Direction::Forward, 0, 3), (Direction::Backward, 7, 10)] {
            snapshot.config.direction = direction;
            let run = &mut result.bookings[0];
            run.start_at = SchedTime(start);
            run.end_at = SchedTime(end);
            result.operations[0] = scheduled(&run.op_key, start, end, 0, 3);
            verify_schedule(&snapshot, &result)?;
        }
        Ok(())
    }

    #[test]
    fn group_checks_idle_time_and_duration_on_the_same_member() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = group_run(&[(0, 8)], &[(0, 3), (5, 8)]);
        let run = &mut result.bookings[0];
        run.end_at = SchedTime(3);
        let tail = booking(&run.op_key, &run.target, BookingPhase::Run, 5, 8);
        result.bookings.push(tail);
        result.operations[0].scheduled_end_at = Some(SchedTime(8));
        // Only the second member is closed during the gap.
        verify_schedule(&snapshot, &result)?;
        snapshot.resources[1].efficiency_factor = Decimal::TWO;
        let check = verify_schedule(&snapshot, &result);
        assert!(
            matches!(&check, Err(e) if e.is_setup_violation()),
            "{check:?}"
        );
        snapshot.orders[0].operations[0].run_interruptible = false;
        let check = verify_schedule(&snapshot, &result);
        assert!(
            matches!(&check, Err(e) if e.is_idle_time_violation()),
            "{check:?}"
        );
        Ok(())
    }

    #[test]
    fn group_run_starts_at_the_members_first_open_second_after_setup() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = group_run(&[(0, 10)], &[(0, 2), (4, 10)]);
        snapshot.orders[0].operations[0].base_setup_s = 2;
        let run = &mut result.bookings[0];
        run.start_at = SchedTime(4);
        run.end_at = SchedTime(10);
        result.operations[0] = scheduled(&run.op_key, 0, 10, 2, 6);
        let setup = booking(&run.op_key, &run.target, BookingPhase::Setup, 0, 2);
        result.bookings.push(setup);
        verify_schedule(&snapshot, &result)?;
        snapshot.calendars[1].intervals[1].start_at = SchedTime(3);
        let check = verify_schedule(&snapshot, &result);
        assert!(
            matches!(&check, Err(e) if e.is_idle_time_violation()),
            "{check:?}"
        );
        Ok(())
    }

    #[test]
    fn group_without_a_long_enough_window_is_unscheduled() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = group_run(&[(0, 4)], &[(4, 8)]);
        let key = &result.bookings[0].op_key;
        let reason = ExceptionType::NoFitInHorizon;
        result.operations[0] = held(key, reason);
        result.operations[0].run_s = 6;
        result.exceptions.push(blocked(key, reason));
        result.bookings.clear();
        for interruptible in [false, true] {
            snapshot.orders[0].operations[0].run_interruptible = interruptible;
            verify_schedule(&snapshot, &result)?;
        }
        result.operations[0].status_reason = Some(ExceptionType::NoQualifiedResource);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
        Ok(())
    }

    #[test]
    fn empty_group_uses_first_durable_key_then_nominal_efficiency() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = group_run(&[], &[]);
        snapshot.resources[0].durable_key = "z".into();
        snapshot.resources[1].efficiency_factor = Decimal::TWO;
        let run = &result.bookings[0];
        let reason = ExceptionType::NoQualifiedResource;
        result.operations[0] = held(&run.op_key, reason);
        result.operations[0].run_s = 3;
        let mut exception = blocked(&run.op_key, reason);
        exception.target = Some(run.target.clone());
        result.exceptions.push(exception);
        result.bookings.clear();
        verify_schedule(&snapshot, &result)?;
        snapshot.resource_groups[0].member_resource_ids.clear();
        result.operations[0].run_s = 6;
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn group_accepts_touching_pieces_in_any_order() -> Result<(), SchedError> {
        let (snapshot, mut result) = baseline();
        let mut tail = result.bookings[3].clone();
        tail.start_at = SchedTime(5);
        result.bookings[3].end_at = SchedTime(5);
        result.bookings.push(tail);
        result.bookings.reverse();
        result.operations.reverse();
        result.load_buckets.reverse();
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn zero_work_at_closed_horizon() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = baseline();
        snapshot.orders[0].operations[0].queue_s = 9;
        result.operations[1].scheduled_start_at = Some(SchedTime(20));
        result.operations[1].scheduled_end_at = Some(SchedTime(20));
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn unscheduled_chain_overrides_material() -> Result<(), SchedError> {
        let (mut snapshot, result) = baseline();
        snapshot.orders[3].operations.reverse();
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn material_unavailable_requires_material_mode_on() -> Result<(), SchedError> {
        for empty in [true, false] {
            let (mut snapshot, mut result) = group_run(&[(0, 6)], &[]);
            if empty {
                snapshot.resource_groups[0].member_resource_ids.clear();
            }
            snapshot.config.material_mode = MaterialConstraintMode::On;
            snapshot.orders[0].operations[0].material_status = MaterialStatus::UnknownBlocked;
            let key = &result.bookings[0].op_key;
            let reason = ExceptionType::MaterialUnavailable;
            result.operations[0] = held(key, reason);
            result.operations[0].run_s = 6;
            result.exceptions.push(blocked(key, reason));
            result.bookings.clear();
            verify_schedule(&snapshot, &result)?;
            snapshot.config.material_mode = MaterialConstraintMode::Off;
            assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
        }
        Ok(())
    }

    #[test]
    fn material_off_ignores_unknown_and_ready_at() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = baseline();
        snapshot.config.material_mode = MaterialConstraintMode::Off;
        snapshot.orders.pop();
        result.operations.truncate(4);
        result.exceptions.drain(..2);
        snapshot.orders[1].operations[0].material_status = MaterialStatus::UnknownBlocked;
        snapshot.orders[2].operations[0].material_status = MaterialStatus::ReadyAt(SchedTime(9));
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn duplicate_operation() {
        let (snapshot, mut result) = baseline();
        result.operations.push(result.operations[0].clone());
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_duplicate_key()));
    }

    #[test]
    fn missing_operation() {
        let (snapshot, mut result) = baseline();
        result.operations.pop();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn wrong_envelope() {
        let (snapshot, mut result) = baseline();
        result.operations[0].scheduled_end_at = Some(SchedTime(10));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn wrong_group_target() {
        let (snapshot, mut result) = baseline();
        result.bookings[3].target = result.bookings[0].target.clone();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_capability_violation()));
    }

    #[test]
    fn duplicate_group_member_contributes_capacity_once() -> Result<(), SchedError> {
        let (mut snapshot, result) = baseline();
        snapshot.resource_groups[0]
            .member_resource_ids
            .push(snapshot.resources[0].id.clone());
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn missing_group_member() {
        let (mut snapshot, result) = baseline();
        snapshot.resources.pop();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_reference()));
    }

    #[test]
    fn outside_calendar() {
        let (mut snapshot, result) = baseline();
        snapshot.calendars[0].intervals[1].start_at = SchedTime(7);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_calendar_violation()));
    }

    #[test]
    fn outside_group_union() {
        let (mut snapshot, result) = baseline();
        snapshot.calendars[1].intervals[0].start_at = SchedTime(5);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_calendar_violation()));
    }

    #[test]
    fn idle_open_second_between_setup_and_run() {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("shifts", &[(0, 2), (3, 5)]);
        let id = b.resource("saw", &cal);
        let mut op = operation(
            "cut",
            1,
            ResourceSelector::Specific(id.clone()),
            RunDuration::FixedSeconds(1),
        );
        op.base_setup_s = 2;
        let key = op_key(&b.order("parts", 5, [op]), "cut");
        let target = LoadTarget::Resource(id);
        let mut s = b.build();
        // [2,3) is closed, but the run skips the open second [3,4).
        let result = SchedulingResult {
            operations: vec![scheduled(&key, 0, 5, 2, 1)],
            bookings: vec![
                booking(&key, &target, BookingPhase::Setup, 0, 2),
                booking(&key, &target, BookingPhase::Run, 4, 5),
            ],
            load_buckets: vec![],
            exceptions: vec![],
        };
        for direction in [Direction::Backward, Direction::Forward] {
            s.config.direction = direction;
            let check = verify_schedule(&s, &result);
            assert!(
                matches!(&check, Err(e) if e.is_idle_time_violation()),
                "{direction:?}: {check:?}"
            );
        }
    }

    #[test]
    fn idle_open_second() {
        let (mut snapshot, result) = baseline();
        snapshot.calendars[0].intervals[1].start_at = SchedTime(5);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_idle_time_violation()));
    }

    #[test]
    fn split_non_interruptible_run() {
        let (mut snapshot, result) = baseline();
        snapshot.orders[0].operations[1].run_interruptible = false;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_idle_time_violation()));
    }

    #[test]
    fn before_order_earliest_start() -> Result<(), SchedError> {
        let (s, mut r) = released_operation(Some(10), 3, 10, 13);
        verify_schedule(&s, &r)?;
        r.operations[0].scheduled_start_at = Some(SchedTime(0));
        r.operations[0].scheduled_end_at = Some(SchedTime(3));
        r.bookings[0].start_at = SchedTime(0);
        r.bookings[0].end_at = SchedTime(3);
        let check = verify_schedule(&s, &r);
        assert!(
            matches!(&check, Err(e) if e.is_precedence_violation()),
            "{check:?}"
        );
        Ok(())
    }

    fn released_operation(
        earliest: Option<i64>,
        seconds: u64,
        start: i64,
        end: i64,
    ) -> (SchedulingSnapshot, SchedulingResult) {
        let mut b = SnapshotBuilder::default();
        let calendar = b.calendar("open", &[(0, 20)]);
        let saw = ResourceSelector::Specific(b.resource("saw", &calendar));
        let order = b.order(
            "parts",
            20,
            [operation("cut", 1, saw, RunDuration::FixedSeconds(seconds))],
        );
        let mut s = b.build();
        s.orders[0].earliest_start_at = earliest.map(SchedTime);
        let key = op_key(&order, "cut");
        let target = LoadTarget::Resource(s.resources[0].id.clone());
        let result = SchedulingResult {
            operations: vec![scheduled(&key, start, end, 0, seconds)],
            bookings: if seconds == 0 {
                vec![]
            } else {
                vec![booking(&key, &target, BookingPhase::Run, start, end)]
            },
            load_buckets: vec![],
            exceptions: vec![],
        };
        (s, result)
    }

    #[test]
    fn zero_work_at_and_before_order_earliest_start() -> Result<(), SchedError> {
        let (s, mut r) = released_operation(Some(10), 0, 10, 10);
        assert!(r.bookings.is_empty());
        verify_schedule(&s, &r)?;
        r.operations[0].scheduled_start_at = Some(SchedTime(9));
        r.operations[0].scheduled_end_at = Some(SchedTime(9));
        let check = verify_schedule(&s, &r);
        assert!(
            matches!(&check, Err(e) if e.is_precedence_violation()),
            "{check:?}"
        );
        Ok(())
    }

    #[test]
    fn start_before_zero_with_negative_or_missing_order_release() -> Result<(), SchedError> {
        for earliest in [Some(-5), None] {
            let (s, mut r) = released_operation(earliest, 3, 0, 3);
            verify_schedule(&s, &r)?;
            r.operations[0].scheduled_start_at = Some(SchedTime(-1));
            r.operations[0].scheduled_end_at = Some(SchedTime(2));
            r.bookings[0].start_at = SchedTime(-1);
            r.bookings[0].end_at = SchedTime(2);
            let check = verify_schedule(&s, &r);
            assert!(
                matches!(&check, Err(e) if e.is_precedence_violation()),
                "{check:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn broken_wall_lag() {
        let (mut snapshot, result) = baseline();
        snapshot.orders[0].operations[0].queue_s = 2;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_precedence_violation()));
    }

    #[test]
    fn broken_working_days_lag() {
        let (mut snapshot, result) = baseline();
        snapshot.site_day_tables[0].working_days[1].cutoff_at = SchedTime(13);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_precedence_violation()));
    }

    #[test]
    fn exhausted_working_days() {
        let (mut snapshot, result) = baseline();
        snapshot.site_day_tables[0].working_days.pop();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_precedence_violation()));
    }

    #[test]
    fn parallel_edges_fail_in_fixed_order() {
        let (mut snapshot, result) = baseline();
        snapshot.precedence_edges[1].lag = EdgeLag::WallSeconds(4);
        for _ in 0..2 {
            // The wall lag requires 9 + 4 = 13, but mark starts at 12.
            assert!(
                verify_schedule(&snapshot, &result).is_err_and(|e| e.is_precedence_violation())
            );
            let tables = std::mem::take(&mut snapshot.site_day_tables);
            let err = verify_schedule(&snapshot, &result).unwrap_err();
            assert!(err.is_missing_reference(), "{err}");
            snapshot.site_day_tables = tables;
            snapshot.precedence_edges.reverse();
        }
    }

    #[test]
    fn routing_lag_overflow() {
        let (mut snapshot, result) = baseline();
        snapshot.orders[0].operations[1].move_s = u64::MAX;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_duration()));
    }

    #[test]
    fn before_material_ready() {
        let (mut snapshot, result) = baseline();
        snapshot.orders[1].operations[0].material_status = MaterialStatus::ReadyAt(SchedTime(2));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_material_violation()));
    }

    #[test]
    fn scheduled_unknown_material() {
        let (mut snapshot, result) = baseline();
        snapshot.orders[1].operations[0].material_status = MaterialStatus::UnknownBlocked;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_material_violation()));
    }

    #[test]
    fn scheduled_successor_of_unscheduled_predecessor() {
        let (mut snapshot, result) = baseline();
        snapshot.precedence_edges.push(PrecedenceEdge {
            predecessor: result.operations[4].op_key.clone(),
            successor: result.operations[2].op_key.clone(),
            lag: EdgeLag::WallSeconds(0),
        });
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_precedence_violation()));
    }

    #[test]
    fn wrong_setup_s() {
        let (snapshot, mut result) = baseline();
        result.operations[0].setup_s = 3;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_setup_violation()));
    }

    #[test]
    fn wrong_run_s() {
        let (snapshot, mut result) = baseline();
        result.operations[0].run_s = 4;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_setup_violation()));
    }

    #[test]
    fn wrong_unscheduled_duration() {
        let (snapshot, mut result) = baseline();
        result.operations[4].run_s = 0;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_setup_violation()));
    }

    #[test]
    fn wrong_phase_totals() {
        let (snapshot, mut result) = baseline();
        result.bookings[0].end_at = SchedTime(1);
        result.bookings[1].start_at = SchedTime(1);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_setup_violation()));
    }

    #[test]
    fn duplicate_load_row() {
        let (snapshot, mut result) = baseline();
        result.load_buckets.push(result.load_buckets[0].clone());
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_load_bucket_mismatch()));
    }

    #[test]
    fn load_sum_mismatch() {
        let (snapshot, mut result) = baseline();
        result.load_buckets[1].load_s = 8;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_load_bucket_mismatch()));
    }

    #[test]
    fn missing_load_row() {
        let (snapshot, mut result) = baseline();
        result.load_buckets.pop();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_load_bucket_mismatch()));
    }

    #[test]
    fn extra_load_row() {
        let (snapshot, mut result) = baseline();
        let target = &result.bookings[0].target;
        let mut extra = bucket(target, &snapshot.load_buckets[2].bucket_id, 12, 0, 0);
        extra.bucket_start_at = SchedTime(10);
        result.load_buckets.push(extra);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_load_bucket_mismatch()));
    }

    #[test]
    fn empty_group_requires_one_exception_with_its_target() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = group_run(&[], &[]);
        snapshot.resource_groups[0].member_resource_ids.clear();
        let run = &result.bookings[0];
        let reason = ExceptionType::NoQualifiedResource;
        result.operations[0] = held(&run.op_key, reason);
        result.operations[0].run_s = 6;
        let mut exception = blocked(&run.op_key, reason);
        exception.target = Some(run.target.clone());
        result.bookings.clear();
        result.exceptions.push(exception.clone());
        verify_schedule(&snapshot, &result)?;
        result.exceptions.clear();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
        result.exceptions.extend([exception.clone(), exception]);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
        result.exceptions.pop();
        result.exceptions[0].target = None;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
        Ok(())
    }

    #[test]
    fn scheduled_operation_rejects_material_unavailable_exception() {
        let (snapshot, mut result) = baseline();
        result.exceptions.push(blocked(
            &result.operations[0].op_key,
            ExceptionType::MaterialUnavailable,
        ));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    fn late_parts() -> (SchedulingSnapshot, SchedulingResult) {
        let (mut snapshot, mut result) = baseline();
        snapshot
            .precedence_edges
            .retain(|edge| !matches!(edge.lag, EdgeLag::WorkingDays { .. }));
        // Mark takes zero seconds and is due at 8. Cut's deadline is
        // 8 - (1 wait + 1 move + 1 queue) = 5. Cut (line 10) ends at 9
        // and mark (line 20, first in the input) at 12, both four seconds late.
        snapshot.orders[0].due_at = SchedTime(8);
        for (index, end) in [(0, 9), (1, 12)] {
            let row = &mut result.operations[index];
            row.late_s = 4;
            row.status_reason = Some(ExceptionType::InsufficientLeadTime);
            result
                .exceptions
                .push(timed(&row.op_key, ExceptionType::InsufficientLeadTime, end));
        }
        result.exceptions.push(timed(
            &result.operations[1].op_key,
            ExceptionType::LateFinish,
            12,
        ));
        (snapshot, result)
    }

    #[test]
    fn late_finish_requires_timestamp() {
        let (snapshot, mut result) = late_parts();
        result.exceptions.pop();
        result.exceptions.push(blocked(
            &result.operations[1].op_key,
            ExceptionType::LateFinish,
        ));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    #[test]
    fn late_finish_rejects_group_target() {
        let (mut snapshot, mut result) = group_run(&[(0, 6)], &[]);
        snapshot.orders[0].due_at = SchedTime(5);
        let row = &mut result.operations[0];
        row.late_s = 1;
        row.status_reason = Some(ExceptionType::InsufficientLeadTime);
        result
            .exceptions
            .push(timed(&row.op_key, ExceptionType::InsufficientLeadTime, 6));
        let mut late = timed(&row.op_key, ExceptionType::LateFinish, 6);
        late.target = Some(result.bookings[0].target.clone());
        result.exceptions.push(late);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    #[test]
    fn insufficient_lead_time_requires_timestamp() {
        let (mut snapshot, mut result) = baseline();
        snapshot.orders[2].due_at = SchedTime(1);
        let trim = &mut result.operations[3];
        trim.late_s = 3;
        trim.status_reason = Some(ExceptionType::InsufficientLeadTime);
        result
            .exceptions
            .push(timed(&trim.op_key, ExceptionType::LateFinish, 4));
        result
            .exceptions
            .push(blocked(&trim.op_key, ExceptionType::InsufficientLeadTime));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    #[test]
    fn past_due_start_requires_prior_start_timestamp() {
        let (mut snapshot, mut result) = baseline();
        snapshot.orders[0].operations[0].prior_planned_start_at = Some(SchedTime(-1));
        result.exceptions.push(timed(
            &result.operations[1].op_key,
            ExceptionType::PastDueStart,
            1,
        ));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    #[test]
    fn overload_rejects_order_reference() {
        let (snapshot, mut result) = baseline();
        result.exceptions[2].order_ref = Some(snapshot.orders[0].order_ref.clone());
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    #[test]
    fn unexpected_exception_type_is_surplus() {
        let (snapshot, mut result) = baseline();
        result.exceptions.push(blocked(
            &result.operations[0].op_key,
            ExceptionType::LockedOverlap,
        ));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    #[test]
    fn late_finish_only_on_the_highest_line() -> Result<(), SchedError> {
        let (snapshot, mut result) = late_parts();
        verify_schedule(&snapshot, &result)?;
        result.exceptions.pop();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
        Ok(())
    }

    #[test]
    fn late_cut_without_late_s() {
        let (snapshot, mut result) = late_parts();
        result.operations[0].late_s = 0;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));

        let cut = &mut result.operations[0];
        cut.status_reason = None;
        result
            .exceptions
            .retain(|e| e.op_key.as_ref() != Some(&cut.op_key));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn late_mark_without_late_s() {
        let (snapshot, mut result) = late_parts();
        let mark = &mut result.operations[1];
        mark.late_s = 0;
        mark.status_reason = None;
        result.exceptions.retain(|e| {
            e.op_key.as_ref() != Some(&mark.op_key)
                || e.exception_type != ExceptionType::InsufficientLeadTime
        });
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn mark_understates_late_s_by_one_second() {
        let (snapshot, mut result) = late_parts();
        result.operations[1].late_s = 3;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn cut_is_late_before_the_order_is_due() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = late_parts();
        // Mark is due at 11. Its three-second routing lag makes cut due at 8.
        snapshot.orders[0].due_at = SchedTime(11);
        result.operations[0].late_s = 1;
        result.operations[1].late_s = 1;
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn late_s_can_exceed_i64_max() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = late_parts();
        snapshot.orders[0].due_at = SchedTime(i64::MIN);
        result.operations[0].late_s = (1_u64 << 63) + 9;
        result.operations[1].late_s = (1_u64 << 63) + 12;
        verify_schedule(&snapshot, &result)?;
        result.operations[1].late_s -= 1;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
        Ok(())
    }

    #[test]
    fn late_finish_at_due_time_is_surplus() {
        let (mut snapshot, mut result) = baseline();
        snapshot.orders[0].due_at = SchedTime(12);
        result.exceptions.push(timed(
            &result.operations[1].op_key,
            ExceptionType::LateFinish,
            12,
        ));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    #[test]
    fn past_due_start_required_even_when_unscheduled() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = baseline();
        snapshot.orders[0].operations[0].prior_planned_start_at = Some(SchedTime(-1));
        snapshot.orders[0].operations[1].prior_planned_start_at = Some(SchedTime(0));
        snapshot.orders[3].operations[0].prior_planned_start_at = Some(SchedTime(-2));
        for (index, prior) in [(1, -1), (4, -2)] {
            result.exceptions.push(timed(
                &result.operations[index].op_key,
                ExceptionType::PastDueStart,
                prior,
            ));
        }
        verify_schedule(&snapshot, &result)?;
        for index in [1, 4] {
            let mut missing = result.clone();
            let key = &result.operations[index].op_key;
            missing.exceptions.retain(|e| {
                e.exception_type != ExceptionType::PastDueStart || e.op_key.as_ref() != Some(key)
            });
            assert!(verify_schedule(&snapshot, &missing).is_err_and(|e| e.is_missing_exception()));
        }
        Ok(())
    }

    #[test]
    fn scheduled_operation_rejects_material_unavailable() {
        let (snapshot, mut result) = baseline();
        result.operations[0].status_reason = Some(ExceptionType::MaterialUnavailable);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn zeroed_late_s_with_a_root_cause() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = baseline();
        // Trim finishes at 4, three seconds after its order is due.
        snapshot.orders[2].due_at = SchedTime(1);
        let row = &mut result.operations[3];
        row.late_s = 3;
        row.status_reason = Some(ExceptionType::InsufficientLeadTime);
        result
            .exceptions
            .push(timed(&row.op_key, ExceptionType::LateFinish, 4));
        result
            .exceptions
            .push(timed(&row.op_key, ExceptionType::InsufficientLeadTime, 4));
        verify_schedule(&snapshot, &result)?;
        result.operations[3].late_s = 0;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
        Ok(())
    }

    #[test]
    fn positive_late_s_requires_a_root_cause() {
        let (snapshot, mut result) = baseline();
        result.operations[0].late_s = 1;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn each_root_cause_requires_one_matching_exception() -> Result<(), SchedError> {
        for cause in [
            ExceptionType::InsufficientLeadTime,
            ExceptionType::MaterialDelayed,
            ExceptionType::PredecessorDelayed,
        ] {
            let (snapshot, mut result) = baseline();
            let row = &mut result.operations[0];
            row.late_s = 1;
            row.status_reason = Some(cause);
            let exception = timed(&row.op_key, cause, 9);
            result.exceptions.push(exception.clone());
            verify_schedule(&snapshot, &result)?;
            result.exceptions.pop();
            assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
            result.exceptions.extend([exception.clone(), exception]);
            assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
            result.exceptions.pop();
            result.operations[0].status_reason = Some(match cause {
                ExceptionType::MaterialDelayed => ExceptionType::PredecessorDelayed,
                _ => ExceptionType::MaterialDelayed,
            });
            assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
        }
        Ok(())
    }

    #[test]
    fn root_cause_without_scheduled_late_s_is_surplus() {
        for (index, finish) in [(0, Some(SchedTime(9))), (4, None)] {
            let (snapshot, mut result) = baseline();
            let row = &result.operations[index];
            let mut exception = blocked(&row.op_key, ExceptionType::PredecessorDelayed);
            exception.occur_at = finish;
            result.exceptions.push(exception);
            assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
        }
    }

    #[test]
    fn lateness_requires_the_right_order_and_operation() {
        let (snapshot, mut result) = late_parts();
        result.exceptions.pop();
        let cut = &result.operations[0].op_key;
        let mark = &result.operations[1].op_key;
        let mill = &result.operations[2].op_key;
        for (order, key) in [
            (Some(&mark.order_ref), Some(cut)),
            (Some(&mark.order_ref), None),
            (Some(&mill.order_ref), Some(mark)),
            (None, Some(mark)),
        ] {
            let mut exception = timed(mark, ExceptionType::LateFinish, 12);
            exception.order_ref = order.cloned();
            exception.op_key = key.cloned();
            result.exceptions.push(exception);
            assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
            result.exceptions.pop();
        }
    }

    #[test]
    fn missing_overload() {
        let (snapshot, mut result) = baseline();
        result.exceptions.pop();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    #[test]
    fn overload_without_cause() {
        let (snapshot, mut result) = baseline();
        result.exceptions.push(overload(&result.bookings[3].target));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    fn frozen() -> (SchedulingSnapshot, SchedulingResult) {
        use BookingPhase::{Run, Setup};
        let (mut s, mut r) = group_run(&[(1, 6)], &[]);
        let id = s.resources[0].id.clone();
        let target = LoadTarget::Resource(id.clone());
        let op = &mut s.orders[0].operations[0];
        op.prior_planned_start_at = Some(SchedTime(-5));
        op.lock = Some(LockedState::FrozenSchedule {
            start_at: SchedTime(-4),
            end_at: SchedTime(3),
            bookings: vec![
                LockedBooking {
                    req_line_number: 1,
                    resource_id: id.clone(),
                    phase: Run,
                    quantity: 1,
                    start_at: SchedTime(-1),
                    end_at: SchedTime(3),
                },
                LockedBooking {
                    req_line_number: 1,
                    resource_id: id,
                    phase: Setup,
                    quantity: 1,
                    start_at: SchedTime(-4),
                    end_at: SchedTime(-1),
                },
            ],
        });
        let key = &r.operations[0].op_key;
        r.bookings = vec![
            booking(key, &target, Setup, -4, -1),
            booking(key, &target, Run, -1, 3),
        ];
        r.operations[0] = scheduled(key, -4, 3, 3, 4);
        r.operations[0].status = OperationScheduleStatus::Locked;
        (s, r)
    }

    #[test]
    fn frozen_s_include_history_but_load_starts_at_zero() -> Result<(), SchedError> {
        let (mut s, mut r) = frozen();
        let id = ExtKey("shift".into());
        s.load_buckets.push(crate::LoadBucketDef {
            bucket_id: id.clone(),
            start_at: SchedTime(-5),
            end_at: SchedTime(5),
        });
        // Run contributes [0,3), calendar contributes [1,5).
        let mut row = bucket(&r.bookings[0].target, &id, 5, 3, 4);
        row.bucket_start_at = SchedTime(-5);
        r.load_buckets.push(row);
        for mode in [CapacityMode::Infinite, CapacityMode::Finite] {
            s.config.capacity_mode = mode;
            verify_schedule(&s, &r)?;
            let mut bad = r.clone();
            bad.load_buckets[0].load_s = 7;
            assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_load_bucket_mismatch()));
        }
        Ok(())
    }

    #[test]
    fn frozen_row_and_exact_bookings_are_immutable() {
        let (s, r) = frozen();
        for change in [
            |r: &mut SchedulingResult| r.operations[0].scheduled_start_at = Some(SchedTime(-3)),
            |r: &mut SchedulingResult| r.operations[0].scheduled_end_at = Some(SchedTime(2)),
            |r: &mut SchedulingResult| r.operations[0].setup_s = 0,
            |r: &mut SchedulingResult| r.operations[0].run_s = 3,
            |r: &mut SchedulingResult| r.operations[0].status = OperationScheduleStatus::Scheduled,
            |r: &mut SchedulingResult| {
                r.operations[0].status = OperationScheduleStatus::Unscheduled
            },
            |r: &mut SchedulingResult| r.bookings[0].quantity = 2,
            |r: &mut SchedulingResult| {
                r.bookings.pop();
            },
            |r: &mut SchedulingResult| {
                let mut tail = r.bookings[1].clone();
                tail.start_at = SchedTime(1);
                r.bookings[1].end_at = SchedTime(1);
                r.bookings.push(tail);
            },
        ] {
            let mut bad = r.clone();
            change(&mut bad);
            assert!(
                verify_schedule(&s, &bad).is_err_and(|e| e.is_lock_violation()),
                "{bad:?}"
            );
        }
        let (s, mut r) = baseline();
        r.operations[0].status = OperationScheduleStatus::Locked;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_result()));
    }

    fn progress() -> (SchedulingSnapshot, SchedulingResult) {
        let (mut s, mut r) = group_run(&[(0, 10)], &[(0, 2), (5, 10)]);
        s.config.horizon_end_at = SchedTime(10);
        let id = s.resources[1].id.clone();
        let op = &mut s.orders[0].operations[0];
        op.run_duration = RunDuration::FixedSeconds(6);
        op.run_interruptible = true;
        op.base_setup_s = 3;
        op.lock = Some(LockedState::InProgress {
            actual_started_at: SchedTime(-8),
            setup_complete: true,
            elapsed_setup_s: 1,
            elapsed_run_s: 2,
            assignments: vec![LockedAssignment {
                req_line_number: 1,
                resource_id: id.clone(),
            }],
        });
        // Four remaining seconds on the second member, two on each shift.
        let target = LoadTarget::Resource(id);
        let key = &r.operations[0].op_key;
        r.bookings = vec![
            booking(key, &target, BookingPhase::Run, 0, 2),
            booking(key, &target, BookingPhase::Run, 5, 7),
        ];
        r.operations[0] = scheduled(key, -8, 7, 0, 4);
        r.operations[0].status = OperationScheduleStatus::Locked;
        (s, r)
    }

    #[test]
    fn completed_setup_and_interruptible_run_over_gap() -> Result<(), SchedError> {
        let (mut s, mut r) = progress();
        for mode in [CapacityMode::Infinite, CapacityMode::Finite] {
            s.config.capacity_mode = mode;
            verify_schedule(&s, &r)?;
        }
        let mut tail = r.bookings[1].clone();
        tail.start_at = SchedTime(6);
        r.bookings[1].end_at = SchedTime(6);
        r.bookings.push(tail);
        verify_schedule(&s, &r)?;
        r.bookings[1].end_at = SchedTime(7);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_lock_violation()));
        Ok(())
    }

    #[test]
    fn progress_preserves_assignment_times_and_remaining_work() {
        let (s, r) = progress();
        let mut bad = r.clone();
        bad.bookings[0].target = LoadTarget::Resource(s.resources[0].id.clone());
        assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_lock_violation()));
        let mut bad = r.clone();
        bad.bookings[1].start_at = SchedTime(4);
        assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_lock_violation()));
        let mut bad = r.clone();
        bad.operations[0].setup_s = 2;
        assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_lock_violation()));
        let mut bad = r;
        bad.operations[0].run_s = 6;
        assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_lock_violation()));
    }

    #[test]
    fn wall_clock_run_crosses_shift_end() -> Result<(), SchedError> {
        let (mut s, mut r) = progress();
        s.orders[0].operations[0].run_interruptible = false;
        r.bookings.truncate(1);
        r.bookings[0].end_at = SchedTime(4);
        r.operations[0].scheduled_end_at = Some(SchedTime(4));
        verify_schedule(&s, &r)
    }

    #[test]
    fn mixed_progress_runs_after_remaining_setup() -> Result<(), SchedError> {
        use BookingPhase::{Run, Setup};
        let (mut s, mut r) = progress();
        let op = &mut s.orders[0].operations[0];
        let Some(LockedState::InProgress {
            setup_complete,
            elapsed_run_s,
            ..
        }) = &mut op.lock
        else {
            unreachable!("progress fixture must have an in-progress lock")
        };
        *setup_complete = false;
        *elapsed_run_s = 0;
        op.run_duration = RunDuration::FixedSeconds(4);
        op.setup_interruptible = false;
        // 3 - 1 = 2 wall seconds of setup, then the next shift at 5.
        r.operations[0].setup_s = 2;
        r.operations[0].scheduled_end_at = Some(SchedTime(9));
        r.bookings[0].phase = Setup;
        r.bookings[1].end_at = SchedTime(9);
        verify_schedule(&s, &r)?;
        // Three open setup seconds end at 6, then four wall seconds.
        let op = &mut s.orders[0].operations[0];
        op.base_setup_s = 4;
        op.setup_interruptible = true;
        op.run_interruptible = false;
        r.operations[0].setup_s = 3;
        r.operations[0].scheduled_end_at = Some(SchedTime(10));
        r.bookings[1].phase = Setup;
        r.bookings[1].end_at = SchedTime(6);
        r.bookings.push(booking(
            &r.operations[0].op_key,
            &r.bookings[0].target,
            Run,
            6,
            10,
        ));
        verify_schedule(&s, &r)
    }

    #[test]
    fn progress_with_no_work_ends_at_zero() -> Result<(), SchedError> {
        let (mut s, mut r) = progress();
        s.orders[0].operations[0].run_duration = RunDuration::FixedSeconds(1);
        r.operations[0].run_s = 0;
        r.operations[0].scheduled_end_at = Some(SchedTime(0));
        r.bookings.clear();
        verify_schedule(&s, &r)
    }

    #[test]
    fn progress_rate_uses_assigned_member_and_remaining_quantity() -> Result<(), SchedError> {
        let (mut s, mut r) = progress();
        // ceil(3600 / (600 * 2)) = 3, with no deduction for elapsed run.
        s.orders[0].operations[0].run_duration = RunDuration::RatePerHour(600.into());
        s.resources[1].efficiency_factor = Decimal::TWO;
        r.operations[0].run_s = 3;
        r.operations[0].scheduled_end_at = Some(SchedTime(6));
        r.bookings[1].end_at = SchedTime(6);
        verify_schedule(&s, &r)
    }

    #[test]
    fn snapshot_bucket_and_rate_precede_missing_rows() {
        let (mut s, mut r) = baseline();
        r.operations.clear();
        let end = s.load_buckets[0].end_at;
        s.load_buckets[0].end_at = s.load_buckets[0].start_at;
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_invalid_snapshot(), "{err}");
        s.load_buckets[0].end_at = end;
        s.orders[0].operations[1].run_duration = RunDuration::RatePerHour(Decimal::ZERO);
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_invalid_duration(), "{err}");
    }

    #[test]
    fn invalid_lock_precedes_result_errors_in_either_id_order() {
        let (mut s, mut r) = finite_jobs();
        s.config.horizon_end_at = SchedTime(2);
        s.calendars[0].intervals[0].end_at = SchedTime(2);
        s.orders[1].operations[0].lock =
            Some(freeze(&s.resources[0].id, &[(BookingPhase::Run, 0, 3)]));
        r.operations.clear();
        r.bookings.clear();
        for id in ["z", "a"] {
            s.orders[1].order_ref = crate::OrderRef::WorkOrder(ExtKey(id.into()));
            let err = verify_schedule(&s, &r).unwrap_err();
            assert!(err.is_invalid_snapshot(), "{err}");
        }
        let row = scheduled(&op_key(&s.orders[0].order_ref, "cut"), 0, 1, 0, 1);
        r.operations = vec![row.clone(), row];
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_invalid_snapshot(), "{err}");
    }

    #[test]
    fn lock_references_precede_lock_horizons_in_either_id_order() {
        let (mut s, r) = finite_jobs();
        s.orders[0].operations[0].lock =
            Some(freeze(&s.resources[0].id, &[(BookingPhase::Run, 0, 21)]));
        s.config.horizon_end_at = SchedTime(20);
        s.orders[1].operations[0].lock = Some(in_progress(&ExtKey("unknown".into()), 0, 0));
        for id in ["z", "a"] {
            s.orders[1].order_ref = crate::OrderRef::WorkOrder(ExtKey(id.into()));
            let err = verify_schedule(&s, &r).unwrap_err();
            assert!(err.is_missing_reference(), "{err}");
        }
    }

    #[test]
    fn changed_locked_predecessor_does_not_block_its_successor() -> Result<(), SchedError> {
        let (mut s, mut r) = released_operation(None, 1, 0, 1);
        let id = &s.resources[0].id;
        s.orders[0].operations[0].lock = Some(freeze(id, &[(BookingPhase::Run, 0, 1)]));
        r.operations[0].status = OperationScheduleStatus::Locked;
        s.orders[0].operations.push(operation(
            "mark",
            2,
            ResourceSelector::Specific(id.clone()),
            RunDuration::FixedSeconds(1),
        ));
        let key = op_key(&s.orders[0].order_ref, "mark");
        r.operations.push(scheduled(&key, 1, 2, 0, 1));
        r.bookings.push(booking(
            &key,
            &r.bookings[0].target,
            BookingPhase::Run,
            1,
            2,
        ));
        for mode in [CapacityMode::Infinite, CapacityMode::Finite] {
            s.config.capacity_mode = mode;
            verify_schedule(&s, &r)?;
            for end in [Some(SchedTime(2)), None] {
                let mut bad = r.clone();
                bad.operations[0].scheduled_end_at = end;
                let err = verify_schedule(&s, &bad).unwrap_err();
                assert!(err.is_lock_violation(), "{err}");
            }
            let mut bad = r.clone();
            bad.operations[0] = held(
                &r.operations[0].op_key,
                ExceptionType::PredecessorUnscheduled,
            );
            let err = verify_schedule(&s, &bad).unwrap_err();
            assert!(err.is_lock_violation(), "{err}");
        }
        Ok(())
    }

    #[test]
    fn changed_locked_successor_does_not_claim_a_blocked_predecessor() {
        let (mut s, mut r) = finite_jobs();
        s.orders[1].operations[0].lock =
            Some(freeze(&s.resources[0].id, &[(BookingPhase::Run, 3, 6)]));
        s.precedence_edges.push(PrecedenceEdge {
            predecessor: r.operations[0].op_key.clone(),
            successor: r.operations[1].op_key.clone(),
            lag: EdgeLag::WallSeconds(0),
        });
        r.operations[1] = held(
            &r.operations[1].op_key,
            ExceptionType::PredecessorUnscheduled,
        );
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_lock_violation(), "{err}");
    }

    #[test]
    fn changed_lock_precedes_locked_lateness_and_load_errors() -> Result<(), SchedError> {
        let (s, mut r) = conflicting_locks();
        r.operations[0].late_s = 0;
        r.operations[1].scheduled_start_at = Some(SchedTime(0));
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_lock_violation(), "{err}");

        let (mut s, mut r) = frozen();
        let id = ExtKey("shift".into());
        s.load_buckets.push(crate::LoadBucketDef {
            bucket_id: id.clone(),
            start_at: SchedTime(1),
            end_at: SchedTime(3),
        });
        // The frozen run and calendar both cover all of [1, 3).
        r.load_buckets
            .push(bucket(&r.bookings[1].target, &id, 3, 2, 2));
        verify_schedule(&s, &r)?;
        r.bookings[1].end_at = SchedTime(2);
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_lock_violation(), "{err}");
        Ok(())
    }

    #[test]
    fn locks_must_fit_inside_horizon() -> Result<(), SchedError> {
        let (mut s, r) = progress();
        // Eight seconds remain, but the two shifts supply only seven.
        s.orders[0].operations[0].run_duration = RunDuration::FixedSeconds(10);
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_invalid_snapshot(), "{err}");
        for value in ["parts", "cut", "1"] {
            assert!(err.to_string().contains(value), "{err}");
        }
        let op = &mut s.orders[0].operations[0];
        op.run_interruptible = false;
        op.run_duration = RunDuration::FixedSeconds(13);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_snapshot()));
        let (mut s, r) = frozen();
        s.calendars[0].intervals.clear();
        s.config.horizon_end_at = SchedTime(2);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_snapshot()));
        Ok(())
    }

    #[test]
    fn invalid_lock_references_and_shapes() {
        let (mut s, r) = progress();
        let lock = &mut s.orders[0].operations[0].lock;
        let Some(LockedState::InProgress { assignments, .. }) = lock else {
            unreachable!("progress fixture must have an in-progress lock")
        };
        assignments[0].req_line_number = 9;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_missing_reference()));
        let (mut s, r) = progress();
        s.resource_groups[0].member_resource_ids.pop();
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_snapshot()));
        let (mut s, r) = progress();
        let Some(LockedState::InProgress { assignments, .. }) = &mut s.orders[0].operations[0].lock
        else {
            unreachable!("progress fixture must have an in-progress lock")
        };
        assignments.clear();
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_snapshot()));
        let (mut s, r) = progress();
        let Some(LockedState::InProgress {
            actual_started_at, ..
        }) = &mut s.orders[0].operations[0].lock
        else {
            unreachable!("progress fixture must have an in-progress lock")
        };
        *actual_started_at = SchedTime(1);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_snapshot()));
        for change in [
            |b: &mut LockedBooking| b.quantity = 2,
            |b: &mut LockedBooking| b.resource_id = ExtKey("b".into()),
            |b: &mut LockedBooking| b.start_at = SchedTime(-2),
            |b: &mut LockedBooking| b.end_at = SchedTime(-1),
            |b: &mut LockedBooking| b.end_at = SchedTime(4),
        ] {
            let (mut s, r) = frozen();
            let Some(LockedState::FrozenSchedule { bookings, .. }) =
                &mut s.orders[0].operations[0].lock
            else {
                unreachable!("frozen fixture must have a frozen lock")
            };
            change(&mut bookings[0]);
            assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_snapshot()));
        }
        let (mut s, r) = frozen();
        let Some(LockedState::FrozenSchedule { bookings, .. }) =
            &mut s.orders[0].operations[0].lock
        else {
            unreachable!("frozen fixture must have a frozen lock")
        };
        bookings[0].resource_id = ExtKey("unknown".into());
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_missing_reference()));
    }

    fn conflicting_locks() -> (SchedulingSnapshot, SchedulingResult) {
        use ExceptionType::{
            LateFinish, LockedLate, LockedMaterialViolation, LockedOverlap,
            LockedPrecedenceViolation,
        };
        let (mut s, mut r) = frozen();
        s.config.material_mode = MaterialConstraintMode::On;
        let mut other = s.orders[0].operations[0].clone();
        other.op_id = ExtKey("other".into());
        other.durable_key = "other".into();
        other.line_number = 2;
        other.material_status = MaterialStatus::UnknownBlocked;
        s.orders[0].operations.push(other);
        s.orders[0].due_at = SchedTime(1);
        let a = r.operations[0].op_key.clone();
        let b = op_key(&a.order_ref, "other");
        s.precedence_edges.push(PrecedenceEdge {
            predecessor: a.clone(),
            successor: b.clone(),
            lag: EdgeLag::WallSeconds(u64::MAX),
        });
        let mut second = r.operations[0].clone();
        second.op_key = b.clone();
        // The locked successor starts before zero, clamping the first deadline to zero.
        r.operations[0].late_s = 3;
        r.operations[0].status_reason = Some(LockedLate);
        second.late_s = 2;
        second.status_reason = Some(LockedLate);
        r.operations.push(second);
        for mut booking in r.bookings.clone() {
            booking.op_key = b.clone();
            r.bookings.push(booking);
        }
        for key in [&a, &b] {
            let mut overlap = timed(key, LockedOverlap, 0);
            overlap.target = Some(r.bookings[0].target.clone());
            r.exceptions.push(overlap);
        }
        r.exceptions.extend([
            timed(&b, LockedPrecedenceViolation, -4),
            timed(&b, LockedMaterialViolation, -4),
            timed(&a, LockedLate, 3),
            timed(&b, LockedLate, 3),
            timed(&b, LateFinish, 3),
        ]);
        (s, r)
    }

    #[test]
    fn overlapping_locks_require_exact_reports_in_both_modes() -> Result<(), SchedError> {
        let (mut s, r) = conflicting_locks();
        for mode in [CapacityMode::Infinite, CapacityMode::Finite] {
            s.config.capacity_mode = mode;
            verify_schedule(&s, &r)?;
            for (i, report) in r.exceptions.iter().enumerate() {
                let conflict = mode == CapacityMode::Finite
                    && report.exception_type == ExceptionType::LockedOverlap;
                let mut missing = r.clone();
                missing.exceptions.remove(i);
                let err = verify_schedule(&s, &missing).unwrap_err();
                assert!(
                    if conflict {
                        err.is_concurrency_violation()
                    } else {
                        err.is_missing_exception()
                    },
                    "{err}"
                );
                let mut wrong = r.clone();
                wrong.exceptions[i].occur_at = Some(SchedTime(2));
                assert!(verify_schedule(&s, &wrong).is_err_and(|e| e.is_missing_exception()));
                let mut wrong = r.clone();
                wrong.exceptions[i].target = Some(LoadTarget::Resource(s.resources[1].id.clone()));
                let err = verify_schedule(&s, &wrong).unwrap_err();
                assert!(
                    if conflict {
                        err.is_concurrency_violation()
                    } else {
                        err.is_missing_exception()
                    },
                    "{err}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn lock_rejects_unearned_reports_and_past_due_start() {
        use ExceptionType::{
            LockedLate, LockedMaterialViolation, LockedOverlap, LockedPrecedenceViolation,
            PastDueStart,
        };
        let (s, r) = frozen();
        for (exception_type, t) in [
            (LockedOverlap, 0),
            (LockedMaterialViolation, -4),
            (LockedPrecedenceViolation, -4),
            (LockedLate, 3),
            (PastDueStart, -5),
        ] {
            let mut bad = r.clone();
            let mut extra = timed(&r.operations[0].op_key, exception_type, t);
            if exception_type == LockedOverlap {
                extra.target = Some(r.bookings[0].target.clone());
            }
            bad.exceptions.push(extra);
            assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_missing_exception()));
        }
    }

    #[test]
    fn lock_reports_only_material_and_predecessor_conflicts() -> Result<(), SchedError> {
        use ExceptionType::{
            LockedMaterialViolation, LockedPrecedenceViolation, MaterialUnavailable,
        };
        let (mut s, mut r) = frozen();
        s.config.material_mode = MaterialConstraintMode::On;
        s.orders[0].earliest_start_at = Some(SchedTime(1));
        s.orders[0].operations[0].material_status = MaterialStatus::ReadyAt(SchedTime(-4));
        verify_schedule(&s, &r)?;
        s.orders[0].operations[0].material_status = MaterialStatus::ReadyAt(SchedTime(-3));
        let key = &r.operations[0].op_key;
        r.exceptions.push(timed(key, LockedMaterialViolation, -4));
        verify_schedule(&s, &r)?;
        let mut pred = operation(
            "before",
            0,
            ResourceSelector::Specific(s.resources[0].id.clone()),
            RunDuration::FixedSeconds(1),
        );
        pred.material_status = MaterialStatus::UnknownBlocked;
        s.orders[0].operations.push(pred);
        let pred = op_key(&key.order_ref, "before");
        r.exceptions.extend([
            blocked(&pred, MaterialUnavailable),
            timed(key, LockedPrecedenceViolation, -4),
        ]);
        r.operations.push(held(&pred, MaterialUnavailable));
        verify_schedule(&s, &r)
    }

    #[test]
    fn locked_lateness_requires_reason_and_due_time_bound() {
        let (s, r) = conflicting_locks();
        for seconds in [0, 1] {
            let mut bad = r.clone();
            bad.operations[1].late_s = seconds;
            assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_invalid_result()));
        }
        for reason in [
            None,
            Some(ExceptionType::InsufficientLeadTime),
            Some(ExceptionType::CapacityConstrained),
        ] {
            let mut bad = r.clone();
            bad.operations[1].status_reason = reason;
            assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_invalid_result()));
        }
        let (s, mut r) = late_parts();
        r.operations[0].status_reason = Some(ExceptionType::LockedLate);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_result()));
    }

    fn finite_jobs() -> (SchedulingSnapshot, SchedulingResult) {
        let (mut s, mut r) = released_operation(None, 3, 0, 3);
        s.config.capacity_mode = CapacityMode::Finite;
        let mut other = s.orders[0].clone();
        other.order_ref = crate::OrderRef::WorkOrder(ExtKey("second".into()));
        other.durable_key = "second".into();
        let key = op_key(&other.order_ref, "cut");
        s.orders.push(other);
        r.operations.push(scheduled(&key, 3, 6, 0, 3));
        r.bookings.push(booking(
            &key,
            &r.bookings[0].target,
            BookingPhase::Run,
            3,
            6,
        ));
        (s, r)
    }

    #[test]
    fn only_infinite_capacity_allows_overlapping_jobs() -> Result<(), SchedError> {
        let (mut s, mut r) = finite_jobs();
        verify_schedule(&s, &r)?;
        let key = &r.operations[1].op_key;
        r.operations[1] = scheduled(key, 2, 5, 0, 3);
        r.bookings[1].start_at = SchedTime(2);
        r.bookings[1].end_at = SchedTime(5);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
        s.config.capacity_mode = CapacityMode::Infinite;
        verify_schedule(&s, &r)?;
        s.orders[0].operations[0].lock = Some(LockedState::FrozenSchedule {
            start_at: SchedTime(0),
            end_at: SchedTime(3),
            bookings: vec![LockedBooking {
                req_line_number: 1,
                resource_id: s.resources[0].id.clone(),
                phase: BookingPhase::Run,
                quantity: 1,
                start_at: SchedTime(0),
                end_at: SchedTime(3),
            }],
        });
        r.operations[0].status = OperationScheduleStatus::Locked;
        verify_schedule(&s, &r)?;
        s.config.capacity_mode = CapacityMode::Finite;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
        Ok(())
    }

    #[test]
    fn finite_sweep_checks_bookings_before_envelopes() {
        let (s, mut r) = finite_jobs();
        r.bookings[1].start_at = SchedTime(2);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
    }

    #[test]
    fn finite_duplicate_booking_conflicts_on_its_resource() {
        let (s, mut r) = finite_jobs();
        r.bookings.push(r.bookings[0].clone());
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
    }

    #[test]
    fn mixed_group_targets_fail_independently_of_booking_order() {
        let (mut s, mut r) = finite_jobs();
        let mut other = s.resources[0].clone();
        other.id = ExtKey("other".into());
        other.durable_key = "other".into();
        let group_id = ExtKey("shop".into());
        s.resource_groups.push(crate::ResourceGroup {
            id: group_id.clone(),
            durable_key: "shop".into(),
            site_location_id: other.site_location_id.clone(),
            member_resource_ids: vec![s.resources[0].id.clone(), other.id.clone()],
        });
        s.orders[1].operations[0].requirements[0].selector = ResourceSelector::Group {
            group_id,
            required_capabilities: vec![],
        };
        // Job two holds the other machine from 0 to 3. Only its last
        // second is attributed to the first machine by mistake.
        r.operations[1] = scheduled(&r.operations[1].op_key, 0, 3, 0, 3);
        r.bookings[1].start_at = SchedTime(2);
        r.bookings[1].end_at = SchedTime(3);
        r.bookings.push(booking(
            &r.operations[1].op_key,
            &LoadTarget::Resource(other.id.clone()),
            BookingPhase::Run,
            0,
            2,
        ));
        s.resources.push(other);
        for _ in 0..2 {
            assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_capability_violation()));
            r.bookings.reverse();
        }
    }

    fn job_in_frozen_gap() -> (SchedulingSnapshot, SchedulingResult) {
        use BookingPhase::{Run, Setup};
        let (mut s, mut r) = finite_jobs();
        let id = &s.resources[0].id;
        s.orders[0].operations[0].lock = Some(freeze(id, &[(Setup, 0, 2), (Run, 5, 8)]));
        let target = &r.bookings[0].target;
        let a = &r.operations[0].op_key;
        let b = &r.operations[1].op_key;
        r.bookings = vec![
            booking(a, target, Setup, 0, 2),
            booking(a, target, Run, 5, 8),
            booking(b, target, Run, 2, 5),
        ];
        r.operations = vec![scheduled(a, 0, 8, 2, 3), scheduled(b, 2, 5, 0, 3)];
        r.operations[0].status = OperationScheduleStatus::Locked;
        (s, r)
    }

    #[test]
    fn finite_lock_holds_the_gap_between_setup_and_run() {
        let (s, r) = job_in_frozen_gap();
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
    }

    #[test]
    fn finite_job_can_start_at_lock_end() -> Result<(), SchedError> {
        let (s, mut r) = job_in_frozen_gap();
        r.operations[1] = scheduled(&r.operations[1].op_key, 8, 11, 0, 3);
        r.bookings[2].start_at = SchedTime(8);
        r.bookings[2].end_at = SchedTime(11);
        verify_schedule(&s, &r)
    }

    #[test]
    fn infinite_job_can_use_the_gap_between_frozen_bookings() -> Result<(), SchedError> {
        let (mut s, r) = job_in_frozen_gap();
        s.config.capacity_mode = CapacityMode::Infinite;
        verify_schedule(&s, &r)
    }

    #[test]
    fn finite_locks_can_interleave_without_overlapping_bookings() -> Result<(), SchedError> {
        use BookingPhase::{Run, Setup};
        let (mut s, mut r) = job_in_frozen_gap();
        s.orders[1].operations[0].lock =
            Some(freeze(&s.resources[0].id, &[(Setup, 2, 5), (Run, 8, 10)]));
        r.operations[1] = scheduled(&r.operations[1].op_key, 2, 10, 3, 2);
        r.operations[1].status = OperationScheduleStatus::Locked;
        r.bookings[2].phase = Setup;
        r.bookings.push(booking(
            &r.operations[1].op_key,
            &r.bookings[0].target,
            Run,
            8,
            10,
        ));
        verify_schedule(&s, &r)
    }

    #[test]
    fn finite_frozen_lock_with_past_setup_holds_from_zero() {
        use BookingPhase::{Run, Setup};
        let (mut s, mut r) = finite_jobs();
        s.orders[1].operations[0].lock =
            Some(freeze(&s.resources[0].id, &[(Setup, -2, 0), (Run, 3, 6)]));
        r.operations[1] = scheduled(&r.operations[1].op_key, -2, 6, 2, 3);
        r.operations[1].status = OperationScheduleStatus::Locked;
        r.bookings.push(booking(
            &r.operations[1].op_key,
            &r.bookings[0].target,
            Setup,
            -2,
            0,
        ));
        // The unlocked job fills [0, 3) before the lock resumes.
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
    }

    #[test]
    fn finite_completed_lock_leaves_the_resource_free_at_zero() -> Result<(), SchedError> {
        let (mut s, mut r) = finite_jobs();
        s.orders[1].operations[0].lock = Some(in_progress(&s.resources[0].id, -3, 3));
        r.operations[1] = scheduled(&r.operations[1].op_key, -3, 0, 0, 0);
        r.operations[1].status = OperationScheduleStatus::Locked;
        r.bookings.truncate(1);
        verify_schedule(&s, &r)
    }

    #[test]
    fn duration_check_precedes_lock_integrity_and_locked_lateness() {
        let (mut s, mut r) = finite_jobs();
        let id = s.resources[0].id.clone();
        s.orders[0].operations[0].lock = Some(LockedState::FrozenSchedule {
            start_at: SchedTime(0),
            end_at: SchedTime(3),
            bookings: vec![LockedBooking {
                req_line_number: 1,
                resource_id: id,
                phase: BookingPhase::Run,
                quantity: 1,
                start_at: SchedTime(0),
                end_at: SchedTime(3),
            }],
        });
        r.operations[0].status = OperationScheduleStatus::Locked;
        r.operations[0].late_s = 1;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_result()));
        r.operations[0].run_s = 2;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_lock_violation()));
        r.operations[1].run_s = 2;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_setup_violation()));
    }

    #[test]
    fn finite_jobs_respect_precedence_and_material() {
        let (mut s, r) = finite_jobs();
        s.config.material_mode = MaterialConstraintMode::On;
        s.orders[1].operations[0].material_status = MaterialStatus::ReadyAt(SchedTime(4));
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_material_violation()));
        s.precedence_edges.push(PrecedenceEdge {
            predecessor: r.operations[0].op_key.clone(),
            successor: r.operations[1].op_key.clone(),
            lag: EdgeLag::WallSeconds(1),
        });
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_precedence_violation()));
    }

    #[test]
    fn finite_window_reserves_open_tail_between_setup_and_run() -> Result<(), SchedError> {
        let (mut s, mut r) = finite_jobs();
        s.calendars[0].intervals[0].end_at = SchedTime(6);
        s.calendars[0].intervals.push(crate::TimeInterval {
            start_at: SchedTime(8),
            end_at: SchedTime(14),
        });
        // Setup [0,3) leaves only three seconds. The four-second run needs the next shift.
        let op = &mut s.orders[0].operations[0];
        op.base_setup_s = 3;
        op.run_duration = RunDuration::FixedSeconds(4);
        op.run_interruptible = false;
        let key = r.operations[0].op_key.clone();
        r.operations[0] = scheduled(&key, 0, 12, 3, 4);
        r.bookings[0].phase = BookingPhase::Setup;
        r.bookings.push(booking(
            &key,
            &r.bookings[0].target,
            BookingPhase::Run,
            8,
            12,
        ));
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
        s.config.capacity_mode = CapacityMode::Infinite;
        verify_schedule(&s, &r)
    }

    #[test]
    fn finite_group_checks_the_named_member_only() -> Result<(), SchedError> {
        let (mut s, mut r) = group_run(&[(0, 8)], &[(0, 8)]);
        s.config.capacity_mode = CapacityMode::Finite;
        let group = r.bookings[0].target.clone();
        let a = LoadTarget::Resource(s.resources[0].id.clone());
        let b = LoadTarget::Resource(s.resources[1].id.clone());
        r.bookings[0].target = b.clone();
        r.bookings[0].end_at = SchedTime(3);
        r.bookings.push(booking(
            &r.operations[0].op_key,
            &b,
            BookingPhase::Run,
            3,
            6,
        ));
        verify_schedule(&s, &r)?;
        for wrong in [group, a] {
            let mut bad = r.clone();
            bad.bookings[0].target = wrong;
            assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_capability_violation()));
        }
        let mut outside = s.clone();
        outside.resource_groups[0].member_resource_ids.pop();
        assert!(verify_schedule(&outside, &r).is_err_and(|e| e.is_capability_violation()));
        let mut closed = s.clone();
        closed.calendars[1].intervals.clear();
        assert!(verify_schedule(&closed, &r).is_err_and(|e| e.is_calendar_violation()));
        s.resources[1].efficiency_factor = Decimal::TWO;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_setup_violation()));
        r.bookings.pop();
        r.operations[0].run_s = 3;
        r.operations[0].scheduled_end_at = Some(SchedTime(3));
        verify_schedule(&s, &r)
    }

    #[test]
    fn finite_group_zero_work_names_no_member() -> Result<(), SchedError> {
        let (mut s, mut r) = group_run(&[(2, 8)], &[]);
        s.config.capacity_mode = CapacityMode::Finite;
        s.orders[0].operations[0].remaining_qty = Decimal::ZERO;
        r.operations[0] = scheduled(&r.operations[0].op_key, 0, 0, 0, 0);
        r.bookings.clear();
        verify_schedule(&s, &r)
    }

    #[test]
    fn capacity_constrained_requires_finite_mode_and_a_report() -> Result<(), SchedError> {
        use ExceptionType::{CapacityConstrained, LateFinish};
        let (mut s, mut r) = finite_jobs();
        s.orders[1].due_at = SchedTime(5);
        let row = &mut r.operations[1];
        row.late_s = 1;
        row.status_reason = Some(CapacityConstrained);
        r.exceptions.extend([
            timed(&row.op_key, LateFinish, 6),
            timed(&row.op_key, CapacityConstrained, 6),
        ]);
        verify_schedule(&s, &r)?;
        s.config.capacity_mode = CapacityMode::Infinite;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_result()));
        s.config.capacity_mode = CapacityMode::Finite;
        r.exceptions.pop();
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_missing_exception()));
        Ok(())
    }

    #[test]
    fn unsupported_finite_features_are_ignored_in_infinite_mode() -> Result<(), SchedError> {
        let (s, r) = finite_jobs();
        for change in [
            |s: &mut SchedulingSnapshot| s.config.direction = Direction::Backward,
            |s: &mut SchedulingSnapshot| {
                s.config.priority_policy = PriorityPolicy::SetupAwareDueDate { lookahead_s: 1 }
            },
            |s: &mut SchedulingSnapshot| {
                s.setup_matrix.push(SetupMatrixEntry {
                    resource_id: s.resources[0].id.clone(),
                    from: SetupFrom::Any,
                    to_family_id: ExtKey("family".into()),
                    setup_s: 1,
                })
            },
        ] {
            let mut bad = s.clone();
            change(&mut bad);
            assert!(verify_schedule(&bad, &r).is_err_and(|e| e.is_unsupported_feature()));
            bad.config.capacity_mode = CapacityMode::Infinite;
            verify_schedule(&bad, &r)?;
        }
        Ok(())
    }
}
