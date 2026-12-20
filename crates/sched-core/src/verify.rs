//! Independent checks against raw inputs in both capacity modes (section 4.5).
//!
//! Return the first error in this order:
//! 1. Check snapshot inputs before result coverage. Resolve pin references
//!    before checking pin horizons, in order of durable order key and line.
//! 2. Compare pins by booking in both modes. In finite mode, keep unpinned
//!    bookings out of pin windows and all other bookings out of each
//!    unpinned operation's window on the same resource from time zero.
//! 3. For each unpinned operation, check the order's earliest start (at
//!    least zero) before status, tardiness and reason agreement, bookings,
//!    calendar coverage, continuity, phase order and envelope.
//! 4. Edge precedence using snapshot pin windows, then material, then pool
//!    availability and durations.
//! 5. Integrity of all pins, then pinned lateness, sparse load rows from zero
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
    BookingPhase, CapacityMode, Continuity, Direction, DispatchPolicy, EdgeLag, ExceptionType,
    ExtKey, LoadBucketDef, LoadTarget, MaterialConstraintMode, MaterialStatus, OpKey,
    OperationScheduleStatus, PinnedState, PrecedenceEdge, RequirementPhase, ResourceBooking,
    ResourceSelector, RunDuration, SchedError, SchedOperation, SchedTime, ScheduledOperation,
    SchedulingResult, SchedulingSnapshot, SiteWorkingDay, TimeInterval, duration, error, intervals,
};

