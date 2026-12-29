//! Admission and completion of scheduling runs.

use sched_core::explain::Explanation;
use sched_core::{CapacityMode, PriorityPolicy, SchedTime, SchedulingResult};
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

use crate::convert::{Clock, Code};
use crate::{Error, ExtractOptions, Extracted, RunOutcome, RunStatus, error, persist};

const AUTHORITATIVE_LOCK: i64 = i64::from_be_bytes(*b"WAMNSCHD");

/// Whether the run competes for publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunType {
    /// A finite schedule eligible for publication.
    Authoritative,
    /// An independent run that cannot publish.
    Simulation,
}

/// Caller-supplied inputs for one scheduling run.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Snapshot parameters and scheduling policy.
    pub extract: ExtractOptions,
    /// Admission and publication policy.
    pub run_type: RunType,
}

/// An admitted run and its optional authoritative lock session.
#[derive(Debug)]
#[must_use = "keep the run handle alive until the run finishes"]
pub struct RunHandle {
    run_id: Uuid,
    admission_seq: i64,
    options: RunOptions,
    session: Option<PgConnection>,
}

impl RunHandle {
    /// Returns the scheduling run ID.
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

/// Inserts a running schedule and reserves the authoritative session if needed.
///
/// # Errors
///
/// Rejects invalid options, unusable MRP runs and concurrent authoritative runs.
/// Database errors roll back admission.
pub async fn admit(pool: &PgPool, options: &RunOptions) -> Result<RunHandle, Error> {
    let simulation = options.run_type == RunType::Simulation;
    let extract = &options.extract;
    if extract.priority_policy == PriorityPolicy::PriorityDueDate {
        return Err(error::unknown(
            "priority_policy for a new schedule",
            "priority_due_date",
        ));
    }
    crate::extract::validate_material_scope(extract.material_scope, extract.material_mode)?;
    crate::extract::validate_max_days_early(extract.max_days_early, extract.material_mode)?;
    if !simulation && extract.capacity_mode == CapacityMode::Infinite {
        return Err(error::invalid_run_mode());
    }
    let clock = Clock::new(extract.snapshot_at);
    let horizon = clock.to_sched(extract.horizon_end_at)?;
    if horizon <= SchedTime(0) {
        return Err(error::horizon());
    }
    let lookahead = match extract.priority_policy {
        PriorityPolicy::SetupAwareDueDate { lookahead_s } => {
            Some(i32::try_from(lookahead_s).map_err(|_| {
                error::invalid_result("sched_run.lookahead_s exceeds integer range")
            })?)
        }
        _ => None,
    };

    let mut conn = pool.acquire().await?;
    if !simulation {
        // Cancellation must never return a session with a reentrant lock to the pool.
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
    let admission_seq = if simulation {
        0
    } else {
        let seq = sqlx::query_scalar(
            "UPDATE sched_planning_control SET next_admission_seq = next_admission_seq + 1
             WHERE singleton_key RETURNING next_admission_seq",
        )
        .fetch_one(&mut *tx)
        .await?;
        // Only the session that owns the advisory lock can recover a lost run.
        sqlx::query(
            "UPDATE sched_run SET status = 'failed', completed_at = now(),
                    error_message = 'Authoritative run lost its database session'
             WHERE NOT simulation AND status = 'running'",
        )
        .execute(&mut *tx)
        .await?;
        seq
    };
    if let Some(id) = extract.mrp_run_id {
        check_mrp_run(&mut tx, id, options.run_type).await?;
    }
    let run_id = Uuid::now_v7();
    let links: String = sqlx::query_scalar(
        "INSERT INTO sched_run
            (id, mrp_run_id, admission_seq, simulation, status, engine_version, planning_timezone,
             capacity_mode, direction, material_mode, priority_policy, lookahead_s, fail_fast,
             snapshot_at, horizon_end_at, max_days_early, material_scope, firm_window_days, supply_links)
         SELECT $1, $2, $3, $4, 'running', $5, timezone, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, firm_window_days, coalesce($16, supply_links)
         FROM system_setting WHERE singleton_key ORDER BY singleton_key RETURNING supply_links",
    )
    .bind(run_id)
    .bind(extract.mrp_run_id)
    .bind(admission_seq)
    .bind(simulation)
    .bind(env!("CARGO_PKG_VERSION"))
    .bind(extract.capacity_mode.code())
    .bind(extract.direction.code())
    .bind(extract.material_mode.code())
    .bind(extract.priority_policy.code())
    .bind(lookahead)
    .bind(extract.fail_fast)
    .bind(clock.snapshot_at)
    .bind(clock.to_utc(horizon)?)
    .bind(extract.max_days_early)
    .bind(extract.material_scope.code())
    .bind(extract.supply_links.map(|v| v.code()))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(RunHandle {
        run_id,
        admission_seq,
        options: {
            let mut o = options.clone();
            o.extract.supply_links = Some(if links == "fixed" {
                sched_core::shared::SupplyLinks::Fixed
            } else {
                sched_core::shared::SupplyLinks::Shared
            });
            o
        },
        // Free the pool slot while the session holds the lock.
        session: (!simulation).then(|| conn.detach()),
    })
}

pub(crate) async fn check_mrp_run(
    db: &mut PgConnection,
    id: Uuid,
    run_type: RunType,
) -> Result<(), Error> {
    let status: String = sqlx::query_scalar("SELECT status FROM mrp_run WHERE id = $1 ORDER BY id")
        .bind(id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| error::unusable_mrp_run(id, "unknown".into()))?;
    if status != "published"
        && !(run_type == RunType::Simulation
            && matches!(status.as_str(), "completed" | "superseded" | "stale"))
    {
        return Err(error::unusable_mrp_run(id, status));
    }
    Ok(())
}

async fn lock_running(db: &mut PgConnection, run: &RunHandle) -> Result<(), Error> {
    let (status, simulation): (String, bool) = sqlx::query_as(
        "SELECT status, simulation FROM sched_run WHERE id = $1 ORDER BY id FOR UPDATE",
    )
    .bind(run.run_id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| error::unknown_run(run.run_id))?;
    if status != "running" {
        return Err(error::wrong_run_status(run.run_id, status));
    }
    if simulation != (run.options.run_type == RunType::Simulation) {
        return Err(error::wrong_run_type(run.run_id, run.options.run_type));
    }
    Ok(())
}

async fn release_lock(run: &mut RunHandle) {
    if let Some(mut session) = run.session.take() {
        // Dropping the detached connection closes it even if unlock fails.
        let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(AUTHORITATIVE_LOCK)
            .execute(&mut session)
            .await;
    }
}

/// Records the failure and releases the authoritative session after commit.
///
/// # Errors
///
/// Rejects missing or finished runs and propagates database errors.
pub async fn fail(pool: &PgPool, run: &mut RunHandle, message: &str) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    lock_running(&mut tx, run).await?;
    sqlx::query(
        "UPDATE sched_run SET status = 'failed', error_message = $2, completed_at = now()
         WHERE id = $1",
    )
    .bind(run.run_id)
    .bind(message.replace('\0', "\u{fffd}"))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    release_lock(run).await;
    Ok(())
}

pub(crate) async fn finish(
    pool: &PgPool,
    run: &mut RunHandle,
    extracted: &Extracted,
    result: &SchedulingResult,
    explanation: Option<&Explanation>,
) -> Result<RunOutcome, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let mut authority = None;
    let (status, prior): (_, Option<Uuid>) = match run.options.run_type {
        RunType::Authoritative => {
            authority = sqlx::query_scalar(
                "SELECT authoritative_run_id FROM mrp_planning_control WHERE singleton_key FOR UPDATE",
            )
            .fetch_one(&mut *tx)
            .await?;
            if run.options.extract.mrp_run_id.is_some()
                && run.options.extract.mrp_run_id != authority
            {
                return Err(error::invalid_result(
                    "The MRP plan changed. Run the scheduler again.",
                ));
            }
            let prior = sqlx::query_scalar(
                "SELECT authoritative_run_id FROM sched_planning_control
                 WHERE singleton_key ORDER BY singleton_key FOR UPDATE",
            )
            .fetch_one(&mut *tx)
            .await?;
            (RunStatus::Published, prior)
        }
        RunType::Simulation => (RunStatus::Completed, None),
    };
    // The second update of the run checks its key to the MRP run again. A clear locks mrp_run
    // before sched_run, so take the same order.
    sqlx::query("LOCK TABLE mrp_run IN ROW SHARE MODE")
        .execute(&mut *tx)
        .await?;
    lock_running(&mut tx, run).await?;
    sqlx::query("UPDATE sched_run SET planning_timezone = $2 WHERE id = $1")
        .bind(run.run_id)
        .bind(&extracted.planning_timezone)
        .execute(&mut *tx)
        .await?;
    let counts = persist::persist(&mut tx, run, extracted, result, explanation).await?;
    let mut firmed_orders = 0;
    if status == RunStatus::Published {
        let ids = sqlx::query_scalar(
            "SELECT o.planned_order_id FROM sched_run r JOIN sched_order o ON o.sched_run_id=r.id
             JOIN sched_operation_schedule a ON a.sched_run_id=r.id AND a.sched_order_id=o.id
             JOIN mrp_planned_order p ON p.mrp_run_id=r.mrp_run_id AND p.id=o.planned_order_id
             WHERE r.id=$1 AND p.order_type='work'
             GROUP BY o.planned_order_id,r.id
             HAVING (array_agg(a.status='scheduled' ORDER BY a.line_number))[1]
             AND (r.firm_window_days IS NULL OR
                  (min(a.scheduled_start_at) AT TIME ZONE r.planning_timezone)::date -
                  (r.snapshot_at AT TIME ZONE r.planning_timezone)::date < greatest(1,r.firm_window_days))
             ORDER BY o.planned_order_id"
        )
        .bind(run.run_id)
        .fetch_all(&mut *tx)
        .await?;
        if !ids.is_empty() {
            let orders = wamn_mrp::firm::firm_in_transaction(&mut tx, authority, &ids)
                .await
                .map_err(|e| {
                    if e.is_stale_planned_order() {
                        error::invalid_result("The MRP plan changed. Run the scheduler again.")
                    } else {
                        error::invalid_result(e.to_string())
                    }
                })?;
            firmed_orders = i32::try_from(orders.iter().filter(|o| o.created).count())
                .map_err(|_| error::invalid_result("Too many firm orders"))?;
        }
    }
    sqlx::query("UPDATE sched_run SET firmed_orders=$2 WHERE id=$1")
        .bind(run.run_id)
        .bind(firmed_orders)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE sched_run SET status = $2, completed_at = now() WHERE id = $1 RETURNING id",
    )
    .bind(run.run_id)
    .bind(status.code())
    .fetch_one(&mut *tx)
    .await?;
    if status == RunStatus::Published {
        sqlx::query(
            "UPDATE sched_planning_control SET authoritative_run_id = $1, published_admission_seq = $2
             WHERE singleton_key RETURNING singleton_key",
        )
        .bind(run.run_id)
        .bind(run.admission_seq)
        .fetch_one(&mut *tx)
        .await?;
        if let Some(id) = prior {
            sqlx::query(
                "UPDATE sched_run SET status = 'superseded' WHERE id = $1 AND status = 'published'",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    release_lock(run).await;
    Ok(RunOutcome {
        run_id: run.run_id(),
        status,
        admission_seq: run.admission_seq(),
        warnings: extracted.warnings.clone(),
        counts,
        firmed_orders,
    })
}
