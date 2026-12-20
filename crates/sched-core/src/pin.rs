//! Rows, bookings and exceptions of pinned operations in both modes (K9–K11).

use std::collections::BTreeMap;

use crate::crp::Placement;
use crate::validate::{Validated, op_sort_key};
use crate::{
    BookingPhase, ExceptionType, LoadTarget, MaterialConstraintMode, MaterialStatus, OpKey,
    PinnedState, ResourceBooking, RunDuration, SchedError, SchedException, SchedTime,
    ScheduleConfig, TimeInterval, crp, duration, error, intervals,
};

/// Places every pinned operation, keyed by operation (K9, K15).
///
/// A frozen schedule keeps its envelope and bookings as given. Work in
/// progress keeps its actual start. Project the remaining setup from the
/// origin, then the run from the end of setup. Interruptible phases use the
/// assigned resource's calendar and other phases use wall-clock time.
/// No predecessor, material or other booking moves a pin.
///
/// # Errors
///
/// Return an invalid snapshot for the first pin in canonical order that
/// ends after the horizon. Name its order and operation by durable key and
/// give the missing seconds (K10). Return an invalid duration for work that
/// cannot be represented.
pub(crate) fn placements<'v>(
    view: &'v Validated<'_>,
    horizon_end_s: SchedTime,
) -> Result<BTreeMap<&'v OpKey, Placement>, SchedError> {
    let mut pins: Vec<_> = view
        .operations
        .iter()
        .filter_map(|(key, op)| Some((key, *op, op.pin.as_ref()?)))
        .collect();
    pins.sort_unstable_by_key(|(key, _, _)| op_sort_key(view, key));
    let mut result = BTreeMap::new();
    let wall = [TimeInterval {
        start_s: SchedTime(0),
        end_s: horizon_end_s,
    }];
    for (key, op, pin) in pins {
        let (order, _, name) = op_sort_key(view, key);
        let shortfall = |seconds: u128| {
            let unit = if seconds == 1 { "second" } else { "seconds" };
            error::invalid_snapshot(match pin {
                PinnedState::FrozenSchedule { .. } => {
                    format!("{order}/{name}: frozen pin ends {seconds} {unit} after the horizon")
                }
                PinnedState::InProgress { .. } => {
                    format!("{order}/{name}: pin exceeds horizon by {seconds} {unit} of work")
                }
            })
        };
        let mut bookings = Vec::new();
        let (start, end, setup_seconds, run_seconds) = match pin {
            PinnedState::FrozenSchedule {
                start_s,
                end_s,
                bookings: frozen,
            } => {
                if *end_s > horizon_end_s {
                    return Err(shortfall(u128::from(end_s.0.abs_diff(horizon_end_s.0))));
                }
                let mut setup = 0_u64;
                let mut run = 0_u64;
                for b in frozen {
                    let total = match b.phase {
                        BookingPhase::Setup => &mut setup,
                        BookingPhase::Run => &mut run,
                    };
                    *total = total
                        .checked_add(b.end_s.0.abs_diff(b.start_s.0))
                        .ok_or_else(|| {
                            error::invalid_duration(format!(
                                "{order}/{name}: frozen work exceeds u64"
                            ))
                        })?;
                    bookings.push(ResourceBooking {
                        op_key: key.clone(),
                        req_line_number: b.req_line_number,
                        target: LoadTarget::Resource(b.resource_id.clone()),
                        phase: b.phase,
                        quantity: b.quantity,
                        start_s: b.start_s,
                        end_s: b.end_s,
                    });
                }
                (*start_s, *end_s, setup, run)
            }
            PinnedState::InProgress {
                actual_started_at_s,
                setup_complete,
                elapsed_setup_seconds,
                elapsed_run_seconds,
                assignments,
            } => {
                // Validation guarantees a single assignment to the primary.
                let assignment = &assignments[0];
                let resource = view.resources[&assignment.resource_id];
                let shifts = &view.calendars[&resource.calendar_id].intervals;
                let setup = if *setup_complete {
                    0
                } else {
                    op.base_setup_seconds.saturating_sub(*elapsed_setup_seconds)
                };
                let run = match op.run_duration {
                    RunDuration::FixedSeconds(total) => total.saturating_sub(*elapsed_run_seconds),
                    RunDuration::RatePerHour(_) => {
                        duration::run_seconds(order, op, resource.efficiency_factor)?
                    }
                };
                let mut end = SchedTime(0);
                for (phase, seconds, interruptible) in [
                    (BookingPhase::Setup, setup, op.setup_interruptible),
                    (BookingPhase::Run, run, op.run_interruptible),
                ] {
                    // The continuous wall calendar bounds even a u64::MAX remainder.
                    let calendar = if interruptible {
                        shifts.as_slice()
                    } else {
                        &wall
                    };
                    let Some(segments) =
                        intervals::project_forward(calendar, end, seconds, interruptible)
                    else {
                        let available = intervals::open_seconds(
                            calendar,
                            TimeInterval {
                                start_s: end,
                                end_s: horizon_end_s,
                            },
                        );
                        let later = if phase == BookingPhase::Setup { run } else { 0 };
                        // Two u64 remainders always fit in u128.
                        return Err(shortfall(
                            u128::from(seconds.abs_diff(available)) + u128::from(later),
                        ));
                    };
                    for segment in segments {
                        end = segment.end_s;
                        bookings.push(ResourceBooking {
                            op_key: key.clone(),
                            req_line_number: assignment.req_line_number,
                            target: LoadTarget::Resource(assignment.resource_id.clone()),
                            phase,
                            quantity: 1,
                            start_s: segment.start_s,
                            end_s: end,
                        });
                    }
                }
                (*actual_started_at_s, end, setup, run)
            }
        };
        result.insert(
            key,
            Placement {
                window: Ok((start, end)),
                setup_seconds,
                run_seconds,
                bookings,
                waited: false,
            },
        );
    }
    Ok(result)
}

