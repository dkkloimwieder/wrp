//! End-to-end planning and optional snapshot retention.

use std::fs::{self, File};
use std::io::{self, BufWriter};

use mrp_core::{RunStatus, plan_compact};
use sqlx::PgPool;
use uuid::Uuid;

use crate::control::{self, PublishOutcome, RunHandle};
use crate::persist::{Plan, persist};
use crate::{Error, Extracted, PersistSummary, RunOptions, RunType, error, extract, snapshot_file};

/// Committed outcome of a complete planning run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    /// Ledger entry for the run.
    pub run_id: Uuid,
    /// Effective capacity setting in the recorded snapshot.
    pub plan_capacity: bool,
    /// Days of needs combined for made items, or None for the policy of each item.
    pub combine_days: Option<u32>,
    /// System percentage at extraction before work center overrides, absent when disabled.
    pub capacity_limit_pct: Option<String>,
    /// Preferred buffer in site working days at extraction, absent when capacity is disabled.
    pub capacity_buffer_days: Option<u32>,
    /// Status at completion of the run.
    pub status: RunStatus,
    /// Authoritative admission number, or zero for a simulation.
    pub admission_seq: i64,
    /// Warnings from extraction or the final statistics update.
    pub warnings: Vec<String>,
    /// Rows written to each output table.
    pub counts: PersistSummary,
}

/// Admits, extracts, plans, persists and completes one run.
///
/// The library owns every stage of a run. A caller cannot substitute another
/// run's result or remove pegs from the plan before publication.
///
/// ```compile_fail
/// # async fn substitute(pool: &sqlx::PgPool, opts: &wamn_mrp::RunOptions, other: &mrp_core::PlanningResult) -> Result<(), wamn_mrp::Error> {
/// let handle = wamn_mrp::admit(pool, opts).await?;
/// wamn_mrp::run::extract_for_run(pool, &handle).await?;
/// wamn_mrp::persist(pool, &handle, other).await?;
/// # Ok(()) }
/// ```
///
/// ```compile_fail,E0603
/// use wamn_mrp::persist::persist;
/// ```
///
/// The snapshot and its firming counter come from the same extraction.
/// Callers cannot attach a different snapshot or change its counter.
///
/// ```compile_fail
/// # async fn replace(pool: &sqlx::PgPool, opts: &wamn_mrp::RunOptions, other: &wamn_mrp::Extracted) -> Result<(), wamn_mrp::Error> {
/// let handle = wamn_mrp::control::admit(pool, opts).await?;
/// wamn_mrp::control::update_after_extract(pool, &handle, other).await
/// # }
/// ```
///
/// ```compile_fail
/// # async fn stale(pool: &sqlx::PgPool, handle: &mut wamn_mrp::RunHandle, mut old: wamn_mrp::Extracted) -> Result<(), wamn_mrp::Error> {
/// old.base_firming_seq += 1;
/// wamn_mrp::update_after_extract(pool, handle, &old).await?;
/// wamn_mrp::publish(pool, handle).await?;
/// # Ok(()) }
/// ```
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
    let mut outcome = outcome?;
    let analyze = if outcome.plan_capacity {
        "ANALYZE mrp_planned_order, mrp_supply, mrp_requirement, mrp_pegging, mrp_action_message,
                 mrp_planned_order_load, mrp_capacity_load"
    } else {
        "ANALYZE mrp_planned_order, mrp_supply, mrp_requirement, mrp_pegging, mrp_action_message"
    };
    if let Err(error) = sqlx::query(analyze).execute(pool).await {
        let reason = match error {
            sqlx::Error::Database(db) => db.message().to_owned(),
            other => other.to_string(),
        };
        outcome.warnings.push(format!("ANALYZE failed ({reason})."));
    }
    Ok(outcome)
}

async fn run_admitted(pool: &PgPool, handle: &mut RunHandle) -> Result<RunOutcome, Error> {
    let mut used = None;
    let snapshot = extract::extract_snapshot(pool, &handle.options().extract, &mut used).await;
    handle.used = used;
    let (snapshot, capacity_limit_pct) = snapshot?;
    let extracted = record_snapshot(pool, handle, snapshot).await?;
    let capacity_buffer_days = extracted
        .snapshot
        .capacity
        .as_ref()
        .map(|c| c.capacity_buffer_days);
    let result = plan_compact(&extracted.snapshot)?;
    let plan_capacity = extracted.snapshot.capacity.is_some();
    let counts = persist(pool, handle, Plan::Compact(result.into())).await?;
    drop(extracted.snapshot);
    let status = match handle.options().run_type {
        RunType::Authoritative => match control::publish(pool, handle).await? {
            PublishOutcome::Published => RunStatus::Published,
            PublishOutcome::Stale => RunStatus::Stale,
        },
        RunType::Simulation => {
            control::complete_simulation(pool, handle).await?;
            RunStatus::Completed
        }
    };
    Ok(RunOutcome {
        run_id: handle.run_id(),
        plan_capacity,
        combine_days: extracted.combine_days,
        capacity_buffer_days,
        capacity_limit_pct,
        status,
        admission_seq: handle.admission_seq(),
        warnings: extracted.warnings,
        counts,
    })
}

/// Extracts inputs, optionally writes a local snapshot, and records its metadata.
///
/// Accepts a local path or a literal absolute `file:///` URI.
///
/// # Errors
///
/// Propagates extraction and ledger errors. Returns a snapshot I/O error for
/// unsupported destinations, existing files or failed writes.
#[cfg(feature = "test-util")]
pub async fn extract_for_run(pool: &PgPool, run: &RunHandle) -> Result<Extracted, Error> {
    let extracted = extract(pool, &run.options().extract).await?;
    record_snapshot(pool, run, extracted).await
}

async fn record_snapshot(
    pool: &PgPool,
    run: &RunHandle,
    extracted: Extracted,
) -> Result<Extracted, Error> {
    let options = run.options();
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
    // Once COMMIT starts, the ledger can reference the file even if the
    // connection fails before PostgreSQL confirms the commit.
    if result.is_err()
        && let Some(path) = created
        && *run.stage.lock().await == control::RunStage::Admitted
    {
        fs::remove_file(path).map_err(error::snapshot_io)?;
    }
    result?;
    Ok(extracted)
}
