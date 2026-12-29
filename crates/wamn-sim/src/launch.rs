//! Start of a simulation: complete settings, first checks, admission.

use serde_json::Value;
use sim_core::settings::{RunSettings, SettingFault};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::control::end_lost_runs;
use crate::settings::{Prepared, complete, document};
use crate::start_read::StartRead;
use crate::{
    CompleteSettings, Error, NewRun, RunHandle, RunStatus, SimulationSettings, admit, engine,
    error, given, problems, read_record,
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

    /// Returns the settings that the run uses.
    pub fn settings(&self) -> &CompleteSettings {
        &self.settings
    }

    /// Calculates the run and stores its results or its failure.
    ///
    /// `warned` gets the warnings of the start data as soon as they are known. The
    /// run stores them too.
    ///
    /// If the run could not store its end, another session marks it as failed.
    /// The returned error is then the only place with the reason.
    ///
    /// Any process can [cancel](crate::cancel_run) the run. This call then returns after a
    /// few seconds.
    ///
    /// # Errors
    ///
    /// Returns [a failed run](Error::is_run_failed), [a canceled run](Error::is_run_canceled),
    /// [a lost run](Error::is_run_lost) or an error of [RunHandle::finish].
    pub async fn complete(self, warned: impl FnOnce(&[String])) -> Result<(), Error> {
        let id = self.run_id();
        let pool = self.pool;
        let simulate = Box::pin(engine::simulate(self.run, &pool, &self.settings, warned));
        let Err(error) = simulate.await else {
            return Ok(());
        };
        if error.is_run_canceled() {
            return Err(error);
        }
        // A failed calculation can lose its session too, so the error does not tell.
        // The next start of a run or a service tries again.
        let lost = end_lost_runs(&pool).await.unwrap_or_default();
        let status = match lost.iter().find(|(lost, _)| *lost == id) {
            Some((_, status)) => Some(*status),
            // A cancel ends a run without its session at once.
            None => read_record(&pool, id).await.ok().map(|run| run.status),
        };
        if status == Some(RunStatus::Canceled) {
            return Err(error::run_canceled(id));
        }
        Err(error)
    }
}

/// Checks the start data, takes the lock and stores the new run.
///
/// The defaults and the checks come from one state of the database. The checks
/// are those that need only a count. The calculation repeats them with all
/// others in its own transaction, because the data can change until then.
///
/// If the settings name no warm-up, this also reads the item data for its length.
///
/// # Errors
///
/// Returns [invalid settings](Error::is_invalid_settings) for a forecast
/// scenario without a forecast and for generated orders that the
/// catalog cannot give, [unsupported data](Error::is_unsupported_data)
/// and [a run in progress](Error::is_run_in_progress). None of them stores a run.
pub async fn start_run(pool: &PgPool, settings: SimulationSettings) -> Result<StartedRun, Error> {
    settings.check_written()?;
    start_counted(pool, settings).await
}

pub(crate) async fn start_counted(
    pool: &PgPool,
    settings: SimulationSettings,
) -> Result<StartedRun, Error> {
    let (read, mut prepared) = prepare(pool, settings).await?;
    let mut tx = read.tx;
    let timezone = prepared.settings.timezone.clone();
    let problems = problems::counted(&mut tx, &prepared.settings.run, &timezone).await?;
    if !problems.is_empty() {
        return Err(error::unsupported_data(problems));
    }
    let known = prepared.fill_warm_up(&mut tx).await?;
    // The calculation draws the same orders again. A wrong setting then never gives a failed run.
    let drawn = given::orders(&mut tx, &prepared.settings.run, &timezone, known).await;
    if let Err(error) = drawn {
        // The calculation repeats an error of MRP about the catalog, and its failed run has
        // the text for the user, as with live orders.
        if error.is_unsupported_data() || !error.is_of_data() {
            return Err(error);
        }
    }
    tx.commit().await?;
    let settings = prepared.settings;

    let new = new_run(&settings, document(&settings)?);
    Ok(StartedRun {
        run: admit(pool, &new).await?,
        pool: pool.clone(),
        settings,
    })
}

/// Fills in the defaults, makes the entries of `vary` and checks the names of the forecasts
/// and of the site.
///
/// The warm-up can still be open.
pub(crate) async fn prepare(
    pool: &PgPool,
    settings: SimulationSettings,
) -> Result<(StartRead, Prepared), Error> {
    let (mut read, mut prepared) = complete(pool, settings).await?;
    let db = &mut *read.tx;
    prepared.settings.data_sets.clone_from(&read.sets);
    let mut faults = unknown_scenarios(db, &prepared.settings.run).await?;
    faults.extend(unknown_centers(db, &prepared.settings.run).await?);
    faults.extend(given::site_fault(db, &prepared.settings.run).await?);
    if faults.is_empty() {
        Ok((read, prepared))
    } else {
        Err(error::invalid_settings(
            prepared.origins.rename_all(&faults),
        ))
    }
}

// Validation checks the full schedule count before either counter narrows.
fn new_run(settings: &CompleteSettings, document: Value) -> NewRun {
    let run = &settings.run;
    let Ok(cases) = u32::try_from(run.cases()) else {
        unreachable!("validated case count fits u32")
    };
    let replans = run.replans().and_then(|count| u32::try_from(count).ok());
    let Some(replans_total) = replans else {
        unreachable!("validated schedule count fits u32")
    };
    NewRun {
        settings: document,
        trials_total: cases * run.trials,
        replans_total,
    }
}

async fn unknown_centers(
    db: &mut PgConnection,
    settings: &RunSettings,
) -> Result<Vec<SettingFault>, Error> {
    let mut faults = Vec::new();
    for (policy, row) in settings.policies.iter().enumerate() {
        for (index, entry) in row.extra_hours.iter().enumerate() {
            let known: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT FROM work_center w JOIN location s ON s.id = w.site_location_id
                     WHERE w.number = $1 AND s.number = $2)",
            )
            .bind(&entry.work_center)
            .bind(&entry.site)
            .fetch_one(&mut *db)
            .await?;
            if !known {
                let field = format!("policies[{policy}].extra_hours[{index}].work_center");
                let message = "names no work center of this site";
                faults.push(SettingFault::new(field, message));
            }
        }
    }
    Ok(faults)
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
        .map(|position| {
            let field = format!("policies[{}].forecast_scenario", position - 1);
            SettingFault::new(field, "names a scenario without a forecast")
        })
        .collect())
}
