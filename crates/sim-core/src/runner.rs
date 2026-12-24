//! All cases and trials of a run on several threads.
//!
//! A case is one policy in one condition. A shared counter gives out the pairs
//! of case and trial. The order is policy, condition, trial. Each result has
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
use crate::engine::{EarlyEnd, RandomEvents, TrialPlan, simulate};
use crate::input::{Case, CaseStart, StartData};
use crate::ledger::{ItemSums, Ledger, TrialResult};
use crate::planner::{PlanWatch, PolicyPlanner, Stage};
use crate::random::Trial;
use crate::report::case_name;
use crate::result::{CaseTrials, SimulationResult, TrialValues};
use crate::settings::RunSettings;
use crate::world::World;
use crate::{SimError, error};

/// One trial of one case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TrialId {
    /// The policy and the condition.
    pub case: Case,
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

    /// Sees how many plans a trial left out, because it did not need or reach all extra days.
    ///
    /// The call comes directly before the end of the trial.
    #[expect(unused_variables, reason = "the names explain the empty default")]
    fn plans_left_out(&self, trial: TrialId, plans: u32) {}

    /// Sees the end of a trial.
    #[expect(unused_variables, reason = "the names explain the empty default")]
    fn trial_done(&self, trial: TrialId) {}
}

/// A watch that never stops the run and looks at nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoRunWatch;

impl RunWatch for NoRunWatch {}

/// Runs every trial of every case and returns their results.
///
/// Uses the threads of the settings, or one for each processor. Without a
/// fault, the answer depends only on the start data.
///
/// # Errors
///
/// After a failure no new trial starts. Trials before the failed one still end,
/// so the answer is always the failure of the first case and trial. It
/// names both and the date of the plan. If the watch stops the run, the
/// error is [SimError::is_stopped].
///
/// # Panics
///
/// Panics if a trial finds a program error. The payload is a [String] with the
/// case, the trial, the date of the plan and the text of the first panic.
pub fn run(data: &StartData, watch: &impl RunWatch) -> Result<SimulationResult, SimError> {
    let settings = &data.settings;
    let conditions = 0..settings.conditions.len();
    let expected = (0..settings.policies.len()).flat_map(|policy| {
        let conditions = conditions.clone();
        conditions.map(move |condition| Case { policy, condition })
    });
    if !data.cases.iter().map(|start| start.case).eq(expected) {
        return Err(error::invalid_start(
            "each policy needs its start data in every condition",
        ));
    }
    if data.conditions.len() != settings.conditions.len() {
        return Err(error::invalid_start("each condition needs its factory"));
    }
    if !settings.has_matrix() {
        return Err(error::invalid_start(
            "each condition needs one variant of each random event",
        ));
    }
    let trials = usize::try_from(settings.trials).unwrap_or(usize::MAX);
    let pairs = trials.saturating_mul(data.cases.len());
    let processors = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let threads = settings
        .threads
        .and_then(|threads| usize::try_from(threads).ok())
        .unwrap_or(processors)
        .clamp(1, pairs.max(1));

    let mut charts = data.chart_plan()?;
    let rows = charts.take_rows(&data.basis).into_iter();
    let cases = rows.map(|charts| {
        Mutex::new(Results {
            charts,
            ..Results::default()
        })
    });
    let run = Run {
        data,
        trials,
        cases: cases.collect(),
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

/// Results of one case. The sums need the trials in their order.
#[derive(Debug, Default)]
struct Results {
    values: BTreeMap<usize, TrialValues>,
    sums: ItemSums,
    added: usize,
    // Trials that ended before an earlier one.
    waiting: BTreeMap<usize, ItemSums>,
    // Has a place for each trial from the start.
    charts: Charts,
    // Number of trials with an early end, and the earliest one.
    ended_early: usize,
    earliest: Option<(usize, EarlyEnd)>,
}

impl Results {
    fn add_early_end(&mut self, trial: usize, end: EarlyEnd) {
        self.ended_early += 1;
        let ends = self.earliest.take().into_iter().chain([(trial, end)]);
        self.earliest = ends.min_by_key(|(trial, end)| (end.date, *trial));
    }

    fn early_end_warning(&self, case: &str) -> Option<String> {
        let (trial, EarlyEnd { date, reason }) = self.earliest.as_ref()?;
        // A backtrace can follow in the next lines.
        let reason = reason.to_string();
        let reason = reason.lines().next().unwrap_or_default();
        let place = match self.values.len() {
            1 => "the extra days end".to_owned(),
            all => format!(
                "the extra days end early in {} of {all} trials. In trial {} they end",
                self.ended_early,
                trial + 1
            ),
        };
        Some(format!("{case}: {place} before {date}, because {reason}."))
    }

    /// Adds a trial and every waiting one after it.
    ///
    /// An error comes with the position of the trial whose sum failed, because
    /// another thread can add the trials of this one.
    fn add(&mut self, trial: usize, result: TrialResult) -> Result<(), (usize, SimError)> {
        self.charts.record(trial, result.charts);
        self.values.insert(trial, result.values);
        self.waiting.insert(trial, result.items);
        // Dropped after the sum, because the items of all trials need much memory.
        while let Some(items) = self.waiting.remove(&self.added) {
            let added = self.sums.add(&items);
            added.map_err(|error| (self.added, error))?;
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
    cases: Vec<Mutex<Results>>,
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
            let (start, trial) = (pair / self.trials, pair % self.trials);
            let id = |trial| TrialId {
                case: self.data.cases[start].case,
                // The settings limit the number of trials.
                trial: u32::try_from(trial).unwrap_or(u32::MAX - 1) + 1,
            };
            let watch = PairWatch {
                run: self,
                outer: watch,
                pair,
                id: id(trial),
                date: Cell::new(None),
                plans: Cell::new(0),
            };
            // The panic of a scoped thread loses its text, so catch it here. The
            // run then fails, and nobody reads what the trial left behind.
            let result = catch_unwind(AssertUnwindSafe(|| {
                let start_data = &self.data.cases[start];
                let (result, end) = run_trial(self.data, self.charts, start_data, watch.id, &watch)
                    .map_err(|error| (trial, error))?;
                let mut results = lock(&self.cases[start]);
                results.add(trial, result)?;
                if let Some(end) = end {
                    results.add_early_end(trial, end);
                }
                drop(results);
                let settings = &self.data.settings;
                let dates = settings.replan_dates(&settings.policies[start_data.case.policy]);
                let left_out = dates.count().saturating_sub(watch.plans.get());
                let left_out = u32::try_from(left_out).unwrap_or(u32::MAX);
                watch.outer.plans_left_out(watch.id, left_out);
                watch.outer.trial_done(watch.id);
                Ok(())
            }));
            let (failed, failure) = match result {
                Ok(Ok(())) => continue,
                Ok(Err((failed, error))) => (failed, Failure::Error(error)),
                Err(panic) => (trial, Failure::Panic(panic_text(&*panic).to_owned())),
            };
            // All trials of a case have the same plans, so the date fits each of them.
            let place = place(&self.data.settings, id(failed), watch.date.get());
            self.fail(start * self.trials + failed, place, failure);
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
            cases: Vec::with_capacity(self.cases.len()),
            item_costs: Vec::new(),
            charts: Charts::default(),
            warnings: Vec::new(),
        };
        for (start, results) in self.data.cases.iter().zip(self.cases) {
            let results = results.into_inner().unwrap_or_else(PoisonError::into_inner);
            let case = start.case;
            let (policy, condition) = (
                &settings.policies[case.policy].name,
                &settings.conditions[case.condition].name,
            );
            let several = settings.conditions.len() > 1;
            let name = case_name(policy, several.then_some(condition.as_str()));
            result.warnings.extend(results.early_end_warning(&name));
            result.cases.push(CaseTrials {
                case,
                policy: policy.clone(),
                condition: condition.clone(),
                outcome: Ok(results.values.into_values().collect()),
                item_changes: start.item_changes.clone(),
            });
            let costs = results.sums.costs(&self.data.basis, case);
            result.item_costs.extend(costs);
            result.charts.append(results.charts);
        }
        Ok(result)
    }
}

fn place(settings: &RunSettings, id: TrialId, date: Option<NaiveDate>) -> String {
    let policy = &settings.policies[id.case.policy].name;
    // A run without own conditions keeps its short text.
    let condition = match &settings.conditions[..] {
        [_] => String::new(),
        all => format!(", condition {:?}", all[id.case.condition].name),
    };
    let date = date.or(Some(settings.start_date));
    let date = date.map(|date| date.to_string()).unwrap_or_default();
    let trial = id.trial;
    format!("policy {policy:?}{condition}, trial {trial}, plan of {date}")
}

/// The watch of one trial, which also ends it after the failure of an earlier one.
struct PairWatch<'a, W> {
    run: &'a Run<'a>,
    outer: &'a W,
    pair: usize,
    id: TrialId,
    date: Cell<Option<NaiveDate>>,
    // Finished plans.
    plans: Cell<usize>,
}

impl<W: RunWatch> PlanWatch for &PairWatch<'_, W> {
    fn is_stopped(&self) -> bool {
        self.outer.is_stopped() || self.run.failed.load(Ordering::Relaxed) < self.pair
    }

    fn stage(&self, date: NaiveDate, stage: Stage<'_>) {
        self.date.set(Some(date));
        if matches!(stage, Stage::Factory(_)) {
            self.plans.set(self.plans.get() + 1);
        }
        self.outer.stage(self.id, date, stage);
    }
}

