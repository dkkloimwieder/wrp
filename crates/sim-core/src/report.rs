//! Statistics over the trials and the comparison with the first policy.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::Serialize;

use crate::result::{
    PolicyTrials, TRIAL_VALUES, TrialValues, ValueInfo, WORK_CENTER_VALUES, WorkCenterHours,
    round_stored,
};
use mrp_core::ExtKey;

/// The report of one policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PolicyReport {
    /// The policy name.
    pub name: String,
    /// One statistic for each name in [TRIAL_VALUES].
    pub values: BTreeMap<&'static str, Statistic>,
    /// One entry for each work center, in the order of the IDs.
    pub work_centers: Vec<WorkCenterReport>,
    /// Absent for the first policy and for a run with one trial.
    pub compared_with_first: Option<Comparison>,
    /// Absent for a run from before the extra days.
    pub extra_days: Option<ExtraDays>,
}

/// The extra days of all trials of a policy, and the lines that were still open after them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ExtraDays {
    /// Mean number of extra days, rounded to six places.
    pub mean: Decimal,
    /// Highest number of extra days of a trial.
    pub max: u32,
    /// Mean number of lines that were not shipped, rounded to six places.
    pub open_lines_mean: Decimal,
    /// Highest number of lines that were not shipped in a trial.
    pub open_lines_max: u32,
}

/// The statistics of one work center under one policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkCenterReport {
    /// The work center.
    pub work_center_id: ExtKey,
    /// One statistic for each name in [WORK_CENTER_VALUES].
    #[serde(flatten)]
    pub values: BTreeMap<&'static str, Statistic>,
}

/// One value over all trials of a policy.
///
/// A value can be absent in a trial. An example is the average of the days
/// late if no line was shipped late.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Statistic {
    /// The run has one trial.
    Single {
        /// The value of the trial, absent if the trial has none.
        value: Option<Decimal>,
    },
    /// The run has several trials.
    ///
    /// Only trials with the value count. All four numbers are absent if no
    /// trial has it.
    Several {
        /// The mean, rounded to six places.
        mean: Option<Decimal>,
        /// The value at 10 percent by nearest rank.
        p10: Option<Decimal>,
        /// The value at 50 percent by nearest rank.
        p50: Option<Decimal>,
        /// The value at 90 percent by nearest rank.
        p90: Option<Decimal>,
        /// The number of trials with the value.
        trials_with_value: usize,
    },
}

/// In how many trials a policy was better than the first policy.
///
/// Each trial is compared with the same trial of the first policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Comparison {
    /// Fewer missed lines are better.
    pub missed_lines: Outcomes,
    /// A lower average stock value is better.
    pub stock_value: Outcomes,
    /// Fewer setup hours are better.
    pub setup_hours: Outcomes,
}

/// Number of trials for each outcome of a comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Outcomes {
    /// Trials with a better value than the first policy.
    pub better: u32,
    /// Trials with the same value.
    pub equal: u32,
    /// Trials with a worse value.
    pub worse: u32,
}

/// Calculates the report of all policies in their order.
///
/// All values are first rounded to six places. The report of a result is
/// therefore equal to the report of the stored rows of that result.
///
/// # Panics
///
/// Panics if the policies do not have the same number of trials, at least
/// one. [crate::result::validate_trials] refuses such a result.
#[must_use]
pub fn report(policies: &[PolicyTrials]) -> Vec<PolicyReport> {
    let Some(first) = policies.first() else {
        return Vec::new();
    };
    let count = first.trials.len();
    assert!(count > 0, "a policy without trials has no report");
    policies
        .iter()
        .enumerate()
        .map(|(index, policy)| {
            assert_eq!(
                policy.trials.len(),
                count,
                "policy {:?} has another number of trials",
                policy.name
            );
            PolicyReport {
                name: policy.name.clone(),
                values: statistics(TRIAL_VALUES, &policy.trials.iter().collect::<Vec<_>>()),
                work_centers: work_centers(&policy.trials),
                compared_with_first: (index > 0 && count > 1)
                    .then(|| compare(&first.trials, &policy.trials)),
                extra_days: extra_days(&policy.trials),
            }
        })
        .collect()
}

fn extra_days(trials: &[TrialValues]) -> Option<ExtraDays> {
    let days: Vec<u32> = trials
        .iter()
        .map(|trial| trial.extra_days)
        .collect::<Option<_>>()?;
    let open: Vec<u32> = trials.iter().map(|trial| trial.lines_not_shipped).collect();
    let average =
        |counts: &[u32]| summary(counts.iter().copied().map(Decimal::from).collect()).mean;
    Some(ExtraDays {
        mean: average(&days)?,
        max: days.iter().copied().max()?,
        open_lines_mean: average(&open)?,
        open_lines_max: open.iter().copied().max()?,
    })
}

