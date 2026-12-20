//! Infinite-capacity projection and load aggregation (section 4.3).

use std::collections::BTreeMap;

use rust_decimal::Decimal;

use crate::validate::{Validated, op_sort_key, order_sort_key, target_sort_key};
use crate::{
    BookingPhase, Direction, EdgeLag, ExceptionType, ExtKey, LoadTarget, MaterialConstraintMode,
    MaterialStatus, OpKey, OperationScheduleStatus, ResourceBooking, ResourceLoadBucket,
    ResourceSelector, SchedError, SchedException, SchedOperation, SchedTime, ScheduleConfig,
    ScheduledOperation, SchedulingResult, SchedulingSnapshot, SiteWorkingDay, TimeInterval,
    duration, error, intervals,
};

/// Projects the snapshot using the view validated for that same snapshot.
///
/// Always compute forward windows, the material-free baseline and reverse
/// latest times. For backward runs use scheduled successors' actual starts
/// and retain forward windows when targets cannot be met (C1–C7). Clamp
/// missing inverse lags to zero. Emit canonical outcomes, phase bookings,
/// sparse load rows and exceptions with stable reasons (C3–C14).
///
/// # Errors
///
/// Return an error for unrepresentable arithmetic. Missing windows or
/// unavailable resources and materials are operation outcomes (C5).
pub(crate) fn schedule(
    snapshot: &SchedulingSnapshot,
    view: &Validated<'_>,
) -> Result<SchedulingResult, SchedError> {
    let config = &snapshot.config;
    let mut placements = crate::pin::placements(view, config.horizon_end_s)?;
    let mut plans = forward_pass(view, config, &placements)?;
    let deadlines = baseline(view, config, &plans, &placements);
    if config.direction == Direction::Backward {
        backward_pass(
            view,
            &mut plans,
            &placements,
            &deadlines,
            config.horizon_end_s,
        );
    }
    for (key, plan) in plans {
        let op = view.operations[key];
        let mut bookings = Vec::new();
        let (window, run_seconds) = match plan.choice {
            Ok((winner, w)) => {
                let target = primary_target(op);
                for (phase, segments) in
                    [(BookingPhase::Setup, w.setup), (BookingPhase::Run, w.run)]
                {
                    bookings.extend(segments.into_iter().map(|segment| ResourceBooking {
                        op_key: key.clone(),
                        req_line_number: op.requirements[0].line_number,
                        target: target.clone(),
                        phase,
                        quantity: op.requirements[0].quantity,
                        start_s: segment.start_s,
                        end_s: segment.end_s,
                    }));
                }
                (Ok((w.start, w.end)), winner.run_seconds)
            }
            Err((reason, seconds)) => (Err(reason), seconds),
        };
        placements.insert(
            key,
            Placement {
                window,
                setup_seconds: op.base_setup_seconds,
                run_seconds,
                bookings,
                waited: false,
            },
        );
    }
    report(view, config, placements, &deadlines)
}

/// One placed or held operation of either mode, before lateness is known.
#[derive(Debug)]
pub(crate) struct Placement {
    /// Start and end, or the reason why the operation is unscheduled (C5, K8).
    pub(crate) window: Result<(SchedTime, SchedTime), ExceptionType>,
    /// Reported setup work (C5, K15).
    pub(crate) setup_seconds: u64,
    /// Reported production work (C5, K15).
    pub(crate) run_seconds: u64,
    /// Phase bookings, empty for zero work and for unscheduled operations.
    pub(crate) bookings: Vec<ResourceBooking>,
    /// Whether busy resources delayed the window, always false in infinite mode (K20).
    pub(crate) waited: bool,
}

/// Deadline and infinite-capacity cause of one operation (K13, K20).
#[derive(Debug)]
pub(crate) struct Baseline {
    /// Latest finish from section 4.3 step 3.
    pub(crate) latest_finish_s: SchedTime,
    /// Cause if the material-constrained infinite finish is late. A pin has none.
    pub(crate) cause: Option<ExceptionType>,
}

/// Computes the Tier 1 deadlines and causes that finite mode also uses (K20).
///
/// Cover every pinned operation and every operation that the forward
/// infinite pass places. Finite mode never places any other operation.
///
/// # Errors
///
/// Return an error for unrepresentable arithmetic.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "finite dispatch calls baselines in P2")
)]
pub(crate) fn baselines<'v>(
    view: &'v Validated<'_>,
    config: &ScheduleConfig,
    pins: &BTreeMap<&OpKey, Placement>,
) -> Result<BTreeMap<&'v OpKey, Baseline>, SchedError> {
    let plans = forward_pass(view, config, pins)?;
    Ok(baseline(view, config, &plans, pins))
}

/// Builds the canonical result of either mode from its placements.
///
/// `placements` holds every operation, pinned ones included. Add status,
/// tardiness, all operation exceptions, load rows and overloads. A late
/// operation without a pin takes the cause of its baseline. If that has
/// none, it is capacity constrained when it waited, else predecessor delayed.
///
/// # Errors
///
/// Return an error for unrepresentable arithmetic.
pub(crate) fn report(
    view: &Validated<'_>,
    config: &ScheduleConfig,
    placements: BTreeMap<&OpKey, Placement>,
    baselines: &BTreeMap<&OpKey, Baseline>,
) -> Result<SchedulingResult, SchedError> {
    let mut result = SchedulingResult {
        operations: Vec::with_capacity(placements.len()),
        bookings: Vec::new(),
        load_buckets: Vec::new(),
        exceptions: crate::pin::exceptions(view, config, &placements),
    };
    for (key, placement) in placements {
        let op = view.operations[key];
        let pinned = op.pin.is_some();
        let mut outcome = ScheduledOperation {
            op_key: key.clone(),
            scheduled_start_s: None,
            scheduled_end_s: None,
            setup_seconds: placement.setup_seconds,
            run_seconds: placement.run_seconds,
            tardiness_seconds: 0,
            status: OperationScheduleStatus::Unscheduled,
            blocking_reason: placement.window.err(),
        };
        if !pinned && let Some(prior) = op.prior_planned_start_s.filter(|t| t.0 < 0) {
            result.exceptions.push(op_exception(
                key,
                ExceptionType::OverdueStart,
                Some(prior),
                None,
            ));
        }
        if let Ok((start, end)) = placement.window {
            outcome.status = if pinned {
                OperationScheduleStatus::Pinned
            } else {
                OperationScheduleStatus::Scheduled
            };
            outcome.scheduled_start_s = Some(start);
            outcome.scheduled_end_s = Some(end);
            let baseline = &baselines[key];
            if end > baseline.latest_finish_s {
                outcome.tardiness_seconds = end.0.abs_diff(baseline.latest_finish_s.0);
                outcome.blocking_reason = Some(if pinned {
                    ExceptionType::PinnedLate
                } else if let Some(cause) = baseline.cause {
                    cause
                } else if placement.waited {
                    ExceptionType::CapacityConstrained
                } else {
                    ExceptionType::PredecessorDelayed
                });
            }
            // Validation chains every adjacent pair of routing lines.
            if end > view.orders[&key.order_ref].due_s
                && !view.successors[key]
                    .iter()
                    .any(|(succ, _)| succ.order_ref == key.order_ref)
            {
                result.exceptions.push(op_exception(
                    key,
                    ExceptionType::LateFinish,
                    Some(end),
                    None,
                ));
            }
        }
        if let Some(reason) = outcome.blocking_reason {
            let target = (reason == ExceptionType::NoQualifiedResource).then(|| primary_target(op));
            result
                .exceptions
                .push(op_exception(key, reason, outcome.scheduled_end_s, target));
        }
        result.operations.push(outcome);
        result.bookings.extend(placement.bookings);
    }
    aggregate_load(view, &mut result)?;
    canonicalize(view, &mut result);
    Ok(result)
}

fn primary_target(op: &SchedOperation) -> LoadTarget {
    match &op.requirements[0].selector {
        ResourceSelector::Specific(id) => LoadTarget::Resource(id.clone()),
        ResourceSelector::Pool {
            group_id,
            required_capabilities,
        } => LoadTarget::Pool {
            group_id: group_id.clone(),
            required_capabilities: required_capabilities.clone(),
        },
    }
}

fn pool_members<'a>(view: &Validated<'a>, group: &ExtKey) -> Vec<&'a ExtKey> {
    let mut ids: Vec<_> = view.resource_groups[group]
        .member_resource_ids
        .iter()
        .collect();
    ids.sort_unstable_by_key(|id| &view.resources[*id].durable_key);
    ids.dedup();
    ids
}

/// A primary resource and its calendar and run duration for one operation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Projection<'a> {
    op: &'a SchedOperation,
    /// The actual member for a pool, or the specified resource.
    pub(crate) resource_id: &'a ExtKey,
    /// Availability of this resource alone.
    pub(crate) calendar: &'a [TimeInterval],
    /// Run duration at this resource's efficiency.
    pub(crate) run_seconds: u64,
}

