//! Write a published schedule to operational work orders.

use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::{Error, RunType, WorkOrderInput, error, extract::work_orders};

/// Work orders and operations updated by one apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplySummary {
    /// Work orders whose planned dates were written.
    pub applied_orders: u64,
    /// Operations whose planned dates were written.
    pub applied_operations: u64,
    /// Work orders left unchanged, sorted by durable key.
    pub skipped: Vec<SkippedOrder>,
}

/// A work order left out of the apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedOrder {
    /// Operational work order ID.
    pub work_order_id: Uuid,
    /// Order key from the schedule.
    pub durable_key: String,
    /// Why this order was skipped.
    pub reason: SkipReason,
}

/// Why a work order kept its planned dates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// Captured inputs changed after extraction.
    Changed,
    /// At least one operation was unscheduled.
    Unscheduled,
}

/// Writes the authoritative finite schedule to eligible work orders.
///
/// # Errors
///
/// Rejects unknown or ineligible runs and propagates database errors.
/// In strict mode any changed order rejects the entire apply.
pub async fn apply_schedule(
    pool: &PgPool,
    sched_run_id: Uuid,
    strict: bool,
) -> Result<ApplySummary, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let previous = lock_run(&mut tx, sched_run_id).await?;
    let (eligible, skipped) = check_orders(&mut tx, sched_run_id).await?;
    if strict {
        let changed: Vec<_> = skipped
            .iter()
            .filter(|order| order.reason == SkipReason::Changed)
            .map(|order| order.durable_key.as_str())
            .collect();
        if !changed.is_empty() {
            return Err(error::changed_orders(&changed));
        }
    }

    let applied_operations = sqlx::query(
        "UPDATE work_order_operation op
         SET planned_start_at = s.scheduled_start_at, planned_end_at = s.scheduled_end_at
         FROM sched_operation_schedule s
         WHERE s.sched_run_id = $1 AND s.work_order_operation_id = op.id
           AND op.work_order_id = ANY($2)",
    )
    .bind(sched_run_id)
    .bind(&eligible)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let applied_orders = sqlx::query(
        "UPDATE work_order w SET planned_start_at = dates.start_at, planned_end_at = dates.end_at
         FROM (
             SELECT o.work_order_id, min(s.scheduled_start_at) AS start_at,
                    max(s.scheduled_end_at) AS end_at
             FROM sched_order o JOIN sched_operation_schedule s
               ON s.sched_run_id = o.sched_run_id AND s.sched_order_id = o.id
             WHERE o.sched_run_id = $1 AND o.work_order_id = ANY($2)
             GROUP BY o.work_order_id
         ) dates WHERE w.id = dates.work_order_id",
    )
    .bind(sched_run_id)
    .bind(&eligible)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    if let Some(id) = previous {
        sqlx::query("UPDATE sched_run SET status = 'superseded' WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("UPDATE sched_run SET status = 'applied' WHERE id = $1")
        .bind(sched_run_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE sched_planning_control SET applied_run_id = $1 WHERE singleton_key")
        .bind(sched_run_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(ApplySummary {
        applied_orders,
        applied_operations,
        skipped,
    })
}

async fn lock_run(db: &mut PgConnection, id: Uuid) -> Result<Option<Uuid>, Error> {
    let (authority, previous): (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT authoritative_run_id, applied_run_id FROM sched_planning_control
         WHERE singleton_key FOR UPDATE",
    )
    .fetch_one(&mut *db)
    .await?;
    let runs: Vec<(Uuid, String, bool, String)> = sqlx::query_as(
        "SELECT id, status, simulation, capacity_mode FROM sched_run
         WHERE id IN ($1, $2) ORDER BY id FOR UPDATE",
    )
    .bind(id)
    .bind(previous)
    .fetch_all(db)
    .await?;
    let (_, status, simulation, mode) = runs
        .into_iter()
        .find(|r| r.0 == id)
        .ok_or_else(|| error::unknown_run(id))?;
    if mode != "finite" {
        return Err(error::invalid_run_mode());
    }
    if simulation {
        return Err(error::wrong_run_type(id, RunType::Authoritative));
    }
    if status != "published" {
        return Err(error::wrong_run_status(id, status, "published"));
    }
    if authority != Some(id) {
        return Err(error::wrong_run_type(id, RunType::Authoritative));
    }
    Ok(previous)
}

async fn check_orders(
    db: &mut PgConnection,
    run: Uuid,
) -> Result<(Vec<Uuid>, Vec<SkippedOrder>), Error> {
    let rows = sqlx::query(
        "SELECT o.work_order_id, o.durable_key, o.captured_status_id, o.captured_quantity,
                o.captured_built_quantity, o.captured_ops_hash, o.captured_exec_count,
                EXISTS (SELECT FROM sched_operation_schedule s
                        WHERE s.sched_run_id = o.sched_run_id AND s.sched_order_id = o.id
                          AND s.status = 'unscheduled') AS unscheduled
         FROM sched_order o JOIN work_order w ON w.id = o.work_order_id
         WHERE o.sched_run_id = $1 ORDER BY w.id FOR UPDATE OF w",
    )
    .bind(run)
    .fetch_all(&mut *db)
    .await?;
    let ids = rows
        .iter()
        .map(|row| row.try_get("work_order_id"))
        .collect::<sqlx::Result<Vec<Uuid>>>()?;
    // Closed steps enter the digest. FOR UPDATE also blocks new execution references.
    sqlx::query(
        "SELECT id FROM work_order_operation WHERE work_order_id = ANY($1) ORDER BY id FOR UPDATE",
    )
    .bind(&ids)
    .execute(&mut *db)
    .await?;
    let current = work_orders::inputs(db, &ids).await?;
    assert_eq!(
        rows.len(),
        current.len(),
        "locked work order missing from inputs"
    );
    let mut eligible = Vec::new();
    let mut skipped = Vec::new();
    for (row, input) in rows.into_iter().zip(current) {
        let captured = WorkOrderInput {
            work_order_id: row.try_get("work_order_id")?,
            status_id: row.try_get("captured_status_id")?,
            quantity: row.try_get("captured_quantity")?,
            built_quantity: row.try_get("captured_built_quantity")?,
            ops_hash: row.try_get("captured_ops_hash")?,
            exec_count: row.try_get("captured_exec_count")?,
        };
        let reason = if input != captured {
            SkipReason::Changed
        } else if row.try_get("unscheduled")? {
            SkipReason::Unscheduled
        } else {
            eligible.push(input.work_order_id);
            continue;
        };
        skipped.push(SkippedOrder {
            work_order_id: captured.work_order_id,
            durable_key: row.try_get("durable_key")?,
            reason,
        });
    }
    skipped.sort_by(|a, b| a.durable_key.cmp(&b.durable_key));
    Ok((eligible, skipped))
}
