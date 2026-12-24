//! Identifiers, elapsed time and resource classifications.

use serde::{Deserialize, Serialize};

/// An opaque external identifier independent of the business sort key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ExtKey(
    /// The identifier supplied by the caller.
    pub String,
);

/// An instant in integer seconds relative to the snapshot origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SchedTime(
    /// Signed offset from the origin.
    pub i64,
);

/// A nonempty half-open interval of elapsed time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TimeInterval {
    /// Inclusive start.
    pub start_at: SchedTime,
    /// Exclusive end strictly after the start.
    pub end_at: SchedTime,
}

/// An order identity qualified by its source.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OrderRef {
    /// A firm work order.
    WorkOrder(
        /// Work order identifier.
        ExtKey,
    ),
    /// An advisory firm planned order.
    FirmPlannedOrder(
        /// Firm planned order identifier.
        ExtKey,
    ),
    /// An advisory planned order.
    PlannedOrder(
        /// Planned order identifier.
        ExtKey,
    ),
}

/// The identity of one operation within its order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OpKey {
    /// Order containing this operation.
    pub order_ref: OrderRef,
    /// Operation identifier.
    pub op_id: ExtKey,
}

/// A transfer identity qualified by its source.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum TransferRef {
    /// An advisory planned transfer.
    PlannedOrder(
        /// Planned order identifier.
        ExtKey,
    ),
    /// An advisory firm planned transfer.
    FirmPlannedOrder(
        /// Firm planned order identifier.
        ExtKey,
    ),
    /// The part of a transfer order line that awaits dispatch.
    TransferOrderLine(
        /// Transfer order line identifier.
        ExtKey,
    ),
}

/// One end of a precedence edge.
///
/// The serialized form has no tag, so an edge between two operations keeps
/// the form that it had before transfers existed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NodeKey {
    /// An operation of a scheduled order.
    Operation(
        /// Operation identity.
        OpKey,
    ),
    /// A transfer between two sites.
    Transfer(
        /// Transfer identity.
        TransferRef,
    ),
}

impl NodeKey {
    /// Returns the operation at this end, if it is not a transfer.
    pub fn as_operation(&self) -> Option<&OpKey> {
        match self {
            Self::Operation(key) => Some(key),
            Self::Transfer(_) => None,
        }
    }
}

impl From<OpKey> for NodeKey {
    fn from(key: OpKey) -> Self {
        Self::Operation(key)
    }
}

impl From<TransferRef> for NodeKey {
    fn from(key: TransferRef) -> Self {
        Self::Transfer(key)
    }
}

/// The business classification of a resource.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ResourceType {
    /// A production work center.
    WorkCenter,
    /// An equipment unit.
    Equipment,
    /// A human operator.
    Operator,
    /// A tool or fixture.
    Tooling,
    /// An application-defined resource class.
    Other(
        /// Resource class name.
        String,
    ),
}

/// Portion of an operation needing a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RequirementPhase {
    /// Only setup requires this resource.
    SetupOnly,
    /// Only the run requires this resource.
    RunOnly,
    /// Both phases require this resource.
    SetupAndRun,
}

/// The phase occupying a booked segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BookingPhase {
    /// Preparation before production.
    Setup,
    /// Production work.
    Run,
}

/// Resource identity constraint across segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AssignmentPolicy {
    /// Keep one assigned resource.
    SameResource,
    /// Allow a different qualified resource for each segment.
    AnyQualifiedPerSegment,
}

/// Preceding setup state matched by a matrix entry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SetupFrom {
    /// A specific previous family.
    Family(
        /// Previous setup family identifier.
        ExtKey,
    ),
    /// No previous family.
    NoPriorSetup,
    /// Fallback for any preceding state.
    Any,
}

/// The resource or qualified group charged for a booking.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LoadTarget {
    /// An individual resource.
    Resource(
        /// Resource identifier.
        ExtKey,
    ),
    /// Combined capacity of eligible group members.
    Group {
        /// Group supplying the capacity.
        group_id: ExtKey,
        /// Sorted, deduplicated capability identifiers.
        required_capabilities: Vec<ExtKey>,
    },
}