/// Computes reported run work using the first pool member by durable key even if closed (C5).
///
/// An empty pool uses nominal efficiency. A specific resource uses its own.
///
/// # Errors
///
/// Returns an invalid duration if the run cannot be represented.
pub(crate) fn unscheduled_run_seconds(
    view: &Validated<'_>,
    key: &OpKey,
) -> Result<u64, SchedError> {
    let op = view.operations[key];
    let resource = match &op.requirements[0].selector {
        ResourceSelector::Specific(id) => Some(view.resources[id]),
        ResourceSelector::Pool { group_id, .. } => view.resource_groups[group_id]
            .member_resource_ids
            .iter()
            .map(|id| view.resources[id])
            .min_by_key(|r| &r.durable_key),
    };
    let efficiency = resource.map_or(Decimal::ONE, |r| r.efficiency_factor);
    duration::run_seconds(order_sort_key(view, &key.order_ref), op, efficiency)
}

/// Returns candidates in durable-key order, skipping closed pool members (C1).
///
/// # Errors
///
/// Returns an invalid duration if a candidate's run cannot be represented.
pub(crate) fn projections<'a>(
    view: &Validated<'a>,
    key: &OpKey,
) -> Result<Vec<Projection<'a>>, SchedError> {
    let op = view.operations[key];
    let selector = &op.requirements[0].selector;
    let members = match selector {
        ResourceSelector::Specific(id) => vec![id],
        ResourceSelector::Pool { group_id, .. } => pool_members(view, group_id),
    };
    let order = order_sort_key(view, &key.order_ref);
    let mut candidates = Vec::with_capacity(members.len());
    for id in members {
        let resource = view.resources[id];
        let calendar = &view.calendars[&resource.calendar_id].intervals;
        // Even zero work needs a pool member with open time.
        if matches!(selector, ResourceSelector::Pool { .. }) && calendar.is_empty() {
            continue;
        }
        candidates.push(Projection {
            resource_id: id,
            op,
            calendar,
            run_seconds: duration::run_seconds(order, op, resource.efficiency_factor)?,
        });
    }
    Ok(candidates)
}

/// Operation envelope and phase segments on a single candidate.
#[derive(Debug)]
pub(crate) struct Window {
    /// First occupied instant or the requested bound for zero work.
    pub(crate) start: SchedTime,
    /// Exclusive finish, equal to start for zero work.
    pub(crate) end: SchedTime,
    /// Setup segments in chronological order.
    pub(crate) setup: Vec<TimeInterval>,
    /// Run segments in chronological order.
    pub(crate) run: Vec<TimeInterval>,
}

impl Projection<'_> {
    /// Projects from a lower start bound or back from an upper finish bound (C2).
    pub(crate) fn place(&self, direction: Direction, bound: SchedTime) -> Option<Window> {
        let op = self.op;
        let cal = self.calendar;
        let (setup, run) = match direction {
            Direction::Forward => {
                let setup = intervals::project_forward(
                    cal,
                    bound,
                    op.base_setup_seconds,
                    op.setup_interruptible,
                )?;
                let from = setup.last().map_or(bound, |s| s.end_s);
                let run =
                    intervals::project_forward(cal, from, self.run_seconds, op.run_interruptible)?;
                (setup, run)
            }
            Direction::Backward => {
                let mut run = intervals::project_backward(
                    cal,
                    bound,
                    self.run_seconds,
                    op.run_interruptible,
                )?;
                let until = run.first().map_or(bound, |s| s.start_s);
                let setup = intervals::project_backward(
                    cal,
                    until,
                    op.base_setup_seconds,
                    op.setup_interruptible,
                )?;
                // Keep the latest setup start for the baseline and pass 2.
                // Once setup is fixed, section 4.2 requires the earliest run.
                if let Some(last) = setup.last() {
                    run = intervals::project_forward(
                        cal,
                        last.end_s,
                        self.run_seconds,
                        op.run_interruptible,
                    )?;
                }
                (setup, run)
            }
        };
        Some(Window {
            start: setup.first().or(run.first()).map_or(bound, |s| s.start_s),
            end: run.last().or(setup.last()).map_or(bound, |s| s.end_s),
            setup,
            run,
        })
    }
}

// Only non-pinned operations need a projection. Pass 2 keeps the forward winner.
struct Plan<'a> {
    candidates: Vec<Projection<'a>>,
    // An unscheduled operation still reports its run seconds (C5).
    choice: Result<(Projection<'a>, Window), (ExceptionType, u64)>,
}

/// Resolves the working days used by a validated edge, empty for wall time.
pub(crate) fn days<'a>(view: &Validated<'a>, lag: &EdgeLag) -> &'a [SiteWorkingDay] {
    match lag {
        EdgeLag::WallSeconds(_) => &[],
        EdgeLag::WorkingDays {
            site_day_table_id, ..
        } => &view.site_day_tables[site_day_table_id].working_days,
    }
}

fn forward_pass<'a>(
    view: &'a Validated<'_>,
    config: &ScheduleConfig,
    pins: &BTreeMap<&OpKey, Placement>,
) -> Result<BTreeMap<&'a OpKey, Plan<'a>>, SchedError> {
    let mut plans = BTreeMap::new();
    for key in &view.topological_order {
        if pins.contains_key(key) {
            continue;
        }
        let candidates = projections(view, key)?;
        let choice = match forward_window(
            view,
            key,
            &candidates,
            config.horizon_end_s,
            config.material_mode == MaterialConstraintMode::On,
            |pred| finish(&plans, pins, pred),
        ) {
            Ok(placed) => Ok(placed),
            Err(reason) => Err((reason, unscheduled_run_seconds(view, key)?)),
        };
        plans.insert(key, Plan { candidates, choice });
    }
    Ok(plans)
}

fn finish(
    plans: &BTreeMap<&OpKey, Plan>,
    pins: &BTreeMap<&OpKey, Placement>,
    key: &OpKey,
) -> Option<SchedTime> {
    if let Some(pin) = pins.get(key) {
        return pin.window.ok().map(|(_, end)| end);
    }
    plans[key].choice.as_ref().ok().map(|(_, w)| w.end)
}

fn forward_window<'a>(
    view: &Validated<'_>,
    key: &OpKey,
    candidates: &[Projection<'a>],
    horizon: SchedTime,
    material: bool,
    finish: impl Fn(&OpKey) -> Option<SchedTime>,
) -> Result<(Projection<'a>, Window), ExceptionType> {
    // Check every predecessor before testing any lag or local constraint.
    if view.predecessors[key]
        .iter()
        .any(|(pred, _)| finish(pred).is_none())
    {
        return Err(ExceptionType::PredecessorUnscheduled);
    }
    let op = view.operations[key];
    if material && op.material_status == MaterialStatus::UnknownBlocked {
        return Err(ExceptionType::MaterialUnavailable);
    }
    if candidates.is_empty() {
        return Err(ExceptionType::NoQualifiedResource);
    }
    let mut start = earliest_without_material(view, key, horizon, finish)
        .ok_or(ExceptionType::UnschedulableWindow)?;
    if material && let MaterialStatus::ReadyAt(ready) = op.material_status {
        start = start.max(ready);
    }
    if start > horizon {
        return Err(ExceptionType::UnschedulableWindow);
    }
    candidates
        .iter()
        .filter_map(|&p| p.place(Direction::Forward, start).map(|w| (p, w)))
        .min_by_key(|(p, w)| (w.end, w.start, &view.resources[p.resource_id].durable_key))
        .ok_or(ExceptionType::UnschedulableWindow)
}

/// Combines zero, order release and incoming lags, returning None for a missing finish or lag.
pub(crate) fn earliest_without_material(
    view: &Validated<'_>,
    key: &OpKey,
    horizon: SchedTime,
    finish: impl Fn(&OpKey) -> Option<SchedTime>,
) -> Option<SchedTime> {
    let release = view.orders[&key.order_ref]
        .earliest_start_s
        .unwrap_or(SchedTime(0));
    let mut start = release.max(SchedTime(0));
    for (pred, lag) in &view.predecessors[key] {
        start = start.max(duration::apply_lag(
            finish(pred)?,
            lag,
            days(view, lag),
            horizon,
        )?);
    }
    Some(start)
}

// The baseline uses latest successor starts. Pass 2 uses actual starts.
fn target_end(
    view: &Validated<'_>,
    key: &OpKey,
    mut end: SchedTime,
    start: impl Fn(&OpKey) -> Option<SchedTime>,
) -> SchedTime {
    for (succ, lag) in &view.successors[key] {
        if let Some(t) = start(succ) {
            end = end.min(duration::invert_lag(t, lag, days(view, lag)).unwrap_or(SchedTime(0)));
        }
    }
    end
}

