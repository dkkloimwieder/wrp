//! Failures reported by the database and snapshot file APIs.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

/// An operation failure with a capture-site backtrace.
#[derive(Debug)]
pub struct Error {
    kind: Kind,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum Kind {
    #[error("invalid planning result: {0}")]
    InvalidResult(String),
    #[error("proposal {0} does not belong to the authoritative run")]
    StaleProposal(uuid::Uuid),
    #[error("commitment {0} is cancelled")]
    CancelledCommitment(uuid::Uuid),
    #[error("commitment {0} requires an active BOM site association")]
    InactiveBomSite(uuid::Uuid),
    #[error("commitment {0} has no active operation in its BOM revision")]
    MissingBomOperation(uuid::Uuid),
    #[error("an authoritative run or planning timezone change is already in progress")]
    RunInProgress,
    #[error("only a simulation can specify a subsidiary")]
    InvalidRunScope,
    #[error("unknown run {0}")]
    UnknownRun(uuid::Uuid),
    #[error("run {0} is {1}, expected running")]
    WrongRunStatus(uuid::Uuid, String),
    #[error("run {0} must be {1}")]
    RunKindMismatch(uuid::Uuid, &'static str),
    #[error("run {0} requires final snapshot metadata and a persisted result")]
    RunNotPersisted(uuid::Uuid),
    #[error("snapshot metadata for run {0} has already been recorded")]
    SnapshotAlreadyRecorded(uuid::Uuid),
    #[error("unknown or unrelated {0} {1}")]
    Unknown(&'static str, String),
    #[error("{0} is not open")]
    Closed(&'static str),
    #[error("unit does not belong to the item's quantity family{0}")]
    WrongUom(String),
    #[error("location is outside the site or unsuitable for stock")]
    Location,
    #[error("insufficient available stock on inventory {0}")]
    Stock(String),
    #[error("active reservations exceed the remaining requirement of work order input {0} ({1})")]
    OverallocatedInput(String, uuid::Uuid),
    #[error("receipt would leave insufficient supply for reservations on purchase release {0}")]
    OverallocatedRelease(uuid::Uuid),
    #[error("inventory item does not match the work order input")]
    Item,
    #[error("inventory and input belong to different demand pools")]
    Pool,
    #[error("quantity must be positive and representable in the posting units{0}")]
    Quantity(String),
    #[error("invalid planning timezone {0:?}")]
    Timezone(String),
    #[error("site {0} has no working calendar")]
    MissingCalendar(uuid::Uuid),
    #[error("planning horizon is out of range")]
    Horizon,
    #[error("cannot compute planning horizon: {0}")]
    Scheduling(Box<mrp_core::PlanError>),
    #[error("cannot schedule receipt: {0}")]
    ReceiptSchedule(Box<mrp_core::PlanError>),
    #[error("planning failed: {0}")]
    Planning(Box<mrp_core::PlanError>),
    #[error("unsupported snapshot format version {0}")]
    UnsupportedSnapshotVersion(u64),
    #[error("invalid snapshot document: {0}")]
    SnapshotJson(serde_json::Error),
    #[error("snapshot I/O failed: {0}")]
    SnapshotIo(std::io::Error),
    #[error("database operation failed: {0}")]
    Database(sqlx::Error),
}

fn capture(kind: Kind) -> Error {
    Error {
        kind,
        backtrace: Backtrace::capture(),
    }
}

pub(crate) fn invalid_result(detail: impl Into<String>) -> Error {
    capture(Kind::InvalidResult(detail.into()))
}

pub(crate) fn stale_proposal(id: uuid::Uuid) -> Error {
    capture(Kind::StaleProposal(id))
}

pub(crate) fn cancelled_commitment(id: uuid::Uuid) -> Error {
    capture(Kind::CancelledCommitment(id))
}

pub(crate) fn inactive_bom_site(id: uuid::Uuid) -> Error {
    capture(Kind::InactiveBomSite(id))
}

pub(crate) fn missing_bom_operation(id: uuid::Uuid) -> Error {
    capture(Kind::MissingBomOperation(id))
}

pub(crate) fn run_in_progress() -> Error {
    capture(Kind::RunInProgress)
}

pub(crate) fn invalid_run_scope() -> Error {
    capture(Kind::InvalidRunScope)
}

pub(crate) fn unknown_run(id: uuid::Uuid) -> Error {
    capture(Kind::UnknownRun(id))
}

pub(crate) fn wrong_run_status(id: uuid::Uuid, status: String) -> Error {
    capture(Kind::WrongRunStatus(id, status))
}

pub(crate) fn wrong_run_kind(id: uuid::Uuid, expected: crate::RunKind) -> Error {
    let expected = match expected {
        crate::RunKind::Authoritative => "authoritative",
        crate::RunKind::Simulation => "a simulation",
    };
    capture(Kind::RunKindMismatch(id, expected))
}

pub(crate) fn run_not_persisted(id: uuid::Uuid) -> Error {
    capture(Kind::RunNotPersisted(id))
}

pub(crate) fn snapshot_already_recorded(id: uuid::Uuid) -> Error {
    capture(Kind::SnapshotAlreadyRecorded(id))
}

pub(crate) fn unknown(entity: &'static str, id: impl fmt::Display) -> Error {
    capture(Kind::Unknown(entity, id.to_string()))
}

pub(crate) fn closed(entity: &'static str) -> Error {
    capture(Kind::Closed(entity))
}

pub(crate) fn wrong_uom() -> Error {
    capture(Kind::WrongUom(String::new()))
}

pub(crate) fn wrong_allocation_uom(number: &str, id: uuid::Uuid, unit: uuid::Uuid) -> Error {
    capture(Kind::WrongUom(format!(
        " (allocation line {number} ({id}), uom_id {unit})"
    )))
}

pub(crate) fn wrong_work_order_uom(
    order: &str,
    input: Option<(i32, i32)>,
    unit: Option<uuid::Uuid>,
) -> Error {
    let line = match input {
        Some((operation, line)) => format!(", operation {operation}, line {line}"),
        None => String::new(),
    };
    let unit = unit.map_or_else(|| "NULL".into(), |id| id.to_string());
    capture(Kind::WrongUom(format!(
        " (work order {order}{line}, uom_id {unit})"
    )))
}

pub(crate) fn location() -> Error {
    capture(Kind::Location)
}

pub(crate) fn stock(id: &str) -> Error {
    capture(Kind::Stock(id.into()))
}

pub(crate) fn overallocated_input(number: String, id: uuid::Uuid) -> Error {
    capture(Kind::OverallocatedInput(number, id))
}

pub(crate) fn overallocated_release(id: uuid::Uuid) -> Error {
    capture(Kind::OverallocatedRelease(id))
}

pub(crate) fn item() -> Error {
    capture(Kind::Item)
}

pub(crate) fn pool() -> Error {
    capture(Kind::Pool)
}

pub(crate) fn quantity() -> Error {
    capture(Kind::Quantity(String::new()))
}

pub(crate) fn posting_quantity(context: impl fmt::Display) -> Error {
    capture(Kind::Quantity(format!(" ({context})")))
}

pub(crate) fn timezone(name: &str) -> Error {
    capture(Kind::Timezone(name.into()))
}

pub(crate) fn missing_calendar(site: uuid::Uuid) -> Error {
    capture(Kind::MissingCalendar(site))
}

pub(crate) fn horizon() -> Error {
    capture(Kind::Horizon)
}

pub(crate) fn scheduling(source: mrp_core::PlanError) -> Error {
    capture(Kind::Scheduling(Box::new(source)))
}

pub(crate) fn receipt_schedule(source: mrp_core::PlanError) -> Error {
    capture(Kind::ReceiptSchedule(Box::new(source)))
}

pub(crate) fn unsupported_snapshot_version(version: u64) -> Error {
    capture(Kind::UnsupportedSnapshotVersion(version))
}

pub(crate) fn snapshot_io(source: std::io::Error) -> Error {
    capture(Kind::SnapshotIo(source))
}

pub(crate) fn snapshot_json(source: serde_json::Error) -> Error {
    if source.is_io() {
        snapshot_io(source.into())
    } else {
        capture(Kind::SnapshotJson(source))
    }
}

impl Error {
    /// Returns whether a planning result could not be mapped to or from ledger rows.
    pub fn is_invalid_result(&self) -> bool {
        matches!(self.kind, Kind::InvalidResult(_))
    }
    /// Returns whether an unclaimed proposal belongs to a non-authoritative run.
    pub fn is_stale_proposal(&self) -> bool {
        matches!(self.kind, Kind::StaleProposal(_))
    }
    /// Returns whether conversion was rejected because the commitment was cancelled.
    pub fn is_cancelled_commitment(&self) -> bool {
        matches!(self.kind, Kind::CancelledCommitment(_))
    }
    /// Returns whether the BOM lacks active approval at the work order site.
    pub fn is_inactive_bom_site(&self) -> bool {
        matches!(self.kind, Kind::InactiveBomSite(_))
    }
    /// Returns whether the selected BOM revision has no active operation to copy.
    pub fn is_missing_bom_operation(&self) -> bool {
        matches!(self.kind, Kind::MissingBomOperation(_))
    }
    /// Returns whether another session owns the authoritative run lock.
    pub fn is_run_in_progress(&self) -> bool {
        matches!(self.kind, Kind::RunInProgress)
    }
    /// Returns whether an authoritative run requested a subsidiary scope.
    pub fn is_invalid_run_scope(&self) -> bool {
        matches!(self.kind, Kind::InvalidRunScope)
    }
    /// Returns whether the run does not exist.
    pub fn is_unknown_run(&self) -> bool {
        matches!(self.kind, Kind::UnknownRun(_))
    }
    /// Returns whether the run has already left the running state.
    pub fn is_wrong_run_status(&self) -> bool {
        matches!(self.kind, Kind::WrongRunStatus(..))
    }
    /// Returns whether the operation requires the other kind of run.
    pub fn is_wrong_run_kind(&self) -> bool {
        matches!(self.kind, Kind::RunKindMismatch(..))
    }
    /// Returns whether completion was attempted before persistence committed.
    pub fn is_run_not_persisted(&self) -> bool {
        matches!(self.kind, Kind::RunNotPersisted(_))
    }
    /// Returns whether the run already recorded its snapshot metadata.
    pub fn is_snapshot_already_recorded(&self) -> bool {
        matches!(self.kind, Kind::SnapshotAlreadyRecorded(_))
    }
    /// Returns whether a referenced row was missing or belonged to another document.
    pub fn is_unknown_id(&self) -> bool {
        matches!(self.kind, Kind::Unknown(..))
    }
    /// Returns whether a document or line was not open for posting.
    pub fn is_closed(&self) -> bool {
        matches!(self.kind, Kind::Closed(_))
    }
    /// Returns whether a quantity used an incompatible unit.
    pub fn is_wrong_uom(&self) -> bool {
        matches!(self.kind, Kind::WrongUom(_))
    }
    /// Returns whether a stock location was ineligible at the posting site.
    pub fn is_invalid_location(&self) -> bool {
        matches!(self.kind, Kind::Location)
    }
    /// Returns whether available stock was insufficient for consumption.
    pub fn is_insufficient_stock(&self) -> bool {
        matches!(self.kind, Kind::Stock(_))
    }
    /// Returns whether a build would leave more reserved than an input still needs.
    pub fn is_overallocated_input(&self) -> bool {
        matches!(self.kind, Kind::OverallocatedInput(..))
    }
    /// Returns whether a receipt would strand reservations on another purchase release.
    pub fn is_overallocated_release(&self) -> bool {
        matches!(self.kind, Kind::OverallocatedRelease(_))
    }
    /// Returns whether an input and inventory item differed.
    pub fn is_wrong_item(&self) -> bool {
        matches!(self.kind, Kind::Item)
    }
    /// Returns whether an input and inventory demand pool differed.
    pub fn is_wrong_pool(&self) -> bool {
        matches!(self.kind, Kind::Pool)
    }
    /// Returns whether a quantity was invalid or outside the supported precision.
    pub fn is_invalid_quantity(&self) -> bool {
        matches!(self.kind, Kind::Quantity(_))
    }
    /// Returns whether PostgreSQL rejected the planning timezone.
    pub fn is_invalid_timezone(&self) -> bool {
        matches!(self.kind, Kind::Timezone(_))
    }
    /// Returns whether a site lacks a calendar assignment.
    pub fn is_missing_calendar(&self) -> bool {
        matches!(self.kind, Kind::MissingCalendar(_))
    }
    /// Returns whether date arithmetic, a cycle or a calendar prevented horizon calculation.
    pub fn is_invalid_horizon(&self) -> bool {
        matches!(self.kind, Kind::Horizon | Kind::Scheduling(_))
    }
    /// Returns whether the site calendar prevented scheduling a receipt.
    pub fn is_receipt_schedule_error(&self) -> bool {
        matches!(self.kind, Kind::ReceiptSchedule(_))
    }
    /// Returns whether the planning engine failed to produce a plan.
    pub fn is_planning_error(&self) -> bool {
        matches!(self.kind, Kind::Planning(_))
    }
    /// Returns whether the snapshot uses an unsupported format version.
    pub fn is_unsupported_snapshot_version(&self) -> bool {
        matches!(self.kind, Kind::UnsupportedSnapshotVersion(_))
    }
    /// Returns whether the JSON or the snapshot document structure was invalid.
    pub fn is_invalid_snapshot_document(&self) -> bool {
        matches!(self.kind, Kind::SnapshotJson(_))
    }
    /// Returns whether the snapshot reader or writer reported an I/O failure.
    pub fn is_snapshot_io(&self) -> bool {
        matches!(self.kind, Kind::SnapshotIo(_))
    }
    /// Returns whether the database driver reported a failure.
    pub fn is_database(&self) -> bool {
        matches!(self.kind, Kind::Database(_))
    }
}

impl From<mrp_core::PlanError> for Error {
    fn from(source: mrp_core::PlanError) -> Self {
        capture(Kind::Planning(Box::new(source)))
    }
}

impl From<sqlx::Error> for Error {
    fn from(source: sqlx::Error) -> Self {
        capture(Kind::Database(source))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(f)?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            Kind::Database(source) => Some(source),
            Kind::SnapshotJson(source) => Some(source),
            Kind::SnapshotIo(source) => Some(source),
            Kind::Scheduling(source) | Kind::ReceiptSchedule(source) | Kind::Planning(source) => {
                Some(source.as_ref())
            }
            _ => None,
        }
    }
}
