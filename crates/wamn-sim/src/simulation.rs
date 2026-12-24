//! A complete simulation, from the settings to the stored results.

use std::num::NonZeroUsize;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::planner::Stage;
use sim_core::runner::{self, RunWatch, TrialId};
use sim_core::settings::{CombineDays, RunSettings};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{Error, NewRun, Progress, RunHandle, admit, error, execute, start_data};

/// Checked settings with a value in every field.
///
/// The system settings are read only once. A later change has no effect on
/// the run, so its stored settings always describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Simulation {
    settings: RunSettings,
    timezone: String,
}

impl Simulation {
    /// Checks the settings and fills the omitted ones from the system.
    ///
    /// # Errors
    ///
    /// Returns [invalid settings](Error::is_invalid_settings) with
    /// [every fault](Error::setting_faults), or a database error.
    pub async fn prepare(pool: &PgPool, mut settings: RunSettings) -> Result<Self, Error> {
        let processors = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
        let processors = u32::try_from(processors).unwrap_or(u32::MAX);
        settings.validate(processors)?;
        settings.threads.get_or_insert(processors);

        type System = (String, bool, Decimal, i32, Option<i32>);
        let (timezone, plan_capacity, limit_pct, buffer_days, combine_days): System =
            sqlx::query_as(
                "SELECT timezone, plan_capacity, trim_scale(capacity_limit_pct),
                        capacity_buffer_days, combine_days
                 FROM system_setting WHERE singleton_key",
            )
            .fetch_one(pool)
            .await?;
        // The table accepts no negative number of days.
        let days = |days: i32| u32::try_from(days).unwrap_or(0);
        let combine = combine_days.map_or(CombineDays::Item, |n| CombineDays::Days(days(n)));
        for policy in &mut settings.policies {
            policy.plan_capacity.get_or_insert(plan_capacity);
            policy.capacity_limit_pct.get_or_insert(limit_pct);
            policy.capacity_buffer_days.get_or_insert(days(buffer_days));
            policy.combine_days.get_or_insert(combine);
        }
        Ok(Self { settings, timezone })
    }

    /// Returns the complete settings.
    pub fn settings(&self) -> &RunSettings {
        &self.settings
    }

    /// Returns the planning time zone that the run must find at its start.
    pub fn timezone(&self) -> &str {
        &self.timezone
    }

    /// Returns the row that a new run stores.
    ///
    /// The stored settings are those of the run with `timezone`,
    /// `counted_from` and `end_date`.
    ///
    /// # Errors
    ///
    /// Returns an error if the settings cannot be written as JSON.
    pub fn new_run(&self) -> Result<NewRun, Error> {
        let settings = &self.settings;
        let mut stored = serde_json::to_value(settings).map_err(|e| error::task(&e))?;
        if let Value::Object(fields) = &mut stored {
            fields.insert("timezone".into(), json!(self.timezone));
            fields.insert("counted_from".into(), json!(settings.counted_from()));
            fields.insert("end_date".into(), json!(settings.end_date()));
        }
        let policies = u32::try_from(settings.policies.len()).unwrap_or(u32::MAX);
        let replans = settings.replans().and_then(|n| u32::try_from(n).ok());
        Ok(NewRun {
            settings: stored,
            trials_total: settings.trials.saturating_mul(policies),
            // The limits of the settings keep both numbers small.
            replans_total: replans.unwrap_or(u32::MAX),
        })
    }

    /// Reads the start data, runs all trials and stores the results.
    ///
    /// Give the handle of a run that was admitted with [Self::new_run].
    /// Returns the warnings of the start data, for example about the end of
    /// the last source of an item. The run does not store them, so show them.
    ///
    /// # Errors
    ///
    /// Returns the errors of [execute]. The message of a failed run is stored.
    pub async fn execute(self, pool: &PgPool, run: RunHandle) -> Result<Vec<String>, Error> {
        let mut warnings = Vec::new();
        let start = async {
            let data = start_data(pool, &self).await.map_err(|e| e.to_string())?;
            warnings.clone_from(&data.warnings);
            Ok(data)
        };
        execute(run, start, |data, progress| {
            runner::run(&data, progress).map_err(|error| error.to_string())
        })
        .await?;
        Ok(warnings)
    }
}

/// A completed simulation whose results are stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulatedRun {
    /// ID of the stored run.
    pub run_id: Uuid,
    /// Facts about the start data that did not prevent the run.
    pub warnings: Vec<String>,
}

/// Runs a complete simulation and stores its results.
///
/// # Errors
///
/// Returns the errors of [Simulation::prepare], [admit] and [Simulation::execute].
pub async fn simulate(pool: &PgPool, settings: RunSettings) -> Result<SimulatedRun, Error> {
    let simulation = Simulation::prepare(pool, settings).await?;
    let run = admit(pool, &simulation.new_run()?).await?;
    let run_id = run.run_id();
    let warnings = simulation.execute(pool, run).await?;
    Ok(SimulatedRun { run_id, warnings })
}

impl RunWatch for Progress {
    fn is_stopped(&self) -> bool {
        Progress::is_stopped(self)
    }

    fn stage(&self, _: TrialId, _: NaiveDate, stage: Stage<'_>) {
        if matches!(stage, Stage::Factory(_)) {
            self.add_replan();
        }
    }

    fn trial_done(&self, _: TrialId) {
        self.add_trial();
    }
}
