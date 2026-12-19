//! Independent checks against raw inputs (section 4.5, Infinite column).

use crate::{SchedError, SchedulingResult, SchedulingSnapshot, error};

/// Checks the proposed result without calling validation or either scheduling pass.
///
/// Resolve references, calendars and dependencies directly from the snapshot.
/// Only interval and duration primitives are shared with placement. Check
/// phase unions, continuity, envelopes, durations and blocking constraints
/// (C1–C5), accepting equivalent segmentation. Recompute sparse bucket sums
/// and compare overloads by target and timestamp with multiplicity (C10–C13).
/// Skip contention, pins, tardiness, root cause attribution, overdue starts,
/// late finishes and reason text (C6–C9, C13).
///
/// # Errors
///
/// Return [SchedError] for unsupported or malformed inputs, failed arithmetic
/// or a violated check, using the mappings on [SchedError]. Return success
/// when all applicable checks pass, including correctly reported overloads.
pub(crate) fn verify_schedule(
    snapshot: &SchedulingSnapshot,
    result: &SchedulingResult,
) -> Result<(), SchedError> {
    // PLACEHOLDER(step 0)
    let _ = (snapshot, result);
    Err(error::unsupported_feature("verification is pending S4"))
}
