//! Infinite-capacity projection and load aggregation (section 4.3).

use std::collections::BTreeMap;

use rust_decimal::Decimal;

use crate::validate::{Validated, op_sort_key, order_sort_key, target_sort_key};
use crate::{
    BookingPhase, Direction, EdgeLag, ExceptionType, ExtKey, LoadTarget, MaterialConstraintMode,
    MaterialStatus, OpKey, OperationScheduleStatus, ResourceBooking, ResourceLoadBucket,
    ResourceSelector, SchedError, SchedException, SchedOperation, SchedTime, ScheduledOperation,
    SchedulingResult, SchedulingSnapshot, SiteWorkingDay, TimeInterval, duration, error, intervals,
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
    let mut pools = BTreeMap::new();
    for key in &view.topological_order {
        if let ResourceSelector::Pool { group_id, .. } =
            &view.operations[key].requirements[0].selector
        {
            pools
                .entry(group_id)
                .or_insert_with(|| pool_calendar(view, group_id));
        }
    }
    let mut work = BTreeMap::new();
    for key in &view.topological_order {
        work.insert(key, projection(view, &pools, key)?);
    }

    let material = config.material_mode == MaterialConstraintMode::On;
    let mut plans = forward_pass(view, &work, config.horizon_end_s, material);
    let latest = baseline(view, &work, &plans);
    if config.direction == Direction::Backward {
        backward_pass(view, &work, &mut plans, &latest, config.horizon_end_s);
    }

    let mut result = classify(view, &work, &plans, &latest, config.horizon_end_s, material);
    aggregate_load(view, &mut result)?;
    canonicalize(view, &mut result);
    Ok(result)
}

fn pool_members<'a>(view: &Validated<'a>, group: &ExtKey) -> Vec<&'a ExtKey> {
    let mut ids: Vec<_> = view.resource_groups[group]
        .member_resource_ids
        .iter()
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn pool_calendar(view: &Validated<'_>, group: &ExtKey) -> Vec<TimeInterval> {
    let mut calendar = Vec::new();
    for id in pool_members(view, group) {
        let member = view.calendars[&view.resources[id].calendar_id];
        calendar = intervals::union(&calendar, &member.intervals);
    }
    calendar
}

struct Projection<'a> {
    op: &'a SchedOperation,
    target: LoadTarget,
    calendar: &'a [TimeInterval],
    run_seconds: u64,
}

fn projection<'a>(
    view: &Validated<'a>,
    pools: &'a BTreeMap<&ExtKey, Vec<TimeInterval>>,
    key: &OpKey,
) -> Result<Projection<'a>, SchedError> {
    let op = view.operations[key];
    // Validation guarantees exactly one primary, covering both phases.
    let (target, calendar, efficiency) = match &op.requirements[0].selector {
        ResourceSelector::Specific(id) => {
            let resource = view.resources[id];
            (
                LoadTarget::Resource(id.clone()),
                &view.calendars[&resource.calendar_id].intervals,
                resource.efficiency_factor,
            )
        }
        ResourceSelector::Pool {
            group_id,
            required_capabilities,
        } => (
            LoadTarget::Pool {
                group_id: group_id.clone(),
                required_capabilities: required_capabilities.clone(),
            },
            &pools[group_id],
            Decimal::ONE,
        ),
    };
    let run_seconds = duration::run_seconds(order_sort_key(view, &key.order_ref), op, efficiency)?;
    Ok(Projection {
        op,
        target,
        calendar,
        run_seconds,
    })
}

struct Window {
    start: SchedTime,
    end: SchedTime,
    setup: Vec<TimeInterval>,
    run: Vec<TimeInterval>,
}

impl Projection<'_> {
    fn place(&self, direction: Direction, bound: SchedTime) -> Option<Window> {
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

struct Plan {
    window: Result<Window, ExceptionType>,
    // Preserve the material-constrained forward finish when pass 2 moves the window.
    ef_end_s: Option<SchedTime>,
    unconstrained_finish: Option<SchedTime>,
}

fn days<'a>(view: &Validated<'a>, lag: &EdgeLag) -> &'a [SiteWorkingDay] {
    match lag {
        EdgeLag::WallSeconds(_) => &[],
        EdgeLag::WorkingDays {
            site_day_table_id, ..
        } => &view.site_day_tables[site_day_table_id].working_days,
    }
}