/// Reports overlaps and violated constraints of pinned operations (K11, K18).
///
/// `placements` holds every operation of the run, so an absent finish means
/// an unscheduled predecessor. Overlaps compare only pinned bookings at or
/// after the origin. Lateness is not reported here.
pub(crate) fn exceptions(
    view: &Validated<'_>,
    config: &ScheduleConfig,
    placements: &BTreeMap<&OpKey, Placement>,
) -> Vec<SchedException> {
    let mut result = Vec::new();
    let mut bookings = Vec::new();
    for (&key, placement) in placements {
        let op = view.operations[key];
        if op.pin.is_none() {
            continue;
        }
        let Ok((start, _)) = placement.window else {
            unreachable!("a pinned operation must have a window for {key:?}");
        };
        bookings.extend(placement.bookings.iter().filter(|b| b.end_s.0 > 0));
        if view.predecessors[key].iter().any(|(pred, lag)| {
            placements[pred]
                .window
                .ok()
                .and_then(|(_, end)| {
                    duration::apply_lag(end, lag, crp::days(view, lag), config.horizon_end_s)
                })
                .is_none_or(|ready| ready > start)
        }) {
            result.push(crp::op_exception(
                key,
                ExceptionType::PinnedPrecedenceViolation,
                Some(start),
                None,
            ));
        }
        if config.material_mode == MaterialConstraintMode::On
            && match op.material_status {
                MaterialStatus::NotRequired => false,
                MaterialStatus::ReadyAt(t) => t > start,
                MaterialStatus::UnknownBlocked => true,
            }
        {
            result.push(crp::op_exception(
                key,
                ExceptionType::PinnedMaterialViolation,
                Some(start),
                None,
            ));
        }
    }

    // Among earlier bookings only the longest-reaching one can still need
    // its first overlap recorded. Every other active booking already met it.
    bookings.sort_unstable_by_key(|b| (&b.target, b.start_s));
    let mut first = BTreeMap::new();
    let mut longest: Option<&ResourceBooking> = None;
    for b in bookings {
        if let Some(prev) = longest
            && prev.target == b.target
            && prev.end_s > b.start_s
        {
            // A pin's own bookings are disjoint by validation and placement.
            for key in [&prev.op_key, &b.op_key] {
                first
                    .entry((key, &b.target))
                    .or_insert(b.start_s.max(SchedTime(0)));
            }
            if prev.end_s >= b.end_s {
                continue;
            }
        }
        longest = Some(b);
    }
    for ((key, target), start) in first {
        result.push(crp::op_exception(
            key,
            ExceptionType::PinnedOverlap,
            Some(start),
            Some(target.clone()),
        ));
    }
    result
}

#[cfg(test)]
mod tests {
    use crate::fixture::{SnapshotBuilder, op_key, operation};
    use crate::{
        BookingPhase::{self, Run, Setup},
        EdgeLag, ExceptionType, ExtKey, LoadTarget, MaterialConstraintMode, MaterialStatus,
        OperationScheduleStatus, PinnedAssignment, PinnedBooking, PinnedState, ResourceBooking,
        ResourceSelector, RunDuration, SchedError, SchedTime, SchedulingSnapshot, schedule,
        validate,
    };
    use rust_decimal::Decimal;

