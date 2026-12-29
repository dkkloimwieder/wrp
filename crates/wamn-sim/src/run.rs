//! One simulation from the start data to the stored results.

use std::any::Any;
use std::fmt::Display;
use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::Poll;
use std::time::{Duration, Instant};

use sim_core::result::SimulationResult;
use sim_core::settings::RunSettings;
use tokio::sync::RwLock;
use tokio::task::spawn_blocking;
use tokio::time::sleep;

use crate::remaining::Remaining;
use crate::{Counters, Error, RunHandle, StartFacts, error};

pub(crate) const PROGRESS_INTERVAL: Duration = Duration::from_secs(2);

/// Counters that the threads of a simulation share with the database session.
#[derive(Debug, Default)]
pub struct Progress {
    idle: Mutex<Idle>,
    trials: AtomicU32,
    replans: AtomicU32,
    skipped: AtomicU32,
    stopped: AtomicBool,
    // Replans of one trial of each policy that the start data does not allow.
    impossible: OnceLock<Vec<u64>>,
    // Absent until the start data is complete.
    remaining: Mutex<Option<Remaining>>,
    // Each step of the start data holds it for reading.
    steps: Arc<RwLock<()>>,
}

// Only time with no calculating worker counts as storage delay.
#[derive(Debug, Default)]
struct Idle {
    workers: usize,
    since: Option<Instant>,
    total: Duration,
}

impl Progress {
    pub(crate) fn worker_active(&self, active: bool) {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        if active {
            if let Some(start) = idle.since.take() {
                idle.total += start.elapsed();
            }
            idle.workers += 1;
        } else {
            idle.workers -= 1;
            if idle.workers == 0 {
                idle.since = Some(Instant::now());
            }
        }
    }

    fn idle_time(&self) -> Duration {
        let idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        idle.total + idle.since.map_or(Duration::ZERO, |t| t.elapsed())
    }

    /// Counts one finished replan.
    pub fn add_replan(&self) {
        self.replans.fetch_add(1, Ordering::Relaxed);
    }

    /// Sets the settings of the calculation, and the number of replans of each policy that
    /// no trial can make.
    pub(crate) fn set_extent(&self, settings: &RunSettings, impossible: Vec<u64>) {
        // The start data comes once in a run.
        self.impossible.get_or_init(|| impossible);
        *self.remaining() = Some(Remaining::new(settings));
    }

    // A panic of a thread ends the run, so nobody reads a wrong number.
    fn remaining(&self) -> MutexGuard<'_, Option<Remaining>> {
        let remaining = self.remaining.lock();
        remaining.unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes the number of replans that the run still makes.
    pub(crate) fn update_remaining(&self, change: impl FnOnce(&mut Remaining)) {
        if let Some(remaining) = &mut *self.remaining() {
            change(remaining);
        }
    }

    /// Returns the replans that no trial of a policy can make.
    pub(crate) fn impossible(&self, policy: usize) -> u64 {
        let replans = self.impossible.get().and_then(|all| all.get(policy));
        replans.copied().unwrap_or(0)
    }

    /// Counts one finished pair of case and trial.
    pub fn add_trial(&self) {
        self.trials.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts replans that nobody calculates, so that the counter reaches the total.
    ///
    /// They have no part in the speed of the run.
    pub fn skip_replans(&self, replans: u64) {
        let replans = u32::try_from(replans).unwrap_or(u32::MAX);
        self.replans.fetch_add(replans, Ordering::Relaxed);
        self.skipped.fetch_add(replans, Ordering::Relaxed);
    }

    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }

