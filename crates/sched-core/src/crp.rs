//! Infinite-capacity projection and load aggregation (section 4.3).

use std::collections::BTreeMap;

use rust_decimal::Decimal;

use crate::validate::{Validated, op_sort_key, order_sort_key, target_sort_key};
use crate::{
    BookingPhase, Direction, EdgeLag, ExceptionType, ExtKey, LoadTarget, MaterialConstraintMode,
    MaterialStatus, NodeKey, OpKey, OperationScheduleStatus, ResourceBooking, ResourceLoadBucket,
    ResourceSelector, SchedError, SchedExceptionMessage, SchedOperation, SchedTime, SchedTransfer,
    ScheduleConfig, ScheduledOperation, ScheduledTransfer, SchedulingResult, SchedulingSnapshot,
    SiteWorkingDay, TimeInterval, TransferRef, duration, error, intervals,
    transfer::{self, TransferRoute, Trip},
};

/// Seconds of one week on the wall clock.
pub(crate) const WEEK_S: u32 = 7 * 24 * 3600;

/// Projects the snapshot using the view validated for that same snapshot.
///
/// Always compute forward windows, the material-free baseline and reverse
/// latest times. For backward runs use scheduled successors' actual starts
/// and retain forward windows when targets cannot be met (C1–C7). Clamp
/// missing inverse lags to zero. Emit canonical outcomes, phase bookings,
/// sparse load rows and exceptions with stable reasons (C3–C14).
/// A transfer keeps its forward trip in backward runs.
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
    let mut plans = forward_pass(view, config)?;
    let deadlines = baseline(view, config, &plans);
    if config.direction == Direction::Backward {
        backward_pass(view, &mut plans, &deadlines, config.horizon_end_at);
    }
    let mut placements = BTreeMap::new();
    for (node, plan) in plans {
        let mut bookings = Vec::new();
        let mut delayed_by = None;
        let (window, run_s) = match plan.choice {
            Ok(Choice::Transit(trip, delay)) => {
                delayed_by = delay;
                (Ok((trip.dispatch_at, trip.arrival_at)), 0)
            }
            Ok(Choice::Work(winner, w)) => {
                let NodeKey::Operation(key) = node else {
                    unreachable!("only an operation books work")
                };
                let op = winner.op;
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
                        start_at: segment.start_at,
                        end_at: segment.end_at,
                    }));
                }
                (Ok((w.start_at, w.end_at)), winner.run_s)
            }
            Err((reason, seconds)) => (Err(reason), seconds),
        };
        placements.insert(
            node,
            Placement {
                window,
                run_s,
                bookings,
                waited: false,
                delayed_by,
            },
        );
    }
    report(view, placements, &deadlines)
}

/// Placement outcome in either mode, before lateness is known.
#[derive(Debug)]
pub(crate) struct Placement {
    /// Start and end, or the reason why it is unscheduled (C5, K8).
    ///
    /// A transfer starts at its dispatch and ends at its arrival.
    pub(crate) window: Result<(SchedTime, SchedTime), ExceptionType>,
    /// Reported production work, zero for a transfer (C5).
    pub(crate) run_s: u64,
    /// Phase bookings, empty for zero work and for unscheduled operations.
    pub(crate) bookings: Vec<ResourceBooking>,
    /// Whether busy resources delayed the window, always false in infinite mode (K20).
    pub(crate) waited: bool,
    /// Reason for a delayed dispatch or a shared material wait.
    pub(crate) delayed_by: Option<ExceptionType>,
}

/// Deadline and infinite-capacity cause of one operation or transfer (K20).
#[derive(Debug)]
pub(crate) struct Baseline {
    /// Latest finish from section 4.3 step 3, or the due time of a transfer.
    pub(crate) latest_finish_at: SchedTime,
    /// Cause if the material-constrained infinite finish is late.
    cause: Option<ExceptionType>,
}

/// Computes the Tier 1 deadlines and causes that finite mode also uses (K20).
///
/// Cover every operation and transfer placed by the forward infinite pass.
///
/// # Errors
///
/// Return an error for unrepresentable arithmetic.
pub(crate) fn baselines<'v>(
    view: &'v Validated<'_>,
    config: &ScheduleConfig,
) -> Result<BTreeMap<&'v NodeKey, Baseline>, SchedError> {
    let plans = forward_pass(view, config)?;
    Ok(baseline(view, config, &plans))
}

/// Builds the canonical result of either mode from its placements.
///
/// Add status, lateness, exceptions, load rows and overloads.
/// Late work takes the reason of its baseline. If that baseline has no
/// reason, report a capacity delay when an operation waited and a
/// predecessor delay otherwise.
///
/// # Errors
///
/// Return an error for unrepresentable arithmetic.
pub(crate) fn report(
    view: &Validated<'_>,
    placements: BTreeMap<&NodeKey, Placement>,
    baselines: &BTreeMap<&NodeKey, Baseline>,
) -> Result<SchedulingResult, SchedError> {
    let mut result = SchedulingResult {
        placement_order: Vec::new(),
        sale_times: Vec::new(),
        operations: Vec::with_capacity(view.operations.len()),
        transfers: Vec::with_capacity(view.transfers.len()),
        bookings: Vec::new(),
        load_buckets: Vec::new(),
        exceptions: Vec::new(),
    };
    for (node, placement) in placements {
        let baseline = baselines.get(node);
        let key = match node {
            NodeKey::Operation(key) => key,
            NodeKey::Transfer(id) => {
                report_transfer(view, id, &placement, baseline, &mut result);
                continue;
            }
        };
        let op = view.operations[key];
        let mut outcome = ScheduledOperation {
            op_key: key.clone(),
            scheduled_start_at: None,
            scheduled_end_at: None,
            setup_s: op.base_setup_s,
            run_s: placement.run_s,
            late_s: 0,
            status: OperationScheduleStatus::Unscheduled,
            status_reason: placement.window.err(),
        };
        if let Some(prior) = op.prior_planned_start_at.filter(|t| t.0 < 0) {
            result.exceptions.push(op_exception(
                key,
                ExceptionType::PastDueStart,
                Some(prior),
                None,
            ));
        }
        if let Ok((start, end)) = placement.window {
            outcome.status = OperationScheduleStatus::Scheduled;
            outcome.scheduled_start_at = Some(start);
            outcome.scheduled_end_at = Some(end);
            let due_at = view.orders[&key.order_ref].due_at;
            // After a clock change a later dispatch can arrive earlier. Work
            // can then fit here although its infinite baseline did not.
            let latest_finish_at = baseline.map_or(due_at, |b| b.latest_finish_at);
            if end > latest_finish_at {
                outcome.late_s = end.0.abs_diff(latest_finish_at.0);
                outcome.status_reason = Some(
                    if let Some(reason) = baseline.and_then(|b| b.cause).or(placement.delayed_by) {
                        reason
                    } else if placement.waited {
                        ExceptionType::CapacityConstrained
                    } else {
                        ExceptionType::PredecessorDelayed
                    },
                );
            }
            // Validation chains every adjacent pair of routing lines.
            if end > due_at
                && !view.successors[node].iter().any(|(succ, _)| {
                    succ.as_operation()
                        .is_some_and(|succ| succ.order_ref == key.order_ref)
                })
            {
                result.exceptions.push(op_exception(
                    key,
                    ExceptionType::LateFinish,
                    Some(end),
                    None,
                ));
            }
        }
        if let Some(reason) = outcome.status_reason {
            let target = (reason == ExceptionType::NoQualifiedResource).then(|| primary_target(op));
            result
                .exceptions
                .push(op_exception(key, reason, outcome.scheduled_end_at, target));
        }
        result.operations.push(outcome);
        result.bookings.extend(placement.bookings);
    }
    aggregate_load(view, &mut result)?;
    canonicalize(view, &mut result);
    Ok(result)
}

