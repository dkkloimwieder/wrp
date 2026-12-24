//! Values that a simulation gives for each policy, trial, item and site.
//!
//! The field names are also the column names of `sim_result` and
//! `sim_item_cost`. Money is in the one currency of the catalog. Hours are
//! decimal hours. A policy number and a trial number start at 1.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::collections::BTreeSet;
use std::fmt;

use mrp_core::ExtKey;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

use crate::charts::{Charts, LineResult};

// Decimal columns have the type numeric(24,6).
const STORED_SCALE: u32 = 6;
const STORED_LIMIT: Decimal = Decimal::from_parts(2_808_348_672, 232_830_643, 0, false, 0);

/// Name, type and unit of one value, for the report and for a user interface.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ValueInfo<T> {
    /// The field name, or `missed_lines`.
    pub name: &'static str,
    /// The type of the value in one trial. A mean can have decimal places.
    pub value_type: ValueType,
    /// The unit of the value.
    pub unit: Unit,
    #[serde(skip)]
    read: fn(&T) -> Option<Decimal>,
}

/// The type of a value in one trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueType {
    /// A whole number.
    Integer,
    /// A number with at most six decimal places.
    Decimal,
}

/// The unit of a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    /// Sales lines.
    Lines,
    /// Calendar days.
    Days,
    /// The one currency of the catalog.
    Money,
    /// Decimal hours.
    Hours,
    /// Percent, where 100 is the whole.
    Percent,
}

impl<T> ValueInfo<T> {
    /// Reads the value from one entry, rounded to six places.
    ///
    /// The value is absent if the entry has none.
    pub fn read(&self, entry: &T) -> Option<Decimal> {
        (self.read)(entry).map(round_stored)
    }
}

const fn lines(
    name: &'static str,
    read: fn(&TrialValues) -> Option<Decimal>,
) -> ValueInfo<TrialValues> {
    ValueInfo {
        name,
        value_type: ValueType::Integer,
        unit: Unit::Lines,
        read,
    }
}

const fn decimal<T>(
    name: &'static str,
    unit: Unit,
    read: fn(&T) -> Option<Decimal>,
) -> ValueInfo<T> {
    ValueInfo {
        name,
        value_type: ValueType::Decimal,
        unit,
        read,
    }
}

const fn money(
    name: &'static str,
    read: fn(&TrialValues) -> Option<Decimal>,
) -> ValueInfo<TrialValues> {
    decimal(name, Unit::Money, read)
}

/// The values of a trial without the work centers, in the order of a report.
pub const TRIAL_VALUES: &[ValueInfo<TrialValues>] = &[
    lines("lines_due", |v| Some(v.lines_due.into())),
    lines("lines_on_time", |v| Some(v.lines_on_time.into())),
    lines("lines_late", |v| Some(v.lines_late.into())),
    lines("lines_not_shipped", |v| Some(v.lines_not_shipped.into())),
    lines("missed_lines", |v| Some(v.missed_lines().into())),
    decimal("average_days_late", Unit::Days, |v| v.average_days_late),
    ValueInfo {
        name: "max_days_late",
        value_type: ValueType::Integer,
        unit: Unit::Days,
        read: |v| v.max_days_late.map(Decimal::from),
    },
    decimal("average_age_not_shipped", Unit::Days, |v| {
        v.average_age_not_shipped
    }),
    money("purchased_value_avg", |v| Some(v.purchased_value_avg)),
    money("purchased_value_max", |v| Some(v.purchased_value_max)),
    money("assembly_value_avg", |v| Some(v.assembly_value_avg)),
    money("assembly_value_max", |v| Some(v.assembly_value_max)),
    money("finished_value_avg", |v| Some(v.finished_value_avg)),
    money("finished_value_max", |v| Some(v.finished_value_max)),
    money("stock_value_avg", |v| Some(v.stock_value_avg)),
    money("stock_value_max", |v| Some(v.stock_value_max)),
    money("wip_value_avg", |v| Some(v.wip_value_avg)),
    money("wip_value_max", |v| Some(v.wip_value_max)),
    money("transit_value_avg", |v| Some(v.transit_value_avg)),
    money("transit_value_max", |v| Some(v.transit_value_max)),
    money("processing_value_avg", |v| Some(v.processing_value_avg)),
    money("processing_value_max", |v| Some(v.processing_value_max)),
    decimal("setup_hours", Unit::Hours, |v| Some(v.setup_hours)),
    decimal("run_hours", Unit::Hours, |v| Some(v.run_hours)),
    decimal("stop_hours", Unit::Hours, |v| Some(v.stop_hours)),
    money("output_standard_cost", |v| Some(v.output_standard_cost)),
    money("job_cost_at_standard", |v| Some(v.job_cost_at_standard)),
    money("cause_lot_size", |v| Some(v.cause_lot_size)),
    money("cause_run_time", |v| Some(v.cause_run_time)),
    money("cause_material", |v| Some(v.cause_material)),
    money("cause_scrap", |v| Some(v.cause_scrap)),
    money("cause_source", |v| Some(v.cause_source)),
    money("cause_source_received", |v| Some(v.cause_source_received)),
    money("loss_value", |v| Some(v.loss_value)),
];