    /// Returns whether the calculation must stop, because nobody can store its result.
    ///
    /// Each thread asks before each replan.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Runs a long step of the start data outside the threads of the database sessions.
    ///
    /// If the future is dropped, the step still goes on. So a long step asks
    /// [Self::is_stopped] and then returns anything, because nobody gets its result.
    /// A canceled run waits for the end of the step.
    ///
    /// # Errors
    ///
    /// Returns an error if the runtime ends before the step.
    pub async fn blocking<T: Send + 'static>(
        self: &Arc<Self>,
        step: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> Result<T, Error> {
        let shared = Arc::clone(self);
        let working = Arc::clone(&self.steps).read_owned().await;
        let step = spawn_blocking(move || {
            let _working = working;
            step(&shared)
        });
        match step.await {
            Ok(result) => Ok(result),
            Err(error) => match error.try_into_panic() {
                Ok(panic) => resume_unwind(panic),
                Err(error) => Err(error::task(&error)),
            },
        }
    }

    /// Waits for the steps of the start data that still work.
    async fn steps_done(&self) {
        drop(self.steps.write().await);
    }

    /// Returns the present numbers.
    #[must_use]
    pub fn counters(&self) -> Counters {
        // This comes first and a thread counts its trial first. So 0 open replans mean
        // that all trials are in the other counter.
        let remaining = self.remaining();
        let open = remaining.as_ref().map(Remaining::replans);
        let only_schedules = remaining.as_ref().map_or(0, Remaining::only_schedules);
        drop(remaining);
        Counters {
            only_schedules,
            open_replans: open.map(|open| u32::try_from(open).unwrap_or(u32::MAX)),
            trials: self.trials.load(Ordering::Relaxed),
            replans: self.replans.load(Ordering::Relaxed),
            skipped_replans: self.skipped.load(Ordering::Relaxed),
        }
    }
}