// Unlike an operation, a transfer counts its lateness from its own due time.
fn report_transfer(
    view: &Validated<'_>,
    id: &TransferRef,
    placement: &Placement,
    baseline: Option<&Baseline>,
    result: &mut SchedulingResult,
) {
    let transfer = view.transfers[id];
    let mut outcome = ScheduledTransfer {
        transfer_ref: id.clone(),
        dispatch_at: None,
        arrival_at: None,
        late_s: 0,
        status: OperationScheduleStatus::Unscheduled,
        status_reason: placement.window.err(),
    };
    let mut report = |exception_type, occur_at| {
        result
            .exceptions
            .push(transfer_exception(id, exception_type, occur_at));
    };
    // MRP plans in days. A transfer planned for the date of the run is not overdue.
    let today = view.local_days.iter().find(|day| day.end_at.0 > 0);
    if let Some(planned) = transfer.planned_dispatch_at
        && today.is_some_and(|day| planned < day.start_at)
    {
        report(ExceptionType::PastDueStart, Some(planned));
    }
    if let Ok((dispatch_at, arrival_at)) = placement.window {
        outcome.status = OperationScheduleStatus::Scheduled;
        outcome.dispatch_at = Some(dispatch_at);
        outcome.arrival_at = Some(arrival_at);
        outcome.status_reason = placement.delayed_by;
        if arrival_at > transfer.due_at {
            outcome.late_s = arrival_at.0.abs_diff(transfer.due_at.0);
            outcome.status_reason = baseline
                .and_then(|b| b.cause)
                .or(placement.delayed_by)
                .or(Some(ExceptionType::PredecessorDelayed));
            report(ExceptionType::LateFinish, Some(arrival_at));
        }
    }
    if let Some(reason) = outcome.status_reason {
        report(reason, outcome.arrival_at);
    }
    result.transfers.push(outcome);
}

fn primary_target(op: &SchedOperation) -> LoadTarget {
    match &op.requirements[0].selector {
        ResourceSelector::Specific(id) => LoadTarget::Resource(id.clone()),
        ResourceSelector::Group {
            group_id,
            required_capabilities,
        } => LoadTarget::Group {
            group_id: group_id.clone(),
            required_capabilities: required_capabilities.clone(),
        },
    }
}

/// Sort each group once for placement and load accounting.
pub(crate) fn group_members<'a>(view: &Validated<'a>) -> BTreeMap<&'a ExtKey, Vec<&'a ExtKey>> {
    view.resource_groups
        .values()
        .map(|group| {
            let mut ids: Vec<_> = group.member_resource_ids.iter().collect();
            ids.sort_unstable_by_key(|id| &view.resources[*id].durable_key);
            ids.dedup();
            (&group.id, ids)
        })
        .collect()
}

/// A primary resource and its calendar and run duration for one operation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Projection<'a> {
    op: &'a SchedOperation,
    /// The actual member for a group, or the specified resource.
    pub(crate) resource_id: &'a ExtKey,
    /// Availability of this resource alone.
    calendar: &'a [TimeInterval],
    /// Run duration at this resource's efficiency.
    pub(crate) run_s: u64,
}

/// Computes reported run work using the first group member by durable key even if closed (C5).
///
/// An empty group uses nominal efficiency. A specific resource uses its own.
///
/// # Errors
///
/// Returns an invalid duration if the run cannot be represented.
pub(crate) fn unscheduled_run_s(view: &Validated<'_>, key: &OpKey) -> Result<u64, SchedError> {
    let op = view.operations[key];
    let resource = match &op.requirements[0].selector {
        ResourceSelector::Specific(id) => Some(view.resources[id]),
        ResourceSelector::Group { group_id, .. } => view.resource_groups[group_id]
            .member_resource_ids
            .iter()
            .map(|id| view.resources[id])
            .min_by_key(|r| &r.durable_key),
    };
    let efficiency = resource.map_or(Decimal::ONE, |r| r.efficiency_factor);
    duration::run_s(order_sort_key(view, &key.order_ref), op, efficiency)
}

/// Returns the elapsed time that an operation needs in the normal week of its fastest station.
///
/// Setup and run get the same share of open hours and round up once. A station without
/// open hours in the normal week does not count. A station that cannot hold the run does
/// not count either, and [projections] refuses it if it is open. If no other station is
/// left, return the work itself. The value never depends on the days in the snapshot.
///
/// # Errors
///
/// Returns an invalid duration if no station counts and [unscheduled_run_s] fails.
pub(crate) fn elapsed_work_s(view: &Validated<'_>, key: &OpKey) -> Result<u64, SchedError> {
    let op = view.operations[key];
    let members = match &op.requirements[0].selector {
        ResourceSelector::Specific(id) => std::slice::from_ref(id),
        ResourceSelector::Group { group_id, .. } => {
            &view.resource_groups[group_id].member_resource_ids
        }
    };
    let order = order_sort_key(view, &key.order_ref);
    let mut fastest: Option<u128> = None;
    let mut previous = None;
    for id in members {
        let resource = view.resources[id];
        let efficiency = resource.efficiency_factor;
        let open_s = view.calendars[&resource.calendar_id].weekly_open_s;
        // Neighbors in a group are often equal, and the division of the run is slow.
        if open_s == 0 || previous.replace((efficiency, open_s)) == Some((efficiency, open_s)) {
            continue;
        }
        let Ok(run_s) = duration::run_s(order, op, efficiency) else {
            continue;
        };
        let work_s = u128::from(op.base_setup_s) + u128::from(run_s);
        // The product of a 65-bit sum and a 20-bit week fits in u128.
        let elapsed = (work_s * u128::from(WEEK_S)).div_ceil(u128::from(open_s));
        fastest = Some(fastest.map_or(elapsed, |old| old.min(elapsed)));
    }
    Ok(match fastest {
        Some(seconds) => u64::try_from(seconds).unwrap_or(u64::MAX),
        None => op
            .base_setup_s
            .saturating_add(unscheduled_run_s(view, key)?),
    })
}

/// Returns candidates in durable-key order, skipping closed group members (C1).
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
        ResourceSelector::Specific(id) => &[id][..],
        ResourceSelector::Group { group_id, .. } => view.group_members[group_id].as_slice(),
    };
    let order = order_sort_key(view, &key.order_ref);
    let mut candidates = Vec::with_capacity(members.len());
    for &id in members {
        let resource = view.resources[id];
        let calendar = &view.calendars[&resource.calendar_id].intervals;
        // Even zero work needs a group member with open time.
        if matches!(selector, ResourceSelector::Group { .. }) && calendar.is_empty() {
            continue;
        }
        candidates.push(Projection {
            resource_id: id,
            op,
            calendar,
            run_s: duration::run_s(order, op, resource.efficiency_factor)?,
        });
    }
    Ok(candidates)
}