/// Describes the lines that were still open after the last extra day, one text for each policy.
///
/// A run without extra days has no such text.
#[must_use]
pub fn open_line_warnings(policies: &[PolicyTrials]) -> Vec<String> {
    let policies = policies.iter().filter_map(|policy| {
        let open = policy
            .trials
            .iter()
            .filter(|trial| trial.lines_not_shipped > 0 && trial.extra_days > Some(0));
        let trials = open.clone().count();
        let lines = open.clone().map(|trial| trial.lines_not_shipped).max()?;
        let days = open.filter_map(|trial| trial.extra_days).max()?;
        let lines = match lines {
            1 => "1 sales line was".to_owned(),
            _ => format!("{lines} sales lines were"),
        };
        let ending = if days == 1 { "" } else { "s" };
        let place = match policy.trials.len() {
            1 => String::new(),
            all => format!(" in the worst trial. {trials} of {all} trials had an open line"),
        };
        Some(format!(
            "Policy {}: {lines} still not shipped after {days} extra day{ending}{place}.",
            policy.name
        ))
    });
    policies.collect()
}

fn work_centers(trials: &[TrialValues]) -> Vec<WorkCenterReport> {
    let mut entries: BTreeMap<&ExtKey, Vec<&WorkCenterHours>> = BTreeMap::new();
    for hours in trials.iter().flat_map(|trial| &trial.work_centers) {
        entries
            .entry(&hours.work_center_id)
            .or_default()
            .push(hours);
    }
    entries
        .into_iter()
        .map(|(id, hours)| WorkCenterReport {
            work_center_id: id.clone(),
            values: statistics(WORK_CENTER_VALUES, &hours),
        })
        .collect()
}

// Takes one entry for each trial.
fn statistics<T>(infos: &[ValueInfo<T>], entries: &[&T]) -> BTreeMap<&'static str, Statistic> {
    infos
        .iter()
        .map(|info| {
            let values = entries.iter().filter_map(|entry| info.read(entry));
            let values = summary(values.collect());
            let statistic = if entries.len() == 1 {
                Statistic::Single { value: values.max }
            } else {
                Statistic::Several {
                    mean: values.mean,
                    p10: values.p10,
                    p50: values.p50,
                    p90: values.p90,
                    trials_with_value: values.count,
                }
            };
            (info.name, statistic)
        })
        .collect()
}

/// Every statistic of the values of some trials. All are absent without a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// The mean, rounded to six places.
    pub mean: Option<Decimal>,
    /// The lowest value.
    pub min: Option<Decimal>,
    /// The value at 10 percent by nearest rank.
    pub p10: Option<Decimal>,
    /// The value at 25 percent by nearest rank.
    pub p25: Option<Decimal>,
    /// The value at 50 percent by nearest rank.
    pub p50: Option<Decimal>,
    /// The value at 75 percent by nearest rank.
    pub p75: Option<Decimal>,
    /// The value at 90 percent by nearest rank.
    pub p90: Option<Decimal>,
    /// The highest value.
    pub max: Option<Decimal>,
    /// The sum, also absent if it is too large.
    pub sum: Option<Decimal>,
    /// The number of values.
    pub count: usize,
}

/// Calculates the statistics of one value for each trial that has it.
///
/// The report and every chart use this function, so they show the same digits.
#[must_use]
pub fn summary(mut values: Vec<Decimal>) -> Summary {
    values.sort_unstable();
    let rank = |percent| (!values.is_empty()).then(|| nearest_rank(&values, percent));
    let mut sum = values.first().map(|_| Decimal::ZERO);
    for value in &values {
        sum = sum.and_then(|sum| sum.checked_add(*value));
    }
    Summary {
        mean: sum.and_then(|sum| Some(round_stored(sum.checked_div(values.len().into())?))),
        min: values.first().copied(),
        p10: rank(10),
        p25: rank(25),
        p50: rank(50),
        p75: rank(75),
        p90: rank(90),
        max: values.last().copied(),
        sum,
        count: values.len(),
    }
}

/// Takes the value with the number ceil(percent * n / 100) of n sorted values.
///
/// # Panics
///
/// Panics if there is no value or if the percent value is not from 1 to 100.
#[must_use]
pub fn nearest_rank(sorted: &[Decimal], percent: usize) -> Decimal {
    assert!(
        !sorted.is_empty() && (1..=100).contains(&percent),
        "a nearest rank needs a value and a percent value from 1 to 100"
    );
    sorted[(percent * sorted.len()).div_ceil(100) - 1]
}

fn compare(first: &[TrialValues], policy: &[TrialValues]) -> Comparison {
    let count = |value: fn(&TrialValues) -> Decimal| {
        let mut outcomes = Outcomes::default();
        for (base, trial) in first.iter().zip(policy) {
            let counter = match value(trial).cmp(&value(base)) {
                Ordering::Less => &mut outcomes.better,
                Ordering::Equal => &mut outcomes.equal,
                Ordering::Greater => &mut outcomes.worse,
            };
            *counter += 1;
        }
        outcomes
    };
    Comparison {
        missed_lines: count(|trial| trial.missed_lines().into()),
        stock_value: count(|trial| round_stored(trial.stock_value_avg)),
        setup_hours: count(|trial| round_stored(trial.setup_hours)),
    }
}
