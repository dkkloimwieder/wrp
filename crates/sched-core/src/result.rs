//! Scheduling outcomes and capacity reports.

use serde::{Deserialize, Serialize};

use crate::{BookingPhase, ExtKey, LoadTarget, OpKey, OrderRef, SchedTime, TransferRef};

/// Outcome of placing one operation or transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OperationScheduleStatus {
    /// Placed by the scheduler.
    Scheduled,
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
    /// No eligible resource offers availability.
    NoQualifiedResource,
    /// Work cannot fit within the scheduling horizon.
    NoFitInHorizon,
    /// Booked load exceeds bucket capacity.
    CapacityOverload,
    /// The final operation finishes, or a transfer arrives, after the due time.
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

/// Dispatch and arrival of one transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledTransfer {
    /// Transfer being reported.
    pub transfer_ref: TransferRef,
    /// Departure from the origin, absent if unscheduled.
    pub dispatch_at: Option<SchedTime>,
    /// Arrival before goods processing, absent if unscheduled.
    pub arrival_at: Option<SchedTime>,
    /// Seconds from the due time to a later arrival, otherwise zero.
    pub late_s: u64,
    /// Placement outcome.
    pub status: OperationScheduleStatus,
    /// Why the transfer is late, delayed or not placed, if any.
    ///
    /// A transfer that misses its planned dispatch but arrives on time has a
    /// reason with zero in `late_s`.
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
    /// Affected transfer, set only without an order, operation and target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_ref: Option<TransferRef>,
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
    /// Placement order for checking which supplies were known at a start or dispatch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placement_order: Vec<crate::NodeKey>,
    /// Shared sales that took their units, by line, release and time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sale_times: Vec<(usize, usize, SchedTime)>,
    /// One outcome per operation.
    pub operations: Vec<ScheduledOperation>,
    /// One outcome per transfer, ordered by durable key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transfers: Vec<ScheduledTransfer>,
    /// Segments of booked setup and production work.
    pub bookings: Vec<ResourceBooking>,
    /// Load and capacity by target and interval.
    pub load_buckets: Vec<ResourceLoadBucket>,
    /// Conditions explaining placement and overload.
    pub exceptions: Vec<SchedExceptionMessage>,
}