fn run_trial(
    data: &StartData,
    charts: &ChartPlan,
    start: &CaseStart,
    id: TrialId,
    watch: &PairWatch<'_, impl RunWatch>,
) -> Result<(TrialResult, Option<EarlyEnd>), SimError> {
    let settings = &data.settings;
    let policy = &settings.policies[id.case.policy];
    if let Some(fault) = &start.fault {
        return Err(error::invalid_start(fault));
    }
    let factory = &data.conditions[id.case.condition].factory;
    let known_days = settings.conditions[id.case.condition].known_days();
    let inputs = &data.inputs(start)?;
    let world = World::new(inputs.opening.clone())?;
    let mut ledger = Ledger::recording(&data.basis, &world, charts)?;
    let mut planner =
        PolicyPlanner::new(factory, inputs, &start.horizons, known_days, policy, watch)?;
    let dates: Vec<_> = settings.replan_dates(policy).collect();
    let trial = Trial {
        seed: settings.seed,
        number: id.trial,
    };
    let events = settings.events_of(id.case.condition);
    let events = RandomEvents::new(trial, &events)?;
    let outside = || error::outside_clock("the end of the run");
    let plan = TrialPlan {
        scope: policy.material_scope,
        replan_dates: &dates,
        counted_from: settings.counted_from().ok_or_else(outside)?,
        end_date: settings.end_date().ok_or_else(outside)?,
        last_date: settings.last_date().ok_or_else(outside)?,
        events: Some(&events),
    };
    let ended = simulate(&factory.factory(), &plan, world, &mut planner, &mut ledger)?;
    if let Some(end) = &ended.ended_early {
        ledger.end_early(end.date);
    }
    let result = ledger.finish(&ended.world, &factory.clock)?;
    Ok((result, ended.ended_early))
}
