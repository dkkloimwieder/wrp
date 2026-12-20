//! Finite-capacity forward dispatch (section 4.4).

use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::crp::{Placement, Projection, Window};
use crate::validate::{Validated, op_sort_key};
use crate::{
    BookingPhase, Direction, DispatchPolicy, ExceptionType, ExtKey, LoadTarget,
    MaterialConstraintMode, MaterialStatus, OpKey, PinnedState, ResourceBooking, ResourceSelector,
    RunDuration, SchedError, SchedTime, ScheduleConfig, SchedulingResult, SchedulingSnapshot,
    TimeInterval, crp, intervals, pin,
};

/// Reserves pinned windows from time zero, then dispatches ready work (K1–K8, K14).
///
/// # Errors
///
/// Return an error for a pin outside the horizon or unrepresentable
/// arithmetic. Infeasible placements are operation outcomes.
pub(crate) fn schedule(
    snapshot: &SchedulingSnapshot,
    view: &Validated<'_>,
) -> Result<SchedulingResult, SchedError> {
    let config = &snapshot.config;
    let mut placements = pin::placements(view, config.horizon_end_s)?;
    let mut occupied = Occupancy::new();
    for (key, pin) in &placements {
        let Ok((start, end)) = pin.window else {
            unreachable!("a pinned operation must have a window for {key:?}");
        };
        // All bookings of a pin name the same resource.
        let Some(booking) = pin.bookings.first() else {
            continue;
        };
        let LoadTarget::Resource(id) = &booking.target else {
            unreachable!("a pin must book an individual resource");
        };
        if end > SchedTime(0) {
            occupied.entry(id.clone()).or_default().push(TimeInterval {
                start_s: start.max(SchedTime(0)),
                end_s: end,
            });
        }
    }
    for busy in occupied.values_mut() {
        busy.sort_unstable();
        *busy = intervals::union(busy, &[]);
    }

    let baselines = crp::baselines(view, config, &placements)?;
    let mut pending = BTreeMap::new();
    let mut ready = BTreeMap::new();
    for (rank, key) in pick_order(view, config.dispatch_policy, &placements)?
        .into_iter()
        .enumerate()
    {
        // A pin already has an end, irrespective of its own predecessors.
        let count = view.predecessors[key]
            .iter()
            .filter(|(p, _)| !placements.contains_key(p))
            .count();
        pending.insert(key, (rank, count));
        if count == 0 {
            ready.insert(rank, key);
        }
    }

    while let Some((_, key)) = ready.pop_first() {
        let placement = place(view, config, key, &placements, &mut occupied)?;
        let scheduled = placement.window.is_ok();
        placements.insert(key, placement);
        if !scheduled {
            continue;
        }
        for (succ, _) in &view.successors[key] {
            let Some((rank, count)) = pending.get_mut(succ) else {
                continue; // Pins have already released their successors.
            };
            *count = count.checked_sub(1).unwrap_or_else(|| {
                unreachable!("each outgoing edge must match a pending predecessor")
            });
            if *count == 0 {
                ready.insert(*rank, succ);
            }
        }
    }
    // Only successful placements release successors. Visit the blocked
    // remainder in graph order so each failure reaches its direct successors.
    for key in &view.topological_order {
        if !placements.contains_key(key) {
            assert!(
                view.predecessors[key]
                    .iter()
                    .any(|(p, _)| placements[p].window.is_err()),
                "dispatch missed a ready operation {key:?}"
            );
            placements.insert(
                key,
                unscheduled(view, key, ExceptionType::PredecessorUnscheduled)?,
            );
        }
    }
    crp::report(view, config, placements, &baselines)
}

