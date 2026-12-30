//! All cases and trials of a run on several threads.
//!
//! A case is one policy in one condition. A shared counter gives out the pairs
//! of case and trial. The order is policy, condition, trial. Each result has
//! its own place, so the number of threads cannot change the answer.
//!
//! A case can fail without the others. Its first failed trial decides, so the
//! trials before that one still end, and the trials after it do not count.

use std::any::Any;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use crate::basis::{per, plus};
use crate::charts::{ChartPlan, Charts};
use crate::engine::{EarlyEnd, RandomEvents, TrialPlan, simulate_with_records};
use crate::input::{Case, CaseStart, StartData};
use crate::item_check::{CheckSums, TrialCheck, TrialRecords};
use crate::late_days::{LateLine, LateSums};
use crate::ledger::{ItemSums, Ledger, TrialResult};
use crate::planner::{PlanWatch, PolicyPlanner, Stage};
use crate::random::Trial;
use crate::release::ReleaseRule;
use crate::report::case_name;
use crate::result::{CaseTrials, SimulationResult, TrialValues, round_stored};
use crate::settings::{RunSettings, VendorChoice};
use crate::vendors::sold_items;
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
    /// Counts a worker entering or leaving the calculation.
    fn worker(&self, _active: bool) {}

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
    fn plans_left_out(&self, trial: TrialId, plans: u64) {}

    /// Sees the end of a trial.
    #[expect(unused_variables, reason = "the names explain the empty default")]
    fn trial_done(&self, trial: TrialId) {}

    /// Sees a trial without a result, because its case failed.
    ///
    /// `plans` is the number of plans that the trial did not make. If the complete run
    /// fails, nobody calls this for every trial.
    #[expect(unused_variables, reason = "the names explain the empty default")]
    fn trial_skipped(&self, trial: TrialId, plans: u64) {}
}

/// A watch that never stops the run and looks at nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoRunWatch;

impl RunWatch for NoRunWatch {}

/// Runs every trial of every case and returns their results.
///
/// Uses the threads of the settings, or one for each processor. The answer depends
/// only on the start data and not on the number of threads.
///
/// If a trial fails, its case has the message of its first failed trial and no
/// results. The message names the trial and the date of the plan or the schedule. The other cases
/// go on.
///
/// # Errors
///
/// The first policy is the base of every comparison, so a failure of one of its cases
/// is an error of the run. The error is the first failure in the order of the cases
/// and trials, and it also names the policy and the condition. A fault of the start
/// data of this policy comes before all others. If the watch stops the run, the
/// error is [SimError::is_stopped].
///
/// # Panics
///
/// Panics if a trial finds a program error, also for a later policy. A program error
/// after a failed trial of the same case does not count. The payload is a [String]
/// with the case, the trial, the date of the plan or the schedule and the text of the first
/// panic.
pub fn run(data: &StartData, watch: &impl RunWatch) -> Result<SimulationResult, SimError> {
    let rows = Mutex::new(BTreeMap::new());
    execute(data, watch, true, |result, _| {
        lock(&rows).insert(result.cases[0].case, result);
    })?;
    let mut all = empty_result();
    for mut result in rows
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .into_values()
    {
        all.cases.append(&mut result.cases);
        all.item_costs.append(&mut result.item_costs);
        all.warnings.append(&mut result.warnings);
        all.charts.append(result.charts);
    }
    Ok(all)
}

fn empty_result() -> SimulationResult {
    SimulationResult {
        cases: Vec::new(),
        item_costs: Vec::new(),
        charts: Charts::default(),
        warnings: Vec::new(),
    }
}

/// Gives each finished case to the caller on the thread of its last trial.
///
/// The caller must discard earlier cases if the run fails.
///
/// # Errors
///
/// Returns the same failures as [run].
///
/// # Panics
///
/// Propagates program errors as in [run].
pub fn run_cases(
    data: &StartData,
    watch: &impl RunWatch,
    send: impl Fn(SimulationResult) + Sync,
) -> Result<(), SimError> {
    execute(data, watch, false, |r, _| send(r))
}

