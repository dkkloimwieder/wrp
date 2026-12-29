//! Statistics over the trials and the comparison with the first policy.
//!
//! A policy is compared with the first one only in the same condition.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::Serialize;

use crate::input::Case;
use crate::item_settings::ItemChange;
use crate::result::{
    CaseTrials, TRIAL_VALUES, TrialValues, ValueInfo, WORK_CENTER_VALUES, WorkCenterHours,
    round_stored,
};
use mrp_core::ExtKey;

/// The report of one policy in one condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseReport {
    /// The positions of the policy and of the condition.
    pub case: Case,
    /// The policy name.
    pub policy: String,
    /// The name of the condition.
    pub condition: String,
    /// The statistics, or the message of a failed case.
    pub outcome: Result<CaseStatistics, String>,
    /// What the item settings of the policy changed.
    pub item_changes: Vec<ItemChange>,
}

/// The statistics of one completed case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CaseStatistics {
    /// One statistic for each name in [TRIAL_VALUES].
    pub values: BTreeMap<&'static str, Statistic>,
    /// One entry for each work center, in the order of the IDs.
    pub work_centers: Vec<WorkCenterReport>,
    /// Comparison with the first policy in the same condition.
    ///
    /// Absent for the first policy, for a run with one trial, and if the first
    /// policy failed in this condition.
    pub compared_with_first: Option<Comparison>,
    /// Extra days and open lines. Absent for a run from before the extra days.
    pub extra_days: Option<ExtraDays>,
}

/// The extra days of all trials of a case, and the lines that were still open after them.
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

/// The statistics of one work center in one case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkCenterReport {
    /// The work center.
    pub work_center_id: ExtKey,
    /// One statistic for each name in [WORK_CENTER_VALUES].
    #[serde(flatten)]
    pub values: BTreeMap<&'static str, Statistic>,
}

/// One value over all trials of a case.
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

/// In how many trials a policy was better than the first policy, and by how much.
///
/// Each trial is compared with the same trial of the first policy in the same
/// condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Comparison {
    /// Fewer missed lines are better.
    pub missed_lines: Outcomes,
    /// More lines on time are better.
    pub lines_on_time: Outcomes,
    /// Fewer lines not shipped are better.
    pub lines_not_shipped: Outcomes,
    /// Fewer days late are better. A trial with all lines on time counts as 0 days.
    pub average_days_late_all: Outcomes,
    /// A lower average stock value is better.
    pub stock_value: Outcomes,
    /// Fewer setup hours are better.
    pub setup_hours: Outcomes,
}

/// Number of trials for each outcome of a comparison, and the size of the differences.
///
/// A difference is the value of the policy minus the value of the first policy in one trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Outcomes {
    /// Trials with a better value than the first policy.
    pub better: u32,
    /// Trials with the same value.
    pub equal: u32,
    /// Trials with a worse value.
    pub worse: u32,
    /// The mean of the differences, rounded to six places.
    pub mean: Option<Decimal>,
    /// The difference at 10 percent by nearest rank.
    pub p10: Option<Decimal>,
    /// The difference at 90 percent by nearest rank.
    pub p90: Option<Decimal>,
}