fn baseline<'a>(
    view: &'a Validated<'_>,
    config: &ScheduleConfig,
    plans: &BTreeMap<&OpKey, Plan>,
    pins: &BTreeMap<&OpKey, Placement>,
) -> BTreeMap<&'a OpKey, Baseline> {
    let mut starts = BTreeMap::new();
    let mut baselines = BTreeMap::new();
    for key in view.topological_order.iter().rev() {
        if finish(plans, pins, key).is_none() {
            continue;
        }
        let due = view.orders[&key.order_ref].due_s;
        let latest_finish_s = target_end(view, key, due, |succ| starts.get(succ).copied());
        let start = if let Some(pin) = pins.get(key) {
            let Ok((start, _)) = pin.window else {
                unreachable!("a pin must have a window for {key:?}");
            };
            start
        } else {
            plans[key]
                .candidates
                .iter()
                .filter_map(|p| p.place(Direction::Backward, latest_finish_s))
                .map(|w| w.start)
                .max()
                .unwrap_or(SchedTime(0))
        };
        starts.insert(key, start);
        baselines.insert(
            key,
            Baseline {
                latest_finish_s,
                cause: None,
            },
        );
    }

    // Only the lead-time test uses a pin's deadline in place of a late finish (K13).
    let material = config.material_mode == MaterialConstraintMode::On;
    let horizon = config.horizon_end_s;
    let mut unconstrained = BTreeMap::new();
    for key in &view.topological_order {
        let actual = finish(plans, pins, key);
        if pins.contains_key(key) {
            if let Some(end) = actual {
                unconstrained.insert(key, end.min(baselines[key].latest_finish_s));
            }
            continue;
        }
        let free = if material || !pins.is_empty() {
            let end = forward_window(view, key, &plans[key].candidates, horizon, false, |pred| {
                unconstrained.get(pred).copied()
            })
            .ok()
            .map(|(_, w)| w.end);
            if let Some(t) = end {
                unconstrained.insert(key, t);
            }
            end
        } else {
            actual
        };
        let Some(baseline) = baselines.get_mut(key) else {
            continue;
        };
        let deadline = baseline.latest_finish_s;
        if actual.is_some_and(|end| end > deadline) {
            baseline.cause = Some(if free.is_some_and(|end| end > deadline) {
                ExceptionType::InsufficientLeadTime
            } else if material
                && let MaterialStatus::ReadyAt(ready) = view.operations[key].material_status
                && earliest_without_material(view, key, horizon, |pred| finish(plans, pins, pred))
                    .is_some_and(|t| ready > t)
            {
                ExceptionType::MaterialDelayed
            } else {
                ExceptionType::PredecessorDelayed
            });
        }
    }
    baselines
}

fn backward_pass(
    view: &Validated<'_>,
    plans: &mut BTreeMap<&OpKey, Plan>,
    pins: &BTreeMap<&OpKey, Placement>,
    latest: &BTreeMap<&OpKey, Baseline>,
    horizon: SchedTime,
) {
    for key in view.topological_order.iter().rev() {
        let Some(plan) = plans.get(key) else { continue };
        let Ok((projection, forward)) = &plan.choice else {
            continue;
        };
        let successor_start = |succ: &OpKey| {
            if let Some(pin) = pins.get(succ) {
                return pin.window.ok().map(|(start, _)| start);
            }
            plans[succ].choice.as_ref().ok().map(|(_, w)| w.start)
        };
        // A late successor cannot extend the predecessor's baseline deadline.
        let bound = latest[key].latest_finish_s.min(horizon);
        let target = target_end(view, key, bound, successor_start);
        if forward.end > target {
            continue;
        }
        let Some(candidate) = projection.place(Direction::Backward, target) else {
            continue;
        };
        assert!(
            candidate.end <= target,
            "backward placement exceeded its target for {key:?}"
        );
        // The forward start is the first feasible instant. Keep that window
        // if the inverse constraint does not survive forward evaluation.
        if candidate.start < forward.start
            || view.successors[key].iter().any(|(succ, lag)| {
                successor_start(succ).is_some_and(|s| {
                    duration::apply_lag(candidate.end, lag, days(view, lag), horizon)
                        .is_none_or(|t| t > s)
                })
            })
        {
            continue;
        }
        let winner = *projection;
        let Some(plan) = plans.get_mut(key) else {
            unreachable!("forward pass visits every unpinned operation")
        };
        plan.choice = Ok((winner, candidate));
    }
}

/// Builds an operation exception with its stable, identifier-independent reason.
pub(crate) fn op_exception(
    key: &OpKey,
    exception_type: ExceptionType,
    timestamp_s: Option<SchedTime>,
    target: Option<LoadTarget>,
) -> SchedException {
    let reason = match exception_type {
        ExceptionType::OverdueStart => {
            "The previous planned start is before the scheduling origin."
        }
        ExceptionType::InsufficientLeadTime => {
            "The operation would finish late even without material constraints."
        }
        ExceptionType::MaterialDelayed => "Material readiness delayed the operation.",
        ExceptionType::MaterialUnavailable => "Required material has no known arrival.",
        ExceptionType::PredecessorDelayed => {
            "An upstream delay caused the operation to finish late."
        }
        ExceptionType::PredecessorUnscheduled => "A predecessor could not be scheduled.",
        ExceptionType::PinnedOverlap => "Pinned bookings overlap on this resource.",
        ExceptionType::PinnedPrecedenceViolation => "A predecessor cannot meet the pinned start.",
        ExceptionType::PinnedMaterialViolation => {
            "Required material is unavailable at the pinned start."
        }
        ExceptionType::PinnedLate => "The pinned operation finishes after its latest finish.",
        ExceptionType::CapacityConstrained => "Waiting for capacity delayed the operation.",
        ExceptionType::NoQualifiedResource => "The pool has no available resource.",
        ExceptionType::UnschedulableWindow => {
            "The operation cannot fit within the scheduling window."
        }
        ExceptionType::LateFinish => "The final operation finishes after the order is due.",
        _ => unreachable!("unexpected operation exception {exception_type:?}"),
    };
    SchedException {
        exception_type,
        order_ref: Some(key.order_ref.clone()),
        op_key: Some(key.clone()),
        target,
        timestamp_s,
        reason: reason.to_owned(),
    }
}

fn aggregate_load(view: &Validated<'_>, result: &mut SchedulingResult) -> Result<(), SchedError> {
    let mut by_target = BTreeMap::new();
    for booking in &result.bookings {
        by_target
            .entry(&booking.target)
            .or_insert_with(Vec::new)
            .push(booking);
    }
    for (target, bookings) in by_target {
        let members = match target {
            LoadTarget::Resource(id) => vec![id],
            LoadTarget::Pool { group_id, .. } => pool_members(view, group_id),
        };
        for bucket in view.load_buckets.values() {
            if bucket.end_s.0 <= 0 {
                continue;
            }
            let span = TimeInterval {
                start_s: bucket.start_s.max(SchedTime(0)),
                end_s: bucket.end_s,
            };
            let mut load_seconds = 0_u64;
            for booking in &bookings {
                let segment = TimeInterval {
                    start_s: booking.start_s,
                    end_s: booking.end_s,
                };
                let seconds = intervals::overlap_seconds(&[segment], span)?;
                load_seconds = seconds
                    .checked_mul(u64::from(booking.quantity))
                    .and_then(|load| load_seconds.checked_add(load))
                    .ok_or_else(|| error::invalid_duration("bucket load exceeds u64"))?;
            }
            if load_seconds == 0 {
                continue;
            }
            let capacity_seconds = capacity(view, &members, span)?;
            if load_seconds > capacity_seconds {
                result.exceptions.push(SchedException {
                    exception_type: ExceptionType::CapacityOverload,
                    order_ref: None,
                    op_key: None,
                    target: Some(target.clone()),
                    timestamp_s: Some(bucket.start_s),
                    reason: format!("Booked load of {load_seconds} seconds exceeds capacity of {capacity_seconds} seconds."),
                });
            }
            result.load_buckets.push(ResourceLoadBucket {
                target: target.clone(),
                bucket_id: bucket.bucket_id.clone(),
                bucket_start_s: bucket.start_s,
                bucket_end_s: bucket.end_s,
                capacity_seconds,
                load_seconds,
            });
        }
    }
    Ok(())
}

fn capacity(
    view: &Validated<'_>,
    members: &[&ExtKey],
    span: TimeInterval,
) -> Result<u64, SchedError> {
    members.iter().try_fold(0_u64, |sum, &id| {
        let resource = view.resources[id];
        let calendar = view.calendars[&resource.calendar_id];
        let seconds = intervals::open_seconds(&calendar.intervals, span);
        sum.checked_add(seconds)
            .ok_or_else(|| error::invalid_duration("bucket capacity exceeds u64"))
    })
}

