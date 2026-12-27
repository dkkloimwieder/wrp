//! Late days of each sales line and what caused them.
//!
//! The main loop walks back from a late sale to its first order and gives the steps of this
//! path. This module divides the late days between the steps and adds them up. The booked
//! days of a line are always its late days.
//!
//! The path shows only the last thing that blocked. After its correction, another one can
//! appear.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use mrp_core::{ExtKey, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::SchedTime;
use serde::Serialize;

use crate::basis::CostBasis;
use crate::ids::SupplyKey;
use crate::input::Case;

/// Days are whole millionths, so no sum has a rounding error.
pub(crate) const MICROS: u64 = 1_000_000;
pub(crate) const DAY_S: u64 = 86_400;

/// Why days are late.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LateReason {
    /// A purchase came after its first promised date.
    LateDelivery,
    /// A transfer came after its first promised date.
    LateTransfer,
    /// Ready work waited for its station or for its planned start.
    StationWait,
    /// A station stopped during the work.
    Stop,
    /// Setup and run took longer than planned.
    SlowWork,
    /// MRP moved a lot because of missing hours.
    NoFreeHours,
    /// The first order of the path started too late.
    StartedTooLate,
}

impl LateReason {
    /// Every reason.
    pub const ALL: [Self; 7] = [
        Self::LateDelivery,
        Self::LateTransfer,
        Self::StationWait,
        Self::Stop,
        Self::SlowWork,
        Self::NoFreeHours,
        Self::StartedTooLate,
    ];

    fn is_goods(self) -> bool {
        matches!(self, Self::LateDelivery | Self::LateTransfer)
    }
}

/// What happened in a step of the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepType {
    /// From the order of a purchase to its arrival.
    Purchase,
    /// From the departure of a transfer to its arrival.
    Transfer,
    /// Received or finished goods are not usable yet.
    Processing,
    /// Ready work waits for its station.
    Wait,
    /// Setup and run of an operation.
    Work,
}

/// Late days with their reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReasonDays {
    /// Why the days are late.
    pub reason: LateReason,
    /// Millionths of a day.
    pub micros: u64,
}

/// One step of the path of a late sale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateStep {
    /// What happened.
    pub step: StepType,
    /// The order.
    pub order: SupplyKey,
    /// Item, site and pool of the order.
    pub node: Arc<PoolNodeKey>,
    /// Vendor of a purchase, if known.
    pub vendor_id: Option<ExtKey>,
    /// Site that sent a transfer.
    pub origin_site_location_id: Option<ExtKey>,
    /// Source and position in the route of an operation.
    pub operation: Option<(ExtKey, usize)>,
    /// Work center of the operation. [LateLine::name_work_centers] sets it.
    pub work_center_id: Option<ExtKey>,
    /// Start, absent if nobody knows the date of the order.
    pub start_at: Option<SchedTime>,
    /// End, or the end of the trial for an open step.
    pub end_at: SchedTime,
    /// End without the reasons of this step. Absent for goods in processing.
    pub normal_end_at: Option<SchedTime>,
    /// The late days of this step by reason.
    pub reasons: Vec<ReasonDays>,
}

/// Late days that no step has: a moved lot or a first order that started too late.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateRest {
    /// [LateReason::NoFreeHours] or [LateReason::StartedTooLate] with the days.
    pub days: ReasonDays,
    /// Item, site and pool of the order that started too late.
    pub node: Option<Arc<PoolNodeKey>>,
    /// Work center without free hours.
    pub work_center_id: Option<ExtKey>,
}

/// A late or open sales line of one trial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateLine {
    /// The sales line.
    pub line: ExtKey,
    /// Days from the need date to the shipment or to the last day.
    pub late_days: u32,
    /// Time of the shipment, absent if the line was not shipped.
    pub shipped_at: Option<SchedTime>,
    /// The path from the first order to the sale.
    pub steps: Vec<LateStep>,
    /// The late days without a step.
    pub rest: Vec<LateRest>,
}

