//! Operations on half-open intervals in elapsed seconds.
//!
//! Calendar inputs are sorted, nonempty intervals within the horizon.
//! A calendar itself may be empty. Touching windows count as continuous.

#![expect(
    dead_code,
    reason = "S4 and S5 will consume the S1 interval primitives"
)]

use crate::{SchedError, SchedTime, TimeInterval, error};

/// Returns the sorted coalesced union of two sorted interval lists (C1).
///
/// Merge all touching and overlapping intervals, including within each
/// input. Two empty inputs yield an empty vector. This operation is total.
pub(crate) fn union(left: &[TimeInterval], right: &[TimeInterval]) -> Vec<TimeInterval> {
    // PLACEHOLDER(step 0)
    let _ = (left, right);
    unimplemented!("S1 interval union")
}

/// Returns the sorted coalesced time common to both calendars (C1–C2).
///
/// Discard zero-length contacts. Disjoint calendars or an empty input
/// yield an empty vector. This operation is total.
pub(crate) fn intersection(left: &[TimeInterval], right: &[TimeInterval]) -> Vec<TimeInterval> {
    // PLACEHOLDER(step 0)
    let _ = (left, right);
    unimplemented!("S1 interval intersection")
}

/// Books one phase as early as possible at or after `from` (C2–C4).
///
/// Consume every open second for interruptible work. Otherwise choose
/// the first continuous window that fits. Return maximal open segments
/// in chronological order, `Some(vec![])` for zero work even on an empty
/// calendar, or `None` if the work cannot fit. No time may wrap.
pub(crate) fn project_forward(
    calendar: &[TimeInterval],
    from: SchedTime,
    seconds: u64,
    interruptible: bool,
) -> Option<Vec<TimeInterval>> {
    // PLACEHOLDER(step 0)
    let _ = (calendar, from, seconds, interruptible);
    unimplemented!("S1 forward projection")
}

/// Books one phase as late as possible ending by `until` (C2–C4).
///
/// Mirror [project_forward], consuming open seconds in reverse or using
/// the last continuous window that fits. Return maximal segments in
/// chronological order, `Some(vec![])` for zero work even on an empty
/// calendar, or `None` if the work cannot fit. No time may wrap.
pub(crate) fn project_backward(
    calendar: &[TimeInterval],
    until: SchedTime,
    seconds: u64,
    interruptible: bool,
) -> Option<Vec<TimeInterval>> {
    // PLACEHOLDER(step 0)
    let _ = (calendar, until, seconds, interruptible);
    unimplemented!("S1 backward projection")
}

/// Counts open seconds inside a half-open window before capacity scaling (C11).
///
/// The sorted disjoint calendar bounds the sum by the window length.
/// Empty or disjoint input contributes zero. No error is possible.
pub(crate) fn open_seconds(calendar: &[TimeInterval], window: TimeInterval) -> u64 {
    // PLACEHOLDER(step 0)
    let _ = (calendar, window);
    unimplemented!("S1 open seconds")
}

/// Sums segment intersections with one half-open bucket (C10–C11).
///
/// Count overlapping bookings separately in any input order. Empty or
/// disjoint input contributes zero. The caller applies quantity weights.
///
/// # Errors
///
/// Return an invalid-duration error if the sum exceeds `u64`.
pub(crate) fn overlap_seconds(
    segments: &[TimeInterval],
    bucket: TimeInterval,
) -> Result<u64, SchedError> {
    // PLACEHOLDER(step 0)
    let _ = (segments, bucket);
    Err(error::unsupported_feature("overlap is pending S1"))
}