/// Checks the proposed result without calling validation or either scheduling pass.
///
/// Resolve references, calendars and dependencies directly from the snapshot.
/// Only interval and duration primitives are shared with placement. Check
/// phase unions, continuity, envelopes, durations and blocking constraints.
/// A finite pool booking must name the same member throughout. Infinite
/// pool bookings need one member that satisfies every placement check.
/// Frozen segments must match exactly. Work in progress may be segmented
/// differently if each phase preserves the same disjoint union.
/// Check tardiness against the due-time lower bound and match all exceptions
/// by type, order, operation, target, timestamp and count. Ignore reason text.
/// Do not search for placements or infer dispatch order, waiting, latest
/// finishes, exact tardiness or root causes.
///
/// # Errors
///
/// Use [SchedError::is_invalid_snapshot] for malformed snapshot data and
/// [SchedError::is_invalid_result] for malformed results or wrong statuses.
/// A changed pin gives [SchedError::is_pin_violation]. Finite contention
/// or an unreported finite pin overlap gives [SchedError::is_concurrency_violation].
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
        if matches!(config.dispatch_policy, DispatchPolicy::SetupAwareEdd { .. }) {
            return Err(error::unsupported_feature("setup-aware dispatch"));
        }
        if !snapshot.setup_matrix.is_empty() {
            return Err(error::unsupported_feature("finite setup matrix"));
        }
    }
    if config.horizon_end_s <= SchedTime(0) {
        return Err(error::invalid_snapshot("nonpositive scheduling horizon"));
    }
    let buckets = index(&snapshot.load_buckets, |b| &b.bucket_id, "bucket")?;
    if buckets.values().any(|b| b.start_s >= b.end_s) {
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
    for op in ops.values_mut().filter(|op| op.pin.is_none()) {
        check_order_start(op)?;
        op.check_placement(config.horizon_end_s, finite)?;
    }
    let precedence = check_precedence(config.horizon_end_s, &ops, edges)?;
    let material_on = config.material_mode == MaterialConstraintMode::On;
    for op in ops.values().filter(|op| op.pin.is_none()) {
        if material_on {
            op.check_material()?;
        } else if op.blocked_by(ExceptionType::MaterialUnavailable) {
            return Err(error::invalid_result(format!(
                "material unavailable with material constraints off for {:?}",
                op.row.op_key
            )));
        }
    }
    for op in ops.values().filter(|op| op.pin.is_none()) {
        op.check_work()?;
    }
    for op in ops.values() {
        if let Some(pin) = &op.pin {
            pin.check(op)?;
        }
    }
    for op in ops.values() {
        if let Some(pin) = &op.pin {
            op.check_lateness(pin.end, finite)?;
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
    // A specific target has one member. Pools use durable key order (C5).
    members: Vec<Member<'a>>,
}

impl Projection<'_> {
    fn capacity(&self, bucket: TimeInterval) -> Result<u64, SchedError> {
        // Distinct resources can share a calendar and each contributes its open time.
        self.members.iter().try_fold(0_u64, |sum, member| {
            sum.checked_add(intervals::open_seconds(member.calendar, bucket))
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
            if window.start_s < end
                || window.end_s <= window.start_s
                || window.end_s > snapshot.config.horizon_end_s
            {
                return Err(error::invalid_snapshot("invalid availability intervals"));
            }
            end = window.end_s;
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
        let mut pool = Vec::new();
        for member_id in group.member_resource_ids.iter().collect::<BTreeSet<_>>() {
            let &member = members
                .get(member_id)
                .ok_or_else(|| error::missing_reference("pool member"))?;
            pool.push(member);
        }
        pool.sort_by_key(|member| member.durable_key);
        targets.insert(
            LoadTarget::Pool {
                group_id: id.clone(),
                required_capabilities: vec![],
            },
            Projection { members: pool },
        );
    }
    Ok(targets)
}

struct Operation<'a> {
    order_key: &'a str,
    input: &'a SchedOperation,
    pin: Option<Pin<'a>>,
    row: &'a ScheduledOperation,
    earliest_start_s: SchedTime,
    due_s: SchedTime,
    late_finish: bool,
    target: &'a LoadTarget,
    candidates: Vec<&'a Member<'a>>,
    bookings: Vec<&'a ResourceBooking>,
    setup: u64,
    run: u64,
}

fn primary_target(op: &SchedOperation) -> Result<LoadTarget, SchedError> {
    if op.requirements.len() > 1 {
        return Err(error::unsupported_feature("secondary requirements"));
    }
    let Some(req) = op.requirements.first() else {
        return Err(error::invalid_snapshot("missing primary requirement"));
    };
    if req.phase != RequirementPhase::SetupAndRun || req.continuity != Continuity::SameInstance {
        return Err(error::unsupported_feature(
            "requirement phase or continuity",
        ));
    }
    if !req.is_primary || req.quantity != 1 {
        return Err(error::invalid_snapshot("expected one primary unit"));
    }
    match &req.selector {
        ResourceSelector::Specific(id) => Ok(LoadTarget::Resource(id.clone())),
        ResourceSelector::Pool {
            group_id,
            required_capabilities,
        } if required_capabilities.is_empty() => Ok(LoadTarget::Pool {
            group_id: group_id.clone(),
            required_capabilities: vec![],
        }),
        ResourceSelector::Pool { .. } => Err(error::unsupported_feature("required capabilities")),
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
    let mut pins = Vec::new();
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
            if let Some(state) = &input.pin {
                let resource = pin_resource(input, state, &order.durable_key, projection, targets)?;
                pins.push((key.clone(), input, state, &order.durable_key, resource));
            }
            if let Some((predecessor, pred)) = previous {
                let lag = pred
                    .wait_seconds
                    .checked_add(pred.move_seconds)
                    .and_then(|t| t.checked_add(input.queue_seconds))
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
    // Section 4.1 puts pin horizons after references, in routing order.
    let mut expected = BTreeMap::new();
    for (key, input, state, order, resource) in pins {
        let pin = expected_pin(input, state, order, resource, snapshot.config.horizon_end_s)?;
        expected.insert(key, pin);
    }

    let mut rows = index(&result.operations, |r| &r.op_key, "operation result")?;
    let mut ops = BTreeMap::new();
    for (key, (order, input, target, projection, is_final)) in inputs {
        let row = rows
            .remove(&key)
            .ok_or_else(|| error::invalid_result(format!("no result for {key:?}")))?;
        let pin = expected.remove(&key);
        ops.insert(
            key,
            Operation {
                order_key: &order.durable_key,
                input,
                pin,
                row,
                earliest_start_s: order
                    .earliest_start_s
                    .unwrap_or(SchedTime(0))
                    .max(SchedTime(0)),
                due_s: order.due_s,
                late_finish: is_final && row.scheduled_end_s.is_some_and(|end| end > order.due_s),
                target,
                candidates: projection.members.iter().collect(),
                bookings: vec![],
                setup: 0,
                run: 0,
            },
        );
    }
    if !rows.is_empty() {
        return Err(error::invalid_result("result for unknown operation"));
    }
    Ok((ops, edges))
}

struct Pin<'a> {
    target: &'a LoadTarget,
    start: SchedTime,
    end: SchedTime,
    setup: Vec<TimeInterval>,
    run: Vec<TimeInterval>,
}

fn pin_resource<'a>(
    op: &SchedOperation,
    state: &PinnedState,
    order: &str,
    projection: &'a Projection<'a>,
    targets: &'a BTreeMap<LoadTarget, Projection<'a>>,
) -> Result<(&'a LoadTarget, &'a Member<'a>), SchedError> {
    let invalid = || error::invalid_snapshot(format!("{order}/{}: invalid pin", op.durable_key));
    let reference = |line, id: &ExtKey| {
        if line != op.requirements[0].line_number {
            return Err(error::missing_reference("pin requirement"));
        }
        targets
            .get_key_value(&LoadTarget::Resource(id.clone()))
            .map(|(target, _)| target)
            .ok_or_else(|| error::missing_reference("pin resource"))
    };
    let (id, target) = match state {
        PinnedState::FrozenSchedule { bookings, .. } => {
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
        PinnedState::InProgress { assignments, .. } => {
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

fn expected_pin<'a>(
    op: &SchedOperation,
    state: &PinnedState,
    order: &str,
    (target, assigned): (&'a LoadTarget, &Member<'_>),
    horizon: SchedTime,
) -> Result<Pin<'a>, SchedError> {
    let invalid = || error::invalid_snapshot(format!("{order}/{}: invalid pin", op.durable_key));
    let missing = |seconds: u128| {
        error::invalid_snapshot(format!(
            "{order}/{}: pin exceeds horizon, {seconds} seconds missing",
            op.durable_key
        ))
    };
    let pin = match state {
        PinnedState::FrozenSchedule {
            start_s,
            end_s,
            bookings,
        } => {
            let mut sorted: Vec<_> = bookings.iter().collect();
            sorted.sort_unstable_by_key(|b| (b.start_s, b.end_s));
            if sorted[0].start_s != *start_s || *end_s <= SchedTime(0) {
                return Err(invalid());
            }
            let mut pin = Pin {
                target,
                start: *start_s,
                end: *end_s,
                setup: vec![],
                run: vec![],
            };
            let mut previous = *start_s;
            for b in sorted {
                if b.quantity != 1 || b.start_s < previous || b.start_s >= b.end_s {
                    return Err(invalid());
                }
                previous = b.end_s;
                let segments = match b.phase {
                    BookingPhase::Setup => &mut pin.setup,
                    BookingPhase::Run => &mut pin.run,
                };
                segments.push(TimeInterval {
                    start_s: b.start_s,
                    end_s: b.end_s,
                });
            }
            if previous != *end_s {
                return Err(invalid());
            }
            if *end_s > horizon {
                return Err(missing(end_s.0.abs_diff(horizon.0).into()));
            }
            pin
        }
        PinnedState::InProgress {
            actual_started_at_s,
            setup_complete,
            elapsed_setup_seconds,
            elapsed_run_seconds,
            ..
        } => {
            if *actual_started_at_s > SchedTime(0) {
                return Err(invalid());
            }
            let setup_seconds = if *setup_complete {
                0
            } else {
                op.base_setup_seconds.saturating_sub(*elapsed_setup_seconds)
            };
            let run_seconds = match op.run_duration {
                RunDuration::FixedSeconds(total) => total.saturating_sub(*elapsed_run_seconds),
                RunDuration::RatePerHour(_) => {
                    duration::run_seconds(order, op, assigned.efficiency)?
                }
            };
            // A continuous calendar models a wall-clock remainder, including
            // a run that starts during a shift break.
            let wall = [TimeInterval {
                start_s: SchedTime(0),
                end_s: horizon,
            }];
            let phase = |from, seconds: u64, interruptible: bool, following: u64| {
                let calendar = if interruptible {
                    assigned.calendar
                } else {
                    &wall
                };
                intervals::project_forward(calendar, from, seconds, true).ok_or_else(|| {
                    let available = intervals::open_seconds(
                        calendar,
                        TimeInterval {
                            start_s: from,
                            end_s: horizon,
                        },
                    );
                    let short = seconds.checked_sub(available).unwrap_or_else(|| {
                        unreachable!("open time would have held the remaining phase")
                    });
                    missing(u128::from(short) + u128::from(following))
                })
            };
            let setup = phase(
                SchedTime(0),
                setup_seconds,
                op.setup_interruptible,
                run_seconds,
            )?;
            let after_setup = setup.last().map_or(SchedTime(0), |b| b.end_s);
            let run = phase(after_setup, run_seconds, op.run_interruptible, 0)?;
            let end = run.last().map_or(after_setup, |b| b.end_s);
            Pin {
                target,
                start: *actual_started_at_s,
                end,
                setup,
                run,
            }
        }
    };
    Ok(pin)
}

impl Pin<'_> {
    fn check(&self, op: &Operation<'_>) -> Result<(), SchedError> {
        let row = op.row;
        let changed = || {
            error::pin_violation(format!(
                "row or bookings differ from pin for {:?}",
                row.op_key
            ))
        };
        if row.status != OperationScheduleStatus::Pinned
            || row.scheduled_start_s != Some(self.start)
            || row.scheduled_end_s != Some(self.end)
        {
            return Err(changed());
        }
        let mut setup = Vec::new();
        let mut run = Vec::new();
        for b in &op.bookings {
            if b.req_line_number != op.input.requirements[0].line_number
                || b.quantity != 1
                || &b.target != self.target
                || b.start_s >= b.end_s
            {
                return Err(changed());
            }
            let segments = match b.phase {
                BookingPhase::Setup => &mut setup,
                BookingPhase::Run => &mut run,
            };
            segments.push(TimeInterval {
                start_s: b.start_s,
                end_s: b.end_s,
            });
        }
        let span = TimeInterval {
            start_s: self.start,
            end_s: self.end,
        };
        for (mut actual, expected, seconds) in [
            (setup, &self.setup, row.setup_seconds),
            (run, &self.run, row.run_seconds),
        ] {
            actual.sort_unstable();
            if matches!(op.input.pin, Some(PinnedState::InProgress { .. })) {
                if actual.windows(2).any(|w| w[0].end_s > w[1].start_s) {
                    return Err(changed());
                }
                actual = intervals::union(&actual, &[]);
            }
            if &actual != expected || intervals::overlap_seconds(expected, span)? != seconds {
                return Err(changed());
            }
        }
        Ok(())
    }
}

// A pin can use only one resource. Keep the first overlap per operation.
type Overlaps<'a> = BTreeMap<&'a OpKey, (&'a LoadTarget, SchedTime)>;

fn check_concurrency<'a>(
    ops: &mut Operations<'a>,
    result: &SchedulingResult,
    finite: bool,
) -> Result<Overlaps<'a>, SchedError> {
    // Merge pin windows only for checking unpinned bookings. PinnedOverlap
    // still depends on the individual bookings in the sweep below.
    let mut pin_windows = BTreeMap::<_, Vec<_>>::new();
    if finite {
        for pin in ops.values().filter_map(|op| op.pin.as_ref()) {
            let start_s = pin.start.max(SchedTime(0));
            if start_s < pin.end {
                pin_windows
                    .entry(pin.target)
                    .or_default()
                    .push(TimeInterval {
                        start_s,
                        end_s: pin.end,
                    });
            }
        }
        for windows in pin_windows.values_mut() {
            windows.sort_unstable();
            *windows = intervals::union(windows, &[]);
        }
    }
    let mut holds = BTreeMap::<_, Vec<_>>::new();
    for op in ops.values_mut() {
        let key = &op.row.op_key;
        if let Some(pin) = &op.pin {
            // Use the fixed snapshot bookings. Check 6 compares the result
            // with these bookings after precedence, material and duration.
            for b in pin.setup.iter().chain(&pin.run) {
                if b.end_s > SchedTime(0) {
                    holds.entry(pin.target).or_default().push((
                        b.start_s.max(SchedTime(0)),
                        b.end_s,
                        key,
                        true,
                    ));
                }
            }
        } else if finite && op.row.status == OperationScheduleStatus::Scheduled {
            op.bookings
                .sort_unstable_by_key(|b| (b.start_s, b.end_s, &b.target));
            let Some(&first) = op.bookings.first() else {
                continue;
            };
            // Resolve the member before charging occupancy to a resource.
            // With zero work there is no booking and no member to resolve.
            if matches!(op.target, LoadTarget::Pool { .. }) {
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
            let mut start = op.row.scheduled_start_s.unwrap_or(first.start_s);
            let mut end = op.row.scheduled_end_s.unwrap_or(first.end_s);
            let mut previous = SchedTime(0);
            let windows = pin_windows.get(op.target);
            for b in &op.bookings {
                let from = b.start_s.max(SchedTime(0));
                if from >= b.end_s {
                    continue;
                }
                if from < previous {
                    return Err(error::concurrency_violation(format!(
                        "overlapping bookings for {key:?}"
                    )));
                }
                let segment = TimeInterval {
                    start_s: from,
                    end_s: b.end_s,
                };
                if windows.is_some_and(|w| intervals::open_seconds(w, segment) > 0) {
                    return Err(error::concurrency_violation(format!(
                        "booking for {key:?} overlaps a pin window on {:?}",
                        op.target
                    )));
                }
                previous = b.end_s;
                start = start.min(b.start_s);
                end = end.max(b.end_s);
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
        // Only the latest end is needed. Any other active pin already
        // overlapped that pin or its predecessor when the later one began.
        let mut active = None;
        for (start, end, key, pinned) in spans {
            if let Some((until, other, other_pinned)) = active
                && start < until
            {
                if !(pinned && other_pinned) {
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
            active = Some((end, key, pinned));
        }
    }
    if finite && !overlaps.is_empty() {
        // Check 1a requires a report for both operations on this resource.
        // The exception multiset checks the timestamp, order and count.
        let reported: BTreeSet<_> = result
            .exceptions
            .iter()
            .filter(|e| e.exception_type == ExceptionType::PinnedOverlap)
            .filter_map(|e| Some((e.op_key.as_ref()?, e.target.as_ref()?)))
            .collect();
        if overlaps
            .iter()
            .any(|(&key, &(target, _))| !reported.contains(&(key, target)))
        {
            return Err(error::concurrency_violation("unreported pinned overlap"));
        }
    }
    Ok(overlaps)
}

impl Operation<'_> {
    fn check_lateness(&self, end: SchedTime, finite: bool) -> Result<(), SchedError> {
        let row = self.row;
        let valid = match row.blocking_reason {
            None => row.tardiness_seconds == 0,
            Some(reason) if row.tardiness_seconds > 0 => {
                if self.pin.is_some() {
                    reason == ExceptionType::PinnedLate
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
        if !valid || (end > self.due_s && row.tardiness_seconds < end.0.abs_diff(self.due_s.0)) {
            return Err(error::invalid_result(format!(
                "tardiness or blocking reason for {:?}",
                row.op_key
            )));
        }
        Ok(())
    }

    fn blocked_by(&self, reason: ExceptionType) -> bool {
        self.row.status == OperationScheduleStatus::Unscheduled
            && self.row.blocking_reason == Some(reason)
    }

    fn check_placement(&mut self, horizon: SchedTime, finite: bool) -> Result<(), SchedError> {
        let row = self.row;
        let invalid = || error::invalid_result(format!("status or envelope of {:?}", row.op_key));
        let (start, end) = match (row.status, row.scheduled_start_s, row.scheduled_end_s) {
            (OperationScheduleStatus::Scheduled, Some(s), Some(e)) if s <= e => {
                self.check_lateness(e, finite)?;
                (s, e)
            }
            (OperationScheduleStatus::Unscheduled, None, None)
                if self.bookings.is_empty()
                    && row.tardiness_seconds == 0
                    && matches!(
                        row.blocking_reason,
                        Some(
                            ExceptionType::PredecessorUnscheduled
                                | ExceptionType::MaterialUnavailable
                                | ExceptionType::NoQualifiedResource
                                | ExceptionType::UnschedulableWindow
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
                b.start_s,
                b.end_s,
                b.req_line_number,
                b.quantity,
                &b.target,
            )
        });
        let mut setup = Vec::new();
        let mut run = Vec::new();
        for b in &self.bookings {
            if b.start_s >= b.end_s {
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
                start_s: b.start_s,
                end_s: b.end_s,
            };
            match b.phase {
                BookingPhase::Setup => setup.push(segment),
                BookingPhase::Run => run.push(segment),
            }
        }

        // Each phase is sorted by start. Union would hide a double booking.
        for phase in [&setup, &run] {
            if phase.windows(2).any(|pair| pair[0].end_s > pair[1].start_s) {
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
                intervals::open_seconds(member.calendar, *segment)
                    == segment.end_s.0.abs_diff(segment.start_s.0)
            })
        });
        if self.candidates.is_empty() && !self.bookings.is_empty() {
            return Err(error::calendar_violation(format!(
                "outside calendar for {:?}",
                row.op_key
            )));
        }
        self.setup = self.check_phase(&setup, self.input.setup_interruptible)?;
        self.run = self.check_phase(&run, self.input.run_interruptible)?;
        if let (Some(last), Some(first)) = (setup.last(), run.first())
            && last.end_s > first.start_s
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
                    last.end_s,
                    self.run,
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
            (Some(first), Some(last)) if first.start_s == start && last.end_s == end => {}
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
            start_s: first.start_s,
            end_s: last.end_s,
        };
        let booked = intervals::overlap_seconds(segments, span)?;
        // Once the union is contained, equal lengths prove full open-time coverage.
        self.candidates
            .retain(|member| booked == intervals::open_seconds(member.calendar, span));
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
                (self.input.material_status, row.scheduled_start_s),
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
        let empty_pool = matches!(self.target, LoadTarget::Pool { .. })
            && self
                .candidates
                .iter()
                .all(|member| member.calendar.is_empty());
        if !self.blocked_by(ExceptionType::PredecessorUnscheduled)
            && !self.blocked_by(ExceptionType::MaterialUnavailable)
            && empty_pool != self.blocked_by(ExceptionType::NoQualifiedResource)
        {
            return Err(error::invalid_result(format!(
                "pool availability for {:?}",
                row.op_key
            )));
        }
        if !self.run_matches()?
            || row.setup_seconds != self.input.base_setup_seconds
            || (row.status == OperationScheduleStatus::Scheduled
                && (self.setup != row.setup_seconds || self.run != row.run_seconds))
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
            duration::run_seconds(self.order_key, self.input, efficiency)
                .map(|seconds| seconds == self.row.run_seconds)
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
        && let Some(start) = op.row.scheduled_start_s
        && start < op.earliest_start_s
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
            .pin
            .as_ref()
            .map(|p| p.end)
            .or(pred.row.scheduled_end_s);
        let Some(end) = end else {
            blocked.insert(&succ.row.op_key);
            continue;
        };
        let start = succ
            .pin
            .as_ref()
            .map(|p| p.start)
            .or(succ.row.scheduled_start_s);
        if let Some(start) = start
            && duration::apply_lag(end, &edge.lag, days, horizon).is_none_or(|bound| start < bound)
        {
            if succ.pin.is_some() {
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
        if op.pin.is_some() {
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
        if b.end_s <= SchedTime(0) {
            continue;
        }
        bookings.entry(&b.target).or_default().push(TimeInterval {
            start_s: b.start_s.max(SchedTime(0)),
            end_s: b.end_s,
        });
    }
    for bucket in buckets.values() {
        let window = TimeInterval {
            start_s: bucket.start_s,
            end_s: bucket.end_s,
        };
        for (target, segments) in &bookings {
            let load = intervals::overlap_seconds(segments, window)?;
            if load == 0 {
                continue;
            }
            let capacity = targets[*target].capacity(window)?;
            let mismatch =
                || error::load_bucket_mismatch(format!("{target:?} in {:?}", bucket.bucket_id));
            let row = rows
                .remove(&(*target, &bucket.bucket_id))
                .ok_or_else(mismatch)?;
            if row.bucket_start_s != window.start_s
                || row.bucket_end_s != window.end_s
                || row.load_seconds != load
                || row.capacity_seconds != capacity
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
    use ExceptionType::{CapacityOverload, LateFinish, NoQualifiedResource, OverdueStart};

    let mut expected = Vec::new();
    for (key, op) in ops {
        let mut report = |kind, target, time| {
            expected.push((kind, Some(&key.order_ref), Some(key), target, time));
        };
        if op.late_finish {
            report(LateFinish, None, op.row.scheduled_end_s);
        }
        if let Some(pin) = &op.pin {
            if let Some(&(target, time)) = overlaps.get(key) {
                report(ExceptionType::PinnedOverlap, Some(target), Some(time));
            }
            if precedence.contains(key) {
                report(
                    ExceptionType::PinnedPrecedenceViolation,
                    None,
                    Some(pin.start),
                );
            }
            if material_on
                && (op.input.material_status == MaterialStatus::UnknownBlocked
                    || matches!(op.input.material_status, MaterialStatus::ReadyAt(t) if t > pin.start))
            {
                report(
                    ExceptionType::PinnedMaterialViolation,
                    None,
                    Some(pin.start),
                );
            }
        } else if let Some(start) = op.input.prior_planned_start_s
            && start < SchedTime(0)
        {
            report(OverdueStart, None, Some(start));
        }
        if let Some(reason) = op.row.blocking_reason {
            let target = (reason == NoQualifiedResource).then_some(op.target);
            // Placement checked that unscheduled rows have no finish time.
            report(reason, target, op.row.scheduled_end_s);
        }
    }
    for row in &result.load_buckets {
        if row.load_seconds > row.capacity_seconds {
            expected.push((
                CapacityOverload,
                None,
                None,
                Some(&row.target),
                Some(row.bucket_start_s),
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
                e.timestamp_s,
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
        BookingPhase, CapacityMode, Direction, DispatchPolicy, EdgeLag, ExceptionType, ExtKey,
        LoadTarget, MaterialConstraintMode, MaterialStatus, OpKey, OperationScheduleStatus,
        PinnedAssignment, PinnedBooking, PinnedState, PrecedenceEdge, ResourceBooking,
        ResourceLoadBucket, ResourceSelector, RunDuration, SchedError, SchedException, SchedTime,
        ScheduledOperation, SchedulingResult, SchedulingSnapshot, SetupFrom, SetupMatrixEntry,
        fixture::{SnapshotBuilder, frozen as freeze, in_progress, op_key, operation},
    };
    use rust_decimal::Decimal;

    fn scheduled(key: &OpKey, start: i64, end: i64, setup: u64, run: u64) -> ScheduledOperation {
        ScheduledOperation {
            op_key: key.clone(),
            scheduled_start_s: Some(SchedTime(start)),
            scheduled_end_s: Some(SchedTime(end)),
            setup_seconds: setup,
            run_seconds: run,
            tardiness_seconds: 0,
            status: OperationScheduleStatus::Scheduled,
            blocking_reason: None,
        }
    }

    fn held(key: &OpKey, reason: ExceptionType) -> ScheduledOperation {
        ScheduledOperation {
            op_key: key.clone(),
            scheduled_start_s: None,
            scheduled_end_s: None,
            setup_seconds: 0,
            run_seconds: 1,
            tardiness_seconds: 0,
            status: OperationScheduleStatus::Unscheduled,
            blocking_reason: Some(reason),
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
            start_s: SchedTime(start),
            end_s: SchedTime(end),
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
            bucket_start_s: SchedTime(1),
            bucket_end_s: SchedTime(end),
            load_seconds: load,
            capacity_seconds: capacity,
        }
    }

    fn overload(target: &LoadTarget) -> SchedException {
        SchedException {
            exception_type: ExceptionType::CapacityOverload,
            order_ref: None,
            op_key: None,
            target: Some(target.clone()),
            timestamp_s: Some(SchedTime(1)),
            reason: String::new(),
        }
    }

    fn blocked(key: &OpKey, exception_type: ExceptionType) -> SchedException {
        SchedException {
            exception_type,
            order_ref: Some(key.order_ref.clone()),
            op_key: Some(key.clone()),
            target: None,
            timestamp_s: None,
            reason: String::new(),
        }
    }

    fn timed(key: &OpKey, exception_type: ExceptionType, seconds: i64) -> SchedException {
        SchedException {
            timestamp_s: Some(SchedTime(seconds)),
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
        let pool = builder.pool("shop", &[saw.clone(), spare, backup]);
        let specific = ResourceSelector::Specific(saw.clone());
        let machine = LoadTarget::Resource(saw);
        let shop = LoadTarget::Pool {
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
        cut.base_setup_seconds = 2;
        cut.wait_seconds = 1;
        cut.move_seconds = 1;
        let mut mark = operation("mark", 20, specific.clone(), RunDuration::FixedSeconds(0));
        mark.queue_seconds = 1;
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

        let mut mill = operation("mill", 1, pool, RunDuration::RatePerHour(550.into()));
        mill.material_status = MaterialStatus::ReadyAt(SchedTime(1));
        mill.run_interruptible = false;
        let mill = op_key(&builder.order("pooled", 20, [mill]), "mill");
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
            extra.start_s = if index == 0 {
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
    fn pool_rejects_a_run_across_members() {
        let (mut snapshot, result) = pool_run(&[(0, 4)], &[(4, 8)]);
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
    fn pool_run(a: &[(i64, i64)], b: &[(i64, i64)]) -> (SchedulingSnapshot, SchedulingResult) {
        let mut builder = SnapshotBuilder::default();
        let first = builder.calendar("first", a);
        let second = builder.calendar("second", b);
        let a = builder.resource("a", &first);
        let b = builder.resource("b", &second);
        let pool = builder.pool("shop", &[a, b]);
        let op = operation("cut", 1, pool, RunDuration::RatePerHour(600.into()));
        let key = op_key(&builder.order("parts", 20, [op]), "cut");
        let target = LoadTarget::Pool {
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
    fn pool_requires_setup_and_run_on_one_member() {
        let (mut snapshot, mut result) = pool_run(&[(0, 2)], &[(2, 8)]);
        snapshot.orders[0].operations[0].base_setup_seconds = 2;
        let run = &mut result.bookings[0];
        run.start_s = SchedTime(2);
        run.end_s = SchedTime(8);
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
    fn pool_uses_the_covering_members_efficiency() -> Result<(), SchedError> {
        let (mut snapshot, result) = pool_run(&[(0, 4)], &[(0, 10)]);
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
    fn pool_accepts_a_match_after_another_members_duration_overflows() -> Result<(), SchedError> {
        let (mut snapshot, result) = pool_run(&[(0, 6)], &[(0, 6)]);
        // 600 times MAX overflows, but the second member needs exactly six seconds.
        snapshot.resources[0].efficiency_factor = Decimal::MAX;
        verify_schedule(&snapshot, &result)?;
        snapshot.resource_groups[0].member_resource_ids.pop();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_duration()));
        Ok(())
    }

    #[test]
    fn pool_accepts_the_faster_member_in_both_directions() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = pool_run(&[(0, 10)], &[(0, 10)]);
        snapshot.resources[1].efficiency_factor = Decimal::TWO;
        for (direction, start, end) in [(Direction::Forward, 0, 3), (Direction::Backward, 7, 10)] {
            snapshot.config.direction = direction;
            let run = &mut result.bookings[0];
            run.start_s = SchedTime(start);
            run.end_s = SchedTime(end);
            result.operations[0] = scheduled(&run.op_key, start, end, 0, 3);
            verify_schedule(&snapshot, &result)?;
        }
        Ok(())
    }

    #[test]
    fn pool_checks_idle_time_and_duration_on_the_same_member() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = pool_run(&[(0, 8)], &[(0, 3), (5, 8)]);
        let run = &mut result.bookings[0];
        run.end_s = SchedTime(3);
        let tail = booking(&run.op_key, &run.target, BookingPhase::Run, 5, 8);
        result.bookings.push(tail);
        result.operations[0].scheduled_end_s = Some(SchedTime(8));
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
    fn pool_run_starts_at_the_members_first_open_second_after_setup() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = pool_run(&[(0, 10)], &[(0, 2), (4, 10)]);
        snapshot.orders[0].operations[0].base_setup_seconds = 2;
        let run = &mut result.bookings[0];
        run.start_s = SchedTime(4);
        run.end_s = SchedTime(10);
        result.operations[0] = scheduled(&run.op_key, 0, 10, 2, 6);
        let setup = booking(&run.op_key, &run.target, BookingPhase::Setup, 0, 2);
        result.bookings.push(setup);
        verify_schedule(&snapshot, &result)?;
        snapshot.calendars[1].intervals[1].start_s = SchedTime(3);
        let check = verify_schedule(&snapshot, &result);
        assert!(
            matches!(&check, Err(e) if e.is_idle_time_violation()),
            "{check:?}"
        );
        Ok(())
    }

    #[test]
    fn pool_without_a_long_enough_window_is_unscheduled() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = pool_run(&[(0, 4)], &[(4, 8)]);
        let key = &result.bookings[0].op_key;
        let reason = ExceptionType::UnschedulableWindow;
        result.operations[0] = held(key, reason);
        result.operations[0].run_seconds = 6;
        result.exceptions.push(blocked(key, reason));
        result.bookings.clear();
        for interruptible in [false, true] {
            snapshot.orders[0].operations[0].run_interruptible = interruptible;
            verify_schedule(&snapshot, &result)?;
        }
        result.operations[0].blocking_reason = Some(ExceptionType::NoQualifiedResource);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
        Ok(())
    }

    #[test]
    fn empty_pool_uses_first_durable_key_then_nominal_efficiency() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = pool_run(&[], &[]);
        snapshot.resources[0].durable_key = "z".into();
        snapshot.resources[1].efficiency_factor = Decimal::TWO;
        let run = &result.bookings[0];
        let reason = ExceptionType::NoQualifiedResource;
        result.operations[0] = held(&run.op_key, reason);
        result.operations[0].run_seconds = 3;
        let mut exception = blocked(&run.op_key, reason);
        exception.target = Some(run.target.clone());
        result.exceptions.push(exception);
        result.bookings.clear();
        verify_schedule(&snapshot, &result)?;
        snapshot.resource_groups[0].member_resource_ids.clear();
        result.operations[0].run_seconds = 6;
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn pool_accepts_touching_pieces_in_any_order() -> Result<(), SchedError> {
        let (snapshot, mut result) = baseline();
        let mut tail = result.bookings[3].clone();
        tail.start_s = SchedTime(5);
        result.bookings[3].end_s = SchedTime(5);
        result.bookings.push(tail);
        result.bookings.reverse();
        result.operations.reverse();
        result.load_buckets.reverse();
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn zero_work_at_closed_horizon() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = baseline();
        snapshot.orders[0].operations[0].queue_seconds = 9;
        result.operations[1].scheduled_start_s = Some(SchedTime(20));
        result.operations[1].scheduled_end_s = Some(SchedTime(20));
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
            let (mut snapshot, mut result) = pool_run(&[(0, 6)], &[]);
            if empty {
                snapshot.resource_groups[0].member_resource_ids.clear();
            }
            snapshot.config.material_mode = MaterialConstraintMode::On;
            snapshot.orders[0].operations[0].material_status = MaterialStatus::UnknownBlocked;
            let key = &result.bookings[0].op_key;
            let reason = ExceptionType::MaterialUnavailable;
            result.operations[0] = held(key, reason);
            result.operations[0].run_seconds = 6;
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
        result.operations[0].scheduled_end_s = Some(SchedTime(10));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn wrong_pool_target() {
        let (snapshot, mut result) = baseline();
        result.bookings[3].target = result.bookings[0].target.clone();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_capability_violation()));
    }

    #[test]
    fn duplicate_pool_member_contributes_capacity_once() -> Result<(), SchedError> {
        let (mut snapshot, result) = baseline();
        snapshot.resource_groups[0]
            .member_resource_ids
            .push(snapshot.resources[0].id.clone());
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn missing_pool_member() {
        let (mut snapshot, result) = baseline();
        snapshot.resources.pop();
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_reference()));
    }

    #[test]
    fn outside_calendar() {
        let (mut snapshot, result) = baseline();
        snapshot.calendars[0].intervals[1].start_s = SchedTime(7);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_calendar_violation()));
    }

    #[test]
    fn outside_pool_union() {
        let (mut snapshot, result) = baseline();
        snapshot.calendars[1].intervals[0].start_s = SchedTime(5);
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
        op.base_setup_seconds = 2;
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
        snapshot.calendars[0].intervals[1].start_s = SchedTime(5);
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
        r.operations[0].scheduled_start_s = Some(SchedTime(0));
        r.operations[0].scheduled_end_s = Some(SchedTime(3));
        r.bookings[0].start_s = SchedTime(0);
        r.bookings[0].end_s = SchedTime(3);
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
        s.orders[0].earliest_start_s = earliest.map(SchedTime);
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
        r.operations[0].scheduled_start_s = Some(SchedTime(9));
        r.operations[0].scheduled_end_s = Some(SchedTime(9));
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
            r.operations[0].scheduled_start_s = Some(SchedTime(-1));
            r.operations[0].scheduled_end_s = Some(SchedTime(2));
            r.bookings[0].start_s = SchedTime(-1);
            r.bookings[0].end_s = SchedTime(2);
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
        snapshot.orders[0].operations[0].queue_seconds = 2;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_precedence_violation()));
    }

    #[test]
    fn broken_working_days_lag() {
        let (mut snapshot, result) = baseline();
        snapshot.site_day_tables[0].working_days[1].cutoff_s = SchedTime(13);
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
        snapshot.orders[0].operations[1].move_seconds = u64::MAX;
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
    fn wrong_setup_seconds() {
        let (snapshot, mut result) = baseline();
        result.operations[0].setup_seconds = 3;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_setup_violation()));
    }

    #[test]
    fn wrong_run_seconds() {
        let (snapshot, mut result) = baseline();
        result.operations[0].run_seconds = 4;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_setup_violation()));
    }

    #[test]
    fn wrong_unscheduled_duration() {
        let (snapshot, mut result) = baseline();
        result.operations[4].run_seconds = 0;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_setup_violation()));
    }

    #[test]
    fn wrong_phase_totals() {
        let (snapshot, mut result) = baseline();
        result.bookings[0].end_s = SchedTime(1);
        result.bookings[1].start_s = SchedTime(1);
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
        result.load_buckets[1].load_seconds = 8;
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
        extra.bucket_start_s = SchedTime(10);
        result.load_buckets.push(extra);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_load_bucket_mismatch()));
    }

    #[test]
    fn empty_pool_requires_one_exception_with_its_target() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = pool_run(&[], &[]);
        snapshot.resource_groups[0].member_resource_ids.clear();
        let run = &result.bookings[0];
        let reason = ExceptionType::NoQualifiedResource;
        result.operations[0] = held(&run.op_key, reason);
        result.operations[0].run_seconds = 6;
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
        snapshot.orders[0].due_s = SchedTime(8);
        for (index, end) in [(0, 9), (1, 12)] {
            let row = &mut result.operations[index];
            row.tardiness_seconds = 4;
            row.blocking_reason = Some(ExceptionType::InsufficientLeadTime);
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
    fn late_finish_rejects_pool_target() {
        let (mut snapshot, mut result) = pool_run(&[(0, 6)], &[]);
        snapshot.orders[0].due_s = SchedTime(5);
        let row = &mut result.operations[0];
        row.tardiness_seconds = 1;
        row.blocking_reason = Some(ExceptionType::InsufficientLeadTime);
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
        snapshot.orders[2].due_s = SchedTime(1);
        let trim = &mut result.operations[3];
        trim.tardiness_seconds = 3;
        trim.blocking_reason = Some(ExceptionType::InsufficientLeadTime);
        result
            .exceptions
            .push(timed(&trim.op_key, ExceptionType::LateFinish, 4));
        result
            .exceptions
            .push(blocked(&trim.op_key, ExceptionType::InsufficientLeadTime));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    #[test]
    fn overdue_start_requires_prior_start_timestamp() {
        let (mut snapshot, mut result) = baseline();
        snapshot.orders[0].operations[0].prior_planned_start_s = Some(SchedTime(-1));
        result.exceptions.push(timed(
            &result.operations[1].op_key,
            ExceptionType::OverdueStart,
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
            ExceptionType::PinnedOverlap,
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
    fn late_cut_without_tardiness() {
        let (snapshot, mut result) = late_parts();
        result.operations[0].tardiness_seconds = 0;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));

        let cut = &mut result.operations[0];
        cut.blocking_reason = None;
        result
            .exceptions
            .retain(|e| e.op_key.as_ref() != Some(&cut.op_key));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn late_mark_without_tardiness() {
        let (snapshot, mut result) = late_parts();
        let mark = &mut result.operations[1];
        mark.tardiness_seconds = 0;
        mark.blocking_reason = None;
        result.exceptions.retain(|e| {
            e.op_key.as_ref() != Some(&mark.op_key)
                || e.exception_type != ExceptionType::InsufficientLeadTime
        });
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn mark_understates_tardiness_by_one_second() {
        let (snapshot, mut result) = late_parts();
        result.operations[1].tardiness_seconds = 3;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn cut_is_tardy_before_the_order_is_due() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = late_parts();
        // Mark is due at 11. Its three-second routing lag makes cut due at 8.
        snapshot.orders[0].due_s = SchedTime(11);
        result.operations[0].tardiness_seconds = 1;
        result.operations[1].tardiness_seconds = 1;
        verify_schedule(&snapshot, &result)
    }

    #[test]
    fn tardiness_can_exceed_signed_seconds() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = late_parts();
        snapshot.orders[0].due_s = SchedTime(i64::MIN);
        result.operations[0].tardiness_seconds = (1_u64 << 63) + 9;
        result.operations[1].tardiness_seconds = (1_u64 << 63) + 12;
        verify_schedule(&snapshot, &result)?;
        result.operations[1].tardiness_seconds -= 1;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
        Ok(())
    }

    #[test]
    fn late_finish_at_due_time_is_surplus() {
        let (mut snapshot, mut result) = baseline();
        snapshot.orders[0].due_s = SchedTime(12);
        result.exceptions.push(timed(
            &result.operations[1].op_key,
            ExceptionType::LateFinish,
            12,
        ));
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
    }

    #[test]
    fn overdue_start_required_even_when_unscheduled() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = baseline();
        snapshot.orders[0].operations[0].prior_planned_start_s = Some(SchedTime(-1));
        snapshot.orders[0].operations[1].prior_planned_start_s = Some(SchedTime(0));
        snapshot.orders[3].operations[0].prior_planned_start_s = Some(SchedTime(-2));
        for (index, prior) in [(1, -1), (4, -2)] {
            result.exceptions.push(timed(
                &result.operations[index].op_key,
                ExceptionType::OverdueStart,
                prior,
            ));
        }
        verify_schedule(&snapshot, &result)?;
        for index in [1, 4] {
            let mut missing = result.clone();
            let key = &result.operations[index].op_key;
            missing.exceptions.retain(|e| {
                e.exception_type != ExceptionType::OverdueStart || e.op_key.as_ref() != Some(key)
            });
            assert!(verify_schedule(&snapshot, &missing).is_err_and(|e| e.is_missing_exception()));
        }
        Ok(())
    }

    #[test]
    fn scheduled_operation_rejects_material_unavailable() {
        let (snapshot, mut result) = baseline();
        result.operations[0].blocking_reason = Some(ExceptionType::MaterialUnavailable);
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
    }

    #[test]
    fn zeroed_tardiness_with_a_root_cause() -> Result<(), SchedError> {
        let (mut snapshot, mut result) = baseline();
        // Trim finishes at 4, three seconds after its order is due.
        snapshot.orders[2].due_s = SchedTime(1);
        let row = &mut result.operations[3];
        row.tardiness_seconds = 3;
        row.blocking_reason = Some(ExceptionType::InsufficientLeadTime);
        result
            .exceptions
            .push(timed(&row.op_key, ExceptionType::LateFinish, 4));
        result
            .exceptions
            .push(timed(&row.op_key, ExceptionType::InsufficientLeadTime, 4));
        verify_schedule(&snapshot, &result)?;
        result.operations[3].tardiness_seconds = 0;
        assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_invalid_result()));
        Ok(())
    }

    #[test]
    fn positive_tardiness_requires_a_root_cause() {
        let (snapshot, mut result) = baseline();
        result.operations[0].tardiness_seconds = 1;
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
            row.tardiness_seconds = 1;
            row.blocking_reason = Some(cause);
            let exception = timed(&row.op_key, cause, 9);
            result.exceptions.push(exception.clone());
            verify_schedule(&snapshot, &result)?;
            result.exceptions.pop();
            assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
            result.exceptions.extend([exception.clone(), exception]);
            assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
            result.exceptions.pop();
            result.operations[0].blocking_reason = Some(match cause {
                ExceptionType::MaterialDelayed => ExceptionType::PredecessorDelayed,
                _ => ExceptionType::MaterialDelayed,
            });
            assert!(verify_schedule(&snapshot, &result).is_err_and(|e| e.is_missing_exception()));
        }
        Ok(())
    }

    #[test]
    fn root_cause_without_scheduled_tardiness_is_surplus() {
        for (index, finish) in [(0, Some(SchedTime(9))), (4, None)] {
            let (snapshot, mut result) = baseline();
            let row = &result.operations[index];
            let mut exception = blocked(&row.op_key, ExceptionType::PredecessorDelayed);
            exception.timestamp_s = finish;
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
        let (mut s, mut r) = pool_run(&[(1, 6)], &[]);
        let id = s.resources[0].id.clone();
        let target = LoadTarget::Resource(id.clone());
        let op = &mut s.orders[0].operations[0];
        op.prior_planned_start_s = Some(SchedTime(-5));
        op.pin = Some(PinnedState::FrozenSchedule {
            start_s: SchedTime(-4),
            end_s: SchedTime(3),
            bookings: vec![
                PinnedBooking {
                    req_line_number: 1,
                    resource_id: id.clone(),
                    phase: Run,
                    quantity: 1,
                    start_s: SchedTime(-1),
                    end_s: SchedTime(3),
                },
                PinnedBooking {
                    req_line_number: 1,
                    resource_id: id,
                    phase: Setup,
                    quantity: 1,
                    start_s: SchedTime(-4),
                    end_s: SchedTime(-1),
                },
            ],
        });
        let key = &r.operations[0].op_key;
        r.bookings = vec![
            booking(key, &target, Setup, -4, -1),
            booking(key, &target, Run, -1, 3),
        ];
        r.operations[0] = scheduled(key, -4, 3, 3, 4);
        r.operations[0].status = OperationScheduleStatus::Pinned;
        (s, r)
    }

    #[test]
    fn frozen_seconds_include_history_but_load_starts_at_zero() -> Result<(), SchedError> {
        let (mut s, mut r) = frozen();
        let id = ExtKey("shift".into());
        s.load_buckets.push(crate::LoadBucketDef {
            bucket_id: id.clone(),
            start_s: SchedTime(-5),
            end_s: SchedTime(5),
        });
        // Run contributes [0,3), calendar contributes [1,5).
        let mut row = bucket(&r.bookings[0].target, &id, 5, 3, 4);
        row.bucket_start_s = SchedTime(-5);
        r.load_buckets.push(row);
        for mode in [CapacityMode::Infinite, CapacityMode::Finite] {
            s.config.capacity_mode = mode;
            verify_schedule(&s, &r)?;
            let mut bad = r.clone();
            bad.load_buckets[0].load_seconds = 7;
            assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_load_bucket_mismatch()));
        }
        Ok(())
    }

    #[test]
    fn frozen_row_and_exact_bookings_are_immutable() {
        let (s, r) = frozen();
        for change in [
            |r: &mut SchedulingResult| r.operations[0].scheduled_start_s = Some(SchedTime(-3)),
            |r: &mut SchedulingResult| r.operations[0].scheduled_end_s = Some(SchedTime(2)),
            |r: &mut SchedulingResult| r.operations[0].setup_seconds = 0,
            |r: &mut SchedulingResult| r.operations[0].run_seconds = 3,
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
                tail.start_s = SchedTime(1);
                r.bookings[1].end_s = SchedTime(1);
                r.bookings.push(tail);
            },
        ] {
            let mut bad = r.clone();
            change(&mut bad);
            assert!(
                verify_schedule(&s, &bad).is_err_and(|e| e.is_pin_violation()),
                "{bad:?}"
            );
        }
        let (s, mut r) = baseline();
        r.operations[0].status = OperationScheduleStatus::Pinned;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_result()));
    }

    fn progress() -> (SchedulingSnapshot, SchedulingResult) {
        let (mut s, mut r) = pool_run(&[(0, 10)], &[(0, 2), (5, 10)]);
        s.config.horizon_end_s = SchedTime(10);
        let id = s.resources[1].id.clone();
        let op = &mut s.orders[0].operations[0];
        op.run_duration = RunDuration::FixedSeconds(6);
        op.run_interruptible = true;
        op.base_setup_seconds = 3;
        op.pin = Some(PinnedState::InProgress {
            actual_started_at_s: SchedTime(-8),
            setup_complete: true,
            elapsed_setup_seconds: 1,
            elapsed_run_seconds: 2,
            assignments: vec![PinnedAssignment {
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
        r.operations[0].status = OperationScheduleStatus::Pinned;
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
        tail.start_s = SchedTime(6);
        r.bookings[1].end_s = SchedTime(6);
        r.bookings.push(tail);
        verify_schedule(&s, &r)?;
        r.bookings[1].end_s = SchedTime(7);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_pin_violation()));
        Ok(())
    }

    #[test]
    fn progress_preserves_assignment_times_and_remaining_work() {
        let (s, r) = progress();
        let mut bad = r.clone();
        bad.bookings[0].target = LoadTarget::Resource(s.resources[0].id.clone());
        assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_pin_violation()));
        let mut bad = r.clone();
        bad.bookings[1].start_s = SchedTime(4);
        assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_pin_violation()));
        let mut bad = r.clone();
        bad.operations[0].setup_seconds = 2;
        assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_pin_violation()));
        let mut bad = r;
        bad.operations[0].run_seconds = 6;
        assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_pin_violation()));
    }

    #[test]
    fn wall_clock_run_crosses_shift_end() -> Result<(), SchedError> {
        let (mut s, mut r) = progress();
        s.orders[0].operations[0].run_interruptible = false;
        r.bookings.truncate(1);
        r.bookings[0].end_s = SchedTime(4);
        r.operations[0].scheduled_end_s = Some(SchedTime(4));
        verify_schedule(&s, &r)
    }

    #[test]
    fn mixed_progress_runs_after_remaining_setup() -> Result<(), SchedError> {
        use BookingPhase::{Run, Setup};
        let (mut s, mut r) = progress();
        let op = &mut s.orders[0].operations[0];
        let Some(PinnedState::InProgress {
            setup_complete,
            elapsed_run_seconds,
            ..
        }) = &mut op.pin
        else {
            unreachable!("progress fixture must have an in-progress pin")
        };
        *setup_complete = false;
        *elapsed_run_seconds = 0;
        op.run_duration = RunDuration::FixedSeconds(4);
        op.setup_interruptible = false;
        // 3 - 1 = 2 wall seconds of setup, then the next shift at 5.
        r.operations[0].setup_seconds = 2;
        r.operations[0].scheduled_end_s = Some(SchedTime(9));
        r.bookings[0].phase = Setup;
        r.bookings[1].end_s = SchedTime(9);
        verify_schedule(&s, &r)?;
        // Three open setup seconds end at 6, then four wall seconds.
        let op = &mut s.orders[0].operations[0];
        op.base_setup_seconds = 4;
        op.setup_interruptible = true;
        op.run_interruptible = false;
        r.operations[0].setup_seconds = 3;
        r.operations[0].scheduled_end_s = Some(SchedTime(10));
        r.bookings[1].phase = Setup;
        r.bookings[1].end_s = SchedTime(6);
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
        r.operations[0].run_seconds = 0;
        r.operations[0].scheduled_end_s = Some(SchedTime(0));
        r.bookings.clear();
        verify_schedule(&s, &r)
    }

    #[test]
    fn progress_rate_uses_assigned_member_and_remaining_quantity() -> Result<(), SchedError> {
        let (mut s, mut r) = progress();
        // ceil(3600 / (600 * 2)) = 3, with no deduction for elapsed run.
        s.orders[0].operations[0].run_duration = RunDuration::RatePerHour(600.into());
        s.resources[1].efficiency_factor = Decimal::TWO;
        r.operations[0].run_seconds = 3;
        r.operations[0].scheduled_end_s = Some(SchedTime(6));
        r.bookings[1].end_s = SchedTime(6);
        verify_schedule(&s, &r)
    }

    #[test]
    fn snapshot_bucket_and_rate_precede_missing_rows() {
        let (mut s, mut r) = baseline();
        r.operations.clear();
        let end = s.load_buckets[0].end_s;
        s.load_buckets[0].end_s = s.load_buckets[0].start_s;
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_invalid_snapshot(), "{err}");
        s.load_buckets[0].end_s = end;
        s.orders[0].operations[1].run_duration = RunDuration::RatePerHour(Decimal::ZERO);
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_invalid_duration(), "{err}");
    }

    #[test]
    fn invalid_pin_precedes_result_errors_in_either_id_order() {
        let (mut s, mut r) = finite_jobs();
        s.config.horizon_end_s = SchedTime(2);
        s.calendars[0].intervals[0].end_s = SchedTime(2);
        s.orders[1].operations[0].pin =
            Some(freeze(&s.resources[0].id, &[(BookingPhase::Run, 0, 3)]));
        r.operations.clear();
        r.bookings.clear();
        for id in ["z", "a"] {
            s.orders[1].order_ref = crate::OrderRef::WhatIf(ExtKey(id.into()));
            let err = verify_schedule(&s, &r).unwrap_err();
            assert!(err.is_invalid_snapshot(), "{err}");
        }
        let row = scheduled(&op_key(&s.orders[0].order_ref, "cut"), 0, 1, 0, 1);
        r.operations = vec![row.clone(), row];
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_invalid_snapshot(), "{err}");
    }

    #[test]
    fn pin_references_precede_pin_horizons_in_either_id_order() {
        let (mut s, r) = finite_jobs();
        s.orders[0].operations[0].pin =
            Some(freeze(&s.resources[0].id, &[(BookingPhase::Run, 0, 21)]));
        s.config.horizon_end_s = SchedTime(20);
        s.orders[1].operations[0].pin = Some(in_progress(&ExtKey("unknown".into()), 0, 0));
        for id in ["z", "a"] {
            s.orders[1].order_ref = crate::OrderRef::WhatIf(ExtKey(id.into()));
            let err = verify_schedule(&s, &r).unwrap_err();
            assert!(err.is_missing_reference(), "{err}");
        }
    }

    #[test]
    fn changed_pinned_predecessor_does_not_block_its_successor() -> Result<(), SchedError> {
        let (mut s, mut r) = released_operation(None, 1, 0, 1);
        let id = &s.resources[0].id;
        s.orders[0].operations[0].pin = Some(freeze(id, &[(BookingPhase::Run, 0, 1)]));
        r.operations[0].status = OperationScheduleStatus::Pinned;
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
                bad.operations[0].scheduled_end_s = end;
                let err = verify_schedule(&s, &bad).unwrap_err();
                assert!(err.is_pin_violation(), "{err}");
            }
            let mut bad = r.clone();
            bad.operations[0] = held(
                &r.operations[0].op_key,
                ExceptionType::PredecessorUnscheduled,
            );
            let err = verify_schedule(&s, &bad).unwrap_err();
            assert!(err.is_pin_violation(), "{err}");
        }
        Ok(())
    }

    #[test]
    fn changed_pinned_successor_does_not_claim_a_blocked_predecessor() {
        let (mut s, mut r) = finite_jobs();
        s.orders[1].operations[0].pin =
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
        assert!(err.is_pin_violation(), "{err}");
    }

    #[test]
    fn changed_pin_precedes_pinned_lateness_and_load_errors() -> Result<(), SchedError> {
        let (s, mut r) = conflicting_pins();
        r.operations[0].tardiness_seconds = 0;
        r.operations[1].scheduled_start_s = Some(SchedTime(0));
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_pin_violation(), "{err}");

        let (mut s, mut r) = frozen();
        let id = ExtKey("shift".into());
        s.load_buckets.push(crate::LoadBucketDef {
            bucket_id: id.clone(),
            start_s: SchedTime(1),
            end_s: SchedTime(3),
        });
        // The frozen run and calendar both cover all of [1, 3).
        r.load_buckets
            .push(bucket(&r.bookings[1].target, &id, 3, 2, 2));
        verify_schedule(&s, &r)?;
        r.bookings[1].end_s = SchedTime(2);
        let err = verify_schedule(&s, &r).unwrap_err();
        assert!(err.is_pin_violation(), "{err}");
        Ok(())
    }

    #[test]
    fn pins_must_fit_inside_horizon() -> Result<(), SchedError> {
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
        s.config.horizon_end_s = SchedTime(2);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_snapshot()));
        Ok(())
    }

    #[test]
    fn invalid_pin_references_and_shapes() {
        let (mut s, r) = progress();
        let pin = &mut s.orders[0].operations[0].pin;
        let Some(PinnedState::InProgress { assignments, .. }) = pin else {
            unreachable!("progress fixture must have an in-progress pin")
        };
        assignments[0].req_line_number = 9;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_missing_reference()));
        let (mut s, r) = progress();
        s.resource_groups[0].member_resource_ids.pop();
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_snapshot()));
        let (mut s, r) = progress();
        let Some(PinnedState::InProgress { assignments, .. }) = &mut s.orders[0].operations[0].pin
        else {
            unreachable!("progress fixture must have an in-progress pin")
        };
        assignments.clear();
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_snapshot()));
        let (mut s, r) = progress();
        let Some(PinnedState::InProgress {
            actual_started_at_s,
            ..
        }) = &mut s.orders[0].operations[0].pin
        else {
            unreachable!("progress fixture must have an in-progress pin")
        };
        *actual_started_at_s = SchedTime(1);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_snapshot()));
        for change in [
            |b: &mut PinnedBooking| b.quantity = 2,
            |b: &mut PinnedBooking| b.resource_id = ExtKey("b".into()),
            |b: &mut PinnedBooking| b.start_s = SchedTime(-2),
            |b: &mut PinnedBooking| b.end_s = SchedTime(-1),
            |b: &mut PinnedBooking| b.end_s = SchedTime(4),
        ] {
            let (mut s, r) = frozen();
            let Some(PinnedState::FrozenSchedule { bookings, .. }) =
                &mut s.orders[0].operations[0].pin
            else {
                unreachable!("frozen fixture must have a frozen pin")
            };
            change(&mut bookings[0]);
            assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_snapshot()));
        }
        let (mut s, r) = frozen();
        let Some(PinnedState::FrozenSchedule { bookings, .. }) = &mut s.orders[0].operations[0].pin
        else {
            unreachable!("frozen fixture must have a frozen pin")
        };
        bookings[0].resource_id = ExtKey("unknown".into());
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_missing_reference()));
    }

    fn conflicting_pins() -> (SchedulingSnapshot, SchedulingResult) {
        use ExceptionType::{
            LateFinish, PinnedLate, PinnedMaterialViolation, PinnedOverlap,
            PinnedPrecedenceViolation,
        };
        let (mut s, mut r) = frozen();
        s.config.material_mode = MaterialConstraintMode::On;
        let mut other = s.orders[0].operations[0].clone();
        other.op_id = ExtKey("other".into());
        other.durable_key = "other".into();
        other.line_number = 2;
        other.material_status = MaterialStatus::UnknownBlocked;
        s.orders[0].operations.push(other);
        s.orders[0].due_s = SchedTime(1);
        let a = r.operations[0].op_key.clone();
        let b = op_key(&a.order_ref, "other");
        s.precedence_edges.push(PrecedenceEdge {
            predecessor: a.clone(),
            successor: b.clone(),
            lag: EdgeLag::WallSeconds(u64::MAX),
        });
        let mut second = r.operations[0].clone();
        second.op_key = b.clone();
        // The pinned successor starts before zero, clamping the first deadline to zero.
        r.operations[0].tardiness_seconds = 3;
        r.operations[0].blocking_reason = Some(PinnedLate);
        second.tardiness_seconds = 2;
        second.blocking_reason = Some(PinnedLate);
        r.operations.push(second);
        for mut booking in r.bookings.clone() {
            booking.op_key = b.clone();
            r.bookings.push(booking);
        }
        for key in [&a, &b] {
            let mut overlap = timed(key, PinnedOverlap, 0);
            overlap.target = Some(r.bookings[0].target.clone());
            r.exceptions.push(overlap);
        }
        r.exceptions.extend([
            timed(&b, PinnedPrecedenceViolation, -4),
            timed(&b, PinnedMaterialViolation, -4),
            timed(&a, PinnedLate, 3),
            timed(&b, PinnedLate, 3),
            timed(&b, LateFinish, 3),
        ]);
        (s, r)
    }

    #[test]
    fn overlapping_pins_require_exact_reports_in_both_modes() -> Result<(), SchedError> {
        let (mut s, r) = conflicting_pins();
        for mode in [CapacityMode::Infinite, CapacityMode::Finite] {
            s.config.capacity_mode = mode;
            verify_schedule(&s, &r)?;
            for (i, report) in r.exceptions.iter().enumerate() {
                let conflict = mode == CapacityMode::Finite
                    && report.exception_type == ExceptionType::PinnedOverlap;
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
                wrong.exceptions[i].timestamp_s = Some(SchedTime(2));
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
    fn pin_rejects_unearned_reports_and_overdue_start() {
        use ExceptionType::{
            OverdueStart, PinnedLate, PinnedMaterialViolation, PinnedOverlap,
            PinnedPrecedenceViolation,
        };
        let (s, r) = frozen();
        for (kind, t) in [
            (PinnedOverlap, 0),
            (PinnedMaterialViolation, -4),
            (PinnedPrecedenceViolation, -4),
            (PinnedLate, 3),
            (OverdueStart, -5),
        ] {
            let mut bad = r.clone();
            let mut extra = timed(&r.operations[0].op_key, kind, t);
            if kind == PinnedOverlap {
                extra.target = Some(r.bookings[0].target.clone());
            }
            bad.exceptions.push(extra);
            assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_missing_exception()));
        }
    }

    #[test]
    fn pin_reports_only_material_and_predecessor_conflicts() -> Result<(), SchedError> {
        use ExceptionType::{
            MaterialUnavailable, PinnedMaterialViolation, PinnedPrecedenceViolation,
        };
        let (mut s, mut r) = frozen();
        s.config.material_mode = MaterialConstraintMode::On;
        s.orders[0].earliest_start_s = Some(SchedTime(1));
        s.orders[0].operations[0].material_status = MaterialStatus::ReadyAt(SchedTime(-4));
        verify_schedule(&s, &r)?;
        s.orders[0].operations[0].material_status = MaterialStatus::ReadyAt(SchedTime(-3));
        let key = &r.operations[0].op_key;
        r.exceptions.push(timed(key, PinnedMaterialViolation, -4));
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
            timed(key, PinnedPrecedenceViolation, -4),
        ]);
        r.operations.push(held(&pred, MaterialUnavailable));
        verify_schedule(&s, &r)
    }

    #[test]
    fn pinned_lateness_requires_reason_and_due_time_bound() {
        let (s, r) = conflicting_pins();
        for seconds in [0, 1] {
            let mut bad = r.clone();
            bad.operations[1].tardiness_seconds = seconds;
            assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_invalid_result()));
        }
        for reason in [
            None,
            Some(ExceptionType::InsufficientLeadTime),
            Some(ExceptionType::CapacityConstrained),
        ] {
            let mut bad = r.clone();
            bad.operations[1].blocking_reason = reason;
            assert!(verify_schedule(&s, &bad).is_err_and(|e| e.is_invalid_result()));
        }
        let (s, mut r) = late_parts();
        r.operations[0].blocking_reason = Some(ExceptionType::PinnedLate);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_result()));
    }

    fn finite_jobs() -> (SchedulingSnapshot, SchedulingResult) {
        let (mut s, mut r) = released_operation(None, 3, 0, 3);
        s.config.capacity_mode = CapacityMode::Finite;
        let mut other = s.orders[0].clone();
        other.order_ref = crate::OrderRef::WhatIf(ExtKey("second".into()));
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
        r.bookings[1].start_s = SchedTime(2);
        r.bookings[1].end_s = SchedTime(5);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
        s.config.capacity_mode = CapacityMode::Infinite;
        verify_schedule(&s, &r)?;
        s.orders[0].operations[0].pin = Some(PinnedState::FrozenSchedule {
            start_s: SchedTime(0),
            end_s: SchedTime(3),
            bookings: vec![PinnedBooking {
                req_line_number: 1,
                resource_id: s.resources[0].id.clone(),
                phase: BookingPhase::Run,
                quantity: 1,
                start_s: SchedTime(0),
                end_s: SchedTime(3),
            }],
        });
        r.operations[0].status = OperationScheduleStatus::Pinned;
        verify_schedule(&s, &r)?;
        s.config.capacity_mode = CapacityMode::Finite;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
        Ok(())
    }

    #[test]
    fn finite_sweep_checks_bookings_before_envelopes() {
        let (s, mut r) = finite_jobs();
        r.bookings[1].start_s = SchedTime(2);
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
    }

    #[test]
    fn finite_duplicate_booking_conflicts_on_its_resource() {
        let (s, mut r) = finite_jobs();
        r.bookings.push(r.bookings[0].clone());
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
    }

    #[test]
    fn mixed_pool_targets_fail_independently_of_booking_order() {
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
        s.orders[1].operations[0].requirements[0].selector = ResourceSelector::Pool {
            group_id,
            required_capabilities: vec![],
        };
        // Job two holds the other machine from 0 to 3. Only its last
        // second is attributed to the first machine by mistake.
        r.operations[1] = scheduled(&r.operations[1].op_key, 0, 3, 0, 3);
        r.bookings[1].start_s = SchedTime(2);
        r.bookings[1].end_s = SchedTime(3);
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
        s.orders[0].operations[0].pin = Some(freeze(id, &[(Setup, 0, 2), (Run, 5, 8)]));
        let target = &r.bookings[0].target;
        let a = &r.operations[0].op_key;
        let b = &r.operations[1].op_key;
        r.bookings = vec![
            booking(a, target, Setup, 0, 2),
            booking(a, target, Run, 5, 8),
            booking(b, target, Run, 2, 5),
        ];
        r.operations = vec![scheduled(a, 0, 8, 2, 3), scheduled(b, 2, 5, 0, 3)];
        r.operations[0].status = OperationScheduleStatus::Pinned;
        (s, r)
    }

    #[test]
    fn finite_pin_holds_the_gap_between_setup_and_run() {
        let (s, r) = job_in_frozen_gap();
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
    }

    #[test]
    fn finite_job_can_start_at_pin_end() -> Result<(), SchedError> {
        let (s, mut r) = job_in_frozen_gap();
        r.operations[1] = scheduled(&r.operations[1].op_key, 8, 11, 0, 3);
        r.bookings[2].start_s = SchedTime(8);
        r.bookings[2].end_s = SchedTime(11);
        verify_schedule(&s, &r)
    }

    #[test]
    fn infinite_job_can_use_the_gap_between_frozen_bookings() -> Result<(), SchedError> {
        let (mut s, r) = job_in_frozen_gap();
        s.config.capacity_mode = CapacityMode::Infinite;
        verify_schedule(&s, &r)
    }

    #[test]
    fn finite_pins_can_interleave_without_overlapping_bookings() -> Result<(), SchedError> {
        use BookingPhase::{Run, Setup};
        let (mut s, mut r) = job_in_frozen_gap();
        s.orders[1].operations[0].pin =
            Some(freeze(&s.resources[0].id, &[(Setup, 2, 5), (Run, 8, 10)]));
        r.operations[1] = scheduled(&r.operations[1].op_key, 2, 10, 3, 2);
        r.operations[1].status = OperationScheduleStatus::Pinned;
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
    fn finite_frozen_pin_with_past_setup_holds_from_zero() {
        use BookingPhase::{Run, Setup};
        let (mut s, mut r) = finite_jobs();
        s.orders[1].operations[0].pin =
            Some(freeze(&s.resources[0].id, &[(Setup, -2, 0), (Run, 3, 6)]));
        r.operations[1] = scheduled(&r.operations[1].op_key, -2, 6, 2, 3);
        r.operations[1].status = OperationScheduleStatus::Pinned;
        r.bookings.push(booking(
            &r.operations[1].op_key,
            &r.bookings[0].target,
            Setup,
            -2,
            0,
        ));
        // The unpinned job fills [0, 3) before the pin resumes.
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_concurrency_violation()));
    }

    #[test]
    fn finite_completed_pin_leaves_the_resource_free_at_zero() -> Result<(), SchedError> {
        let (mut s, mut r) = finite_jobs();
        s.orders[1].operations[0].pin = Some(in_progress(&s.resources[0].id, -3, 3));
        r.operations[1] = scheduled(&r.operations[1].op_key, -3, 0, 0, 0);
        r.operations[1].status = OperationScheduleStatus::Pinned;
        r.bookings.truncate(1);
        verify_schedule(&s, &r)
    }

    #[test]
    fn duration_check_precedes_pin_integrity_and_pinned_lateness() {
        let (mut s, mut r) = finite_jobs();
        let id = s.resources[0].id.clone();
        s.orders[0].operations[0].pin = Some(PinnedState::FrozenSchedule {
            start_s: SchedTime(0),
            end_s: SchedTime(3),
            bookings: vec![PinnedBooking {
                req_line_number: 1,
                resource_id: id,
                phase: BookingPhase::Run,
                quantity: 1,
                start_s: SchedTime(0),
                end_s: SchedTime(3),
            }],
        });
        r.operations[0].status = OperationScheduleStatus::Pinned;
        r.operations[0].tardiness_seconds = 1;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_invalid_result()));
        r.operations[0].run_seconds = 2;
        assert!(verify_schedule(&s, &r).is_err_and(|e| e.is_pin_violation()));
        r.operations[1].run_seconds = 2;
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
        s.calendars[0].intervals[0].end_s = SchedTime(6);
        s.calendars[0].intervals.push(crate::TimeInterval {
            start_s: SchedTime(8),
            end_s: SchedTime(14),
        });
        // Setup [0,3) leaves only three seconds. The four-second run needs the next shift.
        let op = &mut s.orders[0].operations[0];
        op.base_setup_seconds = 3;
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
    fn finite_pool_checks_the_named_member_only() -> Result<(), SchedError> {
        let (mut s, mut r) = pool_run(&[(0, 8)], &[(0, 8)]);
        s.config.capacity_mode = CapacityMode::Finite;
        let pool = r.bookings[0].target.clone();
        let a = LoadTarget::Resource(s.resources[0].id.clone());
        let b = LoadTarget::Resource(s.resources[1].id.clone());
        r.bookings[0].target = b.clone();
        r.bookings[0].end_s = SchedTime(3);
        r.bookings.push(booking(
            &r.operations[0].op_key,
            &b,
            BookingPhase::Run,
            3,
            6,
        ));
        verify_schedule(&s, &r)?;
        for wrong in [pool, a] {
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
        r.operations[0].run_seconds = 3;
        r.operations[0].scheduled_end_s = Some(SchedTime(3));
        verify_schedule(&s, &r)
    }

    #[test]
    fn finite_pool_zero_work_names_no_member() -> Result<(), SchedError> {
        let (mut s, mut r) = pool_run(&[(2, 8)], &[]);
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
        s.orders[1].due_s = SchedTime(5);
        let row = &mut r.operations[1];
        row.tardiness_seconds = 1;
        row.blocking_reason = Some(CapacityConstrained);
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
                s.config.dispatch_policy = DispatchPolicy::SetupAwareEdd {
                    lookahead_seconds: 1,
                }
            },
            |s: &mut SchedulingSnapshot| {
                s.setup_matrix.push(SetupMatrixEntry {
                    resource_id: s.resources[0].id.clone(),
                    from: SetupFrom::Any,
                    to_family_id: ExtKey("family".into()),
                    setup_seconds: 1,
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
