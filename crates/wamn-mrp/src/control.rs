//! Admission and lifecycle of planning runs (MRP sections 3.2, 3.3 and 4.5).
//!
//! A session lock spans the authoritative run. The shorter admission transaction
//! locks the control row first, leaving firming free to proceed during planning.

use sqlx::{Connection, PgConnection, PgPool};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::extract::{CombineDays, UsedSettings};
use crate::{Error, ExtractOptions, Extracted, error};

// Database-wide, single-bigint advisory lock key, ASCII "WAMN-MRP".
const AUTHORITATIVE_LOCK: i64 = i64::from_be_bytes(*b"WAMN-MRP");

/// Whether the run competes for publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunType {
    /// A consolidated run eligible for publication.
    Authoritative,
    /// An independent run, optionally scoped to a subsidiary.
    Simulation,
}

/// Publication decision made under the planning control lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    /// The run is now the authoritative plan.
    Published,
    /// A newer publication or a different firming counter prevented publication.
    Stale,
}

/// Caller-supplied inputs for one planning run.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Snapshot parameters, including the planning instant.
    pub extract: ExtractOptions,
    /// Admission and publication policy.
    pub run_type: RunType,
    /// Destination for the retained snapshot document, if requested.
    pub snapshot_uri: Option<String>,
}

/// An admitted run and, for an authoritative run, its dedicated lock session.
///
/// Keep the handle alive through completion. Dropping it closes the session.
/// The next authoritative admission or timezone change recovers an abandoned running row.
#[derive(Debug)]
#[must_use = "keep the run handle alive until the run finishes"]
pub struct RunHandle {
    run_id: Uuid,
    admission_seq: i64,
    options: RunOptions,
    // Preserve the effective settings even when extraction fails before recording metadata.
    pub(crate) used: Option<UsedSettings>,
    pub(crate) stage: Mutex<RunStage>,
    session: Option<PgConnection>,
}

// Lock after the database row and hold through COMMIT. Another caller can
// acquire the row lock before the committing task receives the acknowledgement.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RunStage {
    Admitted,
    SnapshotCommitPending,
    SnapshotRecorded {
        today: chrono::NaiveDate,
        routes: std::collections::BTreeMap<mrp_core::ExtKey, Vec<crate::persist::RunOperation>>,
        components: std::collections::BTreeMap<mrp_core::ExtKey, crate::persist::RunComponent>,
        stock_rates: std::collections::BTreeMap<mrp_core::ExtKey, rust_decimal::Decimal>,
        capacity: Option<Box<mrp_core::CapacityInput>>,
    },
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

/// Serializes timezone changes with conversions until the transaction ends.
pub(crate) async fn lock_planning_control(db: &mut PgConnection) -> Result<(), Error> {
    sqlx::query("SELECT singleton_key FROM mrp_planning_control WHERE singleton_key FOR UPDATE")
        .fetch_one(db)
        .await?;
    Ok(())
}

/// Counts a change of firm orders, so that a run with an older snapshot ends as stale.
///
/// The transaction must hold the lock of [lock_planning_control].
pub(crate) async fn advance_firming_seq(db: &mut PgConnection) -> Result<(), Error> {
    sqlx::query(
        "UPDATE mrp_planning_control SET last_firming_seq = last_firming_seq + 1
         WHERE singleton_key RETURNING last_firming_seq",
    )
    .fetch_one(db)
    .await?;
    Ok(())
}