/// Stops the work of a [Progress] at the end or the drop of a future.
///
/// A thread cannot be stopped from outside.
pub(crate) struct StopOnDrop(pub(crate) Arc<Progress>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Reads the start data, calculates the results and stores them.
///
/// `start` reads the start data and checks it. Its second value has the [StartFacts]
/// about this data, or only its warnings. The run stores them at once. `calculate` then runs on a
/// blocking thread. It counts its work in [Progress] and returns early if
/// [Progress::is_stopped] is true. The session of the run writes the counters
/// every two seconds. If this fails, the run is lost and the calculation stops.
///
/// `start` must use [Progress::blocking] for each step on a thread.
///
/// The same session sees a request to [cancel](crate::cancel_run) the run. It then drops the
/// future of `start` and waits for its last step, or waits until `calculate` has returned.
/// Its signs of life go on during this time. After that the run is stored as canceled with
/// its counters, and the next run can start.
///
/// An error or a panic of `start` or `calculate` is stored as the message of the
/// failed run. Its first line is the complete text, with business numbers in
/// place of the keys of the database. A stack can follow.
///
/// # Errors
///
/// Returns [a failed run](Error::is_run_failed) if `start` or `calculate`
/// fails, [a canceled run](Error::is_run_canceled), [a lost run](Error::is_run_lost),
/// or an error of [RunHandle::finish].
pub async fn execute<T, F, E, S>(
    run: RunHandle,
    start: impl FnOnce(Arc<Progress>) -> S,
    calculate: impl FnOnce(T, &Progress) -> Result<SimulationResult, E> + Send + 'static,
) -> Result<(), Error>
where
    T: Send + 'static,
    E: Display + Send + 'static,
    F: Into<StartFacts>,
    S: Future<Output = Result<(T, F), E>>,
{
    execute_every(PROGRESS_INTERVAL, run, start, calculate).await
}

/// Does the work of [execute] with another time between two progress updates.
///
/// # Errors
///
/// Returns the errors of [execute].
pub async fn execute_every<T, F, E, S>(
    interval: Duration,
    run: RunHandle,
    start: impl FnOnce(Arc<Progress>) -> S,
    calculate: impl FnOnce(T, &Progress) -> Result<SimulationResult, E> + Send + 'static,
) -> Result<(), Error>
where
    T: Send + 'static,
    E: Display + Send + 'static,
    F: Into<StartFacts>,
    S: Future<Output = Result<(T, F), E>>,
{
    drive(interval, run, start, move |data, progress| {
        calculate(data, progress).map(|result| Completion::Whole(Box::new(result)))
    })
    .await
}

pub(crate) enum Completion {
    Whole(Box<SimulationResult>),
    Stored(Vec<String>, Vec<String>),
}

pub(crate) async fn drive<T, F, E, S>(
    interval: Duration,
    mut run: RunHandle,
    start: impl FnOnce(Arc<Progress>) -> S,
    calculate: impl FnOnce(T, &Progress) -> Result<Completion, E> + Send + 'static,
) -> Result<(), Error>
where
    T: Send + 'static,
    E: Display + Send + 'static,
    F: Into<StartFacts>,
    S: Future<Output = Result<(T, F), E>>,
{
    let progress = Arc::new(Progress::default());
    let _stop = StopOnDrop(Arc::clone(&progress));
    let start = start(Arc::clone(&progress));
    let start = async { caught(start).await?.map_err(|error| error.to_string()) };
    let Some(start) = alive(interval, &mut run, &progress, start).await? else {
        // The next run needs the memory and the processors of this one, so the lock
        // stays until the last thread has stopped.
        progress.stop();
        while alive(interval, &mut run, &progress, progress.steps_done())
            .await?
            .is_none()
        {}
        return Err(run.cancel(progress.counters()).await);
    };
    let result = match start {
        Ok((data, facts)) => {
            if run.start_calculation(&facts.into()).await? {
                return Err(run.cancel(progress.counters()).await);
            }
            let shared = Arc::clone(&progress);
            let mut work = spawn_blocking(move || calculate(data, &shared));
            match alive(interval, &mut run, &progress, &mut work).await? {
                Some(Ok(result)) => result.map_err(|error| error.to_string()),
                Some(Err(error)) => Err(match error.try_into_panic() {
                    Ok(panic) => panic_message(&*panic),
                    Err(error) => error.to_string(),
                }),
                None => {
                    progress.stop();
                    while alive(interval, &mut run, &progress, &mut work)
                        .await?
                        .is_none()
                    {}
                    return Err(run.cancel(progress.counters()).await);
                }
            }
        }
        Err(message) => Err(message),
    };

    let (message, error) = match result {
        Ok(mut result) => {
            let warnings = match &mut result {
                Completion::Whole(result) => &mut result.warnings,
                Completion::Stored(warnings, _) => warnings,
            };
            for warning in warnings {
                *warning = run.readable(warning).await;
            }
            let done = progress.counters();
            run.storage_delay = progress.idle_time();
            let published = match result {
                Completion::Whole(result) => run.finish(&result, done).await,
                Completion::Stored(mut warnings, open) => {
                    warnings.extend(open);
                    run.publish(&warnings, done).await
                }
            };
            match published {
                Ok(()) => return Ok(()),
                Err(error) if error.is_run_canceled() => return Err(error),
                Err(error) => (run.readable(&error.to_string()).await, error),
            }
        }
        Err(message) => {
            let message = run.readable(&message).await;
            (message.clone(), error::run_failed(run.run_id(), message))
        }
    };
    if !error.is_run_lost() {
        // A database failure can also prevent storing the first error.
        if let Err(end) = run.fail(&message, progress.counters()).await
            && end.is_run_canceled()
        {
            return Err(end);
        }
    }
    Err(error)
}

/// Waits for the work while the session of the run writes the progress.
///
/// Returns nothing after a request to cancel the run. The work can then still go on. If it
/// does, each further call returns nothing after one interval.
async fn alive<T>(
    interval: Duration,
    run: &mut RunHandle,
    progress: &Progress,
    work: impl Future<Output = T>,
) -> Result<Option<T>, Error> {
    let mut work = pin!(work);
    loop {
        tokio::select! {
            result = &mut work => return Ok(Some(result)),
            () = sleep(interval) => {
                run.storage_delay=progress.idle_time();
                if run.save_progress(progress.counters()).await? {
                    return Ok(None);
                }
            }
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
