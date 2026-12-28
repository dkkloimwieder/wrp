//! Deterministic production scheduling over immutable, pre-expanded inputs.
//!
//! [schedule] projects operations onto resource calendars. [verify_schedule]
//! independently checks a proposed result against the original snapshot.
//! All times are elapsed seconds from the caller's origin. The caller handles
//! calendar expansion and database access.
//!
//! A transfer between two sites uses no resource. It waits for its supplies
//! and gives the receiving work its arrival time.
//!
//! Milestone 2 covers infinite capacity in both directions and finite forward
//! placement with a single primary requirement.

#![warn(missing_docs)]

mod backward;
mod crp;
mod duration;
mod error;
pub mod explain;
mod finite;
#[cfg(feature = "test-util")]
pub mod fixture;
mod ids;
mod intervals;
pub mod keys;
mod longer;
pub mod material;
mod result;
pub mod shared;
mod snapshot;
mod transfer;
mod validate;
mod verify;

#[doc(inline)]
pub use crp::{OperationWindow, project};
#[doc(inline)]
pub use duration::{apply_lag, ready_after, run_s};
#[doc(inline)]
pub use error::SchedError;
#[doc(inline)]
pub use ids::{
    AssignmentPolicy, BookingPhase, ExtKey, LoadTarget, NodeKey, OpKey, OrderRef, RequirementPhase,
    ResourceType, SchedTime, SetupFrom, TimeInterval, TransferRef,
};
#[doc(inline)]
pub use longer::{LongerShifts, StoredShifts, longer_shifts};
#[doc(inline)]
pub use result::{
    ExceptionType, OperationScheduleStatus, ResourceBooking, ResourceLoadBucket,
    SchedExceptionMessage, ScheduledOperation, ScheduledTransfer, SchedulingResult,
};
#[doc(inline)]
pub use snapshot::{
    Capability, CapacityMode, Direction, EdgeLag, LoadBucketDef, LocalDay, MaterialConstraintMode,
    MaterialStatus, PreExpandedCalendar, PrecedenceEdge, PriorityPolicy, Resource,
    ResourceCapabilityWindow, ResourceGroup, ResourceRequirement, ResourceSelector, RunDuration,
    SchedOperation, SchedOrder, SchedTransfer, ScheduleConfig, SchedulingSnapshot,
    SetupMatrixEntry, SiteDayTable, SiteWorkingDay, StaticSchedule,
};

#[doc(inline)]
pub use transfer::{TransferRoute, Trip, add_local_days, first_common_open, first_open};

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
        CapacityMode::Finite => finite::schedule(snapshot, &view, None).map(|(result, _)| result),
    }
}

/// Computes the same finite schedule as [schedule] and explains it.
///
/// The explanation reads the finished schedule and changes no decision.
///
/// # Errors
///
/// Returns the errors of [schedule]. Also returns [SchedError] for infinite capacity,
/// for a sale without a supply and for load buckets that do not cover the horizon
/// exactly one time.
pub fn schedule_explained(
    snapshot: &SchedulingSnapshot,
    context: &explain::ExplainContext<'_>,
) -> Result<(SchedulingResult, explain::Explanation), SchedError> {
    explain::check(snapshot)?;
    let view = validate::validate(snapshot)?;
    let mut limits = finite::Limits {
        parts: context.parts.clone(),
        ..Default::default()
    };
    let (result, sequence) = finite::schedule(snapshot, &view, Some(&mut limits))?;
    let context = &explain::ExplainContext {
        parts: &limits.parts,
        ..*context
    };
    let explanation =
        explain::explain(snapshot, &view, &result, sequence, context, &limits.makers)?;
    Ok((result, explanation))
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
