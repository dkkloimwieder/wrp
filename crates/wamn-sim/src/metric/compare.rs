//! The rows of a case beside those of its base.
//!
//! Both sides first become one value for each group, metric and trial. Then
//! each statistic exists three times: of the shown side, of the base and of
//! the difference. The percent values follow from them for each row.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rust_decimal::Decimal;
use sim_core::report::{Differences, Summary, differences, mean_range, summary};
use sim_core::result::round_stored;

use super::read::{Group, Plan, Table};
use super::{DifferenceType, Dimension, Faults, Metric, MetricFaultCode, MetricStatistic, Query};
use crate::store::CaseNumbers as Case;
use crate::{Error, error};

/// Most rows of an answer with a base or with daily values, before it is cut into pages.
///
/// The service keeps all rows in memory. A chart has a few thousand points, and even
/// 1,000 items by day for 90 days in 5 policies have 450,000 rows.
pub(crate) const MAX_ROWS: usize = 500_000;

/// The value of a metric in one group and trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Found {
    Missing,
    /// All lines of the group shipped on time. Such a trial has no average of the
    /// days late. In a difference it counts as 0 days, or the best trials disappear.
    /// A line that did not ship has unknown days late, so its trial is not compared.
    AllOnTime,
    Value(Decimal),
}

impl From<Option<Decimal>> for Found {
    fn from(value: Option<Decimal>) -> Self {
        value.map_or(Self::Missing, Self::Value)
    }
}

impl Found {
    pub(super) fn value(self) -> Option<Decimal> {
        match self {
            Self::Value(value) => Some(value),
            Self::Missing | Self::AllOnTime => None,
        }
    }

    pub(super) fn compared(self) -> Option<Decimal> {
        match self {
            Self::AllOnTime => Some(Decimal::ZERO),
            other => other.value(),
        }
    }
}

/// A group of one side in each selected trial.
#[derive(Debug)]
pub(super) struct Values {
    /// Whether the trial has anything in the group.
    pub(super) facts: Vec<bool>,
    /// The trials of one metric after those of the other.
    pub(super) found: Vec<Found>,
}

/// The groups of one case. The places of the policy and the condition are zero.
pub(super) type Side = BTreeMap<Group, Values>;

/// What a value of a row describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    Shown,
    Base,
    Difference,
    Percent,
}

/// Returns the number of cells of one metric in a row.
///
/// With a base these are the statistics of the shown side, of the base and of
/// the difference. The sum of the differences, the sum of the base in the same
/// trials and their number follow, because the percent values need them.
pub(super) fn width(query: &Query) -> usize {
    let names = query.statistics.as_ref().map_or(1, Vec::len);
    if query.base.is_some() {
        3 * names + 3
    } else {
        names
    }
}

/// Returns the range of the mean if the request needs it.
fn range(query: &Query, values: &[Decimal]) -> Option<(Decimal, Decimal)> {
    let ends = [MetricStatistic::MeanLow, MetricStatistic::MeanHigh];
    let mut statistics = query.statistics.iter().flatten();
    let wanted = statistics.any(|statistic| ends.contains(statistic));
    wanted.then(|| mean_range(values)).flatten()
}

/// Returns the mean for the distance to the best policy if the request needs it.
///
/// A trial with all lines on time counts as 0 days, as in a difference. Otherwise
/// the best policy has no mean. If no line of a policy shipped late but a trial has an
/// unknown value, a line did not ship. Then the mean is unknown.
fn distance_mean(query: &Query, side: &[Found]) -> Option<Decimal> {
    let mut statistics = query.statistics.iter().flatten();
    let wanted = statistics.any(|row| *row == MetricStatistic::DistanceToBest);
    let has_value = side.iter().any(|found| found.value().is_some());
    if !wanted || (!has_value && side.contains(&Found::Missing)) {
        return None;
    }
    let values = side.iter().filter_map(|found| found.compared());
    summary(values.collect()).mean
}

