//! Admission, progress and end of a simulation run.
//!
//! One database session owns the run. It holds the lock, writes the progress
//! and writes the results. No other connection writes a result.

use std::time::Duration;

use serde_json::{Value, json};
use sim_core::result::SimulationResult;
use sim_core::settings::SettingFault;
use sqlx::postgres::PgArguments;
use sqlx::query::Query;
use sqlx::{Connection, PgConnection, PgPool, Postgres, Transaction};
use tokio::time::sleep;
use uuid::Uuid;

use crate::{Error, error, message, store};

// Database-wide advisory lock key, ASCII "WAMN-SIM".
const SIMULATION_LOCK: i64 = i64::from_be_bytes(*b"WAMN-SIM");

// Another session can hold the lock for a moment: fail_lost_runs, a start that
// has not inserted its row yet, or a session that ends at this time. A real run
// still holds it after 250 ms.
const LOCK_ATTEMPTS: usize = 6;
const LOCK_PAUSE: Duration = Duration::from_millis(50);

/// What a new run stores at its start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRun {
    /// The complete settings as a JSON object, with all defaults filled in.
    ///
    /// The result must have the policies of the list `policies`, in its order
    /// and with the same values of `name`.
    pub settings: Value,
    /// Number of policies multiplied by the number of trials.
    pub trials_total: u32,
    /// Number of replans of all policies and trials.
    pub replans_total: u32,
}

/// A running simulation and the database session that holds the lock.
///
/// Dropping the handle closes the session. The next start then marks the run
/// as failed.
#[derive(Debug)]
#[must_use = "keep the run handle alive until the run finishes"]
pub struct RunHandle {
    run_id: Uuid,
    session: PgConnection,
    policies: Vec<String>,
    trials_total: u32,
}

/// Numbers of finished trials and replans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    /// Finished pairs of policy and trial.
    pub trials: u32,
    /// Finished replans of all threads.
    pub replans: u32,
}

impl RunHandle {
    /// Returns the ID of the run.
    pub fn run_id(&self) -> Uuid {
        self.run_id
    }

    /// Stores the counters and the time, and checks that the run still owns its row.
    ///
    /// Counters above the totals are stored as the totals.
    ///
    /// # Errors
    ///
    /// Each failure is a [lost run](Error::is_run_lost). The run must stop.
    pub async fn save_progress(&mut self, done: Counters) -> Result<(), Error> {
        let update = sqlx::query(
            "UPDATE sim_run SET trials_done = least($2, trials_total),
                    replans_done = least($3, replans_total), heartbeat_at = now()
             WHERE id = $1 AND status = 'running'",
        )
        .bind(self.run_id)
        .bind(i64::from(done.trials))
        .bind(i64::from(done.replans));
        self.update(update).await
    }

    /// Stores the warnings about the start data, also if there are none.
    ///
    /// # Errors
    ///
    /// Each failure is a [lost run](Error::is_run_lost). The run must stop.
    pub async fn save_warnings(&mut self, warnings: &[String]) -> Result<(), Error> {
        let update = sqlx::query(
            "UPDATE sim_run SET warnings = $2::text::jsonb, heartbeat_at = now()
             WHERE id = $1 AND status = 'running'",
        )
        .bind(self.run_id)
        .bind(json!(warnings).to_string());
        self.update(update).await
    }

    async fn update(&mut self, update: Query<'_, Postgres, PgArguments>) -> Result<(), Error> {
        let updated = update
            .execute(&mut self.session)
            .await
            .map_err(|source| error::session_lost(self.run_id, source))?;
        if updated.rows_affected() == 0 {
            return Err(error::run_ended(self.run_id));
        }
        Ok(())
    }

