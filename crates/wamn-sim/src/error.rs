//! Failures of the storage and the run of a simulation.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

use chrono::NaiveDate;
use mrp_core::PlanError;
use sim_core::SimError;
use sim_core::result::ResultError;
use sim_core::settings::SettingFault;
use sqlx::postgres::{PgDatabaseError, PgSeverity};
use uuid::Uuid;

use crate::metric::{MetricFault, status_text};
use crate::{DataProblem, DataProblemCode, MAX_DELETED_RUNS, RowFault, RunStatus};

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
    #[error("another simulation runs in this database{}", .0.map(|id| format!(": {id}")).unwrap_or_default())]
    RunInProgress(Option<Uuid>),
    #[error("invalid simulation settings: {}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    InvalidSettings(Vec<SettingFault>),
    #[error("{}", .0.iter().map(|problem| problem.message.as_str()).collect::<Vec<_>>().join(" "))]
    UnsupportedData(Vec<DataProblem>),
    #[error("{}", status_text(*.1))]
    RunWithoutResults(Uuid, RunStatus),
    #[error("the metric request is not possible: {}", .0.iter().map(|fault| fault.message.as_str()).collect::<Vec<_>>().join(" "))]
    InvalidMetricRequest(Vec<MetricFault>),
    #[error("unknown simulation run {0}")]
    UnknownRun(Uuid),
    #[error("unknown simulation runs: {}", list(.0))]
    UnknownRuns(Vec<Uuid>),
    #[error("simulation run {0} has already ended. Its status is {status}", status = .1.name())]
    AlreadyEnded(Uuid, RunStatus),
    #[error("simulation run {0} has no results. Its status is {status}", status = .1.name())]
    NotCompleted(Uuid, RunStatus),
    #[error("these simulation runs are running, cancel them first: {}", list(.0))]
    StillRunning(Vec<Uuid>),
    #[error("{0} simulation runs are too many for one delete, the limit is {MAX_DELETED_RUNS}")]
    TooManyRuns(usize),
    #[error("simulation run {0} was canceled")]
    RunCanceled(Uuid),
    #[error("simulation run {0} lost its database session: {1}")]
    SessionLost(Uuid, sqlx::Error),
    #[error("simulation run {0} was deleted or is no longer running")]
    RunEnded(Uuid),
    #[error("simulation run {0} failed: {1}")]
    RunFailed(Uuid, String),
    #[error("{0}")]
    InvalidResult(Box<ResultError>),
    #[error("{0} {1:?} is not a UUID")]
    InvalidId(&'static str, String),
    #[error("the result has {0}")]
    OtherExtent(String),
    #[error("the planning time zone changed from {0} to {1} since the start of the run")]
    TimezoneChanged(String, String),
    #[error("{0} is outside the supported dates")]
    OutOfRange(&'static str),
    #[error("the data setup could not be read for MRP: {0}")]
    Planning(Box<wamn_mrp::Error>),
    #[error("the data setup could not be read for the scheduler: {0}")]
    Scheduling(Box<wamn_sched::Error>),
    #[error("MRP refuses the data setup for the plan of {0}: {1}")]
    PlanRefused(NaiveDate, Box<PlanError>),
    #[error("{0}")]
    Simulation(Box<SimError>),
    #[error("a calculation could not run: {0}")]
    Task(String),
    #[error("the import code failed: {0}")]
    Import(Box<wamn_import::Error>),
    #[error("{0}")]
    InvalidDataSet(String),
    #[error("the data set has {} errors", .0.len())]
    WrongRows(Vec<RowFault>),
    #[error("a data set with the name {0} exists")]
    DataSetNameTaken(String),
    #[error("unknown data set")]
    UnknownDataSet,
}

fn list(ids: &[Uuid]) -> String {
    let ids: Vec<_> = ids.iter().map(Uuid::to_string).collect();
    ids.join(", ")
}

fn capture(error_type: ErrorType) -> Error {
    Error {
        error_type,
        backtrace: Backtrace::capture(),
    }
}

pub(crate) fn run_in_progress(running: Option<Uuid>) -> Error {
    capture(ErrorType::RunInProgress(running))
}

/// Reports all faults of the settings together.
pub(crate) fn invalid_settings(faults: Vec<SettingFault>) -> Error {
    capture(ErrorType::InvalidSettings(faults))
}

/// Reports all data together that a simulation cannot start with.
pub(crate) fn unsupported_data(problems: Vec<DataProblem>) -> Error {
    capture(ErrorType::UnsupportedData(problems))
}

pub(crate) fn unknown_run(id: Uuid) -> Error {
    capture(ErrorType::UnknownRun(id))
}

/// Reports all runs of a delete together that do not exist.
pub(crate) fn unknown_runs(ids: Vec<Uuid>) -> Error {
    capture(ErrorType::UnknownRuns(ids))
}

/// Reports a cancel that came after the end of the run.
pub(crate) fn already_ended(id: Uuid, status: RunStatus) -> Error {
    capture(ErrorType::AlreadyEnded(id, status))
}

/// Reports the start of a test from a run without results.
pub(crate) fn not_completed(id: Uuid, status: RunStatus) -> Error {
    capture(ErrorType::NotCompleted(id, status))
}

/// Reports all runs of a delete together that have not ended.
pub(crate) fn still_running(ids: Vec<Uuid>) -> Error {
    capture(ErrorType::StillRunning(ids))
}

pub(crate) fn too_many_runs(count: usize) -> Error {
    capture(ErrorType::TooManyRuns(count))
}

/// Reports to the process of a run that its row now has the status canceled.
pub(crate) fn run_canceled(id: Uuid) -> Error {
    capture(ErrorType::RunCanceled(id))
}

/// Reports a read of results that do not exist yet or never will.
pub(crate) fn run_without_results(id: Uuid, status: RunStatus) -> Error {
    capture(ErrorType::RunWithoutResults(id, status))
}

/// Reports all faults of a metric request together.
pub(crate) fn invalid_metric_request(faults: Vec<MetricFault>) -> Error {
    capture(ErrorType::InvalidMetricRequest(faults))
}

pub(crate) fn session_lost(id: Uuid, source: sqlx::Error) -> Error {
    capture(ErrorType::SessionLost(id, source))
}

/// Separates a session that ended during the final write from other database errors.
pub(crate) fn write_failed(id: Uuid, source: sqlx::Error) -> Error {
    let session_ended = match &source {
        // PostgreSQL ends the session after an error of these two severities.
        sqlx::Error::Database(db) => db
            .try_downcast_ref::<PgDatabaseError>()
            .is_some_and(|pg| matches!(pg.severity(), PgSeverity::Fatal | PgSeverity::Panic)),
        sqlx::Error::Io(_) | sqlx::Error::Protocol(_) => true,
        _ => false,
    };
    if session_ended {
        session_lost(id, source)
    } else {
        source.into()
    }
}

pub(crate) fn run_ended(id: Uuid) -> Error {
    capture(ErrorType::RunEnded(id))
}

pub(crate) fn run_failed(id: Uuid, message: String) -> Error {
    capture(ErrorType::RunFailed(id, message))
}

pub(crate) fn invalid_id(name: &'static str, value: &str) -> Error {
    capture(ErrorType::InvalidId(name, value.into()))
}

/// Reports a result with other policies or trials than its run.
pub(crate) fn other_extent(difference: String) -> Error {
    capture(ErrorType::OtherExtent(difference))
}

pub(crate) fn timezone_changed(expected: &str, found: &str) -> Error {
    capture(ErrorType::TimezoneChanged(expected.into(), found.into()))
}

pub(crate) fn out_of_range(name: &'static str) -> Error {
    capture(ErrorType::OutOfRange(name))
}

/// Reports data with which the plan of this date cannot start.
pub(crate) fn plan_refused(date: NaiveDate, source: PlanError) -> Error {
    capture(ErrorType::PlanRefused(date, Box::new(source)))
}

/// Reports a calculation that did not run or whose answer cannot be written.
pub(crate) fn task(source: &dyn std::error::Error) -> Error {
    capture(ErrorType::Task(source.to_string()))
}

/// Reports a wrong name or a wrong number of rows of a data set.
pub(crate) fn invalid_data_set(message: String) -> Error {
    capture(ErrorType::InvalidDataSet(message))
}

pub(crate) fn wrong_rows(faults: Vec<RowFault>) -> Error {
    capture(ErrorType::WrongRows(faults))
}

pub(crate) fn data_set_name_taken(name: &str) -> Error {
    capture(ErrorType::DataSetNameTaken(name.into()))
}

pub(crate) fn unknown_data_set() -> Error {
    capture(ErrorType::UnknownDataSet)
}

impl From<wamn_import::Error> for Error {
    fn from(source: wamn_import::Error) -> Self {
        capture(ErrorType::Import(Box::new(source)))
    }
}

impl Error {
    /// Returns whether a data set has a wrong name or a wrong number of rows, or a delete too
    /// many IDs. The text is for the user.
    pub fn is_invalid_data_set(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidDataSet(_))
    }

    /// Returns the wrong rows of a new data set, otherwise nothing.
    pub fn data_set_faults(&self) -> &[RowFault] {
        match &self.error_type {
            ErrorType::WrongRows(faults) => faults,
            _ => &[],
        }
    }

    /// Returns whether another data set has the name.
    pub fn is_data_set_name_taken(&self) -> bool {
        matches!(self.error_type, ErrorType::DataSetNameTaken(_))
    }

    /// Returns whether a delete names a data set that does not exist.
    pub fn is_unknown_data_set(&self) -> bool {
        matches!(self.error_type, ErrorType::UnknownDataSet)
    }

    /// Returns whether the database driver reported a failure that is not a lost run.
    ///
    /// A connection that fails during the commit of a run is such a failure,
    /// because the end of the run can already be stored. Read the run to know.
    pub fn is_database(&self) -> bool {
        matches!(self.error_type, ErrorType::Database(_))
    }

    /// Returns whether the database failed, also during the work of MRP or the scheduler.
    pub(crate) fn is_database_failure(&self) -> bool {
        match &self.error_type {
            ErrorType::Database(_) => true,
            ErrorType::Planning(source) => source.is_database(),
            ErrorType::Scheduling(source) => source.is_database(),
            ErrorType::Import(source) => source.is_database(),
            _ => false,
        }
    }

    /// Returns whether another simulation holds the lock of this database.
    pub fn is_run_in_progress(&self) -> bool {
        matches!(self.error_type, ErrorType::RunInProgress(_))
    }

    /// Returns whether a test needs the results of a run that has none.
    pub fn is_not_completed(&self) -> bool {
        matches!(self.error_type, ErrorType::NotCompleted(..))
    }

    /// Returns the run that prevents a new start.
    ///
    /// It is absent for other errors, and while the other run has no row yet.
    pub fn running_run(&self) -> Option<Uuid> {
        match self.error_type {
            ErrorType::RunInProgress(running) => running,
            _ => None,
        }
    }

    /// Returns whether the settings or the totals of a new run cannot be stored.
    pub fn is_invalid_settings(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidSettings(_))
    }

    /// Returns each fault of invalid settings, otherwise nothing.
    pub fn setting_faults(&self) -> &[SettingFault] {
        match &self.error_type {
            ErrorType::InvalidSettings(faults) => faults,
            _ => &[],
        }
    }

    /// Returns whether the database has data that a simulation cannot start with.
    pub fn is_unsupported_data(&self) -> bool {
        matches!(self.error_type, ErrorType::UnsupportedData(_))
    }

    /// Returns the data that prevents the start, otherwise nothing.
    pub fn data_problems(&self) -> &[DataProblem] {
        match &self.error_type {
            ErrorType::UnsupportedData(problems) => problems,
            _ => &[],
        }
    }

    /// Returns whether the planning time zone differs from the one of the settings.
    pub fn is_timezone_changed(&self) -> bool {
        matches!(self.error_type, ErrorType::TimezoneChanged(..))
    }

    /// Returns whether the start data is the reason, and not the database or a stop.
    pub(crate) fn is_of_data(&self) -> bool {
        match &self.error_type {
            ErrorType::Simulation(error) => !error.is_stopped(),
            ErrorType::Planning(_)
            | ErrorType::Scheduling(_)
            | ErrorType::UnsupportedData(_)
            | ErrorType::PlanRefused(..)
            | ErrorType::OutOfRange(_) => !self.is_database_failure(),
            _ => false,
        }
    }

    /// Returns whether the start data can be free of this error in a shorter range.
    ///
    /// The database reads nothing more after its own error. All data problems but the
    /// closed work centers belong to the counted days in each range.
    pub(crate) fn can_need_a_shorter_range(&self) -> bool {
        match &self.error_type {
            ErrorType::Planning(error) => !error.is_database(),
            ErrorType::Scheduling(error) => !error.is_database(),
            ErrorType::UnsupportedData(problems) => {
                let mut codes = problems.iter().map(|problem| problem.code);
                codes.all(|code| code == DataProblemCode::ClosedWorkCenters)
            }
            ErrorType::PlanRefused(..) | ErrorType::Simulation(_) | ErrorType::OutOfRange(_) => {
                true
            }
            _ => false,
        }
    }

    /// Returns whether MRP cannot use the catalog.
    pub fn is_planning(&self) -> bool {
        match &self.error_type {
            ErrorType::Planning(_) | ErrorType::PlanRefused(..) => true,
            ErrorType::Simulation(error) => error.is_planning(),
            _ => false,
        }
    }

    /// Returns whether the scheduler cannot use the catalog.
    pub fn is_scheduling(&self) -> bool {
        matches!(self.error_type, ErrorType::Scheduling(_))
    }

    /// Returns whether the run does not exist, or one of the runs of a delete.
    pub fn is_unknown_run(&self) -> bool {
        matches!(
            self.error_type,
            ErrorType::UnknownRun(_) | ErrorType::UnknownRuns(_)
        )
    }

    /// Returns whether a delete names runs that have not ended.
    pub fn is_run_still_running(&self) -> bool {
        matches!(self.error_type, ErrorType::StillRunning(_))
    }

    /// Returns the runs that prevent a delete, otherwise nothing.
    ///
    /// They are [unknown](Self::is_unknown_run) or [still running](Self::is_run_still_running).
    pub fn refused_runs(&self) -> &[Uuid] {
        match &self.error_type {
            ErrorType::UnknownRuns(ids) | ErrorType::StillRunning(ids) => ids,
            _ => &[],
        }
    }

    /// Returns whether a delete names more runs than the [limit](crate::MAX_DELETED_RUNS).
    pub fn is_too_many_runs(&self) -> bool {
        matches!(self.error_type, ErrorType::TooManyRuns(_))
    }

    /// Returns whether a cancel came after the end of the run.
    pub fn is_run_already_ended(&self) -> bool {
        self.ended_run().is_some()
    }

    /// Returns the run and its status if a cancel came after its end, otherwise nothing.
    pub fn ended_run(&self) -> Option<(Uuid, RunStatus)> {
        match self.error_type {
            ErrorType::AlreadyEnded(id, status) => Some((id, status)),
            _ => None,
        }
    }

    /// Returns whether somebody canceled the run. Its row has the status canceled.
    pub fn is_run_canceled(&self) -> bool {
        matches!(self.error_type, ErrorType::RunCanceled(_))
    }

    /// Returns the state of a run whose results do not exist, otherwise nothing.
    pub fn run_without_results(&self) -> Option<RunStatus> {
        match self.error_type {
            ErrorType::RunWithoutResults(_, status) => Some(status),
            _ => None,
        }
    }

    /// Returns whether the run is not completed, so it has no results to read.
    pub fn is_run_without_results(&self) -> bool {
        self.run_without_results().is_some()
    }

    /// Returns whether a metric request is well formed but not possible.
    pub fn is_invalid_metric_request(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidMetricRequest(_))
    }

    /// Returns each fault of a metric request, otherwise nothing.
    pub fn metric_faults(&self) -> &[MetricFault] {
        match &self.error_type {
            ErrorType::InvalidMetricRequest(faults) => faults,
            _ => &[],
        }
    }

    /// Returns whether the run lost its session, was deleted or was ended by another run.
    ///
    /// Such a run stored no results and cannot store them later.
    pub fn is_run_lost(&self) -> bool {
        matches!(
            self.error_type,
            ErrorType::SessionLost(..) | ErrorType::RunEnded(_)
        )
    }

    /// Returns whether the start data or the calculation failed.
    pub fn is_run_failed(&self) -> bool {
        matches!(self.error_type, ErrorType::RunFailed(..))
    }

    /// Returns whether the results break a rule of the stored values or belong to another run.
    pub fn is_invalid_result(&self) -> bool {
        matches!(
            self.error_type,
            ErrorType::InvalidResult(_) | ErrorType::InvalidId(..) | ErrorType::OtherExtent(_)
        )
    }
}

