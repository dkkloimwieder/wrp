//! End-to-end planning and optional snapshot retention.

use std::fs::{self, File};
use std::io::{self, BufWriter};

use mrp_core::{RunStatus, plan};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    Error, Extracted, PersistSummary, PublishOutcome, RunHandle, RunKind, RunOptions, control,
    error, extract, persist, snapshot_file,
};

/// Committed outcome of a complete planning run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    /// Ledger entry for the run.
    pub run_id: Uuid,
    /// Status at completion, including stale for a finished simulation.
    pub status: RunStatus,
    /// Authoritative admission number, or zero for a simulation.
    pub admission_seq: i64,
    /// Recoverable discrepancies reported during extraction.
    pub warnings: Vec<String>,
    /// Rows written to each output table.
    pub counts: PersistSummary,
}

/// Admits, extracts, plans, persists and completes one run.
///
/// # Errors
///
/// Returns the original stage error. After admission, attempts to record the
/// failure on the run even if the database connection was lost.
pub async fn run(pool: &PgPool, options: &RunOptions) -> Result<RunOutcome, Error> {
    let mut handle = control::admit(pool, options).await?;
    let outcome = run_admitted(pool, &mut handle).await;
    if let Err(error) = &outcome {
        // A database failure may also prevent recording the original error.
        let _ = control::fail(pool, &mut handle, &error.to_string()).await;
    }
    outcome
}

async fn run_admitted(pool: &PgPool, handle: &mut RunHandle) -> Result<RunOutcome, Error> {
    let extracted = extract_for_run(pool, handle).await?;
    let result = plan(&extracted.snapshot)?;
    let counts = persist(pool, handle, &result).await?;
    let status = match handle.options().kind {
        RunKind::Authoritative => match control::publish(pool, handle).await? {
            PublishOutcome::Published => RunStatus::Published,
            PublishOutcome::Stale => RunStatus::Stale,
        },
        RunKind::Simulation => {
            control::complete_simulation(pool, handle).await?;
            RunStatus::Stale
        }
    };
    Ok(RunOutcome {
        run_id: handle.run_id(),
        status,
        admission_seq: handle.admission_seq(),
        warnings: extracted.warnings,
        counts,
    })
}

/// Extracts inputs, optionally writes a local snapshot, and records its metadata.
///
/// Accepts a local path or a literal absolute `file:///` URI. For other storage,
/// the caller can use [extract()], [snapshot_file::write] and [crate::update_after_extract].
///
/// # Errors
///
/// Propagates extraction and ledger errors. Returns a snapshot I/O error for
/// unsupported destinations, existing files or failed writes. The caller
/// should finish the run with [crate::fail] on error.
pub async fn extract_for_run(pool: &PgPool, run: &RunHandle) -> Result<Extracted, Error> {
    let options = run.options();
    let extracted = extract(pool, &options.extract).await?;
    let mut created = None;
    let result = control::record_snapshot(pool, run, &extracted, || {
        let Some(uri) = &options.snapshot_uri else {
            return Ok(());
        };
        let path = match uri.strip_prefix("file://") {
            Some(path) if path.starts_with('/') => path,
            None if !uri.contains("://") => uri,
            _ => {
                return Err(error::snapshot_io(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "snapshot destination must be a local path or absolute file URI",
                )));
            }
        };
        let file = File::create_new(path).map_err(error::snapshot_io)?;
        created = Some(path);
        snapshot_file::write(BufWriter::new(file), &extracted)
    })
    .await;
    if result.is_err()
        && let Some(path) = created
    {
        fs::remove_file(path).map_err(error::snapshot_io)?;
    }
    result?;
    Ok(extracted)
}
