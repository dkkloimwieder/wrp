//! One simulation from the start data to the stored results.

use std::fmt::Display;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use sim_core::result::SimulationResult;
use tokio::task::{JoinError, spawn_blocking};
use tokio::time::sleep;

use crate::{Counters, Error, RunHandle, error};

const PROGRESS_INTERVAL: Duration = Duration::from_secs(2);

/// Counters that the threads of a simulation share with the database session.
#[derive(Debug, Default)]
pub struct Progress {
    trials: AtomicU32,
    replans: AtomicU32,
    stopped: AtomicBool,
}

impl Progress {
    /// Counts one finished replan.
    pub fn add_replan(&self) {
        self.replans.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts one finished pair of policy and trial.
    pub fn add_trial(&self) {
        self.trials.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns whether the calculation must stop, because nobody can store its result.
    ///
    /// Each thread asks before each replan.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Returns the present numbers.
    #[must_use]
    pub fn counters(&self) -> Counters {
        Counters {
            trials: self.trials.load(Ordering::Relaxed),
            replans: self.replans.load(Ordering::Relaxed),
        }
    }
}

// A thread cannot be stopped from outside. This also covers a dropped future.
struct StopOnDrop(Arc<Progress>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stopped.store(true, Ordering::Relaxed);
    }
}

/// Reads the start data, calculates the results and stores them.
///
/// `start` reads the start data and checks it. `calculate` then runs on a
/// blocking thread. It counts its work in [Progress] and returns early if
/// [Progress::is_stopped] is true. The session of the run writes the counters
/// every two seconds. If this fails, the run is lost and the calculation stops.
///
/// An error of `start` or `calculate` is stored as the message of the failed run.
///
/// # Errors
///
/// Returns [a failed run](Error::is_run_failed) if `start` or `calculate`
/// fails, [a lost run](Error::is_run_lost), or an error of [RunHandle::finish].
pub async fn execute<T, E>(
    run: RunHandle,
    start: impl Future<Output = Result<T, E>>,
    calculate: impl FnOnce(T, &Progress) -> Result<SimulationResult, E> + Send + 'static,
) -> Result<(), Error>
where
    T: Send + 'static,
    E: Display + Send + 'static,
{
    execute_every(PROGRESS_INTERVAL, run, start, calculate).await
}

/// Does the work of [execute] with another time between two progress updates.
///
/// # Errors
///
/// Returns the errors of [execute].
pub async fn execute_every<T, E>(
    interval: Duration,
    mut run: RunHandle,
    start: impl Future<Output = Result<T, E>>,
    calculate: impl FnOnce(T, &Progress) -> Result<SimulationResult, E> + Send + 'static,
) -> Result<(), Error>
where
    T: Send + 'static,
    E: Display + Send + 'static,
{
    let progress = Arc::new(Progress::default());
    let _stop = StopOnDrop(Arc::clone(&progress));
    let shared = Arc::clone(&progress);
    let work = async move {
        let data = start.await.map_err(|error| error.to_string())?;
        match spawn_blocking(move || calculate(data, &shared)).await {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(error) => Err(panic_message(error)),
        }
    };
    let mut work = pin!(work);
    let result = loop {
        tokio::select! {
            result = &mut work => break result,
            () = sleep(interval) => run.save_progress(progress.counters()).await?,
        }
    };

    let (message, error) = match result {
        Ok(result) => match run.finish(&result, progress.counters()).await {
            Ok(()) => return Ok(()),
            Err(error) => (error.to_string(), error),
        },
        Err(message) => (message.clone(), error::run_failed(run.run_id(), message)),
    };
    if !error.is_run_lost() {
        // A database failure can also prevent storing the first error.
        let _ = run.fail(&message, progress.counters()).await;
    }
    Err(error)
}

fn panic_message(error: JoinError) -> String {
    let text = match error.try_into_panic() {
        Ok(panic) => panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned())),
        Err(error) => Some(error.to_string()),
    };
    format!(
        "the calculation stopped with a program error: {}",
        text.unwrap_or_default()
    )
}
