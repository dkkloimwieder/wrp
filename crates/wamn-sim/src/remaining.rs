//! The work that a run probably still makes.

use std::collections::BTreeMap;

use sim_core::input::Case;
use sim_core::runner::TrialId;
use sim_core::settings::{Policy, RunSettings};

use crate::estimate::{PLAN_TENTHS, SCHEDULE_TENTHS};

/// The open trials of a run and what they need.
///
/// Each open trial counts with the work of its own policy until the last counted day.
/// Only the ended trials of the same case show how many extra days it needs. Without
/// one, it counts without extra days.
///
/// The work has units: an MRP run with its schedule is 1, and a schedule alone is 0.4.
#[derive(Debug)]
pub(crate) struct Remaining {
    trials: u64,
    policies: Vec<Rhythm>,
    cases: BTreeMap<Case, Ended>,
    // Finished schedules of the trials in work.
    working: BTreeMap<TrialId, u64>,
    // Finished schedules of all trials that had no MRP run.
    only_schedules: u32,
}

/// When a policy makes a schedule with an MRP run and when without one.
#[derive(Debug, Clone, Copy)]
struct Rhythm {
    // Schedules from one MRP run to the next. The first one comes with the MRP run.
    per_mrp_run: u64,
    // Work of one trial until the last counted day, in tenths of a unit.
    counted: u64,
}

impl Rhythm {
    /// Returns the work of the first schedules of a trial in tenths of a unit.
    fn tenths(self, schedules: u64) -> u64 {
        let mrp_runs = schedules.div_ceil(self.per_mrp_run);
        mrp_runs * PLAN_TENTHS + (schedules - mrp_runs) * SCHEDULE_TENTHS
    }
}

/// The ended trials of one case.
#[derive(Debug, Default)]
struct Ended {
    trials: u64,
    // Only these made all of the work that they need.
    completed: u64,
    extra_tenths: u64,
}

impl Remaining {
    pub(crate) fn new(settings: &RunSettings) -> Self {
        let policies = settings.policies.iter();
        let cases = (0..settings.policies.len()).flat_map(|policy| {
            let conditions = 0..settings.conditions.len();
            conditions.map(move |condition| (Case { policy, condition }, Ended::default()))
        });
        let rhythm = |policy: &Policy| {
            let mut rhythm = Rhythm {
                per_mrp_run: policy.schedules_per_mrp_run(),
                counted: 0,
            };
            rhythm.counted = rhythm.tenths(settings.counted_schedules(policy));
            rhythm
        };
        Self {
            trials: settings.trials.into(),
            policies: policies.map(rhythm).collect(),
            cases: cases.collect(),
            working: BTreeMap::new(),
            only_schedules: 0,
        }
    }

    /// Counts a finished schedule, with or without an MRP run.
    pub(crate) fn plan(&mut self, trial: TrialId) {
        let per_mrp_run = self.rhythm(trial.case).per_mrp_run;
        let made = self.working.entry(trial).or_default();
        self.only_schedules += u32::from(!made.is_multiple_of(per_mrp_run));
        *made += 1;
    }

    /// Returns the number of finished schedules that had no MRP run.
    pub(crate) fn only_schedules(&self) -> u32 {
        self.only_schedules
    }

    /// Ends a trial with a result.
    pub(crate) fn complete(&mut self, trial: TrialId) {
        let made = self.working.remove(&trial).unwrap_or(0);
        let rhythm = self.rhythm(trial.case);
        let ended = self.cases.entry(trial.case).or_default();
        ended.trials += 1;
        ended.completed += 1;
        ended.extra_tenths += rhythm.tenths(made).saturating_sub(rhythm.counted);
    }

    /// Ends a trial without a result. It tells nothing about the other ones.
    pub(crate) fn skip(&mut self, trial: TrialId) {
        self.working.remove(&trial);
        self.cases.entry(trial.case).or_default().trials += 1;
    }

    /// Returns the units of all open trials, at least one for each of them.
    pub(crate) fn replans(&self) -> u64 {
        // The average of the extra work is rounded up to complete units.
        let expected = |case: Case| {
            let ended = self.cases.get(&case);
            let extra = ended.filter(|ended| ended.completed > 0);
            let extra = extra.map_or(0, |ended| {
                ended.extra_tenths.div_ceil(ended.completed * PLAN_TENTHS)
            });
            self.rhythm(case).counted + extra * PLAN_TENTHS
        };
        let working = self.working.iter();
        // A trial can need more extra days than the ones before it.
        let working = working.map(|(trial, made)| {
            let made = self.rhythm(trial.case).tenths(*made);
            let open = expected(trial.case).saturating_sub(made);
            open.max(PLAN_TENTHS)
        });
        let mut waiting: BTreeMap<Case, u64> = self
            .cases
            .iter()
            .map(|(case, ended)| (*case, self.trials.saturating_sub(ended.trials)))
            .collect();
        for trial in self.working.keys() {
            if let Some(open) = waiting.get_mut(&trial.case) {
                *open = open.saturating_sub(1);
            }
        }
        let waiting = waiting.into_iter();
        let waiting = waiting.map(|(case, open)| open.saturating_mul(expected(case)));
        let tenths = working.chain(waiting).fold(0, u64::saturating_add);
        tenths.div_ceil(PLAN_TENTHS)
    }

