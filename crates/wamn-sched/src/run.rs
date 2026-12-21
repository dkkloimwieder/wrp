//! End-to-end scheduling and verification.

use sched_core::{schedule, verify_schedule};
use sqlx::PgPool;
use uuid::Uuid;

use crate::control::{self, RunHandle};
use crate::{Error, PersistSummary, RunOptions, extract};

/// Status of a successful run at completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    /// Published as the authoritative schedule.
    Published,
    /// Simulation finished successfully.
    Completed,
}

/// Committed outcome of a scheduling run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    /// Ledger entry for the run.
    pub run_id: Uuid,
    /// Status at completion of the run.
    pub status: RunStatus,
    /// Authoritative admission number, or zero for a simulation.
    pub admission_seq: i64,
    /// Recoverable discrepancies reported during extraction.
    pub warnings: Vec<String>,
    /// Rows written to each output table.
    pub counts: PersistSummary,
}

/// Admits, extracts, schedules, verifies and commits one run.
///
/// # Errors
///
/// Returns the original error and tries to record it on the admitted run.
pub async fn run(pool: &PgPool, options: &RunOptions) -> Result<RunOutcome, Error> {
    let mut handle = control::admit(pool, options).await?;
    let outcome = async {
        let options = handle.options();
        let extracted = extract::extract_for_run(pool, &options.extract, options.run_type).await?;
        let result = schedule(&extracted.snapshot)?;
        verify_schedule(&extracted.snapshot, &result)?;
        control::finish(pool, &mut handle, &extracted, &result).await
    }
    .await;
    record_failure(pool, &mut handle, outcome).await
}

async fn record_failure(
    pool: &PgPool,
    handle: &mut RunHandle,
    outcome: Result<RunOutcome, Error>,
) -> Result<RunOutcome, Error> {
    if let Err(error) = &outcome {
        // A database failure may also prevent recording the original error.
        let _ = control::fail(pool, handle, &error.to_string()).await;
    }
    outcome
}

/// Commits caller-supplied rows for tests of persistence and rollback.
///
/// # Errors
///
/// Returns the original completion error after trying to record it on the run.
#[cfg(feature = "test-util")]
pub async fn complete(
    pool: &PgPool,
    handle: &mut RunHandle,
    extracted: &crate::Extracted,
    result: &sched_core::SchedulingResult,
) -> Result<RunOutcome, Error> {
    let outcome = control::finish(pool, handle, extracted, result).await;
    record_failure(pool, handle, outcome).await
}
