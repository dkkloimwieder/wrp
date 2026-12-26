//! Runs in progress: find them, stop simulations, and let a check give way.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

use crate::{error::Error, simulation::time};

/// Time between two questions whether a clear waits.
const QUESTION_INTERVAL: Duration = Duration::from_secs(1);
/// Longest time that a clear waits for the end of canceled simulations.
const CANCEL_TIME: Duration = Duration::from_secs(15);
const CANCEL_PAUSE: Duration = Duration::from_millis(100);

/// The simulations that a clear cannot leave alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Simulations {
    /// The clear holds its locks and keeps the simulations, so none can still read.
    None,
    /// Those that still read their data. The others have it in memory.
    Reading,
    All,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(super) struct Run {
    run_type: String,
    id: Uuid,
    started_at: DateTime<Utc>,
}

impl Run {
    pub(super) fn id(&self) -> Uuid {
        self.id
    }

    pub(super) fn is_simulation(&self) -> bool {
        self.run_type == "simulation"
    }
}

/// Describes the runs for an answer.
pub(super) fn describe(runs: &[Run]) -> Value {
    let runs = runs.iter().map(|run| {
        json!({"type": run.run_type, "run_id": run.id.to_string(),
               "started_at": time(run.started_at)})
    });
    runs.collect()
}

/// Adds the runs that are not in the list yet.
pub(super) fn add(runs: &mut Vec<Run>, more: Vec<Run>) {
    for run in more {
        if runs.iter().all(|known| known.id != run.id) {
            runs.push(run);
        }
    }
}

pub(super) async fn in_progress(
    db: &mut PgConnection,
    simulations: Simulations,
) -> sqlx::Result<Vec<Run>> {
    sqlx::query_as(
        "SELECT 'mrp' AS run_type, id, started_at FROM mrp_run WHERE status = 'running'
         UNION ALL
         SELECT 'schedule', id, started_at FROM sched_run WHERE status = 'running'
         UNION ALL
         SELECT 'simulation', id, started_at FROM sim_run
         WHERE status = 'running' AND $1 AND ($2 OR calculation_started_at IS NULL)
         ORDER BY started_at, id",
    )
    .bind(simulations != Simulations::None)
    .bind(simulations == Simulations::All)
    .fetch_all(db)
    .await
}

/// Ends the runs of simulations whose process is dead.
pub(super) async fn end_lost(pool: &PgPool) -> Result<(), Error> {
    let running: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM sim_run WHERE status = 'running')")
            .fetch_one(pool)
            .await?;
    if running {
        wamn_sim::fail_lost_runs(pool).await?;
    }
    Ok(())
}

/// Cancels the simulations of the list and waits for their end, but not for ever.
pub(super) async fn stop_simulations(pool: &PgPool, runs: &[Run]) -> Result<(), Error> {
    let simulations = runs.iter().filter(|run| run.is_simulation());
    let ids: Vec<_> = simulations.map(|run| run.id).collect();
    for id in &ids {
        match wamn_sim::cancel_run(pool, *id).await {
            Ok(_) => {}
            // It ended by itself, or another request deleted it.
            Err(error) if error.ended_run().is_some() || error.is_unknown_run() => {}
            Err(error) => return Err(error.into()),
        }
    }
    let end = Instant::now() + CANCEL_TIME;
    while Instant::now() < end {
        let open: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM sim_run WHERE id = ANY($1) AND status = 'running')",
        )
        .bind(&ids)
        .fetch_one(pool)
        .await?;
        if !open {
            break;
        }
        sleep(CANCEL_PAUSE).await;
    }
    Ok(())
}

/// Returns as soon as a clear waits for the reads of start data.
///
/// A check of a simulation can read for more than half a minute, and no row names it. So it
/// gives way. Only a clear takes the exclusive lock on `mrp_run`.
pub(crate) async fn requested(pool: &PgPool) {
    loop {
        sleep(QUESTION_INTERVAL).await;
        let waits: sqlx::Result<bool> = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT FROM pg_locks WHERE NOT granted AND mode = 'AccessExclusiveLock'
                    AND relation = 'mrp_run'::regclass
                    AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
        )
        .fetch_one(pool)
        .await;
        // The check itself reports a lost database.
        if waits.unwrap_or(false) {
            return;
        }
    }
}