/// Where the late days of a sum belong.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct LateKey {
    /// Why the days are late.
    pub reason: LateReason,
    /// Item of a purchase, a transfer or a first order.
    pub item_id: Option<ExtKey>,
    /// Its site.
    pub site_location_id: Option<ExtKey>,
    /// Vendor of a purchase, if known.
    pub vendor_id: Option<ExtKey>,
    /// Site that sent a transfer.
    pub origin_site_location_id: Option<ExtKey>,
    /// Work center of the other reasons.
    pub work_center_id: Option<ExtKey>,
}

/// The parts of the late days that no step has.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RestInput<'a> {
    /// Late days of a sale whose path has no extra time.
    pub(crate) without_extra: u32,
    /// Seconds in which the goods were there, but no plan gave them to the sale.
    pub(crate) gap_s: u64,
    /// The item of the sale.
    pub(crate) sold: &'a Arc<PoolNodeKey>,
    /// Days by which missing hours moved the lots of the path, the one next to the sale first.
    pub(crate) moved: &'a [(u32, ExtKey)],
    /// The item of the first order.
    pub(crate) first: &'a Arc<PoolNodeKey>,
}

fn micros(seconds: u64) -> u64 {
    // Half up. The oldest date is fewer than 2^43 seconds before the start.
    (seconds * MICROS * 2 + DAY_S) / (DAY_S * 2)
}

/// Divides the late days of a line between its steps and the rest.
///
/// The reasons of the steps have their extra seconds in place of the days. The steps have
/// the order of the path, the first one of the time first.
pub(crate) fn book(late_days: u32, steps: &mut [LateStep], rest: &RestInput<'_>) -> Vec<LateRest> {
    let all = u64::from(late_days) * MICROS;
    let reasons = steps.iter_mut().rev().flat_map(|step| &mut step.reasons);
    let mut reasons: Vec<_> = reasons.collect();
    for row in &mut reasons {
        row.micros = micros(row.micros);
    }
    let extra: u64 = reasons.iter().map(|row| row.micros).sum();
    let mut left = if extra == 0 {
        all
    } else {
        let without_extra = u64::from(rest.without_extra) * MICROS;
        all.saturating_sub(extra).min(without_extra)
    };
    share(all - left, extra, &mut reasons);

    let mut rows = Vec::new();
    let mut take = |reason, most: u64, node: Option<&Arc<_>>, center: Option<&ExtKey>| {
        let micros = most.min(left);
        left -= micros;
        if micros > 0 {
            rows.push(LateRest {
                days: ReasonDays { reason, micros },
                node: node.cloned(),
                work_center_id: center.cloned(),
            });
        }
    };
    let late = LateReason::StartedTooLate;
    take(late, micros(rest.gap_s), Some(rest.sold), None);
    for (days, center) in rest.moved {
        let days = u64::from(*days) * MICROS;
        take(LateReason::NoFreeHours, days, None, Some(center));
    }
    take(late, u64::MAX, Some(rest.first), None);
    rows
}

/// Gives each reason its part of the booked days in proportion to its extra time.
///
/// The missing units after rounding down go to the largest remainders, and among equal ones
/// to the step next to the sale.
fn share(booked: u64, extra: u64, reasons: &mut [&mut ReasonDays]) {
    if extra == 0 {
        return;
    }
    let (booked, extra) = (u128::from(booked), u128::from(extra));
    let mut remainders = Vec::with_capacity(reasons.len());
    let mut missing = booked;
    for (place, row) in reasons.iter_mut().enumerate() {
        let product = u128::from(row.micros) * booked;
        let units = product / extra;
        missing -= units;
        remainders.push((std::cmp::Reverse(product % extra), place));
        row.micros = u64::try_from(units).unwrap_or(u64::MAX);
    }
    remainders.sort_unstable();
    let missing = usize::try_from(missing).unwrap_or(usize::MAX);
    for (_, place) in remainders.into_iter().take(missing) {
        reasons[place].micros += 1;
    }
}

impl LateLine {
    /// Returns the booked days by the place where they belong, in millionths.
    #[must_use]
    pub fn booked(&self) -> BTreeMap<LateKey, u64> {
        let mut sums = BTreeMap::new();
        let steps = self.steps.iter().flat_map(|step| {
            let reasons = step.reasons.iter();
            reasons.map(move |days| (step.key(days.reason), days.micros))
        });
        let rest = self.rest.iter().map(|row| (row.key(), row.days.micros));
        for (key, micros) in steps.chain(rest).filter(|(_, micros)| *micros > 0) {
            *sums.entry(key).or_default() += micros;
        }
        sums
    }