    fn frozen(segments: &[(BookingPhase, i64, i64)]) -> PinnedState {
        PinnedState::FrozenSchedule {
            start_s: SchedTime(segments[0].1),
            end_s: SchedTime(segments[segments.len() - 1].2),
            bookings: segments
                .iter()
                .map(|&(phase, start, end)| PinnedBooking {
                    req_line_number: 7,
                    resource_id: ExtKey("mill".into()),
                    phase,
                    quantity: 1,
                    start_s: SchedTime(start),
                    end_s: SchedTime(end),
                })
                .collect(),
        }
    }

    fn progress(complete: bool, setup: u64, run: u64) -> PinnedState {
        PinnedState::InProgress {
            actual_started_at_s: SchedTime(-8),
            setup_complete: complete,
            elapsed_setup_seconds: setup,
            elapsed_run_seconds: run,
            assignments: vec![PinnedAssignment {
                req_line_number: 7,
                resource_id: ExtKey("mill".into()),
            }],
        }
    }

    fn pinned(windows: &[(i64, i64)], pin: PinnedState) -> SchedulingSnapshot {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("shifts", windows);
        let mill = b.resource("mill", &cal);
        let mut op = operation(
            "cut",
            1,
            ResourceSelector::Specific(mill),
            RunDuration::FixedSeconds(6),
        );
        op.requirements[0].line_number = 7;
        op.base_setup_seconds = 5;
        op.pin = Some(pin);
        b.order("parts", 30, [op]);
        b.build()
    }

    fn check_work(
        s: &SchedulingSnapshot,
        times: (i64, i64),
        work: (u64, u64),
        segments: &[(BookingPhase, i64, i64)],
    ) -> Result<(), SchedError> {
        let view = validate::validate(s)?;
        let pins = super::placements(&view, s.config.horizon_end_s)?;
        let key = op_key(&s.orders[0].order_ref, "cut");
        assert_eq!(pins.len(), 1);
        let pin = &pins[&key];
        assert!(!pin.waited);
        assert_eq!(pin.window, Ok((SchedTime(times.0), SchedTime(times.1))));
        assert_eq!((pin.setup_seconds, pin.run_seconds), work);
        let expected: Vec<_> = segments
            .iter()
            .map(|&(phase, start, end)| ResourceBooking {
                op_key: key.clone(),
                req_line_number: 7,
                target: LoadTarget::Resource(ExtKey("mill".into())),
                phase,
                quantity: 1,
                start_s: SchedTime(start),
                end_s: SchedTime(end),
            })
            .collect();
        assert_eq!(pin.bookings, expected);
        Ok(())
    }

    #[test]
    fn frozen_keeps_past_and_straddling_bookings() -> Result<(), SchedError> {
        let segments = [(Setup, -9, -5), (Run, -3, 2), (Run, 2, 4)];
        let s = pinned(&[], frozen(&segments));
        check_work(&s, (-9, 4), (4, 7), &segments)
    }

    #[test]
    fn interruptible_remainders_follow_both_gaps() -> Result<(), SchedError> {
        let mut s = pinned(&[(1, 3), (5, 8), (10, 15)], progress(false, 2, 2));
        s.orders[0].operations[0].setup_interruptible = true;
        check_work(
            &s,
            (-8, 12),
            (3, 4),
            &[(Setup, 1, 3), (Setup, 5, 6), (Run, 6, 8), (Run, 10, 12)],
        )
    }

    #[test]
    fn wall_clock_remainders_ignore_shift_ends() -> Result<(), SchedError> {
        let mut s = pinned(&[(0, 2), (4, 5)], progress(false, 2, 2));
        s.orders[0].operations[0].run_interruptible = false;
        check_work(&s, (-8, 7), (3, 4), &[(Setup, 0, 3), (Run, 3, 7)])
    }

    #[test]
    fn mixed_phases_resume_from_setup_end() -> Result<(), SchedError> {
        let mut s = pinned(&[(0, 2), (5, 9)], progress(false, 2, 2));
        check_work(&s, (-8, 9), (3, 4), &[(Setup, 0, 3), (Run, 5, 9)])?;
        let op = &mut s.orders[0].operations[0];
        op.setup_interruptible = true;
        op.run_interruptible = false;
        check_work(
            &s,
            (-8, 10),
            (3, 4),
            &[(Setup, 0, 2), (Setup, 5, 6), (Run, 6, 10)],
        )
    }