fn statistics(
    query: &Query,
    summary: &Summary,
    range: Option<(Decimal, Decimal)>,
    distance: Option<Decimal>,
) -> Vec<Option<Decimal>> {
    let Some(statistics) = &query.statistics else {
        // A row of a single trial has only this value.
        return vec![summary.max];
    };
    let statistics = statistics.iter();
    let cells = statistics.map(|statistic| match statistic {
        MetricStatistic::Mean => summary.mean,
        // The distance needs the means of all policies, so it replaces them later.
        MetricStatistic::DistanceToBest => distance,
        MetricStatistic::MeanLow => range.map(|ends| ends.0),
        MetricStatistic::MeanHigh => range.map(|ends| ends.1),
        MetricStatistic::Min => summary.min,
        MetricStatistic::P10 => summary.p10,
        MetricStatistic::P25 => summary.p25,
        MetricStatistic::P50 => summary.p50,
        MetricStatistic::P75 => summary.p75,
        MetricStatistic::P90 => summary.p90,
        MetricStatistic::Max => summary.max,
        MetricStatistic::Sum => summary.sum,
        MetricStatistic::Count => Some(summary.count.into()),
    });
    cells.collect()
}

/// Calculates the cells of one metric from the values of the trials.
///
/// Without a base in the request there are only those of the shown side. If the
/// base has no results, its cells are empty.
pub(super) fn cells(
    query: &Query,
    shown: &[Found],
    base: Option<&[Found]>,
) -> Vec<Option<Decimal>> {
    let of_side = |side: &[Found]| {
        let values: Vec<_> = side.iter().filter_map(|found| found.value()).collect();
        let range = range(query, &values);
        statistics(query, &summary(values), range, distance_mean(query, side))
    };
    let mut cells = of_side(shown);
    let (Some(request), Some(base)) = (&query.base, base) else {
        cells.resize(width(query), None);
        return cells;
    };
    let of_base = of_side(base);
    match request.difference {
        DifferenceType::ByTrial => {
            let pairs = shown.iter().zip(base);
            let pairs = pairs.filter_map(|(a, b)| Some((a.compared()?, b.compared()?)));
            let pairs: Vec<_> = pairs.collect();
            let single = pairs.iter().filter_map(|(a, b)| a.checked_sub(*b));
            let range = range(query, &single.collect::<Vec<_>>());
            let Differences {
                summary,
                base_total,
            } = differences(pairs);
            cells.extend(of_base);
            cells.extend(statistics(query, &summary, range, None));
            cells.extend([summary.sum, base_total, Some(summary.count.into())]);
        }
        DifferenceType::OfStatistics => {
            let names = query.statistics.iter().flatten();
            let pairs = cells.iter().zip(&of_base).zip(names);
            let differences: Vec<_> = pairs
                .map(|((shown, base), statistic)| match statistic {
                    // Two numbers of trials have no useful difference.
                    MetricStatistic::Count => None,
                    _ => shown.as_ref()?.checked_sub((*base)?),
                })
                .collect();
            cells.extend(of_base);
            cells.extend(differences);
            cells.resize(width(query), None);
        }
    }
    cells
}

/// Reads one value of a metric from its cells in a row.
pub(super) fn cell(
    query: &Query,
    cells: &[Option<Decimal>],
    part: Part,
    name: usize,
) -> Option<Decimal> {
    let names = query.statistics.as_ref().map_or(1, Vec::len);
    let of_part = |part: usize| cells.get(part * names + name).copied().flatten();
    match part {
        Part::Shown => of_part(0),
        Part::Base => of_part(1),
        Part::Difference => of_part(2),
        Part::Percent => {
            let base = query.base.as_ref()?;
            if base.difference == DifferenceType::OfStatistics {
                return percent(of_part(2)?, of_part(1)?, Decimal::ONE);
            }
            let [total, base_total, count] = *cells.last_chunk()?;
            match query.statistics.as_ref().map(|rows| rows[name]) {
                // The number of trials cancels out, so these two lose no digit.
                None | Some(MetricStatistic::Mean | MetricStatistic::Sum) => {
                    percent(total?, base_total?, Decimal::ONE)
                }
                Some(MetricStatistic::Count) => None,
                // All other statistics of a row have the mean of the base as their base.
                Some(_) => percent(of_part(2)?, base_total?, count?),
            }
        }
    }
}