    /// Returns the booked days of items, in millionths: late goods and late starts.
    pub(crate) fn item_micros(&self) -> impl Iterator<Item = (&PoolNodeKey, u64)> {
        let steps = self.steps.iter().flat_map(|step| {
            let goods = step.reasons.iter().filter(|days| days.reason.is_goods());
            goods.map(|days| (&*step.node, days.micros))
        });
        let rest = self.rest.iter();
        steps.chain(rest.filter_map(|row| Some((&**row.node.as_ref()?, row.days.micros))))
    }

    /// Finds the work center of each operation.
    pub(crate) fn name_work_centers(&mut self, basis: &CostBasis) {
        for step in &mut self.steps {
            if let Some((source, operation)) = &step.operation {
                step.work_center_id = basis.work_center_of(source, *operation).cloned();
            }
        }
    }
}

impl LateStep {
    fn key(&self, reason: LateReason) -> LateKey {
        let node = reason.is_goods().then_some(&self.node);
        LateKey {
            reason,
            item_id: node.map(|node| node.item_id.clone()),
            site_location_id: node.map(|node| node.site_location_id.clone()),
            vendor_id: self.vendor_id.clone(),
            origin_site_location_id: self.origin_site_location_id.clone(),
            work_center_id: self.work_center_id.clone(),
        }
    }
}

impl LateRest {
    fn key(&self) -> LateKey {
        let node = self.node.as_ref();
        LateKey {
            reason: self.days.reason,
            item_id: node.map(|node| node.item_id.clone()),
            site_location_id: node.map(|node| node.site_location_id.clone()),
            vendor_id: None,
            origin_site_location_id: None,
            work_center_id: self.work_center_id.clone(),
        }
    }
}

/// Late days of one reason and place in all trials of a case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateReasonRow {
    /// Number of the policy, from one.
    pub policy_number: u32,
    /// Number of the condition, from one.
    pub condition_number: u32,
    /// Reason, item, vendor and work center.
    pub key: LateKey,
    /// Sum of the booked days of all trials.
    pub late_days: Decimal,
    /// Late lines with this reason. Each trial counts its lines again.
    pub late_lines: u32,
    /// Trials with such a line.
    pub trials: u32,
}

/// The path of a sales line in its worst trial of a case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateLineRow {
    /// Number of the policy, from one.
    pub policy_number: u32,
    /// Number of the condition, from one.
    pub condition_number: u32,
    /// Number of the trial, from one.
    pub trial: u32,
    /// The line with its steps.
    pub line: LateLine,
}

#[derive(Debug, Default)]
struct Sum {
    micros: u64,
    lines: u32,
    trials: u32,
}

/// Sums and worst trials of one case. The order of the trials does not change them.
#[derive(Debug, Default)]
pub(crate) struct LateSums {
    reasons: BTreeMap<LateKey, Sum>,
    worst: BTreeMap<ExtKey, (u32, LateLine)>,
}

impl LateSums {
    /// Adds the late lines of a trial. Its number starts at one.
    ///
    /// The worst trial has the most late days. With equal days, a line that was not shipped
    /// comes first and then the lowest trial.
    pub(crate) fn add(&mut self, trial: u32, lines: Vec<LateLine>, keep_steps: bool) {
        let mut found = BTreeSet::new();
        for line in lines {
            for (key, micros) in line.booked() {
                let sum = self.reasons.entry(key.clone()).or_default();
                sum.micros += micros;
                sum.lines += 1;
                if found.insert(key) {
                    sum.trials += 1;
                }
            }
            if !keep_steps {
                continue;
            }
            let rank = |trial: u32, line: &LateLine| {
                let trial = std::cmp::Reverse(trial);
                (line.late_days, line.shipped_at.is_none(), trial)
            };
            let known = self.worst.get(&line.line);
            if known.is_none_or(|(other, known)| rank(trial, &line) > rank(*other, known)) {
                self.worst.insert(line.line.clone(), (trial, line));
            }
        }
    }

