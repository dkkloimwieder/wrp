//! Admission, progress and end of a simulation run.
//!
//! One database session owns the run. It holds the lock and writes progress
//! while another session stores cases.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::result::SimulationResult;
use sim_core::settings::SettingFault;
use sqlx::postgres::PgArguments;
use sqlx::query::QueryScalar;
use sqlx::{Connection, PgConnection, PgPool, Postgres, Transaction};
use tokio::time::sleep;
use uuid::Uuid;

use crate::estimate::units;
use crate::{Error, RunStatus, error, message, record, store};

// Database-wide advisory lock key, ASCII "WAMN-SIM".
const SIMULATION_LOCK: i64 = i64::from_be_bytes(*b"WAMN-SIM");

// Another session can hold the lock for a moment: fail_lost_runs, a start that
// has not inserted its row yet, or a session that ends at this time. A real run
// still holds it after 250 ms.
const LOCK_ATTEMPTS: usize = 6;
const LOCK_PAUSE: Duration = Duration::from_millis(50);

// A transaction that waits for the row of a run must then see its new state.
pub(crate) const READ_COMMITTED: &str = "BEGIN ISOLATION LEVEL READ COMMITTED";

/// What a new run stores at its start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRun {
    /// The complete settings as a JSON object, with all defaults filled in.
    ///
    /// The result must have the policies of the list `policies` in the conditions of
    /// the list `condition_matrix`, in their order and with the same values of
    /// `name`. Without a matrix, the only condition is the stored data.
    pub settings: Value,
    /// Number of policies multiplied by the conditions and the trials.
    pub trials_total: u32,
    /// Number of schedules of all cases and trials, if each trial uses all extra days.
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
    conditions: Vec<String>,
    trials_total: u32,
    calculation_started: Option<Instant>,
    pub(crate) storage_delay: Duration,
}

/// What a run knows about its start data before the first trial.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StartFacts {
    /// Facts about the data that do not prevent the run.
    pub warnings: Vec<String>,
    /// Checksums of the data by part.
    pub start_data: Option<Value>,
}

impl From<Vec<String>> for StartFacts {
    fn from(warnings: Vec<String>) -> Self {
        Self {
            warnings,
            start_data: None,
        }
    }
}

/// The end of a run that its own session stores.
enum End<'a> {
    Completed(&'a store::Rows<'a>, Option<Decimal>),
    Stored(&'a [String], Option<Decimal>),
    Failed(&'a str),
    Canceled,
}

/// Numbers of finished trials and replans. A replan is a schedule, with or without an MRP run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    /// Finished pairs of case and trial, and those that a failed case does not need.
    pub trials: u32,
    /// Finished replans of all threads, and those that nobody needs any more.
    pub replans: u32,
    /// The part of `replans` that nobody calculated. The speed of the run leaves it out.
    pub skipped_replans: u32,
    /// The calculated part of `replans` that was only a schedule, without an MRP run. The
    /// speed of the run counts each of them as 0.4 units.
    pub only_schedules: u32,
    /// Units that the open trials probably still make. A unit is an MRP run with its
    /// schedule, and a schedule alone is 0.4 units. Absent if nobody knows it.
    pub open_replans: Option<u32>,
}

impl RunHandle {
    /// Returns the ID of the run.
    pub fn run_id(&self) -> Uuid {
        self.run_id
    }

    /// Stores the counters, the speed and the time, and checks that the run still owns its row.
    ///
    /// Returns whether somebody asked to [cancel](crate::cancel_run) the run. It must
    /// then stop, because nobody can store its results any more.
    /// Counters above the totals are stored as the totals.
    ///
    /// # Errors
    ///
    /// Each failure is a [lost run](Error::is_run_lost). The run must stop.
    pub async fn save_progress(&mut self, done: Counters) -> Result<bool, Error> {
        let seconds = self.seconds_per_replan(done);
        let update = sqlx::query_scalar(
            "UPDATE sim_run SET trials_done = least($2, trials_total),
                    replans_done = least($3, replans_total), seconds_per_replan = $4,
                    open_replans = $5, heartbeat_at = now()
             WHERE id = $1 AND status = 'running'
             RETURNING cancel_requested_at IS NOT NULL",
        )
        .bind(self.run_id)
        .bind(i64::from(done.trials))
        .bind(i64::from(done.replans))
        .bind(seconds)
        .bind(done.open_replans.map(i64::from));
        self.update(update).await
    }

