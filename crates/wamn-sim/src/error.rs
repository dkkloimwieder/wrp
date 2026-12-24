//! Failures of the storage and the run of a simulation.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

use serde::Serialize;
use sim_core::result::ResultError;
use sqlx::postgres::{PgDatabaseError, PgSeverity};
use uuid::Uuid;

/// One fault in the settings of a new run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldError {
    /// The path of the value, for example `policies[1].capacity_limit_pct`.
    pub field: String,
    /// What is wrong with the value.
    pub message: String,
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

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
    InvalidSettings(Vec<FieldError>),
    #[error("unknown simulation run {0}")]
    UnknownRun(Uuid),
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
pub(crate) fn invalid_settings(faults: Vec<FieldError>) -> Error {
    capture(ErrorType::InvalidSettings(faults))
}

pub(crate) fn unknown_run(id: Uuid) -> Error {
    capture(ErrorType::UnknownRun(id))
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

impl Error {
    /// Returns whether the database driver reported a failure that is not a lost run.
    ///
    /// A connection that fails during the commit of a run is such a failure,
    /// because the end of the run can already be stored. Read the run to know.
    pub fn is_database(&self) -> bool {
        matches!(self.error_type, ErrorType::Database(_))
    }

    /// Returns whether another simulation holds the lock of this database.
    pub fn is_run_in_progress(&self) -> bool {
        matches!(self.error_type, ErrorType::RunInProgress(_))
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
    pub fn setting_faults(&self) -> &[FieldError] {
        match &self.error_type {
            ErrorType::InvalidSettings(faults) => faults,
            _ => &[],
        }
    }

    /// Returns whether the run does not exist.
    pub fn is_unknown_run(&self) -> bool {
        matches!(self.error_type, ErrorType::UnknownRun(_))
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
            _ => None,
        }
    }
}
