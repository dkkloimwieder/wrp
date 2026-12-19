//! Checked work durations and precedence lags (sections 3.1–3.2).
//!
//! The caller resolves the table named by a working-day lag and passes
//! its sorted, disjoint working days. Missing references are caller errors.
//! Wall lags ignore the slice, so callers may pass an empty slice.

#![expect(dead_code, reason = "S3–S5 will consume the S2 duration primitives")]

use rust_decimal::Decimal;

use crate::{EdgeLag, RunDuration, SchedError, SchedTime, SiteWorkingDay, error};

/// Computes run work in whole seconds even for unscheduled operations (C1, C5).
///
/// Fixed seconds pass through. For a rate and positive quantity, take a
/// single checked ceiling of (quantity × 3600) / (rate × efficiency).
/// Zero quantity at a rate takes zero seconds. Use resource efficiency
/// for a specific primary and one for a pool.
///
/// # Errors
///
/// Return invalid duration for negative quantity, nonpositive efficiency,
/// nonpositive rate with positive quantity or unrepresentable arithmetic.
pub(crate) fn run_seconds(
    remaining_qty: Decimal,
    run_duration: &RunDuration,
    efficiency_factor: Decimal,
) -> Result<u64, SchedError> {
    // PLACEHOLDER(step 0)
    let _ = (remaining_qty, run_duration, efficiency_factor);
    Err(error::unsupported_feature("run duration is pending S2"))
}

/// Returns the earliest successor start for a predecessor finish (C5–C6).
///
/// Add wall seconds, returning `None` past the inclusive horizon, including
/// overflow. For zero working days select the first day ending strictly
/// after the finish. For N positive days take the Nth day starting strictly
/// after it. Return the later of finish and selected cutoff, or `None` if
/// the table runs out. Absence blocks placement without failing the run.
pub(crate) fn apply_lag(
    pred_end_s: SchedTime,
    lag: &EdgeLag,
    days: &[SiteWorkingDay],
    horizon_end_s: SchedTime,
) -> Option<SchedTime> {
    // PLACEHOLDER(step 0)
    let _ = (pred_end_s, lag, days, horizon_end_s);
    unimplemented!("S2 forward lag")
}

/// Returns the latest nonnegative finish allowed by a successor start (C7).
///
/// Subtract wall seconds. For working days find the last cutoff at or
/// before the start. For zero days bound the start by that day's end
/// minus one second. For N positive days step back N−1 entries and bound
/// the start by that day's start minus one second. Return `None` for a
/// missing cutoff or entry, or a negative answer, including underflow.
/// The caller clamps absence to zero for both reverse passes.
pub(crate) fn invert_lag(
    succ_start_s: SchedTime,
    lag: &EdgeLag,
    days: &[SiteWorkingDay],
) -> Option<SchedTime> {
    // PLACEHOLDER(step 0)
    let _ = (succ_start_s, lag, days);
    unimplemented!("S2 inverse lag")
}