    /// Stores the facts about the start data and the begin of the calculation.
    ///
    /// Returns whether somebody asked to cancel the run, as [Self::save_progress].
    ///
    /// # Errors
    ///
    /// Each failure is a [lost run](Error::is_run_lost). The run must stop.
    pub async fn start_calculation(&mut self, facts: &StartFacts) -> Result<bool, Error> {
        self.calculation_started = Some(Instant::now());
        let update = sqlx::query_scalar(
            "UPDATE sim_run SET warnings = $2::text::jsonb, start_data = $3::text::jsonb,
                    calculation_started_at = now(), heartbeat_at = now()
             WHERE id = $1 AND status = 'running'
             RETURNING cancel_requested_at IS NOT NULL",
        )
        .bind(self.run_id)
        .bind(json!(facts.warnings).to_string())
        .bind(facts.start_data.as_ref().map(Value::to_string));
        self.update(update).await
    }

    async fn update(
        &mut self,
        update: QueryScalar<'_, Postgres, bool, PgArguments>,
    ) -> Result<bool, Error> {
        update
            .fetch_optional(&mut self.session)
            .await
            .map_err(|source| error::session_lost(self.run_id, source))?
            .ok_or_else(|| error::run_ended(self.run_id))
    }

    /// Stores all results and the status completed in one transaction.
    ///
    /// The lock is free after a successful return. After an error the caller
    /// can store the failure with [Self::fail].
    ///
    /// # Errors
    ///
    /// Returns [a canceled run](Error::is_run_canceled) if somebody asked to cancel
    /// the run before this call. The run then has the status canceled and no
    /// results, and the lock is free.
    /// Rejects an [invalid result](Error::is_invalid_result) and a
    /// [lost run](Error::is_run_lost). A result is also invalid if the names of its
    /// policies and conditions or its number of trials differ from the start of the
    /// run. A failed case has only its message, which gets business numbers here.
    /// Database errors roll back all rows. After a lost connection during the
    /// commit, the error is a [database error](Error::is_database) and the
    /// stored status decides whether the run is completed.
    pub async fn finish(&mut self, result: &SimulationResult, done: Counters) -> Result<(), Error> {
        let seconds = self.seconds_per_replan(done);
        self.check_extent(result)?;
        let mut messages = BTreeMap::new();
        for case in &result.cases {
            if let Err(message) = &case.outcome {
                messages.insert(case.case, self.readable(message).await);
            }
        }
        let rows = store::rows(self.run_id, result, &messages)?;
        self.end(End::Completed(&rows, seconds), done).await
    }

    pub(crate) async fn publish(
        &mut self,
        warnings: &[String],
        done: Counters,
    ) -> Result<(), Error> {
        self.end(End::Stored(warnings, self.seconds_per_replan(done)), done)
            .await
    }

    // The threads work at the same time, so this is not the time of one unit.
    fn seconds_per_replan(&self, done: Counters) -> Option<Decimal> {
        let micros = self
            .calculation_started?
            .elapsed()
            .saturating_sub(self.storage_delay)
            .as_micros();
        let seconds = Decimal::from_i128_with_scale(i128::try_from(micros).ok()?, 6);
        let made = done.replans.saturating_sub(done.skipped_replans);
        let mrp_runs = made.saturating_sub(done.only_schedules);
        let each = seconds.checked_div(units(made.into(), mrp_runs.into()))?;
        // The column needs a number above zero.
        Some(each.round_dp(9).max(Decimal::new(1, 9)))
    }

    /// Replaces the keys in the text of a failure by business numbers.
    ///
    /// It also replaces the null character, which PostgreSQL cannot store.
    pub(crate) async fn readable(&mut self, text: &str) -> String {
        message::readable(&mut self.session, &without_null(text)).await
    }

