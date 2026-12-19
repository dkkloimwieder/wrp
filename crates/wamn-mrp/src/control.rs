//! Admission and lifecycle of planning runs (MRP sections 3.2, 3.3 and 4.5).
//!
//! A session lock spans the authoritative run. The shorter admission transaction
//! locks the control row first, leaving acceptance free to proceed during planning.

use sqlx::{Connection, PgConnection, PgPool};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{Error, ExtractOptions, Extracted, error};

// Database-wide, single-bigint advisory lock key, ASCII "WAMN-MRP".
const AUTHORITATIVE_LOCK: i64 = i64::from_be_bytes(*b"WAMN-MRP");

/// Whether the run competes for publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKind {
    /// A consolidated run eligible for publication.
    Authoritative,
    /// An independent run, optionally scoped to a subsidiary.
    Simulation,
}

/// Caller-supplied inputs for one planning run.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Snapshot parameters, including the planning instant.
    pub extract: ExtractOptions,
    /// Admission and publication policy.
    pub kind: RunKind,
    /// Destination for the retained snapshot document, if requested.
    pub snapshot_uri: Option<String>,
}

/// An admitted run and, for an authoritative run, its dedicated lock session.
///
/// Keep the handle alive through completion. Dropping it closes the session.
/// The next authoritative admission recovers an abandoned running row.
#[derive(Debug)]
#[must_use = "keep the run handle alive until the run finishes"]
pub struct RunHandle {
    run_id: Uuid,
    admission_seq: i64,
    options: RunOptions,
    pub(crate) stage: Mutex<RunStage>,
    session: Option<PgConnection>,
}

// Lock after the database row and hold through COMMIT. Another caller can
// acquire the row lock before the committing task receives the acknowledgement.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RunStage {
    Admitted,
    SnapshotCommitPending,
    SnapshotRecorded,
    Persisted,
}

impl RunHandle {
    /// Returns the primary key of the run ledger entry.
    pub fn run_id(&self) -> Uuid {
        self.run_id
    }

    /// Returns the admission number, or zero for a simulation.
    pub fn admission_seq(&self) -> i64 {
        self.admission_seq
    }

    /// Returns the options used at admission.
    pub fn options(&self) -> &RunOptions {
        &self.options
    }
}

/// Inserts a running ledger entry with provisional snapshot metadata.
///
/// # Errors
///
/// Rejects scoped authoritative runs, concurrent authoritative admissions,
/// invalid horizons or timezones, and database failures.
pub async fn admit(pool: &PgPool, options: &RunOptions) -> Result<RunHandle, Error> {
    let simulation = options.kind == RunKind::Simulation;
    let extract = &options.extract;
    if !simulation && extract.scope_subsidiary_id.is_some() {
        return Err(error::invalid_run_scope());
    }
    let days = i32::try_from(extract.display_horizon_days)
        .ok()
        .filter(|days| *days > 0)
        .ok_or_else(error::horizon)?;

    let mut conn = pool.acquire().await?;
    if !simulation {
        // Even cancellation during pg_try_advisory_lock must never return a
        // possibly locked session to the pool. Session locks are reentrant.
        conn.close_on_drop();
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(AUTHORITATIVE_LOCK)
            .fetch_one(&mut *conn)
            .await?;
        if !acquired {
            return Err(error::run_in_progress());
        }
    }

    let mut tx = conn.begin().await?;
    let (admission_seq, base_acceptance_seq) = if simulation {
        let base: i64 = sqlx::query_scalar(
            "SELECT last_acceptance_seq FROM mrp_planning_control WHERE singleton_key",
        )
        .fetch_one(&mut *tx)
        .await?;
        (0, base)
    } else {
        admit_authoritative(&mut tx).await?
    };

    let run_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO mrp_run
            (id, subsidiary_id, admission_seq, base_acceptance_seq, status, engine_version,
             snapshot_at, display_horizon_days, calc_horizon_date, forecast_scenario, simulation)
         VALUES ($1, $2, $3, $4, 'running', $5, $6, $7,
                 ($6::timestamptz AT TIME ZONE $8::text)::date + $7, $9, $10)",
    )
    .bind(run_id)
    .bind(extract.scope_subsidiary_id)
    .bind(admission_seq)
    .bind(base_acceptance_seq)
    .bind(env!("CARGO_PKG_VERSION"))
    .bind(extract.snapshot_at)
    .bind(days)
    .bind(&extract.timezone)
    .bind(&extract.forecast_scenario)
    .bind(simulation)
    .execute(&mut *tx)
    .await
    .map_err(
        |e| match e.as_database_error().and_then(|db| db.code()).as_deref() {
            Some("22023") => error::timezone(&extract.timezone),
            Some("22008") => error::horizon(),
            _ => Error::from(e),
        },
    )?;
    tx.commit().await?;

    Ok(RunHandle {
        run_id,
        admission_seq,
        options: options.clone(),
        stage: Mutex::new(RunStage::Admitted),
        // Allow even a single-connection pool to service subsequent stages.
        session: (!simulation).then(|| conn.detach()),
    })
}