    #[test]
    fn completed_setup_and_exhausted_work() -> Result<(), SchedError> {
        let mut s = pinned(&[(2, 8)], progress(true, 1, 4));
        check_work(&s, (-8, 4), (0, 2), &[(Run, 2, 4)])?;
        s.orders[0].operations[0].pin = Some(progress(false, 6, 7));
        check_work(&s, (-8, 0), (0, 0), &[])
    }

    #[test]
    fn rate_uses_assigned_member_and_remaining_quantity() -> Result<(), SchedError> {
        let mut s = pinned(&[(2, 8)], progress(true, 0, 4));
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("other", &[(0, 20)]);
        let a = b.resource("a", &cal);
        let pool = b.pool("shop", &[a, s.resources[0].id.clone()]);
        let other = b.build();
        s.resources[0].efficiency_factor = Decimal::from(2);
        s.resources.extend(other.resources);
        s.calendars.extend(other.calendars);
        s.resource_groups = other.resource_groups;
        let op = &mut s.orders[0].operations[0];
        op.requirements[0].selector = pool;
        op.run_duration = RunDuration::RatePerHour(Decimal::from(700));
        // One unit remains, so ceil(3600 / (700 * 2)) = 3 regardless of elapsed run.
        check_work(&s, (-8, 5), (0, 3), &[(Run, 2, 5)])
    }

    fn missing(s: &SchedulingSnapshot, message: &str) {
        let err = schedule(s).expect_err("pin should exceed horizon");
        assert_eq!(err.to_string(), message);
        assert!(err.is_invalid_snapshot());
    }

    #[test]
    fn eleven_seconds_need_the_last_open_second() -> Result<(), SchedError> {
        let mut s = pinned(&[(0, 10)], progress(false, 0, 0));
        s.orders[0].operations[0].setup_interruptible = true;
        s.config.horizon_end_s = SchedTime(10);
        missing(
            &s,
            "invalid snapshot: parts/cut: pin exceeds horizon by 1 second of work",
        );
        s.config.horizon_end_s = SchedTime(11);
        s.calendars[0].intervals[0].end_s = SchedTime(11);
        let r = schedule(&s)?;
        assert_eq!(r.operations[0].status, OperationScheduleStatus::Pinned);
        assert_eq!(r.operations[0].scheduled_end_s, Some(SchedTime(11)));
        Ok(())
    }

    #[test]
    fn short_setup_counts_unstarted_run_and_only_open_setup_time() {
        let mut s = pinned(&[(1, 3), (6, 7)], progress(false, 0, 1));
        s.orders[0].operations[0].setup_interruptible = true;
        s.config.horizon_end_s = SchedTime(10);
        // Two setup seconds and all five remaining run seconds are missing.
        missing(
            &s,
            "invalid snapshot: parts/cut: pin exceeds horizon by 7 seconds of work",
        );
    }

    #[test]
    fn wall_clock_shortfall_handles_full_width_durations() {
        let mut s = pinned(&[], progress(false, 0, 0));
        s.config.horizon_end_s = SchedTime(7);
        s.orders[0].operations[0].run_interruptible = false;
        missing(
            &s,
            "invalid snapshot: parts/cut: pin exceeds horizon by 4 seconds of work",
        );
        let op = &mut s.orders[0].operations[0];
        op.base_setup_seconds = u64::MAX;
        op.run_duration = RunDuration::FixedSeconds(u64::MAX);
        // 2 * (2^64 - 1) - 7.
        missing(
            &s,
            "invalid snapshot: parts/cut: pin exceeds horizon by 36893488147419103223 seconds of work",
        );
    }

    #[test]
    fn frozen_shortfall_uses_canonical_order_even_against_precedence() {
        let mut s = pinned(&[], frozen(&[(Run, 0, 11)]));
        s.config.horizon_end_s = SchedTime(10);
        let mut first = s.orders[0].clone();
        first.order_ref = crate::OrderRef::WhatIf(ExtKey("z".into()));
        first.durable_key = "assembly".into();
        first.operations[0].durable_key = "finish".into();
        first.operations[0].pin = Some(frozen(&[(Run, 13, 15)]));
        s.precedence_edges.push(crate::PrecedenceEdge {
            predecessor: op_key(&s.orders[0].order_ref, "cut"),
            successor: op_key(&first.order_ref, "cut"),
            lag: EdgeLag::WallSeconds(0),
        });
        s.orders.push(first);
        missing(
            &s,
            "invalid snapshot: assembly/finish: frozen pin ends 5 seconds after the horizon",
        );
    }