    /// Stores all results and the status completed in one transaction.
    ///
    /// The lock is free after a successful return. After an error the caller
    /// can store the failure with [Self::fail].
    ///
    /// # Errors
    ///
    /// Rejects an [invalid result](Error::is_invalid_result) and a
    /// [lost run](Error::is_run_lost). A result is also invalid if its policy
    /// names or its number of trials differ from the start of the run.
    /// Database errors roll back all rows. After a lost connection during the
    /// commit, the error is a [database error](Error::is_database) and the
    /// stored status decides whether the run is completed.
    pub async fn finish(&mut self, result: &SimulationResult, done: Counters) -> Result<(), Error> {
        let rows = store::rows(self.run_id, result)?;
        self.check_extent(result)?;
        let run_id = self.run_id;
        let write_failed = |source| error::write_failed(run_id, source);
        let mut tx = lock_running(&mut self.session, run_id).await?;
        rows.insert(&mut tx).await.map_err(write_failed)?;
        end(&mut tx, run_id, done, None)
            .await
            .map_err(write_failed)?;
        tx.commit().await?;
        release_lock(&mut self.session).await;
        Ok(())
    }

    /// Replaces the keys in the text of a failure by business numbers.
    pub(crate) async fn readable(&mut self, text: &str) -> String {
        message::readable(&mut self.session, text).await
    }

    /// Stores the failure without results and releases the lock.
    ///
    /// # Errors
    ///
    /// Rejects a [lost run](Error::is_run_lost) and propagates database errors.
    pub async fn fail(&mut self, message: &str, done: Counters) -> Result<(), Error> {
        let message = message.replace('\0', "\u{fffd}");
        let mut tx = lock_running(&mut self.session, self.run_id).await?;
        end(&mut tx, self.run_id, done, Some(&message))
            .await
            .map_err(|source| error::write_failed(self.run_id, source))?;
        tx.commit().await?;
        release_lock(&mut self.session).await;
        Ok(())
    }

    // The policies of a stored run come from the settings and from the results.
    fn check_extent(&self, result: &SimulationResult) -> Result<(), Error> {
        let names = result.policies.iter().map(|policy| &policy.name);
        if !names.clone().eq(&self.policies) {
            return Err(error::other_extent(format!(
                "policies {:?}, but the run has {:?}",
                names.collect::<Vec<_>>(),
                self.policies
            )));
        }
        let trials: usize = result.policies.iter().map(|p| p.trials.len()).sum();
        if u32::try_from(trials) != Ok(self.trials_total) {
            return Err(error::other_extent(format!(
                "{trials} trials of all policies, but the run has {}",
                self.trials_total
            )));
        }
        Ok(())
    }
}

/// Takes the lock, marks lost runs as failed and inserts the new run.
///
/// # Errors
///
/// Returns [a run in progress](Error::is_run_in_progress) while another
/// session holds the lock. [Error::running_run] then gives the ID of that run.
/// Also rejects [settings or totals](Error::is_invalid_settings) that cannot
/// be stored.
/// Database errors insert no run.
pub async fn admit(pool: &PgPool, new: &NewRun) -> Result<RunHandle, Error> {
    let fault = |field: &str, message: &str| SettingFault {
        field: field.into(),
        message: message.into(),
    };
    let mut faults = Vec::new();
    if !new.settings.is_object() {
        faults.push(fault("settings", "is not a JSON object"));
    }
    for (field, total) in [
        ("trials_total", new.trials_total),
        ("replans_total", new.replans_total),
    ] {
        if total == 0 || i32::try_from(total).is_err() {
            faults.push(fault(field, "must be from 1 to 2147483647"));
        }
    }
    if !faults.is_empty() {
        return Err(error::invalid_settings(faults));
    }

    let mut conn = pool.acquire().await?;
    // Cancellation must never return a session with the lock to the pool.
    conn.close_on_drop();
    let mut attempt = 1;
    while !try_lock(&mut conn).await? {
        if attempt == LOCK_ATTEMPTS {
            // Each start leaves only its own run in the state running.
            let running = sqlx::query_scalar(
                "SELECT id FROM sim_run WHERE status = 'running' ORDER BY id DESC",
            )
            .fetch_optional(&mut *conn)
            .await?;
            return Err(error::run_in_progress(running));
        }
        attempt += 1;
        sleep(LOCK_PAUSE).await;
    }

    let mut tx = conn.begin().await?;
    mark_lost_runs(&mut tx).await?;
    let run_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO sim_run (id, engine_version, settings, status, trials_total, replans_total)
         VALUES ($1, $2, $3::text::jsonb, 'running', $4, $5)",
    )
    .bind(run_id)
    .bind(env!("CARGO_PKG_VERSION"))
    .bind(new.settings.to_string())
    .bind(i64::from(new.trials_total))
    .bind(i64::from(new.replans_total))
    .execute(&mut *tx)
    .await
    .map_err(
        |e| match e.as_database_error().and_then(|db| db.code()).as_deref() {
            Some("22P05") => error::invalid_settings(vec![fault(
                "settings",
                "contains a text with a null character",
            )]),
            _ => Error::from(e),
        },
    )?;
    tx.commit().await?;
    Ok(RunHandle {
        run_id,
        // Free the pool slot while the session holds the lock.
        session: conn.detach(),
        policies: store::policy_names(&new.settings)
            .into_iter()
            .map(Into::into)
            .collect(),
        trials_total: new.trials_total,
    })
}