async fn admit_authoritative(db: &mut PgConnection) -> Result<(i64, i64), Error> {
    let base = sqlx::query_scalar(
        "SELECT last_acceptance_seq FROM mrp_planning_control WHERE singleton_key FOR UPDATE",
    )
    .fetch_one(&mut *db)
    .await?;

    // Owning the session lock proves no prior authoritative run is alive.
    sqlx::query(
        "UPDATE mrp_run SET status = 'failed', completed_at = now(),
                error_message = 'Authoritative run lost its database session'
         WHERE NOT simulation AND status = 'running'",
    )
    .execute(&mut *db)
    .await?;
    let seq = sqlx::query_scalar(
        "UPDATE mrp_planning_control SET next_admission_seq = next_admission_seq + 1
         WHERE singleton_key RETURNING next_admission_seq",
    )
    .fetch_one(db)
    .await?;
    Ok((seq, base))
}

pub(crate) async fn lock_running(db: &mut PgConnection, id: Uuid) -> Result<(), Error> {
    let status: String = sqlx::query_scalar("SELECT status FROM mrp_run WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| error::unknown_run(id))?;
    if status != "running" {
        return Err(error::wrong_run_status(id, status));
    }
    Ok(())
}

/// Records the snapshot transaction's counter, calculation horizon and retained URI.
///
/// If a destination was supplied, write the snapshot before calling this function.
/// [crate::run::extract_for_run] handles this for local files.
///
/// # Errors
///
/// Rejects a second update with [Error::is_snapshot_already_recorded].
/// Also returns an error for a missing or finished run or a database failure.
pub async fn update_after_extract(
    pool: &PgPool,
    run: &RunHandle,
    extracted: &Extracted,
) -> Result<(), Error> {
    record_snapshot(pool, run, extracted, || Ok(())).await
}

pub(crate) async fn record_snapshot(
    pool: &PgPool,
    run: &RunHandle,
    extracted: &Extracted,
    write: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    lock_running(&mut tx, run.run_id).await?;
    // The run has one handle. Its provisional values can equal the final ones,
    // so checking the columns cannot distinguish the first update from a retry.
    let mut stage = run.stage.lock().await;
    if *stage != RunStage::Admitted {
        return Err(error::snapshot_already_recorded(run.run_id));
    }
    write()?;
    sqlx::query(
        "UPDATE mrp_run SET base_acceptance_seq = $2, calc_horizon_date = $3, snapshot_uri = $4
         WHERE id = $1",
    )
    .bind(run.run_id)
    .bind(extracted.base_acceptance_seq)
    .bind(extracted.snapshot.calc_horizon_date)
    .bind(&run.options.snapshot_uri)
    .execute(&mut *tx)
    .await?;
    // An uncertain commit must allow neither a different snapshot nor persistence.
    *stage = RunStage::SnapshotCommitPending;
    tx.commit().await?;
    *stage = RunStage::SnapshotRecorded;
    Ok(())
}

/// Marks a running entry failed and releases its authoritative session lock.
///
/// # Errors
///
/// Returns an error for a missing or finished run or a database failure.
pub async fn fail(pool: &PgPool, run: &mut RunHandle, message: &str) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    lock_running(&mut tx, run.run_id).await?;
    sqlx::query(
        "UPDATE mrp_run SET status = 'failed', error_message = $2, completed_at = now()
         WHERE id = $1",
    )
    .bind(run.run_id)
    .bind(message.replace('\0', "\u{fffd}"))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    if let Some(mut session) = run.session.take() {
        // The failure is committed. Even if the backend disappeared, cleanup
        // cannot undo that transition. Dropping this detached session closes it.
        let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(AUTHORITATIVE_LOCK)
            .execute(&mut session)
            .await;
    }
    Ok(())
}