/// The values of one work center in a trial.
pub const WORK_CENTER_VALUES: &[ValueInfo<WorkCenterHours>] = &[
    decimal("setup_hours", Unit::Hours, |v| Some(v.setup_hours)),
    decimal("run_hours", Unit::Hours, |v| Some(v.run_hours)),
    decimal("stop_hours", Unit::Hours, |v| Some(v.stop_hours)),
    decimal("open_hours", Unit::Hours, |v| Some(v.open_hours)),
    decimal("load_pct", Unit::Percent, |v| v.load_pct),
];

/// The complete result of one simulation run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulationResult {
    /// The policies in the order of the settings. The first is number 1.
    pub policies: Vec<PolicyTrials>,
    /// One entry for each policy, item and site, in any order.
    pub item_costs: Vec<ItemCost>,
    /// Values of the days, sales lines and weeks for charts.
    pub charts: Charts,
    /// One text for each policy whose extra days an error ended.
    pub warnings: Vec<String>,
}

/// The values of all trials of one policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyTrials {
    /// The policy name, different for each policy of the run.
    pub name: String,
    /// One set of values for each trial. The first is trial 1.
    pub trials: Vec<TrialValues>,
}

/// The values of one policy in one trial, counted after the warm-up.
///
/// Only the shipments of the due lines use the extra days after the counted days. All
/// other values end with the last counted day.
///
/// A name that ends in `_avg` is a time-weighted average. A name that ends in
/// `_max` is the highest value. Stock values are at standard cost.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TrialValues {
    /// Sales lines with a need date in the counted days.
    pub lines_due: u32,
    /// Lines with the full quantity shipped by the end of the need date.
    pub lines_on_time: u32,
    /// Lines shipped after the need date.
    pub lines_late: u32,
    /// Lines not shipped at the end of the last extra day.
    pub lines_not_shipped: u32,
    /// Average days late of the lines shipped late, absent if there are none.
    pub average_days_late: Option<Decimal>,
    /// Highest number of days late of the lines shipped late, absent if there are none.
    pub max_days_late: Option<u32>,
    /// Average days past the need date of the lines not shipped, absent if there are none.
    ///
    /// The days count until the last extra day of the trial.
    pub average_age_not_shipped: Option<Decimal>,
    /// Extra days until the last due line was shipped. If a line is open, all possible ones,
    /// or those before the error that ended them.
    ///
    /// Absent for a run from before the extra days. Such a run ended with its counted days.
    pub extra_days: Option<u32>,
    /// Average stock value of purchased items.
    pub purchased_value_avg: Decimal,
    /// Highest stock value of purchased items.
    pub purchased_value_max: Decimal,
    /// Average stock value of assemblies used in other items.
    pub assembly_value_avg: Decimal,
    /// Highest stock value of assemblies used in other items.
    pub assembly_value_max: Decimal,
    /// Average stock value of finished items.
    pub finished_value_avg: Decimal,
    /// Highest stock value of finished items.
    pub finished_value_max: Decimal,
    /// Average value of the complete stock.
    pub stock_value_avg: Decimal,
    /// Highest value of the complete stock, not the sum of the three highest values.
    pub stock_value_max: Decimal,
    /// Average value of work in progress.
    pub wip_value_avg: Decimal,
    /// Highest value of work in progress.
    pub wip_value_max: Decimal,
    /// Average value of goods in transit.
    pub transit_value_avg: Decimal,
    /// Highest value of goods in transit.
    pub transit_value_max: Decimal,
    /// Average value of received goods that are not usable yet.
    pub processing_value_avg: Decimal,
    /// Highest value of received goods that are not usable yet.
    pub processing_value_max: Decimal,
    /// Setup hours of all work centers.
    pub setup_hours: Decimal,
    /// Run hours of all work centers.
    pub run_hours: Decimal,
    /// Hours of station stops of all work centers.
    pub stop_hours: Decimal,
    /// Hours and load of each work center, the same work centers in each trial.
    pub work_centers: Vec<WorkCenterHours>,
    /// Good units of the completed jobs at the standard cost of the preferred source.
    ///
    /// `job_cost_at_standard - output_standard_cost` is the sum of the five differences.
    pub output_standard_cost: Decimal,
    /// Cost of the completed jobs with parts at standard cost, also of jobs without good units.
    pub job_cost_at_standard: Decimal,
    /// Difference from the setup hours of lots that differ from the standard lot.
    pub cause_lot_size: Decimal,
    /// Difference from run hours above or below the rate of the operation.
    pub cause_run_time: Decimal,
    /// Difference from the quantity of parts used.
    pub cause_material: Decimal,
    /// Difference from good units above or below the planned yield.
    pub cause_scrap: Decimal,
    /// Difference from the use of a make source that is not the preferred one.
    pub cause_source: Decimal,
    /// Source difference of units bought or received by transfer.
    ///
    /// It is not part of the five differences of the jobs.
    pub cause_source_received: Decimal,
    /// Run cost of the completed jobs without good units.
    ///
    /// These jobs are already in `job_cost_at_standard` and in the five
    /// differences. Do not add this value to them.
    pub loss_value: Decimal,
}