// Assign each operation a unique rank once. Zero work outranks every pick,
// including when a zero-length chain becomes ready during dispatch.
fn pick_order<'v>(
    view: &'v Validated<'_>,
    policy: DispatchPolicy,
    pins: &BTreeMap<&OpKey, Placement>,
) -> Result<Vec<&'v OpKey>, SchedError> {
    let mut totals = BTreeMap::new();
    let mut ranked = Vec::new();
    // Routing edges guarantee reverse line order within each order.
    for key in view.topological_order.iter().rev() {
        let op = view.operations[key];
        let pin = pins.get(key);
        let mut work = 0;
        if policy == DispatchPolicy::CriticalRatio {
            let setup = pin.map_or(op.base_setup_seconds, |p| p.setup_seconds);
            // For a pool run in progress, K7 uses the first member's efficiency.
            let estimate_pool_run = matches!(op.pin, Some(PinnedState::InProgress { .. }))
                && matches!(op.run_duration, RunDuration::RatePerHour(_))
                && matches!(op.requirements[0].selector, ResourceSelector::Pool { .. });
            let run = match pin {
                Some(p) if !estimate_pool_run => p.run_seconds,
                _ => crp::unscheduled_run_seconds(view, key)?,
            };
            let total = totals.entry(&key.order_ref).or_insert(0_u64);
            *total = total.saturating_add(setup).saturating_add(run);
            work = *total;
        }
        if pin.is_none() {
            let has_work = op.base_setup_seconds > 0
                || match op.run_duration {
                    RunDuration::FixedSeconds(s) => s > 0,
                    RunDuration::RatePerHour(_) => !op.remaining_qty.is_zero(),
                };
            ranked.push((key, has_work, work));
        }
    }
    ranked.sort_unstable_by(|&(a, active_a, work_a), &(b, active_b, work_b)| {
        let left = view.orders[&a.order_ref];
        let right = view.orders[&b.order_ref];
        active_a
            .cmp(&active_b)
            .then_with(|| match policy {
                DispatchPolicy::Edd => Ordering::Equal,
                DispatchPolicy::PriorityEdd => left.priority.cmp(&right.priority),
                DispatchPolicy::CriticalRatio if !active_a => Ordering::Equal,
                DispatchPolicy::CriticalRatio => {
                    // Each product of an i64 due time and a u64 work total fits in i128.
                    (i128::from(left.due_s.0) * i128::from(work_b))
                        .cmp(&(i128::from(right.due_s.0) * i128::from(work_a)))
                }
                DispatchPolicy::SetupAwareEdd { .. } => {
                    unreachable!("validation rejects setup-aware dispatch")
                }
            })
            .then_with(|| left.due_s.cmp(&right.due_s))
            .then_with(|| op_sort_key(view, a).cmp(&op_sort_key(view, b)))
    });
    Ok(ranked.into_iter().map(|(key, _, _)| key).collect())
}

// Sorted, disjoint intervals covering whole operation windows at or after zero.
type Occupancy = BTreeMap<ExtKey, Vec<TimeInterval>>;

fn unscheduled(
    view: &Validated<'_>,
    key: &OpKey,
    reason: ExceptionType,
) -> Result<Placement, SchedError> {
    Ok(Placement {
        window: Err(reason),
        setup_seconds: view.operations[key].base_setup_seconds,
        run_seconds: crp::unscheduled_run_seconds(view, key)?,
        bookings: Vec::new(),
        waited: false,
    })
}

