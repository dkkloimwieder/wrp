//! The number of replans that a run probably still makes.

use std::collections::BTreeMap;

use sim_core::input::Case;
use sim_core::runner::TrialId;
use sim_core::settings::RunSettings;

/// The open trials of a run and what they need.
///
/// Each open trial counts with the plans of its own policy until the last counted day.
/// Only the ended trials of the same case show how many extra days it needs. Without
/// one, it counts without extra days.
#[derive(Debug)]
pub(crate) struct Remaining {
    trials: u64,
    // Plans of one trial until the last counted day, for each policy.
    counted_plans: Vec<u64>,
    cases: BTreeMap<Case, Ended>,
    // Finished plans of the trials in work.
    working: BTreeMap<TrialId, u64>,
}

/// The ended trials of one case.
#[derive(Debug, Default)]
struct Ended {
    trials: u64,
    // Only these made all of the plans that they need.
    completed: u64,
    extra_plans: u64,
}

impl Remaining {
    pub(crate) fn new(settings: &RunSettings) -> Self {
        let policies = settings.policies.iter();
        let cases = (0..settings.policies.len()).flat_map(|policy| {
            let conditions = 0..settings.conditions.len();
            conditions.map(move |condition| (Case { policy, condition }, Ended::default()))
        });
        Self {
            trials: settings.trials.into(),
            counted_plans: policies
                .map(|policy| settings.counted_plans(policy))
                .collect(),
            cases: cases.collect(),
            working: BTreeMap::new(),
        }
    }

    /// Counts a finished plan.
    pub(crate) fn plan(&mut self, trial: TrialId) {
        *self.working.entry(trial).or_default() += 1;
    }

    /// Ends a trial with a result.
    pub(crate) fn complete(&mut self, trial: TrialId) {
        let made = self.working.remove(&trial).unwrap_or(0);
        let counted = self.counted(trial.case);
        let ended = self.cases.entry(trial.case).or_default();
        ended.trials += 1;
        ended.completed += 1;
        ended.extra_plans += made.saturating_sub(counted);
    }

    /// Ends a trial without a result. It tells nothing about the other ones.
    pub(crate) fn skip(&mut self, trial: TrialId) {
        self.working.remove(&trial);
        self.cases.entry(trial.case).or_default().trials += 1;
    }

    /// Returns the replans of all open trials, at least one for each of them.
    pub(crate) fn replans(&self) -> u64 {
        let expected = |case: Case| {
            let ended = self.cases.get(&case);
            let extra = ended.filter(|ended| ended.completed > 0);
            let extra = extra.map_or(0, |ended| ended.extra_plans.div_ceil(ended.completed));
            self.counted(case) + extra
        };
        let working = self.working.iter();
        // A trial can need more extra days than the ones before it.
        let working =
            working.map(|(trial, made)| expected(trial.case).saturating_sub(*made).max(1));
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
        working.chain(waiting).fold(0, u64::saturating_add)
    }

    fn counted(&self, case: Case) -> u64 {
        self.counted_plans.get(case.policy).copied().unwrap_or(0)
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