    // A case without a policy does not exist, and then it has no work.
    fn rhythm(&self, case: Case) -> Rhythm {
        let none = Rhythm {
            per_mrp_run: 1,
            counted: 0,
        };
        self.policies.get(case.policy).copied().unwrap_or(none)
    }
}

#[cfg(test)]
mod tests {
    use sim_core::fixture::settings;

    use super::*;

    fn id(policy: usize, trial: u32) -> TrialId {
        TrialId {
            case: Case {
                policy,
                condition: 0,
            },
            trial,
        }
    }

    fn plans(remaining: &mut Remaining, trial: TrialId, count: u32) {
        for _ in 0..count {
            remaining.plan(trial);
        }
    }

    /// A daily and a monthly policy with 90 days and 180 possible extra days.
    fn two_policies(trials: u32) -> Remaining {
        let mut settings = settings(90, &["daily", "monthly"]);
        settings.trials = trials;
        settings.max_extra_days = 180;
        settings.policies[1].replan_days = 30;
        Remaining::new(&settings)
    }

    #[test]
    fn each_open_trial_counts_the_plans_of_its_own_policy() {
        let mut remaining = two_policies(2);
        assert_eq!(remaining.replans(), 2 * 90 + 2 * 3);
        for trial in [id(0, 1), id(0, 2)] {
            plans(&mut remaining, trial, 90);
            remaining.complete(trial);
        }
        assert_eq!(remaining.replans(), 2 * 3);
        plans(&mut remaining, id(1, 1), 2);
        assert_eq!(remaining.replans(), 1 + 3);
    }

    #[test]
    fn extra_days_come_only_from_the_ended_trials_of_the_same_case() {
        let mut remaining = two_policies(3);
        plans(&mut remaining, id(0, 1), 100);
        remaining.complete(id(0, 1));
        assert_eq!(remaining.replans(), 2 * 100 + 3 * 3);
        // The average of 10 and 15 extra plans is 13, rounded up.
        plans(&mut remaining, id(0, 2), 105);
        remaining.complete(id(0, 2));
        assert_eq!(remaining.replans(), 103 + 3 * 3);
    }

    #[test]
    fn an_open_trial_always_counts() {
        let mut remaining = two_policies(1);
        plans(&mut remaining, id(1, 1), 3);
        remaining.complete(id(1, 1));
        for _ in 0..90 {
            remaining.plan(id(0, 1));
            assert!(remaining.replans() > 0);
        }
        // The trial works in its extra days now, and nobody knows how long.
        plans(&mut remaining, id(0, 1), 50);
        assert_eq!(remaining.replans(), 1);
        remaining.complete(id(0, 1));
        assert_eq!(remaining.replans(), 0);
    }

    #[test]
    fn a_schedule_without_an_mrp_run_is_less_work() {
        let mut settings = settings(300, &["weekly"]);
        settings.trials = 2;
        settings.policies[0].replan_days = 7;
        settings.policies[0].schedule_days = Some(1);
        let mut remaining = Remaining::new(&settings);
        // 43 MRP runs, and 257 schedules alone with 0.4 units each: 145.8 for each trial.
        assert_eq!(remaining.replans(), 292);
        plans(&mut remaining, id(0, 1), 8);
        // Two MRP runs and six schedules alone.
        assert_eq!(remaining.only_schedules(), 6);
        assert_eq!(remaining.replans(), 288);
        plans(&mut remaining, id(0, 1), 292);
        // The trial works in its extra days: 2 MRP runs and 12 schedules alone are 6.8 units.
        plans(&mut remaining, id(0, 1), 14);
        remaining.complete(id(0, 1));
        assert_eq!(remaining.only_schedules(), 257 + 12);
        assert_eq!(remaining.replans(), 153);
        // The next trial counts again from its first MRP run.
        plans(&mut remaining, id(0, 2), 1);
        assert_eq!(remaining.only_schedules(), 257 + 12);
        remaining.skip(id(0, 2));
        assert_eq!(remaining.replans(), 0);
    }

    #[test]
    fn a_failed_trial_changes_no_average() {
        let mut remaining = two_policies(3);
        plans(&mut remaining, id(0, 1), 5);
        remaining.skip(id(0, 1));
        assert_eq!(remaining.replans(), 2 * 90 + 3 * 3);
        remaining.skip(id(0, 2));
        remaining.skip(id(0, 3));
        assert_eq!(remaining.replans(), 3 * 3);
    }
}