/// Streams a case and its complete optional recordings together.
///
/// # Errors
/// Returns the same failures as [run_cases].
pub fn recorded_cases(
    data: &StartData,
    watch: &impl RunWatch,
    send: impl Fn(SimulationResult, crate::recording::Recordings) + Sync,
) -> Result<(), SimError> {
    execute(data, watch, false, send)
}

pub(crate) fn threads(settings: &RunSettings) -> usize {
    settings
        .threads
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, NonZeroUsize::get))
        .max(1)
}

fn execute(
    data: &StartData,
    watch: &impl RunWatch,
    collect_all: bool,
    send: impl Fn(SimulationResult, crate::recording::Recordings) + Sync,
) -> Result<(), SimError> {
    let settings = &data.settings;
    let conditions = 0..settings.conditions.len();
    let expected = (0..settings.policies.len()).flat_map(|policy| {
        let conditions = conditions.clone();
        conditions.map(move |condition| Case { policy, condition })
    });
    if !data.cases.iter().map(|start| start.case).eq(expected) {
        return Err(error::invalid_start(
            "each policy needs its data setup in every condition",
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
    let threads = threads(settings).min(pairs.max(1));
    let charts = if collect_all {
        data.chart_plan()?
    } else {
        data.case_chart_plan(threads)?
    };
    let cases = data.cases.iter().map(|_| CaseRun::new(trials));
    let run = Run {
        data,
        trials,
        cases: cases.collect(),
        charts: &charts,
        allowances: crate::recording::Allowances::new(if collect_all {
            data.cases.len()
        } else {
            data.cases.len().min(threads.saturating_add(3))
        }),
        send: &send,
        next: AtomicUsize::new(0),
        end: AtomicUsize::new(pairs),
        stopped: Mutex::new(None),
    };
    run.keep_faults()?;
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                watch.worker(true);
                run.work(watch);
                watch.worker(false);
            });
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
    waiting: BTreeMap<usize, (ItemSums, TrialCheck)>,
    // Has a place for each trial from the start.
    charts: Charts,
    facts: crate::recording::Recordings,
    releases: Option<crate::recording::Releases>,
    late: LateSums,
    checks: CheckSums,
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
    fn add(
        &mut self,
        trial: usize,
        result: TrialResult,
        late: Vec<LateLine>,
        (check, trials): (TrialCheck, usize),
    ) -> Result<(), (usize, SimError)> {
        if let Some(rows) = &mut self.facts.line_reasons
            && rows.add(number(trial), &self.charts.lines, &late).is_none()
        {
            self.facts.line_reasons = None;
        }
        self.late
            .add(number(trial), late, !self.charts.lines.is_empty());
        self.charts.record(trial, result.charts);
        self.values.insert(trial, result.values);
        self.waiting.insert(trial, (result.items, check));
        // Dropped after the sum, because the items of all trials need much memory.
        while let Some((items, check)) = self.waiting.remove(&self.added) {
            let added = self.sums.add(&items);
            let added = added.and_then(|()| self.checks.add((self.added, trials), check));
            added.map_err(|error| (self.added, error))?;
            self.added += 1;
        }
        Ok(())
    }
}

/// Why a case has no results.
#[derive(Debug)]
enum Failure {
    /// The changed start data is not valid, so no trial starts.
    Fault(String),
    /// A trial and its last plan or schedule.
    Trial(usize, Option<Work>, Reason),
}

#[derive(Debug)]
enum Reason {
    Error(SimError),
    /// Text of a panic, which shows a program error.
    Panic(String),
}

fn panic_text(panic: &(dyn Any + Send)) -> &str {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    text.or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("a panic without a text")
}

/// The state of one case that the threads share.
#[derive(Debug)]
struct CaseRun {
    /// Trials from this position on have no use, because an earlier one failed.
    limit: AtomicUsize,
    state: Mutex<CaseState>,
    remaining: AtomicUsize,
    error: Mutex<Option<SimError>>,
}

#[derive(Debug, Default)]
struct CaseState {
    started: bool,
    results: Results,
    /// The failure of the first failed trial until now.
    failure: Option<Failure>,
}

impl CaseRun {
    fn new(trials: usize) -> Self {
        Self {
            limit: AtomicUsize::new(trials),
            remaining: AtomicUsize::new(trials),
            state: Mutex::default(),
            error: Mutex::default(),
        }
    }

    fn has_use(&self, trial: usize) -> bool {
        trial < self.limit.load(Ordering::Relaxed)
    }
}

struct Run<'a> {
    data: &'a StartData,
    charts: &'a ChartPlan,
    allowances: crate::recording::Allowances,
    send: &'a (dyn Fn(SimulationResult, crate::recording::Recordings) + Sync),
    trials: usize,
    next: AtomicUsize,
    /// Pairs from this position on have no use. It is lower than the number of all
    /// pairs only if the complete run certainly fails.
    end: AtomicUsize,
    cases: Vec<CaseRun>,
    /// The error of a trial that the watch stopped.
    stopped: Mutex<Option<SimError>>,
}