    /// Stores the failure without results and releases the lock.
    ///
    /// # Errors
    ///
    /// Returns [a canceled run](Error::is_run_canceled) if somebody asked to cancel
    /// the run before this call. The run then has the status canceled without the message.
    /// Rejects a [lost run](Error::is_run_lost) and propagates database errors.
    pub async fn fail(&mut self, message: &str, done: Counters) -> Result<(), Error> {
        let message = without_null(message);
        self.end(End::Failed(&message), done).await
    }

    /// Stores the status canceled after a request and returns it as an error.
    ///
    /// The error is [a canceled run](Error::is_run_canceled) if the end is stored.
    pub(crate) async fn cancel(&mut self, done: Counters) -> Error {
        let end = self.end(End::Canceled, done).await;
        end.err()
            .unwrap_or_else(|| error::run_canceled(self.run_id))
    }

    async fn end(&mut self, end: End<'_>, done: Counters) -> Result<(), Error> {
        let run_id = self.run_id;
        let write_failed = |source| error::write_failed(run_id, source);
        let (mut tx, cancel_requested) = lock_running(&mut self.session, run_id).await?;
        // Somebody already has the answer that the run is canceled.
        let end = if cancel_requested { End::Canceled } else { end };
        let (status, message, seconds) = match end {
            End::Completed(rows, seconds) => {
                rows.insert(&mut tx).await.map_err(write_failed)?;
                (RunStatus::Completed, None, seconds)
            }
            End::Stored(warnings, seconds) => {
                store::add_warnings(&mut tx, run_id, warnings)
                    .await
                    .map_err(write_failed)?;
                (RunStatus::Completed, None, seconds)
            }
            End::Failed(message) => (RunStatus::Failed, Some(message), None),
            End::Canceled => (RunStatus::Canceled, None, None),
        };
        sqlx::query(
            "UPDATE sim_run SET status = $4, error_message = $5, completed_at = now(),
                    heartbeat_at = now(), seconds_per_replan = $6, open_replans = NULL,
                    trials_done = least($2, trials_total),
                    replans_done = least($3, replans_total)
             WHERE id = $1 RETURNING id",
        )
        .bind(run_id)
        .bind(i64::from(done.trials))
        .bind(i64::from(done.replans))
        .bind(status)
        .bind(message)
        .bind(seconds)
        .fetch_one(&mut *tx)
        .await
        .map_err(write_failed)?;
        tx.commit().await?;
        release_lock(&mut self.session).await;
        if status == RunStatus::Canceled {
            return Err(error::run_canceled(run_id));
        }
        Ok(())
    }