impl From<sqlx::Error> for Error {
    fn from(source: sqlx::Error) -> Self {
        capture(ErrorType::Database(source))
    }
}

impl From<wamn_mrp::Error> for Error {
    fn from(source: wamn_mrp::Error) -> Self {
        capture(ErrorType::Planning(Box::new(source)))
    }
}

impl From<wamn_sched::Error> for Error {
    fn from(source: wamn_sched::Error) -> Self {
        capture(ErrorType::Scheduling(Box::new(source)))
    }
}

impl From<SimError> for Error {
    fn from(source: SimError) -> Self {
        if source.is_invalid_settings() {
            return invalid_settings(source.setting_faults().to_vec());
        }
        capture(ErrorType::Simulation(Box::new(source)))
    }
}

impl From<ResultError> for Error {
    fn from(source: ResultError) -> Self {
        capture(ErrorType::InvalidResult(Box::new(source)))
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
            ErrorType::Database(source) | ErrorType::SessionLost(_, source) => Some(source),
            ErrorType::InvalidResult(source) => Some(source.as_ref()),
            ErrorType::Planning(source) => Some(source.as_ref()),
            ErrorType::Scheduling(source) => Some(source.as_ref()),
            ErrorType::Import(source) => Some(source.as_ref()),
            ErrorType::PlanRefused(_, source) => Some(source.as_ref()),
            ErrorType::Simulation(source) => Some(source.as_ref()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Error, unsupported_data};
    use crate::{DataProblem, DataProblemCode};

    #[test]
    fn only_a_reason_in_the_extra_days_needs_another_read() {
        let again = |codes: &[DataProblemCode]| {
            let problems = codes.iter().map(|code| DataProblem {
                code: *code,
                count: 1,
                message: String::new(),
            });
            unsupported_data(problems.collect()).can_need_a_shorter_range()
        };
        // A work center can belong only to a source that starts in the extra days.
        assert!(again(&[DataProblemCode::ClosedWorkCenters]));
        assert!(!again(&[DataProblemCode::Cost]));
        assert!(!again(&[
            DataProblemCode::ClosedWorkCenters,
            DataProblemCode::Cost
        ]));
        let database = || sqlx::Error::RowNotFound;
        let errors: [Error; 3] = [
            database().into(),
            wamn_mrp::Error::from(database()).into(),
            wamn_sched::Error::from(database()).into(),
        ];
        assert!(errors.iter().all(|error| !error.can_need_a_shorter_range()));
    }
}
