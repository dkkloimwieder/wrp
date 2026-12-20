//! Failures reported by scheduling and independent verification.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

/// A scheduling or verification failure with a diagnostic message and backtrace.
///
/// [Self::is_invalid_snapshot] reports faults in the input snapshot.
/// [Self::is_invalid_result] reports missing or extra operation rows, wrong
/// statuses or envelopes, and incorrect booking lines or quantities.
/// Precedence and material constraints retain their specific violations.
/// Duplicate identities and dangling references use [Self::is_duplicate_key]
/// and [Self::is_missing_reference] in both snapshots and results (C15).
///
/// [Self::is_capability_violation] includes booking a different resource or
/// pool from the one required, even with no capability filters (C1, C3).
/// [Self::is_setup_violation] includes both setup and run mismatches (C5).
/// [Self::is_pin_violation] covers every difference between a pinned row or
/// its bookings and the pin, including its status (K21).
/// [Self::is_missing_exception] covers either direction of a mismatch,
/// including excess copies or an exception without cause (C12–C13).
/// An incorrect bucket itself uses [Self::is_load_bucket_mismatch] (C10–C11).
#[derive(Debug)]
pub struct SchedError {
    kind: Kind,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum Kind {
    #[error("unsupported feature: {0}")]
    UnsupportedFeature(String),
    #[error("precedence cycle: {0}")]
    PrecedenceCycle(String),
    #[error("invalid snapshot: {0}")]
    InvalidSnapshot(String),
    #[error("invalid result: {0}")]
    InvalidResult(String),
    #[error("duplicate key: {0}")]
    DuplicateKey(String),
    #[error("missing reference: {0}")]
    MissingReference(String),
    #[error("invalid duration: {0}")]
    InvalidDuration(String),
    #[error("calendar violation: {0}")]
    CalendarViolation(String),
    #[error("idle time violation: {0}")]
    IdleTimeViolation(String),
    #[error("capability violation: {0}")]
    CapabilityViolation(String),
    #[error("precedence violation: {0}")]
    PrecedenceViolation(String),
    #[error("material violation: {0}")]
    MaterialViolation(String),
    #[error("setup violation: {0}")]
    SetupViolation(String),
    #[error("load bucket mismatch: {0}")]
    LoadBucketMismatch(String),
    #[error("exception mismatch: {0}")]
    MissingException(String),
    #[error("concurrency violation: {0}")]
    ConcurrencyViolation(String),
    #[error("pin violation: {0}")]
    PinViolation(String),
}

fn capture(kind: Kind) -> SchedError {
    SchedError {
        kind,
        backtrace: Backtrace::capture(),
    }
}

/// Reports an unsupported feature.
pub(crate) fn unsupported_feature(message: impl Into<String>) -> SchedError {
    capture(Kind::UnsupportedFeature(message.into()))
}

/// Reports a precedence cycle with a readable path of operations.
pub(crate) fn precedence_cycle(message: impl Into<String>) -> SchedError {
    capture(Kind::PrecedenceCycle(message.into()))
}

/// Reports a malformed scheduling snapshot.
pub(crate) fn invalid_snapshot(message: impl Into<String>) -> SchedError {
    capture(Kind::InvalidSnapshot(message.into()))
}

/// Reports a malformed scheduling result or an incorrect operation status.
pub(crate) fn invalid_result(message: impl Into<String>) -> SchedError {
    capture(Kind::InvalidResult(message.into()))
}

/// Reports a duplicate identity or unique key.
pub(crate) fn duplicate_key(message: impl Into<String>) -> SchedError {
    capture(Kind::DuplicateKey(message.into()))
}

/// Reports a reference to an absent row.
pub(crate) fn missing_reference(message: impl Into<String>) -> SchedError {
    capture(Kind::MissingReference(message.into()))
}

/// Reports invalid duration inputs or unrepresentable time arithmetic.
pub(crate) fn invalid_duration(message: impl Into<String>) -> SchedError {
    capture(Kind::InvalidDuration(message.into()))
}

/// Reports a booking outside its calendar or a malformed segment.
pub(crate) fn calendar_violation(message: impl Into<String>) -> SchedError {
    capture(Kind::CalendarViolation(message.into()))
}

/// Reports unforced idle time or a split in a non-interruptible phase.
pub(crate) fn idle_time_violation(message: impl Into<String>) -> SchedError {
    capture(Kind::IdleTimeViolation(message.into()))
}

/// Reports a target that violates resource selection or continuity.
pub(crate) fn capability_violation(message: impl Into<String>) -> SchedError {
    capture(Kind::CapabilityViolation(message.into()))
}

/// Reports a broken lag or incorrect propagation of an unscheduled predecessor.
pub(crate) fn precedence_violation(message: impl Into<String>) -> SchedError {
    capture(Kind::PrecedenceViolation(message.into()))
}

/// Reports a violation of enabled material constraints.
pub(crate) fn material_violation(message: impl Into<String>) -> SchedError {
    capture(Kind::MaterialViolation(message.into()))
}

/// Reports incorrect setup or run seconds, phase order or booked duration.
pub(crate) fn setup_violation(message: impl Into<String>) -> SchedError {
    capture(Kind::SetupViolation(message.into()))
}

/// Reports a missing, extra or incorrect load bucket.
pub(crate) fn load_bucket_mismatch(message: impl Into<String>) -> SchedError {
    capture(Kind::LoadBucketMismatch(message.into()))
}

/// Reports a missing, unexpected or incorrectly attributed exception.
pub(crate) fn missing_exception(message: impl Into<String>) -> SchedError {
    capture(Kind::MissingException(message.into()))
}

/// Reports two operations that hold one resource at the same time.
pub(crate) fn concurrency_violation(message: impl Into<String>) -> SchedError {
    capture(Kind::ConcurrencyViolation(message.into()))
}

/// Reports a pinned operation whose row or bookings differ from its pin.
pub(crate) fn pin_violation(message: impl Into<String>) -> SchedError {
    capture(Kind::PinViolation(message.into()))
}

impl SchedError {
    /// Whether the failure reports an unsupported feature.
    pub fn is_unsupported_feature(&self) -> bool {
        matches!(self.kind, Kind::UnsupportedFeature(_))
    }