/// Operation envelope and phase segments on a single candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationWindow {
    /// First occupied instant or the requested bound for zero work.
    pub start_at: SchedTime,
    /// Exclusive finish, equal to start for zero work.
    pub end_at: SchedTime,
    /// Setup segments in chronological order.
    pub setup: Vec<TimeInterval>,
    /// Run segments in chronological order.
    pub run: Vec<TimeInterval>,
}

/// Returns the first window of an operation that starts at or after the given instant.
///
/// The setup comes first, then the run of `run_s` seconds. Both follow the
/// interruption rules of the operation. Without other work on the resource, this
/// is the window that [crate::schedule] gives. The calendar needs sorted disjoint
/// intervals. Return `None` if the work does not fit into them.
///
/// Get `run_s` from [crate::run_s] with the efficiency of the resource. An
/// operation without work needs no open time and starts at the given instant.
pub fn project(
    calendar: &[TimeInterval],
    op: &SchedOperation,
    run_s: u64,
    from: SchedTime,
) -> Option<OperationWindow> {
    place(calendar, op, run_s, Direction::Forward, from)
}

impl Projection<'_> {
    /// Projects from a lower start bound or back from an upper finish bound (C2).
    pub(crate) fn place(&self, direction: Direction, bound: SchedTime) -> Option<OperationWindow> {
        place(self.calendar, self.op, self.run_s, direction, bound)
    }
}

fn place(
    cal: &[TimeInterval],
    op: &SchedOperation,
    run_s: u64,
    direction: Direction,
    bound: SchedTime,
) -> Option<OperationWindow> {
    let (setup, run) = match direction {
        Direction::Forward => {
            let setup =
                intervals::project_forward(cal, bound, op.base_setup_s, op.setup_interruptible)?;
            let from = setup.last().map_or(bound, |s| s.end_at);
            let run = intervals::project_forward(cal, from, run_s, op.run_interruptible)?;
            (setup, run)
        }
        Direction::Backward => {
            let mut run = intervals::project_backward(cal, bound, run_s, op.run_interruptible)?;
            let until = run.first().map_or(bound, |s| s.start_at);
            let setup =
                intervals::project_backward(cal, until, op.base_setup_s, op.setup_interruptible)?;
            // Keep the latest setup start for the baseline and pass 2.
            // Once setup is fixed, section 4.2 requires the earliest run.
            if let Some(last) = setup.last() {
                run = intervals::project_forward(cal, last.end_at, run_s, op.run_interruptible)?;
            }
            (setup, run)
        }
    };
    Some(OperationWindow {
        start_at: setup.first().or(run.first()).map_or(bound, |s| s.start_at),
        end_at: run.last().or(setup.last()).map_or(bound, |s| s.end_at),
        setup,
        run,
    })
}

// Pass 2 keeps the forward winner. A transfer has no candidates.
struct Plan<'a> {
    candidates: Vec<Projection<'a>>,
    // An unscheduled operation still reports its run seconds (C5).
    choice: Result<Choice<'a>, (ExceptionType, u64)>,
}

enum Choice<'a> {
    Work(Projection<'a>, OperationWindow),
    // The trip and why it misses the planned dispatch, if it does.
    Transit(Trip, Option<ExceptionType>),
}

impl Choice<'_> {
    fn start_at(&self) -> SchedTime {
        match self {
            Self::Work(_, window) => window.start_at,
            Self::Transit(trip, _) => trip.dispatch_at,
        }
    }

    fn end_at(&self) -> SchedTime {
        match self {
            Self::Work(_, window) => window.end_at,
            Self::Transit(trip, _) => trip.arrival_at,
        }
    }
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
) -> Result<BTreeMap<&'a NodeKey, Plan<'a>>, SchedError> {
    let mut plans = BTreeMap::new();
    for key in &view.topological_order {
        let candidates = match key {
            NodeKey::Operation(op) => projections(view, op)?,
            NodeKey::Transfer(_) => Vec::new(),
        };
        let choice = match forward_choice(
            view,
            key,
            &candidates,
            config.horizon_end_at,
            config.material_mode == MaterialConstraintMode::On,
            |pred| finish(&plans, pred),
        ) {
            Ok(placed) => Ok(placed),
            Err(reason) => Err((
                reason,
                match key {
                    NodeKey::Operation(op) => unscheduled_run_s(view, op)?,
                    NodeKey::Transfer(_) => 0,
                },
            )),
        };
        plans.insert(key, Plan { candidates, choice });
    }
    Ok(plans)
}

fn finish(plans: &BTreeMap<&NodeKey, Plan>, key: &NodeKey) -> Option<SchedTime> {
    plans[key].choice.as_ref().ok().map(Choice::end_at)
}

fn forward_choice<'a>(
    view: &Validated<'_>,
    key: &NodeKey,
    candidates: &[Projection<'a>],
    horizon: SchedTime,
    material: bool,
    finish: impl Fn(&NodeKey) -> Option<SchedTime>,
) -> Result<Choice<'a>, ExceptionType> {
    // Check every predecessor before testing any lag or local constraint.
    if view.predecessors[key]
        .iter()
        .any(|(pred, _)| finish(pred).is_none())
    {
        return Err(ExceptionType::PredecessorUnscheduled);
    }
    let op = match key {
        NodeKey::Operation(op) => view.operations[op],
        NodeKey::Transfer(id) => {
            return place_transfer(view, key, view.transfers[id], horizon, material, finish)
                .map(|(trip, delay)| Choice::Transit(trip, delay));
        }
    };
    if material && op.material_status == MaterialStatus::UnknownBlocked {
        return Err(ExceptionType::MaterialUnavailable);
    }
    if candidates.is_empty() {
        return Err(ExceptionType::NoQualifiedResource);
    }
    let mut start = earliest_without_material(view, key, horizon, finish)
        .ok_or(ExceptionType::NoFitInHorizon)?;
    if material && let MaterialStatus::ReadyAt(ready) = op.material_status {
        start = start.max(ready);
    }
    if start > horizon {
        return Err(ExceptionType::NoFitInHorizon);
    }
    candidates
        .iter()
        .filter_map(|&p| p.place(Direction::Forward, start).map(|w| (p, w)))
        .min_by_key(|(p, w)| {
            (
                w.end_at,
                w.start_at,
                &view.resources[p.resource_id].durable_key,
            )
        })
        .map(|(p, w)| Choice::Work(p, w))
        .ok_or(ExceptionType::NoFitInHorizon)
}

