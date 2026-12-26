//! Failures of an import that are no fault of its document.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

/// A failure with a backtrace.
#[derive(Debug)]
pub struct Error {
    error_type: ErrorType,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum ErrorType {
    #[error("database operation failed: {0}")]
    Database(sqlx::Error),
    #[error("the check of whole units failed: {0}")]
    WholeUnits(wamn_mrp::Error),
    #[error("the tables of the import have a reference cycle")]
    ReferenceCycle,
}

impl Error {
    /// Returns whether PostgreSQL or the connection failed.
    #[must_use]
    pub fn is_database(&self) -> bool {
        match &self.error_type {
            ErrorType::Database(_) => true,
            ErrorType::WholeUnits(error) => error.is_database(),
            ErrorType::ReferenceCycle => false,
        }
    }
}

fn capture(error_type: ErrorType) -> Error {
    Error {
        error_type,
        backtrace: Backtrace::capture(),
    }
}

pub(crate) fn reference_cycle() -> Error {
    capture(ErrorType::ReferenceCycle)
}

impl From<sqlx::Error> for Error {
    fn from(source: sqlx::Error) -> Self {
        capture(ErrorType::Database(source))
    }
}

impl From<wamn_mrp::Error> for Error {
    fn from(source: wamn_mrp::Error) -> Self {
        capture(ErrorType::WholeUnits(source))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.error_type)?;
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
            ErrorType::WholeUnits(source) => Some(source),
            ErrorType::ReferenceCycle => None,
        }
    }
}