/// Hours and load of one work center in one trial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCenterHours {
    /// The work center.
    pub work_center_id: ExtKey,
    /// Hours of setup.
    pub setup_hours: Decimal,
    /// Hours of production.
    pub run_hours: Decimal,
    /// Hours of station stops.
    pub stop_hours: Decimal,
    /// Open hours in the calendars of the stations.
    pub open_hours: Decimal,
    /// Setup and run hours in percent of the open hours, absent without open hours.
    pub load_pct: Option<Decimal>,
}

/// Cost of one item at one site under one policy, over all trials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemCost {
    /// The number of the policy in [SimulationResult::policies], from 1.
    pub policy_number: u32,
    /// The item.
    pub item_id: ExtKey,
    /// The site.
    pub site_location_id: ExtKey,
    /// Good units made, bought and received by transfer.
    pub units: Decimal,
    /// Standard cost of one unit from the preferred source.
    pub standard_cost: Decimal,
    /// Cost of one unit in the simulation, from [run_cost].
    pub run_cost: Option<Decimal>,
    /// Total difference from the lot size.
    pub cause_lot_size: Decimal,
    /// Total difference from the run time.
    pub cause_run_time: Decimal,
    /// Total difference from the quantity of parts used.
    pub cause_material: Decimal,
    /// Total difference from scrap.
    pub cause_scrap: Decimal,
    /// Total difference from the source.
    pub cause_source: Decimal,
    /// Total difference from the cost of the parts. It repeats differences of lower levels.
    pub cause_parts_cost: Decimal,
}

impl TrialValues {
    /// Returns the due lines that were not on time.
    #[must_use]
    pub fn missed_lines(&self) -> u32 {
        self.lines_due.saturating_sub(self.lines_on_time)
    }
}