/// Marks each running run as failed if no session holds the simulation lock.
///
/// Returns the IDs of the marked runs. A run whose lock is held stays as it
/// is, also if another process owns it. Then the call takes a quarter of a
/// second, because PostgreSQL frees the lock of a lost session with a delay.
/// Call this at the start of a service. [admit] does the same work itself.
///
/// # Errors
///
/// Returns an error for a database failure.
pub async fn fail_lost_runs(pool: &PgPool) -> Result<Vec<Uuid>, Error> {
    let mut tx = pool.begin().await?;
    let mut attempt = 1;
    while !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock($1)")
        .bind(SIMULATION_LOCK)
        .fetch_one(&mut *tx)
        .await?
    {
        if attempt == LOCK_ATTEMPTS {
            return Ok(Vec::new());
        }
        attempt += 1;
        sleep(LOCK_PAUSE).await;
    }
    let lost = mark_lost_runs(&mut tx).await?;
    tx.commit().await?;
    Ok(lost)
}

async fn try_lock(session: &mut PgConnection) -> Result<bool, Error> {
    let acquired = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(SIMULATION_LOCK)
        .fetch_one(session)
        .await?;
    Ok(acquired)
}

// Only the session that owns the lock may call this. No other run is then alive.
async fn mark_lost_runs(db: &mut PgConnection) -> Result<Vec<Uuid>, Error> {
    let lost = sqlx::query_scalar(
        "UPDATE sim_run SET status = 'failed', completed_at = now(),
                error_message = 'The simulation lost its database session'
         WHERE status = 'running' RETURNING id",
    )
    .fetch_all(db)
    .await?;
    Ok(lost)
}

// A run can lose its session or its row between two progress updates.
// The row lock also delays a concurrent delete until the commit.
async fn lock_running(
    session: &mut PgConnection,
    run_id: Uuid,
) -> Result<Transaction<'_, Postgres>, Error> {
    let lost = |source| error::session_lost(run_id, source);
    let mut tx = session
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await
        .map_err(lost)?;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM sim_run WHERE id = $1 FOR UPDATE")
            .bind(run_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(lost)?;
    if status.as_deref() != Some("running") {
        return Err(error::run_ended(run_id));
    }
    Ok(tx)
}

async fn end(
    db: &mut PgConnection,
    run_id: Uuid,
    done: Counters,
    failure: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE sim_run SET status = CASE WHEN $4::text IS NULL THEN 'completed' ELSE 'failed' END,
                error_message = $4, completed_at = now(),
                heartbeat_at = now(),
                trials_done = least($2, trials_total), replans_done = least($3, replans_total)
         WHERE id = $1 RETURNING id",
    )
    .bind(run_id)
    .bind(i64::from(done.trials))
    .bind(i64::from(done.replans))
    .bind(failure)
    .fetch_one(db)
    .await?;
    Ok(())
}

async fn release_lock(session: &mut PgConnection) {
    // The end state is committed. A lost session has no lock either.
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(SIMULATION_LOCK)
        .execute(session)
        .await;
}