    /// Whether the failure reports a precedence cycle with a readable path of operations.
    pub fn is_precedence_cycle(&self) -> bool {
        matches!(self.kind, Kind::PrecedenceCycle(_))
    }

    /// Whether the failure reports a malformed scheduling snapshot.
    pub fn is_invalid_snapshot(&self) -> bool {
        matches!(self.kind, Kind::InvalidSnapshot(_))
    }

    /// Whether the failure reports a malformed scheduling result or an incorrect operation status.
    pub fn is_invalid_result(&self) -> bool {
        matches!(self.kind, Kind::InvalidResult(_))
    }

    /// Whether the failure reports a duplicate identity or unique key.
    pub fn is_duplicate_key(&self) -> bool {
        matches!(self.kind, Kind::DuplicateKey(_))
    }

    /// Whether the failure reports a reference to an absent row.
    pub fn is_missing_reference(&self) -> bool {
        matches!(self.kind, Kind::MissingReference(_))
    }

    /// Whether the failure reports invalid duration inputs or unrepresentable time arithmetic.
    pub fn is_invalid_duration(&self) -> bool {
        matches!(self.kind, Kind::InvalidDuration(_))
    }

    /// Whether the failure reports a booking outside its calendar or a malformed segment.
    pub fn is_calendar_violation(&self) -> bool {
        matches!(self.kind, Kind::CalendarViolation(_))
    }

    /// Whether the failure reports unforced idle time or a split in a non-interruptible phase.
    pub fn is_idle_time_violation(&self) -> bool {
        matches!(self.kind, Kind::IdleTimeViolation(_))
    }

    /// Whether the failure reports a target that violates resource selection or continuity.
    pub fn is_capability_violation(&self) -> bool {
        matches!(self.kind, Kind::CapabilityViolation(_))
    }

    /// Whether the failure reports a broken lag or incorrect propagation of an unscheduled predecessor.
    pub fn is_precedence_violation(&self) -> bool {
        matches!(self.kind, Kind::PrecedenceViolation(_))
    }

    /// Whether the failure reports a violation of enabled material constraints.
    pub fn is_material_violation(&self) -> bool {
        matches!(self.kind, Kind::MaterialViolation(_))
    }

    /// Whether the failure reports incorrect setup or run seconds, phase order or booked duration.
    pub fn is_setup_violation(&self) -> bool {
        matches!(self.kind, Kind::SetupViolation(_))
    }

    /// Whether the failure reports a missing, extra or incorrect load bucket.
    pub fn is_load_bucket_mismatch(&self) -> bool {
        matches!(self.kind, Kind::LoadBucketMismatch(_))
    }

    /// Whether the failure reports a missing, unexpected or incorrectly attributed exception.
    pub fn is_missing_exception(&self) -> bool {
        matches!(self.kind, Kind::MissingException(_))
    }

    /// Whether the failure reports two operations that hold one resource at the same time.
    pub fn is_concurrency_violation(&self) -> bool {
        matches!(self.kind, Kind::ConcurrencyViolation(_))
    }

    /// Whether the failure reports a pinned operation whose row or bookings differ from its pin.
    pub fn is_pin_violation(&self) -> bool {
        matches!(self.kind, Kind::PinViolation(_))
    }

    /// Returns the backtrace captured at the failure site, if enabled.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for SchedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(f)?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl std::error::Error for SchedError {}

// Keep the shared constructor contract checked even before the consumers land.
const _: [fn(String) -> SchedError; 17] = [
    unsupported_feature,
    precedence_cycle,
    invalid_snapshot,
    invalid_result,
    duplicate_key,
    missing_reference,
    invalid_duration,
    calendar_violation,
    idle_time_violation,
    capability_violation,
    precedence_violation,
    material_violation,
    setup_violation,
    load_bucket_mismatch,
    missing_exception,
    concurrency_violation,
    pin_violation,
];
