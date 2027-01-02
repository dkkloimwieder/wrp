//! Failures reported by scheduling and database operations.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

use sched_core::SchedError;
use uuid::Uuid;

use crate::RunType;

/// An operation failure with a capture-site backtrace.
#[derive(Debug)]
pub struct Error {
    error_type: ErrorType,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum ErrorType {
    #[error("database operation failed: {0}")]
    Database(sqlx::Error),
    #[error("invalid planning timezone {0:?}")]
    Timezone(String),
    #[error("scheduling horizon must end after snapshot_at and fit the supported time range")]
    Horizon,
    #[error("an authoritative scheduling run is already in progress")]
    RunInProgress,
    #[error("infinite capacity is for simulation only")]
    InvalidRunMode,
    #[error("material_scope order requires material_mode on.")]
    InvalidMaterialScope,
    #[error("max_days_early {0}")]
    InvalidMaxDaysEarly(&'static str),
    #[error("unknown scheduling run {0}")]
    UnknownRun(Uuid),
    #[error("scheduling run {0} is {1}, expected running")]
    WrongRunStatus(Uuid, String),
    #[error("scheduling run {0} must be {1}")]
    RunTypeMismatch(Uuid, &'static str),
    #[error("cannot schedule from MRP run {0} with status {1}")]
    UnusableMrpRun(Uuid, String),
    #[error("{0}")]
    IncompletePlan(Box<wamn_mrp::Error>),
    #[error("order {0}: {1}")]
    MissingBomOperation(String, String),
    #[error("{0} {1} has no active calendar")]
    MissingCalendar(&'static str, String),
    #[error("resource {0} has no working time in the scheduling horizon")]
    NoWorkingTime(String),
    #[error("invalid data for transfer {0}: {1}")]
    InvalidTransfer(String, String),
    #[error("operation {0} has no resource or group for work center {1}")]
    MissingResource(String, String),
    #[error("invalid duration for order {0}, operation {1}: {2}")]
    InvalidDuration(String, String, String),
    #[error("invalid requirements for order {0}, operation {1}: {2}")]
    InvalidRequirements(String, String, Box<str>),
    #[error("order {0}, operation {1} uses a unit outside the item's quantity family")]
    WrongUom(String, String),
    #[error("invalid quantity for {0}")]
    Quantity(String),
    #[error("unknown {0} {1}")]
    Unknown(&'static str, String),
    #[error("scheduling failed: {0}")]
    Scheduling(Box<SchedError>),
    #[error("invalid scheduling result: {0}")]
    InvalidResult(String),
}

fn capture(error_type: ErrorType) -> Error {
    Error {
        error_type,
        backtrace: Backtrace::capture(),
    }
}

pub(crate) fn timezone(name: &str) -> Error {
    capture(ErrorType::Timezone(name.into()))
}

pub(crate) fn horizon() -> Error {
    capture(ErrorType::Horizon)
}

pub(crate) fn run_in_progress() -> Error {
    capture(ErrorType::RunInProgress)
}

pub(crate) fn invalid_run_mode() -> Error {
    capture(ErrorType::InvalidRunMode)
}

pub(crate) fn invalid_material_scope() -> Error {
    capture(ErrorType::InvalidMaterialScope)
}

pub(crate) fn invalid_max_days_early(reason: &'static str) -> Error {
    capture(ErrorType::InvalidMaxDaysEarly(reason))
}

pub(crate) fn unknown_run(id: Uuid) -> Error {
    capture(ErrorType::UnknownRun(id))
}

pub(crate) fn wrong_run_status(id: Uuid, status: String) -> Error {
    capture(ErrorType::WrongRunStatus(id, status))
}

pub(crate) fn wrong_run_type(id: Uuid, expected: RunType) -> Error {
    let expected = match expected {
        RunType::Authoritative => "authoritative",
        RunType::Simulation => "a simulation",
    };
    capture(ErrorType::RunTypeMismatch(id, expected))
}

pub(crate) fn incomplete_plan(error: wamn_mrp::Error) -> Error {
    capture(ErrorType::IncompletePlan(Box::new(error)))
}

pub(crate) fn unusable_mrp_run(id: Uuid, status: String) -> Error {
    capture(ErrorType::UnusableMrpRun(id, status))
}

pub(crate) fn missing_bom_operation(order: &str, reason: &str) -> Error {
    capture(ErrorType::MissingBomOperation(order.into(), reason.into()))
}

pub(crate) fn missing_calendar(entity: &'static str, code: &str) -> Error {
    capture(ErrorType::MissingCalendar(entity, code.into()))
}

pub(crate) fn no_working_time(resource: &str) -> Error {
    capture(ErrorType::NoWorkingTime(resource.into()))
}

pub(crate) fn invalid_transfer(transfer: &str, reason: &str) -> Error {
    capture(ErrorType::InvalidTransfer(transfer.into(), reason.into()))
}

pub(crate) fn missing_resource(operation: &str, work_center: &str) -> Error {
    capture(ErrorType::MissingResource(
        operation.into(),
        work_center.into(),
    ))
}

pub(crate) fn invalid_duration(order: &str, operation: &str, reason: impl Into<String>) -> Error {
    capture(ErrorType::InvalidDuration(
        order.into(),
        operation.into(),
        reason.into(),
    ))
}

pub(crate) fn invalid_requirements(order: &str, operation: &str, reason: &str) -> Error {
    capture(ErrorType::InvalidRequirements(
        order.into(),
        operation.into(),
        reason.into(),
    ))
}

pub(crate) fn wrong_uom(order: &str, operation: &str) -> Error {
    capture(ErrorType::WrongUom(order.into(), operation.into()))
}

pub(crate) fn quantity(context: impl fmt::Display) -> Error {
    capture(ErrorType::Quantity(context.to_string()))
}

pub(crate) fn unknown(entity: &'static str, value: impl fmt::Display) -> Error {
    capture(ErrorType::Unknown(entity, value.to_string()))
}

pub(crate) fn invalid_result(detail: impl Into<String>) -> Error {
    capture(ErrorType::InvalidResult(detail.into()))
}

impl Error {
    /// Returns whether the database driver reported a failure.
    pub fn is_database(&self) -> bool {
        matches!(self.error_type, ErrorType::Database(_))
    }

    /// Returns whether PostgreSQL rejected the planning timezone.
    pub fn is_invalid_timezone(&self) -> bool {
        matches!(self.error_type, ErrorType::Timezone(_))
    }

    /// Returns whether the horizon was empty or a time was out of range.
    pub fn is_invalid_horizon(&self) -> bool {
        matches!(self.error_type, ErrorType::Horizon)
    }

    /// Returns whether another session owns the authoritative run lock.
    pub fn is_run_in_progress(&self) -> bool {
        matches!(self.error_type, ErrorType::RunInProgress)
    }

    /// Returns whether infinite capacity prevents publication.
    pub fn is_invalid_run_mode(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidRunMode)
    }

    /// Returns whether the material scope conflicts with the material mode.
    pub fn is_invalid_material_scope(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidMaterialScope)
    }

    /// Returns whether the scheduler rejected the early start limit.
    pub fn is_invalid_max_days_early(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidMaxDaysEarly(_))
    }

    /// Returns whether the scheduling run does not exist.
    pub fn is_unknown_run(&self) -> bool {
        matches!(self.error_type, ErrorType::UnknownRun(_))
    }

    /// Returns whether the run is in the wrong state for the operation.
    pub fn is_wrong_run_status(&self) -> bool {
        matches!(self.error_type, ErrorType::WrongRunStatus(..))
    }

    /// Returns whether the operation requires the other type of run.
    pub fn is_wrong_run_type(&self) -> bool {
        matches!(self.error_type, ErrorType::RunTypeMismatch(..))
    }

    /// Returns whether the selected MRP run cannot supply this schedule.
    pub fn is_unusable_mrp_run(&self) -> bool {
        matches!(
            self.error_type,
            ErrorType::UnusableMrpRun(..) | ErrorType::IncompletePlan(_)
        )
    }

    /// Returns whether the selected MRP run does not exist.
    pub fn is_unknown_mrp_run(&self) -> bool {
        matches!(&self.error_type, ErrorType::UnusableMrpRun(_, status) if status == "unknown")
    }

    /// Returns whether the engine rejected scheduling inputs or options.
    pub fn is_invalid_scheduling_input(&self) -> bool {
        matches!(&self.error_type, ErrorType::Scheduling(error) if
            error.is_unsupported_feature()
            || error.is_precedence_cycle()
            || error.is_invalid_snapshot()
            || error.is_duplicate_key()
            || error.is_missing_reference()
            || error.is_invalid_duration())
    }

    /// Returns whether the MRP order's BOM has no active operation.
    pub fn is_missing_bom_operation(&self) -> bool {
        matches!(self.error_type, ErrorType::MissingBomOperation(..))
    }

    /// Returns whether a site or resource lacks an active calendar.
    pub fn is_missing_calendar(&self) -> bool {
        matches!(self.error_type, ErrorType::MissingCalendar(..))
    }

    /// Returns whether an active resource has no working time to schedule.
    pub fn is_no_working_time(&self) -> bool {
        matches!(self.error_type, ErrorType::NoWorkingTime(_))
    }

    /// Returns whether a transfer has an invalid date, quantity or unit, or waits for its own goods.
    pub fn is_invalid_transfer(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidTransfer(..))
    }

    /// Returns whether an operation lacks a work center resource or group.
    pub fn is_missing_resource(&self) -> bool {
        matches!(self.error_type, ErrorType::MissingResource(..))
    }

    /// Returns whether an operation has invalid setup or run data.
    pub fn is_invalid_duration(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidDuration(..))
    }