/// Calculates the load of a work center from its hours.
///
/// Load is setup and run time. Stop hours do not count as load.
/// The result is absent if there are no open hours.
#[must_use]
pub fn work_center_hours(
    work_center_id: ExtKey,
    setup_hours: Decimal,
    run_hours: Decimal,
    stop_hours: Decimal,
    open_hours: Decimal,
) -> WorkCenterHours {
    WorkCenterHours {
        load_pct: ((setup_hours + run_hours) * Decimal::ONE_HUNDRED)
            .checked_div(open_hours)
            .map(round_stored),
        work_center_id,
        setup_hours: round_stored(setup_hours),
        run_hours: round_stored(run_hours),
        stop_hours: round_stored(stop_hours),
        open_hours: round_stored(open_hours),
    }
}

/// Divides the total cost of an item by its units.
///
/// The total cost includes the cost of jobs without good units. The result is
/// absent if the units round to zero.
#[must_use]
pub fn run_cost(total_cost: Decimal, units: Decimal) -> Option<Decimal> {
    if round_stored(units).is_zero() {
        return None;
    }
    total_cost.checked_div(units).map(round_stored)
}

/// Rounds half-up to the six places of the stored columns.
#[must_use]
pub fn round_stored(value: Decimal) -> Decimal {
    value.round_dp_with_strategy(STORED_SCALE, RoundingStrategy::MidpointAwayFromZero)
}

/// Checks the rules that the report and the stored tables depend on.
///
/// # Errors
///
/// Returns the first fault with its policy and its trial or item:
/// no policy, an empty or repeated policy name, no trial, policies with a
/// different number of trials, sales lines that do not add up, days without
/// a line that they describe, a trial with other or repeated work centers, a
/// value without a place in its column, an
/// item cost with a wrong policy number, a repeated key, negative units or a
/// run cost that does not agree with the units, or a row of the charts with a
/// wrong policy number, a repeated key or another number of trials.
pub fn validate(result: &SimulationResult) -> Result<(), ResultError> {
    validate_trials(&result.policies)?;
    validate_items(result)?;
    validate_charts(result).map_err(fault)
}

/// Checks the policies and trials as [validate] does, without the item costs.
///
/// # Errors
///
/// Returns the first fault with its policy and trial.
pub fn validate_trials(policies: &[PolicyTrials]) -> Result<(), ResultError> {
    let Some(first) = policies.first() else {
        return Err(fault("the result has no policy"));
    };
    let mut names = BTreeSet::new();
    for policy in policies {
        let name = &policy.name;
        if name.trim().is_empty() {
            return Err(fault("a policy has no name"));
        }
        if !names.insert(name) {
            return Err(fault(format!("policy {name:?} occurs twice")));
        }
        if policy.trials.is_empty() {
            return Err(fault(format!("policy {name:?} has no trial")));
        }
        if policy.trials.len() != first.trials.len() {
            return Err(fault(format!(
                "policy {name:?} has {} trials and policy {:?} has {}",
                policy.trials.len(),
                first.name,
                first.trials.len()
            )));
        }
        for (index, trial) in policy.trials.iter().enumerate() {
            validate_trial(trial)
                .and_then(|()| validate_work_centers(trial, first.trials.first()))
                .map_err(|text| fault(format!("policy {name:?}, trial {}: {text}", index + 1)))?;
        }
    }
    Ok(())
}