/// Places a transfer after its scheduled supplies in either mode.
///
/// Return the trip and the limit that keeps it from its planned dispatch, if any.
/// Closed days alone do not count as such a limit. Every direct predecessor
/// must have a finish.
///
/// # Errors
///
/// Return the reason why the transfer cannot be scheduled.
pub(crate) fn place_transfer(
    view: &Validated<'_>,
    key: &NodeKey,
    input: &SchedTransfer,
    horizon: SchedTime,
    material: bool,
    finish: impl Fn(&NodeKey) -> Option<SchedTime>,
) -> Result<(Trip, Option<ExceptionType>), ExceptionType> {
    if material && input.material_status == MaterialStatus::UnknownBlocked {
        return Err(ExceptionType::MaterialUnavailable);
    }
    let supplied = earliest_without_material(view, key, horizon, finish)
        .ok_or(ExceptionType::NoFitInHorizon)?;
    let ready = match input.material_status {
        MaterialStatus::ReadyAt(ready) if material => supplied.max(ready),
        _ => supplied,
    };
    let route = transfer::route(view, input);
    let trip = route
        .first_trip(ready)
        .filter(|trip| trip.arrival_at <= horizon)
        .ok_or(ExceptionType::NoFitInHorizon)?;
    let delayed = input.planned_dispatch_at.is_some_and(|planned| {
        route
            .first_trip(planned.max(SchedTime(0)))
            .is_some_and(|plan| trip.dispatch_at > plan.dispatch_at)
    });
    let delay = delayed.then_some(if parts_hold(&route, supplied, ready) {
        ExceptionType::MaterialDelayed
    } else {
        ExceptionType::PredecessorDelayed
    });
    Ok((trip, delay))
}

// Parts that arrive on a day that is closed anyway do not hold the dispatch.
fn parts_hold(route: &TransferRoute<'_>, supplied: SchedTime, ready: SchedTime) -> bool {
    let dispatch = |at| route.first_trip(at).map(|trip| trip.dispatch_at);
    ready > supplied && dispatch(ready) > dispatch(supplied)
}