/// Returns the difference in percent of the amount of `total / count`.
fn percent(difference: Decimal, total: Decimal, count: Decimal) -> Option<Decimal> {
    let part = difference.checked_mul(count)?.checked_mul(100.into())?;
    part.checked_div(total.abs()).map(round_stored)
}

/// Returns the values of a group that a side does not have.
///
/// A count and a sum have zero. An average has no value.
fn absent(metric: &Metric, trials: usize) -> Vec<Found> {
    let found = if metric.is_sum() {
        Found::Value(Decimal::ZERO)
    } else {
        Found::Missing
    };
    vec![found; trials]
}

/// Returns the cells of a row that a source does not have.
pub(super) fn blank(query: &Query, trials: usize, has_base: bool) -> Vec<Option<Decimal>> {
    // A row of a single trial has one value.
    let trials = if query.statistics.is_some() {
        trials
    } else {
        1
    };
    let metrics = query.metrics.iter();
    metrics
        .flat_map(|metric| {
            let zero = absent(metric, trials);
            cells(query, &zero, has_base.then_some(&zero))
        })
        .collect()
}

impl Plan {
    /// Returns the base of a case.
    pub(super) fn base_of(&self, case: Case) -> Option<Case> {
        let base = self.query.base.as_ref()?;
        Some(Case {
            policy: base.policy.unwrap_or(case.policy),
            condition: base.condition.unwrap_or(case.condition),
        })
    }

    /// Returns the cases in an order that puts those with the same base together.
    ///
    /// So only one base is in memory.
    pub(super) fn cases_by_base(&self) -> Vec<Case> {
        let mut cases = self.cases.clone();
        cases.sort_by_key(|case| (self.base_of(*case), *case));
        cases
    }

    /// Returns the case that a row shows, or the only one.
    pub(super) fn case_of(&self, group: &Group) -> Option<Case> {
        let number = |dimension: Dimension| {
            let place = self.query.by.iter().position(|row| *row == dimension);
            place.map(|place| group[place])
        };
        let only = self.cases.first()?;
        Some(Case {
            policy: number(Dimension::Policy).unwrap_or(only.policy),
            condition: number(Dimension::Condition).unwrap_or(only.condition),
        })
    }

    /// Whether the base of a row has results.
    pub(super) fn has_base(&self, group: &Group) -> bool {
        let base = self.case_of(group).and_then(|case| self.base_of(case));
        base.is_some_and(|base| !self.without_results.contains(&base))
    }
}

impl Table {
    /// Adds the rows of a case with their differences to the base.
    ///
    /// A group of only one side has a row too. Without a base, its results are
    /// missing, and the rows keep their own values.
    pub(super) fn compare(&mut self, case: Case, shown: &Side, base: Option<&Side>) {
        let plan = Arc::clone(&self.plan);
        let query = &plan.query;
        let keys: BTreeSet<_> = shown
            .keys()
            .chain(base.into_iter().flatten().map(|row| row.0))
            .collect();
        let trials = self.trials.len();
        let none: Vec<_> = self
            .metrics
            .iter()
            .flat_map(|metric| absent(metric, trials))
            .collect();
        for key in keys {
            let mut group = *key;
            for (place, dimension) in group.iter_mut().zip(&query.by) {
                match dimension {
                    Dimension::Policy => *place = case.policy,
                    Dimension::Condition => *place = case.condition,
                    _ => {}
                }
            }
            let sides = [shown.get(key), base.and_then(|base| base.get(key))];
            // Empty classes supply a comparison value only if the other side has facts.
            if query.keeps_empty && !sides.iter().flatten().any(|v| v.facts.iter().any(|f| *f)) {
                continue;
            }
            let [one, other] = sides.map(|side| side.map_or(&none, |side| &side.found));
            // The values of a metric in some trials, by their positions.
            let mut add = |group: Group, from: usize, until: usize| {
                self.groups.push(group);
                for metric in 0..self.metrics.len() {
                    let range = metric * trials + from..metric * trials + until;
                    let other = base.map(|_| &other[range.clone()]);
                    self.cells.extend(cells(query, &one[range], other));
                }
            };
            let Some(place) = query.by.iter().position(|row| *row == Dimension::Trial) else {
                add(group, 0, trials);
                continue;
            };
            for (index, trial) in self.trials.iter().enumerate() {
                let fact = |side: &Option<&Values>| side.is_some_and(|side| side.facts[index]);
                if sides.iter().any(fact) {
                    group[place] = u32::try_from(trial + 1).unwrap_or(u32::MAX);
                    add(group, index, index + 1);
                }
            }
            if self.groups.len() > MAX_ROWS {
                return;
            }
        }
    }
}