/// Calculates the report of all cases in their order.
///
/// All values are first rounded to six places. The report of a result is
/// therefore equal to the report of the stored rows of that result.
///
/// # Panics
///
/// Panics if the completed cases do not have the same number of trials, at least
/// one. [crate::result::validate_cases] refuses such a result.
#[must_use]
pub fn report(cases: &[CaseTrials]) -> Vec<CaseReport> {
    let mut completed = cases.iter().filter_map(|row| row.outcome.as_ref().ok());
    let count = completed.next().map_or(1, Vec::len);
    assert!(count > 0, "a case without trials has no report");
    let first: BTreeMap<_, _> = cases
        .iter()
        .filter(|row| row.case.policy == 0)
        .filter_map(|row| Some((row.case.condition, row.outcome.as_ref().ok()?)))
        .collect();
    let calculate = |row: &CaseTrials, trials: &Vec<TrialValues>| {
        assert_eq!(
            trials.len(),
            count,
            "policy {:?} has another number of trials in condition {:?}",
            row.policy,
            row.condition
        );
        let first = first.get(&row.case.condition);
        CaseStatistics {
            values: statistics(TRIAL_VALUES, &trials.iter().collect::<Vec<_>>()),
            work_centers: work_centers(trials),
            compared_with_first: first
                .filter(|_| row.case.policy > 0 && count > 1)
                .map(|first| compare(first, trials)),
            extra_days: extra_days(trials),
        }
    };
    cases
        .iter()
        .map(|row| CaseReport {
            case: row.case,
            policy: row.policy.clone(),
            condition: row.condition.clone(),
            item_changes: row.item_changes.clone(),
            outcome: match &row.outcome {
                Ok(trials) => Ok(calculate(row, trials)),
                Err(message) => Err(message.clone()),
            },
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

/// Describes the lines that were still open after the last extra day, one text for each case.
///
/// A run without extra days has no such text.
#[must_use]
pub fn open_line_warnings(cases: &[CaseTrials]) -> Vec<String> {
    let several = cases.iter().any(|row| row.case.condition > 0);
    case_warnings(cases, several)
}

/// Gives the open line warnings of a subset of cases in a run.
#[must_use]
pub fn case_warnings(cases: &[CaseTrials], several: bool) -> Vec<String> {
    let texts = cases.iter().filter_map(|row| {
        let all = row.outcome.as_ref().ok()?;
        let open = all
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
        let place = match all.len() {
            1 => String::new(),
            all => format!(" in the worst trial. {trials} of {all} trials had an open line"),
        };
        let case = case_name(&row.policy, several.then_some(&*row.condition));
        Some(format!(
            "{case}: {lines} still not shipped after {days} extra day{ending}{place}."
        ))
    });
    texts.collect()
}

/// Names a case at the start of a warning. A run with one condition does not name it.
pub(crate) fn case_name(policy: &str, condition: Option<&str>) -> String {
    match condition {
        Some(condition) => format!("Policy {policy}, condition {condition}"),
        None => format!("Policy {policy}"),
    }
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

/// Returns both ends of the 95 percent range of the mean, rounded to six places.
///
/// The range says how exact the mean is. It does not say where the value of a single
/// trial lies. It is absent below five values, or if a number is too large.
#[must_use]
pub fn mean_range(values: &[Decimal]) -> Option<(Decimal, Decimal)> {
    if values.len() < 5 {
        return None;
    }
    let count = Decimal::from(values.len());
    let add = |sum: Decimal, value: Decimal| sum.checked_add(value);
    let sum = values.iter().try_fold(Decimal::ZERO, |s, v| add(s, *v))?;
    let mean = sum.checked_div(count)?;
    let squares = values.iter().try_fold(Decimal::ZERO, |sum, value| {
        let distance = value.checked_sub(mean)?;
        add(sum, distance.checked_mul(distance)?)
    })?;
    let free = count - Decimal::ONE;
    let error = square_root(squares.checked_div(free.checked_mul(count)?)?)?;
    let half = student(free).checked_mul(error)?;
    let ends = (mean.checked_sub(half)?, mean.checked_add(half)?);
    Some((round_stored(ends.0), round_stored(ends.1)))
}

/// Returns the value of the t distribution at 97.5 percent from four degrees of freedom on.
///
/// This is the series of Cornish and Fisher. Its error is below 0.001.
fn student(free: Decimal) -> Decimal {
    let terms = [
        1_589_534_056,
        2_555_849_683,
        2_822_498_618,
        2_372_271_232,
        1_959_963_985,
    ];
    let terms = terms.map(|billionths: i64| Decimal::new(billionths, 9));
    terms
        .iter()
        .fold(Decimal::ZERO, |sum, term| sum / free + term)
}

fn square_root(value: Decimal) -> Option<Decimal> {
    if value <= Decimal::ZERO {
        return Some(Decimal::ZERO);
    }
    // Newton's method starts above the root and falls until the last digit is right.
    let mut root = value.max(Decimal::ONE);
    loop {
        let next = root.checked_add(value.checked_div(root)?)? / Decimal::TWO;
        if next >= root {
            return Some(root);
        }
        root = next;
    }
}

/// The differences of two sides in the trials that have a value on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Differences {
    /// The statistics of the differences.
    pub summary: Summary,
    /// The sum of the base in the same trials, absent without a trial or if it is too large.
    pub base_total: Option<Decimal>,
}

/// Compares the two values of each trial, the shown one first and then its base.
///
/// A difference is above zero if the shown value is higher. Give only the
/// trials with both values.
#[must_use]
pub fn differences(pairs: impl IntoIterator<Item = (Decimal, Decimal)>) -> Differences {
    let mut found = Vec::new();
    let mut base_total = None;
    for (shown, base) in pairs {
        // Every stored value is far below the limit of a decimal number.
        if let Some(difference) = shown.checked_sub(base) {
            base_total = match (found.is_empty(), base_total) {
                (true, _) => Some(base),
                (false, total) => total.and_then(|total: Decimal| total.checked_add(base)),
            };
            found.push(difference);
        }
    }
    Differences {
        summary: summary(found),
        base_total,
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
    let outcomes = |better: Ordering, value: fn(&TrialValues) -> Decimal| {
        let pairs = policy.iter().zip(first);
        let pairs = pairs.map(|(trial, base)| (value(trial), value(base)));
        let found = differences(pairs.clone()).summary;
        let mut outcomes = Outcomes {
            mean: found.mean.map(|value| value.normalize()),
            p10: found.p10.map(|value| value.normalize()),
            p90: found.p90.map(|value| value.normalize()),
            ..Outcomes::default()
        };
        for (shown, base) in pairs {
            let counter = match shown.cmp(&base) {
                Ordering::Equal => &mut outcomes.equal,
                order if order == better => &mut outcomes.better,
                _ => &mut outcomes.worse,
            };
            *counter += 1;
        }
        outcomes
    };
    let lower = |value| outcomes(Ordering::Less, value);
    Comparison {
        missed_lines: lower(|trial| trial.missed_lines().into()),
        lines_on_time: outcomes(Ordering::Greater, |trial| trial.lines_on_time.into()),
        lines_not_shipped: lower(|trial| trial.lines_not_shipped.into()),
        average_days_late_all: lower(|trial| {
            round_stored(trial.average_days_late_all().unwrap_or_default())
        }),
        stock_value: lower(|trial| round_stored(trial.stock_value_avg)),
        setup_hours: lower(|trial| round_stored(trial.setup_hours)),
    }
}
