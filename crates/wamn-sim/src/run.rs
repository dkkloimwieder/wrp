//! One simulation from the start data to the stored results.

use std::any::Any;
use std::fmt::Display;
use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::task::Poll;
use std::time::Duration;

use sim_core::result::SimulationResult;
use tokio::task::spawn_blocking;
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
/// `start` reads the start data and checks it. Its second value has the warnings
/// about this data, which the run stores at once. `calculate` then runs on a
/// blocking thread. It counts its work in [Progress] and returns early if
/// [Progress::is_stopped] is true. The session of the run writes the counters
/// every two seconds. If this fails, the run is lost and the calculation stops.
///
/// An error or a panic of `start` or `calculate` is stored as the message of the
/// failed run. Its first line is the complete text, with business numbers in
/// place of the keys of the database. A stack can follow.
///
/// # Errors
///
/// Returns [a failed run](Error::is_run_failed) if `start` or `calculate`
/// fails, [a lost run](Error::is_run_lost), or an error of [RunHandle::finish].
pub async fn execute<T, E>(
    run: RunHandle,
    start: impl Future<Output = Result<(T, Vec<String>), E>>,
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
    start: impl Future<Output = Result<(T, Vec<String>), E>>,
    calculate: impl FnOnce(T, &Progress) -> Result<SimulationResult, E> + Send + 'static,
) -> Result<(), Error>
where
    T: Send + 'static,
    E: Display + Send + 'static,
{
    let progress = Arc::new(Progress::default());
    let _stop = StopOnDrop(Arc::clone(&progress));
    let start = async { caught(start).await?.map_err(|error| error.to_string()) };
    let result = match alive(interval, &mut run, &progress, start).await? {
        Ok((data, warnings)) => {
            run.save_warnings(&warnings).await?;
            let shared = Arc::clone(&progress);
            let work = spawn_blocking(move || calculate(data, &shared));
            match alive(interval, &mut run, &progress, work).await? {
                Ok(result) => result.map_err(|error| error.to_string()),
                Err(error) => Err(match error.try_into_panic() {
                    Ok(panic) => panic_message(&*panic),
                    Err(error) => error.to_string(),
                }),
            }
        }
        Err(message) => Err(message),
    };

    let (message, error) = match result {
        Ok(result) => match run.finish(&result, progress.counters()).await {
            Ok(()) => return Ok(()),
            Err(error) => (run.readable(&error.to_string()).await, error),
        },
        Err(message) => {
            let message = run.readable(&message).await;
            (message.clone(), error::run_failed(run.run_id(), message))
        }
    };
    if !error.is_run_lost() {
        // A database failure can also prevent storing the first error.
        let _ = run.fail(&message, progress.counters()).await;
    }
    Err(error)
}

/// Waits for the work while the session of the run writes the progress.
async fn alive<T>(
    interval: Duration,
    run: &mut RunHandle,
    progress: &Progress,
    work: impl Future<Output = T>,
) -> Result<T, Error> {
    let mut work = pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return Ok(result),
            () = sleep(interval) => run.save_progress(progress.counters()).await?,
        }
    }
}

/// Returns the text of a panic of the work as an error.
async fn caught<T>(work: impl Future<Output = T>) -> Result<T, String> {
    let mut work = pin!(work);
    // Nobody uses the work after its panic.
    poll_fn(
        |context| match catch_unwind(AssertUnwindSafe(|| work.as_mut().poll(context))) {
            Ok(state) => state.map(Ok),
            Err(panic) => Poll::Ready(Err(panic_message(&*panic))),
        },
    )
    .await
}

fn panic_message(panic: &(dyn Any + Send)) -> String {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    let text = text.or_else(|| panic.downcast_ref::<&str>().copied());
    format!(
        "the calculation stopped with a program error: {}",
        text.unwrap_or("a panic without a text")
    )
}