    /// Returns the rows of the case.
    pub(crate) fn rows(self, case: Case) -> (Vec<LateReasonRow>, Vec<LateLineRow>) {
        let (policy_number, condition_number) = case.numbers();
        let reasons = self.reasons.into_iter().map(|(key, sum)| LateReasonRow {
            policy_number,
            condition_number,
            key,
            late_days: days(sum.micros),
            late_lines: sum.lines,
            trials: sum.trials,
        });
        let lines = self.worst.into_values().map(|(trial, line)| LateLineRow {
            policy_number,
            condition_number,
            trial,
            line,
        });
        (reasons.collect(), lines.collect())
    }
}

/// Returns millionths of a day as days.
#[must_use]
pub fn days(micros: u64) -> Decimal {
    (Decimal::from(micros) / Decimal::from(MICROS)).normalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::PurchaseId;

    fn node(item: &str) -> Arc<PoolNodeKey> {
        Arc::new(PoolNodeKey {
            item_id: ExtKey(item.into()),
            site_location_id: ExtKey("site".into()),
            demand_pool_id: ExtKey("common".into()),
        })
    }

    /// Books steps with these hours of extra time, in the order of the time.
    fn booked(
        late_days: u32,
        hours: &[u64],
        without_extra: u32,
        gap_hours: u64,
        moved: &[(u32, ExtKey)],
    ) -> (Vec<u64>, Vec<(LateReason, u64)>) {
        let steps = hours.iter().map(|hours| LateStep {
            step: StepType::Wait,
            order: SupplyKey::Purchase(PurchaseId(1)),
            node: node("P"),
            vendor_id: None,
            origin_site_location_id: None,
            operation: None,
            work_center_id: None,
            start_at: None,
            end_at: SchedTime(0),
            normal_end_at: None,
            reasons: vec![ReasonDays {
                reason: LateReason::StationWait,
                micros: hours * 3_600,
            }],
        });
        let mut steps: Vec<_> = steps.collect();
        let rest = RestInput {
            without_extra,
            gap_s: gap_hours * 3_600,
            sold: &node("A"),
            moved,
            first: &node("P"),
        };
        let rest = book(late_days, &mut steps, &rest);
        let steps: Vec<_> = steps.iter().map(|step| step.reasons[0].micros).collect();
        let rest: Vec<_> = rest
            .iter()
            .map(|row| (row.days.reason, row.days.micros))
            .collect();
        let sum = steps.iter().sum::<u64>() + rest.iter().map(|row| row.1).sum::<u64>();
        assert_eq!(sum, u64::from(late_days) * MICROS);
        (steps, rest)
    }

    #[test]
    fn extra_times_above_the_late_days_shrink_in_proportion() {
        // 5 and 2 days for 3 late days: 2.142857 and 0.857142, and the second one has the
        // larger remainder.
        assert_eq!(booked(3, &[120, 48], 0, 0, &[]).0, [2_142_857, 857_143]);
        // Three equal parts of one day. The missing unit goes next to the sale.
        assert_eq!(
            booked(1, &[24, 24, 24], 0, 0, &[]).0,
            [333_333, 333_333, 333_334]
        );
        for steps in 1..=30_u64 {
            let hours: Vec<_> = (0..steps).map(|n| 1 + n * n % 37).collect();
            for late_days in [1, 2, 7, 3_650] {
                booked(late_days, &hours, late_days / 2, 0, &[]);
            }
        }
    }

    #[test]
    fn the_rest_goes_to_the_gap_then_to_moved_lots_and_then_to_the_first_order() {
        let moved = [(2, ExtKey("M1".into())), (1, ExtKey("M2".into()))];
        let late = LateReason::StartedTooLate;
        let hours = LateReason::NoFreeHours;
        let (steps, rest) = booked(6, &[], 6, 0, &moved[..1]);
        assert!(steps.is_empty());
        assert_eq!(rest, [(hours, 2 * MICROS), (late, 4 * MICROS)]);
        let (_, rest) = booked(7, &[120], 2, 24, &moved);
        assert_eq!(rest, [(late, MICROS), (hours, MICROS)]);
        // The wait of 15 hours over a weekend has all three days.
        let (steps, rest) = booked(3, &[15], 0, 0, &moved);
        assert_eq!((steps, rest), (vec![3 * MICROS], vec![]));
    }
}