fn validate_trial(trial: &TrialValues) -> Result<(), String> {
    let parts = [
        trial.lines_on_time,
        trial.lines_late,
        trial.lines_not_shipped,
    ];
    if parts.map(u64::from).iter().sum::<u64>() != u64::from(trial.lines_due) {
        return Err(format!(
            "{} on time, {} late and {} not shipped do not add up to {} due lines",
            trial.lines_on_time, trial.lines_late, trial.lines_not_shipped, trial.lines_due
        ));
    }
    for (name, present, lines) in [
        (
            "average_days_late",
            trial.average_days_late.is_some(),
            trial.lines_late,
        ),
        (
            "max_days_late",
            trial.max_days_late.is_some(),
            trial.lines_late,
        ),
        (
            "average_age_not_shipped",
            trial.average_age_not_shipped.is_some(),
            trial.lines_not_shipped,
        ),
    ] {
        if present != (lines > 0) {
            return Err(format!("{name} does not agree with {lines} lines"));
        }
    }
    for (name, count) in [
        ("lines_due", trial.lines_due),
        ("max_days_late", trial.max_days_late.unwrap_or_default()),
        ("extra_days", trial.extra_days.unwrap_or_default()),
    ] {
        if i32::try_from(count).is_err() {
            return Err(format!("{name} {count} is too large"));
        }
    }
    for info in TRIAL_VALUES {
        check_range(info.name, info.read(trial).unwrap_or_default())?;
    }
    for hours in &trial.work_centers {
        for info in WORK_CENTER_VALUES {
            check_range(info.name, info.read(hours).unwrap_or_default())?;
        }
    }
    Ok(())
}

// A work center without work has zero hours. Otherwise its mean would be too high.
fn validate_work_centers(trial: &TrialValues, first: Option<&TrialValues>) -> Result<(), String> {
    let ids = |trial: &TrialValues| -> BTreeSet<ExtKey> {
        let ids = trial.work_centers.iter().map(|hours| &hours.work_center_id);
        ids.cloned().collect()
    };
    let own = ids(trial);
    if own.len() != trial.work_centers.len() {
        return Err("a work center occurs twice".into());
    }
    if first.is_some_and(|first| ids(first) != own) {
        return Err("the work centers differ from the first trial of the first policy".into());
    }
    Ok(())
}

fn validate_items(result: &SimulationResult) -> Result<(), ResultError> {
    let mut keys = BTreeSet::new();
    for cost in &result.item_costs {
        let place = format!(
            "policy {}, item {}, site {}",
            cost.policy_number, cost.item_id.0, cost.site_location_id.0
        );
        let known = usize::try_from(cost.policy_number)
            .is_ok_and(|number| (1..=result.policies.len()).contains(&number));
        if !known {
            return Err(fault(format!("{place}: unknown policy number")));
        }
        if !keys.insert((cost.policy_number, &cost.item_id, &cost.site_location_id)) {
            return Err(fault(format!("{place}: the item cost occurs twice")));
        }
        let units = round_stored(cost.units);
        if units < Decimal::ZERO {
            return Err(fault(format!("{place}: negative units {units}")));
        }
        if units.is_zero() != cost.run_cost.is_none() {
            return Err(fault(format!(
                "{place}: the run cost does not agree with {units} units"
            )));
        }
        for (name, value) in [
            ("units", cost.units),
            ("standard_cost", cost.standard_cost),
            ("run_cost", cost.run_cost.unwrap_or_default()),
            ("cause_lot_size", cost.cause_lot_size),
            ("cause_run_time", cost.cause_run_time),
            ("cause_material", cost.cause_material),
            ("cause_scrap", cost.cause_scrap),
            ("cause_source", cost.cause_source),
            ("cause_parts_cost", cost.cause_parts_cost),
        ] {
            check_range(name, value).map_err(|text| fault(format!("{place}: {text}")))?;
        }
    }
    Ok(())
}

