//! Deterministic production scheduling over immutable, pre-expanded inputs.
//!
//! [schedule] projects operations onto resource calendars. [verify_schedule]
//! independently checks a proposed result against the original snapshot.
//! All times are elapsed seconds from the caller's origin. Calendar expansion,
//! database access and application of the schedule belong to the caller.
//!
//! Milestone 2 covers infinite capacity in both directions and finite forward
//! placement, with locked work and a single primary requirement.

#![warn(missing_docs)]

mod backward;
mod crp;
mod duration;
mod error;
mod finite;
#[cfg(feature = "test-util")]
pub mod fixture;
mod ids;
mod intervals;
mod locked;
mod result;
mod snapshot;
mod validate;
mod verify;

#[doc(inline)]
pub use error::SchedError;
#[doc(inline)]
pub use ids::{
    AssignmentPolicy, BookingPhase, ExtKey, LoadTarget, OpKey, OrderRef, RequirementPhase,
    ResourceType, SchedTime, SetupFrom, TimeInterval,
};
#[doc(inline)]
pub use result::{
    ExceptionType, OperationScheduleStatus, ResourceBooking, ResourceLoadBucket,
    SchedExceptionMessage, ScheduledOperation, SchedulingResult,
};
#[doc(inline)]
pub use snapshot::{
    Capability, CapacityMode, Direction, EdgeLag, LoadBucketDef, LockedAssignment, LockedBooking,
    LockedState, MaterialConstraintMode, MaterialStatus, PreExpandedCalendar, PrecedenceEdge,
    PriorityPolicy, Resource, ResourceCapabilityWindow, ResourceGroup, ResourceRequirement,
    ResourceSelector, RunDuration, SchedOperation, SchedOrder, ScheduleConfig, SchedulingSnapshot,
    SetupMatrixEntry, SiteDayTable, SiteWorkingDay,
};

/// Validates a snapshot and computes its canonical schedule in either mode.
///
/// # Errors
///
/// Returns [SchedError] for unsupported features, invalid inputs, cycles or
/// failed arithmetic. Infeasible placements become unscheduled outcomes.
pub fn schedule(snapshot: &SchedulingSnapshot) -> Result<SchedulingResult, SchedError> {
    let view = validate::validate(snapshot)?;
    match snapshot.config.capacity_mode {
        CapacityMode::Infinite => crp::schedule(snapshot, &view),
        CapacityMode::Finite => finite::schedule(snapshot, &view),
    }
}

/// Checks feasibility against raw snapshot data independently of scheduling.
///
/// # Errors
///
/// Returns [SchedError] for unsupported inputs or a failed check of section
/// 4.5 for the capacity mode of the snapshot. Infinite mode allows overload
/// when the result reports it correctly.
pub fn verify_schedule(
    snapshot: &SchedulingSnapshot,
    result: &SchedulingResult,
) -> Result<(), SchedError> {
    verify::verify_schedule(snapshot, result)
}
