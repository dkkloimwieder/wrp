//! Snapshot extraction and run records for WAMN production scheduling.
//!
//! PostgreSQL resolves local times. The scheduling engine receives whole
//! seconds from the snapshot origin and needs no database connection.

mod control;
mod convert;
mod error;
pub mod extract;
pub mod persist;
mod run;

pub use control::{RunOptions, RunType};
pub use error::Error;
pub use extract::{
    EjectedOperation, EjectedOrder, EjectedTransfer, ExtractOptions, Extracted, MaterialScope,
    extract, static_on, stored_shifts,
};
pub use persist::PersistSummary;
pub use run::{RunOutcome, RunStatus, run};

/// Individual run stages for integration tests.
#[cfg(feature = "test-util")]
pub mod test_util {
    pub use crate::control::{RunHandle, admit, fail};
    pub use crate::run::{complete, run_with_limits};
}