/// Combines zero, the release and incoming lags, returning None for a missing finish or lag.
///
/// The release is the earliest start of the order or the planned dispatch.
pub(crate) fn earliest_without_material(
    view: &Validated<'_>,
    key: &NodeKey,
    horizon: SchedTime,
    finish: impl Fn(&NodeKey) -> Option<SchedTime>,
) -> Option<SchedTime> {
    let release = match key {
        NodeKey::Operation(op) => view.orders[&op.order_ref].earliest_start_at,
        NodeKey::Transfer(id) => view.transfers[id].planned_dispatch_at,
    }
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
    key: &NodeKey,
    mut end: SchedTime,
    start: impl Fn(&NodeKey) -> Option<SchedTime>,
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
    plans: &BTreeMap<&NodeKey, Plan>,
) -> BTreeMap<&'a NodeKey, Baseline> {
    let mut starts = BTreeMap::new();
    let mut baselines = BTreeMap::new();
    for key in view.topological_order.iter().rev() {
        if plans[key].choice.is_err() {
            continue;
        }
        let latest = |due| target_end(view, key, due, |succ| starts.get(succ).copied());
        let (latest_finish_at, start) = match key {
            NodeKey::Operation(op) => {
                let latest_finish_at = latest(view.orders[&op.order_ref].due_at);
                let start = plans[key]
                    .candidates
                    .iter()
                    .filter_map(|p| p.place(Direction::Backward, latest_finish_at))
                    .map(|w| w.start_at)
                    .max();
                (latest_finish_at, start)
            }
            // Receiving work limits the supplies of a transfer, not its lateness.
            NodeKey::Transfer(id) => {
                let input = view.transfers[id];
                let start = transfer::route(view, input)
                    .latest_dispatch(latest(input.due_at))
                    .filter(|start| start.0 >= 0);
                (input.due_at, start)
            }
        };
        starts.insert(key, start.unwrap_or(SchedTime(0)));
        baselines.insert(
            key,
            Baseline {
                latest_finish_at,
                cause: None,
            },
        );
    }

    let material = config.material_mode == MaterialConstraintMode::On;
    let horizon = config.horizon_end_at;
    let mut unconstrained = BTreeMap::new();
    for key in &view.topological_order {
        let actual = finish(plans, key);
        let free = if material {
            let end = forward_choice(view, key, &plans[key].candidates, horizon, false, |pred| {
                unconstrained.get(pred).copied()
            })
            .ok()
            .map(|choice| choice.end_at());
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
        let deadline = baseline.latest_finish_at;
        let material_status = match key {
            NodeKey::Operation(op) => view.operations[op].material_status,
            NodeKey::Transfer(id) => view.transfers[id].material_status,
        };
        if actual.is_some_and(|end| end > deadline) {
            baseline.cause = Some(if free.is_some_and(|end| end > deadline) {
                ExceptionType::InsufficientLeadTime
            } else if material
                && let MaterialStatus::ReadyAt(ready) = material_status
                && earliest_without_material(view, key, horizon, |pred| finish(plans, pred))
                    .is_some_and(|t| match key {
                        NodeKey::Operation(_) => ready > t,
                        NodeKey::Transfer(id) => {
                            parts_hold(&transfer::route(view, view.transfers[id]), t, ready)
                        }
                    })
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
    plans: &mut BTreeMap<&NodeKey, Plan>,
    latest: &BTreeMap<&NodeKey, Baseline>,
    horizon: SchedTime,
) {
    for key in view.topological_order.iter().rev() {
        let plan = &plans[key];
        // A transfer keeps its forward trip, and earlier work ends in time for it.
        let Ok(Choice::Work(projection, forward)) = &plan.choice else {
            continue;
        };
        let successor_start =
            |succ: &NodeKey| plans[succ].choice.as_ref().ok().map(Choice::start_at);
        // A late successor cannot extend the predecessor's baseline deadline.
        let bound = latest[key].latest_finish_at.min(horizon);
        let target = target_end(view, key, bound, successor_start);
        if forward.end_at > target {
            continue;
        }
        let Some(candidate) = projection.place(Direction::Backward, target) else {
            continue;
        };
        assert!(
            candidate.end_at <= target,
            "backward placement exceeded its target for {key:?}"
        );
        // The forward start is the first feasible instant. Keep that window
        // if the inverse constraint does not survive forward evaluation.
        if candidate.start_at < forward.start_at
            || view.successors[key].iter().any(|(succ, lag)| {
                successor_start(succ).is_some_and(|s| {
                    duration::apply_lag(candidate.end_at, lag, days(view, lag), horizon)
                        .is_none_or(|t| t > s)
                })
            })
        {
            continue;
        }
        let winner = *projection;
        let Some(plan) = plans.get_mut(key) else {
            unreachable!("forward pass visits every operation")
        };
        plan.choice = Ok(Choice::Work(winner, candidate));
    }
}

/// Builds an operation exception with its stable, identifier-independent reason.
fn op_exception(
    key: &OpKey,
    exception_type: ExceptionType,
    occur_at: Option<SchedTime>,
    target: Option<LoadTarget>,
) -> SchedExceptionMessage {
    let reason = match exception_type {
        ExceptionType::PastDueStart => {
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
        ExceptionType::CapacityConstrained => "Waiting for capacity delayed the operation.",
        ExceptionType::NoQualifiedResource => "The group has no available resource.",
        ExceptionType::NoFitInHorizon => "The operation cannot fit within the scheduling horizon.",
        ExceptionType::LateFinish => "The final operation finishes after the order is due.",
        _ => unreachable!("unexpected operation exception {exception_type:?}"),
    };
    SchedExceptionMessage {
        exception_type,
        order_ref: Some(key.order_ref.clone()),
        op_key: Some(key.clone()),
        transfer_ref: None,
        target,
        occur_at,
        reason: reason.to_owned(),
    }
}

/// Builds a transfer exception with its stable, identifier-independent reason.
fn transfer_exception(
    id: &TransferRef,
    exception_type: ExceptionType,
    occur_at: Option<SchedTime>,
) -> SchedExceptionMessage {
    let reason = match exception_type {
        ExceptionType::PastDueStart => "The planned dispatch is before the day of the run.",
        ExceptionType::InsufficientLeadTime => {
            "The transfer would arrive late even without material constraints."
        }
        ExceptionType::MaterialDelayed => "Material readiness delayed the dispatch.",
        ExceptionType::MaterialUnavailable => "Required material has no known arrival.",
        ExceptionType::PredecessorDelayed => "A late supply delayed the dispatch.",
        ExceptionType::PredecessorUnscheduled => "A predecessor could not be scheduled.",
        ExceptionType::NoFitInHorizon => {
            "The transfer cannot arrive within the scheduling horizon."
        }
        ExceptionType::LateFinish => "The transfer arrives after it is due.",
        _ => unreachable!("unexpected transfer exception {exception_type:?}"),
    };
    SchedExceptionMessage {
        exception_type,
        order_ref: None,
        op_key: None,
        transfer_ref: Some(id.clone()),
        target: None,
        occur_at,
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
            LoadTarget::Resource(id) => &[id][..],
            LoadTarget::Group { group_id, .. } => view.group_members[group_id].as_slice(),
        };
        for bucket in view.load_buckets.values() {
            let span = TimeInterval {
                start_at: bucket.start_at,
                end_at: bucket.end_at,
            };
            let mut load_s = 0_u64;
            for booking in &bookings {
                let segment = TimeInterval {
                    start_at: booking.start_at,
                    end_at: booking.end_at,
                };
                let seconds = intervals::overlap_s(&[segment], span)?;
                load_s = seconds
                    .checked_mul(u64::from(booking.quantity))
                    .and_then(|load| load_s.checked_add(load))
                    .ok_or_else(|| error::invalid_duration("bucket load exceeds u64"))?;
            }
            if load_s == 0 {
                continue;
            }
            let capacity_s = capacity(view, members, span)?;
            if load_s > capacity_s {
                result.exceptions.push(SchedExceptionMessage {
                    exception_type: ExceptionType::CapacityOverload,
                    order_ref: None,
                    op_key: None,
                    transfer_ref: None,
                    target: Some(target.clone()),
                    occur_at: Some(bucket.start_at),
                    reason: format!(
                        "Booked load of {load_s} seconds exceeds capacity of {capacity_s} seconds."
                    ),
                });
            }
            result.load_buckets.push(ResourceLoadBucket {
                target: target.clone(),
                bucket_id: bucket.bucket_id.clone(),
                bucket_start_at: bucket.start_at,
                bucket_end_at: bucket.end_at,
                capacity_s,
                load_s,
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
        let seconds = intervals::open_s(&calendar.intervals, span);
        sum.checked_add(seconds)
            .ok_or_else(|| error::invalid_duration("bucket capacity exceeds u64"))
    })
}

fn canonicalize(view: &Validated<'_>, result: &mut SchedulingResult) {
    result
        .operations
        .sort_by_cached_key(|op| op_sort_key(view, &op.op_key));
    result
        .transfers
        .sort_by_key(|t| &view.transfers[&t.transfer_ref].durable_key);
    result.bookings.sort_by_cached_key(|b| {
        (
            op_sort_key(view, &b.op_key),
            b.start_at,
            b.end_at,
            b.req_line_number,
            target_sort_key(view, &b.target),
            b.phase,
        )
    });
    result.load_buckets.sort_by_cached_key(|b| {
        (
            target_sort_key(view, &b.target),
            b.bucket_start_at,
            b.bucket_end_at,
        )
    });
    result.exceptions.sort_by_cached_key(|e| {
        (
            e.exception_type,
            e.op_key.as_ref().map(|k| op_sort_key(view, k)),
            e.order_ref.as_ref().map(|r| order_sort_key(view, r)),
            e.transfer_ref
                .as_ref()
                .map(|r| &view.transfers[r].durable_key),
            e.target.as_ref().map(|t| target_sort_key(view, t)),
            e.occur_at,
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
                    o.scheduled_start_at.map(|t| t.0),
                    o.scheduled_end_at.map(|t| t.0),
                )
            })
            .collect()
    }

    fn causes(r: &SchedulingResult) -> Vec<Option<ExceptionType>> {
        r.operations.iter().map(|o| o.status_reason).collect()
    }

    fn exceptions(r: &SchedulingResult) -> Vec<(ExceptionType, Option<i64>)> {
        r.exceptions
            .iter()
            .map(|e| (e.exception_type, e.occur_at.map(|t| t.0)))
            .collect()
    }

    #[test]
    fn backward_run_starts_when_the_next_shift_opens() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 2), (3, 5)]);
        b.config(Direction::Backward, MaterialConstraintMode::Off, 5);
        let mut op = fixed("cut", 1, &machine, 1);
        op.base_setup_s = 2;
        b.order("parts", 5, [op]);
        let s = b.build();
        let r = schedule(&s)?;
        crate::verify_schedule(&s, &r)?;
        assert_eq!(r.bookings[1].start_at, SchedTime(3));
        assert_eq!(times(&r), [(Some(0), Some(4))]);
        Ok(())
    }

    #[test]
    fn phases_split_only_when_interruptible() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(1, 3), (5, 9), (12, 18)]);
        let mut op = fixed("cut", 10, &machine, 4);
        op.base_setup_s = 3;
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
            start_at: SchedTime(start),
            end_at: SchedTime(end),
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
        op.base_setup_s = 1;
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
                scheduled_start_at: None,
                scheduled_end_at: None,
                setup_s: 1,
                run_s: 3,
                late_s: 0,
                status: OperationScheduleStatus::Unscheduled,
                status_reason: Some(ExceptionType::MaterialUnavailable),
            }]
        );
        assert!(r.bookings.is_empty());
        Ok(())
    }

    #[test]
    fn duplicate_group_member_cannot_hide_overload() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("open", &[(0, 1)]);
        let member = b.resource("saw", &cal);
        let group = b.group("shop", std::slice::from_ref(&member));
        b.bucket("all", 0, 1);
        for (order, op) in [("a", "x"), ("b", "y")] {
            b.order(order, 1, [fixed(op, 1, &group, 1)]);
        }
        let s = b.build();
        // Inject the duplicate after validation to exercise CRP's own accounting.
        let mut group = s.resource_groups[0].clone();
        group.member_resource_ids.push(member);
        let mut view = crate::validate::validate(&s)?;
        view.resource_groups.insert(group.id.clone(), &group);
        view.group_members = super::group_members(&view);
        let r = super::schedule(&s, &view)?;
        assert_eq!((r.load_buckets[0].capacity_s, r.exceptions.len()), (1, 1));
        assert_eq!(exceptions(&r), [(ExceptionType::CapacityOverload, Some(0))]);
        Ok(())
    }

    #[test]
    fn group_never_switches_members_during_or_between_phases() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let early = b.calendar("early", &[(0, 4)]);
        let late = b.calendar("late", &[(4, 8)]);
        let a = b.resource("a", &early);
        let z = b.resource("z", &late);
        let group = b.group("shop", &[a, z]);
        let mut contiguous = fixed("cut", 1, &group, 6);
        contiguous.run_interruptible = false;
        let mut setup = fixed("press", 1, &group, 3);
        setup.base_setup_s = 3;
        b.order("one", 8, [contiguous]);
        b.order("two", 8, [fixed("drill", 1, &group, 6)]);
        b.order("three", 8, [setup]);
        let r = schedule(&b.build())?;
        assert_eq!(causes(&r), [Some(ExceptionType::NoFitInHorizon); 3]);
        assert!(
            r.operations
                .iter()
                .all(|op| op.status == OperationScheduleStatus::Unscheduled)
        );
        assert!(r.bookings.is_empty());
        Ok(())
    }

    #[test]
    fn group_skips_a_member_that_cannot_hold_the_run() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let short = b.calendar("short", &[(0, 4)]);
        let long = b.calendar("long", &[(0, 10)]);
        let a = b.resource("a", &short);
        let z = b.resource("z", &long);
        let group = b.group("shop", &[a, z]);
        b.order("batch", 10, [fixed("cut", 1, &group, 6)]);
        let r = schedule(&b.build())?;
        assert_eq!(r.bookings.len(), 1);
        assert_eq!((r.bookings[0].start_at.0, r.bookings[0].end_at.0), (0, 6));
        Ok(())
    }

    #[test]
    fn group_uses_winning_efficiency_and_sums_member_capacity() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let first = b.calendar("early", &[(0, 4)]);
        let second = b.calendar("late", &[(3, 7)]);
        let a = b.resource("a", &first);
        let z = b.resource("z", &second);
        let y = b.resource("y", &second);
        let group = b.group("shop", &[z, a, y]);
        let mut op = operation(
            "press",
            1,
            group,
            RunDuration::RatePerHour(Decimal::from(600)),
        );
        op.run_interruptible = false;
        b.order("batch", 7, [op]);
        let bucket_id = b.bucket("all", 0, 7);
        let mut s = b.build();
        s.resources[0].efficiency_factor = Decimal::from(3);
        let r = schedule(&s)?;
        let target = LoadTarget::Group {
            group_id: ExtKey("shop".into()),
            required_capabilities: vec![],
        };
        assert_eq!(r.bookings.len(), 1);
        assert_eq!(r.bookings[0].target, target);
        assert_eq!(times(&r), [(Some(0), Some(2))]);
        assert_eq!(r.operations[0].run_s, 2);
        assert_eq!(
            r.load_buckets,
            [ResourceLoadBucket {
                target,
                bucket_id,
                bucket_start_at: SchedTime(0),
                bucket_end_at: SchedTime(7),
                capacity_s: 12,
                load_s: 2,
            }]
        );
        Ok(())
    }

    #[test]
    fn group_prefers_an_earlier_finish_to_an_earlier_start() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let early = b.calendar("early", &[(0, 10)]);
        let late = b.calendar("late", &[(2, 8)]);
        let a = b.resource("a", &early);
        let z = b.resource("z", &late);
        let group = b.group("shop", &[a, z]);
        b.order(
            "parts",
            10,
            [operation(
                "cut",
                1,
                group,
                RunDuration::RatePerHour(Decimal::from(600)),
            )],
        );
        let mut s = b.build();
        s.resources[1].efficiency_factor = Decimal::from(2);
        // a would finish at 6. z starts two seconds later and finishes at 5.
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(2), Some(5))]);
        assert_eq!(r.operations[0].run_s, 3);
        s.config.direction = Direction::Backward;
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(5), Some(8))]);
        assert_eq!(r.operations[0].run_s, 3);
        Ok(())
    }

    #[test]
    fn group_breaks_finish_ties_by_start_then_durable_key() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let late = b.calendar("late", &[(3, 6)]);
        let first = b.calendar("first", &[(0, 2), (5, 6)]);
        let second = b.calendar("second", &[(0, 1), (4, 6)]);
        let a = b.resource("a", &late);
        let x = b.resource("x", &first);
        let z = b.resource("z", &second);
        let group = b.group("shop", &[a, x, z]);
        b.order("parts", 6, [fixed("cut", 1, &group, 3)]);
        let mut s = b.build();
        s.resources[2].durable_key = "b".into();
        // All finish at 6. Both x and z start at 0, and z has the smaller key.
        let r = schedule(&s)?;
        let segments: Vec<_> = r
            .bookings
            .iter()
            .map(|b| (b.start_at.0, b.end_at.0))
            .collect();
        assert_eq!(segments, [(0, 1), (4, 6)]);
        s.resource_groups[0].member_resource_ids.reverse();
        assert_eq!(schedule(&s)?, r);
        Ok(())
    }

    #[test]
    fn group_baseline_checks_all_members_and_backward_keeps_forward_choice()
    -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 12)]);
        let early = b.calendar("early", &[(0, 6)]);
        let late = b.calendar("late", &[(4, 12)]);
        let a = b.resource("a", &early);
        let z = b.resource("z", &late);
        let group = b.group("shop", &[z, a]);
        b.order(
            "parts",
            12,
            [fixed("cut", 1, &machine, 3), fixed("pack", 2, &group, 2)],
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
        s.orders[0].due_at = SchedTime(6);
        for direction in [Direction::Forward, Direction::Backward] {
            s.config.direction = direction;
            let r = schedule(&s)?;
            assert_eq!(times(&r), [(Some(0), Some(3)), (Some(4), Some(8))]);
            assert_eq!(r.operations[0].late_s, 1);
            assert_eq!(r.operations[1].late_s, 2);
            assert_eq!(causes(&r), [Some(ExceptionType::InsufficientLeadTime); 2]);
        }
        Ok(())
    }

    #[test]
    fn group_baseline_uses_run_s_per_member() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Backward, MaterialConstraintMode::On, 13);
        let open = b.calendar("open", &[(0, 13)]);
        let early = b.calendar("early", &[(0, 7)]);
        let slow = b.resource("a", &open);
        let fast = b.resource("z", &early);
        let machine = ResourceSelector::Specific(slow.clone());
        let group = b.group("shop", &[slow, fast]);
        let mut pack = operation(
            "pack",
            2,
            group,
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
        assert_eq!(r.operations[1].run_s, 6);
        Ok(())
    }

    #[test]
    fn group_material_free_pass_chooses_its_own_member() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::On, 12);
        let early = b.calendar("early", &[(0, 4)]);
        let late = b.calendar("late", &[(4, 12)]);
        let a = b.resource("a", &early);
        let z = b.resource("z", &late);
        let group = b.group("shop", &[a, z]);
        let mut op = operation(
            "cut",
            1,
            group,
            RunDuration::RatePerHour(Decimal::from(600)),
        );
        op.material_status = MaterialStatus::ReadyAt(SchedTime(4));
        b.order("parts", 3, [op]);
        let mut s = b.build();
        s.resources[0].efficiency_factor = Decimal::from(2);
        // Without the wait, a finishes at 3. With the wait, only z fits.
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(4), Some(10))]);
        assert_eq!(r.operations[0].run_s, 6);
        assert_eq!(causes(&r), [Some(ExceptionType::MaterialDelayed)]);
        Ok(())
    }

    #[test]
    fn scheduled_group_skips_closed_member_duration() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let open = b.calendar("open", &[(0, 2)]);
        let closed = b.calendar("closed", &[]);
        let a = b.resource("a", &open);
        let b_id = b.resource("b", &closed);
        let group = b.group("shop", &[a, b_id]);
        let op = operation(
            "cut",
            1,
            group,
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
            assert_eq!(r.operations[0].run_s, 1);
        }
        s.resources[1].calendar_id = open;
        assert!(matches!(schedule(&s), Err(e) if e.is_invalid_duration()));
        Ok(())
    }

    #[test]
    fn closed_group_computes_only_the_first_member_duration() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let closed = b.calendar("closed", &[]);
        let a = b.resource("a", &closed);
        let b_id = b.resource("b", &closed);
        let group = b.group("shop", &[b_id, a]);
        let mut op = operation(
            "cut",
            1,
            group,
            RunDuration::RatePerHour(Decimal::new(1, 6)),
        );
        op.remaining_qty = Decimal::from(1_000_000);
        b.order("parts", 2, [op]);
        let mut s = b.build();
        s.orders[0].quantity = Decimal::from(1_000_000);
        s.resources[1].efficiency_factor = Decimal::new(1, 4);
        let r = schedule(&s)?;
        assert_eq!(r.operations[0].status, OperationScheduleStatus::Unscheduled);
        assert_eq!(causes(&r), [Some(ExceptionType::NoQualifiedResource)]);
        assert_eq!(r.operations[0].run_s, 3_600_000_000_000_000);
        // The slower member's duration exceeds u64 when it must be reported.
        s.resources[1].durable_key = "0".into();
        assert!(matches!(schedule(&s), Err(e) if e.is_invalid_duration()));
        Ok(())
    }

    #[test]
    fn unscheduled_group_uses_first_durable_key_even_if_closed() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let short = b.calendar("short", &[(0, 1)]);
        let closed = b.calendar("closed", &[]);
        let x = b.resource("x", &short);
        let z = b.resource("z", &closed);
        let group = b.group("shop", &[x, z]);
        b.order(
            "parts",
            6,
            [operation(
                "cut",
                1,
                group,
                RunDuration::RatePerHour(Decimal::from(600)),
            )],
        );
        let mut s = b.build();
        s.resources[1].durable_key = "a".into();
        s.resources[1].efficiency_factor = Decimal::from(2);
        let r = schedule(&s)?;
        assert_eq!(causes(&r), [Some(ExceptionType::NoFitInHorizon)]);
        assert_eq!(r.operations[0].run_s, 3);
        s.calendars[0].intervals.clear();
        let r = schedule(&s)?;
        assert_eq!(causes(&r), [Some(ExceptionType::NoQualifiedResource)]);
        assert_eq!(r.operations[0].run_s, 3);
        s.resource_groups[0].member_resource_ids.clear();
        let r = schedule(&s)?;
        assert_eq!(causes(&r), [Some(ExceptionType::NoQualifiedResource)]);
        assert_eq!(r.operations[0].run_s, 6);
        Ok(())
    }

    #[test]
    fn zero_work_group_needs_open_time_without_snapping_to_it() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let shifts = b.calendar("late", &[(4, 8)]);
        let a = b.resource("a", &shifts);
        let group = b.group("shop", &[a]);
        b.order("parts", 8, [fixed("check", 1, &group, 0)]);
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
        cut.wait_s = 1;
        cut.move_s = 2;
        let mut pack = fixed("pack", 20, &machine, 3);
        pack.queue_s = 1;
        b.order("parts", 15, [pack, cut]);
        let mut s = b.build();
        let forward = [(Some(0), Some(2)), (Some(6), Some(9))];
        assert_eq!(times(&schedule(&s)?), forward);
        s.config.direction = Direction::Backward;
        let r = schedule(&s)?;
        assert_eq!(times(&r), [(Some(6), Some(8)), (Some(12), Some(15))]);
        assert!(r.exceptions.is_empty());
        s.orders[0].due_at = SchedTime(5);
        let r = schedule(&s)?;
        assert_eq!(times(&r), forward);
        // The successor's latest start is 2, too early to invert a lag of 4.
        assert_eq!(r.operations[0].late_s, 2);
        assert_eq!(r.operations[1].late_s, 4);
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
        assert_eq!(causes(&r), [None, Some(ExceptionType::NoFitInHorizon)]);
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
        assert_eq!(r.operations[0].late_s, 4);
        assert_eq!(r.operations[1].late_s, 4);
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
                        op.scheduled_start_at
                            .zip(op.scheduled_end_at)
                            .map(|(start, end)| (start.0, end.0)),
                        op.late_s,
                        op.status_reason,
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
        assert_eq!(r.operations[0].late_s, 0);
        assert_eq!(r.operations[1].late_s, 4);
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
    fn blocked_chain_respects_reason_priority_and_past_due_start() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::On, 10);
        let empty = b.group("empty", &[]);
        let mut first = fixed("cut", 1, &empty, 2);
        first.material_status = MaterialStatus::UnknownBlocked;
        first.prior_planned_start_at = Some(SchedTime(-3));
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
                (ExceptionType::PastDueStart, Some(-3)),
                (ExceptionType::MaterialUnavailable, None),
                (ExceptionType::PredecessorUnscheduled, None),
                (ExceptionType::NoQualifiedResource, None),
            ]
        );
        assert_eq!(r.exceptions[0].op_key, Some(op_key(&order, "cut")));
        assert_eq!(
            r.exceptions[3].target,
            Some(LoadTarget::Group {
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
        cut.base_setup_s = 2;
        b.order("parts", 8, [cut, fixed("pack", 2, &machine, 1)]);
        b.order("sale", 8, [fixed("ship", 1, &machine, 3)]);
        let r = schedule(&b.build())?;
        assert_eq!(times(&r), [(None, None), (None, None), (Some(0), Some(3))]);
        assert_eq!(
            causes(&r),
            [
                Some(ExceptionType::NoFitInHorizon),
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
        s.orders[0].earliest_start_at = Some(SchedTime(3));
        let expected = |t| SchedulingResult {
            placement_order: Vec::new(),
            sale_times: Vec::new(),
            operations: vec![ScheduledOperation {
                op_key: op_key(&order, "check"),
                scheduled_start_at: Some(SchedTime(t)),
                scheduled_end_at: Some(SchedTime(t)),
                setup_s: 0,
                run_s: 0,
                late_s: 0,
                status: OperationScheduleStatus::Scheduled,
                status_reason: None,
            }],
            transfers: vec![],
            bookings: vec![],
            load_buckets: vec![],
            exceptions: vec![],
        };
        assert_eq!(schedule(&s)?, expected(3));
        s.config.direction = Direction::Backward;
        assert_eq!(schedule(&s)?, expected(10));
        s.orders[0].due_at = SchedTime(11);
        assert_eq!(schedule(&s)?, expected(10));
        s.config.direction = Direction::Forward;
        s.orders[0].earliest_start_at = Some(SchedTime(11));
        assert_eq!(
            causes(&schedule(&s)?),
            [Some(ExceptionType::NoFitInHorizon)]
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
        assert_eq!(r.operations[0].late_s, 0);
        Ok(())
    }

    #[test]
    fn overlapping_buckets_clip_bookings_and_report_each_overload() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let shifts = b.calendar("shifts", &[(1, 9)]);
        let a = b.resource("saw", &shifts);
        let z = b.resource("spare", &shifts);
        let group = b.group("shop", &[a, z]);
        for (order, name) in [("one", "a"), ("two", "b"), ("three", "c")] {
            b.order(order, 10, [fixed(name, 1, &group, 5)]);
        }
        b.bucket("outside", 6, 10);
        b.bucket("tail", 4, 9);
        b.bucket("wide", 0, 6);
        b.bucket("first", 0, 3);
        let r = schedule(&b.build())?;
        let rows: Vec<_> = r
            .load_buckets
            .iter()
            .map(|b| (b.bucket_id.0.as_str(), b.load_s, b.capacity_s))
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
                Some(LoadTarget::Group {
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
        let group = b.group("group", &[a.clone(), z.clone()]);
        b.bucket("all", 0, 10);
        let mut first = fixed("start", 10, &ResourceSelector::Specific(a.clone()), 1);
        first.prior_planned_start_at = Some(SchedTime(-5));
        let end = fixed("end", 20, &group, 1);
        let parts = b.order("A", 10, [end, first]);
        let mut finish = fixed("finish", 1, &ResourceSelector::Specific(z.clone()), 2);
        finish.prior_planned_start_at = Some(SchedTime(-2));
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
        assert!(matches!(r.load_buckets[2].target, LoadTarget::Group { .. }));
        assert_eq!(
            exceptions(&r),
            [
                (ExceptionType::PastDueStart, Some(-2)),
                (ExceptionType::PastDueStart, Some(-5))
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
    fn checked_capacity_and_full_range_late_s() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("open", &[(0, i64::MAX)]);
        let a = b.resource("a", &cal);
        let second = b.resource("second", &cal);
        let third = b.resource("third", &cal);
        let group = b.group("shop", &[a.clone(), second, third]);
        let machine = ResourceSelector::Specific(a);
        b.config(Direction::Forward, MaterialConstraintMode::Off, i64::MAX);
        b.order(
            "parts",
            i64::MIN,
            [fixed("cut", 1, &machine, i64::MAX.unsigned_abs())],
        );
        b.bucket("all", 0, i64::MAX);
        let mut s = b.build();
        assert_eq!(schedule(&s)?.operations[0].late_s, u64::MAX);
        s.orders[0].operations[0].requirements[0].selector = group;
        assert!(matches!(schedule(&s),Err(e) if e.is_invalid_duration()));
        Ok(())
    }

    #[test]
    fn late_predecessor_delays_successor_in_both_directions() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 20)]);
        b.config(Direction::Forward, MaterialConstraintMode::On, 20);
        let mut cut = fixed("cut", 1, &machine, 9);
        cut.material_status = MaterialStatus::ReadyAt(SchedTime(1));
        let p = b.order("P", 5, [cut]);
        let s = b.order("S", 11, [fixed("pack", 1, &machine, 2)]);
        b.edge(
            op_key(&p, "cut"),
            op_key(&s, "pack"),
            EdgeLag::WallSeconds(0),
        );
        let mut snapshot = b.build();
        for direction in [Direction::Forward, Direction::Backward] {
            snapshot.config.direction = direction;
            let r = schedule(&snapshot)?;
            assert_eq!(times(&r), [(Some(1), Some(10)), (Some(10), Some(12))]);
            // Without the material delay the chain finishes at 11.
            let outcomes: Vec<_> = r
                .operations
                .iter()
                .map(|op| (op.status, op.late_s, op.status_reason))
                .collect();
            assert_eq!(
                outcomes,
                [
                    (
                        OperationScheduleStatus::Scheduled,
                        5,
                        Some(ExceptionType::InsufficientLeadTime)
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
                    (ExceptionType::InsufficientLeadTime, Some(10)),
                    (ExceptionType::PredecessorDelayed, Some(12)),
                    (ExceptionType::LateFinish, Some(10)),
                    (ExceptionType::LateFinish, Some(12)),
                ]
            );
            for e in [&r.exceptions[0], &r.exceptions[2]] {
                assert_eq!(e.op_key, Some(op_key(&p, "cut")));
                assert_eq!(e.order_ref.as_ref(), Some(&p));
                assert_eq!(e.target, None);
            }
        }
        Ok(())
    }

    #[test]
    fn successor_late_even_with_on_time_predecessor() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 20)]);
        let p = b.order("P", 5, [fixed("cut", 1, &machine, 4)]);
        let s = b.order("S", 11, [fixed("pack", 1, &machine, 2)]);
        b.edge(
            op_key(&p, "cut"),
            op_key(&s, "pack"),
            EdgeLag::WallSeconds(0),
        );
        let mut snapshot = b.build();
        snapshot.orders[0].earliest_start_at = Some(SchedTime(1));
        snapshot.orders[1].earliest_start_at = Some(SchedTime(10));
        let r = schedule(&snapshot)?;
        assert_eq!(times(&r), [(Some(1), Some(5)), (Some(10), Some(12))]);
        assert_eq!(
            causes(&r),
            [None, Some(ExceptionType::InsufficientLeadTime)]
        );
        assert_eq!(r.operations[1].late_s, 1);
        Ok(())
    }

    #[test]
    fn finite_report_attributes_wait_and_inherited_delay() -> Result<(), SchedError> {
        let (mut b, machine) = shop(&[(0, 20)]);
        b.order(
            "parts",
            9,
            [fixed("cut", 3, &machine, 2), fixed("pack", 4, &machine, 2)],
        );
        let mut s = b.build();
        s.config.capacity_mode = crate::CapacityMode::Finite;
        let view = crate::validate::validate(&s)?;
        let mut placements = std::collections::BTreeMap::new();
        let baselines = super::baselines(&view, &s.config)?;
        // The two latest finishes are 7 and 9.
        for (key, finish) in view.topological_order.iter().zip([7, 9]) {
            assert_eq!(baselines[key].latest_finish_at, SchedTime(finish));
            assert_eq!(baselines[key].cause, None);
        }
        for (key, (start, end, waited)) in view
            .topological_order
            .iter()
            .zip([(6, 8, true), (8, 10, false)])
        {
            placements.insert(
                key,
                super::Placement {
                    window: Ok((SchedTime(start), SchedTime(end))),
                    run_s: 2,
                    waited,
                    delayed_by: None,
                    bookings: vec![ResourceBooking {
                        op_key: key.as_operation().unwrap().clone(),
                        req_line_number: 1,
                        target: LoadTarget::Resource(ExtKey("machine".into())),
                        phase: Run,
                        quantity: 1,
                        start_at: SchedTime(start),
                        end_at: SchedTime(end),
                    }],
                },
            );
        }
        let r = super::report(&view, placements, &baselines)?;
        assert_eq!(
            causes(&r),
            [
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
        let group = b.group("shop", &[mill]);
        for name in ["a", "z"] {
            let op = operation(
                "cut",
                1,
                group.clone(),
                RunDuration::RatePerHour(Decimal::from(2)),
            );
            b.order(name, 10, [op]);
        }
        let mut s = b.build();
        s.orders[0].durable_key = "second".into();
        s.orders[1].durable_key = "first".into();
        // The rate times efficiency overflows for both closed-group reports.
        s.resources[0].efficiency_factor = Decimal::MAX;
        let err = schedule(&s).expect_err("the first unscheduled duration should overflow");
        assert!(err.is_invalid_duration());
        assert_eq!(
            err.to_string(),
            "invalid duration: first/cut: run duration product exceeds Decimal precision"
        );
    }
}
