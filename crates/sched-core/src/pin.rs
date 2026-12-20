//! Rows, bookings and exceptions of pinned operations in both modes (K9–K11).

use std::collections::BTreeMap;

use crate::crp::Placement;
use crate::validate::Validated;
use crate::{OpKey, SchedError, SchedException, SchedTime, ScheduleConfig, error};

/// Places every pinned operation, keyed by operation (K9, K15).
///
/// A frozen schedule keeps its envelope and bookings as given. Work in
/// progress keeps its actual start. Its remaining setup and run start at
/// the origin, on the assigned resource's calendar if the phase is
/// interruptible and on wall-clock time otherwise. No predecessor, material
/// or other booking moves a pin.
///
/// # Errors
///
/// Return an invalid snapshot for the first pin in canonical order that
/// ends after the horizon. Name its order and operation by durable key and
/// give the missing seconds (K10). Return an invalid duration for work that
/// cannot be represented.
pub(crate) fn placements<'v>(
    view: &'v Validated<'_>,
    _horizon_end_s: SchedTime,
) -> Result<BTreeMap<&'v OpKey, Placement>, SchedError> {
    if view.operations.values().any(|op| op.pin.is_some()) {
        return Err(error::unsupported_feature("pins arrive with P1"));
    }
    Ok(BTreeMap::new())
}

/// Reports overlaps and violated constraints of pinned operations (K11, K18).
///
/// `placements` holds every operation of the run, so an absent finish means
/// an unscheduled predecessor. Overlaps compare only pinned bookings at or
/// after the origin. Lateness is not reported here.
#[expect(
    dead_code,
    unused_variables,
    reason = "P0 fixes the signature that P1 implements"
)]
pub(crate) fn exceptions(
    view: &Validated<'_>,
    config: &ScheduleConfig,
    placements: &BTreeMap<&OpKey, Placement>,
) -> Vec<SchedException> {
    Vec::new()
}
