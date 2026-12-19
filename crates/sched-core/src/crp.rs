//! Infinite-capacity projection and load aggregation (section 4.3).

use crate::validate::Validated;
use crate::{SchedError, SchedulingResult, SchedulingSnapshot, error};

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
    // PLACEHOLDER(step 0)
    let _ = (snapshot, view);
    Err(error::unsupported_feature("CRP is pending S5"))
}
