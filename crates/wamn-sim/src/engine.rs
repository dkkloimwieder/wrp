//! The connection of an admitted run to the planners and the factory.

use std::collections::BTreeMap;
use std::sync::{Arc, mpsc};

use chrono::NaiveDate;
use sim_core::input::{Case, StartData};
use sim_core::planner::Stage;
use sim_core::report::case_warnings;
use sim_core::result::{SimulationResult, validate_case};
use sim_core::runner::{self, RunWatch, TrialId};
use sqlx::{Connection, PgPool};
use uuid::Uuid;

use crate::run::{Completion, PROGRESS_INTERVAL, drive};
use crate::start::start_data_of_run;
use crate::{
    CompleteSettings, Error, Progress, RunHandle, StartFacts, control, error, message, store,
};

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
        let (mut data, checksums, recordings) = start_data_of_run(pool, settings, &progress)
            .await
            .map_err(|error| error.to_string())?;
        recordings.warn(&mut data.warnings, data.cases.len());
        warned(&data.warnings);
        let facts = StartFacts {
            warnings: data.warnings.clone(),
            start_data: Some(checksums),
        };
        Ok(((data, recordings), facts))
    };
    let id = run.run_id();
    let writer = pool.clone();
    drive(
        PROGRESS_INTERVAL,
        run,
        start,
        move |(data, recordings), progress| stream(&data, &recordings, progress, &writer, id),
    )
    .await
}

// The calculation already runs on a blocking thread. Keep serialization
// off the runtime thread that sends the signs of life.
fn stream(
    data: &StartData,
    facts: &crate::facts::Facts,
    progress: &Progress,
    pool: &PgPool,
    id: Uuid,
) -> Result<Completion, String> {
    let runtime = tokio::runtime::Handle::current();
    let (send, receive) = mpsc::sync_channel(2);
    let named = |text: &str| message::with_lines(text, &data.owners);
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let result = runtime.block_on(write_cases(pool, id, data, facts, progress, receive));
            if result.is_err() {
                progress.stop();
            }
            result
        });
        let calculated = runner::recorded_cases(data, progress, move |mut result, recorded| {
            for case in &mut result.cases {
                if let Err(message) = &mut case.outcome {
                    *message = named(message);
                }
            }
            for warning in &mut result.warnings {
                *warning = named(warning);
            }
            // Dropping the receiver releases every blocked worker.
            progress.worker_active(false);
            let sent = send.send((result, recorded));
            progress.worker_active(true);
            if sent.is_err() {
                progress.stop();
            }
        });
        let warnings = writer
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            .map_err(|error| error.to_string())?;
        calculated.map_err(|error| named(&error.to_string()))?;
        assert_eq!(
            warnings.len(),
            data.cases.len(),
            "each case must have a stored end"
        );
        let (early, open): (Vec<_>, Vec<_>) = warnings.into_values().unzip();
        Ok(Completion::Stored(
            early.into_iter().flatten().collect(),
            open.into_iter().flatten().collect(),
        ))
    })
}

type Warnings = BTreeMap<Case, (Vec<String>, Vec<String>)>;

async fn write_cases(
    pool: &PgPool,
    id: Uuid,
    data: &StartData,
    facts: &crate::facts::Facts,
    progress: &Progress,
    receive: mpsc::Receiver<(SimulationResult, sim_core::recording::Recordings)>,
) -> Result<Warnings, Error> {
    // Even a pool with one slot can lend a session to cancel during a write.
    let mut db = pool.acquire().await?.detach();
    let mut warnings = Warnings::new();
    let mut first = None;
    let mut missing = 0;
    let mut missing_releases = 0;
    let mut omitted = [0usize; 9];
    for (result, recorded) in receive {
        if progress.is_stopped() {
            break;
        }
        let case = &result.cases[0];
        validate_case(&result, &mut first)?;
        let mut tx = db.begin_with(control::READ_COMMITTED).await?;
        // The end locks this row FOR UPDATE before deleting any cases.
        let cancel: Option<bool> = sqlx::query_scalar(
            "SELECT cancel_requested_at IS NOT NULL FROM sim_run
             WHERE id=$1 AND status='running' FOR KEY SHARE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        match cancel {
            None => return Err(error::run_ended(id)),
            Some(true) => return Err(error::run_canceled(id)),
            Some(false) => {}
        }
        let mut messages = BTreeMap::new();
        if let Err(text) = &case.outcome {
            messages.insert(
                case.case,
                message::readable(&mut tx, &control::without_null(text)).await,
            );
        }
        let rows = store::documents_of(id, &result, &messages, Vec::new())?;
        rows.insert(&mut tx).await?;
        if case.outcome.is_ok() && recorded.sales_releases.is_none() {
            missing_releases += 1;
        }
        if case.outcome.is_ok() && recorded.shared_stops.is_none() {
            missing += 1;
        }
        if case.outcome.is_ok() {
            for (count, missing) in omitted.iter_mut().zip([
                recorded.plans.is_none(),
                recorded.supplies.is_none(),
                recorded.orders.is_none(),
                recorded.periods.is_none(),
                recorded.line_reasons.is_none(),
                recorded.center_days.is_none(),
                recorded.cost_days.is_none(),
                recorded.scrap_days.is_none(),
                recorded.purchases.is_none(),
            ]) {
                *count += usize::from(missing);
            }
        }
        facts.write(&mut tx, id, &result, recorded).await?;
        if case.case.numbers() == (1, 1) {
            facts.mark_shared(&mut tx, id).await?;
        }
        tx.commit().await?;
        let open = case_warnings(&result.cases, data.settings.conditions.len() > 1);
        warnings.insert(case.case, (result.warnings, open));
    }
    if let Some((early, _)) = warnings.values_mut().next() {
        for (count, text) in omitted.into_iter().zip([
            crate::facts::PLANS,
            crate::facts::SUPPLIES,
            crate::facts::ORDERS,
            crate::facts::PERIODS,
            crate::facts::REASONS,
            crate::facts::CENTERS,
            crate::facts::COSTS,
            crate::facts::SCRAP,
            crate::facts::PURCHASES,
        ]) {
            if count > 0 {
                early.push(crate::facts::warning(text, count));
            }
        }
    }
    if missing_releases > 0
        && let Some((early, _)) = warnings.values_mut().next()
    {
        early.push(crate::facts::warning(
            crate::facts::RELEASES,
            missing_releases,
        ));
    }
    if missing > 0
        && let Some((early, _)) = warnings.values_mut().next()
    {
        early.push(crate::facts::warning(crate::facts::SHARED, missing));
    }
    Ok(warnings)
}

impl RunWatch for Progress {
    fn worker(&self, active: bool) {
        self.worker_active(active);
    }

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
