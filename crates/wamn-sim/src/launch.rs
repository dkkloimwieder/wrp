//! Start of a simulation: complete settings, first checks, admission.

use serde_json::Value;
use sim_core::settings::{RunSettings, SettingFault};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::settings::{complete, document};
use crate::{
    CompleteSettings, Error, NewRun, RunHandle, SimulationSettings, admit, engine, error,
    fail_lost_runs, problems,
};

/// An admitted simulation that waits for its calculation.
///
/// Dropping it closes the session of the run. The next start then marks the
/// run as failed.
#[derive(Debug)]
#[must_use = "the run stays without a result until complete() ends"]
pub struct StartedRun {
    run: RunHandle,
    pool: PgPool,
    settings: CompleteSettings,
}

impl StartedRun {
    /// Returns the ID of the run.
    pub fn run_id(&self) -> Uuid {
        self.run.run_id()
    }

    /// Calculates the run and stores its results or its failure.
    ///
    /// `warned` gets the warnings of the start data as soon as they are known. The
    /// run stores them too.
    ///
    /// If the run could not store its end, another session marks it as failed.
    /// The returned error is then the only place with the reason.
    ///
    /// # Errors
    ///
    /// Returns [a failed run](Error::is_run_failed), [a lost run](Error::is_run_lost)
    /// or an error of [RunHandle::finish].
    pub async fn complete(self, warned: impl FnOnce(&[String])) -> Result<(), Error> {
        let pool = self.pool;
        let end = engine::simulate(self.run, &pool, &self.settings, warned).await;
        // A failed calculation can lose its session too, so the error does not tell.
        if end.is_err() {
            // The next start of a run or a service tries again.
            let _ = fail_lost_runs(&pool).await;
        }
        end
    }
}

/// Checks the start data, takes the lock and stores the new run.
///
/// The defaults and the checks come from one state of the database. The checks
/// are those that need only a count. The calculation repeats them with all
/// others in its own transaction, because the data can change until then.
///
/// # Errors
///
/// Returns [invalid settings](Error::is_invalid_settings) for a forecast
/// scenario without a forecast, [unsupported data](Error::is_unsupported_data)
/// and [a run in progress](Error::is_run_in_progress). None of them stores a run.
pub async fn start_run(pool: &PgPool, settings: SimulationSettings) -> Result<StartedRun, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .await?;
    let settings = complete(&mut tx, settings).await?;
    let faults = unknown_scenarios(&mut tx, &settings.run).await?;
    if !faults.is_empty() {
        return Err(error::invalid_settings(faults));
    }
    let problems = problems::counted(&mut tx, settings.run.start_date, &settings.timezone).await?;
    if !problems.is_empty() {
        return Err(error::unsupported_data(problems));
    }
    tx.commit().await?;

    let new = new_run(&settings, document(&settings)?);
    Ok(StartedRun {
        run: admit(pool, &new).await?,
        pool: pool.clone(),
        settings,
    })
}

// Valid settings have at most 182,500,000 replans. Admission refuses a larger number.
fn new_run(settings: &CompleteSettings, document: Value) -> NewRun {
    let run = &settings.run;
    let policies = u32::try_from(run.policies.len()).unwrap_or(u32::MAX);
    let replans = run.replans().and_then(|count| u32::try_from(count).ok());
    NewRun {
        settings: document,
        trials_total: policies.saturating_mul(run.trials),
        replans_total: replans.unwrap_or(u32::MAX),
    }
}

// A name without a forecast is more likely a mistake. Only the default name may have none.
async fn unknown_scenarios(
    db: &mut PgConnection,
    settings: &RunSettings,
) -> Result<Vec<SettingFault>, Error> {
    let names: Vec<&str> = settings
        .policies
        .iter()
        .map(|policy| policy.forecast_scenario.as_str())
        .collect();
    let positions: Vec<i64> = sqlx::query_scalar(
        "SELECT n FROM unnest($1::text[]) WITH ORDINALITY AS p(name, n)
         WHERE name <> 'baseline'
           AND NOT EXISTS (SELECT 1 FROM demand_forecast WHERE scenario = p.name)
         ORDER BY n",
    )
    .bind(names)
    .fetch_all(db)
    .await?;
    Ok(positions
        .into_iter()
        .map(|position| SettingFault {
            field: format!("policies[{}].forecast_scenario", position - 1),
            message: "names a scenario without a forecast".into(),
        })
        .collect())
}