    #[test]
    fn material_violations_use_pin_start_and_ignore_order_release() -> Result<(), SchedError> {
        let mut s = pinned(&[], frozen(&[(Run, -2, 4)]));
        s.orders[0].earliest_start_s = Some(SchedTime(9));
        let key = op_key(&s.orders[0].order_ref, "cut");
        for status in [
            MaterialStatus::UnknownBlocked,
            MaterialStatus::ReadyAt(SchedTime(-1)),
        ] {
            s.orders[0].operations[0].material_status = status;
            s.config.material_mode = MaterialConstraintMode::Off;
            assert!(schedule(&s)?.exceptions.is_empty());
            s.config.material_mode = MaterialConstraintMode::On;
            let r = schedule(&s)?;
            assert_eq!(r.exceptions.len(), 1);
            let e = &r.exceptions[0];
            assert_eq!(e.exception_type, ExceptionType::PinnedMaterialViolation);
            assert_eq!(e.op_key.as_ref(), Some(&key));
            assert_eq!(e.order_ref.as_ref(), Some(&key.order_ref));
            assert_eq!(e.target, None);
            assert_eq!(e.timestamp_s, Some(SchedTime(-2)));
        }
        s.orders[0].operations[0].material_status = MaterialStatus::ReadyAt(SchedTime(-2));
        assert!(schedule(&s)?.exceptions.is_empty());
        Ok(())
    }

    #[test]
    fn unavailable_lags_give_one_precedence_violation() -> Result<(), SchedError> {
        let mut s = pinned(&[(0, 10)], frozen(&[(Run, 6, 8)]));
        s.config.horizon_end_s = SchedTime(10);
        let order = &mut s.orders[0];
        let key = op_key(&order.order_ref, "cut");
        let pre = operation(
            "pre",
            0,
            ResourceSelector::Specific(s.resources[0].id.clone()),
            RunDuration::FixedSeconds(1),
        );
        order.operations.push(pre);
        for seconds in [10, 11] {
            s.precedence_edges.push(crate::PrecedenceEdge {
                predecessor: op_key(&order.order_ref, "pre"),
                successor: key.clone(),
                lag: EdgeLag::WallSeconds(seconds),
            });
        }
        let r = schedule(&s)?;
        let violations: Vec<_> = r
            .exceptions
            .iter()
            .filter(|e| e.exception_type == ExceptionType::PinnedPrecedenceViolation)
            .collect();
        assert_eq!(violations.len(), 1);
        let e = violations[0];
        assert_eq!(e.op_key.as_ref(), Some(&key));
        assert_eq!(e.order_ref.as_ref(), Some(&key.order_ref));
        assert_eq!(e.target, None);
        assert_eq!(e.timestamp_s, Some(SchedTime(6)));
        Ok(())
    }

    #[test]
    fn first_overlap_per_pin_clips_at_zero_and_excludes_contacts() -> Result<(), SchedError> {
        let mut s = pinned(&[], frozen(&[(Run, -4, 8)]));
        for (name, start, end) in [("second", -2, 2), ("third", 1, 4)] {
            let mut order = s.orders[0].clone();
            order.order_ref = crate::OrderRef::WhatIf(ExtKey(name.into()));
            order.durable_key = name.into();
            order.operations[0].pin = Some(frozen(&[(Run, start, end)]));
            s.orders.push(order);
        }
        let r = schedule(&s)?;
        assert_eq!(r.exceptions.len(), 3);
        for ((e, order), t) in r.exceptions.iter().zip(&s.orders).zip([0, 0, 1]) {
            assert_eq!(e.exception_type, ExceptionType::PinnedOverlap);
            assert_eq!(e.order_ref.as_ref(), Some(&order.order_ref));
            assert_eq!(e.op_key, Some(op_key(&order.order_ref, "cut")));
            assert_eq!(e.target, Some(LoadTarget::Resource(ExtKey("mill".into()))));
            assert_eq!(e.timestamp_s, Some(SchedTime(t)));
        }
        // The first two overlap only before zero. All future bookings just touch.
        s.orders[0].operations[0].pin = Some(frozen(&[(Run, -4, -1), (Run, 2, 3)]));
        s.orders[2].operations[0].pin = Some(frozen(&[(Run, 3, 4)]));
        assert!(schedule(&s)?.exceptions.is_empty());
        Ok(())
    }
}