// A panic inside of a lock is a failure of its trial, and the state stays usable.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Run<'_> {
    /// Keeps the faults that the start data already has.
    ///
    /// # Errors
    ///
    /// Returns the first fault of the first policy.
    fn keep_faults(&self) -> Result<(), SimError> {
        for (start, case) in self.data.cases.iter().zip(&self.cases) {
            let Some(fault) = &start.fault else { continue };
            if start.case.policy == 0 {
                let place = case_place(&self.data.settings, start.case);
                return Err(error::in_trial(place, error::invalid_start(fault)));
            }
            case.limit.store(0, Ordering::Relaxed);
            lock(&case.state).failure = Some(Failure::Fault(fault.clone()));
        }
        Ok(())
    }

    fn work(&self, watch: &impl RunWatch) {
        loop {
            if watch.is_stopped() {
                return;
            }
            let pair = self.next.fetch_add(1, Ordering::Relaxed);
            if pair >= self.end.load(Ordering::Relaxed) {
                return;
            }
            let (index, trial) = (pair / self.trials, pair % self.trials);
            let start = &self.data.cases[index];
            let id = TrialId {
                case: start.case,
                trial: number(trial),
            };
            let settings = &self.data.settings;
            let plans = settings.plans(&settings.policies[start.case.policy]);
            if !self.cases[index].has_use(trial) {
                watch.trial_skipped(id, plans);
                self.done(index);
                continue;
            }
            let own = PairWatch {
                run: self,
                outer: watch,
                pair,
                index,
                trial,
                id,
                last: Cell::new(None),
                plans: Cell::new(0),
            };
            // The panic of a scoped thread loses its text, so catch it here. Nobody
            // reads what the trial left behind.
            let result = catch_unwind(AssertUnwindSafe(|| {
                {
                    let mut state = lock(&self.cases[index].state);
                    if !state.started {
                        state.results.charts = self.charts.case_rows(index, self.data, start)?;
                        state.results.releases =
                            Some(crate::recording::Releases::new(self.allowances.releases));
                        let centers = self
                            .charts
                            .center_values(state.results.charts.centers.len());
                        // An empty factory has a complete recording. A chart limit can
                        // also leave no rows when the factory has costed items.
                        let count = state.results.charts.site_days.len();
                        let sites = (count > 0 || self.data.basis_of(start).places().is_empty())
                            .then_some(count);
                        state
                            .results
                            .facts
                            .start(self.allowances, self.trials, centers, sites);
                        let rows = &mut state.results;
                        rows.checks
                            .start_stops(self.allowances.shared_stops, self.trials);
                        rows.facts.start_items(
                            self.allowances,
                            self.trials,
                            rows.charts.item_stock.len(),
                            self.charts.counted_days(),
                        );
                        if !self.charts.has_lines {
                            state.results.facts.line_reasons = None;
                        }
                        state.started = true;
                    }
                }
                let result = run_trial(self.data, self.charts, start, id, &own)?;
                Ok::<_, SimError>(self.add(index, trial, result, own.last.get()))
            }));
            let reason = match result {
                Ok(Ok(true)) => {
                    watch.plans_left_out(id, plans.saturating_sub(own.plans.get()));
                    watch.trial_done(id);
                    self.done(index);
                    continue;
                }
                // Another trial has the failure. This one made all of its plans.
                Ok(Ok(false)) => None,
                Ok(Err(error)) if error.is_stopped() => {
                    if watch.is_stopped() {
                        lock(&self.stopped).get_or_insert(error);
                        return;
                    }
                    None
                }
                Ok(Err(error)) => Some(Reason::Error(error)),
                Err(panic) => Some(Reason::Panic(panic_text(&*panic).to_owned())),
            };
            if let Some(reason) = reason {
                let mut state = lock(&self.cases[index].state);
                self.fail(index, &mut state, (trial, own.last.get()), reason);
            }
            watch.trial_skipped(id, plans.saturating_sub(own.plans.get()));
            self.done(index);
        }
    }

    /// Adds the result of a trial. Returns whether the case can still have results.
    ///
    /// A sum can fail at another trial, because this one was waiting for it. All trials
    /// of a case have the same plans, so the last one fits each of them.
    fn add(
        &self,
        index: usize,
        trial: usize,
        (result, late, check, end): TrialEnd,
        last: Option<Work>,
    ) -> bool {
        let case = &self.cases[index];
        let mut state = lock(&case.state);
        if !case.has_use(trial) {
            return false;
        }
        let check = (check, self.trials);
        if let Err((failed, error)) = state.results.add(trial, result, late, check) {
            self.fail(index, &mut state, (failed, last), Reason::Error(error));
            return false;
        }
        if let Some(end) = end {
            state.results.add_early_end(trial, end);
        }
        self.end_after_certain_failure(index, &state);
        true
    }

    /// Keeps the failure of a trial if no earlier trial of the case failed.
    fn fail(
        &self,
        index: usize,
        state: &mut CaseState,
        (trial, last): (usize, Option<Work>),
        reason: Reason,
    ) {
        let case = &self.cases[index];
        if !case.has_use(trial) {
            return;
        }
        case.limit.store(trial, Ordering::Relaxed);
        state.failure = Some(Failure::Trial(trial, last, reason));
        // The items of a trial need much memory, and nobody adds these any more.
        drop(state.results.waiting.split_off(&trial));
        self.end_after_certain_failure(index, state);
    }

    /// Ends the work after a failure that certainly fails the complete run.
    ///
    /// A panic is certain only after all earlier trials of its case. If one of them has
    /// an error, only the case fails.
    fn end_after_certain_failure(&self, index: usize, state: &CaseState) {
        let Some(Failure::Trial(trial, _, reason)) = &state.failure else {
            return;
        };
        let certain = match reason {
            _ if self.data.cases[index].case.policy == 0 => true,
            Reason::Error(_) => false,
            Reason::Panic(_) => state.results.values.range(..trial).count() == *trial,
        };
        if certain {
            // The trials before the failed one can still give an earlier failure.
            let end = index * self.trials + trial + 1;
            self.end.fetch_min(end, Ordering::Relaxed);
        }
    }

    fn done(&self, index: usize) {
        let case = &self.cases[index];
        if case.remaining.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        let mut state = lock(&case.state);
        // Decide fatal failures in pair order after all earlier trials end.
        if matches!(state.failure, Some(Failure::Trial(_, _, Reason::Panic(_))))
            || (state.failure.is_some() && self.data.cases[index].case.policy == 0)
        {
            return;
        }
        let finished = std::mem::take(&mut *state);
        drop(state);
        match self.result(index, finished) {
            Ok((result, facts)) => (self.send)(result, facts),
            Err(error) => *lock(&case.error) = Some(error),
        }
    }

    fn finish(&self) -> Result<(), SimError> {
        for (index, case) in self.cases.iter().enumerate() {
            if let Some(error) = lock(&case.error).take() {
                return Err(error);
            }
            let mut state = lock(&case.state);
            if state.failure.is_some()
                && (case.remaining.load(Ordering::Relaxed) == 0
                    || index * self.trials < self.end.load(Ordering::Relaxed))
            {
                self.result(index, std::mem::take(&mut *state))?;
            }
            if case.remaining.load(Ordering::Relaxed) != 0 {
                return Err(lock(&self.stopped).take().unwrap_or_else(error::stopped));
            }
        }
        Ok(())
    }

    fn result(
        &self,
        index: usize,
        state: CaseState,
    ) -> Result<(SimulationResult, crate::recording::Recordings), SimError> {
        let mut facts = crate::recording::Recordings::default();
        let settings = &self.data.settings;
        let start = &self.data.cases[index];
        let mut result = empty_result();
        let case = start.case;
        let (policy, condition) = (
            &settings.policies[case.policy].name,
            &settings.conditions[case.condition].name,
        );
        let outcome = match state.failure {
            None if state.results.values.len() < self.trials => {
                // Only the watch leaves trials without a result and without a failure.
                return Err(error::stopped());
            }
            None => {
                let several = settings.conditions.len() > 1;
                let name = case_name(policy, several.then_some(condition.as_str()));
                let warning = state.results.early_end_warning(&name);
                result.warnings.extend(warning);
                let costs = state.results.sums.costs(&self.data.basis, case);
                result.item_costs.extend(costs);
                let mut charts = state.results.charts;
                (charts.late_reasons, charts.late_lines) = state.results.late.rows(case);
                let mut checks = state.results.checks;
                facts = state.results.facts;
                facts.sales_releases = state.results.releases;
                facts.record(&mut checks);
                (charts.item_checks, charts.center_weeks) =
                    checks.rows(self.data, case, self.trials)?;
                let inputs = self.data.inputs(start)?;
                let sold = sold_items(&inputs);
                for row in &mut charts.vendors {
                    row.sold_items = sold.get(&row.vendor_id).copied().unwrap_or(0);
                }
                result.charts = charts;
                Ok(state.results.values.into_values().collect())
            }
            Some(Failure::Fault(text)) => Err(text),
            Some(Failure::Trial(trial, last, reason)) => {
                let trial = trial_place(settings, trial, last);
                let run = format!("{}, {trial}", case_place(settings, case));
                match reason {
                    Reason::Panic(text) => resume_unwind(Box::new(format!("{run}: {text}"))),
                    Reason::Error(error) if case.policy == 0 => {
                        return Err(error::in_trial(run, error));
                    }
                    Reason::Error(error) => Err(error::in_trial(trial, error).to_string()),
                }
            }
        };
        result.cases.push(CaseTrials {
            case,
            policy: policy.clone(),
            condition: condition.clone(),
            outcome,
            item_changes: start.item_changes.clone(),
        });

        Ok((result, facts))
    }
}

