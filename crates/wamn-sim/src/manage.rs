//! Cancel and delete of stored runs, from any process.

use std::collections::BTreeSet;

use sqlx::PgPool;
use uuid::Uuid;

use crate::control::READ_COMMITTED;
use crate::{Error, RunStatus, error, fail_lost_runs};

/// The highest number of runs that one delete accepts.
pub const MAX_DELETED_RUNS: usize = 100;

/// Asks a run to stop, or ends it at once if its process is dead.
///
/// The request is stored in the row of the run, because another process can own
/// the run. That process reads it with its next sign of life. After a successful
/// return the run always ends as [canceled](RunStatus::Canceled), also if its
/// calculation ends first. Further calls until the end change nothing.
///
/// The returned status is [running](RunStatus::Running) while the run still
/// stops. A call takes a quarter of a second for a run that is alive, for the
/// same reason as [fail_lost_runs]. While the run stores its results, the call
/// waits for the end of this write.
///
/// # Errors
///
/// Returns [an unknown run](Error::is_unknown_run), [a run that has already
/// ended](Error::is_run_already_ended) or an error for a database failure.
pub async fn cancel_run(pool: &PgPool, id: Uuid) -> Result<RunStatus, Error> {
    let mut tx = pool.begin_with(READ_COMMITTED).await?;
    // The end of a run takes the same row lock. So the first of the two decides.
    let status: Option<RunStatus> =
        sqlx::query_scalar("SELECT status FROM sim_run WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    match status {
        None => return Err(error::unknown_run(id)),
        Some(RunStatus::Running) => {}
        Some(ended) => return Err(error::already_ended(id, ended)),
    }
    sqlx::query(
        "UPDATE sim_run SET cancel_requested_at = coalesce(cancel_requested_at, now())
         WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    // Nobody reads the request of a run without a process.
    fail_lost_runs(pool).await?;
    let status = sqlx::query_scalar("SELECT status FROM sim_run WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    // Only a run that has ended can be deleted in the meantime.
    Ok(status.unwrap_or(RunStatus::Canceled))
}

/// Deletes runs that have ended, with all their results, and returns their number.
///
/// Either all runs disappear or none. A repeated ID counts once.
///
/// # Errors
///
/// Returns [too many runs](Error::is_too_many_runs), [unknown runs](Error::is_unknown_run)
/// or [runs that are running](Error::is_run_still_running), in this order.
/// [Error::refused_runs] has the IDs of the last two. A running run stays also if its
/// process is dead. [Cancel](cancel_run) it first. Database errors delete nothing.
pub async fn delete_runs(pool: &PgPool, ids: &[Uuid]) -> Result<u64, Error> {
    let ids: BTreeSet<Uuid> = ids.iter().copied().collect();
    if ids.len() > MAX_DELETED_RUNS {
        return Err(error::too_many_runs(ids.len()));
    }
    let mut tx = pool.begin_with(READ_COMMITTED).await?;
    let found: Vec<(Uuid, RunStatus)> =
        sqlx::query_as("SELECT id, status FROM sim_run WHERE id = ANY($1) ORDER BY id FOR UPDATE")
            .bind(ids.iter().copied().collect::<Vec<_>>())
            .fetch_all(&mut *tx)
            .await?;
    let known: BTreeSet<Uuid> = found.iter().map(|(id, _)| *id).collect();
    if known.len() < ids.len() {
        return Err(error::unknown_runs(
            ids.difference(&known).copied().collect(),
        ));
    }
    let running: Vec<Uuid> = found
        .iter()
        .filter(|(_, status)| *status == RunStatus::Running)
        .map(|(id, _)| *id)
        .collect();
    if !running.is_empty() {
        return Err(error::still_running(running));
    }
    // The foreign keys of the result tables delete the results.
    let deleted = sqlx::query("DELETE FROM sim_run WHERE id = ANY($1)")
        .bind(ids.into_iter().collect::<Vec<_>>())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(deleted.rows_affected())
}