// An explicit default keeps the original limits for an existing grouping.
fn original_read(query: &Query, metric: &Metric) -> bool {
    if query.by.len() > super::LEGACY_DIMENSIONS
        || query.by.contains(&Dimension::Month)
        || query.filters.month != super::DateFilter::default()
    {
        return false;
    }
    if metric.choice.is_none() {
        return true;
    }
    let Some(original) = super::METRICS.iter().find(|m| m.key == metric.key) else {
        return false;
    };
    if metric.choice != super::units::default_unit(original).choice {
        return false;
    }
    if query.statistics.iter().flatten().any(|stat| {
        !original.statistics().contains(stat) && !original.total_statistics().contains(stat)
    }) {
        return false;
    }
    let filters = query.filters.used();
    let supported = original.dimensions();
    query.by.iter().all(|d| supported.contains(d))
        && filters.iter().all(|(_, d, _)| supported.contains(d))
        && original.required(false).iter().all(|d| {
            query.by.contains(d) || filters.iter().any(|(_, f, n)| f == d && *n == Some(1))
        })
}

/// Guards comparisons and newly supported reads before pagination.
pub(super) fn check_rows(query: &Query, rows: usize) -> Result<(), Error> {
    if rows <= MAX_ROWS
        || query.base.is_none() && query.metrics.iter().all(|m| original_read(query, m))
    {
        return Ok(());
    }
    let detail = if query.base.is_some() {
        "With a base this is the limit."
    } else {
        "The row limit applies before pagination."
    };
    Err(too_many_rows(format!(
        "The answer has more than {MAX_ROWS} rows. {detail} Select one policy or fewer dimensions."
    )))
}

/// Reports an answer whose rows need too much memory.
pub(crate) fn too_many_rows(message: String) -> Error {
    let mut faults = Faults(Vec::new());
    faults.add(MetricFaultCode::TooManyRows, "by", None, message, None);
    error::invalid_metric_request(faults.0)
}

#[cfg(test)]
mod tests {
    use super::{Query, check_rows};
    use crate::metric::{METRICS, units};

    #[test]
    fn explicit_default_keeps_legacy_page_limit() {
        let Some(metric) = METRICS.iter().find(|m| m.key == "lines_late") else {
            unreachable!("Missing sales metric")
        };
        let mut query = Query {
            metrics: vec![metric],
            by: vec![
                super::Dimension::Policy,
                super::Dimension::Line,
                super::Dimension::Trial,
            ],
            ..Query::default()
        };
        assert!(check_rows(&query, 600_000).is_ok());
        query.metrics[0] = units::default_unit(metric);
        assert!(check_rows(&query, 600_000).is_ok());
    }

    #[test]
    fn supply_trial_limit() -> Result<(), &'static str> {
        use super::{Dimension, MetricStatistic};
        let metric = METRICS
            .iter()
            .find(|m| m.key == "item_supply_cost")
            .ok_or("supply")?;
        let mut query = Query {
            metrics: vec![units::default_unit(metric)],
            by: vec![Dimension::Policy, Dimension::Item],
            statistics: Some(vec![MetricStatistic::P90]),
            ..Default::default()
        };
        assert!(check_rows(&query, 500_000).is_ok());
        let err = check_rows(&query, 501_000).err().ok_or("missing limit")?;
        assert_eq!(
            err.metric_faults()[0].code,
            super::MetricFaultCode::TooManyRows
        );
        query.statistics = Some(vec![MetricStatistic::Mean]);
        assert!(check_rows(&query, 501_000).is_ok());
        Ok(())
    }
}