fn validate_charts(result: &SimulationResult) -> Result<(), String> {
    let trials = result.policies.first().map_or(0, |p| p.trials.len());
    let check = |place: &str, policy_number: u32, counts: &[usize]| {
        let known = usize::try_from(policy_number)
            .is_ok_and(|number| (1..=result.policies.len()).contains(&number));
        if !known {
            return Err(format!("{place}: unknown policy number {policy_number}"));
        }
        match counts.iter().find(|count| **count != trials) {
            Some(count) => Err(format!("{place} has {count} values for {trials} trials")),
            None => Ok(()),
        }
    };
    let Charts {
        days,
        site_days,
        lines,
        item_stock,
    } = &result.charts;
    let mut keys = BTreeSet::new();
    for row in days {
        let place = format!("policy {}, day {}", row.policy_number, row.day);
        let columns = [
            ("purchased_value", &row.purchased_value),
            ("assembly_value", &row.assembly_value),
            ("finished_value", &row.finished_value),
            ("stock_value", &row.stock_value),
            ("wip_value", &row.wip_value),
            ("transit_value", &row.transit_value),
            ("processing_value", &row.processing_value),
        ];
        let mut counts: Vec<_> = columns.iter().map(|(_, values)| values.len()).collect();
        counts.push(row.open_late_lines.len());
        check(&place, row.policy_number, &counts)?;
        for (name, values) in columns {
            for value in values {
                check_range(name, *value).map_err(|text| format!("{place}: {text}"))?;
            }
        }
        if !keys.insert((row.policy_number, row.day)) {
            return Err(format!("{place} occurs twice"));
        }
    }
    let mut keys = BTreeSet::new();
    for row in site_days {
        let site = &row.site_location_id;
        let place = format!(
            "policy {}, site {}, day {}",
            row.policy_number, site.0, row.day
        );
        let columns = [
            ("stock_value", &row.stock_value),
            ("output_standard_cost", &row.output_standard_cost),
            ("job_cost_at_standard", &row.job_cost_at_standard),
            ("cause_scrap", &row.cause_scrap),
            ("shipped_value", &row.shipped_value),
        ];
        check(
            &place,
            row.policy_number,
            &columns.map(|(_, values)| values.len()),
        )?;
        for (name, values) in columns {
            for value in values {
                check_range(name, *value).map_err(|text| format!("{place}: {text}"))?;
            }
        }
        if !keys.insert((row.policy_number, site, row.day)) {
            return Err(format!("{place} occurs twice"));
        }
    }
    let mut keys = BTreeSet::new();
    for row in lines {
        let id = &row.sales_order_line_id;
        let place = format!("policy {}, sales line {}", row.policy_number, id.0);
        check(&place, row.policy_number, &[row.results.len()])?;
        check_range("quantity", row.quantity).map_err(|text| format!("{place}: {text}"))?;
        for result in &row.results {
            let (LineResult::Shipped { days_late: days }
            | LineResult::NotShipped { open_days: days }) = result;
            if i16::try_from(*days).is_err() {
                return Err(format!("{place}: {days} days are too many"));
            }
        }
        if !keys.insert((row.policy_number, id)) {
            return Err(format!("{place} occurs twice"));
        }
    }
    let mut keys = BTreeSet::new();
    for row in item_stock {
        let (item, site) = (&row.item_id, &row.site_location_id);
        let place = format!(
            "policy {}, item {}, site {}, week {}",
            row.policy_number, item.0, site.0, row.week
        );
        let counts = [row.quantity.len(), row.empty_seconds.len()];
        check(&place, row.policy_number, &counts)?;
        if let Some(empty) = row.empty_seconds.iter().find(|n| **n > row.seconds) {
            return Err(format!("{place}: {empty} empty seconds of {}", row.seconds));
        }
        for value in &row.quantity {
            check_range("quantity", *value).map_err(|text| format!("{place}: {text}"))?;
        }
        if !keys.insert((row.policy_number, item, site, row.week)) {
            return Err(format!("{place} occurs twice"));
        }
    }
    Ok(())
}

fn check_range(name: &str, value: Decimal) -> Result<(), String> {
    if round_stored(value).abs() >= STORED_LIMIT {
        return Err(format!("{name} {value} is too large"));
    }
    Ok(())
}

/// A simulation result that breaks a rule of [validate].
#[derive(Debug)]
pub struct ResultError {
    error_type: ErrorType,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum ErrorType {
    #[error("invalid simulation result: {0}")]
    Invalid(String),
}

fn fault(message: impl Into<String>) -> ResultError {
    ResultError {
        error_type: ErrorType::Invalid(message.into()),
        backtrace: Backtrace::capture(),
    }
}

impl ResultError {
    /// Returns whether the result breaks a rule of the stored values.
    #[must_use]
    pub fn is_invalid_result(&self) -> bool {
        matches!(self.error_type, ErrorType::Invalid(_))
    }
}

impl fmt::Display for ResultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error_type.fmt(f)?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl std::error::Error for ResultError {}