fn forward_pass<'a>(
    view: &'a Validated<'_>,
    work: &BTreeMap<&OpKey, Projection<'_>>,
    horizon: SchedTime,
    material: bool,
) -> BTreeMap<&'a OpKey, Plan> {
    let mut plans = BTreeMap::new();
    for key in &view.topological_order {
        let window = forward_window(view, key, &work[key], &plans, horizon, material);
        let ef_end_s = window.as_ref().ok().map(|w| w.end);
        let unconstrained_finish = if material {
            forward_window(view, key, &work[key], &plans, horizon, false)
                .ok()
                .map(|w| w.end)
        } else {
            ef_end_s
        };
        plans.insert(
            key,
            Plan {
                window,
                ef_end_s,
                unconstrained_finish,
            },
        );
    }
    plans
}

fn forward_window(
    view: &Validated<'_>,
    key: &OpKey,
    work: &Projection<'_>,
    plans: &BTreeMap<&OpKey, Plan>,
    horizon: SchedTime,
    material: bool,
) -> Result<Window, ExceptionType> {
    let finish = |pred: &OpKey| {
        let plan = &plans[pred];
        if material {
            plan.ef_end_s
        } else {
            plan.unconstrained_finish
        }
    };
    // Check every predecessor before testing any lag or local constraint.
    if view.predecessors[key]
        .iter()
        .any(|(pred, _)| finish(pred).is_none())
    {
        return Err(ExceptionType::PredecessorUnscheduled);
    }
    if material && work.op.material_status == MaterialStatus::UnknownBlocked {
        return Err(ExceptionType::MaterialUnavailable);
    }
    if matches!(work.target, LoadTarget::Pool { .. }) && work.calendar.is_empty() {
        return Err(ExceptionType::NoQualifiedResource);
    }
    let mut start = earliest_without_material(view, key, horizon, finish)
        .ok_or(ExceptionType::UnschedulableWindow)?;
    if material && let MaterialStatus::ReadyAt(ready) = work.op.material_status {
        start = start.max(ready);
    }
    if start > horizon {
        return Err(ExceptionType::UnschedulableWindow);
    }
    work.place(Direction::Forward, start)
        .ok_or(ExceptionType::UnschedulableWindow)
}

fn earliest_without_material(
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

struct Latest {
    start: SchedTime,
    finish: SchedTime,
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
    work: &BTreeMap<&OpKey, Projection<'_>>,
    plans: &BTreeMap<&OpKey, Plan>,
) -> BTreeMap<&'a OpKey, Latest> {
    let mut latest: BTreeMap<&OpKey, Latest> = BTreeMap::new();
    for key in view.topological_order.iter().rev() {
        if plans[key].window.is_err() {
            continue;
        }
        let due = view.orders[&key.order_ref].due_s;
        let finish = target_end(view, key, due, |succ| latest.get(succ).map(|l| l.start));
        let start = work[key]
            .place(Direction::Backward, finish)
            .map_or(SchedTime(0), |w| w.start);
        latest.insert(key, Latest { start, finish });
    }
    latest
}

