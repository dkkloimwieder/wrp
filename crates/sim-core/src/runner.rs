//! All policies and trials of a run on several threads.
//!
//! A shared counter gives out the pairs of policy and trial. Each result has
//! its own place, so the number of threads cannot change the answer.

use std::any::Any;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::NaiveDate;

use crate::charts::{ChartPlan, Charts};
use crate::engine::{RandomEvents, TrialPlan, simulate};
use crate::input::StartData;
use crate::ledger::{ItemSums, Ledger, TrialResult};
use crate::planner::{PlanWatch, PolicyPlanner, Stage};
use crate::random::Trial;
use crate::result::{PolicyTrials, SimulationResult, TrialValues};
use crate::settings::RunSettings;
use crate::world::World;
use crate::{SimError, error};

/// One trial of one policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TrialId {
    /// Position of the policy in the settings, from zero.
    pub policy: usize,
    /// Number of the trial, from one.
    pub trial: u32,
}

/// Follows a run. All threads call it.
pub trait RunWatch: Sync {
    /// Whether the run must end, because nobody can store its result.
    ///
    /// Each thread asks before each plan.
    fn is_stopped(&self) -> bool {
        false
    }

    /// Sees the begin of each step of a replan.
    #[expect(unused_variables, reason = "the names explain the empty default")]
    fn stage(&self, trial: TrialId, date: NaiveDate, stage: Stage<'_>) {}

    /// Sees the end of a trial.
    #[expect(unused_variables, reason = "the names explain the empty default")]
    fn trial_done(&self, trial: TrialId) {}
}

/// A watch that never stops the run and looks at nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoRunWatch;

impl RunWatch for NoRunWatch {}

/// Runs every trial of every policy and returns their results.
///
/// Uses the threads of the settings, or one for each processor. Without a
/// fault, the answer depends only on the start data.
///
/// # Errors
///
/// After a failure no new trial starts. Trials before the failed one still end,
/// so the answer is always the failure of the first policy and trial. It
/// names both and the date of the plan. If the watch stops the run, the
/// error is [SimError::is_stopped].
///
/// # Panics
///
/// Panics if a trial finds a program error. The payload is a [String] with the
/// policy, the trial, the date of the plan and the text of the first panic.
pub fn run(data: &StartData, watch: &impl RunWatch) -> Result<SimulationResult, SimError> {
    let settings = &data.settings;
    if data.policies.len() != settings.policies.len() {
        return Err(error::invalid_start(
            "each policy needs its planning inputs",
        ));
    }
    let trials = usize::try_from(settings.trials).unwrap_or(usize::MAX);
    let pairs = trials.saturating_mul(settings.policies.len());
    let processors = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let threads = settings
        .threads
        .and_then(|threads| usize::try_from(threads).ok())
        .unwrap_or(processors)
        .clamp(1, pairs.max(1));

    let mut charts = data.chart_plan()?;
    let rows = charts.take_rows(&data.basis).into_iter();
    let policies = rows.map(|charts| {
        Mutex::new(Results {
            charts,
            ..Results::default()
        })
    });
    let run = Run {
        data,
        trials,
        policies: policies.collect(),
        charts: &charts,
        next: AtomicUsize::new(0),
        failed: AtomicUsize::new(usize::MAX),
        failure: Mutex::new(None),
        pairs,
    };
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| run.work(watch));
        }
    });
    run.finish()
}

/// Results of one policy. The sums need the trials in their order.
#[derive(Debug, Default)]
struct Results {
    values: BTreeMap<usize, TrialValues>,
    sums: ItemSums,
    added: usize,
    // Trials that ended before an earlier one.
    waiting: BTreeMap<usize, ItemSums>,
    // Has a place for each trial from the start.
    charts: Charts,
}

impl Results {
    fn add(&mut self, trial: usize, result: TrialResult) -> Result<(), SimError> {
        self.charts.record(trial, result.charts);
        self.values.insert(trial, result.values);
        self.waiting.insert(trial, result.items);
        // Dropped after the sum, because the items of all trials need much memory.
        while let Some(items) = self.waiting.remove(&self.added) {
            self.sums.add(&items)?;
            self.added += 1;
        }
        Ok(())
    }
}

/// Why a trial has no result.
#[derive(Debug)]
enum Failure {
    Error(SimError),
    /// Text of a panic, which shows a program error.
    Panic(String),
}

impl Failure {
    fn is_stopped(&self) -> bool {
        matches!(self, Self::Error(error) if error.is_stopped())
    }
}

fn panic_text(panic: &(dyn Any + Send)) -> &str {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    text.or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("a panic without a text")
}

struct Run<'a> {
    data: &'a StartData,
    charts: &'a ChartPlan,
    trials: usize,
    pairs: usize,
    next: AtomicUsize,
    /// Lowest pair with a failure.
    failed: AtomicUsize,
    policies: Vec<Mutex<Results>>,
    failure: Mutex<Option<(usize, Failure)>>,
}