fn canonicalize(view: &Validated<'_>, result: &mut SchedulingResult) {
    result
        .operations
        .sort_by_cached_key(|op| op_sort_key(view, &op.op_key));
    result.bookings.sort_by_cached_key(|b| {
        (
            op_sort_key(view, &b.op_key),
            b.start_s,
            b.end_s,
            b.req_line_number,
            target_sort_key(view, &b.target),
            b.phase,
        )
    });
    result.load_buckets.sort_by_cached_key(|b| {
        (
            target_sort_key(view, &b.target),
            b.bucket_start_s,
            b.bucket_end_s,
        )
    });
    result.exceptions.sort_by_cached_key(|e| {
        (
            e.exception_type,
            e.op_key.as_ref().map(|k| op_sort_key(view, k)),
            e.order_ref.as_ref().map(|r| order_sort_key(view, r)),
            e.target.as_ref().map(|t| target_sort_key(view, t)),
            e.timestamp_s,
            e.reason.clone(),
        )
    });
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use crate::fixture::{SnapshotBuilder, op_key, operation};
    use crate::{
        BookingPhase::{Run, Setup},
        Direction, EdgeLag, ExceptionType, ExtKey, LoadTarget, MaterialConstraintMode,
        MaterialStatus, OperationScheduleStatus, ResourceBooking, ResourceLoadBucket,
        ResourceSelector, RunDuration, SchedError, SchedOperation, SchedTime, ScheduledOperation,
        SchedulingResult, schedule,
    };

    fn shop(windows: &[(i64, i64)]) -> (SnapshotBuilder, ResourceSelector) {
        let mut b = SnapshotBuilder::default();
        let shifts = b.calendar("shifts", windows);
        let machine = b.resource("machine", &shifts);
        (b, ResourceSelector::Specific(machine))
    }

    fn fixed(name: &str, line: i32, selector: &ResourceSelector, seconds: u64) -> SchedOperation {
        operation(
            name,
            line,
            selector.clone(),
            RunDuration::FixedSeconds(seconds),
        )
    }

    fn times(r: &SchedulingResult) -> Vec<(Option<i64>, Option<i64>)> {
        r.operations
            .iter()
            .map(|o| {
                (
                    o.scheduled_start_s.map(|t| t.0),
                    o.scheduled_end_s.map(|t| t.0),
                )
            })
            .collect()
    }

    fn causes(r: &SchedulingResult) -> Vec<Option<ExceptionType>> {
        r.operations.iter().map(|o| o.blocking_reason).collect()
    }

    fn exceptions(r: &SchedulingResult) -> Vec<(ExceptionType, Option<i64>)> {
        r.exceptions
            .iter()
            .map(|e| (e.exception_type, e.timestamp_s.map(|t| t.0)))
            .collect()
    }

    #[test]
    fn backward_run_starts_when_the_next_shift_opens() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 2), (3, 5)]);
        b.config(Direction::Backward, MaterialConstraintMode::Off, 5);
        let mut op = fixed("cut", 1, &machine, 1);
        op.base_setup_seconds = 2;
        b.order("parts", 5, [op]);
        let s = b.build();
        let r = schedule(&s)?;
        crate::verify_schedule(&s, &r)?;
        assert_eq!(r.bookings[1].start_s, SchedTime(3));
        assert_eq!(times(&r), [(Some(0), Some(4))]);
        Ok(())
    }

    #[test]
    fn phases_split_only_when_interruptible() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(1, 3), (5, 9), (12, 18)]);
        let mut op = fixed("cut", 10, &machine, 4);
        op.base_setup_seconds = 3;
        op.setup_interruptible = true;
        op.requirements[0].line_number = 7;
        let order = b.order("parts", 18, [op]);
        let mut s = b.build();
        let booking = |phase, start, end| ResourceBooking {
            op_key: op_key(&order, "cut"),
            req_line_number: 7,
            target: LoadTarget::Resource(ExtKey("machine".into())),
            phase,
            quantity: 1,
            start_s: SchedTime(start),
            end_s: SchedTime(end),
        };
        let r = schedule(&s)?;
        assert_eq!(
            r.bookings,
            [
                booking(Setup, 1, 3),
                booking(Setup, 5, 6),
                booking(Run, 6, 9),
                booking(Run, 12, 13)
            ]
        );
        assert_eq!(times(&r), [(Some(1), Some(13))]);
        let op = &mut s.orders[0].operations[0];
        op.setup_interruptible = false;
        op.run_interruptible = false;
        let r = schedule(&s)?;
        assert_eq!(r.bookings, [booking(Setup, 5, 8), booking(Run, 12, 16)]);
        s.config.direction = Direction::Backward;
        assert_eq!(
            schedule(&s)?.bookings,
            [booking(Setup, 6, 9), booking(Run, 12, 16)]
        );
        Ok(())
    }

    #[test]
    fn specific_rate_uses_efficiency_even_when_blocked() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 10)]);
        let mut op = operation(
            "cut",
            1,
            machine,
            RunDuration::RatePerHour(Decimal::from(700)),
        );
        op.material_status = MaterialStatus::UnknownBlocked;
        op.base_setup_seconds = 1;
        let order = b.order("parts", 10, [op]);
        let mut s = b.build();
        s.resources[0].efficiency_factor = Decimal::from(2);
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(0), Some(4))]);
        s.config.material_mode = MaterialConstraintMode::On;
        let r = schedule(&s)?;
        assert_eq!(
            r.operations,
            [ScheduledOperation {
                op_key: op_key(&order, "cut"),
                scheduled_start_s: None,
                scheduled_end_s: None,
                setup_seconds: 1,
                run_seconds: 3,
                tardiness_seconds: 0,
                status: OperationScheduleStatus::Unscheduled,
                blocking_reason: Some(ExceptionType::MaterialUnavailable),
            }]
        );
        assert!(r.bookings.is_empty());
        Ok(())
    }

    #[test]
    fn duplicate_pool_member_cannot_hide_overload() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("open", &[(0, 1)]);
        let member = b.resource("saw", &cal);
        let pool = b.pool("shop", std::slice::from_ref(&member));
        b.bucket("all", 0, 1);
        for (order, op) in [("a", "x"), ("b", "y")] {
            b.order(order, 1, [fixed(op, 1, &pool, 1)]);
        }
        let s = b.build();
        // Inject the duplicate after validation to exercise CRP's own accounting.
        let mut group = s.resource_groups[0].clone();
        group.member_resource_ids.push(member);
        let mut view = crate::validate::validate(&s)?;
        view.resource_groups.insert(group.id.clone(), &group);
        let r = super::schedule(&s, &view)?;
        assert_eq!(
            (r.load_buckets[0].capacity_seconds, r.exceptions.len()),
            (1, 1)
        );
        assert_eq!(exceptions(&r), [(ExceptionType::CapacityOverload, Some(0))]);
        Ok(())
    }

    #[test]
    fn pool_never_switches_members_during_or_between_phases() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let early = b.calendar("early", &[(0, 4)]);
        let late = b.calendar("late", &[(4, 8)]);
        let a = b.resource("a", &early);
        let z = b.resource("z", &late);
        let pool = b.pool("shop", &[a, z]);
        let mut contiguous = fixed("cut", 1, &pool, 6);
        contiguous.run_interruptible = false;
        let mut setup = fixed("press", 1, &pool, 3);
        setup.base_setup_seconds = 3;
        b.order("one", 8, [contiguous]);
        b.order("two", 8, [fixed("drill", 1, &pool, 6)]);
        b.order("three", 8, [setup]);
        let r = schedule(&b.build())?;
        assert_eq!(causes(&r), [Some(ExceptionType::UnschedulableWindow); 3]);
        assert!(
            r.operations
                .iter()
                .all(|op| op.status == OperationScheduleStatus::Unscheduled)
        );
        assert!(r.bookings.is_empty());
        Ok(())
    }

    #[test]
    fn pool_skips_a_member_that_cannot_hold_the_run() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let short = b.calendar("short", &[(0, 4)]);
        let long = b.calendar("long", &[(0, 10)]);
        let a = b.resource("a", &short);
        let z = b.resource("z", &long);
        let pool = b.pool("shop", &[a, z]);
        b.order("batch", 10, [fixed("cut", 1, &pool, 6)]);
        let r = schedule(&b.build())?;
        assert_eq!(r.bookings.len(), 1);
        assert_eq!((r.bookings[0].start_s.0, r.bookings[0].end_s.0), (0, 6));
        Ok(())
    }

    #[test]
    fn pool_uses_winning_efficiency_and_sums_member_capacity() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let first = b.calendar("early", &[(0, 4)]);
        let second = b.calendar("late", &[(3, 7)]);
        let a = b.resource("a", &first);
        let z = b.resource("z", &second);
        let y = b.resource("y", &second);
        let pool = b.pool("shop", &[z, a, y]);
        let mut op = operation(
            "press",
            1,
            pool,
            RunDuration::RatePerHour(Decimal::from(600)),
        );
        op.run_interruptible = false;
        b.order("batch", 7, [op]);
        let bucket_id = b.bucket("all", 0, 7);
        let mut s = b.build();
        s.resources[0].efficiency_factor = Decimal::from(3);
        let r = schedule(&s)?;
        let target = LoadTarget::Pool {
            group_id: ExtKey("shop".into()),
            required_capabilities: vec![],
        };
        assert_eq!(r.bookings.len(), 1);
        assert_eq!(r.bookings[0].target, target);
        assert_eq!(times(&r), [(Some(0), Some(2))]);
        assert_eq!(r.operations[0].run_seconds, 2);
        assert_eq!(
            r.load_buckets,
            [ResourceLoadBucket {
                target,
                bucket_id,
                bucket_start_s: SchedTime(0),
                bucket_end_s: SchedTime(7),
                capacity_seconds: 12,
                load_seconds: 2,
            }]
        );
        Ok(())
    }

    #[test]
    fn pool_prefers_an_earlier_finish_to_an_earlier_start() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let early = b.calendar("early", &[(0, 10)]);
        let late = b.calendar("late", &[(2, 8)]);
        let a = b.resource("a", &early);
        let z = b.resource("z", &late);
        let pool = b.pool("shop", &[a, z]);
        b.order(
            "parts",
            10,
            [operation(
                "cut",
                1,
                pool,
                RunDuration::RatePerHour(Decimal::from(600)),
            )],
        );
        let mut s = b.build();
        s.resources[1].efficiency_factor = Decimal::from(2);
        // a would finish at 6. z starts two seconds later and finishes at 5.
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(2), Some(5))]);
        assert_eq!(r.operations[0].run_seconds, 3);
        s.config.direction = Direction::Backward;
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(5), Some(8))]);
        assert_eq!(r.operations[0].run_seconds, 3);
        Ok(())
    }

    #[test]
    fn pool_breaks_finish_ties_by_start_then_durable_key() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let late = b.calendar("late", &[(3, 6)]);
        let first = b.calendar("first", &[(0, 2), (5, 6)]);
        let second = b.calendar("second", &[(0, 1), (4, 6)]);
        let a = b.resource("a", &late);
        let x = b.resource("x", &first);
        let z = b.resource("z", &second);
        let pool = b.pool("shop", &[a, x, z]);
        b.order("parts", 6, [fixed("cut", 1, &pool, 3)]);
        let mut s = b.build();
        s.resources[2].durable_key = "b".into();
        // All finish at 6. Both x and z start at 0, and z has the smaller key.
        let r = schedule(&s)?;
        let segments: Vec<_> = r
            .bookings
            .iter()
            .map(|b| (b.start_s.0, b.end_s.0))
            .collect();
        assert_eq!(segments, [(0, 1), (4, 6)]);
        s.resource_groups[0].member_resource_ids.reverse();
        assert_eq!(schedule(&s)?, r);
        Ok(())
    }

    #[test]
    fn pool_baseline_checks_all_members_and_backward_keeps_forward_choice() -> Result<(), SchedError>
    {
        let (mut b, machine) = shop(&[(0, 12)]);
        let early = b.calendar("early", &[(0, 6)]);
        let late = b.calendar("late", &[(4, 12)]);
        let a = b.resource("a", &early);
        let z = b.resource("z", &late);
        let pool = b.pool("shop", &[z, a]);
        b.order(
            "parts",
            12,
            [fixed("cut", 1, &machine, 3), fixed("pack", 2, &pool, 2)],
        );
        let mut s = b.build();
        assert_eq!(
            times(&schedule(&s)?),
            [(Some(0), Some(3)), (Some(3), Some(5))]
        );
        s.config.direction = Direction::Backward;
        assert_eq!(
            times(&schedule(&s)?),
            [(Some(1), Some(4)), (Some(4), Some(6))]
        );

        // Only z fits after cut, but a can pack from 2 to 6 in the baseline.
        // Cut finishes at 3, one second after pack's latest start.
        s.orders[0].operations[1].run_duration = RunDuration::FixedSeconds(4);
        s.orders[0].due_s = SchedTime(6);
        for direction in [Direction::Forward, Direction::Backward] {
            s.config.direction = direction;
            let r = schedule(&s)?;
            assert_eq!(times(&r), [(Some(0), Some(3)), (Some(4), Some(8))]);
            assert_eq!(r.operations[0].tardiness_seconds, 1);
            assert_eq!(r.operations[1].tardiness_seconds, 2);
            assert_eq!(causes(&r), [Some(ExceptionType::InsufficientLeadTime); 2]);
        }
        Ok(())
    }

    #[test]
    fn pool_baseline_uses_run_seconds_per_member() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Backward, MaterialConstraintMode::On, 13);
        let open = b.calendar("open", &[(0, 13)]);
        let early = b.calendar("early", &[(0, 7)]);
        let slow = b.resource("a", &open);
        let fast = b.resource("z", &early);
        let machine = ResourceSelector::Specific(slow.clone());
        let pool = b.pool("shop", &[slow, fast]);
        let mut pack = operation(
            "pack",
            2,
            pool,
            RunDuration::RatePerHour(Decimal::from(600)),
        );
        pack.material_status = MaterialStatus::ReadyAt(SchedTime(7));
        b.order("parts", 8, [fixed("cut", 1, &machine, 1), pack]);
        let mut s = b.build();
        s.resources[1].efficiency_factor = Decimal::from(2);
        // At 600 per hour a needs [2, 8). At twice the rate z needs [4, 7),
        // so cut can finish at 4. Only a is open when material arrives at 7.
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(3), Some(4)), (Some(7), Some(13))]);
        assert_eq!(r.operations[1].run_seconds, 6);
        Ok(())
    }

    #[test]
    fn pool_material_free_pass_chooses_its_own_member() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::On, 12);
        let early = b.calendar("early", &[(0, 4)]);
        let late = b.calendar("late", &[(4, 12)]);
        let a = b.resource("a", &early);
        let z = b.resource("z", &late);
        let pool = b.pool("shop", &[a, z]);
        let mut op = operation("cut", 1, pool, RunDuration::RatePerHour(Decimal::from(600)));
        op.material_status = MaterialStatus::ReadyAt(SchedTime(4));
        b.order("parts", 3, [op]);
        let mut s = b.build();
        s.resources[0].efficiency_factor = Decimal::from(2);
        // Without the wait, a finishes at 3. With the wait, only z fits.
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(4), Some(10))]);
        assert_eq!(r.operations[0].run_seconds, 6);
        assert_eq!(causes(&r), [Some(ExceptionType::MaterialDelayed)]);
        Ok(())
    }

    #[test]
    fn scheduled_pool_skips_closed_member_duration() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let open = b.calendar("open", &[(0, 2)]);
        let closed = b.calendar("closed", &[]);
        let a = b.resource("a", &open);
        let b_id = b.resource("b", &closed);
        let pool = b.pool("shop", &[a, b_id]);
        let op = operation(
            "cut",
            1,
            pool,
            RunDuration::RatePerHour(Decimal::from(3600)),
        );
        b.order("parts", 2, [op]);
        let mut s = b.build();
        s.resources[1].efficiency_factor = Decimal::MAX;
        // A closed member is irrelevant even when its durable key sorts first.
        for key in ["b", "0"] {
            s.resources[1].durable_key = key.into();
            let r = schedule(&s)?;
            assert_eq!(times(&r), [(Some(0), Some(1))]);
            assert_eq!(r.operations[0].run_seconds, 1);
        }
        s.resources[1].calendar_id = open;
        assert!(matches!(schedule(&s), Err(e) if e.is_invalid_duration()));
        Ok(())
    }

    #[test]
    fn closed_pool_computes_only_the_first_member_duration() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let closed = b.calendar("closed", &[]);
        let a = b.resource("a", &closed);
        let b_id = b.resource("b", &closed);
        let pool = b.pool("shop", &[b_id, a]);
        let mut op = operation("cut", 1, pool, RunDuration::RatePerHour(Decimal::new(1, 6)));
        op.remaining_qty = Decimal::from(1_000_000);
        b.order("parts", 2, [op]);
        let mut s = b.build();
        s.orders[0].quantity = Decimal::from(1_000_000);
        s.resources[1].efficiency_factor = Decimal::new(1, 4);
        let r = schedule(&s)?;
        assert_eq!(r.operations[0].status, OperationScheduleStatus::Unscheduled);
        assert_eq!(causes(&r), [Some(ExceptionType::NoQualifiedResource)]);
        assert_eq!(r.operations[0].run_seconds, 3_600_000_000_000_000);
        // The slower member's duration exceeds u64 when it must be reported.
        s.resources[1].durable_key = "0".into();
        assert!(matches!(schedule(&s), Err(e) if e.is_invalid_duration()));
        Ok(())
    }

    #[test]
    fn unscheduled_pool_uses_first_durable_key_even_if_closed() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let short = b.calendar("short", &[(0, 1)]);
        let closed = b.calendar("closed", &[]);
        let x = b.resource("x", &short);
        let z = b.resource("z", &closed);
        let pool = b.pool("shop", &[x, z]);
        b.order(
            "parts",
            6,
            [operation(
                "cut",
                1,
                pool,
                RunDuration::RatePerHour(Decimal::from(600)),
            )],
        );
        let mut s = b.build();
        s.resources[1].durable_key = "a".into();
        s.resources[1].efficiency_factor = Decimal::from(2);
        let r = schedule(&s)?;
        assert_eq!(causes(&r), [Some(ExceptionType::UnschedulableWindow)]);
        assert_eq!(r.operations[0].run_seconds, 3);
        s.calendars[0].intervals.clear();
        let r = schedule(&s)?;
        assert_eq!(causes(&r), [Some(ExceptionType::NoQualifiedResource)]);
        assert_eq!(r.operations[0].run_seconds, 3);
        s.resource_groups[0].member_resource_ids.clear();
        let r = schedule(&s)?;
        assert_eq!(causes(&r), [Some(ExceptionType::NoQualifiedResource)]);
        assert_eq!(r.operations[0].run_seconds, 6);
        Ok(())
    }

    #[test]
    fn zero_work_pool_needs_open_time_without_snapping_to_it() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let shifts = b.calendar("late", &[(4, 8)]);
        let a = b.resource("a", &shifts);
        let pool = b.pool("shop", &[a]);
        b.order("parts", 8, [fixed("check", 1, &pool, 0)]);
        let mut s = b.build();
        assert_eq!(times(&schedule(&s)?), [(Some(0), Some(0))]);
        s.calendars[0].intervals.clear();
        assert_eq!(
            causes(&schedule(&s)?),
            [Some(ExceptionType::NoQualifiedResource)]
        );
        Ok(())
    }

    #[test]
    fn wall_lag_moves_on_time_chain_and_preserves_late_chain() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 20)]);
        let mut cut = fixed("cut", 10, &machine, 2);
        cut.wait_seconds = 1;
        cut.move_seconds = 2;
        let mut pack = fixed("pack", 20, &machine, 3);
        pack.queue_seconds = 1;
        b.order("parts", 15, [pack, cut]);
        let mut s = b.build();
        let forward = [(Some(0), Some(2)), (Some(6), Some(9))];
        assert_eq!(times(&schedule(&s)?), forward);
        s.config.direction = Direction::Backward;
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(6), Some(8)), (Some(12), Some(15))]);
        assert!(r.exceptions.is_empty());
        s.orders[0].due_s = SchedTime(5);
        let r = schedule(&s)?;
        assert_eq!(times(&r), forward);
        // The successor's latest start is 2, too early to invert a lag of 4.
        assert_eq!(r.operations[0].tardiness_seconds, 2);
        assert_eq!(r.operations[1].tardiness_seconds, 4);
        assert_eq!(
            exceptions(&r),
            [
                (ExceptionType::InsufficientLeadTime, Some(2)),
                (ExceptionType::InsufficientLeadTime, Some(9)),
                (ExceptionType::LateFinish, Some(9)),
            ]
        );
        Ok(())
    }

    #[test]
    fn working_day_lag_uses_cutoff_and_strict_inverse() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 30)]);
        let table = b.site_day_table("days", &[(0, 8, 2), (12, 20, 14), (22, 30, 24)]);
        let a = b.order("parts", 30, [fixed("cut", 1, &machine, 3)]);
        let z = b.order("sale", 28, [fixed("pack", 1, &machine, 2)]);
        b.edge(
            op_key(&a, "cut"),
            op_key(&z, "pack"),
            EdgeLag::WorkingDays {
                site_day_table_id: table,
                days: 1,
            },
        );
        let mut s = b.build();
        assert_eq!(
            times(&schedule(&s)?),
            [(Some(0), Some(3)), (Some(14), Some(16))]
        );
        s.config.direction = Direction::Backward;
        assert_eq!(
            times(&schedule(&s)?),
            [(Some(18), Some(21)), (Some(26), Some(28))]
        );
        s.site_day_tables[0].working_days.truncate(1);
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(27), Some(30)), (None, None)]);
        assert_eq!(causes(&r), [None, Some(ExceptionType::UnschedulableWindow)]);
        Ok(())
    }

    #[test]
    fn material_delay_and_predecessor_tie_use_unconstrained_chain() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 20)]);
        let mut cut = fixed("cut", 1, &machine, 2);
        cut.material_status = MaterialStatus::ReadyAt(SchedTime(6));
        let mut pack = fixed("pack", 2, &machine, 3);
        pack.material_status = MaterialStatus::ReadyAt(SchedTime(8));
        let order = b.order("parts", 7, [cut, pack]);
        let mut s = b.build();
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(0), Some(2)), (Some(2), Some(5))]);
        assert!(r.exceptions.is_empty());
        s.config.material_mode = MaterialConstraintMode::On;
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(6), Some(8)), (Some(8), Some(11))]);
        assert_eq!(
            causes(&r),
            [
                Some(ExceptionType::MaterialDelayed),
                Some(ExceptionType::PredecessorDelayed)
            ]
        );
        assert_eq!(r.operations[0].tardiness_seconds, 4);
        assert_eq!(r.operations[1].tardiness_seconds, 4);
        assert_eq!(
            exceptions(&r),
            [
                (ExceptionType::MaterialDelayed, Some(8)),
                (ExceptionType::PredecessorDelayed, Some(11)),
                (ExceptionType::LateFinish, Some(11)),
            ]
        );
        assert_eq!(r.exceptions[2].op_key, Some(op_key(&order, "pack")));
        assert!(
            r.exceptions
                .iter()
                .all(|e| e.order_ref.as_ref() == Some(&order) && e.target.is_none())
        );
        Ok(())
    }

    #[test]
    fn backward_move_preserves_on_time_predecessor_and_material_delay() -> Result<(), SchedError> {
        let (mut builder, machine) = shop(&[(0, 13)]);
        builder.config(Direction::Forward, MaterialConstraintMode::On, 13);
        let mut b = fixed("b", 2, &machine, 5);
        b.material_status = MaterialStatus::ReadyAt(SchedTime(8));
        let order = builder.order("parts", 10, [fixed("a", 1, &machine, 2), b]);
        let mut s = builder.build();
        for (direction, first) in [(Direction::Forward, (0, 2)), (Direction::Backward, (3, 5))] {
            s.config.direction = direction;
            let r = schedule(&s)?;
            crate::verify_schedule(&s, &r)?;
            let outcomes: Vec<_> = r
                .operations
                .iter()
                .map(|op| {
                    (
                        op.scheduled_start_s
                            .zip(op.scheduled_end_s)
                            .map(|(start, end)| (start.0, end.0)),
                        op.tardiness_seconds,
                        op.blocking_reason,
                    )
                })
                .collect();
            assert_eq!(
                outcomes,
                [
                    (Some(first), 0, None),
                    (Some((8, 13)), 3, Some(ExceptionType::MaterialDelayed)),
                ]
            );
            assert_eq!(
                exceptions(&r),
                [
                    (ExceptionType::MaterialDelayed, Some(13)),
                    (ExceptionType::LateFinish, Some(13)),
                ]
            );
            for e in &r.exceptions {
                assert_eq!(e.op_key, Some(op_key(&order, "b")));
                assert_eq!(e.order_ref.as_ref(), Some(&order));
                assert_eq!(e.target, None);
            }
        }
        Ok(())
    }

    #[test]
    fn backward_material_cause_uses_forward_predecessor_end() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 20)]);
        b.config(Direction::Backward, MaterialConstraintMode::On, 20);
        let mut pack = fixed("pack", 1, &machine, 3);
        pack.material_status = MaterialStatus::ReadyAt(SchedTime(8));
        let a = b.order("parts", 15, [fixed("cut", 1, &machine, 2)]);
        let z = b.order("sale", 7, [pack]);
        b.edge(
            op_key(&a, "cut"),
            op_key(&z, "pack"),
            EdgeLag::WallSeconds(1),
        );
        let r = schedule(&b.build())?;
        // Pack's latest start is 4, so cut must finish by 3 after inverting the lag.
        assert_eq!(times(&r), [(Some(1), Some(3)), (Some(8), Some(11))]);
        assert_eq!(causes(&r), [None, Some(ExceptionType::MaterialDelayed)]);
        assert_eq!(r.operations[0].tardiness_seconds, 0);
        assert_eq!(r.operations[1].tardiness_seconds, 4);
        assert_eq!(
            exceptions(&r),
            [
                (ExceptionType::MaterialDelayed, Some(11)),
                (ExceptionType::LateFinish, Some(11))
            ]
        );
        Ok(())
    }

    #[test]
    fn blocked_chain_respects_reason_priority_and_overdue_start() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::On, 10);
        let empty = b.pool("empty", &[]);
        let mut first = fixed("cut", 1, &empty, 2);
        first.material_status = MaterialStatus::UnknownBlocked;
        first.prior_planned_start_s = Some(SchedTime(-3));
        let mut next = fixed("pack", 2, &empty, 1);
        next.material_status = MaterialStatus::UnknownBlocked;
        let order = b.order("parts", 8, [first, next]);
        b.order("sale", 10, [fixed("ship", 1, &empty, 11)]);
        let r = schedule(&b.build())?;
        assert_eq!(
            causes(&r),
            [
                Some(ExceptionType::MaterialUnavailable),
                Some(ExceptionType::PredecessorUnscheduled),
                Some(ExceptionType::NoQualifiedResource),
            ]
        );
        assert_eq!(
            exceptions(&r),
            [
                (ExceptionType::OverdueStart, Some(-3)),
                (ExceptionType::MaterialUnavailable, None),
                (ExceptionType::PredecessorUnscheduled, None),
                (ExceptionType::NoQualifiedResource, None),
            ]
        );
        assert_eq!(r.exceptions[0].op_key, Some(op_key(&order, "cut")));
        assert_eq!(
            r.exceptions[3].target,
            Some(LoadTarget::Pool {
                group_id: ExtKey("empty".into()),
                required_capabilities: vec![],
            })
        );
        assert!(r.bookings.is_empty());
        Ok(())
    }

    #[test]
    fn horizon_failure_is_local_to_the_dependency_chain() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 8)]);
        b.config(Direction::Forward, MaterialConstraintMode::Off, 8);
        let mut cut = fixed("cut", 1, &machine, 7);
        cut.base_setup_seconds = 2;
        b.order("parts", 8, [cut, fixed("pack", 2, &machine, 1)]);
        b.order("sale", 8, [fixed("ship", 1, &machine, 3)]);
        let r = schedule(&b.build())?;
        assert_eq!(times(&r), [(None, None), (None, None), (Some(0), Some(3))]);
        assert_eq!(
            causes(&r),
            [
                Some(ExceptionType::UnschedulableWindow),
                Some(ExceptionType::PredecessorUnscheduled),
                None
            ]
        );
        assert_eq!(r.bookings.len(), 1);
        assert_eq!(r.bookings[0].op_key.op_id.0, "ship");
        Ok(())
    }

    #[test]
    fn backward_keeps_zero_work_at_horizon_when_due_later() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 10)]);
        b.config(Direction::Backward, MaterialConstraintMode::Off, 10);
        b.order(
            "parts",
            20,
            [
                fixed("cut", 1, &machine, 3),
                fixed("inspect", 2, &machine, 0),
            ],
        );
        let s = b.build();
        let r = schedule(&s)?;
        crate::verify_schedule(&s, &r)?;
        assert_eq!(times(&r), [(Some(7), Some(10)), (Some(10), Some(10))]);
        assert_eq!(r.operations[1].status, OperationScheduleStatus::Scheduled);
        assert_eq!(r.bookings.len(), 1);
        assert_eq!(r.bookings[0].op_key, r.operations[0].op_key);
        assert!(r.exceptions.is_empty());
        Ok(())
    }

    #[test]
    fn zero_work_keeps_exact_bounds_without_bookings() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[]);
        b.config(Direction::Forward, MaterialConstraintMode::Off, 10);
        let order = b.order("parts", 10, [fixed("check", 1, &machine, 0)]);
        let mut s = b.build();
        s.orders[0].earliest_start_s = Some(SchedTime(3));
        let expected = |t| SchedulingResult {
            operations: vec![ScheduledOperation {
                op_key: op_key(&order, "check"),
                scheduled_start_s: Some(SchedTime(t)),
                scheduled_end_s: Some(SchedTime(t)),
                setup_seconds: 0,
                run_seconds: 0,
                tardiness_seconds: 0,
                status: OperationScheduleStatus::Scheduled,
                blocking_reason: None,
            }],
            bookings: vec![],
            load_buckets: vec![],
            exceptions: vec![],
        };
        assert_eq!(schedule(&s)?, expected(3));
        s.config.direction = Direction::Backward;
        assert_eq!(schedule(&s)?, expected(10));
        s.orders[0].due_s = SchedTime(11);
        assert_eq!(schedule(&s)?, expected(10));
        s.config.direction = Direction::Forward;
        s.orders[0].earliest_start_s = Some(SchedTime(11));
        assert_eq!(
            causes(&schedule(&s)?),
            [Some(ExceptionType::UnschedulableWindow)]
        );
        Ok(())
    }

    #[test]
    fn backward_zero_work_at_horizon_preserves_lag_and_material_block() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 10)]);
        b.config(Direction::Backward, MaterialConstraintMode::On, 10);
        let parts = b.order("parts", 10, [fixed("cut", 1, &machine, 2)]);
        let mut pack = fixed("pack", 2, &machine, 1);
        pack.material_status = MaterialStatus::UnknownBlocked;
        let sale = b.order("sale", 12, [fixed("check", 1, &machine, 0), pack]);
        b.edge(
            op_key(&parts, "cut"),
            op_key(&sale, "check"),
            EdgeLag::WallSeconds(8),
        );
        let s = b.build();
        let r = schedule(&s)?;
        crate::verify_schedule(&s, &r)?;
        // Check stays at 10, so the eight-second lag requires cut to finish at 2.
        assert_eq!(
            times(&r),
            [(Some(0), Some(2)), (Some(10), Some(10)), (None, None)]
        );
        assert_eq!(
            causes(&r),
            [None, None, Some(ExceptionType::MaterialUnavailable)]
        );
        assert_eq!(exceptions(&r), [(ExceptionType::MaterialUnavailable, None)]);
        assert_eq!(r.exceptions[0].op_key, Some(op_key(&sale, "pack")));
        assert_eq!(r.operations[0].tardiness_seconds, 0);
        Ok(())
    }

    #[test]
    fn overlapping_buckets_clip_bookings_and_report_each_overload() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let shifts = b.calendar("shifts", &[(1, 9)]);
        let a = b.resource("saw", &shifts);
        let z = b.resource("spare", &shifts);
        let pool = b.pool("shop", &[a, z]);
        for (order, name) in [("one", "a"), ("two", "b"), ("three", "c")] {
            b.order(order, 10, [fixed(name, 1, &pool, 5)]);
        }
        b.bucket("outside", 6, 10);
        b.bucket("tail", 4, 9);
        b.bucket("wide", 0, 6);
        b.bucket("first", 0, 3);
        let r = schedule(&b.build())?;
        let rows: Vec<_> = r
            .load_buckets
            .iter()
            .map(|b| (b.bucket_id.0.as_str(), b.load_seconds, b.capacity_seconds))
            .collect();
        assert_eq!(rows, [("first", 6, 4), ("wide", 15, 10), ("tail", 6, 10)]);
        assert_eq!(
            exceptions(&r),
            [
                (ExceptionType::CapacityOverload, Some(0)),
                (ExceptionType::CapacityOverload, Some(0))
            ]
        );
        for e in &r.exceptions {
            assert_eq!(
                e.target,
                Some(LoadTarget::Pool {
                    group_id: ExtKey("shop".into()),
                    required_capabilities: vec![],
                })
            );
            assert_eq!((e.op_key.as_ref(), e.order_ref.as_ref()), (None, None));
        }
        Ok(())
    }

    #[test]
    fn canonical_vectors_ignore_input_and_external_key_order() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let shifts = b.calendar("shifts", &[(0, 10)]);
        let a = b.resource("a", &shifts);
        let z = b.resource("z", &shifts);
        let pool = b.pool("pool", &[a.clone(), z.clone()]);
        b.bucket("all", 0, 10);
        let mut first = fixed("start", 10, &ResourceSelector::Specific(a.clone()), 1);
        first.prior_planned_start_s = Some(SchedTime(-5));
        let end = fixed("end", 20, &pool, 1);
        let parts = b.order("A", 10, [end, first]);
        let mut finish = fixed("finish", 1, &ResourceSelector::Specific(z.clone()), 2);
        finish.prior_planned_start_s = Some(SchedTime(-2));
        let goods = b.order("Z", 10, [finish]);
        b.edge(
            op_key(&parts, "end"),
            op_key(&goods, "finish"),
            EdgeLag::WallSeconds(0),
        );
        let mut s = b.build();
        s.orders[0].durable_key = "ZZ".into();
        s.orders[1].durable_key = "AA".into();
        s.resources[0].durable_key = "zz".into();
        s.resources[1].durable_key = "aa".into();
        let r = schedule(&s)?;
        let ops: Vec<_> = r
            .operations
            .iter()
            .map(|o| o.op_key.op_id.0.as_str())
            .collect();
        let bookings: Vec<_> = r
            .bookings
            .iter()
            .map(|b| b.op_key.op_id.0.as_str())
            .collect();
        assert_eq!(ops, ["finish", "start", "end"]);
        assert_eq!(bookings, ["finish", "start", "end"]);
        assert_eq!(r.load_buckets.len(), 3);
        assert_eq!(r.load_buckets[0].target, LoadTarget::Resource(z));
        assert_eq!(r.load_buckets[1].target, LoadTarget::Resource(a));
        assert!(matches!(r.load_buckets[2].target, LoadTarget::Pool { .. }));
        assert_eq!(
            exceptions(&r),
            [
                (ExceptionType::OverdueStart, Some(-2)),
                (ExceptionType::OverdueStart, Some(-5))
            ]
        );
        s.orders[0].operations.reverse();
        s.orders.reverse();
        s.resources.reverse();
        s.resource_groups[0].member_resource_ids.reverse();
        assert_eq!(schedule(&s)?, r);
        Ok(())
    }

    #[test]
    fn checked_capacity_and_full_range_tardiness() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("open", &[(0, i64::MAX)]);
        let a = b.resource("a", &cal);
        let second = b.resource("second", &cal);
        let third = b.resource("third", &cal);
        let pool = b.pool("shop", &[a.clone(), second, third]);
        let machine = ResourceSelector::Specific(a);
        b.config(Direction::Forward, MaterialConstraintMode::Off, i64::MAX);
        b.order(
            "parts",
            i64::MIN,
            [fixed("cut", 1, &machine, i64::MAX.unsigned_abs())],
        );
        b.bucket("all", 0, i64::MAX);
        let mut s = b.build();
        assert_eq!(schedule(&s)?.operations[0].tardiness_seconds, u64::MAX);
        s.orders[0].operations[0].requirements[0].selector = pool;
        assert!(matches!(schedule(&s),Err(e) if e.is_invalid_duration()));
        Ok(())
    }

    fn frozen(start: i64, end: i64) -> SchedOperation {
        let id = ExtKey("machine".into());
        let mut op = fixed("pin", 2, &ResourceSelector::Specific(id.clone()), 1);
        op.pin = Some(crate::PinnedState::FrozenSchedule {
            start_s: SchedTime(start),
            end_s: SchedTime(end),
            bookings: vec![crate::PinnedBooking {
                req_line_number: 1,
                resource_id: id,
                phase: Run,
                quantity: 1,
                start_s: SchedTime(start),
                end_s: SchedTime(end),
            }],
        });
        op
    }

    #[test]
    fn late_final_pin_delays_successor_in_both_directions() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 20)]);
        let mut pin = frozen(1, 10);
        pin.prior_planned_start_s = Some(SchedTime(-1));
        let p = b.order("P", 5, [pin]);
        let s = b.order("S", 11, [fixed("pack", 1, &machine, 2)]);
        b.edge(
            op_key(&p, "pin"),
            op_key(&s, "pack"),
            EdgeLag::WallSeconds(0),
        );
        let mut snapshot = b.build();
        for direction in [Direction::Forward, Direction::Backward] {
            snapshot.config.direction = direction;
            let r = schedule(&snapshot)?;
            assert_eq!(times(&r), [(Some(1), Some(10)), (Some(10), Some(12))]);
            // P's deadline is min(5, 11 - 2). Without its delay S would finish at 7.
            let outcomes: Vec<_> = r
                .operations
                .iter()
                .map(|op| (op.status, op.tardiness_seconds, op.blocking_reason))
                .collect();
            assert_eq!(
                outcomes,
                [
                    (
                        OperationScheduleStatus::Pinned,
                        5,
                        Some(ExceptionType::PinnedLate)
                    ),
                    (
                        OperationScheduleStatus::Scheduled,
                        1,
                        Some(ExceptionType::PredecessorDelayed)
                    ),
                ]
            );
            assert_eq!(
                exceptions(&r),
                [
                    (ExceptionType::PredecessorDelayed, Some(12)),
                    (ExceptionType::PinnedLate, Some(10)),
                    (ExceptionType::LateFinish, Some(10)),
                    (ExceptionType::LateFinish, Some(12)),
                ]
            );
            for e in &r.exceptions[1..3] {
                assert_eq!(e.op_key, Some(op_key(&p, "pin")));
                assert_eq!(e.order_ref.as_ref(), Some(&p));
                assert_eq!(e.target, None);
            }
        }
        Ok(())
    }

    #[test]
    fn successor_late_even_with_on_time_pin() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 20)]);
        let p = b.order("P", 5, [frozen(1, 5)]);
        let s = b.order("S", 11, [fixed("pack", 1, &machine, 2)]);
        b.edge(
            op_key(&p, "pin"),
            op_key(&s, "pack"),
            EdgeLag::WallSeconds(0),
        );
        let mut snapshot = b.build();
        snapshot.orders[1].earliest_start_s = Some(SchedTime(10));
        let r = schedule(&snapshot)?;
        assert_eq!(times(&r), [(Some(1), Some(5)), (Some(10), Some(12))]);
        assert_eq!(
            causes(&r),
            [None, Some(ExceptionType::InsufficientLeadTime)]
        );
        assert_eq!(r.operations[1].tardiness_seconds, 1);
        Ok(())
    }

    #[test]
    fn pinned_start_bounds_predecessor_without_moving_pin() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 20)]);
        b.order("parts", 20, [fixed("cut", 1, &machine, 5), frozen(3, 7)]);
        let mut s = b.build();
        for direction in [Direction::Forward, Direction::Backward] {
            s.config.direction = direction;
            let r = schedule(&s)?;
            assert_eq!(times(&r), [(Some(0), Some(5)), (Some(3), Some(7))]);
            assert_eq!(r.operations[0].tardiness_seconds, 2);
            assert_eq!(
                causes(&r),
                [Some(ExceptionType::InsufficientLeadTime), None]
            );
            assert_eq!(
                exceptions(&r),
                [
                    (ExceptionType::InsufficientLeadTime, Some(5)),
                    (ExceptionType::PinnedPrecedenceViolation, Some(3)),
                ]
            );
        }
        s.orders[0].operations[0].run_duration = RunDuration::FixedSeconds(2);
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(1), Some(3)), (Some(3), Some(7))]);
        assert!(r.exceptions.is_empty());
        Ok(())
    }

    #[test]
    fn unscheduled_chain_stops_at_pin() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 20)]);
        b.config(Direction::Forward, MaterialConstraintMode::On, 20);
        let mut cut = fixed("cut", 1, &machine, 2);
        cut.material_status = MaterialStatus::UnknownBlocked;
        b.order(
            "parts",
            20,
            [cut, frozen(3, 7), fixed("pack", 3, &machine, 3)],
        );
        let mut s = b.build();
        for (direction, start, end) in [(Direction::Forward, 7, 10), (Direction::Backward, 17, 20)]
        {
            s.config.direction = direction;
            let r = schedule(&s)?;
            assert_eq!(
                times(&r),
                [(None, None), (Some(3), Some(7)), (Some(start), Some(end))]
            );
            assert_eq!(
                causes(&r),
                [Some(ExceptionType::MaterialUnavailable), None, None]
            );
            assert_eq!(
                exceptions(&r),
                [
                    (ExceptionType::MaterialUnavailable, None),
                    (ExceptionType::PinnedPrecedenceViolation, Some(3)),
                ]
            );
        }
        Ok(())
    }

    #[test]
    fn pinned_pool_load_counts_only_future_member_seconds() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("shift", &[(1, 8)]);
        let machine = b.resource("machine", &cal);
        let spare = b.resource("spare", &cal);
        let mut pin = frozen(-4, 5);
        pin.requirements[0].selector = b.pool("shop", &[spare, machine.clone()]);
        b.order("parts", 10, [pin]);
        b.bucket("past", -8, 0);
        let bucket_id = b.bucket("both", -3, 4);
        let r = schedule(&b.build())?;
        let target = LoadTarget::Resource(machine);
        assert_eq!(r.bookings[0].target, target);
        assert_eq!(r.bookings[0].start_s, SchedTime(-4));
        assert_eq!(r.operations[0].run_seconds, 9);
        assert_eq!(
            r.load_buckets,
            [ResourceLoadBucket {
                target: target.clone(),
                bucket_id,
                bucket_start_s: SchedTime(-3),
                bucket_end_s: SchedTime(4),
                capacity_seconds: 3,
                load_seconds: 4,
            }]
        );
        assert_eq!(
            exceptions(&r),
            [(ExceptionType::CapacityOverload, Some(-3))]
        );
        assert_eq!(r.exceptions[0].target, Some(target));
        Ok(())
    }

    #[test]
    fn finite_report_attributes_wait_and_inherited_delay() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 20)]);
        b.order(
            "parts",
            9,
            [
                frozen(0, 5),
                fixed("cut", 3, &machine, 2),
                fixed("pack", 4, &machine, 2),
            ],
        );
        let mut s = b.build();
        s.config.capacity_mode = crate::CapacityMode::Finite;
        let view = crate::validate::validate(&s)?;
        let mut placements = crate::pin::placements(&view, s.config.horizon_end_s)?;
        let baselines = super::baselines(&view, &s.config, &placements)?;
        // Without contention the chain finishes at 5, 7 and 9.
        for (key, finish) in view.topological_order.iter().zip([5, 7, 9]) {
            assert_eq!(baselines[key].latest_finish_s, SchedTime(finish));
            assert_eq!(baselines[key].cause, None);
        }
        for (key, (start, end, waited)) in view.topological_order[1..]
            .iter()
            .zip([(6, 8, true), (8, 10, false)])
        {
            placements.insert(
                key,
                super::Placement {
                    window: Ok((SchedTime(start), SchedTime(end))),
                    setup_seconds: 0,
                    run_seconds: 2,
                    waited,
                    bookings: vec![ResourceBooking {
                        op_key: key.clone(),
                        req_line_number: 1,
                        target: LoadTarget::Resource(ExtKey("machine".into())),
                        phase: Run,
                        quantity: 1,
                        start_s: SchedTime(start),
                        end_s: SchedTime(end),
                    }],
                },
            );
        }
        let r = super::report(&view, &s.config, placements, &baselines)?;
        assert_eq!(
            causes(&r),
            [
                None,
                Some(ExceptionType::CapacityConstrained),
                Some(ExceptionType::PredecessorDelayed)
            ]
        );
        assert_eq!(
            exceptions(&r),
            [
                (ExceptionType::PredecessorDelayed, Some(10)),
                (ExceptionType::CapacityConstrained, Some(8)),
                (ExceptionType::LateFinish, Some(10)),
            ]
        );
        assert_eq!(r.exceptions[1].target, None);
        Ok(())
    }

    #[test]
    fn unscheduled_duration_error_follows_forward_order() {
        let mut b = SnapshotBuilder::default();
        let closed = b.calendar("closed", &[]);
        let mill = b.resource("mill", &closed);
        let pool = b.pool("shop", &[mill]);
        for name in ["a", "z"] {
            let op = operation(
                "cut",
                1,
                pool.clone(),
                RunDuration::RatePerHour(Decimal::from(2)),
            );
            b.order(name, 10, [op]);
        }
        let mut s = b.build();
        s.orders[0].durable_key = "second".into();
        s.orders[1].durable_key = "first".into();
        // The rate times efficiency overflows for both closed-pool reports.
        s.resources[0].efficiency_factor = Decimal::MAX;
        let err = schedule(&s).expect_err("the first unscheduled duration should overflow");
        assert!(err.is_invalid_duration());
        assert_eq!(
            err.to_string(),
            "invalid duration: first/cut: run duration product exceeds Decimal precision"
        );
    }
}
