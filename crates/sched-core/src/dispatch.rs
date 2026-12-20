//! Finite-capacity forward dispatch (section 4.4).

use crate::validate::Validated;
use crate::{SchedError, SchedulingResult, SchedulingSnapshot, error};

/// Dispatches the snapshot forward, one booking per resource at a time (K1–K8).
///
/// # Errors
///
/// Return an error for a pin outside the horizon or unrepresentable
/// arithmetic. Infeasible placements are operation outcomes.
pub(crate) fn schedule(
    _snapshot: &SchedulingSnapshot,
    _view: &Validated<'_>,
) -> Result<SchedulingResult, SchedError> {
    Err(error::unsupported_feature(
        "finite dispatch arrives with P2",
    ))
}
