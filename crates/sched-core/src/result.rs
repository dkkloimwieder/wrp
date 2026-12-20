//! Scheduling outcomes and capacity reports.

use serde::{Deserialize, Serialize};

use crate::{BookingPhase, ExtKey, LoadTarget, OpKey, OrderRef, SchedTime};

/// Outcome of placing one operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OperationScheduleStatus {
    /// Placed by the scheduler.
    Scheduled,
    /// Preserved from a lock.
    Locked,
    /// No placement was made.
    Unscheduled,
}

/// The condition reported by a scheduling exception.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ExceptionType {
    /// Unstarted work was previously due to start before the origin.
    PastDueStart,
    /// Even unconstrained work would finish late.
    InsufficientLeadTime,
    /// External material delayed the start.
    MaterialDelayed,
    /// Required material has no known arrival.
    MaterialUnavailable,
    /// Upstream delay caused lateness.
    PredecessorDelayed,
    /// A predecessor could not be scheduled.
    PredecessorUnscheduled,
    /// Resource contention caused a delay.
    CapacityConstrained,
    /// Locked work exceeds available capacity.
    LockedOverlap,
    /// A lock conflicts with a predecessor.
    LockedPrecedenceViolation,
    /// A lock conflicts with material readiness.
    LockedMaterialViolation,
    /// A lock lacks required qualifications.
    LockedCapabilityViolation,
    /// Locked work ends after its latest finish.
    LockedLate,
    /// No eligible resource offers availability.
    NoQualifiedResource,
    /// Work cannot fit within the scheduling horizon.
    NoFitInHorizon,
    /// Booked load exceeds bucket capacity.
    CapacityOverload,
    /// The final operation finishes after its order is due.
    LateFinish,
}

/// Placement and duration of one operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledOperation {
    /// Operation being reported.
    pub op_key: OpKey,
    /// First occupied instant or zero-duration placement, absent if unscheduled.
    pub scheduled_start_at: Option<SchedTime>,
    /// Exclusive finish, absent if unscheduled.
    pub scheduled_end_at: Option<SchedTime>,
    /// Computed setup work in seconds.
    pub setup_s: u64,
    /// Computed production work in seconds.
    pub run_s: u64,
    /// Positive excess over latest finish, otherwise zero.
    pub late_s: u64,
    /// Placement outcome.
    pub status: OperationScheduleStatus,
    /// Cause of lateness or failure to place, if any.
    pub status_reason: Option<ExceptionType>,
}

/// One contiguous segment of a single phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceBooking {
    /// Operation receiving capacity.
    pub op_key: OpKey,
    /// Requirement line being satisfied.
    pub req_line_number: i32,
    /// Resource or group charged.
    pub target: LoadTarget,
    /// Part of the operation being booked.
    pub phase: BookingPhase,
    /// Number of resources booked for this requirement.
    pub quantity: u32,
    /// Inclusive start of occupancy.
    pub start_at: SchedTime,
    /// Exclusive end of occupancy.
    pub end_at: SchedTime,
}

/// Capacity and booked work for one target and reporting interval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceLoadBucket {
    /// Resource or group measured.
    pub target: LoadTarget,
    /// Reporting bucket identifier.
    pub bucket_id: ExtKey,
    /// Inclusive start copied from the bucket.
    pub bucket_start_at: SchedTime,
    /// Exclusive end copied from the bucket.
    pub bucket_end_at: SchedTime,
    /// Open seconds summed across the target's resources.
    pub capacity_s: u64,
    /// Booked seconds weighted by quantity.
    pub load_s: u64,
}

/// A condition explaining a scheduling outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedExceptionMessage {
    /// Type of condition.
    pub exception_type: ExceptionType,
    /// Affected order, when applicable.
    pub order_ref: Option<OrderRef>,
    /// Affected operation, when applicable.
    pub op_key: Option<OpKey>,
    /// Affected resource or group, when applicable.
    pub target: Option<LoadTarget>,
    /// Instant associated with the condition, when applicable.
    pub occur_at: Option<SchedTime>,
    /// Human-readable explanation independent of external identifiers.
    pub reason: String,
}

/// Canonical scheduling output ordered by the business keys of section 3.4.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulingResult {
    /// One outcome per operation.
    pub operations: Vec<ScheduledOperation>,
    /// Segments of booked setup and production work.
    pub bookings: Vec<ResourceBooking>,
    /// Load and capacity by target and interval.
    pub load_buckets: Vec<ResourceLoadBucket>,
    /// Conditions explaining placement and overload.
    pub exceptions: Vec<SchedExceptionMessage>,
}
