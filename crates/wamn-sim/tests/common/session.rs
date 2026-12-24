//! The database session of a run and the sessions that wait for it.

use std::time::Duration;

use sqlx::PgPool;
use tokio::time::{sleep, timeout};
use wamn_sim::{RunHandle, admit};

use super::common::new_run;

/// A short time between two looks at the database.
pub const TICK: Duration = Duration::from_millis(20);

/// Starts a run after PostgreSQL has processed the end of the last session.
pub async fn admit_when_free(pool: &PgPool) -> anyhow::Result<RunHandle> {
    let run = timeout(Duration::from_secs(10), async {
        loop {
            match admit(pool, &new_run()).await {
                Err(error) if error.is_run_in_progress() => sleep(TICK).await,
                run => break run,
            }
        }
    })
    .await?;
    Ok(run?)
}

/// Ends the database session that holds the simulation lock of this database.
pub async fn end_lock_session(pool: &PgPool) -> sqlx::Result<()> {
    let ended: Vec<bool> = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid) FROM pg_locks
         WHERE locktype = 'advisory' AND objsubid = 1 AND granted
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND (classid::bigint << 32 | objid::bigint) = $1",
    )
    .bind(i64::from_be_bytes(*b"WAMN-SIM"))
    .fetch_all(pool)
    .await?;
    assert_eq!(ended, [true]);
    Ok(())
}

/// Waits until so many sessions of this database wait for a lock.
pub async fn wait_for_blocked_sessions(pool: &PgPool, expected: i64) -> anyhow::Result<()> {
    timeout(Duration::from_secs(10), async {
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0",
            )
            .fetch_one(pool)
            .await?;
            if blocked >= expected {
                return Ok(());
            }
            sleep(TICK).await;
        }
    })
    .await?
}