/// Returns the number of a trial for a user. The settings limit the trials.
fn number(trial: usize) -> u32 {
    u32::try_from(trial).unwrap_or(u32::MAX - 1) + 1
}

fn case_place(settings: &RunSettings, case: Case) -> String {
    let policy = &settings.policies[case.policy].name;
    // A run without own conditions keeps its short text.
    match &settings.conditions[..] {
        [_] => format!("policy {policy:?}"),
        all => format!(
            "policy {policy:?}, condition {:?}",
            all[case.condition].name
        ),
    }
}

fn trial_place(settings: &RunSettings, trial: usize, last: Option<Work>) -> String {
    let start = Work::Plan(settings.start_date);
    let place = match last.unwrap_or(start) {
        Work::Plan(date) => format!("plan of {date}"),
        Work::Schedule(date) => format!("schedule of {date}"),
    };
    format!("trial {}, {place}", number(trial))
}

/// What the planner did last in a trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    /// A plan with its schedule.
    Plan(NaiveDate),
    /// A schedule on a day without a plan.
    Schedule(NaiveDate),
}

/// The watch of one trial, which also ends it after the failure of an earlier one.
struct PairWatch<'a, W> {
    run: &'a Run<'a>,
    outer: &'a W,
    pair: usize,
    index: usize,
    trial: usize,
    id: TrialId,
    last: Cell<Option<Work>>,
    // Finished schedules.
    plans: Cell<u64>,
}

