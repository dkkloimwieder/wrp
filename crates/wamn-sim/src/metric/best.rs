//! The distance of each policy to the best one.
//!
//! The best policy of a condition has the best mean and not the best single
//! trials, because the best value of each trial contains luck. For the days late, a
//! trial with all lines on time counts as 0 days.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;
use serde::Serialize;

use super::compare::width;
use super::read::{CaseSide, Cell, Group, Plan};
use super::{Better, MetricStatistic};
use crate::store::CaseNumbers as Case;

/// The best policies of one metric.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BestPolicies {
    /// The key of the metric.
    pub metric: &'static str,
    /// Number of policies with a mean.
    pub policies: usize,
    /// The best policy of each condition that has one.
    pub best: Vec<BestPolicy>,
    /// The largest distance of each selected policy, the smallest one first.
    pub largest: Vec<LargestDistance>,
}

/// The policy with the best mean in a condition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BestPolicy {
    /// The number of the condition.
    pub condition: u32,
    /// The number of the policy, the lowest one if several have this mean.
    pub policy: u32,
    /// Its mean, with 0 days late for each trial with all lines on time.
    pub mean: Cell,
}

/// The largest distance of a policy over the selected conditions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LargestDistance {
    /// The number of the policy.
    pub policy: u32,
    /// The distance, or null if the policy has no mean in one of the conditions.
    pub distance: Cell,
    /// The first condition with this distance.
    pub condition: Option<u32>,
}

/// Replaces the means by the distances to the best mean of the same condition.
///
/// The cells of the statistic must have the means. Returns nothing if the request
/// does not ask for the distance.
pub(super) fn distances(
    plan: &Plan,
    groups: &[Group],
    cells: &mut [Option<Decimal>],
) -> Option<Vec<BestPolicies>> {
    let query = &plan.query;
    let mut names = query.statistics.iter().flatten();
    let name = names.position(|row| *row == MetricStatistic::DistanceToBest)?;
    let width = width(query);
    let stride = query.metrics.len() * width;
    let failed = plan.failed.iter().filter(|row| row.side == CaseSide::Shown);
    let failed = failed.map(|row| Case {
        policy: row.policy,
        condition: row.condition,
    });
    let selected: BTreeSet<_> = plan.cases.iter().copied().chain(failed).collect();
    let metrics = query.metrics.iter().enumerate().map(|(place, metric)| {
        let slot = |row: usize| row * stride + place * width + name;
        let mut best = BTreeMap::<u32, (Decimal, u32)>::new();
        let mut policies = BTreeSet::new();
        let mut means = BTreeMap::new();
        for (row, group) in groups.iter().enumerate() {
            let Some((case, mean)) = plan.case_of(group).zip(cells[slot(row)]) else {
                continue;
            };
            means.insert(case, (row, mean));
            policies.insert(case.policy);
            let found = best.entry(case.condition).or_insert((mean, case.policy));
            let better = match metric.better {
                Some(Better::Higher) => mean > found.0,
                _ => mean < found.0,
            };
            if better || (mean == found.0 && case.policy < found.1) {
                *found = (mean, case.policy);
            }
        }
        let mut distances = BTreeMap::new();
        for (case, (row, mean)) in means {
            let distance = mean.checked_sub(best[&case.condition].0);
            let distance = distance.map(|distance| distance.abs());
            cells[slot(row)] = distance;
            distances.insert(case, distance);
        }
        let mut largest = BTreeMap::<u32, Option<(Decimal, u32)>>::new();
        for case in &selected {
            let distance = distances.get(case).copied().flatten();
            let first = (Decimal::NEGATIVE_ONE, 0);
            let found = largest.entry(case.policy).or_insert(Some(first));
            // Without one mean, nobody knows the loss of the policy there.
            *found = found.zip(distance).map(|(found, distance)| {
                if distance > found.0 {
                    (distance, case.condition)
                } else {
                    found
                }
            });
        }
        let mut largest: Vec<_> = largest.into_iter().collect();
        largest.sort_by_key(|(policy, found)| (found.is_none(), found.map(|row| row.0), *policy));
        BestPolicies {
            metric: metric.key,
            policies: policies.len(),
            best: best
                .into_iter()
                .map(|(condition, (mean, policy))| BestPolicy {
                    condition,
                    policy,
                    mean: Cell::Value(Some(mean)),
                })
                .collect(),
            largest: largest
                .into_iter()
                .map(|(policy, found)| LargestDistance {
                    policy,
                    distance: Cell::Value(found.map(|row| row.0)),
                    condition: found.map(|row| row.1),
                })
                .collect(),
        }
    });
    Some(metrics.collect())
}