    /// Returns whether an operation has too few or too many primary requirements.
    pub fn is_invalid_requirements(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidRequirements(..))
    }

    /// Returns whether a quantity used an incompatible unit.
    pub fn is_wrong_uom(&self) -> bool {
        matches!(self.error_type, ErrorType::WrongUom(..))
    }

    /// Returns whether a quantity was invalid or outside the supported precision.
    pub fn is_invalid_quantity(&self) -> bool {
        matches!(self.error_type, ErrorType::Quantity(_))
    }

    /// Returns whether a catalog value was unknown.
    pub fn is_unknown_value(&self) -> bool {
        matches!(self.error_type, ErrorType::Unknown(..))
    }

    /// Returns whether the scheduling engine reported a failure.
    pub fn is_scheduling_error(&self) -> bool {
        matches!(self.error_type, ErrorType::Scheduling(_))
    }

    /// Returns whether a scheduling result could not be mapped to ledger rows.
    pub fn is_invalid_result(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidResult(_))
    }
}

impl From<SchedError> for Error {
    fn from(source: SchedError) -> Self {
        capture(ErrorType::Scheduling(Box::new(source)))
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
            ErrorType::Scheduling(source) => Some(source.as_ref()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Error;
    use sched_core::{SchedTime, fixture::SnapshotBuilder, schedule};
    use std::error::Error as _;
    use uuid::Uuid;

    #[test]
    fn source_errors_keep_their_messages() -> anyhow::Result<()> {
        let mut snapshot = SnapshotBuilder::default().build();
        snapshot.config.horizon_end_at = SchedTime(0);
        let source = schedule(&snapshot)
            .err()
            .ok_or_else(|| anyhow::anyhow!("accepted zero horizon"))?;
        let detail = source.to_string();
        let error = Error::from(source);
        assert!(error.is_scheduling_error());
        assert!(error.to_string().contains(&detail));
        assert!(error.source().is_some());

        let error = Error::from(sqlx::Error::RowNotFound);
        assert!(error.is_database());
        assert!(
            error
                .to_string()
                .contains(&sqlx::Error::RowNotFound.to_string())
        );
        assert!(error.source().is_some());
        Ok(())
    }

    #[test]
    fn run_errors_identify_the_run() {
        let id = Uuid::nil();
        assert!(super::run_in_progress().is_run_in_progress());
        assert!(super::invalid_run_mode().is_invalid_run_mode());
        assert!(super::unknown_run(id).is_unknown_run());
        assert!(super::wrong_run_status(id, "failed".into()).is_wrong_run_status());
        assert!(super::wrong_run_type(id, crate::RunType::Simulation).is_wrong_run_type());
        let error = super::unusable_mrp_run(id, "failed".into());
        assert!(error.is_unusable_mrp_run());
        assert!(error.to_string().contains(&id.to_string()));
        assert!(error.to_string().contains("failed"));
    }

    #[test]
    fn input_errors_identify_business_objects() {
        let duration = super::invalid_duration("WO1", "OP10", "negative setup");
        assert!(duration.is_invalid_duration());
        assert!(duration.to_string().contains("negative setup"));
        let unit = super::wrong_uom("WO1", "OP10");
        assert!(unit.is_wrong_uom());
        for error in [duration, unit] {
            assert!(error.to_string().contains("WO1"));
            assert!(error.to_string().contains("OP10"));
        }
        let transfer = super::invalid_transfer("transfer:TO1-1", "no delivery date");
        assert!(transfer.is_invalid_transfer());
        assert!(transfer.to_string().contains("transfer:TO1-1: no delivery"));
        let calendar = super::missing_calendar("site", "PLANT");
        assert!(calendar.is_missing_calendar());
        assert!(calendar.to_string().contains("site PLANT"));
        let resource = super::missing_resource("OP10", "WC1");
        assert!(resource.is_missing_resource());
        assert!(resource.to_string().contains("OP10"));
        assert!(resource.to_string().contains("WC1"));
        assert!(super::quantity("WO1").is_invalid_quantity());
        assert!(super::unknown("phase", "other").is_unknown_value());
    }
}