// After a panic of another thread, nobody reads the results.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Run<'_> {
    fn work(&self, watch: &impl RunWatch) {
        loop {
            let pair = self.next.fetch_add(1, Ordering::Relaxed);
            if pair >= self.pairs || pair > self.failed.load(Ordering::Relaxed) {
                return;
            }
            let trial = pair % self.trials;
            let id = TrialId {
                policy: pair / self.trials,
                // The settings limit the number of trials.
                trial: u32::try_from(trial).unwrap_or(u32::MAX - 1) + 1,
            };
            let watch = PairWatch {
                run: self,
                outer: watch,
                pair,
                id,
                date: Cell::new(None),
            };
            // The panic of a scoped thread loses its text, so catch it here. The
            // run then fails, and nobody reads what the trial left behind.
            let result = catch_unwind(AssertUnwindSafe(|| {
                let result = run_trial(self.data, self.charts, id, &watch)?;
                lock(&self.policies[id.policy]).add(trial, result)?;
                watch.outer.trial_done(id);
                Ok(())
            }));
            let failure = match result {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => Failure::Error(error),
                Err(panic) => Failure::Panic(panic_text(&*panic).to_owned()),
            };
            let place = place(&self.data.settings, id, watch.date.get());
            self.fail(pair, place, failure);
        }
    }

    fn fail(&self, pair: usize, place: String, failure: Failure) {
        self.failed.fetch_min(pair, Ordering::Relaxed);
        let mut first = lock(&self.failure);
        // A trial that another failure stopped says nothing about its own data.
        let later = |(known, first): &(usize, Failure)| {
            (first.is_stopped(), *known) > (failure.is_stopped(), pair)
        };
        if first.as_ref().is_none_or(later) {
            let failure = match failure {
                Failure::Error(error) if error.is_stopped() => Failure::Error(error),
                Failure::Error(error) => Failure::Error(error::in_trial(place, error)),
                Failure::Panic(text) => Failure::Panic(format!("{place}: {text}")),
            };
            *first = Some((pair, failure));
        }
    }

    fn finish(self) -> Result<SimulationResult, SimError> {
        let failure = self.failure.into_inner();
        match failure.unwrap_or_else(PoisonError::into_inner) {
            Some((_, Failure::Error(error))) => return Err(error),
            Some((_, Failure::Panic(text))) => resume_unwind(Box::new(text)),
            None => {}
        }
        let settings = &self.data.settings;
        let mut result = SimulationResult {
            policies: Vec::with_capacity(self.policies.len()),
            item_costs: Vec::new(),
            charts: Charts::default(),
        };
        for ((policy, results), number) in settings.policies.iter().zip(self.policies).zip(1..) {
            let results = results.into_inner().unwrap_or_else(PoisonError::into_inner);
            result.policies.push(PolicyTrials {
                name: policy.name.clone(),
                trials: results.values.into_values().collect(),
            });
            let costs = results.sums.costs(&self.data.basis, number);
            result.item_costs.extend(costs);
            result.charts.append(results.charts);
        }
        Ok(result)
    }
}

fn place(settings: &RunSettings, id: TrialId, date: Option<NaiveDate>) -> String {
    let policy = &settings.policies[id.policy].name;
    let date = date.or(Some(settings.start_date));
    let date = date.map(|date| date.to_string()).unwrap_or_default();
    format!("policy {policy:?}, trial {}, plan of {date}", id.trial)
}

/// The watch of one trial, which also ends it after the failure of an earlier one.
struct PairWatch<'a, W> {
    run: &'a Run<'a>,
    outer: &'a W,
    pair: usize,
    id: TrialId,
    date: Cell<Option<NaiveDate>>,
}

impl<W: RunWatch> PlanWatch for &PairWatch<'_, W> {
    fn is_stopped(&self) -> bool {
        self.outer.is_stopped() || self.run.failed.load(Ordering::Relaxed) < self.pair
    }

    fn stage(&self, date: NaiveDate, stage: Stage<'_>) {
        self.date.set(Some(date));
        self.outer.stage(self.id, date, stage);
    }
}

fn run_trial(
    data: &StartData,
    charts: &ChartPlan,
    id: TrialId,
    watch: &PairWatch<'_, impl RunWatch>,
) -> Result<TrialResult, SimError> {
    let settings = &data.settings;
    let policy = &settings.policies[id.policy];
    let inputs = &data.policies[id.policy];
    let world = World::new(inputs.opening.clone())?;
    let mut ledger = Ledger::recording(&data.basis, &world, charts)?;
    let mut planner = PolicyPlanner::new(&data.factory, inputs, policy, watch)?;
    let dates: Vec<_> = settings.replan_dates(policy).collect();
    let trial = Trial {
        seed: settings.seed,
        number: id.trial,
    };
    let events = settings.events.as_ref();
    let events = events
        .map(|events| RandomEvents::new(trial, events))
        .transpose()?;
    let end_date = settings.end_date();
    let plan = TrialPlan {
        scope: policy.material_scope,
        replan_dates: &dates,
        end_date: end_date.ok_or_else(|| error::outside_clock("the end of the run"))?,
        events: events.as_ref(),
    };
    let factory = data.factory.factory();
    let world = simulate(&factory, &plan, world, &mut planner, &mut ledger)?;
    ledger.finish(&world, &data.factory.clock)
}