    // The names of a stored run come from the settings and from the results.
    fn check_extent(&self, result: &SimulationResult) -> Result<(), Error> {
        let found = result
            .cases
            .iter()
            .map(|case| (&case.policy, &case.condition));
        let policies = self.policies.iter();
        let expected = policies.flat_map(|policy| self.conditions.iter().map(move |c| (policy, c)));
        if !found.clone().eq(expected.clone()) {
            return Err(error::other_extent(format!(
                "policies and conditions {:?}, but the run has {:?}",
                found.collect::<Vec<_>>(),
                expected.collect::<Vec<_>>()
            )));
        }
        let total = usize::try_from(self.trials_total).unwrap_or(usize::MAX);
        let cases = result.cases.iter().filter(|case| case.outcome.is_ok());
        for case in cases {
            let trials = case.trials().len();
            if trials.checked_mul(result.cases.len()) != Some(total) {
                return Err(error::other_extent(format!(
                    "{trials} trials for policy {:?}, but the run has {total} for {} cases",
                    case.policy,
                    result.cases.len()
                )));
            }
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
    let mut faults = Vec::new();
    if !new.settings.is_object() {
        faults.push(SettingFault::new("settings", "is not a JSON object"));
    }
    // Library callers can supply a complete document without parsing a request.
    for (index, policy) in new.settings["policies"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if policy["priority_policy"] == "priority_due_date" {
            faults.push(SettingFault::new(format!("policies[{index}].priority_policy"), "priority_due_date is only available in stored runs. Choose due_date, critical_ratio or latest_start."));
        }
    }
    if new.trials_total == 0 || i32::try_from(new.trials_total).is_err() {
        faults.push(SettingFault::new(
            "trials_total",
            "must be from 1 to 2147483647",
        ));
    }
    if new.replans_total == 0 {
        faults.push(SettingFault::new("replans_total", "must be at least 1"));
    }
    faults.extend(sim_core::settings::work_fault(new.replans_total.into()));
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

    let mut tx = conn.begin_with(READ_COMMITTED).await?;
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
            Some("22P05") => error::invalid_settings(vec![SettingFault::new(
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
        conditions: record::conditions(&new.settings)
            .into_iter()
            .map(|condition| condition.name)
            .collect(),
        trials_total: new.trials_total,
        calculation_started: None,
        storage_delay: Duration::ZERO,
    })
}

/// Marks each running run as failed if no session holds the simulation lock.
///
/// If somebody asked to cancel such a run, it becomes canceled in place of failed.
/// Returns the IDs of the marked runs. A run whose lock is held stays as it
/// is, also if another process owns it. Then the call takes a quarter of a
/// second, because PostgreSQL frees the lock of a lost session with a delay.
/// Call this at the start of a service. [admit] does the same work itself.
///
/// # Errors
///
/// Returns an error for a database failure.
pub async fn fail_lost_runs(pool: &PgPool) -> Result<Vec<Uuid>, Error> {
    let lost = end_lost_runs(pool).await?;
    Ok(lost.into_iter().map(|(id, _)| id).collect())
}

/// Does the work of [fail_lost_runs] and returns the new status of each run too.
pub(crate) async fn end_lost_runs(pool: &PgPool) -> Result<Vec<(Uuid, RunStatus)>, Error> {
    let mut tx = pool.begin_with(READ_COMMITTED).await?;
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

pub(crate) fn without_null(text: &str) -> String {
    text.replace('\0', "\u{fffd}")
}

async fn try_lock(session: &mut PgConnection) -> Result<bool, Error> {
    let acquired = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(SIMULATION_LOCK)
        .fetch_one(session)
        .await?;
    Ok(acquired)
}

// Only the session that owns the lock may call this. No other run is then alive.
async fn mark_lost_runs(db: &mut PgConnection) -> Result<Vec<(Uuid, RunStatus)>, Error> {
    // Wait for an in-flight case before the cleanup statement takes its snapshot.
    sqlx::query("SELECT id FROM sim_run WHERE status='running' ORDER BY id FOR UPDATE")
        .fetch_all(&mut *db)
        .await?;
    let lost = sqlx::query_as(
        "UPDATE sim_run SET completed_at = now(),
                seconds_per_replan = NULL, open_replans = NULL,
                status = CASE WHEN cancel_requested_at IS NULL THEN 'failed' ELSE 'canceled' END,
                error_message = CASE WHEN cancel_requested_at IS NULL
                                     THEN 'The simulation lost its database session' END
         WHERE status = 'running' RETURNING id, status",
    )
    .fetch_all(db)
    .await?;
    Ok(lost)
}

// A run can lose its session or its row between two progress updates.
// The row lock also delays a concurrent cancel or delete until the commit.
// The second value tells whether somebody asked to cancel the run before the lock.
async fn lock_running(
    session: &mut PgConnection,
    run_id: Uuid,
) -> Result<(Transaction<'_, Postgres>, bool), Error> {
    let lost = |source| error::session_lost(run_id, source);
    let mut tx = session.begin_with(READ_COMMITTED).await.map_err(lost)?;
    let row: Option<(RunStatus, bool)> = sqlx::query_as(
        "SELECT status, cancel_requested_at IS NOT NULL FROM sim_run WHERE id = $1 FOR UPDATE",
    )
    .bind(run_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(lost)?;
    match row {
        Some((RunStatus::Running, cancel_requested)) => Ok((tx, cancel_requested)),
        _ => Err(error::run_ended(run_id)),
    }
}

async fn release_lock(session: &mut PgConnection) {
    // The end state is committed. A lost session has no lock either.
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(SIMULATION_LOCK)
        .execute(session)
        .await;
}