impl<W: RunWatch> PlanWatch for &PairWatch<'_, W> {
    fn is_stopped(&self) -> bool {
        self.outer.is_stopped()
            || !self.run.cases[self.index].has_use(self.trial)
            || self.pair >= self.run.end.load(Ordering::Relaxed)
    }

    fn stage(&self, date: NaiveDate, stage: Stage<'_>) {
        // The schedule of a plan has the same date.
        if self.last.get() != Some(Work::Plan(date)) {
            self.last.set(Some(match stage {
                Stage::MrpInput => Work::Plan(date),
                _ => Work::Schedule(date),
            }));
        }
        if matches!(stage, Stage::Factory(_)) {
            self.plans.set(self.plans.get() + 1);
        }
        self.outer.stage(self.id, date, stage);
    }
}

/// The values, the late lines, the checks and an early end of a trial.
type TrialEnd = (TrialResult, Vec<LateLine>, TrialCheck, Option<EarlyEnd>);

fn run_trial(
    data: &StartData,
    charts: &ChartPlan,
    start: &CaseStart,
    id: TrialId,
    watch: &PairWatch<'_, impl RunWatch>,
) -> Result<TrialEnd, SimError> {
    let settings = &data.settings;
    let policy = &settings.policies[id.case.policy];
    let (factory, basis) = (data.factory_of(start), data.basis_of(start));
    let known_days = settings.conditions[id.case.condition].known_days();
    let inputs = &data.inputs(start)?;
    let world = World::new(inputs.opening.clone())?;
    let mut ledger = Ledger::recording(basis, &world, charts)?;
    let mut center_days = Vec::new();
    let event_limits;
    {
        let mut state = lock(&watch.run.cases[watch.index].state);
        let rows = &mut state.results;
        let limits = watch.run.allowances;
        event_limits = (
            rows.facts
                .orders
                .as_ref()
                .map_or(0, |_| limits.orders.event_limit(watch.run.trials)),
            rows.facts
                .periods
                .as_ref()
                .map_or(0, |_| limits.periods.event_limit(watch.run.trials)),
        );
        if rows.facts.plans.is_some() {
            ledger.plans = Some(vec![
                Default::default();
                rows.charts.item_stock.len() * charts.counted_days()
            ]);
        }
        if let Some(rows) = &mut rows.facts.supplies {
            ledger.supplies = Some(std::mem::take(&mut rows[watch.trial]));
        }
        if rows.facts.center_days.is_some() {
            center_days.resize(
                charts.center_values(rows.charts.centers.len()),
                Default::default(),
            );
        }
        if rows.facts.scrap_days.is_some() {
            ledger.scrap_days = Some(vec![Default::default(); rows.charts.site_days.len()]);
        }
        if rows.facts.cost_days.is_some() {
            ledger.costs = Some(vec![Default::default(); rows.charts.site_days.len()]);
        }
        if let Some(book) = &mut ledger.vendors {
            book.days = Some(watch.run.allowances.purchase_trial(watch.run.trials));
        }
    }
    if policy.vendor_choice != VendorChoice::Stored {
        ledger.choose_vendors(&inputs.snapshot);
    }
    let mut planner =
        PolicyPlanner::new(factory, inputs, &start.horizons, known_days, policy, watch)?;
    let dates: Vec<_> = settings.replan_dates(policy).collect();
    let schedule_dates: Vec<_> = settings.schedule_dates(policy).collect();
    let release = ReleaseRule::new(policy, &inputs.snapshot);
    let trial = Trial {
        seed: settings.seed,
        number: id.trial,
    };
    let events = settings.events_of(id.case.condition);
    let events = RandomEvents::new(trial, &events)?.with_vendors(&data.vendors);
    let outside = || error::outside_clock("the end of the run");
    let plan = TrialPlan {
        scope: policy.material_scope,
        release: &release,
        replan_dates: &dates,
        schedule_dates: &schedule_dates,
        counted_from: settings.counted_from().ok_or_else(outside)?,
        end_date: settings.end_date().ok_or_else(outside)?,
        last_date: settings.last_date().ok_or_else(outside)?,
        events: Some(&events),
        short_production: policy.effective_short_production(),
    };
    let (mut ended, mut check) = simulate_with_records(
        &factory.factory(),
        &plan,
        world,
        &mut planner,
        &mut ledger,
        event_limits,
        |waits, orders, sales, late_lines, end_at| {
            let records = TrialRecords {
                basis,
                clock: &factory.clock,
                waits,
                orders,
                sales,
                late_lines,
                end_at,
            };
            let check = records.check(&mut center_days, |center, week, seconds| {
                lock(&watch.run.cases[watch.index].state)
                    .results
                    .checks
                    .duplicate(center, week, watch.trial, seconds);
            })?;
            let mut state = lock(&watch.run.cases[watch.index].state);
            records.activity(&mut state.results.facts, watch.trial);
            Ok(check)
        },
    )?;
    if let Some(end) = &ended.ended_early {
        ledger.end_early(end.date);
    }
    {
        let mut state = lock(&watch.run.cases[watch.index].state);
        let results = &mut state.results;
        let facts = &mut results.facts;
        if let (Some(rows), Some(plan)) = (&mut facts.plans, ledger.plans.take()) {
            rows[watch.trial] = plan;
        } else {
            facts.plans = None;
        }
        if let (Some(rows), Some(supply)) = (&mut facts.supplies, ledger.supplies.take()) {
            rows[watch.trial] = supply;
        } else {
            facts.supplies = None;
        }
        if let Some(rows) = &mut facts.center_days {
            rows[watch.trial] = center_days;
        }
        if let Some(rows) = &mut facts.cost_days {
            if let Some(costs) = ledger.costs.take() {
                rows[watch.trial] = costs;
            } else {
                facts.cost_days = None;
            }
        }
        if let Some(rows) = &mut facts.scrap_days {
            if let Some(days) = ledger.scrap_days.take() {
                rows[watch.trial] = days;
            } else {
                facts.scrap_days = None;
            }
        }
        facts.add_purchases(
            watch.trial,
            watch.run.trials,
            ledger.vendors.as_mut().and_then(|book| book.days.take()),
        );
        if let Some(rows) = &mut results.releases
            && rows
                .add(
                    data,
                    start,
                    ended.world.sales(),
                    ledger.open_at_end(),
                    watch.trial,
                    &results.charts.lines,
                )
                .is_none()
        {
            results.releases = None;
        }
    }
    let result = ledger.finish(&ended.world, &factory.clock)?;
    let charts = &result.charts;
    let days = charts.item_stock.len() / charts.lowest_stock.len().max(1);
    let seconds = Decimal::from(basis.period().seconds());
    for (days, lowest) in charts
        .item_stock
        .chunks(days.max(1))
        .zip(&charts.lowest_stock)
    {
        let mut days = days.iter();
        let area = days.try_fold(Decimal::ZERO, |sum, day| plus(sum, day.unit_seconds))?;
        check
            .stock
            .push((round_stored(per(area, seconds)?), *lowest));
    }
    for line in &mut ended.late_lines {
        line.name_work_centers(basis);
    }
    Ok((result, ended.late_lines, check, ended.ended_early))
}