/// Sets the shared timezone for MRP and scheduling.
///
/// Like authoritative admission, a successful change marks abandoned runs failed.
///
/// # Errors
///
/// Returns a [run in progress error](Error::is_run_in_progress) while an authoritative run holds the lock.
/// Returns [an invalid timezone error](Error::is_invalid_timezone) for names
/// absent from PostgreSQL's timezone catalog. Database failures propagate.
pub async fn set_planning_timezone(pool: &PgPool, name: &str) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    // Exclude authoritative runs through commit. Concurrent setters serialize on the control row.
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared($1)")
        .bind(AUTHORITATIVE_LOCK)
        .fetch_one(&mut *tx)
        .await?;
    if !acquired {
        return Err(error::run_in_progress());
    }
    lock_planning_control(&mut tx).await?;
    let updated = sqlx::query(
        "UPDATE system_setting SET timezone = $1
         WHERE singleton_key AND EXISTS (SELECT FROM pg_catalog.pg_timezone_names WHERE name = $1)",
    )
    .bind(name)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(error::timezone(name));
    }
    fail_abandoned_runs(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

/// Inserts a running ledger entry with provisional snapshot metadata.
///
/// # Errors
///
/// Rejects scoped authoritative runs, invalid horizons or timezones, and database failures.
/// Authoritative admission also fails while another run or timezone change holds the lock.
pub async fn admit(pool: &PgPool, options: &RunOptions) -> Result<RunHandle, Error> {
    let simulation = options.run_type == RunType::Simulation;
    let extract = &options.extract;
    if !simulation && extract.scope_subsidiary_id.is_some() {
        return Err(error::invalid_run_scope());
    }
    let days = i32::try_from(extract.display_horizon_days)
        .ok()
        .filter(|days| *days > 0)
        .ok_or_else(error::horizon)?;
    // The ledger stores a 32-bit integer.
    if let Some(CombineDays::Days(days)) = extract.combine_days
        && i32::try_from(days).is_err()
    {
        return Err(error::horizon());
    }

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
    let (admission_seq, base_firming_seq, timezone, sales_date) = if simulation {
        sqlx::query_as(
            "SELECT 0::bigint, last_firming_seq, timezone, sales_date
             FROM mrp_planning_control JOIN system_setting USING (singleton_key)
             WHERE singleton_key",
        )
        .fetch_one(&mut *tx)
        .await?
    } else {
        admit_authoritative(&mut tx).await?
    };

    let run_id = Uuid::now_v7();
    sqlx::query(concat!(
        "INSERT INTO mrp_run
            (id, subsidiary_id, admission_seq, base_firming_seq, status, engine_version,
             snapshot_at, display_horizon_days, calc_horizon_date, forecast_scenario, simulation, sales_date)
         VALUES ($1, $2, $3, $4, 'running', $5, $6, $7,
                 ",
        crate::planning_date_sql!("$6", "$8::text"),
        " + $7, $9, $10, $11)"
    ))
    .bind(run_id)
    .bind(extract.scope_subsidiary_id)
    .bind(admission_seq)
    .bind(base_firming_seq)
    .bind(env!("CARGO_PKG_VERSION"))
    .bind(extract.snapshot_at)
    .bind(days)
    .bind(&timezone)
    .bind(&extract.forecast_scenario)
    .bind(simulation)
    .bind(sales_date)
    .execute(&mut *tx)
    .await
    .map_err(
        |e| match e.as_database_error().and_then(|db| db.code()).as_deref() {
            Some("22023") => error::timezone(&timezone),
            Some("22008") => error::horizon(),
            _ => Error::from(e),
        },
    )?;
    tx.commit().await?;

    Ok(RunHandle {
        run_id,
        admission_seq,
        options: options.clone(),
        used: None,
        stage: Mutex::new(RunStage::Admitted),
        // Allow even a single-connection pool to service subsequent stages.
        session: (!simulation).then(|| conn.detach()),
    })
}

async fn admit_authoritative(db: &mut PgConnection) -> Result<(i64, i64, String, String), Error> {
    let admission = sqlx::query_as(
        "UPDATE mrp_planning_control c SET next_admission_seq = next_admission_seq + 1
         FROM system_setting s WHERE c.singleton_key AND s.singleton_key
         RETURNING next_admission_seq, last_firming_seq, s.timezone, s.sales_date",
    )
    .fetch_one(&mut *db)
    .await?;

    fail_abandoned_runs(db).await?;
    Ok(admission)
}

// With admission excluded and the control row locked, a remaining candidate
// lost its session. Prevent its handle from publishing after the change.
async fn fail_abandoned_runs(db: &mut PgConnection) -> Result<(), Error> {
    sqlx::query(
        "UPDATE mrp_run SET status = 'failed', completed_at = now(),
                error_message = 'Authoritative run lost its database session'
         WHERE NOT simulation AND status = 'running'",
    )
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct LockedRun {
    status: String,
    simulation: bool,
    admission_seq: i64,
    base_firming_seq: i64,
}

pub(crate) async fn lock_running(db: &mut PgConnection, id: Uuid) -> Result<LockedRun, Error> {
    let row: LockedRun = sqlx::query_as(
        "SELECT status, simulation, admission_seq, base_firming_seq
         FROM mrp_run WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| error::unknown_run(id))?;
    if row.status != "running" {
        return Err(error::wrong_run_status(id, row.status));
    }
    Ok(row)
}

/// Records the snapshot transaction's counter, calculation horizon and retained URI.
///
/// If a destination was supplied, write the snapshot before calling this function.
/// [crate::test_util::extract_for_run] handles this for local files.
///
/// # Errors
///
/// Rejects a second update with [Error::is_snapshot_already_recorded].
/// Also returns an error for a missing or finished run or a database failure.
#[cfg(feature = "test-util")]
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
        "UPDATE mrp_run SET base_firming_seq = $2, calc_horizon_date = $3, snapshot_uri = $4,
             plan_capacity = $5, combine_days = $6, open_order_tolerance_days=$7, capacity_period_days=$8, combine_start=$9, sales_date=coalesce($10,sales_date)
         WHERE id = $1",
    )
    .bind(run.run_id)
    .bind(extracted.base_firming_seq)
    .bind(extracted.snapshot.calc_horizon_date)
    .bind(&run.options.snapshot_uri)
    .bind(extracted.snapshot.capacity.is_some())
    .bind(extracted.combine_days.map(i64::from))
    .bind(run.used.and_then(|s| s.tolerance))
    .bind(run.used.map(|s| s.period))
    .bind(run.used.map(|s| s.start))
    .bind(run.used.map(|s| s.sales_date))
    .execute(&mut *tx)
    .await?;
    // An uncertain commit must allow neither a different snapshot nor persistence.
    *stage = RunStage::SnapshotCommitPending;
    tx.commit().await?;
    use crate::persist::{RunComponent, RunOperation, uuid};
    let mut routes = std::collections::BTreeMap::new();
    let mut components = std::collections::BTreeMap::new();
    let sources: std::collections::BTreeMap<_, _> = extracted
        .snapshot
        .sources
        .iter()
        .filter_map(|s| Some((s.bom_revision_id.as_ref()?, s)))
        .collect();
    let stock_rates = extracted
        .snapshot
        .sources
        .iter()
        .filter_map(|s| Some((s.item_id.clone(), s.parent_stock_rate?)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let save = crate::extract::component_settings(&extracted.snapshot);
    for bom in &extracted.snapshot.boms {
        let Some(source) = sources.get(&bom.id) else {
            continue;
        };
        let loss = !source.operation_yields.is_empty();
        let revision = uuid(&bom.id)?;
        if loss {
            let mut rows = Vec::new();
            for (index, (id, pct)) in source
                .operation_ids
                .iter()
                .zip(&source.operation_yields)
                .enumerate()
            {
                rows.push(RunOperation {
                    bom_revision_id: revision,
                    bom_operation_id: uuid(id)?,
                    position: i32::try_from(index + 1)
                        .map_err(|_| error::invalid_result("operation position"))?,
                    operation_yield_pct: *pct,
                    input_pct: source.input_pct(index),
                });
            }
            routes.insert(bom.id.clone(), rows);
        }
        for line in &bom.components {
            if loss || save(bom, line) {
                let operation = source
                    .operation_ids
                    .get(line.operation_index)
                    .ok_or_else(|| error::invalid_result("missing component operation"))?;
                components.insert(
                    line.bom_operation_line_id.clone(),
                    RunComponent {
                        bom_revision_id: revision,
                        bom_operation_line_id: uuid(&line.bom_operation_line_id)?,
                        consuming_operation_id: uuid(operation)?,
                        quantity_per_unit: line.quantity_per_unit,
                        conversion_rate: line.comp_rate,
                        component_stock_rate: stock_rates.get(&line.component_item_id).copied(),
                        component_yield_pct: line.component_yield_pct,
                        variable_consumption: line.variable_consumption,
                    },
                );
            }
        }
    }
    *stage = RunStage::SnapshotRecorded {
        routes,
        components,
        stock_rates,
        today: extracted.snapshot.snapshot_date,
        // Validate against the original calendars and routes even after catalog edits.
        capacity: extracted
            .snapshot
            .capacity
            .as_ref()
            .map(|input| mrp_core::CapacityInput {
                work_centers: input.work_centers.clone(),
                routes: input.routes.clone(),
                ..Default::default()
            })
            .map(Box::new),
    };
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
        "UPDATE mrp_run SET status = 'failed', error_message = $2, completed_at = now(),
             plan_capacity = coalesce($3, plan_capacity),
             combine_days = coalesce($4, combine_days),open_order_tolerance_days=$5, capacity_period_days=$6, combine_start=$7, sales_date=coalesce($8,sales_date)
         WHERE id = $1",
    )
    .bind(run.run_id)
    .bind(message.replace('\0', "\u{fffd}"))
    .bind(run.used.map(|used| used.plan_capacity))
    .bind(run.used.and_then(|used| used.combine_days).map(i64::from))
    .bind(run.used.and_then(|s| s.tolerance))
    .bind(run.used.map(|s| s.period))
    .bind(run.used.map(|s| s.start))
    .bind(run.used.map(|s| s.sales_date))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    release_lock(run).await;
    Ok(())
}

async fn release_lock(run: &mut RunHandle) {
    if let Some(mut session) = run.session.take() {
        // The terminal state is committed. A lost session cannot undo it.
        // Dropping this detached connection also closes it on unlock failure.
        let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(AUTHORITATIVE_LOCK)
            .execute(&mut session)
            .await;
    }
}

async fn lock_for_completion(
    db: &mut PgConnection,
    run: &mut RunHandle,
) -> Result<LockedRun, Error> {
    let row = lock_running(db, run.run_id).await?;
    if row.simulation != (run.options.run_type == RunType::Simulation) {
        return Err(error::wrong_run_type(run.run_id, run.options.run_type));
    }
    // Persisted includes a committed metadata update, even for an empty plan.
    if *run.stage.get_mut() != RunStage::Persisted {
        return Err(error::run_not_persisted(run.run_id));
    }
    Ok(row)
}

async fn finish(db: &mut PgConnection, id: Uuid, status: &str) -> Result<(), Error> {
    sqlx::query("UPDATE mrp_run SET status = $2, completed_at = now() WHERE id = $1 RETURNING id")
        .bind(id)
        .bind(status)
        .fetch_one(db)
        .await?;
    Ok(())
}

/// Publishes a persisted authoritative run or marks it stale under section 4.5.
///
/// Locks the control row before any run row. Both outcomes release the
/// authoritative session lock after commit.
///
/// # Errors
///
/// Rejects simulations, missing or finished runs, incomplete runs and database failures.
pub async fn publish(pool: &PgPool, run: &mut RunHandle) -> Result<PublishOutcome, Error> {
    if run.options.run_type != RunType::Authoritative {
        return Err(error::wrong_run_type(run.run_id, RunType::Authoritative));
    }
    let mut tx = pool.begin().await?;
    let (prior, published, last_firming_seq): (Option<Uuid>, i64, i64) = sqlx::query_as(
        "SELECT authoritative_run_id, published_admission_seq, last_firming_seq
         FROM mrp_planning_control WHERE singleton_key FOR UPDATE",
    )
    .fetch_one(&mut *tx)
    .await?;
    let row = lock_for_completion(&mut tx, run).await?;
    let outcome = if row.admission_seq > published && row.base_firming_seq == last_firming_seq {
        sqlx::query(
            "UPDATE mrp_planning_control SET authoritative_run_id = $1, published_admission_seq = $2
             WHERE singleton_key RETURNING singleton_key",
        )
        .bind(run.run_id)
        .bind(row.admission_seq)
        .fetch_one(&mut *tx)
        .await?;
        finish(&mut tx, run.run_id, "published").await?;
        if let Some(id) = prior {
            sqlx::query(
                "UPDATE mrp_run SET status = 'superseded'
                 WHERE id = $1 AND status = 'published' RETURNING id",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        }
        PublishOutcome::Published
    } else {
        finish(&mut tx, run.run_id, "stale").await?;
        PublishOutcome::Stale
    };
    tx.commit().await?;
    release_lock(run).await;
    Ok(outcome)
}

/// Finishes a persisted simulation without locking or changing planning control.
///
/// # Errors
///
/// Rejects authoritative runs, missing or finished runs, incomplete runs and database failures.
pub async fn complete_simulation(pool: &PgPool, run: &mut RunHandle) -> Result<(), Error> {
    if run.options.run_type != RunType::Simulation {
        return Err(error::wrong_run_type(run.run_id, RunType::Simulation));
    }
    let mut tx = pool.begin().await?;
    lock_for_completion(&mut tx, run).await?;
    finish(&mut tx, run.run_id, "completed").await?;
    tx.commit().await?;
    Ok(())
}
