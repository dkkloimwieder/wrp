//! Snapshot extraction and run records for WAMN production scheduling.
//!
//! PostgreSQL resolves local times. The scheduling engine receives whole
//! seconds from the snapshot origin and needs no database connection.

mod apply;
mod assign;
mod control;
mod convert;
mod error;
pub mod extract;
pub mod persist;
mod run;

pub use apply::{ApplySummary, SkipReason, SkippedOrder, apply_schedule};
pub use assign::{AssignScope, AssignSummary, assign_schedule};
pub use control::{RunOptions, RunType};
pub use error::Error;
pub use extract::{
    EjectedOperation, EjectedOrder, ExtractOptions, Extracted, InvalidDataMessage, WorkOrderInput,
    extract,
};
pub use persist::PersistSummary;
pub use run::{RunOutcome, RunStatus, run};

/// Individual run stages for integration tests.
#[cfg(feature = "test-util")]
pub mod test_util {
    pub use crate::control::{RunHandle, admit, fail};
    pub use crate::run::complete;
}
