//! The connection of an admitted run to the planners and the factory.

use std::sync::Arc;

use chrono::NaiveDate;
use sim_core::planner::Stage;
use sim_core::runner::{self, RunWatch, TrialId};
use sqlx::PgPool;

use crate::start::start_data_of_run;
use crate::{CompleteSettings, Error, Progress, RunHandle, StartFacts, execute, message};

/// Reads the start data, calculates all trials and stores the end of the run.
///
/// `warned` gets the warnings of the start data before the first trial.
pub(crate) async fn simulate(
    run: RunHandle,
    pool: &PgPool,
    settings: &CompleteSettings,
    warned: impl FnOnce(&[String]),
) -> Result<(), Error> {
    let start = async |progress: Arc<Progress>| {
        let (data, checksums) = start_data_of_run(pool, settings, &progress)
            .await
            .map_err(|error| error.to_string())?;
        warned(&data.warnings);
        let facts = StartFacts {
            warnings: data.warnings.clone(),
            start_data: Some(checksums),
        };
        Ok((data, facts))
    };
    execute(run, start, |data, progress| {
        // Nobody but this data knows the numbers of generated sales lines.
        let named = |text: &str| message::with_lines(text, &data.owners);
        let mut result = runner::run(&data, progress).map_err(|error| named(&error.to_string()))?;
        for case in &mut result.cases {
            if let Err(message) = &mut case.outcome {
                *message = named(message);
            }
        }
        for warning in &mut result.warnings {
            *warning = named(warning);
        }
        Ok::<_, String>(result)
    })
    .await
}

impl RunWatch for Progress {
    fn is_stopped(&self) -> bool {
        Progress::is_stopped(self)
    }

    fn stage(&self, trial: TrialId, _: NaiveDate, stage: Stage<'_>) {
        if matches!(stage, Stage::Factory(_)) {
            self.add_replan();
            self.update_remaining(|remaining| remaining.plan(trial));
        }
    }

    // So the counter only grows and reaches the total with the last trial.
    fn plans_left_out(&self, trial: TrialId, plans: u64) {
        self.skip_replans(plans.saturating_add(self.impossible(trial.case.policy)));
    }

    fn trial_done(&self, trial: TrialId) {
        self.add_trial();
        self.update_remaining(|remaining| remaining.complete(trial));
    }

    fn trial_skipped(&self, trial: TrialId, plans: u64) {
        self.skip_replans(plans.saturating_add(self.impossible(trial.case.policy)));
        self.add_trial();
        self.update_remaining(|remaining| remaining.skip(trial));
    }
}
