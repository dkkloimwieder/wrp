//! Failures reported by the database and snapshot file APIs.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

use rust_decimal::Decimal;

/// An operation failure with a capture-site backtrace.
#[derive(Debug)]
pub struct Error {
    error_type: ErrorType,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum ErrorType {
    #[cfg(feature = "test-util")]
    #[error("flow benchmark failed: {0}")]
    Flow(String),
    #[error("invalid planning result: {0}")]
    InvalidResult(String),
    #[error("planned order {0} does not belong to the authoritative run")]
    StalePlannedOrder(uuid::Uuid),
    #[error("planned order {0} has a part without a saved operation. MRP must run again.")]
    MissingRunComponent(uuid::Uuid),
    #[error("firm planned order {0} is cancelled")]
    CancelledFirmPlannedOrder(uuid::Uuid),
    #[error("firm planned order {0} requires an active BOM site association")]
    InactiveBomSite(uuid::Uuid),
    #[error("firm planned order {0} has no active operation in its BOM revision")]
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
    RunTypeMismatch(uuid::Uuid, &'static str),
    #[error("run {0} requires final snapshot metadata and a persisted result")]
    RunNotPersisted(uuid::Uuid),
    #[error("snapshot metadata for run {0} has already been recorded")]
    SnapshotAlreadyRecorded(uuid::Uuid),
    #[error("unknown or unrelated {0} {1}")]
    Unknown(&'static str, String),
    #[error("{0} is not open")]
    Closed(&'static str),
    #[error("sales line {0} needs a promised date")]
    MissingPromise(uuid::Uuid),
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
    #[error("cannot scrap {1} units of work order {0}, because only {2} units are in process")]
    ScrapAboveProcess(String, Decimal, Decimal),
    #[error("inventory item does not match the work order input")]
    Item,
    #[error("inventory and input belong to different demand pools")]
    Pool,
    #[error("quantity must be positive and representable in the posting units{0}")]
    Quantity(String),
    #[error("{0}")]
    Fraction(String),
    #[error(
        "Planned order {0} has the {1}, which now has whole units. Run MRP again and firm the new order."
    )]
    FractionalPlan(uuid::Uuid, String),
    #[error("invalid planning timezone {0:?}")]
    Timezone(String),
    #[error("site {0} has no working calendar")]
    MissingCalendar(uuid::Uuid),
    #[error("cannot estimate duration for operation {0} at work center {1}: {2}")]
    InvalidDuration(String, uuid::Uuid, &'static str),
    #[error("work center {0} has zero capacity for the entire week")]
    ZeroCapacity(String),
    #[error("work order {0} has invalid progress ({1})")]
    WorkOrderFault(String, String),
    #[error("invalid {0} {1} in the extraction options")]
    InvalidOption(&'static str, String),
    #[error("planning horizon is out of range")]
    Horizon,
    #[error("cannot compute planning horizon: {0}")]
    Scheduling(Box<mrp_core::PlanError>),
    #[error("cannot schedule receipt: {0}")]
    ReceiptSchedule(Box<mrp_core::PlanError>),
    #[error("planning failed: {0}")]
    Planning(Box<mrp_core::PlanError>),
    #[error("{0}")]
    CostData(cost_core::CostErrors),
    #[error("unsupported snapshot format version {0}")]
    UnsupportedSnapshotVersion(u64),
    #[error("invalid snapshot document: {0}")]
    SnapshotJson(serde_json::Error),
    #[error("snapshot I/O failed: {0}")]
    SnapshotIo(std::io::Error),
    #[error("database operation failed: {0}")]
    Database(sqlx::Error),
}

fn capture(error_type: ErrorType) -> Error {
    Error {
        error_type,
        backtrace: Backtrace::capture(),
    }
}

#[cfg(feature = "test-util")]
pub(crate) fn flow(detail: impl fmt::Display) -> Error {
    capture(ErrorType::Flow(detail.to_string()))
}

pub(crate) fn invalid_result(detail: impl Into<String>) -> Error {
    capture(ErrorType::InvalidResult(detail.into()))
}

pub(crate) fn missing_run_component(id: uuid::Uuid) -> Error {
    capture(ErrorType::MissingRunComponent(id))
}

pub(crate) fn stale_planned_order(id: uuid::Uuid) -> Error {
    capture(ErrorType::StalePlannedOrder(id))
}

pub(crate) fn cancelled_firm_planned_order(id: uuid::Uuid) -> Error {
    capture(ErrorType::CancelledFirmPlannedOrder(id))
}

pub(crate) fn inactive_bom_site(id: uuid::Uuid) -> Error {
    capture(ErrorType::InactiveBomSite(id))
}

pub(crate) fn missing_bom_operation(id: uuid::Uuid) -> Error {
    capture(ErrorType::MissingBomOperation(id))
}

pub(crate) fn run_in_progress() -> Error {
    capture(ErrorType::RunInProgress)
}

pub(crate) fn invalid_run_scope() -> Error {
    capture(ErrorType::InvalidRunScope)
}

pub(crate) fn unknown_run(id: uuid::Uuid) -> Error {
    capture(ErrorType::UnknownRun(id))
}

pub(crate) fn wrong_run_status(id: uuid::Uuid, status: String) -> Error {
    capture(ErrorType::WrongRunStatus(id, status))
}

pub(crate) fn wrong_run_type(id: uuid::Uuid, expected: crate::RunType) -> Error {
    let expected = match expected {
        crate::RunType::Authoritative => "authoritative",
        crate::RunType::Simulation => "a simulation",
    };
    capture(ErrorType::RunTypeMismatch(id, expected))
}

pub(crate) fn run_not_persisted(id: uuid::Uuid) -> Error {
    capture(ErrorType::RunNotPersisted(id))
}

pub(crate) fn snapshot_already_recorded(id: uuid::Uuid) -> Error {
    capture(ErrorType::SnapshotAlreadyRecorded(id))
}

pub(crate) fn unknown(entity: &'static str, id: impl fmt::Display) -> Error {
    capture(ErrorType::Unknown(entity, id.to_string()))
}

pub(crate) fn missing_promise(id: uuid::Uuid) -> Error {
    capture(ErrorType::MissingPromise(id))
}

pub(crate) fn closed(entity: &'static str) -> Error {
    capture(ErrorType::Closed(entity))
}

pub(crate) fn wrong_uom() -> Error {
    capture(ErrorType::WrongUom(String::new()))
}

pub(crate) fn wrong_allocation_uom(number: &str, id: uuid::Uuid, unit: uuid::Uuid) -> Error {
    capture(ErrorType::WrongUom(format!(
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
    capture(ErrorType::WrongUom(format!(
        " (work order {order}{line}, uom_id {unit})"
    )))
}

pub(crate) fn location() -> Error {
    capture(ErrorType::Location)
}

pub(crate) fn stock(id: &str) -> Error {
    capture(ErrorType::Stock(id.into()))
}

pub(crate) fn overallocated_input(number: String, id: uuid::Uuid) -> Error {
    capture(ErrorType::OverallocatedInput(number, id))
}

pub(crate) fn overallocated_release(id: uuid::Uuid) -> Error {
    capture(ErrorType::OverallocatedRelease(id))
}

pub(crate) fn scrap_above_process(number: &str, quantity: Decimal, process: Decimal) -> Error {
    capture(ErrorType::ScrapAboveProcess(
        number.into(),
        quantity.normalize(),
        process.normalize(),
    ))
}

pub(crate) fn item() -> Error {
    capture(ErrorType::Item)
}

pub(crate) fn pool() -> Error {
    capture(ErrorType::Pool)
}

pub(crate) fn quantity() -> Error {
    capture(ErrorType::Quantity(String::new()))
}

pub(crate) fn posting_quantity(context: impl fmt::Display) -> Error {
    capture(ErrorType::Quantity(format!(" ({context})")))
}

pub(crate) fn fraction(field: &str, refusal: impl fmt::Display) -> Error {
    capture(ErrorType::Fraction(format!("{field}: {refusal}")))
}

pub(crate) fn fractional_plan(order: uuid::Uuid, found: &crate::whole_units::Fraction) -> Error {
    let quantity = format!(
        "{} {} for item {}",
        found.column, found.quantity, found.item
    );
    capture(ErrorType::FractionalPlan(order, quantity))
}

pub(crate) fn timezone(name: &str) -> Error {
    capture(ErrorType::Timezone(name.into()))
}

pub(crate) fn missing_calendar(site: uuid::Uuid) -> Error {
    capture(ErrorType::MissingCalendar(site))
}

pub(crate) fn invalid_duration(operation: &str, center: uuid::Uuid, reason: &'static str) -> Error {
    capture(ErrorType::InvalidDuration(operation.into(), center, reason))
}

pub(crate) fn work_order_fault(order: &str, reason: String) -> Error {
    capture(ErrorType::WorkOrderFault(order.to_owned(), reason))
}

pub(crate) fn invalid_option(field: &'static str, value: impl fmt::Display) -> Error {
    capture(ErrorType::InvalidOption(field, value.to_string()))
}

pub(crate) fn zero_capacity(number: &str) -> Error {
    capture(ErrorType::ZeroCapacity(number.into()))
}

pub(crate) fn horizon() -> Error {
    capture(ErrorType::Horizon)
}

pub(crate) fn scheduling(source: mrp_core::PlanError) -> Error {
    capture(ErrorType::Scheduling(Box::new(source)))
}

pub(crate) fn receipt_schedule(source: mrp_core::PlanError) -> Error {
    capture(ErrorType::ReceiptSchedule(Box::new(source)))
}

pub(crate) fn unsupported_snapshot_version(version: u64) -> Error {
    capture(ErrorType::UnsupportedSnapshotVersion(version))
}

pub(crate) fn snapshot_io(source: std::io::Error) -> Error {
    capture(ErrorType::SnapshotIo(source))
}

pub(crate) fn snapshot_json(source: serde_json::Error) -> Error {
    if source.is_io() {
        snapshot_io(source.into())
    } else {
        capture(ErrorType::SnapshotJson(source))
    }
}

impl Error {
    /// Returns whether the flow workload or report failed.
    #[cfg(feature = "test-util")]
    pub fn is_flow_error(&self) -> bool {
        matches!(self.error_type, ErrorType::Flow(_))
    }
    /// Returns whether a planning result could not be mapped to or from ledger rows.
    pub fn is_invalid_result(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidResult(_))
    }
    /// Returns whether firming needs a part that the run did not save.
    pub fn is_missing_run_component(&self) -> bool {
        matches!(self.error_type, ErrorType::MissingRunComponent(_))
    }
    /// Returns whether an unclaimed planned order belongs to a non-authoritative run.
    pub fn is_stale_planned_order(&self) -> bool {
        matches!(self.error_type, ErrorType::StalePlannedOrder(_))
    }
    /// Returns whether conversion was rejected because the firm planned order was cancelled.
    pub fn is_cancelled_firm_planned_order(&self) -> bool {
        matches!(self.error_type, ErrorType::CancelledFirmPlannedOrder(_))
    }
    /// Returns whether the BOM lacks active approval at the work order site.
    pub fn is_inactive_bom_site(&self) -> bool {
        matches!(self.error_type, ErrorType::InactiveBomSite(_))
    }
    /// Returns whether the selected BOM revision has no active operation to copy.
    pub fn is_missing_bom_operation(&self) -> bool {
        matches!(self.error_type, ErrorType::MissingBomOperation(_))
    }
    /// Returns whether another session owns the authoritative run lock.
    pub fn is_run_in_progress(&self) -> bool {
        matches!(self.error_type, ErrorType::RunInProgress)
    }
    /// Returns whether an authoritative run requested a subsidiary scope.
    pub fn is_invalid_run_scope(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidRunScope)
    }
    /// Returns whether the run does not exist.
    pub fn is_unknown_run(&self) -> bool {
        matches!(self.error_type, ErrorType::UnknownRun(_))
    }
    /// Returns whether the run has already left the running state.
    pub fn is_wrong_run_status(&self) -> bool {
        matches!(self.error_type, ErrorType::WrongRunStatus(..))
    }
    /// Returns whether the operation requires the other type of run.
    pub fn is_wrong_run_type(&self) -> bool {
        matches!(self.error_type, ErrorType::RunTypeMismatch(..))
    }
    /// Returns whether completion was attempted before persistence committed.
    pub fn is_run_not_persisted(&self) -> bool {
        matches!(self.error_type, ErrorType::RunNotPersisted(_))
    }
    /// Returns whether the run already recorded its snapshot metadata.
    pub fn is_snapshot_already_recorded(&self) -> bool {
        matches!(self.error_type, ErrorType::SnapshotAlreadyRecorded(_))
    }
    /// Returns whether a referenced row was missing or belonged to another document.
    pub fn is_unknown_id(&self) -> bool {
        matches!(self.error_type, ErrorType::Unknown(..))
    }
    /// Returns whether the requested planned or firm planned order was missing.
    pub fn is_unknown_order(&self) -> bool {
        matches!(
            self.error_type,
            ErrorType::Unknown("planned order" | "firm planned order", _)
        )
    }
    /// Returns whether the planner reported an internal invariant failure.
    pub fn is_internal_invariant(&self) -> bool {
        match &self.error_type {
            ErrorType::Scheduling(error)
            | ErrorType::ReceiptSchedule(error)
            | ErrorType::Planning(error) => error.is_internal_invariant(),
            _ => false,
        }
    }
    /// Returns whether a document or line was not open for posting.
    pub fn is_closed(&self) -> bool {
        matches!(self.error_type, ErrorType::Closed(_))
    }
    /// Returns whether a sales line lacked a promised date.
    pub fn is_missing_promise(&self) -> bool {
        matches!(self.error_type, ErrorType::MissingPromise(_))
    }
    /// Returns whether a quantity used an incompatible unit.
    pub fn is_wrong_uom(&self) -> bool {
        matches!(self.error_type, ErrorType::WrongUom(_))
    }
    /// Returns whether a stock location was ineligible at the posting site.
    pub fn is_invalid_location(&self) -> bool {
        matches!(self.error_type, ErrorType::Location)
    }
    /// Returns whether available stock was insufficient for consumption.
    pub fn is_insufficient_stock(&self) -> bool {
        matches!(self.error_type, ErrorType::Stock(_))
    }
    /// Returns whether a build would leave more reserved than an input still needs.
    pub fn is_overallocated_input(&self) -> bool {
        matches!(self.error_type, ErrorType::OverallocatedInput(..))
    }
    /// Returns whether a receipt would strand reservations on another purchase release.
    pub fn is_overallocated_release(&self) -> bool {
        matches!(self.error_type, ErrorType::OverallocatedRelease(_))
    }
    /// Returns whether a loss was larger than the units in process.
    pub fn is_scrap_above_process(&self) -> bool {
        matches!(self.error_type, ErrorType::ScrapAboveProcess(..))
    }
    /// Returns whether an input and inventory item differed.
    pub fn is_wrong_item(&self) -> bool {
        matches!(self.error_type, ErrorType::Item)
    }
    /// Returns whether an input and inventory demand pool differed.
    pub fn is_wrong_pool(&self) -> bool {
        matches!(self.error_type, ErrorType::Pool)
    }
    /// Returns whether a quantity was invalid or outside the supported precision.
    pub fn is_invalid_quantity(&self) -> bool {
        matches!(
            self.error_type,
            ErrorType::Quantity(_) | ErrorType::WorkOrderFault(..)
        )
    }
    /// Returns whether a posting had a fraction of a unit for an item with whole units.
    pub fn is_fraction(&self) -> bool {
        matches!(self.error_type, ErrorType::Fraction(_))
    }
    /// Returns whether a planned order has fractions for an item that has whole units now.
    pub fn is_fractional_plan(&self) -> bool {
        matches!(self.error_type, ErrorType::FractionalPlan(..))
    }
    /// Returns whether PostgreSQL rejected the planning timezone.
    pub fn is_invalid_timezone(&self) -> bool {
        matches!(self.error_type, ErrorType::Timezone(_))
    }
    /// Returns whether a site lacks a calendar assignment.
    pub fn is_missing_calendar(&self) -> bool {
        matches!(self.error_type, ErrorType::MissingCalendar(_))
    }
    /// Returns whether an operation or its shifts prevented a duration estimate.
    pub fn is_invalid_duration(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidDuration(..))
    }
    /// Returns whether a limited work center has no regular capacity.
    pub fn is_zero_capacity(&self) -> bool {
        matches!(self.error_type, ErrorType::ZeroCapacity(_))
    }
    /// Returns whether an extraction option was outside its range.
    pub fn is_invalid_option(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidOption(..))
    }
    /// Returns whether date arithmetic, a cycle or a calendar prevented horizon calculation.
    pub fn is_invalid_horizon(&self) -> bool {
        matches!(
            self.error_type,
            ErrorType::Horizon | ErrorType::Scheduling(_)
        )
    }
    /// Returns whether the site calendar prevented scheduling a receipt.
    pub fn is_receipt_schedule_error(&self) -> bool {
        matches!(self.error_type, ErrorType::ReceiptSchedule(_))
    }
    /// Returns whether the planning engine failed to produce a plan.
    pub fn is_planning_error(&self) -> bool {
        matches!(self.error_type, ErrorType::Planning(_))
    }
    /// Returns whether missing or invalid cost data prevented the standard cost.
    pub fn is_invalid_cost_data(&self) -> bool {
        matches!(self.error_type, ErrorType::CostData(_))
    }
    /// Returns all problems of the cost data, or none for another failure.
    pub fn cost_faults(&self) -> &[cost_core::CostFault] {
        match &self.error_type {
            ErrorType::CostData(errors) => errors.faults(),
            _ => &[],
        }
    }
    /// Returns whether the snapshot uses an unsupported format version.
    pub fn is_unsupported_snapshot_version(&self) -> bool {
        matches!(self.error_type, ErrorType::UnsupportedSnapshotVersion(_))
    }
    /// Returns whether the JSON or the snapshot document structure was invalid.
    pub fn is_invalid_snapshot_document(&self) -> bool {
        matches!(self.error_type, ErrorType::SnapshotJson(_))
    }
    /// Returns whether the snapshot reader or writer reported an I/O failure.
    pub fn is_snapshot_io(&self) -> bool {
        matches!(self.error_type, ErrorType::SnapshotIo(_))
    }
    /// Returns whether the database driver reported a failure.
    pub fn is_database(&self) -> bool {
        matches!(self.error_type, ErrorType::Database(_))
    }
}

impl From<mrp_core::PlanError> for Error {
    fn from(source: mrp_core::PlanError) -> Self {
        capture(ErrorType::Planning(Box::new(source)))
    }
}

impl From<cost_core::CostErrors> for Error {
    fn from(source: cost_core::CostErrors) -> Self {
        capture(ErrorType::CostData(source))
    }
}

impl From<sqlx::Error> for Error {
    fn from(source: sqlx::Error) -> Self {
        capture(ErrorType::Database(source))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error_type.fmt(f)?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.error_type {
            ErrorType::Database(source) => Some(source),
            ErrorType::SnapshotJson(source) => Some(source),
            ErrorType::SnapshotIo(source) => Some(source),
            ErrorType::Scheduling(source)
            | ErrorType::ReceiptSchedule(source)
            | ErrorType::Planning(source) => Some(source.as_ref()),
            _ => None,
        }
    }
}