fn place(
    view: &Validated<'_>,
    config: &ScheduleConfig,
    key: &OpKey,
    placements: &BTreeMap<&OpKey, Placement>,
    occupied: &mut Occupancy,
) -> Result<Placement, SchedError> {
    let op = view.operations[key];
    let finish = |pred: &OpKey| placements[pred].window.ok().map(|(_, end)| end);
    let material = config.material_mode == MaterialConstraintMode::On;
    if material && op.material_status == MaterialStatus::UnknownBlocked {
        return unscheduled(view, key, ExceptionType::MaterialUnavailable);
    }
    let candidates = crp::projections(view, key)?;
    if candidates.is_empty() {
        return unscheduled(view, key, ExceptionType::NoQualifiedResource);
    }
    let horizon = config.horizon_end_s;
    let Some(mut start) = crp::earliest_without_material(view, key, horizon, finish) else {
        return unscheduled(view, key, ExceptionType::UnschedulableWindow);
    };
    if material && let MaterialStatus::ReadyAt(ready) = op.material_status {
        start = start.max(ready);
    }
    if start > horizon {
        return unscheduled(view, key, ExceptionType::UnschedulableWindow);
    }

    let mut free = None;
    let mut best: Option<(Projection<'_>, Window)> = None;
    // Projections are in durable-key order, so keep the first exact tie.
    for candidate in candidates {
        let Some(window) = candidate.place(Direction::Forward, start) else {
            continue;
        };
        let times = (window.end, window.start);
        free = Some(free.map_or(times, |old| times.min(old)));
        let busy = occupied
            .get(candidate.resource_id)
            .map_or(&[][..], Vec::as_slice);
        let Some(w) = avoid_collisions(candidate, window, busy) else {
            continue;
        };
        if best
            .as_ref()
            .is_none_or(|(_, old)| (w.end, w.start) < (old.end, old.start))
        {
            best = Some((candidate, w));
        }
    }
    let Some((winner, w)) = best else {
        return unscheduled(view, key, ExceptionType::UnschedulableWindow);
    };
    if w.start < w.end {
        let busy = occupied.entry(winner.resource_id.clone()).or_default();
        // Merge touching neighbors so a run of consecutive jobs costs one retry.
        let first = busy.partition_point(|i| i.end_s < w.start);
        let limit = busy.partition_point(|i| i.start_s <= w.end);
        let mut span = TimeInterval {
            start_s: w.start,
            end_s: w.end,
        };
        for neighbor in &busy[first..limit] {
            span.start_s = span.start_s.min(neighbor.start_s);
            span.end_s = span.end_s.max(neighbor.end_s);
        }
        busy.splice(first..limit, [span]);
    }
    let mut bookings = Vec::new();
    for (phase, segments) in [(BookingPhase::Setup, w.setup), (BookingPhase::Run, w.run)] {
        bookings.extend(segments.into_iter().map(|segment| ResourceBooking {
            op_key: key.clone(),
            req_line_number: op.requirements[0].line_number,
            target: LoadTarget::Resource(winner.resource_id.clone()),
            phase,
            quantity: op.requirements[0].quantity,
            start_s: segment.start_s,
            end_s: segment.end_s,
        }));
    }
    Ok(Placement {
        window: Ok((w.start, w.end)),
        setup_seconds: op.base_setup_seconds,
        run_seconds: winner.run_seconds,
        bookings,
        waited: free != Some((w.end, w.start)),
    })
}

fn avoid_collisions(
    candidate: Projection<'_>,
    mut window: Window,
    busy: &[TimeInterval],
) -> Option<Window> {
    if window.start == window.end {
        return Some(window);
    }
    let first = busy.partition_point(|i| i.end_s <= window.start);
    for interval in &busy[first..] {
        if window.end <= interval.start_s {
            break;
        }
        if window.start < interval.end_s {
            // Delaying either phase cannot advance the finish, so every
            // remaining start before this interval ends would still collide.
            window = candidate.place(Direction::Forward, interval.end_s)?;
        }
    }
    Some(window)
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use crate::fixture::{SnapshotBuilder, in_progress, op_key, operation};
    use crate::{
        BookingPhase, CapacityMode, Direction, DispatchPolicy, EdgeLag, ExceptionType, ExtKey,
        LoadTarget, MaterialConstraintMode, MaterialStatus, OperationScheduleStatus, PinnedBooking,
        PinnedState, ResourceSelector, RunDuration, SchedError, SchedOperation, SchedTime,
        SchedulingResult, SchedulingSnapshot, schedule,
    };

    fn shop(windows: &[(i64, i64)]) -> (SnapshotBuilder, ExtKey) {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::On, 20);
        let shifts = b.calendar("shifts", windows);
        let machine = b.resource("machine", &shifts);
        (b, machine)
    }

    fn finite(b: SnapshotBuilder, policy: DispatchPolicy) -> SchedulingSnapshot {
        let mut s = b.build();
        s.config.capacity_mode = CapacityMode::Finite;
        s.config.dispatch_policy = policy;
        s
    }

    fn job(machine: &ExtKey, seconds: u64) -> SchedOperation {
        operation(
            "work",
            1,
            ResourceSelector::Specific(machine.clone()),
            RunDuration::FixedSeconds(seconds),
        )
    }

    fn frozen(machine: &ExtKey, spans: &[(i64, i64)]) -> SchedOperation {
        let mut op = job(machine, 1);
        op.pin = Some(PinnedState::FrozenSchedule {
            start_s: SchedTime(spans[0].0),
            end_s: SchedTime(spans[spans.len() - 1].1),
            bookings: spans
                .iter()
                .map(|&(start, end)| PinnedBooking {
                    req_line_number: 1,
                    resource_id: machine.clone(),
                    phase: BookingPhase::Run,
                    quantity: 1,
                    start_s: SchedTime(start),
                    end_s: SchedTime(end),
                })
                .collect(),
        });
        op
    }

    // Rows in canonical order, regardless of dispatch order.
    fn windows(r: &SchedulingResult) -> Vec<Option<(i64, i64)>> {
        r.operations
            .iter()
            .map(|op| {
                op.scheduled_start_s
                    .zip(op.scheduled_end_s)
                    .map(|(s, e)| (s.0, e.0))
            })
            .collect()
    }

    #[test]
    fn three_policies_on_one_machine() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("A", 10, [job(&m, 6)]);
        let second = b.order("B", 8, [job(&m, 4)]);
        let mut s = finite(b, DispatchPolicy::Edd);
        s.orders[0].priority = 5;
        s.orders[1].priority = 9;
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [Some((4, 10)), Some((0, 4))]);
        assert!(r.exceptions.is_empty());

        // A has lower priority number and lower ratio (10/6 < 8/4).
        for policy in [DispatchPolicy::PriorityEdd, DispatchPolicy::CriticalRatio] {
            s.config.dispatch_policy = policy;
            let r = schedule(&s)?;
            assert_eq!(windows(&r), [Some((0, 6)), Some((6, 10))]);
            assert_eq!(r.operations[1].tardiness_seconds, 2);
            assert_eq!(
                r.operations[1].blocking_reason,
                Some(ExceptionType::CapacityConstrained)
            );
            assert_eq!(r.exceptions.len(), 2);
            for (e, kind) in r.exceptions.iter().zip([
                ExceptionType::CapacityConstrained,
                ExceptionType::LateFinish,
            ]) {
                assert_eq!(e.exception_type, kind);
                assert_eq!(e.op_key, Some(op_key(&second, "work")));
                assert_eq!(e.timestamp_s, Some(SchedTime(10)));
                assert_eq!(e.target, None);
            }
        }
        Ok(())
    }

    #[test]
    fn ratio_counts_later_setup_and_first_pool_members_run() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let shifts = b.calendar("pool", &[(0, 20)]);
        let slow = b.resource("a", &shifts);
        let fast = b.resource("z", &shifts);
        let pool = b.pool("both", &[fast.clone(), slow]);
        let mut finish = operation(
            "finish",
            2,
            pool,
            RunDuration::RatePerHour(Decimal::from(600)),
        );
        finish.base_setup_seconds = 2;
        b.order("A", 18, [finish, job(&m, 2)]);
        b.order("B", 8, [job(&m, 4)]);
        let mut s = finite(b, DispatchPolicy::CriticalRatio);
        s.resources[2].efficiency_factor = Decimal::from(2);
        // 18/(2+2+6) < 8/4. Dispatch actually uses the faster 3 s run.
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [Some((0, 2)), Some((2, 7)), Some((2, 6))]);
        assert_eq!(r.operations[1].run_seconds, 3);
        assert_eq!(r.bookings[2].target, LoadTarget::Resource(fast));
        Ok(())
    }

    #[test]
    fn ratio_uses_first_pool_member_for_rate_in_progress() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let shifts = b.calendar("open", &[(0, 4)]);
        let m = b.resource("M", &shifts);
        let n = b.resource("N", &shifts);
        let pool = b.pool("both", &[n.clone(), m.clone()]);
        let mut finish = operation(
            "finish",
            2,
            pool,
            RunDuration::RatePerHour(Decimal::from(1800)),
        );
        finish.base_setup_seconds = 1;
        finish.pin = Some(in_progress(&n, -1, 0));
        b.order("A", 4, [job(&m, 1), finish]);
        b.order("B", 3, [job(&m, 2)]);
        let mut s = finite(b, DispatchPolicy::CriticalRatio);
        s.resources[1].efficiency_factor = Decimal::from(2);

        // M needs 2 s, so 4/(1+2) < 3/2. The actual pin on N needs only 1 s.
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [Some((0, 1)), Some((-1, 1)), Some((1, 3))]);
        assert_eq!(r.operations[1].status, OperationScheduleStatus::Pinned);
        assert_eq!(r.bookings[1].target, LoadTarget::Resource(n));

        // Completed setup adds nothing, so 5/(1+2) > 3/2.
        s.orders[0].due_s = SchedTime(5);
        assert_eq!(
            windows(&schedule(&s)?),
            [Some((2, 3)), Some((-1, 1)), Some((0, 2))]
        );
        Ok(())
    }

    #[test]
    fn ratio_counts_only_remaining_fixed_work_in_progress() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 4)]);
        let shifts = b.calendar("other", &[(0, 4)]);
        let n = b.resource("other", &shifts);
        let pool = b.pool("both", &[m.clone(), n.clone()]);
        let mut finish = operation("finish", 2, pool, RunDuration::FixedSeconds(3));
        finish.pin = Some(in_progress(&n, -2, 2));
        b.order("A", 4, [job(&m, 1), finish]);
        b.order("B", 3, [job(&m, 2)]);
        // A has one second left on the pin, so 4/(1+1) > 3/2.
        let r = schedule(&finite(b, DispatchPolicy::CriticalRatio))?;
        assert_eq!(windows(&r), [Some((2, 3)), Some((-2, 1)), Some((0, 2))]);
        Ok(())
    }

    #[test]
    fn ratio_uses_later_pinned_work_instead_of_nominal_duration() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let mut first = job(&m, 2);
        first.line_number = 0;
        first.op_id = ExtKey("first".into());
        first.durable_key = "first".into();
        b.order("A", 14, [first, frozen(&m, &[(8, 14)])]);
        b.order("B", 8, [job(&m, 4)]);
        // 14/(2+6) < 8/4, whereas the pin's nominal duration is only 1 s.
        let r = schedule(&finite(b, DispatchPolicy::CriticalRatio))?;
        assert_eq!(windows(&r), [Some((0, 2)), Some((8, 14)), Some((2, 6))]);
        Ok(())
    }

    #[test]
    fn ratio_compares_signed_due_times_exactly() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("A", 0, [job(&m, 1)]);
        b.order("B", -3, [job(&m, 6)]);
        b.order("C", -2, [job(&m, 3)]);
        // -2/3 < -3/6 < 0, even though integer division gives three zeros.
        let r = schedule(&finite(b, DispatchPolicy::CriticalRatio))?;
        assert_eq!(windows(&r), [Some((9, 10)), Some((3, 9)), Some((0, 3))]);
        Ok(())
    }

    #[test]
    fn equal_keys_use_due_then_business_order_despite_reversed_ids() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("id1", 4, [job(&m, 2)]);
        b.order("id2", 4, [job(&m, 2)]);
        b.order("id3", 8, [job(&m, 4)]);
        let mut s = finite(b, DispatchPolicy::CriticalRatio);
        for (order, name) in s.orders.iter_mut().zip(["C", "B", "A"]) {
            order.durable_key = name.into();
        }
        // All ratios are 2. B and C are due first, then A.
        for policy in [
            DispatchPolicy::CriticalRatio,
            DispatchPolicy::PriorityEdd,
            DispatchPolicy::Edd,
        ] {
            s.config.dispatch_policy = policy;
            let r = schedule(&s)?;
            assert_eq!(windows(&r), [Some((4, 8)), Some((0, 2)), Some((2, 4))]);
            s.orders.reverse();
            assert_eq!(schedule(&s)?, r);
        }
        Ok(())
    }

    #[test]
    fn ratio_distinguishes_work_one_second_above_i64_max() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, i64::MAX)]);
        b.config(Direction::Forward, MaterialConstraintMode::On, i64::MAX);
        let seconds = i64::MAX.unsigned_abs();
        let later = operation(
            "later",
            2,
            ResourceSelector::Specific(m.clone()),
            RunDuration::FixedSeconds(seconds),
        );
        b.order("A", 1, [job(&m, seconds)]);
        b.order("B", 1, [job(&m, 1), later]);
        // With M = i64::MAX, 1/(M+1) < 1/M. After B starts, neither M-second run fits.
        let r = schedule(&finite(b, DispatchPolicy::CriticalRatio))?;
        assert_eq!(windows(&r), [None, Some((0, 1)), None]);
        assert_eq!(r.operations[0].status, OperationScheduleStatus::Unscheduled);
        assert_eq!(
            r.operations[0].blocking_reason,
            Some(ExceptionType::UnschedulableWindow)
        );
        Ok(())
    }

    #[test]
    fn huge_fixed_work_saturates_before_ratio_comparison() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let mut huge = operation(
            "later",
            2,
            ResourceSelector::Specific(m.clone()),
            RunDuration::FixedSeconds(u64::MAX),
        );
        huge.base_setup_seconds = u64::MAX;
        b.order("A", i64::MAX, [job(&m, 2), huge.clone()]);
        b.order("B", i64::MAX, [job(&m, 1), huge]);
        b.order("C", i64::MIN, [job(&m, 1)]);
        // C first, then A and B tie because both totals exceed u64::MAX.
        let r = schedule(&finite(b, DispatchPolicy::CriticalRatio))?;
        assert_eq!(
            windows(&r),
            [Some((1, 3)), None, Some((3, 4)), None, Some((0, 1))]
        );
        assert_eq!(r.operations[1].run_seconds, u64::MAX);
        assert_eq!(
            r.operations[1].blocking_reason,
            Some(ExceptionType::UnschedulableWindow)
        );
        Ok(())
    }

    #[test]
    fn use_the_gap_before_a_pin_without_splitting_around_it() -> Result<(), SchedError> {
        for interruptible in [false, true] {
            let (mut b, m) = shop(&[(0, 20)]);
            let mut long = job(&m, 6);
            long.run_interruptible = interruptible;
            b.order("A", 10, [long]);
            let mut short = job(&m, 4);
            short.run_interruptible = interruptible;
            b.order("B", 12, [short]);
            b.order("P", 20, [frozen(&m, &[(5, 9)])]);
            let r = schedule(&finite(b, DispatchPolicy::Edd))?;
            assert_eq!(windows(&r), [Some((9, 15)), Some((0, 4)), Some((5, 9))]);
        }
        Ok(())
    }

    #[test]
    fn wall_clock_pin_inside_shift_break_blocks_the_whole_window() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 4), (8, 20)]);
        b.order("A", 20, [job(&m, 6)]);
        b.order("P", 20, [frozen(&m, &[(5, 7)])]);
        // Without the pin the run would span [0,10), crossing [5,7).
        let r = schedule(&finite(b, DispatchPolicy::Edd))?;
        assert_eq!(windows(&r), [Some((8, 14)), Some((5, 7))]);
        Ok(())
    }

    #[test]
    fn open_seconds_between_setup_and_run_are_held_but_not_loaded() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 4), (6, 12)]);
        let mut work = job(&m, 5);
        work.run_interruptible = false;
        work.base_setup_seconds = 2;
        b.order("A", 11, [work]);
        b.order("B", 12, [job(&m, 2)]);
        b.bucket("day", 0, 12);
        // Setup [0,2), run [6,11). Only one second is free after A.
        let r = schedule(&finite(b, DispatchPolicy::Edd))?;
        assert_eq!(windows(&r), [Some((0, 11)), None]);
        assert_eq!(
            r.operations[1].blocking_reason,
            Some(ExceptionType::UnschedulableWindow)
        );
        assert_eq!(r.load_buckets[0].load_seconds, 7);
        Ok(())
    }

    #[test]
    fn overlapping_pins_hold_the_entire_frozen_window() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("A", 10, [job(&m, 4)]);
        b.order("P", 20, [frozen(&m, &[(-3, 2), (6, 9)])]);
        b.order("Q", 20, [frozen(&m, &[(1, 2)])]);
        let r = schedule(&finite(b, DispatchPolicy::Edd))?;
        // Q overlaps P's first booking. P still holds [2,6) until its run resumes.
        assert_eq!(windows(&r), [Some((9, 13)), Some((-3, 9)), Some((1, 2))]);
        Ok(())
    }

    #[test]
    fn frozen_gap_across_zero_is_reserved_from_zero() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("A", 20, [job(&m, 4)]);
        b.order("P", 20, [frozen(&m, &[(-3, -1), (6, 9)])]);
        b.order("Q", 20, [frozen(&m, &[(4, 5)])]);
        let r = schedule(&finite(b, DispatchPolicy::Edd))?;
        assert_eq!(windows(&r), [Some((9, 13)), Some((-3, 9)), Some((4, 5))]);
        // Q is inside P's window but their bookings are disjoint.
        assert!(r.exceptions.is_empty());
        Ok(())
    }

    #[test]
    fn in_progress_run_holds_the_machine_across_a_break() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 2), (5, 20)]);
        let mut p = job(&m, 6);
        p.pin = Some(in_progress(&m, -1, 1));
        b.order("P", 20, [p]);
        b.order("A", 20, [job(&m, 3)]);
        // Five seconds remain, using [0,2) and [5,8). The break is closed to A too.
        let r = schedule(&finite(b, DispatchPolicy::Edd))?;
        assert_eq!(windows(&r), [Some((8, 11)), Some((-1, 8))]);
        Ok(())
    }

    #[test]
    fn in_progress_pin_with_no_remaining_work_holds_nothing() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let mut p = job(&m, 2);
        p.pin = Some(in_progress(&m, -2, 2));
        b.order("P", 20, [p]);
        b.order("A", 20, [job(&m, 3)]);
        let r = schedule(&finite(b, DispatchPolicy::Edd))?;
        assert_eq!(windows(&r), [Some((0, 3)), Some((-2, 0))]);
        assert_eq!(r.bookings.len(), 1);
        Ok(())
    }

    #[test]
    fn equal_pool_jobs_use_both_members_and_load_each_separately() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("open", &[(0, 20)]);
        let a = b.resource("id2", &cal);
        let z = b.resource("id1", &cal);
        let pool = b.pool("pool", &[z.clone(), a.clone()]);
        b.bucket("day", 0, 20);
        for name in ["C", "B", "A"] {
            b.order(
                name,
                20,
                [operation(
                    "cut",
                    1,
                    pool.clone(),
                    RunDuration::FixedSeconds(4),
                )],
            );
        }
        let mut s = finite(b, DispatchPolicy::Edd);
        s.resources[0].durable_key = "a".into();
        s.resources[1].durable_key = "z".into();
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [Some((0, 4)), Some((0, 4)), Some((4, 8))]);
        let a = LoadTarget::Resource(a);
        let z = LoadTarget::Resource(z);
        assert_eq!(
            r.bookings.iter().map(|b| &b.target).collect::<Vec<_>>(),
            [&a, &z, &a]
        );
        assert_eq!(
            r.load_buckets
                .iter()
                .map(|l| (&l.target, l.load_seconds, l.capacity_seconds))
                .collect::<Vec<_>>(),
            [(&a, 8, 20), (&z, 4, 20)]
        );
        s.resource_groups[0].member_resource_ids.reverse();
        s.resources.reverse();
        s.orders.reverse();
        assert_eq!(schedule(&s)?, r);
        Ok(())
    }

    #[test]
    fn pool_uses_earliest_end_then_start_and_compares_wait_to_best_free_member()
    -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("open", &[(0, 20)]);
        let fast = b.resource("a", &cal);
        let slow = b.resource("b", &cal);
        let shut = b.calendar("shut", &[]);
        let closed = b.resource("c", &shut);
        let pool = b.pool("pool", &[closed, slow.clone(), fast.clone()]);
        b.order(
            "A",
            5,
            [operation(
                "cut",
                1,
                pool,
                RunDuration::RatePerHour(Decimal::from(600)),
            )],
        );
        b.order("P", 20, [frozen(&fast, &[(0, 3)])]);
        let mut s = finite(b, DispatchPolicy::Edd);
        s.resources[0].efficiency_factor = Decimal::from(2);
        s.resources[2].efficiency_factor = Decimal::from(10);
        // Slow [0,6) beats fast [3,6). The free choice was fast [0,3).
        let r = schedule(&s)?;
        assert_eq!(windows(&r)[0], Some((0, 6)));
        assert_eq!(r.bookings[0].target, LoadTarget::Resource(slow));
        assert_eq!(r.operations[0].run_seconds, 6);
        assert_eq!(
            r.operations[0].blocking_reason,
            Some(ExceptionType::CapacityConstrained)
        );

        s.orders[1].operations[0] = frozen(&fast, &[(0, 2)]);
        let r = schedule(&s)?;
        assert_eq!(windows(&r)[0], Some((2, 5)));
        assert_eq!(r.bookings[0].target, LoadTarget::Resource(fast));
        assert_eq!(r.operations[0].run_seconds, 3);
        Ok(())
    }

    #[test]
    fn no_fit_reports_first_members_run_even_if_closed() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let shut = b.calendar("shut", &[]);
        let open = b.calendar("short", &[(0, 5)]);
        let a = b.resource("a", &shut);
        let z = b.resource("z", &open);
        let pool = b.pool("pool", &[z, a]);
        b.order(
            "A",
            10,
            [operation(
                "cut",
                1,
                pool,
                RunDuration::RatePerHour(Decimal::from(600)),
            )],
        );
        let mut s = finite(b, DispatchPolicy::Edd);
        s.resources[0].efficiency_factor = Decimal::from(2);
        // Open member needs 6 s. Closed member would need 3 s.
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [None]);
        assert_eq!(
            r.operations[0].blocking_reason,
            Some(ExceptionType::UnschedulableWindow)
        );
        assert_eq!(r.operations[0].run_seconds, 3);
        s.calendars[1].intervals.clear();
        let r = schedule(&s)?;
        assert_eq!(
            r.operations[0].blocking_reason,
            Some(ExceptionType::NoQualifiedResource)
        );
        Ok(())
    }

    #[test]
    fn zero_chain_releases_urgent_successor_before_the_next_pick() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("A", 10, [job(&m, 4)]);
        let mut zero = job(&m, 0);
        zero.material_status = MaterialStatus::ReadyAt(SchedTime(2));
        let second = operation(
            "second",
            2,
            ResourceSelector::Specific(m.clone()),
            RunDuration::FixedSeconds(0),
        );
        let chain = b.order("Z", 20, [zero, second]);
        let urgent = b.order("B", 6, [job(&m, 2)]);
        b.edge(
            op_key(&chain, "second"),
            op_key(&urgent, "work"),
            EdgeLag::WallSeconds(0),
        );
        b.order("P", 20, [frozen(&m, &[(0, 3)])]);
        let mut snapshot = finite(b, DispatchPolicy::Edd);
        for policy in [DispatchPolicy::Edd, DispatchPolicy::CriticalRatio] {
            snapshot.config.dispatch_policy = policy;
            if policy == DispatchPolicy::CriticalRatio {
                // A wins at 10/4 < 6/2. At 14/4 it must yield to the newly ready B.
                assert_eq!(
                    windows(&schedule(&snapshot)?),
                    [
                        Some((3, 7)),
                        Some((7, 9)),
                        Some((0, 3)),
                        Some((2, 2)),
                        Some((2, 2))
                    ]
                );
                snapshot.orders[0].due_s = SchedTime(14);
            }
            let r = schedule(&snapshot)?;
            assert_eq!(
                windows(&r),
                [
                    Some((5, 9)),
                    Some((3, 5)),
                    Some((0, 3)),
                    Some((2, 2)),
                    Some((2, 2))
                ]
            );
            assert_eq!(r.bookings.len(), 3);
            assert!(
                r.operations[3..]
                    .iter()
                    .all(|o| o.status == OperationScheduleStatus::Scheduled)
            );
        }
        Ok(())
    }

    #[test]
    fn zero_work_needs_no_open_second_but_must_be_inside_horizon() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[]);
        b.order("A", 20, [job(&m, 0)]);
        b.order("B", 21, [job(&m, 0)]);
        let mut s = finite(b, DispatchPolicy::Edd);
        s.orders[0].earliest_start_s = Some(SchedTime(20));
        s.orders[1].earliest_start_s = Some(SchedTime(21));
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [Some((20, 20)), None]);
        assert!(r.bookings.is_empty());
        assert_eq!(
            r.operations[1].blocking_reason,
            Some(ExceptionType::UnschedulableWindow)
        );
        Ok(())
    }

    #[test]
    fn unscheduled_reasons_take_precedence_and_stop_at_pin() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let empty = b.pool("empty", &[]);
        let mut blocked = operation("work", 1, empty.clone(), RunDuration::FixedSeconds(1));
        blocked.material_status = MaterialStatus::UnknownBlocked;
        let a = b.order("A", 20, [blocked.clone()]);
        let c = b.order("C", 20, [blocked]);
        let d = b.order(
            "D",
            20,
            [operation("work", 1, empty, RunDuration::FixedSeconds(1))],
        );
        let p = b.order("P", 20, [frozen(&m, &[(5, 9)])]);
        let s = b.order("S", 20, [job(&m, 2)]);
        for (from, to) in [(&a, &c), (&c, &p), (&p, &s)] {
            b.edge(
                op_key(from, "work"),
                op_key(to, "work"),
                EdgeLag::WallSeconds(1),
            );
        }
        // No member takes precedence over an impossible lag.
        b.edge(
            op_key(&p, "work"),
            op_key(&d, "work"),
            EdgeLag::WallSeconds(20),
        );
        let mut snapshot = finite(b, DispatchPolicy::Edd);
        let r = schedule(&snapshot)?;
        assert_eq!(
            windows(&r),
            [None, None, None, Some((5, 9)), Some((10, 12))]
        );
        assert_eq!(
            r.operations[0].blocking_reason,
            Some(ExceptionType::MaterialUnavailable)
        );
        assert_eq!(
            r.operations[1].blocking_reason,
            Some(ExceptionType::PredecessorUnscheduled)
        );
        assert_eq!(
            r.operations[2].blocking_reason,
            Some(ExceptionType::NoQualifiedResource)
        );
        assert_eq!(r.operations[3].status, OperationScheduleStatus::Pinned);
        assert!(
            r.exceptions
                .iter()
                .any(|e| e.exception_type == ExceptionType::PinnedPrecedenceViolation)
        );
        snapshot.config.material_mode = MaterialConstraintMode::Off;
        let r = schedule(&snapshot)?;
        assert_eq!(
            r.operations[0].blocking_reason,
            Some(ExceptionType::NoQualifiedResource)
        );
        Ok(())
    }

    #[test]
    fn finite_failure_blocks_a_successor_even_when_material_is_missing() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("A", 12, [job(&m, 12)]);
        let mut next = operation(
            "next",
            2,
            ResourceSelector::Specific(m.clone()),
            RunDuration::FixedSeconds(1),
        );
        next.material_status = MaterialStatus::UnknownBlocked;
        b.order("B", 20, [job(&m, 10), next]);
        let r = schedule(&finite(b, DispatchPolicy::Edd))?;
        assert_eq!(windows(&r), [Some((0, 12)), None, None]);
        assert_eq!(
            r.operations[1].blocking_reason,
            Some(ExceptionType::UnschedulableWindow)
        );
        assert_eq!(
            r.operations[2].blocking_reason,
            Some(ExceptionType::PredecessorUnscheduled)
        );
        Ok(())
    }

    #[test]
    fn successor_waits_for_both_predecessors_and_every_lag() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let a = b.order("A", 5, [job(&m, 2)]);
        let b_order = b.order("B", 12, [job(&m, 4)]);
        let c = b.order("C", 3, [job(&m, 1)]);
        for (pred, lag) in [(&a, 3), (&b_order, 4), (&b_order, 1)] {
            b.edge(
                op_key(pred, "work"),
                op_key(&c, "work"),
                EdgeLag::WallSeconds(lag),
            );
        }
        // C is most urgent but cannot start before max(2+3, 6+4, 6+1).
        let r = schedule(&finite(b, DispatchPolicy::Edd))?;
        assert_eq!(windows(&r), [Some((0, 2)), Some((2, 6)), Some((10, 11))]);
        Ok(())
    }

    #[test]
    fn material_ready_and_insufficient_lead_time_outrank_contention() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let mut op = job(&m, 3);
        op.material_status = MaterialStatus::ReadyAt(SchedTime(4));
        b.order("A", 2, [op.clone()]);
        b.order("B", 6, [op]);
        let mut s = finite(b, DispatchPolicy::Edd);
        // Both finish at 3 without material or bookings, at 7 with material alone.
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [Some((4, 7)), Some((7, 10))]);
        assert_eq!(
            r.operations[0].blocking_reason,
            Some(ExceptionType::InsufficientLeadTime)
        );
        assert_eq!(
            r.operations[1].blocking_reason,
            Some(ExceptionType::MaterialDelayed)
        );
        s.config.material_mode = MaterialConstraintMode::Off;
        assert_eq!(windows(&schedule(&s)?), [Some((0, 3)), Some((3, 6))]);
        Ok(())
    }

    #[test]
    fn calendar_gap_after_delayed_predecessor_is_not_capacity_wait() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let cal = b.calendar("split", &[(0, 4), (10, 20)]);
        let next = b.resource("next", &cal);
        b.order("A", 3, [job(&m, 3)]);
        let pred = b.order("B", 7, [job(&m, 2)]);
        let succ = b.order("C", 7, [job(&next, 2)]);
        b.edge(
            op_key(&pred, "work"),
            op_key(&succ, "work"),
            EdgeLag::WallSeconds(0),
        );
        // Without A, C fits [2,4). From B's finite end 5, even idle C starts at 10.
        let r = schedule(&finite(b, DispatchPolicy::Edd))?;
        assert_eq!(windows(&r), [Some((0, 3)), Some((3, 5)), Some((10, 12))]);
        assert_eq!(
            r.operations[1].blocking_reason,
            Some(ExceptionType::CapacityConstrained)
        );
        assert_eq!(
            r.operations[2].blocking_reason,
            Some(ExceptionType::PredecessorDelayed)
        );
        Ok(())
    }
}