fn backward_pass(
    view: &Validated<'_>,
    work: &BTreeMap<&OpKey, Projection<'_>>,
    plans: &mut BTreeMap<&OpKey, Plan>,
    latest: &BTreeMap<&OpKey, Latest>,
    horizon: SchedTime,
) {
    for key in view.topological_order.iter().rev() {
        let Ok(forward) = &plans[key].window else {
            continue;
        };
        let successor_start = |succ: &OpKey| plans[succ].window.as_ref().ok().map(|w| w.start);
        // A late successor cannot extend the predecessor's baseline deadline.
        let bound = latest[key].finish.min(horizon);
        let target = target_end(view, key, bound, successor_start);
        if forward.end > target {
            continue;
        }
        let Some(candidate) = work[key].place(Direction::Backward, target) else {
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
        let Some(plan) = plans.get_mut(key) else {
            unreachable!("forward pass visits every operation")
        };
        plan.window = Ok(candidate);
    }
}

fn classify(
    view: &Validated<'_>,
    work: &BTreeMap<&OpKey, Projection<'_>>,
    plans: &BTreeMap<&OpKey, Plan>,
    latest: &BTreeMap<&OpKey, Latest>,
    horizon: SchedTime,
    material: bool,
) -> SchedulingResult {
    let mut result = SchedulingResult {
        operations: Vec::with_capacity(plans.len()),
        bookings: Vec::new(),
        load_buckets: Vec::new(),
        exceptions: Vec::new(),
    };
    for key in &view.topological_order {
        let job = &work[key];
        let plan = &plans[key];
        let window = plan.window.as_ref().ok();
        let mut outcome = ScheduledOperation {
            op_key: key.clone(),
            scheduled_start_s: window.map(|w| w.start),
            scheduled_end_s: window.map(|w| w.end),
            setup_seconds: job.op.base_setup_seconds,
            run_seconds: job.run_seconds,
            tardiness_seconds: 0,
            status: OperationScheduleStatus::Unscheduled,
            blocking_reason: plan.window.as_ref().err().copied(),
        };
        if let Some(prior) = job.op.prior_planned_start_s.filter(|t| t.0 < 0) {
            result.exceptions.push(op_exception(
                key,
                ExceptionType::OverdueStart,
                Some(prior),
                &job.target,
            ));
        }
        if let Some(w) = window {
            outcome.status = OperationScheduleStatus::Scheduled;
            append_bookings(&mut result.bookings, key, job, w);
            let finish = latest[key].finish;
            if w.end > finish {
                outcome.tardiness_seconds = w.end.0.abs_diff(finish.0);
                outcome.blocking_reason =
                    Some(root_cause(view, key, plans, finish, horizon, material));
            }
            let order = view.orders[&key.order_ref];
            // Validation chains every adjacent pair of routing lines.
            if w.end > order.due_s
                && !view.successors[key]
                    .iter()
                    .any(|(succ, _)| succ.order_ref == key.order_ref)
            {
                result.exceptions.push(op_exception(
                    key,
                    ExceptionType::LateFinish,
                    Some(w.end),
                    &job.target,
                ));
            }
        }
        if let Some(reason) = outcome.blocking_reason {
            result.exceptions.push(op_exception(
                key,
                reason,
                outcome.scheduled_end_s,
                &job.target,
            ));
        }
        result.operations.push(outcome);
    }
    result
}

fn root_cause(
    view: &Validated<'_>,
    key: &OpKey,
    plans: &BTreeMap<&OpKey, Plan>,
    latest_finish: SchedTime,
    horizon: SchedTime,
    material: bool,
) -> ExceptionType {
    if plans[key]
        .unconstrained_finish
        .is_some_and(|t| t > latest_finish)
    {
        return ExceptionType::InsufficientLeadTime;
    }
    if material
        && let MaterialStatus::ReadyAt(ready) = view.operations[key].material_status
        && earliest_without_material(view, key, horizon, |pred| plans[pred].ef_end_s)
            .is_some_and(|t| ready > t)
    {
        return ExceptionType::MaterialDelayed;
    }
    ExceptionType::PredecessorDelayed
}

fn append_bookings(
    bookings: &mut Vec<ResourceBooking>,
    key: &OpKey,
    job: &Projection<'_>,
    window: &Window,
) {
    let req = &job.op.requirements[0];
    for (phase, segments) in [
        (BookingPhase::Setup, &window.setup),
        (BookingPhase::Run, &window.run),
    ] {
        bookings.extend(segments.iter().map(|segment| ResourceBooking {
            op_key: key.clone(),
            req_line_number: req.line_number,
            target: job.target.clone(),
            phase,
            quantity: req.quantity,
            start_s: segment.start_s,
            end_s: segment.end_s,
        }));
    }
}

fn op_exception(
    key: &OpKey,
    exception_type: ExceptionType,
    timestamp_s: Option<SchedTime>,
    target: &LoadTarget,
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
        ExceptionType::NoQualifiedResource => "The pool has no available resource.",
        ExceptionType::UnschedulableWindow => {
            "The operation cannot fit within the scheduling window."
        }
        ExceptionType::LateFinish => "The final operation finishes after the order is due.",
        _ => unreachable!("unexpected infinite-capacity operation exception {exception_type:?}"),
    };
    SchedException {
        exception_type,
        order_ref: Some(key.order_ref.clone()),
        op_key: Some(key.clone()),
        target: (exception_type == ExceptionType::NoQualifiedResource).then(|| target.clone()),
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
            let span = TimeInterval {
                start_s: bucket.start_s,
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
    fn pool_projects_union_and_sums_member_capacity() -> Result<(), SchedError> {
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
        assert_eq!(times(&r), [(Some(0), Some(6))]);
        assert_eq!(
            r.load_buckets,
            [ResourceLoadBucket {
                target,
                bucket_id,
                bucket_start_s: SchedTime(0),
                bucket_end_s: SchedTime(7),
                capacity_seconds: 12,
                load_seconds: 6,
            }]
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
}
