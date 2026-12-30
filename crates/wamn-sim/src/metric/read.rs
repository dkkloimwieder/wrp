//! The answer of a metric request from the stored rows of a run.
//!
//! Each source gives one table of groups. A group has one value for each
//! trial, and only its statistics stay in memory. The rows of one policy are
//! read and calculated before the next ones. Every record has a number in the
//! order of its label, so a group is up to seven small numbers.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::sync::Arc;

use chrono::{Datelike, NaiveDate};
use mrp_core::ExtKey;
use rust_decimal::Decimal;
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use sim_core::charts::{MAX_DAILY_VALUES, MAX_DAY_VALUES, MAX_LINE_VALUES, MAX_SITE_VALUES};
use sim_core::result::{TrialValues, WorkCenterHours, round_stored, work_center_hours};
use sqlx::{PgConnection, Postgres, QueryBuilder};
use uuid::Uuid;

use super::best::{BestPolicies, distances};
use super::compare::{
    Found, MAX_ROWS, Part, Side, Values, blank, cell, cells, check_rows, too_many_rows, width,
};
use super::units::percent;
use super::{
    Better, DateBasis, DateFilter, DayColumn, DifferenceType, Dimension, DimensionType, JobCosts,
    LateClass, MAX_DIMENSIONS, Metric, MetricFilters, MetricStatistic, MetricUnit, Purchases,
    Query, Recorded, RunTime, SECONDS_PER_HOUR, SortKey, Source, SupplyCost, TRIALS, Tally,
    conditions, named, statistic_names,
};
use crate::store::{CaseNumbers as Case, read_trials};
use crate::{Error, RunRecord, cases, error};

/// The answer of a request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricAnswer {
    /// The requested metrics in their order.
    pub metrics: Vec<AnswerMetric>,
    /// Names of the values in each row.
    pub statistics: Vec<&'static str>,
    /// The dimensions that separate the rows.
    pub dimensions: Vec<AnswerDimension>,
    /// The other dimensions with a filter.
    pub filters: Vec<AnswerDimension>,
    /// The base of the rows, or null if the request has none.
    pub base: Option<AnswerBase>,
    /// The selected policies and conditions without results.
    pub failed: Vec<FailedCase>,
    /// The rows of this page.
    pub rows: Vec<MetricRow>,
    /// Number of rows on all pages.
    pub total: usize,
    /// The best policies of each metric. Absent if no statistic is the distance to them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best: Option<Vec<BestPolicies>>,
    /// The cases with sales lines that a metric by value leaves out. Absent without such a metric.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub without_cost: Option<Vec<LinesWithoutCost>>,
}

/// Sales lines of a case that have no estimated cost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinesWithoutCost {
    /// Whether the rows or their base leave the lines out.
    pub side: CaseSide,
    /// The number of the policy.
    pub policy: u32,
    /// The number of the condition.
    pub condition: u32,
    /// Number of the lines.
    pub lines: i64,
}

/// A policy that has no results in one condition.
///
/// A missing row of a count means zero, but not for such a case.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FailedCase {
    /// The number of the policy.
    pub policy: u32,
    /// The number of the condition.
    pub condition: u32,
    /// Whether the rows or their base lack the results.
    pub side: CaseSide,
    /// Why the case has no results.
    pub error_message: String,
}

/// The use of a case in an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseSide {
    /// The case has no rows.
    Shown,
    /// Its rows would be the base of others, which have no difference.
    Base,
}

/// A metric of an answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AnswerMetric {
    /// Unit details for an extended request.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub measurement: Option<super::UnitHeader>,
    /// The key of the metric.
    pub key: &'static str,
    /// The text for a user.
    pub label: &'static str,
    /// The unit of its values.
    pub unit: MetricUnit,
    /// The better direction, or null if it depends on the view.
    pub better: Option<Better>,
    /// The date used for calendar groups, or null for an undated measure.
    pub date_basis: Option<DateBasis>,
    /// The unit of the difference to the base, or null without a base.
    pub difference_unit: Option<MetricUnit>,
}

/// What the differences of an answer compare the rows with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnswerBase {
    /// The policy, or null if each row has the base in its own policy.
    pub policy: Option<NumberLabel>,
    /// The condition, or null if each row has the base in its own condition.
    pub condition: Option<NumberLabel>,
    /// The type of the differences.
    pub difference: DifferenceType,
    /// Number of compared trials.
    pub trials: usize,
}

/// The number of a policy or a condition with its name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NumberLabel {
    /// The number, from 1.
    pub value: u32,
    /// The name.
    pub label: String,
}

/// A dimension of an answer with the texts of its values.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AnswerDimension {
    /// The key of the dimension.
    pub key: &'static str,
    /// The text for a user.
    pub label: &'static str,
    /// The type of its values.
    #[serde(rename = "type")]
    pub value_type: DimensionType,
    /// The values with their texts, or null if the value is the text.
    pub members: Option<Vec<Member>>,
}

/// One value of a dimension.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Member {
    /// Whether a date filter or the run leaves out days of this period.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<bool>,
    /// The value in the rows.
    pub value: KeyValue,
    /// The number or the name of the record. A deleted record has its ID.
    pub label: String,
    /// The name of the record, if it has one apart from its number.
    pub name: Option<String>,
    /// More facts about the record. For a policy and for conditions, all settings without the name.
    pub details: Option<Map<String, Value>>,
}

/// One row of an answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricRow {
    /// Historical unit shared by all quantities of this row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_unit: Option<BaseUnit>,
    /// Historical units by metric when quantities differ.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub base_units: BTreeMap<&'static str, BaseUnit>,
    /// Days of supply uses quantity or estimated value for each named metric.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub coverage_basis: BTreeMap<&'static str, &'static str>,
    /// The value of each dimension.
    pub by: BTreeMap<&'static str, KeyValue>,
    /// The values of each metric by their names.
    pub values: MetricValues,
    /// The base and the differences. Absent if the request has no base.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<RowComparison>,
}

/// The values of each metric by the names of the statistics.
pub type MetricValues = BTreeMap<&'static str, BTreeMap<&'static str, Cell>>;

/// The base of a row and the differences to it. All are null if the base has no results.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RowComparison {
    /// The same values of the base.
    pub base: Option<MetricValues>,
    /// The shown values minus those of the base.
    pub difference: Option<MetricValues>,
    /// The differences in percent of the base.
    pub percent: Option<MetricValues>,
}

/// The value of a dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum KeyValue {
    /// The number of a policy or a trial.
    Number(u32),
    /// A day, the Monday of a week or the first day of a month.
    Date(NaiveDate),
    /// The ID of a record.
    #[serde(serialize_with = "id_text")]
    Id(Uuid),
    /// The key of a class.
    Class(&'static str),
}

fn id_text<S: Serializer>(id: &Uuid, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(id)
}

/// A value of a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cell {
    /// A decimal number, or null if no trial has a value.
    Value(Option<Decimal>),
    /// A number of trials.
    Count(Decimal),
}

impl Serialize for Cell {
    // All numbers are decimal strings, as in the detail of a run. Only a number of trials is not.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Value(None) => serializer.serialize_none(),
            Self::Value(Some(value)) => serializer.collect_str(&value.normalize()),
            Self::Count(count) => u64::try_from(*count)
                .map_err(serde::ser::Error::custom)?
                .serialize(serializer),
        }
    }
}

/// Numbers for the values of the dimensions of one row. Unused places are zero.
pub(super) type Group = [u32; MAX_DIMENSIONS];

/// A record with its text.
#[derive(Debug, Clone)]
struct Record {
    id: Uuid,
    label: String,
    name: Option<String>,
    details: Option<Map<String, Value>>,
}

/// The records of one dimension in the order of their labels.
#[derive(Debug, Clone, Default)]
struct Records {
    rows: Vec<Record>,
    numbers: BTreeMap<Uuid, u32>,
}

impl Records {
    fn new(mut rows: Vec<Record>) -> Self {
        rows.sort_unstable_by(|a, b| (&a.label, a.id).cmp(&(&b.label, b.id)));
        let numbers = (0..).zip(&rows).map(|(number, row)| (row.id, number));
        Self {
            numbers: numbers.collect(),
            rows,
        }
    }
}

/// What every step of the calculation reads.
#[derive(Debug, Clone)]
pub(super) struct Plan {
    center_days: bool,
    weekly_cases: Vec<Case>,
    release_values: Vec<&'static str>,
    history: Arc<History>,
    order_groups: BTreeMap<u32, BTreeSet<Group>>,
    pub(super) query: Query,
    pub(super) calendar: super::distribution::Calendar,
    /// Positions of the selected trials.
    pub(super) trials: Vec<usize>,
    /// Number of all trials of a case.
    pub(super) all_trials: usize,
    /// Selected policies with results, each in each selected condition.
    pub(super) cases: Vec<Case>,
    /// Bases of these cases that have no results.
    pub(super) without_results: BTreeSet<Case>,
    /// Every case without results that a user must know.
    pub(super) failed: Vec<FailedCase>,
    /// Records of each dimension of the rows with an ID.
    records: BTreeMap<Dimension, Records>,
}

pub(super) fn month(date: NaiveDate) -> NaiveDate {
    date.with_day(1)
        .unwrap_or_else(|| unreachable!("Every month has a first day"))
}

impl MetricFilters {
    pub(super) fn includes(&self, day: NaiveDate) -> bool {
        self.day.contains(day) && self.week.contains(week(day)) && self.month.contains(month(day))
    }
}

pub(super) fn week(date: NaiveDate) -> NaiveDate {
    date.week(chrono::Weekday::Mon).first_day()
}

// Dates of PostgreSQL that a run can have are after the year 0.
pub(super) fn date_number(date: NaiveDate) -> u32 {
    u32::try_from(date.num_days_from_ce()).unwrap_or_default()
}

pub(super) fn date_of(number: u32) -> NaiveDate {
    i32::try_from(number)
        .ok()
        .and_then(NaiveDate::from_num_days_from_ce_opt)
        .unwrap_or_default()
}

impl Plan {
    /// Builds a group from the number of each dimension.
    pub(super) fn group(&self, number: impl Fn(Dimension) -> u32) -> Group {
        let mut group = Group::default();
        for (place, dimension) in group.iter_mut().zip(&self.query.by) {
            *place = number(*dimension);
        }
        group
    }

    fn record(&self, dimension: Dimension, id: Uuid) -> u32 {
        let records = self.records.get(&dimension);
        let number = records.and_then(|records| records.numbers.get(&id));
        // The IDs come from the same rows in the same transaction.
        number.copied().unwrap_or(u32::MAX)
    }

    pub(super) fn value(&self, dimension: Dimension, number: u32) -> KeyValue {
        match dimension {
            Dimension::Policy | Dimension::Condition | Dimension::Trial => KeyValue::Number(number),
            Dimension::Day | Dimension::Week | Dimension::Month => KeyValue::Date(date_of(number)),
            Dimension::Reason | Dimension::OrderType => {
                KeyValue::Class(activity::class(dimension, number))
            }
            Dimension::ItemType => KeyValue::Class(item_type(number)),
            Dimension::LateClass => KeyValue::Class(late_class(number).key()),
            _ => {
                let row = usize::try_from(number).unwrap_or(usize::MAX);
                let row = self.records.get(&dimension).and_then(|r| r.rows.get(row));
                KeyValue::Id(row.map_or(Uuid::nil(), |row| row.id))
            }
        }
    }
}

fn late_class(number: u32) -> LateClass {
    let place = usize::try_from(number).unwrap_or(usize::MAX);
    LateClass::ALL
        .get(place)
        .copied()
        .unwrap_or(LateClass::NotShipped)
}

pub(super) fn class_number(class: LateClass) -> u32 {
    let place = LateClass::ALL.iter().position(|row| *row == class);
    place
        .and_then(|place| u32::try_from(place).ok())
        .unwrap_or_default()
}

/// Groups with the values of some metrics.
pub(super) struct Table {
    pub(super) plan: Arc<Plan>,
    pub(super) metrics: Vec<&'static Metric>,
    /// Positions of the trials that have a value.
    pub(super) trials: Vec<usize>,
    pub(super) groups: Vec<Group>,
    /// The cells of each group and metric, as [width] counts them.
    pub(super) cells: Vec<Option<Decimal>>,
    /// The values of one case, if the request has a base. Then nothing goes into the cells.
    side: Option<Side>,
}

impl Table {
    fn new(plan: &Arc<Plan>, place: Place, metrics: Vec<&'static Metric>) -> Self {
        Self {
            plan: Arc::clone(plan),
            metrics,
            trials: match place {
                // The rows have only sums, so all trials together are like a single one.
                Place::Supply => vec![0],
                _ => plan.trials.clone(),
            },
            groups: Vec::new(),
            cells: Vec::new(),
            side: None,
        }
    }

    /// Adds a group from its values in each trial.
    ///
    /// `fact` says whether a trial has anything in the group. `value` gets the
    /// metric and the trial.
    fn add(
        &mut self,
        group: Group,
        fact: impl Fn(usize) -> bool,
        value: impl Fn(&Metric, usize) -> Found,
    ) {
        let is_empty = !self.trials.iter().any(|trial| fact(*trial));
        if is_empty && !self.plan.query.keeps_empty {
            return;
        }
        if let Some(side) = &mut self.side {
            let trials = &self.trials;
            let found = self.metrics.iter();
            let found = found.flat_map(|metric| trials.iter().map(|trial| value(metric, *trial)));
            // Both sides must have the same groups.
            let mut group = group;
            for (place, dimension) in group.iter_mut().zip(&self.plan.query.by) {
                if matches!(dimension, Dimension::Policy | Dimension::Condition) {
                    *place = 0;
                }
            }
            let values = Values {
                facts: trials.iter().map(|trial| fact(*trial)).collect(),
                found: found.collect(),
            };
            side.insert(group, values);
            return;
        }
        let query = &self.plan.query;
        let Some(place) = query.by.iter().position(|d| *d == Dimension::Trial) else {
            self.groups.push(group);
            for metric in &self.metrics {
                let found = self.trials.iter().map(|trial| value(metric, *trial));
                let found: Vec<_> = found.collect();
                self.cells.extend(cells(query, &found, None));
            }
            return;
        };
        for trial in self.trials.iter().filter(|trial| fact(**trial)) {
            let mut group = group;
            group[place] = u32::try_from(trial + 1).unwrap_or(u32::MAX);
            self.groups.push(group);
            for metric in &self.metrics {
                self.cells
                    .extend(cells(query, &[value(metric, *trial)], None));
            }
        }
    }
}

/// Where the values of some metrics come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Plans,
    Supplies,
    Reasons,
    Orders,
    Releases,
    Trials,
    Days,
    Sites,
    Lines,
    Centers,
    CenterDays,
    Items,
    /// The weekly stock of an old run.
    ItemWeeks,
    Supply,
    Vendors,
    PurchaseDays,
}

/// Chooses the table for a request with these dimensions in its rows and filters.
fn place(metric: &Metric, tables: Recorded, used: &BTreeSet<Dimension>) -> Place {
    if metric.release_metric()
        && match (metric.key, metric.choice) {
            ("shipped_goods", Some("value")) if tables.sites => {
                used.iter().any(|d| !super::SITE_DAYS.contains(d))
            }
            (super::OPEN_LATE_LINES, Some("lines")) if tables.days => {
                used.iter().any(|d| !super::DAYS.contains(d))
            }
            (super::OPEN_LATE_LINES, Some("lines_pct")) if tables.days && tables.lines => {
                used.iter().any(|d| !super::DAYS.contains(d))
            }
            _ => true,
        }
    {
        return Place::Releases;
    }
    if metric.cost() {
        return Place::CenterDays;
    }
    if metric.stock()
        && tables.items
        && (metric.stock_type().is_some()
            && !tables.days
            && tables.facts
            && used.iter().any(|d| !TRIALS.contains(d))
            || used.contains(&Dimension::ItemType)
            || used.contains(&Dimension::BaseUnit)
            || metric.stock_type().is_some()
                && (used.contains(&Dimension::Item) || used.contains(&Dimension::Site)))
    {
        return Place::Items;
    }
    // Without another dimension, sim_result has the value.
    let detailed = used.iter().any(|row| !TRIALS.contains(row));
    let dated = used.contains(&Dimension::Day)
        || used.contains(&Dimension::Week)
        || used.contains(&Dimension::Month);
    if metric.key == "plan_changes" {
        return Place::Plans;
    }
    if metric.trial_supply()
        || metric.received() && (detailed || metric.choice == Some("estimate_pct"))
    {
        return Place::Supplies;
    }
    if metric.order_activity()
        && (metric.key == "item_orders" || detailed || metric.choice == Some("orders_pct"))
    {
        return Place::Orders;
    }
    if metric.purchase_detail() && (dated || metric.choice == Some("highest_days")) {
        return Place::PurchaseDays;
    }
    if metric.cost_detail() && detailed {
        return Place::Sites;
    }
    if metric.station_detail() && tables.center_days && dated {
        return Place::CenterDays;
    }
    match metric.source {
        Source::Centers(..) if metric.key == super::STOP_OPEN_HOURS && dated => Place::CenterDays,
        Source::Items { .. }
            if metric.choice == Some("stock_pct")
                && metric.key == super::STOCK_VALUE
                && !tables.items =>
        {
            if used.contains(&Dimension::Site) {
                Place::Sites
            } else if tables.days {
                Place::Days
            } else {
                Place::Trials
            }
        }
        Source::Days(..)
            if metric.key == super::STOCK_VALUE
                && metric.choice.is_some()
                && tables.items
                && detailed
                && (!tables.days || used.contains(&Dimension::Site) && !tables.sites) =>
        {
            Place::Items
        }
        Source::Weekly => Place::CenterDays,
        Source::Shipments => Place::Sites,
        Source::Activity => Place::Reasons,
        Source::Sales => Place::Lines,
        Source::Days(..) if metric.key == super::STOCK_VALUE && used.contains(&Dimension::Item) => {
            if tables.item_weeks {
                Place::ItemWeeks
            } else {
                Place::Items
            }
        }
        Source::Trial(_) => Place::Trials,
        Source::Days(Some(_), _) | Source::Lines(Some(_), _) | Source::Centers(Some(_), _)
            if !detailed =>
        {
            Place::Trials
        }
        Source::Jobs(..) if !detailed => Place::Trials,
        Source::Jobs(..) => Place::Sites,
        Source::Days(..) if used.contains(&Dimension::Site) => Place::Sites,
        Source::Days(..) => Place::Days,
        Source::Lines(..) => Place::Lines,
        Source::Centers(..) if !dated => Place::Centers,
        Source::Centers(..) | Source::RunTimes(_) => Place::CenterDays,
        Source::Items { .. } if tables.item_weeks => Place::ItemWeeks,
        Source::Items { .. } => Place::Items,
        Source::Supply(_) => Place::Supply,
        Source::Vendors(_) => Place::Vendors,
    }
}

/// A request with everything that the reads of its rows need.
pub(super) struct Prepared {
    pub(super) plan: Plan,
    /// The metrics by the place of their values.
    places: BTreeMap<Place, Vec<&'static Metric>>,
    /// The bases that are not a shown case.
    pub(super) bases: Vec<Case>,
    /// Every case of the run with results, also those that the filters leave out.
    pub(super) every: Vec<Case>,
}

/// Which results stay in memory across cases.
#[derive(Clone, Copy)]
pub(super) enum Retained {
    Page,
    AutomaticLimits,
    FixedLimits,
}

/// Count before reading labels or values. A page needs all its groups for sorting.
/// Automatic classes need even the policies and trials hidden by the request.
/// Count each source separately so any run within the former whole-run limits fits.
async fn check_values(
    db: &mut PgConnection,
    run: Uuid,
    plan: &Plan,
    every: &[Case],
    place: Place,
    retained: Retained,
) -> Result<(), Error> {
    let (cases, trials) = match retained {
        Retained::AutomaticLimits => (every, plan.all_trials),
        // Comparisons already stop at MAX_ROWS and fixed classes keep only group counts.
        Retained::Page if plan.query.base.is_none() => (plan.cases.as_slice(), plan.trials.len()),
        _ => return Ok(()),
    };
    if cases.is_empty() || trials == 0 {
        return Ok(());
    }
    let filters = &plan.query.filters;
    let (table, date, factor, limit) = match place {
        // Trials alone are bounded by the case and trial limits.
        Place::Plans
        | Place::Supplies
        | Place::Reasons
        | Place::Orders
        | Place::Trials
        | Place::Releases
        | Place::PurchaseDays => {
            return Ok(());
        }
        Place::Days => ("sim_daily", Some("day"), trials, MAX_DAY_VALUES),
        Place::Sites => ("sim_site_daily", Some("day"), trials, MAX_SITE_VALUES),
        Place::Lines => (
            "sim_line_result",
            Some("need_date"),
            trials,
            MAX_LINE_VALUES,
        ),
        Place::Vendors => ("sim_vendor_result", None, trials, MAX_DAILY_VALUES),
        Place::Supply => ("sim_item_cost", None, 1, MAX_DAILY_VALUES),
        Place::ItemWeeks => ("sim_item_stock", None, trials, MAX_DAILY_VALUES),
        Place::Centers => {
            // All trials have the same list.
            let count: Option<i32> = sqlx::query_scalar(
                "SELECT jsonb_array_length(work_centers) FROM sim_result WHERE sim_run_id = $1 LIMIT 1"
            ).bind(run).fetch_optional(db).await?;
            let mut centers = usize::try_from(count.unwrap_or_default()).unwrap_or_default();
            if let Some(ids) = filters.ids.get(&Dimension::WorkCenter) {
                centers = centers.min(ids.len());
            }
            return check_count(
                cases.len().saturating_mul(centers),
                trials,
                MAX_DAILY_VALUES,
            );
        }
        Place::Items | Place::CenterDays => {
            // Daily pages have their own exact count in check_daily_rows.
            if matches!(retained, Retained::Page) {
                return Ok(());
            }
            let daily = if place == Place::Items {
                ITEM_DAYS
            } else {
                CENTER_DAYS
            };
            let Some(cut) = Cut::read(db, run, daily, filters).await? else {
                return Ok(());
            };
            (
                daily.table,
                None,
                trials.saturating_mul(cut.dates.len()),
                MAX_DAILY_VALUES,
            )
        }
    };
    let mut sql = select("count(*)", table, date, run, None, filters);
    for (column, ids) in [
        ("policy_number", numbers(cases, |c| c.policy)),
        ("condition_number", numbers(cases, |c| c.condition)),
    ] {
        sql.push(format!(" AND {column} = ANY("))
            .push_bind(ids)
            .push(")");
    }
    let count: i64 = sql.build_query_scalar().fetch_one(db).await?;
    check_count(usize::try_from(count).unwrap_or(usize::MAX), factor, limit)
}

pub(super) fn check_count(rows: usize, factor: usize, limit: usize) -> Result<(), Error> {
    let values = rows.saturating_mul(factor);
    if values > limit {
        return Err(too_many_rows(format!(
            "The calculation needs {values} source values. The limit is {limit}. Select fewer records or dates."
        )));
    }
    Ok(())
}

mod activity;
pub(super) mod history;
mod releases;
pub use history::BaseUnit;
use history::{History, item_member, item_type};
/// Chooses the cases, the tables and the records of a request.
pub(super) async fn prepare(
    db: &mut PgConnection,
    run: &RunRecord,
    tables: Recorded,
    query: Query,
    retained: Retained,
) -> Result<Prepared, Error> {
    let filters = query.filters.used();
    let used = query.by.iter().chain(filters.iter().map(|(_, row, _)| row));
    let used: BTreeSet<_> = used.copied().collect();
    let mut places = BTreeMap::<Place, Vec<&'static Metric>>::new();
    for metric in &query.metrics {
        places
            .entry(place(metric, tables, &used))
            .or_default()
            .push(metric);
    }
    let policies = run.policy_names().len();
    let conditions = conditions(&run.settings).len();
    let cases = (policies * conditions).max(1);
    let all_trials = usize::try_from(run.trials_total).unwrap_or_default() / cases;
    let selected = query.filters.trial.as_ref();
    let trials = (0..all_trials).filter(|trial| {
        selected.is_none_or(|numbers| {
            u32::try_from(trial + 1).is_ok_and(|number| numbers.contains(&number))
        })
    });
    let trials: Vec<_> = trials.collect();
    let numbers = |count: usize, selected: &Option<BTreeSet<u32>>| -> Vec<u32> {
        let numbers = 1..=u32::try_from(count).unwrap_or(u32::MAX);
        let chosen = |number: &u32| {
            selected
                .as_ref()
                .is_none_or(|numbers| numbers.contains(number))
        };
        numbers.filter(chosen).collect()
    };
    let failed = failed_cases(db, run.id).await?;
    let pair = |policies: Vec<u32>, conditions: &[u32]| -> Vec<Case> {
        let cases = policies.into_iter().flat_map(|policy| {
            let conditions = conditions.iter();
            conditions.map(move |condition| Case {
                policy,
                condition: *condition,
            })
        });
        cases.collect()
    };
    let mut every = pair(numbers(policies, &None), &numbers(conditions, &None));
    every.retain(|case| !failed.contains_key(case));
    let conditions = numbers(conditions, &query.filters.condition);
    let cases = pair(numbers(policies, &query.filters.policy), &conditions).into_iter();
    // A failed case has no rows. It must not look like a case with zero lines.
    let (without, cases): (Vec<_>, Vec<_>) = cases.partition(|case| failed.contains_key(case));
    let mut plan = Plan {
        center_days: tables.center_days,
        weekly_cases: Vec::new(),
        release_values: places
            .get(&Place::Releases)
            .into_iter()
            .flatten()
            .filter(|m| matches!(m.choice, Some("value" | "value_pct")))
            .map(|m| m.key)
            .collect(),
        history: Arc::default(),
        order_groups: BTreeMap::new(),
        calendar: super::distribution::Calendar::default(),
        query,
        trials,
        all_trials,
        cases,
        without_results: BTreeSet::new(),
        failed: Vec::new(),
        records: BTreeMap::new(),
    };
    let bases = plan.cases.iter().filter_map(|case| plan.base_of(*case));
    let bases: BTreeSet<_> = bases.collect();
    plan.without_results = bases
        .iter()
        .filter(|case| failed.contains_key(case))
        .copied()
        .collect();
    let shown = without.into_iter().map(|case| (case, CaseSide::Shown));
    let missing = plan.without_results.iter();
    let missing = missing.map(|case| (*case, CaseSide::Base));
    plan.failed = shown
        .chain(missing)
        .map(|(case, side)| FailedCase {
            policy: case.policy,
            condition: case.condition,
            side,
            error_message: failed.get(&case).cloned().unwrap_or_default(),
        })
        .collect();

    for place in places.keys() {
        check_values(db, run.id, &plan, &every, *place, retained).await?;
    }
    if places
        .get(&Place::ItemWeeks)
        .is_some_and(|ms| ms.iter().any(|m| m.choice == Some("stock_pct")))
        && let Some(source) = stock_base(&plan)
    {
        check_values(db, run.id, &plan, &every, source, retained).await?;
    }
    if places
        .get(&Place::Days)
        .into_iter()
        .flatten()
        .any(|m| m.key == super::OPEN_LATE_LINES && m.choice == Some("lines_pct"))
    {
        let mut all_dates = plan.clone();
        all_dates.query.filters.day = DateFilter::default();
        all_dates.query.filters.week = DateFilter::default();
        all_dates.query.filters.month = DateFilter::default();
        check_values(db, run.id, &all_dates, &every, Place::Lines, retained).await?;
    }
    // A record of the base can be absent in all shown cases.
    let bases: Vec<_> = bases
        .into_iter()
        .filter(|case| !plan.cases.contains(case))
        .collect();
    let known = [plan.cases.as_slice(), &bases].concat();
    let checked = if matches!(retained, Retained::AutomaticLimits) {
        every.as_slice()
    } else {
        known.as_slice()
    };
    if places.contains_key(&Place::Plans)
        || places.contains_key(&Place::Supplies)
        || places.contains_key(&Place::Orders)
        || places.contains_key(&Place::Reasons)
        || places.contains_key(&Place::Releases)
        || places.contains_key(&Place::PurchaseDays)
        || used.iter().any(|d| d.value_type() == DimensionType::Date)
            && (!matches!(retained, Retained::Page)
                || plan.query.metrics.iter().any(|m| m.choice.is_some()))
    {
        plan.calendar = super::distribution::calendar(db, run.id, &plan.query.filters).await?;
    }
    activity::check(db, run.id, &plan, checked, &places).await?;
    if let Some(metrics) = places.get(&Place::Releases) {
        releases::check(db, run.id, &plan, checked, metrics).await?;
    }
    for (place, key, table, column, limit) in [
        (
            Place::CenterDays,
            "center_details",
            "sim_center_detail",
            "gap_s",
            MAX_DAILY_VALUES,
        ),
        (
            Place::Sites,
            "scrap_days",
            "sim_site_cost_day",
            "scrapped_value",
            300_000,
        ),
        (
            Place::Sites,
            "job_reasons",
            "sim_site_cost_day",
            "reason_lot_size",
            300_000,
        ),
        (
            Place::PurchaseDays,
            "purchase_days",
            "sim_purchase_day",
            "orders",
            4_000_000,
        ),
    ] {
        let Some(metric) = places
            .get(&place)
            .into_iter()
            .flatten()
            .find(|m| m.detail().is_some_and(|d| d.0 == key))
        else {
            continue;
        };
        if place == Place::CenterDays && !tables.center_days {
            continue;
        }
        let missing = history::missing_cases(db, run.id, key).await?;
        let factory_stop = places[&place]
            .iter()
            .any(|m| m.key == super::STOP_OPEN_HOURS && !m.cost())
            && !used.contains(&Dimension::WorkCenter);
        if place == Place::CenterDays
            && !factory_stop
            && !used.contains(&Dimension::Day)
            && !used.contains(&Dimension::Month)
        {
            plan.weekly_cases = missing;
        } else if checked.iter().any(|c| missing.contains(c)) {
            let mut faults = super::Faults(Vec::new());
            faults.add(
                super::MetricFaultCode::NotRecorded,
                "unit",
                Some(metric),
                metric.reason(tables).into(),
                None,
            );
            return Err(error::invalid_metric_request(faults.0));
        }
        if key == "job_reasons" && plan.query.metrics.iter().any(|m| m.key == "scrapped_value") {
            continue;
        }
        check_detail(
            db,
            run.id,
            &plan.query.filters,
            checked,
            place,
            (table, column, limit),
            MAX_DAILY_VALUES,
        )
        .await?;
    }
    history::check_sources(db, run.id, &plan, checked).await?;
    for dimension in plan.query.by.clone() {
        if dimension.value_type() == DimensionType::Id {
            let filters = &plan.query.filters;
            // Hidden cases need distinct keys for the automatic limits. Only
            // the selected cases and bases can supply labels for the answer.
            let cases = if plan.query.metrics.iter().any(|m| m.choice.is_some()) {
                checked
            } else {
                &known
            };
            let ids = present_ids(db, run.id, filters, &places, dimension, cases).await?;
            let rows = read_records(db, run.id, [&plan.cases, &bases], dimension, ids).await?;
            plan.records.insert(dimension, Records::new(rows));
        }
    }
    for (place, daily) in [(Place::Items, ITEM_DAYS), (Place::CenterDays, CENTER_DAYS)] {
        if places.contains_key(&place) {
            check_daily_rows(db, run.id, &plan, daily).await?;
        }
    }
    plan.history =
        Arc::new(history::read(db, run, tables, &plan, &places, checked, retained).await?);
    Ok(Prepared {
        plan,
        places,
        bases,
        every,
    })
}

async fn check_detail(
    db: &mut PgConnection,
    run: Uuid,
    filters: &MetricFilters,
    checked: &[Case],
    place: Place,
    (table, column, limit): (&str, &str, usize),
    daily_limit: usize,
) -> Result<(), Error> {
    // Vendor IDs and their trial population exist even without purchase events.
    if place == Place::PurchaseDays {
        let mut sql = select(
            "coalesce(sum(cardinality(orders)),0)",
            "sim_vendor_result",
            None,
            run,
            None,
            filters,
        );
        releases::restrict(&mut sql, checked);
        let n: i64 = sql.build_query_scalar().fetch_one(&mut *db).await?;
        check_count(usize::try_from(n).unwrap_or(usize::MAX), 1, daily_limit)?;
    }
    let (columns, date, factor) = if place == Place::CenterDays {
        let Some(cut) = Cut::read(db, run, CENTER_DAYS, filters).await? else {
            return Ok(());
        };
        // Cut::values reads a contiguous slice, including gaps in a date list.
        (
            "count(*)".to_owned(),
            None,
            (cut.until - cut.from).saturating_mul(cut.trials),
        )
    } else {
        (
            format!("coalesce(sum(cardinality({column})),0)"),
            Some("day"),
            1,
        )
    };
    let mut sql = select(&columns, table, date, run, None, filters);
    releases::restrict(&mut sql, checked);
    let n: i64 = sql.build_query_scalar().fetch_one(db).await?;
    check_count(usize::try_from(n).unwrap_or(usize::MAX), factor, limit)
}

pub(super) async fn answer(
    db: &mut PgConnection,
    run: &RunRecord,
    tables: Recorded,
    query: Query,
) -> Result<MetricAnswer, Error> {
    let Prepared {
        plan,
        places,
        bases,
        ..
    } = prepare(db, run, tables, query, Retained::Page).await?;
    let plan = Arc::new(plan);

    let mut tables = Vec::with_capacity(places.len());
    for (place, metrics) in places {
        let table = Table::new(&plan, place, metrics);
        let table = if plan.query.base.is_some() {
            compared(db, run.id, place, table).await?
        } else {
            let mut table = table;
            for case in &plan.cases {
                table = load(db, run.id, place, table, *case).await?;
                check_rows(&plan.query, table.groups.len())?;
            }
            table
        };
        tables.push(table);
    }
    let sorted = blocking(move || Sorted::new(tables)).await?;
    check_rows(&plan.query, sorted.groups.len())?;
    let mut answer = page(db, run, &plan, &bases, &sorted).await?;
    answer.best = sorted.best;
    answer.without_cost = lines_without_cost(db, run.id, &plan).await?;
    Ok(answer)
}

/// Counts the lines that the metrics by value leave out, or returns nothing without such a metric.
pub(super) async fn lines_without_cost(
    db: &mut PgConnection,
    run: Uuid,
    plan: &Plan,
) -> sqlx::Result<Option<Vec<LinesWithoutCost>>> {
    if !plan.release_values.is_empty() {
        return releases::without_cost(db, run, plan).await.map(Some);
    }
    if !plan.query.metrics.iter().any(|row| row.is_line_value()) {
        return Ok(None);
    }
    let columns = "policy_number, condition_number, count(*)";
    let (table, date) = ("sim_line_result", Some("need_date"));
    let mut sql = select(columns, table, date, run, None, &plan.query.filters);
    sql.push(
        " AND standard_cost IS NULL GROUP BY policy_number, condition_number
          ORDER BY policy_number, condition_number",
    );
    let rows: Vec<(i32, i32, i64)> = sql.build_query_as().fetch_all(db).await?;
    let bases: BTreeSet<_> = plan.cases.iter().filter_map(|c| plan.base_of(*c)).collect();
    let mut found = Vec::new();
    for side in [CaseSide::Shown, CaseSide::Base] {
        for (policy, condition, lines) in &rows {
            let number = |number: i32| u32::try_from(number).unwrap_or_default();
            let (policy, condition) = (number(*policy), number(*condition));
            let case = Case { policy, condition };
            let used = match side {
                CaseSide::Shown => plan.cases.contains(&case),
                CaseSide::Base => bases.contains(&case),
            };
            if used {
                found.push(LinesWithoutCost {
                    side,
                    policy,
                    condition,
                    lines: *lines,
                });
            }
        }
    }
    Ok(Some(found))
}

/// Adds the rows of all cases with the differences to their bases.
async fn compared(
    db: &mut PgConnection,
    run: Uuid,
    place: Place,
    mut table: Table,
) -> Result<Table, Error> {
    let plan = Arc::clone(&table.plan);
    let mut sides = Sides {
        plan: Arc::clone(&plan),
        place,
        metrics: table.metrics.clone(),
        known: None,
    };
    for case in plan.cases_by_base() {
        let (shown, other) = sides.read(db, run, case).await?;
        table = blocking(move || {
            table.compare(case, &shown, other.as_deref());
            table
        })
        .await?;
        check_rows(&plan.query, table.groups.len())?;
    }
    Ok(table)
}

/// Reads the values of the cases of a plan together with those of their bases.
pub(super) struct Sides {
    plan: Arc<Plan>,
    place: Place,
    metrics: Vec<&'static Metric>,
    /// The base of the last case.
    known: Option<(Case, Arc<Side>)>,
}

impl Sides {
    /// Returns nothing if the metrics are not all in one table.
    pub(super) fn new(prepared: &Prepared, plan: Arc<Plan>) -> Option<Self> {
        let mut places = prepared.places.iter();
        let (place, metrics) = places.next().filter(|_| places.len() == 0)?;
        Some(Self {
            plan,
            place: *place,
            metrics: metrics.clone(),
            known: None,
        })
    }

    /// Returns the values of a case and those of its base, if the base has results.
    pub(super) async fn read(
        &mut self,
        db: &mut PgConnection,
        run: Uuid,
        case: Case,
    ) -> Result<(Arc<Side>, Option<Arc<Side>>), Error> {
        let base = self.plan.base_of(case);
        let base = base.filter(|base| !self.plan.without_results.contains(base));
        if let Some(base) = base
            && self.known.as_ref().is_none_or(|(case, _)| *case != base)
        {
            // Two bases together need too much memory.
            drop(self.known.take());
            self.known = Some((base, Arc::new(self.side(db, run, base).await?)));
        }
        let other = self.known.as_ref();
        let other = other.filter(|(known, _)| Some(*known) == base);
        let other = other.map(|(_, side)| Arc::clone(side));
        let shown = match &other {
            Some(other) if base == Some(case) => Arc::clone(other),
            _ => Arc::new(self.side(db, run, case).await?),
        };
        Ok((shown, other))
    }

    async fn side(&self, db: &mut PgConnection, run: Uuid, case: Case) -> Result<Side, Error> {
        let mut empty = Table::new(&self.plan, self.place, self.metrics.clone());
        empty.side = Some(Side::new());
        let filled = load(db, run, self.place, empty, case).await?;
        Ok(filled.side.unwrap_or_default())
    }
}

/// Reads the rows of a case and adds their groups.
async fn load(
    db: &mut PgConnection,
    run: Uuid,
    place: Place,
    mut table: Table,
    case: Case,
) -> Result<Table, Error> {
    let plan = Arc::clone(&table.plan);
    let filters = &plan.query.filters;
    match place {
        Place::Plans | Place::Supplies | Place::Reasons | Place::Orders => {
            activity::load(db, run, case, table, place).await
        }
        Place::Releases => {
            let rows = releases::rows(db, run, case, filters).await?;
            blocking(move || {
                releases::add(&mut table, case, &rows)?;
                Ok(table)
            })
            .await?
        }
        Place::Trials => {
            let trials = results(db, run, case, &plan.trials, false).await?;
            add_trials(&mut table, case, &trials);
            Ok(table)
        }
        Place::Centers => {
            let trials = results(db, run, case, &plan.trials, true).await?;
            add_centers(&mut table, case, &trials);
            Ok(table)
        }
        Place::Days => {
            let rows = day_rows(db, run, case, filters, &table.metrics).await?;
            calculate(table, case, rows, add_days).await
        }
        Place::Sites => {
            let rows = site_rows(db, run, case, filters, &table.metrics).await?;
            calculate(table, case, rows, add_sites).await
        }
        Place::Lines => {
            let rows = line_rows(db, run, case, filters).await?;
            blocking(move || {
                add_lines(&mut table, case, &rows)?;
                Ok(table)
            })
            .await?
        }
        Place::CenterDays => {
            let selected = filters.ids.contains_key(&Dimension::WorkCenter);
            let by_center = selected || plan.query.by.contains(&Dimension::WorkCenter);
            let daily = plan.center_days
                && !plan.weekly_cases.contains(&case)
                && table.metrics.iter().any(|m| m.station_detail());
            let rows = center_rows(db, run, case, filters, by_center, daily).await?;
            let mut weeks = BTreeMap::new();
            if !daily
                && table
                    .metrics
                    .iter()
                    .any(|m| m.weekly() || m.key == super::STOP_OPEN_HOURS)
            {
                let columns = if !by_center
                    && table
                        .metrics
                        .iter()
                        .any(|m| m.cost() && m.key == super::STOP_OPEN_HOURS)
                {
                    "work_center_id,week,waiting_seconds,gap_seconds,coalesce((SELECT open_once_seconds FROM sim_shared_stop s WHERE (s.sim_run_id,s.policy_number,s.condition_number,s.work_center_id,s.week)=(sim_center_week.sim_run_id,sim_center_week.policy_number,sim_center_week.condition_number,sim_center_week.work_center_id,sim_center_week.week)),stop_open_seconds) AS stop_open_seconds"
                } else {
                    "work_center_id,week,waiting_seconds,gap_seconds,stop_open_seconds"
                };
                let mut query = select(
                    columns,
                    "sim_center_week",
                    Some("week"),
                    run,
                    Some(case),
                    filters,
                );
                for row in query.build_query_as::<CenterWeek>().fetch_all(db).await? {
                    weeks.insert((row.work_center_id, row.week), row);
                }
            }
            blocking(move || {
                add_center_days(&mut table, case, &rows, &weeks);
                table
            })
            .await
        }
        Place::Items => {
            let empty = table.metrics.iter().any(|m| m.key == "items_without_stock");
            let coverage = table
                .metrics
                .iter()
                .any(|m| m.choice == Some("days_of_supply"));
            let rows = stock_rows(db, run, case, filters, empty, coverage).await?;
            calculate(table, case, rows, |table, case, rows| {
                add_stock(table, case, rows, None)
            })
            .await
        }
        Place::ItemWeeks => {
            let rows = weekly_stock_rows(db, run, case, filters).await?;
            let mut totals = None;
            if table.metrics.iter().any(|m| m.choice == Some("stock_pct"))
                && let Some(source) = stock_base(&plan)
            {
                totals = Some(stock_totals(db, run, case, &plan, source).await?);
            }
            blocking(move || {
                add_stock(&mut table, case, &rows, totals);
                table
            })
            .await
        }
        Place::Supply => {
            let rows = supply_rows(db, run, case, filters).await?;
            calculate(table, case, rows, add_supply).await
        }
        Place::PurchaseDays => {
            let vendors = select(
                "vendor_id",
                "sim_vendor_result",
                None,
                run,
                Some(case),
                filters,
            )
            .build_query_scalar::<Uuid>()
            .fetch_all(&mut *db)
            .await?;
            let rows = select(
                "*",
                "sim_purchase_day",
                Some("day"),
                run,
                Some(case),
                filters,
            )
            .build_query_as::<VendorRow>()
            .fetch_all(db)
            .await?;
            blocking(move || {
                add_purchase_days(&mut table, case, &vendors, &rows)?;
                Ok(table)
            })
            .await?
        }
        Place::Vendors => {
            let table_name = "sim_vendor_result";
            let rows = select("*", table_name, None, run, Some(case), filters)
                .build_query_as()
                .fetch_all(&mut *db)
                .await?;
            if rows.is_empty()
                && table.metrics.iter().all(|m| m.purchase_detail())
                && !table.plan.query.by.contains(&Dimension::Vendor)
                && !filters.ids.contains_key(&Dimension::Vendor)
                && sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT FROM sim_case_recording
                     WHERE sim_run_id=$1 AND policy_number=$2 AND condition_number=$3
                     AND 'purchase_days'=ANY(recorded_metrics))",
                )
                .bind(run)
                .bind(i64::from(case.policy))
                .bind(i64::from(case.condition))
                .fetch_one(db)
                .await?
            {
                let group = table.plan.group(|d| match d {
                    Dimension::Policy => case.policy,
                    Dimension::Condition => case.condition,
                    _ => 0,
                });
                vendor_groups(&mut table, BTreeMap::from([(group, Vec::new())]));
                return Ok(table);
            }
            calculate(table, case, rows, add_vendors).await
        }
    }
}

/// Reads the message of each failed case. An old run has none.
async fn failed_cases(db: &mut PgConnection, run: Uuid) -> sqlx::Result<BTreeMap<Case, String>> {
    let ends = cases::read(db, run).await?.into_iter();
    let failed = ends.filter_map(|end| {
        let (policy, condition) = end.case.numbers();
        // A library can append its stack after the first line.
        let message = end.failure?;
        let message = message.lines().next().unwrap_or_default().to_owned();
        Some((Case { policy, condition }, message))
    });
    Ok(failed.collect())
}

/// Runs a calculation outside the threads of the database sessions.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    let work = tokio::task::spawn_blocking(work);
    work.await.map_err(|source| error::task(&source))
}

async fn calculate<R: Send + 'static>(
    mut table: Table,
    case: Case,
    rows: Vec<R>,
    add: fn(&mut Table, Case, &[R]),
) -> Result<Table, Error> {
    blocking(move || {
        add(&mut table, case, &rows);
        table
    })
    .await
}

// ---- The sources ----

/// The selected trials of a case by their position. A case without results has none.
type Results = BTreeMap<usize, TrialValues>;

/// Reads the rows of `sim_result` that the request needs.
///
/// A run can have 1,000,000 of them, each with the hours of many work centers.
async fn results(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    trials: &[usize],
    work_centers: bool,
) -> Result<Results, Error> {
    let numbers = trials
        .iter()
        .filter_map(|trial| u32::try_from(trial + 1).ok());
    let numbers: Vec<_> = numbers.collect();
    let mut found = read_trials(db, run, case, &numbers, work_centers).await?;
    let places = trials.iter().zip(&numbers);
    Ok(places
        .filter_map(|(trial, number)| Some((*trial, found.remove(number)?)))
        .collect())
}

fn add_trials(table: &mut Table, case: Case, trials: &Results) {
    let group = table.plan.group(|dimension| match dimension {
        Dimension::Policy => case.policy,
        Dimension::Condition => case.condition,
        _ => 0,
    });
    let value = |metric: &Metric, trial: usize| {
        let read = match metric.source {
            Source::Trial(read) | Source::Jobs(read, _) => Some(read),
            Source::Days(read, _) | Source::Lines(read, _) | Source::Centers(read, _) => read,
            _ => None,
        };
        let Some(values) = trials.get(&trial) else {
            return Found::Missing;
        };
        if metric.choice == Some("stock_pct") {
            return percent(values.stock_value_avg, values.stock_value_avg).into();
        }
        let amount = read.and_then(|read| read(values));
        if metric.choice == Some("estimate_pct") {
            return amount
                .and_then(|x| percent(x, values.output_standard_cost))
                .map(round_stored)
                .into();
        }
        match amount {
            None if values.lines_due > 0
                && values.lines_on_time == values.lines_due
                && matches!(metric.source, Source::Lines(..)) =>
            {
                Found::AllOnTime
            }
            value => value.map(round_stored).into(),
        }
    };
    table.add(group, |trial| trials.contains_key(&trial), value);
}

fn center_id(hours: &WorkCenterHours) -> Uuid {
    // The store refuses every other key.
    Uuid::try_parse(&hours.work_center_id.0).unwrap_or_default()
}

fn add_centers(table: &mut Table, case: Case, trials: &Results) {
    let plan = Arc::clone(&table.plan);
    let selected = plan.query.filters.ids.get(&Dimension::WorkCenter);
    let mut centers = BTreeMap::<Group, BTreeSet<Uuid>>::new();
    // Every trial has the same work centers.
    let first = trials.values().next();
    for hours in first.map_or(&[][..], |trial| &trial.work_centers) {
        let id = center_id(hours);
        if selected.is_some_and(|ids| !ids.contains(&id)) {
            continue;
        }
        let group = table.plan.group(|dimension| match dimension {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            Dimension::WorkCenter => table.plan.record(dimension, id),
            _ => 0,
        });
        centers.entry(group).or_default().insert(id);
    }
    // Each trial has its rows once, also if the answer has a group for each work center.
    let rows: BTreeMap<_, BTreeMap<_, _>> = trials
        .iter()
        .map(|(trial, values)| {
            let hours = values.work_centers.iter();
            (*trial, hours.map(|row| (center_id(row), row)).collect())
        })
        .collect();
    for (group, ids) in centers {
        let value = |metric: &Metric, trial: usize| {
            let (Source::Centers(_, read), Some(hours)) = (metric.source, rows.get(&trial)) else {
                return Found::Missing;
            };
            let hours: Vec<_> = ids.iter().filter_map(|id| hours.get(id).copied()).collect();
            if metric.key == super::STOP_OPEN_HOURS && metric.choice == Some("open_pct") {
                // Each duration came from whole seconds. Six decimal places of
                // hours lose at most 0.0018 seconds. Recover before adding centers.
                let seconds = |h: Decimal| h.checked_mul(SECONDS_PER_HOUR).map(|s| s.round());
                let open = hours
                    .iter()
                    .try_fold(Decimal::ZERO, |s, h| s.checked_add(seconds(h.open_hours)?));
                let stop = if selected.is_none() && !plan.query.by.contains(&Dimension::WorkCenter)
                {
                    trials.get(&trial).and_then(|v| seconds(v.stop_open_hours?))
                } else {
                    hours.iter().try_fold(Decimal::ZERO, |s, h| {
                        s.checked_add(seconds(h.stop_open_hours?)?)
                    })
                };
                return stop
                    .zip(open)
                    .and_then(|(x, b)| percent(x, b))
                    .map(round_stored)
                    .into();
            }
            let value = match hours[..] {
                [] => None,
                [only] => read(only),
                // A percent of several work centers comes from the sums of their hours.
                [first, ..] => {
                    let sum =
                        |of: fn(&WorkCenterHours) -> Decimal| hours.iter().map(|h| of(h)).sum();
                    read(&work_center_hours(
                        first.work_center_id.clone(),
                        sum(|h| h.setup_hours),
                        sum(|h| h.run_hours),
                        sum(|h| h.stop_hours),
                        sum(|h| h.open_hours),
                    ))
                }
            };
            value.map(round_stored).into()
        };
        table.add(group, |trial| trials.contains_key(&trial), value);
    }
}

/// The seconds of a work center on each counted day.
#[derive(Debug, sqlx::FromRow)]
struct CenterRow {
    work_center_id: Uuid,
    days: Vec<NaiveDate>,
    open_seconds: Vec<i64>,
    /// The trials of one day after those of the day before, as in the next lists.
    setup_seconds: Vec<i64>,
    run_seconds: Vec<i64>,
    standard_seconds: Vec<Decimal>,
    stop_seconds: Vec<i64>,
    #[sqlx(default)]
    gap_s: Vec<i64>,
    #[sqlx(default)]
    waiting_s: Vec<i64>,
    #[sqlx(default)]
    stop_open_s: Vec<i64>,
}

/// Seconds of some work centers on some days in one trial.
#[derive(Debug, Clone, Copy, Default)]
struct CenterTime {
    open: Decimal,
    setup: Decimal,
    run: Decimal,
    standard: Decimal,
    stop: Decimal,
}

impl CenterTime {
    fn add(self, other: Self) -> Option<Self> {
        Some(Self {
            open: self.open.checked_add(other.open)?,
            setup: self.setup.checked_add(other.setup)?,
            run: self.run.checked_add(other.run)?,
            standard: self.standard.checked_add(other.standard)?,
            stop: self.stop.checked_add(other.stop)?,
        })
    }
}

impl CenterRow {
    fn time(&self, day: usize, trial: usize) -> Option<CenterTime> {
        let trials = self
            .run_seconds
            .len()
            .checked_div(self.open_seconds.len())?;
        let place = day * trials + trial;
        let of = |list: &[i64], place: usize| list.get(place).copied().map(Decimal::from);
        Some(CenterTime {
            open: of(&self.open_seconds, day)?,
            setup: of(&self.setup_seconds, place)?,
            run: of(&self.run_seconds, place)?,
            standard: *self.standard_seconds.get(place)?,
            stop: of(&self.stop_seconds, place)?,
        })
    }
}

#[derive(sqlx::FromRow)]
struct CenterWeek {
    work_center_id: Uuid,
    week: NaiveDate,
    waiting_seconds: Vec<i64>,
    gap_seconds: Option<Vec<i64>>,
    stop_open_seconds: Vec<i64>,
}

fn add_center_days(
    table: &mut Table,
    case: Case,
    rows: &[CenterRow],
    weeks: &BTreeMap<(Uuid, NaiveDate), CenterWeek>,
) {
    let plan = Arc::clone(&table.plan);
    let groups = by_days(
        &plan,
        case,
        rows,
        |row| &row.days,
        |row, dimension| match dimension {
            Dimension::WorkCenter => plan.record(dimension, row.work_center_id),
            _ => 0,
        },
    );
    for (group, centers) in groups {
        // A sparse week without a row has zero waits and stops.
        let mut selected = BTreeSet::new();
        if !weeks.is_empty() {
            for (row, days) in &centers {
                for &day in days {
                    selected.insert((row.work_center_id, week(row.days[day])));
                }
            }
        }
        let station_value = |m: &Metric, trial: usize, open: Decimal| {
            let seconds = if plan.center_days && !plan.weekly_cases.contains(&case) {
                centers.iter().try_fold(Decimal::ZERO, |sum, (row, days)| {
                    let values = match m.key {
                        "free_hours" => &row.gap_s,
                        "waiting_hours" => &row.waiting_s,
                        _ => &row.stop_open_s,
                    };
                    let seconds = days.iter().try_fold(Decimal::ZERO, |s, d| {
                        s.checked_add(Decimal::from(*values.get(d * plan.all_trials + trial)?))
                    })?;
                    sum.checked_add(if m.cost() {
                        seconds.checked_mul(*plan.history.rates.get(&row.work_center_id)?)?
                    } else {
                        seconds
                    })
                })?
            } else {
                selected.iter().filter_map(|id| weeks.get(id)).try_fold(
                    Decimal::ZERO,
                    |s, row| {
                        let values = match m.key {
                            "free_hours" => row.gap_seconds.as_ref()?,
                            "waiting_hours" => &row.waiting_seconds,
                            _ => &row.stop_open_seconds,
                        };
                        let seconds = Decimal::from(*values.get(trial)?);
                        s.checked_add(if m.cost() {
                            seconds.checked_mul(*plan.history.rates.get(&row.work_center_id)?)?
                        } else {
                            seconds
                        })
                    },
                )?
            };
            match m.choice {
                Some("average_queue") => seconds.checked_div(open),
                Some("open_pct") => percent(seconds, open),
                _ => seconds.checked_div(SECONDS_PER_HOUR),
            }
        };
        // Every percent comes from the sums of the seconds.
        let time = |trial: usize| {
            let mut times = centers
                .iter()
                .flat_map(|(row, days)| days.iter().map(move |day| row.time(*day, trial)));
            times.try_fold(CenterTime::default(), |sum, time| sum.add(time?))
        };
        let value = |metric: &Metric, trial: usize| {
            let value = time(trial).and_then(|time| match metric.source {
                Source::Weekly => station_value(metric, trial, time.open),
                _ if metric.cost() => centers
                    .iter()
                    .try_fold(Decimal::ZERO, |sum, (row, days)| {
                        let rate = *plan.history.rates.get(&row.work_center_id)?;
                        let seconds = days.iter().try_fold(Decimal::ZERO, |s, d| {
                            let t = row.time(*d, trial)?;
                            s.checked_add(match metric.key {
                                "open_hours" => t.open,
                                "setup_hours" => t.setup,
                                "run_hours" => t.run,
                                "standard_hours" => t.standard,
                                super::STOP_HOURS => t.stop,
                                "efficiency_pct" => t.run.checked_sub(t.standard)?,
                                "load_pct" => t.setup.checked_add(t.run)?,
                                _ => return None,
                            })
                        })?;
                        sum.checked_add(seconds.checked_mul(rate)?)
                    })?
                    .checked_div(SECONDS_PER_HOUR),
                Source::Centers(..) if metric.key == super::STOP_OPEN_HOURS => {
                    station_value(metric, trial, time.open)
                }
                Source::Centers(_, read) => read(&work_center_hours(
                    // The row belongs to the group and not to one work center.
                    ExtKey(String::new()),
                    time.setup / SECONDS_PER_HOUR,
                    time.run / SECONDS_PER_HOUR,
                    time.stop / SECONDS_PER_HOUR,
                    time.open / SECONDS_PER_HOUR,
                )),
                Source::RunTimes(read) => read(&RunTime {
                    open: time.open,
                    setup: time.setup,
                    stop: time.stop,
                    standard: time.standard,
                    real: time.run,
                }),
                _ => None,
            });
            value.map(round_stored).into()
        };
        table.add(group, |_| true, value);
    }
}

/// Puts the days of each row into the groups of the request, if the date filters leave them.
///
/// `number` gives the number of a record in a dimension.
fn by_days<'a, R>(
    plan: &Plan,
    case: Case,
    rows: &'a [R],
    days: fn(&R) -> &[NaiveDate],
    number: impl Fn(&R, Dimension) -> u32,
) -> BTreeMap<Group, Vec<(&'a R, Vec<usize>)>> {
    let filters = &plan.query.filters;
    let mut groups = BTreeMap::<Group, Vec<(&R, Vec<usize>)>>::new();
    for row in rows {
        let mut of_row = BTreeMap::<Group, Vec<usize>>::new();
        for (index, day) in days(row).iter().copied().enumerate() {
            let monday = week(day);
            if !filters.includes(day) {
                continue;
            }
            let group = plan.group(|dimension| match dimension {
                Dimension::Policy => case.policy,
                Dimension::Condition => case.condition,
                Dimension::Day => date_number(day),
                Dimension::Week => date_number(monday),
                Dimension::Month => date_number(month(day)),
                other => number(row, other),
            });
            of_row.entry(group).or_default().push(index);
        }
        for (group, days) in of_row {
            groups.entry(group).or_default().push((row, days));
        }
    }
    groups
}

#[derive(Debug, sqlx::FromRow)]
struct DayRow {
    day: NaiveDate,
    seconds: i32,
    purchased_value: Vec<Decimal>,
    assembly_value: Vec<Decimal>,
    finished_value: Vec<Decimal>,
    stock_value: Vec<Decimal>,
    wip_value: Vec<Decimal>,
    transit_value: Vec<Decimal>,
    processing_value: Vec<Decimal>,
    open_late_lines: Vec<i32>,
    due: i64,
}

impl DayRow {
    fn value(&self, column: DayColumn, trial: usize) -> Option<Decimal> {
        let values = match column {
            DayColumn::Purchased => &self.purchased_value,
            DayColumn::Assembly => &self.assembly_value,
            DayColumn::Finished => &self.finished_value,
            DayColumn::Stock => &self.stock_value,
            DayColumn::Wip => &self.wip_value,
            DayColumn::Transit => &self.transit_value,
            DayColumn::Processing => &self.processing_value,
            DayColumn::OpenLateLines => {
                return self.open_late_lines.get(trial).copied().map(Decimal::from);
            }
        };
        values.get(trial).copied()
    }
}

/// Averages values with the length of their time as weight.
fn weighted(values: impl Iterator<Item = (Option<Decimal>, i32)>) -> Option<Decimal> {
    let (mut area, mut seconds) = (Decimal::ZERO, Decimal::ZERO);
    for (value, length) in values {
        let length = Decimal::from(length);
        area = area.checked_add(value?.checked_mul(length)?)?;
        seconds += length;
    }
    area.checked_div(seconds)
}

fn add_days(table: &mut Table, case: Case, rows: &[DayRow]) {
    let mut groups = BTreeMap::<Group, Vec<&DayRow>>::new();
    for row in rows {
        let group = table.plan.group(|dimension| match dimension {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            Dimension::Day => date_number(row.day),
            Dimension::Week => date_number(week(row.day)),
            Dimension::Month => date_number(month(row.day)),
            _ => 0,
        });
        groups.entry(group).or_default().push(row);
    }
    for (group, days) in groups {
        let value = |metric: &Metric, trial: usize| {
            if metric.key == super::STOCK_VALUE && metric.choice == Some("stock_pct") {
                let stock = weighted(
                    days.iter()
                        .map(|d| (d.stock_value.get(trial).copied(), d.seconds)),
                );
                return stock.and_then(|s| percent(s, s)).into();
            }
            let Source::Days(_, columns) = metric.source else {
                return Found::Missing;
            };
            let of_day = |day: &&DayRow| {
                let mut values = columns.iter().map(|column| day.value(*column, trial));
                let total = values.try_fold(Decimal::ZERO, |sum, value| sum.checked_add(value?));
                (total, day.seconds)
            };
            if metric.unit == MetricUnit::Percent {
                let areas = days
                    .iter()
                    .try_fold((Decimal::ZERO, Decimal::ZERO), |(a, b), d| {
                        let length = Decimal::from(d.seconds);
                        let base = match metric.choice {
                            Some("lines_pct") => Decimal::from(d.due),
                            Some("stock_pct") => *d.stock_value.get(trial)?,
                            _ => [
                                &d.stock_value,
                                &d.wip_value,
                                &d.transit_value,
                                &d.processing_value,
                            ]
                            .into_iter()
                            .try_fold(Decimal::ZERO, |s, x| s.checked_add(*x.get(trial)?))?,
                        };
                        Some((
                            a.checked_add(of_day(d).0?.checked_mul(length)?)?,
                            b.checked_add(base.checked_mul(length)?)?,
                        ))
                    });
                return areas
                    .and_then(|(a, b)| percent(a, b))
                    .map(round_stored)
                    .into();
            }
            weighted(days.iter().map(of_day)).map(round_stored).into()
        };
        table.add(group, |_| true, value);
    }
}

#[derive(Debug, sqlx::FromRow)]
struct SiteRow {
    site_location_id: Uuid,
    day: NaiveDate,
    seconds: i32,
    stock_value: Vec<Decimal>,
    output_standard_cost: Vec<Decimal>,
    job_cost_at_standard: Vec<Decimal>,
    cause_scrap: Vec<Decimal>,
    shipped_value: Vec<Decimal>,
    #[sqlx(default)]
    reason_lot_size: Vec<Decimal>,
    #[sqlx(default)]
    reason_run_time: Vec<Decimal>,
    #[sqlx(default)]
    reason_material: Vec<Decimal>,
    #[sqlx(default)]
    reason_source: Vec<Decimal>,
    #[sqlx(default)]
    scrapped_value: Vec<Decimal>,
    #[sqlx(default)]
    loss_value: Vec<Decimal>,
}

/// Adds the completed jobs of one trial.
fn job_costs(rows: &[&SiteRow], trial: usize) -> Option<JobCosts> {
    let total = |column: fn(&SiteRow) -> &[Decimal]| {
        let mut values = rows.iter().map(|row| column(row).get(trial).copied());
        values.try_fold(Decimal::ZERO, |sum, value| sum.checked_add(value?))
    };
    Some(JobCosts {
        output: total(|row| &row.output_standard_cost)?,
        at_standard: total(|row| &row.job_cost_at_standard)?,
        scrap: total(|row| &row.cause_scrap)?,
    })
}

fn add_sites(table: &mut Table, case: Case, rows: &[SiteRow]) {
    let mut groups = BTreeMap::<Group, Vec<&SiteRow>>::new();
    for row in rows {
        let group = table.plan.group(|dimension| match dimension {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            Dimension::Day => date_number(row.day),
            Dimension::Week => date_number(week(row.day)),
            Dimension::Month => date_number(month(row.day)),
            Dimension::Site => table.plan.record(dimension, row.site_location_id),
            _ => 0,
        });
        groups.entry(group).or_default().push(row);
    }
    for (group, rows) in groups {
        // The stock of a day is the sum of its sites.
        let mut days = BTreeMap::<_, Vec<_>>::new();
        for row in &rows {
            days.entry(row.day).or_default().push(row);
        }
        let stock = |trial: usize| {
            weighted(days.values().map(|sites| {
                let mut values = sites.iter().map(|row| row.stock_value.get(trial).copied());
                let total = values.try_fold(Decimal::ZERO, |sum, value| sum.checked_add(value?));
                (total, sites[0].seconds)
            }))
        };
        let value = |metric: &Metric, trial: usize| {
            let value = match metric.source {
                Source::Items { .. } => stock(trial).and_then(|s| percent(s, s)),
                Source::Shipments => rows.iter().try_fold(Decimal::ZERO, |s, row| {
                    s.checked_add(*row.shipped_value.get(trial)?)
                }),
                Source::Trial(_) if metric.cost_detail() => {
                    let amount = rows.iter().try_fold(Decimal::ZERO, |s, row| {
                        let list = match metric.key {
                            "cause_lot_size" => &row.reason_lot_size,
                            "cause_run_time" => &row.reason_run_time,
                            "cause_source" => &row.reason_source,
                            "cause_material" => &row.reason_material,
                            "scrapped_value" => &row.scrapped_value,
                            "loss_value" => &row.loss_value,
                            _ => return None,
                        };
                        s.checked_add(*list.get(trial)?)
                    });
                    if metric.choice == Some("estimate_pct") {
                        amount.and_then(|a| percent(a, job_costs(&rows, trial)?.output))
                    } else {
                        amount
                    }
                }
                Source::Jobs(_, read) => job_costs(&rows, trial).and_then(|costs| {
                    if metric.choice == Some("estimate_pct") {
                        percent(read(&costs)?, costs.output)
                    } else {
                        read(&costs)
                    }
                }),
                _ => stock(trial),
            };
            value.map(round_stored).into()
        };
        table.add(group, |_| true, value);
    }
}

#[derive(Debug, sqlx::FromRow)]
struct LineRow {
    sales_order_line_id: Uuid,
    sales_order_id: Uuid,
    customer_id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    need_date: NaiveDate,
    quantity: Decimal,
    standard_cost: Option<Decimal>,
    days_late: Vec<Option<i16>>,
    open_days: Vec<Option<i16>>,
}

impl LineRow {
    fn group(&self, plan: &Plan, case: Case) -> Group {
        plan.group(|dimension| match dimension {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            Dimension::Day => date_number(self.need_date),
            Dimension::Week => date_number(week(self.need_date)),
            Dimension::Month => date_number(month(self.need_date)),
            Dimension::Item => plan.record(dimension, self.item_id),
            Dimension::Site => plan.record(dimension, self.site_location_id),
            Dimension::Customer => plan.record(dimension, self.customer_id),
            Dimension::Order => plan.record(dimension, self.sales_order_id),
            Dimension::Line => plan.record(dimension, self.sales_order_line_id),
            _ => 0,
        })
    }

    /// Returns the days past the need date and whether the line shipped.
    fn result(&self, trial: usize) -> Option<(u32, bool)> {
        let days = |list: &[Option<i16>]| {
            let days = list.get(trial).copied().flatten()?;
            u32::try_from(days).ok()
        };
        let shipped = days(&self.days_late).map(|days| (days, true));
        shipped.or_else(|| days(&self.open_days).map(|days| (days, false)))
    }
}

impl Tally {
    fn count(&mut self, days: u32, shipped: bool) {
        self.due += 1;
        self.past_days += days;
        self.most_past = self.most_past.max(days);
        if shipped && days == 0 {
            self.on_time += 1;
        } else if shipped {
            self.late += 1;
            self.late_days += days;
            self.most_late = self.most_late.max(days);
        }
    }

    /// Adds the value of a line with an estimated cost. An absent value is too large.
    fn add_value(&mut self, value: Option<Decimal>, days: u32, shipped: bool) {
        match value.and_then(|value| self.values.add(value, days, shipped)) {
            Some(values) => self.values = values,
            None => self.too_large = true,
        }
    }
}

fn matches_sale(metric: &Metric, days: u32, shipped: bool) -> bool {
    match metric.key {
        "lines_on_time" => shipped && days == 0,
        "lines_late" => shipped && days > 0,
        super::NOT_SHIPPED => !shipped,
        "missed_lines" => !shipped || days > 0,
        _ => true,
    }
}

// The denominator keeps the selected dates and records, including all late classes.
fn sale(
    metric: &Metric,
    rows: &[&LineRow],
    trial: usize,
    class: Option<u32>,
    classes: Option<&BTreeSet<LateClass>>,
) -> Option<Decimal> {
    let orders = matches!(metric.choice, Some("orders" | "orders_pct"));
    let mut all = BTreeSet::new();
    let mut matching = BTreeSet::new();
    let (mut part, mut base) = (Decimal::ZERO, Decimal::ZERO);
    let mut valued = false;
    for row in rows {
        let (days, shipped) = row.result(trial)?;
        let actual = if shipped {
            LateClass::of_days(days)
        } else {
            LateClass::NotShipped
        };
        let selected = class.is_none_or(|n| n == class_number(actual))
            && classes.is_none_or(|set| set.contains(&actual))
            && matches_sale(metric, days, shipped);
        if orders {
            all.insert(row.sales_order_id);
            if selected {
                matching.insert(row.sales_order_id);
            }
            continue;
        }
        let amount = if metric.quantity() {
            row.quantity
        } else if metric.is_line_value() {
            let Some(cost) = row.standard_cost else {
                continue;
            };
            valued = true;
            row.quantity.checked_mul(cost)?
        } else {
            Decimal::ONE
        };
        if metric.unit == MetricUnit::Percent {
            base = base.checked_add(amount)?;
        }
        if selected {
            part = part.checked_add(amount)?
        }
    }
    if orders {
        part = Decimal::from(matching.len());
        base = Decimal::from(all.len());
    }
    if metric.is_line_value() && !valued {
        return None;
    }
    if metric.unit == MetricUnit::Percent {
        percent(part, base)
    } else {
        Some(part)
    }
}

fn check_expansion(q: &Query, groups: usize, trials: usize) -> Result<(), Error> {
    // Each generated group holds one value for every selected trial,
    // even when the trials do not appear as separate answer rows.
    check_count(groups, trials, MAX_LINE_VALUES)?;
    let mut size = groups;
    if q.by.contains(&Dimension::Trial) {
        size = size.saturating_mul(trials);
    }
    check_rows(q, size)
}

// A sales table has no row on a day without an event. Build the
// selected periods once, including exact intersections of weeks and months.
fn empty_periods(
    table: &mut Table,
    case: Case,
    present: impl Iterator<Item = Group>,
) -> Result<(), Error> {
    let plan = Arc::clone(&table.plan);
    let q = &plan.query;
    let dated = |d: &Dimension| d.value_type() == DimensionType::Date;
    let count_time = q.count_by.is_some_and(|dims| dims.iter().any(dated));
    let count_classes = q.count_by == Some(&[Dimension::LateClass][..]);
    let calendar_only =
        q.by.iter()
            .all(|d| TRIALS.contains(d) || dated(d) || count_classes && *d == Dimension::LateClass);
    let monthly_page = q.count_by.is_none()
        && q.by.contains(&Dimension::Month)
        && !q.by.contains(&Dimension::Line);
    let needs_zeros = count_time
        || monthly_page
        || calendar_only && (q.count_by.is_some() || !q.by.iter().any(dated));
    if !needs_zeros
        || !table
            .metrics
            .iter()
            .any(|m| m.choice.is_some() && m.is_sum())
    {
        return Ok(());
    }
    let periods: BTreeSet<_> = plan
        .calendar
        .days
        .keys()
        .map(|&n| {
            let day = date_of(n);
            plan.group(|d| match d {
                Dimension::Day => n,
                Dimension::Week => date_number(week(day)),
                Dimension::Month => date_number(month(day)),
                _ => 0,
            })
        })
        .collect();
    let present: BTreeSet<_> = present.collect();
    let mut records = BTreeSet::new();
    if calendar_only {
        let key = plan.group(|d| match d {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            _ => 0,
        });
        if let Some(i) = q.by.iter().position(|d| *d == Dimension::LateClass) {
            for class in LateClass::ALL {
                if q.filters
                    .late_class
                    .as_ref()
                    .is_none_or(|set| set.contains(&class))
                {
                    let mut member = key;
                    member[i] = class_number(class);
                    records.insert(member);
                }
            }
        } else {
            records.insert(key);
        }
    } else {
        for mut key in present.iter().copied() {
            for (n, d) in key.iter_mut().zip(&q.by) {
                if dated(d) {
                    *n = 0;
                }
            }
            records.insert(key);
        }
    }
    let no_date = !q.by.iter().any(dated);
    let periods = if no_date {
        BTreeSet::from([Group::default()])
    } else {
        periods
    };
    check_expansion(
        q,
        records.len().saturating_mul(periods.len()),
        plan.trials.len(),
    )?;
    if count_time && records.len() > super::MAX_GROUPS {
        return Err(too_many_rows(format!(
            "The answer has more than {} groups. Select fewer records.",
            super::MAX_GROUPS
        )));
    }
    for record in records {
        for period in &periods {
            let mut key = record;
            for (i, d) in q.by.iter().enumerate() {
                if dated(d) {
                    key[i] = period[i];
                }
            }
            if !present.contains(&key) {
                table.add(
                    key,
                    |_| true,
                    |m, _| m.is_sum().then_some(Decimal::ZERO).into(),
                );
            }
        }
    }
    Ok(())
}

fn add_lines(table: &mut Table, case: Case, rows: &[LineRow]) -> Result<(), Error> {
    let plan = Arc::clone(&table.plan);
    let monthly_sum = plan.query.count_by.is_none()
        && plan.query.by.contains(&Dimension::Month)
        && table.metrics.iter().any(|m| m.is_sum());
    let by_class = plan.query.by.contains(&Dimension::LateClass);
    let classes = plan.query.filters.late_class.as_ref();
    let filtered_share = classes.is_some()
        && table
            .metrics
            .iter()
            .any(|m| matches!(m.source, Source::Sales) && m.unit == MetricUnit::Percent);
    let last = plan.trials.last().map_or(0, |trial| trial + 1);
    let mut groups = BTreeMap::<Group, Vec<Tally>>::new();
    // Most groups with a class have only a few trials.
    let mut of_class = BTreeMap::<Group, BTreeMap<usize, Tally>>::new();
    let sales = table
        .metrics
        .iter()
        .any(|m| matches!(m.source, Source::Sales));
    let mut members = BTreeMap::<Group, Vec<&LineRow>>::new();
    let by_value = table.metrics.iter().any(|metric| metric.is_line_value());
    for row in rows {
        let cost = row.standard_cost.filter(|_| by_value);
        let value = cost.map(|cost| row.quantity.checked_mul(cost));
        let count = |tally: &mut Tally, days: u32, shipped: bool| {
            tally.count(days, shipped);
            if let Some(value) = value {
                tally.add_value(value, days, shipped);
            }
        };
        let group = row.group(&plan, case);
        if sales {
            members.entry(group).or_default().push(row);
        }
        let results = plan
            .trials
            .iter()
            .filter_map(|trial| Some((*trial, row.result(*trial)?)));
        if !by_class && classes.is_none() {
            let tallies = groups
                .entry(group)
                .or_insert_with(|| vec![Tally::default(); last]);
            for (trial, (days, shipped)) in results {
                count(&mut tallies[trial], days, shipped);
            }
            continue;
        }
        let mut of_row = BTreeMap::<LateClass, Vec<(usize, u32, bool)>>::new();
        if plan.query.keeps_empty || monthly_sum || filtered_share {
            // Without these zeros, the number of units depends on the results of other trials.
            let selected = |class: &LateClass| classes.is_none_or(|rows| rows.contains(class));
            let selected = LateClass::ALL.into_iter().filter(selected);
            of_row.extend(selected.map(|class| (class, Vec::new())));
        }
        for (trial, (days, shipped)) in results {
            let class = if shipped {
                LateClass::of_days(days)
            } else {
                LateClass::NotShipped
            };
            if classes.is_none_or(|classes| classes.contains(&class)) {
                of_row
                    .entry(class)
                    .or_default()
                    .push((trial, days, shipped));
            }
        }
        for (class, results) in of_row {
            let mut group = group;
            for (place, dimension) in group.iter_mut().zip(&plan.query.by) {
                if *dimension == Dimension::LateClass {
                    *place = class_number(class);
                }
            }
            let tallies = of_class.entry(group).or_default();
            for (trial, days, shipped) in results {
                count(tallies.entry(trial).or_default(), days, shipped);
            }
        }
    }
    let read = |metric: &Metric, tally: &Tally, mut group: Group, trial: usize| {
        if matches!(metric.source, Source::Sales) {
            let class = plan
                .query
                .by
                .iter()
                .position(|d| *d == Dimension::LateClass)
                .map(|i| std::mem::take(&mut group[i]));
            return sale(metric, &members[&group], trial, class, classes)
                .map(round_stored)
                .into();
        }
        let Source::Lines(_, read) = metric.source else {
            return Found::Missing;
        };
        match read(tally) {
            // Only the days late have this rule. A percent of the value can be unknown.
            None if metric.unit == MetricUnit::Days
                && tally.due > 0
                && tally.on_time == tally.due =>
            {
                Found::AllOnTime
            }
            value => value.map(round_stored).into(),
        }
    };
    empty_periods(table, case, groups.keys().chain(of_class.keys()).copied())?;
    for (group, tallies) in groups {
        table.add(
            group,
            |trial| tallies[trial].due > 0,
            |metric, trial| read(metric, &tallies[trial], group, trial),
        );
    }
    let none = Tally::default();
    for (group, tallies) in of_class {
        table.add(
            group,
            |trial| monthly_sum || filtered_share || tallies.contains_key(&trial),
            |metric, trial| read(metric, tallies.get(&trial).unwrap_or(&none), group, trial),
        );
    }
    Ok(())
}

/// The stock of an item at a site.
#[derive(Debug, sqlx::FromRow)]
struct StockRow {
    #[sqlx(default)]
    demand: Decimal,
    item_id: Uuid,
    site_location_id: Uuid,
    standard_cost: Decimal,
    /// Each day, or the Monday of each week of an old run.
    days: Vec<NaiveDate>,
    seconds: Vec<i32>,
    /// The trials of one day after those of the day before.
    unit_seconds: Vec<Decimal>,
    empty_seconds: Vec<i32>,
}

impl StockRow {
    /// Returns the average units of some days in a trial.
    ///
    /// The database has units times seconds, so an average over many days has no rounded
    /// part.
    fn average(&self, days: &[usize], trial: usize, cost: Decimal) -> Option<Decimal> {
        let trials = self.unit_seconds.len().checked_div(self.seconds.len())?;
        let (mut area, mut seconds) = (Decimal::ZERO, Decimal::ZERO);
        for day in days {
            area = area.checked_add(*self.unit_seconds.get(day * trials + trial)?)?;
            seconds += Decimal::from(*self.seconds.get(*day)?);
        }
        area.checked_mul(cost)?.checked_div(seconds)
    }
}

type StockGroup<'a> = [(&'a StockRow, Vec<usize>)];

fn stock_area(places: &StockGroup<'_>, trial: usize, value: bool) -> Option<Decimal> {
    places.iter().try_fold(Decimal::ZERO, |sum, (row, days)| {
        let trials = row.unit_seconds.len().checked_div(row.seconds.len())?;
        let area = days.iter().try_fold(Decimal::ZERO, |a, d| {
            a.checked_add(*row.unit_seconds.get(d * trials + trial)?)
        })?;
        sum.checked_add(if value {
            area.checked_mul(row.standard_cost)?
        } else {
            area
        })
    })
}

fn empty_stock(places: &StockGroup<'_>, trial: usize, count: bool) -> Option<Decimal> {
    let mut items = BTreeSet::new();
    let (mut empty, mut elapsed) = (Decimal::ZERO, Decimal::ZERO);
    for (row, days) in places {
        let trials = row.empty_seconds.len().checked_div(row.seconds.len())?;
        for &d in days {
            let seconds = *row.empty_seconds.get(d * trials + trial)?;
            if seconds > 0 {
                items.insert(row.item_id);
            }
            empty = empty.checked_add(seconds.into())?;
            elapsed = elapsed.checked_add(row.seconds[d].into())?;
        }
    }
    if count {
        Some(Decimal::from(items.len()))
    } else {
        percent(empty, elapsed)
    }
}

type StockTotals = BTreeMap<(Group, usize), Option<Decimal>>;

// Old weekly rows cover only the leading items. With an explicit item
// filter the denominator is restricted to those selected records.
fn stock_base(plan: &Plan) -> Option<Place> {
    let q = &plan.query;
    if q.filters.ids.contains_key(&Dimension::Item) {
        None
    } else if q.by.contains(&Dimension::Site) || q.filters.ids.contains_key(&Dimension::Site) {
        Some(Place::Sites)
    } else {
        Some(Place::Days)
    }
}

async fn stock_totals(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    plan: &Plan,
    source: Place,
) -> sqlx::Result<StockTotals> {
    let (table, site) = if source == Place::Sites {
        ("sim_site_daily", "site_location_id")
    } else {
        ("sim_daily", "NULL::uuid")
    };
    let columns = format!("day,seconds,stock_value,{site}");
    let mut sql = select(
        &columns,
        table,
        Some("day"),
        run,
        Some(case),
        &plan.query.filters,
    );
    let rows: Vec<(NaiveDate, i32, Vec<Decimal>, Option<Uuid>)> =
        sql.build_query_as().fetch_all(db).await?;
    let mut totals = StockTotals::new();
    for (day, seconds, stock, site) in rows {
        let group = plan.group(|d| match d {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            Dimension::Week => date_number(week(day)),
            Dimension::Site => site.map_or(0, |id| plan.record(d, id)),
            _ => 0,
        });
        for &trial in &plan.trials {
            let total = totals.entry((group, trial)).or_insert(Some(Decimal::ZERO));
            *total = total
                .and_then(|sum| sum.checked_add(stock.get(trial)?.checked_mul(seconds.into())?));
        }
    }
    Ok(totals)
}

fn add_stock(table: &mut Table, case: Case, rows: &[StockRow], base: Option<StockTotals>) {
    let plan = Arc::clone(&table.plan);
    // Group each day once. Shares retain the site and explicit filters.
    let groups = by_days(
        &plan,
        case,
        rows,
        |row| &row.days,
        |row, dimension| match dimension {
            Dimension::Item => plan.record(dimension, row.item_id),
            Dimension::Site => plan.record(dimension, row.site_location_id),
            Dimension::ItemType => plan.history.items[&(row.item_id, row.site_location_id)]
                .0
                .unwrap_or_default(),
            _ => 0,
        },
    );
    let base_group = |mut group: Group| {
        for (i, d) in plan.query.by.iter().enumerate() {
            if matches!(d, Dimension::Item | Dimension::ItemType) {
                group[i] = 0;
            }
        }
        group
    };
    let from_items = base.is_none();
    let mut totals = base.unwrap_or_default();
    if from_items && table.metrics.iter().any(|m| m.choice == Some("stock_pct")) {
        for (group, places) in &groups {
            for &trial in &plan.trials {
                let total = totals
                    .entry((base_group(*group), trial))
                    .or_insert(Some(Decimal::ZERO));
                *total = total.and_then(|sum| sum.checked_add(stock_area(places, trial, true)?));
            }
        }
    }
    for (group, places) in groups {
        let mut by_type = BTreeMap::<_, Vec<_>>::new();
        for t in table.metrics.iter().filter_map(|m| m.stock_type()) {
            let selected = places.iter().filter(|(r, _)| {
                plan.history
                    .items
                    .get(&(r.item_id, r.site_location_id))
                    .and_then(|v| v.0)
                    .map(item_type)
                    == Some(t)
            });
            by_type.insert(t, selected.cloned().collect());
        }
        let value = |metric: &Metric, trial: usize| {
            let places = metric.stock_type().map_or(&places, |t| &by_type[t]);
            if places.is_empty() && metric.choice != Some("stock_pct") {
                return if metric.choice == Some("days_of_supply") {
                    Found::Missing
                } else {
                    Some(Decimal::ZERO).into()
                };
            }
            if metric.key == "items_without_stock" {
                return empty_stock(places, trial, metric.unit == MetricUnit::Count)
                    .map(round_stored)
                    .into();
            }
            if metric.choice == Some("stock_pct") {
                let value = stock_area(places, trial, true)
                    .and_then(|a| percent(a, (*totals.get(&(base_group(group), trial))?)?));
                return value.map(round_stored).into();
            }
            if metric.choice.is_some() {
                let coverage = metric.choice == Some("days_of_supply");
                let valued = if coverage {
                    plan.history.at_cost(&plan.query, metric, group)
                } else {
                    !metric.quantity()
                };
                let amount = stock_area(places, trial, valued);
                let mut seconds = BTreeMap::new();
                for (row, days) in places {
                    for &day in days {
                        seconds.insert(row.days[day], row.seconds[day]);
                    }
                }
                let elapsed = seconds.values().map(|s| Decimal::from(*s)).sum();
                if coverage {
                    let demand = places.iter().try_fold(Decimal::ZERO, |sum, (r, _)| {
                        sum.checked_add(if valued {
                            r.demand.checked_mul(r.standard_cost)?
                        } else {
                            r.demand
                        })
                    });
                    return amount
                        .and_then(|a| {
                            a.checked_mul(plan.history.days)?
                                .checked_div(demand?.checked_mul(elapsed)?)
                        })
                        .map(round_stored)
                        .into();
                }
                return amount
                    .and_then(|v| v.checked_div(elapsed))
                    .map(round_stored)
                    .into();
            }
            let Source::Items { value } = metric.source else {
                return Found::Missing;
            };
            let mut averages = places.iter().map(|(row, days)| {
                let cost = if value {
                    row.standard_cost
                } else {
                    Decimal::ONE
                };
                row.average(days, trial, cost)
            });
            let total = averages.try_fold(Decimal::ZERO, |sum, value| sum.checked_add(value?));
            total.map(round_stored).into()
        };
        table.add(group, |_| true, value);
    }
}

#[derive(Debug, sqlx::FromRow)]
struct SupplyRow {
    item_id: Uuid,
    site_location_id: Uuid,
    estimated: Decimal,
    difference: Decimal,
}

fn add_supply(table: &mut Table, case: Case, rows: &[SupplyRow]) {
    let mut groups = BTreeMap::<Group, Option<SupplyCost>>::new();
    for row in rows {
        let group = table.plan.group(|dimension| match dimension {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            Dimension::Item => table.plan.record(dimension, row.item_id),
            Dimension::Site => table.plan.record(dimension, row.site_location_id),
            _ => 0,
        });
        let sum = groups.entry(group).or_insert(Some(SupplyCost::default()));
        *sum = sum.and_then(|sum| {
            Some(SupplyCost {
                estimated: sum.estimated.checked_add(row.estimated)?,
                difference: sum.difference.checked_add(row.difference)?,
            })
        });
    }
    let trials = Decimal::from(table.plan.all_trials);
    for (group, cost) in groups {
        let value = |metric: &Metric, _: usize| {
            let (Source::Supply(read), Some(cost)) = (metric.source, &cost) else {
                return Found::Missing;
            };
            let mean = read(cost).and_then(|total| total.checked_div(trials));
            mean.map(round_stored).into()
        };
        table.add(group, |_| true, value);
    }
}

/// The purchases from a vendor, with one element for each trial.
#[derive(Debug, sqlx::FromRow)]
struct VendorRow {
    #[sqlx(default)]
    day: Option<NaiveDate>,
    #[sqlx(default)]
    highest_late_days: Vec<Option<i16>>,
    vendor_id: Uuid,
    #[sqlx(default)]
    sold_items: i32,
    orders: Vec<i32>,
    deliveries: Vec<i32>,
    on_time: Vec<i32>,
    late_days: Vec<i32>,
    purchase_value: Vec<Decimal>,
    price_difference: Vec<Decimal>,
    #[sqlx(default)]
    stock_value: Vec<Decimal>,
}

impl VendorRow {
    fn add_to(&self, sum: Purchases, trial: usize) -> Option<Purchases> {
        let count = |list: &[i32]| list.get(trial).copied().map(Decimal::from);
        Some(Purchases {
            highest: sum.highest.max(
                self.highest_late_days
                    .get(trial)
                    .copied()
                    .flatten()
                    .map(Decimal::from),
            ),
            orders: sum.orders + count(&self.orders)?,
            deliveries: sum.deliveries + count(&self.deliveries)?,
            on_time: sum.on_time + count(&self.on_time)?,
            late_days: sum.late_days + count(&self.late_days)?,
            value: sum.value.checked_add(*self.purchase_value.get(trial)?)?,
            price_difference: sum
                .price_difference
                .checked_add(*self.price_difference.get(trial)?)?,
            stock_value: if self.day.is_some() {
                sum.stock_value
            } else {
                sum.stock_value.checked_add(*self.stock_value.get(trial)?)?
            },
            sold_items: sum.sold_items + Decimal::from(self.sold_items),
        })
    }
}

// A sparse recording still has every vendor and counted period in its population.
fn add_purchase_days(
    table: &mut Table,
    case: Case,
    vendors: &[Uuid],
    rows: &[VendorRow],
) -> Result<(), Error> {
    let plan = Arc::clone(&table.plan);
    let group = |vendor: u32, day: NaiveDate| {
        plan.group(|dimension| match dimension {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            Dimension::Vendor => vendor,
            Dimension::Day => date_number(day),
            Dimension::Week => date_number(week(day)),
            Dimension::Month => date_number(month(day)),
            _ => 0,
        })
    };
    let mut groups = BTreeMap::<Group, Vec<&VendorRow>>::new();
    if !vendors.is_empty() || !plan.query.filters.ids.contains_key(&Dimension::Vendor) {
        let dates = plan.calendar.days.keys().map(|&d| date_of(d));
        let periods: BTreeMap<_, _> = dates.map(|d| (group(0, d), d)).collect();
        let n = if plan.query.by.contains(&Dimension::Vendor) {
            vendors.len()
        } else {
            1
        };
        check_rows(
            &plan.query,
            n.saturating_mul(periods.len()).saturating_mul(
                if plan.query.by.contains(&Dimension::Trial) {
                    plan.trials.len()
                } else {
                    1
                },
            ),
        )?;
        check_count(
            n.saturating_mul(periods.len()),
            plan.trials.len(),
            4_000_000,
        )?;
        if plan.query.by.contains(&Dimension::Vendor) {
            for &vendor in vendors {
                let number = plan.record(Dimension::Vendor, vendor);
                for &day in periods.values() {
                    groups.entry(group(number, day)).or_default();
                }
            }
        } else {
            for period in periods.into_keys() {
                groups.entry(period).or_default();
            }
        }
    }
    for row in rows {
        if let Some(day) = row.day {
            groups
                .entry(group(plan.record(Dimension::Vendor, row.vendor_id), day))
                .or_default()
                .push(row);
        }
    }
    vendor_groups(table, groups);
    Ok(())
}

fn add_vendors(table: &mut Table, case: Case, rows: &[VendorRow]) {
    let mut groups = BTreeMap::<Group, Vec<&VendorRow>>::new();
    for row in rows {
        let group = table.plan.group(|dimension| match dimension {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            Dimension::Vendor => table.plan.record(dimension, row.vendor_id),
            _ => 0,
        });
        groups.entry(group).or_default().push(row);
    }
    vendor_groups(table, groups);
}

fn vendor_groups(table: &mut Table, groups: BTreeMap<Group, Vec<&VendorRow>>) {
    for (group, rows) in groups {
        let value = |metric: &Metric, trial: usize| {
            let Source::Vendors(read) = metric.source else {
                return Found::Missing;
            };
            let mut rows = rows.iter();
            let sum = rows.try_fold(Purchases::default(), |sum, row| row.add_to(sum, trial));
            sum.and_then(|sum| read(&sum)).map(round_stored).into()
        };
        table.add(group, |_| true, value);
    }
}

// ---- Reads of the rows ----

fn dates(sql: &mut QueryBuilder<Postgres>, column: &str, filter: &DateFilter) {
    if let Some(list) = &filter.list {
        let list: Vec<_> = list.iter().copied().collect();
        sql.push(format!(" AND {column} = ANY(")).push_bind(list);
        sql.push(")");
    }
    for (operator, limit) in [(">=", filter.from), ("<=", filter.to)] {
        if let Some(limit) = limit {
            sql.push(format!(" AND {column} {operator} "))
                .push_bind(limit);
        }
    }
}

/// Selects the rows of one table that the filters leave.
///
/// The date is the column for the day. Without one, the caller must apply the dates.
fn select(
    columns: &str,
    table: &str,
    date: Option<&str>,
    run: Uuid,
    case: Option<Case>,
    filters: &MetricFilters,
) -> QueryBuilder<Postgres> {
    let mut sql = QueryBuilder::new(format!("SELECT {columns} FROM {table} WHERE sim_run_id = "));
    sql.push_bind(run);
    if let Some(case) = case {
        sql.push(" AND policy_number = ")
            .push_bind(i64::from(case.policy));
        sql.push(" AND condition_number = ")
            .push_bind(i64::from(case.condition));
    }
    if let Some(date) = date {
        dates(&mut sql, date, &filters.day);
        // Monday is day 1 of the week.
        let week = format!("({date} - extract(isodow FROM {date})::integer + 1)");
        dates(&mut sql, &week, &filters.week);
        dates(
            &mut sql,
            &format!("date_trunc('month',{date}::timestamp)::date"),
            &filters.month,
        );
    }
    for (dimension, column) in [
        (Dimension::Item, "item_id"),
        (Dimension::Site, "site_location_id"),
        (Dimension::Customer, "customer_id"),
        (Dimension::Order, "sales_order_id"),
        (Dimension::Line, "sales_order_line_id"),
        (Dimension::WorkCenter, "work_center_id"),
        (Dimension::Vendor, "vendor_id"),
    ] {
        if let Some(ids) = filters.ids.get(&dimension) {
            let ids: Vec<_> = ids.iter().copied().collect();
            sql.push(format!(" AND {column} = ANY(")).push_bind(ids);
            sql.push(")");
        }
    }
    if let Some(types) = &filters.order_type {
        sql.push(" AND order_type=ANY(")
            .push_bind(types.iter().cloned().collect::<Vec<_>>())
            .push(")");
    }
    if filters.item_type.is_some() || filters.ids.contains_key(&Dimension::BaseUnit) {
        let table = if table == activity::BOOKINGS {
            "bookings"
        } else if table == releases::SOURCE {
            "release_rows"
        } else {
            table
        };
        sql.push(format!(" AND EXISTS(SELECT FROM sim_item_fact f WHERE f.sim_run_id={table}.sim_run_id AND f.item_id={table}.item_id AND f.site_location_id={table}.site_location_id"));
        if let Some(types) = &filters.item_type {
            sql.push(" AND f.item_type=ANY(")
                .push_bind(types.iter().cloned().collect::<Vec<_>>())
                .push(")");
        }
        if let Some(ids) = filters.ids.get(&Dimension::BaseUnit) {
            sql.push(" AND f.base_unit_id=ANY(")
                .push_bind(ids.iter().copied().collect::<Vec<_>>())
                .push(")");
        }
        sql.push(")");
    }
    sql
}

async fn day_rows(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    filters: &MetricFilters,
    metrics: &[&Metric],
) -> sqlx::Result<Vec<DayRow>> {
    // The arrays that no metric needs stay in the database.
    let used = |column| {
        metrics.iter().any(
            |metric| matches!(metric.source, Source::Days(_, columns) if columns.contains(&column)),
        )
    };
    let cumulative = metrics.iter().any(|m| m.choice == Some("lines_pct"));
    let mut columns = "day, seconds, 0::bigint AS due".to_owned();
    for (column, name, value_type) in [
        (DayColumn::Purchased, "purchased_value", "numeric"),
        (DayColumn::Assembly, "assembly_value", "numeric"),
        (DayColumn::Finished, "finished_value", "numeric"),
        (DayColumn::Stock, "stock_value", "numeric"),
        (DayColumn::Wip, "wip_value", "numeric"),
        (DayColumn::Transit, "transit_value", "numeric"),
        (DayColumn::Processing, "processing_value", "numeric"),
        (DayColumn::OpenLateLines, "open_late_lines", "integer"),
    ] {
        let base = metrics.iter().any(|m| match m.choice {
            Some("stock_pct") => column == DayColumn::Stock,
            Some("inventory_pct") => matches!(
                column,
                DayColumn::Stock | DayColumn::Wip | DayColumn::Transit | DayColumn::Processing
            ),
            _ => false,
        });
        columns += &if used(column) || base {
            format!(", {name}")
        } else {
            format!(", '{{}}'::{value_type}[] AS {name}")
        };
    }
    let mut rows: Vec<DayRow> =
        select(&columns, "sim_daily", Some("day"), run, Some(case), filters)
            .build_query_as()
            .fetch_all(&mut *db)
            .await?;
    if cumulative {
        // Include lines due before the date filter. Read the line history once.
        let due: Vec<(NaiveDate, i64)> = sqlx::query_as(
            "SELECT need_date, count(*) FROM sim_line_result
             WHERE sim_run_id=$1 AND policy_number=$2 AND condition_number=$3
             GROUP BY need_date ORDER BY need_date",
        )
        .bind(run)
        .bind(i64::from(case.policy))
        .bind(i64::from(case.condition))
        .fetch_all(db)
        .await?;
        rows.sort_by_key(|r| r.day);
        let mut due = due.into_iter().peekable();
        let mut count = 0;
        for row in &mut rows {
            while let Some((_, n)) = due.next_if(|(day, _)| *day <= row.day) {
                count += n;
            }
            row.due = count;
        }
    }
    Ok(rows)
}

async fn site_rows(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    filters: &MetricFilters,
    metrics: &[&Metric],
) -> sqlx::Result<Vec<SiteRow>> {
    // The arrays that no metric needs stay in the database.
    let is_job =
        |metric: &&Metric| metric.cost_detail() || matches!(metric.source, Source::Jobs(..));
    let jobs = metrics.iter().any(is_job);
    let stock = !metrics.iter().all(is_job);
    let mut columns = "site_location_id, day, seconds".to_owned();
    for (used, name) in [
        (stock, "stock_value"),
        (
            metrics
                .iter()
                .any(|m| matches!(m.source, Source::Shipments)),
            "shipped_value",
        ),
        (jobs, "output_standard_cost"),
        (jobs, "job_cost_at_standard"),
        (jobs, "cause_scrap"),
    ] {
        columns += &if used {
            format!(", {name}")
        } else {
            format!(", '{{}}'::numeric[] AS {name}")
        };
    }
    let source = if metrics.iter().any(|m| m.cost_detail()) {
        for m in metrics.iter().filter(|m| m.cost_detail()) {
            columns.push(',');
            columns.push_str(&m.key.replace("cause_", "reason_"));
        }
        "sim_site_daily JOIN sim_site_cost_day USING(sim_run_id,policy_number,condition_number,site_location_id,day)"
    } else {
        "sim_site_daily"
    };
    select(&columns, source, Some("day"), run, Some(case), filters)
        .build_query_as()
        .fetch_all(db)
        .await
}

async fn line_rows(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    filters: &MetricFilters,
) -> sqlx::Result<Vec<LineRow>> {
    let columns = "sales_order_line_id, sales_order_id, customer_id, item_id, site_location_id,
                   need_date, quantity, standard_cost, days_late, open_days";
    let table = "sim_line_result";
    select(columns, table, Some("need_date"), run, Some(case), filters)
        .build_query_as()
        .fetch_all(db)
        .await
}

/// A table whose rows have lists with all counted days.
#[derive(Debug, Clone, Copy)]
struct Daily {
    table: &'static str,
    /// A list with one value for each day.
    days: &'static str,
    /// A list with one value for each day and trial.
    values: &'static str,
}

const ITEM_DAYS: Daily = Daily {
    table: "sim_item_daily",
    days: "seconds",
    values: "unit_seconds",
};
const CENTER_DAYS: Daily = Daily {
    table: "sim_center_daily",
    days: "open_seconds",
    values: "run_seconds",
};

/// The part of the lists of a [Daily] table that a request needs.
///
/// Every row of a run has the same days. So PostgreSQL can cut the lists before it sends them.
#[derive(Debug)]
struct Cut {
    /// The dates that the filters leave.
    dates: Vec<NaiveDate>,
    /// Positions of the first of these dates and of the day after the last one, from zero.
    from: usize,
    until: usize,
    trials: usize,
}

impl Cut {
    /// Returns nothing if the run has no rows or no day that the filters leave.
    async fn read(
        db: &mut PgConnection,
        run: Uuid,
        daily: Daily,
        filters: &MetricFilters,
    ) -> sqlx::Result<Option<Self>> {
        let Daily {
            table,
            days,
            values,
        } = daily;
        let lists: Option<(NaiveDate, i32, i32)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT first_day, cardinality({days}), cardinality({values}) FROM {table}
             WHERE sim_run_id = $1 LIMIT 1"
        )))
        .bind(run)
        .fetch_optional(db)
        .await?;
        let Some((first_day, days, values)) = lists else {
            return Ok(None);
        };
        let size = |count: i32| usize::try_from(count).unwrap_or_default();
        let dates = first_day.iter_days().take(size(days)).enumerate();
        let selected = dates.filter(|(_, day)| filters.includes(*day));
        let (places, dates): (Vec<_>, Vec<_>) = selected.unzip();
        let ends = places.first().zip(places.last());
        Ok(ends.map(|(first, last)| Self {
            from: *first,
            until: last + 1,
            trials: size(values).checked_div(size(days)).unwrap_or_default(),
            dates,
        }))
    }

    /// Returns the column with the date of each day.
    fn dates(&self) -> String {
        let (from, until) = (self.from, self.until);
        format!("ARRAY(SELECT first_day + n FROM generate_series({from}, {until} - 1) n) AS days")
    }

    /// Returns a list with one value for each day.
    fn days(&self, list: &str) -> String {
        format!("{list}[{}:{}]", self.from + 1, self.until)
    }

    /// Returns a list with one value for each day and trial.
    fn values(&self, list: &str) -> String {
        let place = |day: usize| day * self.trials;
        format!("{list}[{}:{}]", place(self.from) + 1, place(self.until))
    }
}

/// Refuses an answer with too many rows before it reads them.
///
/// Every row of the table has all days and trials, so the number is exact.
async fn check_daily_rows(
    db: &mut PgConnection,
    run: Uuid,
    plan: &Plan,
    daily: Daily,
) -> Result<(), Error> {
    let filters = &plan.query.filters;
    let has = |dimension: Dimension| plan.query.by.contains(&dimension);
    let (Some(case), Some(cut)) = (
        plan.cases.first(),
        Cut::read(db, run, daily, filters).await?,
    ) else {
        return Ok(());
    };
    let columns = [
        (Dimension::Item, "item_id"),
        (
            Dimension::ItemType,
            "(SELECT f.item_type FROM sim_item_fact f WHERE f.sim_run_id=sim_item_daily.sim_run_id AND f.item_id=sim_item_daily.item_id AND f.site_location_id=sim_item_daily.site_location_id)",
        ),
        (Dimension::Site, "site_location_id"),
        (Dimension::WorkCenter, "work_center_id"),
    ];
    let columns: Vec<_> = columns
        .iter()
        .filter(|row| has(row.0))
        .map(|r| r.1)
        .collect();
    let records = if columns.is_empty() {
        1
    } else {
        let count = format!("count(DISTINCT ({}))", columns.join(", "));
        let mut sql = select(&count, daily.table, None, run, Some(*case), filters);
        let count: i64 = sql.build_query_scalar().fetch_one(db).await?;
        usize::try_from(count).unwrap_or_default()
    };
    let dates = if has(Dimension::Day) {
        cut.dates.len()
    } else if has(Dimension::Week) || has(Dimension::Month) {
        cut.dates
            .iter()
            .copied()
            .map(|d| {
                (
                    has(Dimension::Week).then(|| week(d)),
                    has(Dimension::Month).then(|| month(d)),
                )
            })
            .collect::<BTreeSet<_>>()
            .len()
    } else {
        1
    };
    let trials = if has(Dimension::Trial) {
        plan.trials.len()
    } else {
        1
    };
    let factors = [records, dates, trials, plan.cases.len()];
    let rows = factors.into_iter().fold(1, usize::saturating_mul);
    if rows <= MAX_ROWS {
        return Ok(());
    }
    Err(too_many_rows(format!(
        "The answer has {rows} rows. The limit is {MAX_ROWS}. Select one policy, fewer days, fewer records or fewer dimensions."
    )))
}

async fn center_rows(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    filters: &MetricFilters,
    by_center: bool,
    daily: bool,
) -> sqlx::Result<Vec<CenterRow>> {
    let Some(cut) = Cut::read(db, run, CENTER_DAYS, filters).await? else {
        return Ok(Vec::new());
    };
    // Two work centers can share a station. The total of all of them counts each stop once. A
    // request for several of them has the work center in its rows, see single_value.
    let stops = if by_center {
        "stop_seconds"
    } else {
        "stop_once_seconds"
    };
    let columns = format!(
        "work_center_id, {}, {} AS open_seconds, {} AS setup_seconds, {} AS run_seconds,
         {} AS standard_seconds, {} AS stop_seconds",
        cut.dates(),
        cut.days("open_seconds"),
        cut.values("setup_seconds"),
        cut.values("run_seconds"),
        cut.values("standard_seconds"),
        cut.values(stops),
    );
    let (columns, table) = if daily {
        let stop = if by_center {
            "stop_open_s"
        } else {
            "stop_open_once_s"
        };
        (
            format!(
                "{columns}, {} AS gap_s, {} AS waiting_s, {} AS stop_open_s",
                cut.values("gap_s"),
                cut.values("waiting_s"),
                cut.values(stop)
            ),
            "sim_center_daily JOIN sim_center_detail USING(sim_run_id,policy_number,condition_number,work_center_id)",
        )
    } else {
        (columns, CENTER_DAYS.table)
    };
    select(&columns, table, None, run, Some(case), filters)
        .build_query_as()
        .fetch_all(db)
        .await
}

async fn stock_rows(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    filters: &MetricFilters,
    empty: bool,
    coverage: bool,
) -> sqlx::Result<Vec<StockRow>> {
    let Some(cut) = Cut::read(db, run, ITEM_DAYS, filters).await? else {
        return Ok(Vec::new());
    };
    let columns = format!(
        "item_id, site_location_id, standard_cost, {}, {} AS seconds, {} AS unit_seconds, {} AS empty_seconds",
        cut.dates(),
        cut.days("seconds"),
        cut.values("unit_seconds"),
        if empty {
            cut.values("empty_seconds")
        } else {
            "'{}'::integer[]".to_owned()
        },
    );
    let columns = if coverage {
        format!(
            "{columns},coalesce((SELECT demand_qty FROM sim_item_demand d WHERE d.sim_run_id=sim_item_daily.sim_run_id AND d.condition_number=sim_item_daily.condition_number AND d.item_id=sim_item_daily.item_id AND d.site_location_id=sim_item_daily.site_location_id),0) AS demand"
        )
    } else {
        columns
    };
    // The cut can contain days between two selected ones. add_stock leaves them out.
    select(&columns, ITEM_DAYS.table, None, run, Some(case), filters)
        .build_query_as()
        .fetch_all(db)
        .await
}

/// Reads the weekly rows of an old run in the form of the daily ones.
async fn weekly_stock_rows(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    filters: &MetricFilters,
) -> sqlx::Result<Vec<StockRow>> {
    let columns = "item_id, site_location_id, standard_cost, ARRAY[week] AS days,
                   ARRAY[seconds] AS seconds,empty_seconds,
                   ARRAY(SELECT units * seconds FROM unnest(quantity) WITH ORDINALITY u(units, n)
                         ORDER BY n) AS unit_seconds";
    let mut sql = select(columns, "sim_item_stock", None, run, Some(case), filters);
    sql.push(" ORDER BY item_id, site_location_id, week");
    let weeks: Vec<StockRow> = sql.build_query_as().fetch_all(db).await?;
    let mut rows = Vec::<StockRow>::new();
    for week in weeks {
        match rows.last_mut() {
            Some(row)
                if (row.item_id, row.site_location_id) == (week.item_id, week.site_location_id) =>
            {
                row.days.extend(week.days);
                row.seconds.extend(week.seconds);
                row.unit_seconds.extend(week.unit_seconds);
                row.empty_seconds.extend(week.empty_seconds);
            }
            _ => rows.push(week),
        }
    }
    Ok(rows)
}

async fn supply_rows(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    filters: &MetricFilters,
) -> sqlx::Result<Vec<SupplyRow>> {
    // The difference of the parts repeats those of lower levels, so it is not in the sum.
    let columns = "item_id, site_location_id, units * standard_cost AS estimated,
                   cause_lot_size + cause_run_time + cause_material + cause_scrap + cause_source
                       AS difference";
    // No request has a date for this table.
    select(columns, "sim_item_cost", None, run, Some(case), filters)
        .build_query_as()
        .fetch_all(db)
        .await
}

/// Returns each number of the cases once, for a list in SQL.
fn numbers(cases: &[Case], read: fn(&Case) -> u32) -> Vec<i64> {
    let numbers: BTreeSet<_> = cases.iter().map(read).map(i64::from).collect();
    numbers.into_iter().collect()
}

/// Returns the records of a dimension that the rows can have.
async fn present_ids(
    db: &mut PgConnection,
    run: Uuid,
    filters: &MetricFilters,
    places: &BTreeMap<Place, Vec<&'static Metric>>,
    dimension: Dimension,
    cases: &[Case],
) -> sqlx::Result<Vec<Uuid>> {
    let column = match dimension {
        Dimension::Item => "item_id",
        Dimension::Site => "site_location_id",
        Dimension::Customer => "customer_id",
        Dimension::Order => "sales_order_id",
        Dimension::Line => "sales_order_line_id",
        Dimension::Vendor => "vendor_id",
        _ => "work_center_id",
    };
    let mut ids = BTreeSet::new();
    if places
        .get(&Place::Orders)
        .is_some_and(|ms| ms.iter().any(|m| m.choice == Some("orders_pct")))
    {
        let mut sql = select(
            &format!("DISTINCT {column}"),
            "sim_order_period",
            None,
            run,
            None,
            filters,
        );
        releases::restrict(&mut sql, cases);
        ids.extend(sql.build_query_scalar::<Uuid>().fetch_all(&mut *db).await?);
    }
    if places.contains_key(&Place::Centers) {
        // Every trial has the same work centers, so one row is enough.
        let centers: Vec<Uuid> = sqlx::query_scalar(
            "SELECT (center->>'work_center_id')::uuid
             FROM (SELECT work_centers FROM sim_result
                   WHERE sim_run_id = $1 AND policy_number = ANY($2)
                     AND condition_number = ANY($3)
                   ORDER BY policy_number, condition_number, trial LIMIT 1) r,
                  jsonb_array_elements(r.work_centers) center",
        )
        .bind(run)
        .bind(numbers(cases, |case| case.policy))
        .bind(numbers(cases, |case| case.condition))
        .fetch_all(&mut *db)
        .await?;
        ids.extend(centers);
    }
    for (place, table, date) in [
        (Place::Plans, "sim_plan_change", None),
        (Place::Supplies, "sim_item_supply_day", Some("day")),
        (Place::Orders, "sim_item_order_day", Some("day")),
        (Place::Reasons, "sim_line_result", Some("need_date")),
        (Place::Sites, "sim_site_daily", Some("day")),
        (Place::Lines, "sim_line_result", Some("need_date")),
        (Place::Releases, releases::SOURCE, None),
        // An answer names only the records of its rows, so records of other days do no harm.
        (Place::Items, "sim_item_daily", None),
        (Place::CenterDays, "sim_center_daily", None),
        (Place::ItemWeeks, "sim_item_stock", None),
        (Place::Supply, "sim_item_cost", None),
        (Place::PurchaseDays, "sim_vendor_result", None),
        (Place::Vendors, "sim_vendor_result", None),
    ] {
        if places.contains_key(&place) {
            let columns = format!("DISTINCT {column}");
            let mut sql = select(&columns, table, date, run, None, filters);
            if matches!(
                place,
                Place::Plans | Place::Supplies | Place::Releases | Place::Reasons | Place::Orders
            ) {
                releases::restrict(&mut sql, cases);
            }
            ids.extend(sql.build_query_scalar::<Uuid>().fetch_all(&mut *db).await?);
        }
    }
    Ok(ids.into_iter().collect())
}

#[derive(Debug, sqlx::FromRow)]
struct LineText {
    id: Uuid,
    number: Option<String>,
    order: Option<String>,
    item: Option<String>,
    item_name: Option<String>,
    site: Option<String>,
    customer: Option<String>,
    customer_name: Option<String>,
    need_date: Option<NaiveDate>,
    quantity: Option<Decimal>,
    unit: Option<String>,
}

fn facts<const N: usize>(rows: [(&str, Option<String>); N]) -> Map<String, Value> {
    let rows = rows.into_iter();
    rows.map(|(key, value)| (key.to_owned(), value.into()))
        .collect()
}

/// Reads the texts of sales lines with the facts of the first of these cases that has them.
///
/// A condition can change the quantity of a line. It is absent if these cases differ.
async fn read_lines(
    db: &mut PgConnection,
    run: Uuid,
    cases: &[Case],
    ids: Vec<Uuid>,
) -> sqlx::Result<Vec<LineText>> {
    sqlx::query_as(
        "SELECT k.id, coalesce(l.number, r.sales_order_line_number) AS number,
                coalesce(o.number, r.sales_order_number, r.sales_order_id::text) AS order,
                coalesce(i.number, r.item_id::text) AS item, i.name AS item_name,
                coalesce(s.number, r.site_location_id::text) AS site,
                coalesce(c.number, r.customer_id::text) AS customer, c.name AS customer_name,
                r.need_date, u.code AS unit,
                CASE WHEN NOT EXISTS (
                    SELECT FROM sim_line_result other
                    WHERE other.sim_run_id = $2 AND other.policy_number = r.policy_number
                      AND other.condition_number = ANY($4)
                      AND other.sales_order_line_id = k.id AND other.quantity <> r.quantity
                ) THEN r.quantity END AS quantity
         FROM unnest($1::uuid[]) k(id)
         -- The order of the primary key, so the search ends at the first case.
         LEFT JOIN LATERAL (
             SELECT * FROM sim_line_result
             WHERE sim_run_id = $2 AND policy_number = ANY($3) AND condition_number = ANY($4)
               AND sales_order_line_id = k.id
             ORDER BY policy_number, condition_number LIMIT 1
         ) r ON true
         LEFT JOIN sales_order_line l ON l.id = k.id
         LEFT JOIN sales_order o ON o.id = r.sales_order_id
         LEFT JOIN customer c ON c.id = r.customer_id
         LEFT JOIN location s ON s.id = r.site_location_id
         LEFT JOIN item i ON i.id = r.item_id
         LEFT JOIN unit_of_measure u ON u.uom_type_id = i.uom_type_id AND u.base",
    )
    .bind(ids)
    .bind(run)
    .bind(numbers(cases, |case| case.policy))
    .bind(numbers(cases, |case| case.condition))
    .fetch_all(db)
    .await
}

/// Reads the texts of records from the present catalog.
///
/// A deleted record has only its ID. The stored result still knows the item,
/// the site, the need date and the quantity of a deleted sales line. The facts
/// of a line come from the first shown case that has it, and otherwise from a base.
async fn read_records(
    db: &mut PgConnection,
    run: Uuid,
    [shown, bases]: [&[Case]; 2],
    dimension: Dimension,
    ids: Vec<Uuid>,
) -> sqlx::Result<Vec<Record>> {
    if dimension == Dimension::Line {
        let mut rows = read_lines(db, run, shown, ids).await?;
        // Most lines are in a shown case. Only a base can have the others.
        let absent = rows.iter().filter(|row| row.need_date.is_none());
        let absent: Vec<_> = absent.map(|row| row.id).collect();
        if !absent.is_empty() && !bases.is_empty() {
            rows.retain(|row| row.need_date.is_some());
            rows.extend(read_lines(db, run, bases, absent).await?);
        }
        let rows = rows.into_iter().map(|row| Record {
            id: row.id,
            label: row.number.unwrap_or_else(|| row.id.to_string()),
            name: None,
            details: row.need_date.map(|need_date| {
                facts([
                    ("order", row.order),
                    ("item", row.item),
                    ("item_name", row.item_name),
                    ("site", row.site),
                    ("customer", row.customer),
                    ("customer_name", row.customer_name),
                    ("need_date", Some(need_date.to_string())),
                    ("quantity", row.quantity.map(|n| n.normalize().to_string())),
                    ("unit", row.unit),
                ])
            }),
        });
        return Ok(rows.collect());
    }
    // The number, the name and one detail.
    let (sql, detail) = match dimension {
        Dimension::Item => (
            "SELECT k.id, i.number, i.name, u.code FROM unnest($1::uuid[]) k(id)
             LEFT JOIN item i ON i.id = k.id
             LEFT JOIN unit_of_measure u ON u.uom_type_id = i.uom_type_id AND u.base",
            Some("unit"),
        ),
        Dimension::WorkCenter => (
            "SELECT k.id, w.number, w.name, l.number FROM unnest($1::uuid[]) k(id)
             LEFT JOIN work_center w ON w.id = k.id
             LEFT JOIN location l ON l.id = w.site_location_id",
            Some("site"),
        ),
        Dimension::Customer => (
            "SELECT k.id, c.number, c.name, NULL::text FROM unnest($1::uuid[]) k(id)
             LEFT JOIN customer c ON c.id = k.id",
            None,
        ),
        Dimension::Vendor => (
            "SELECT k.id, v.number, v.name, NULL::text FROM unnest($1::uuid[]) k(id)
             LEFT JOIN vendor v ON v.id = k.id",
            None,
        ),
        Dimension::Order => (
            "SELECT k.id, o.number, NULL::text, NULL::text FROM unnest($1::uuid[]) k(id)
             LEFT JOIN sales_order o ON o.id = k.id",
            None,
        ),
        _ => (
            "SELECT k.id, l.number, l.name, NULL::text FROM unnest($1::uuid[]) k(id)
             LEFT JOIN location l ON l.id = k.id",
            None,
        ),
    };
    type Text = Option<String>;
    let rows: Vec<(Uuid, Text, Text, Text)> =
        sqlx::query_as(sql).bind(ids).fetch_all(&mut *db).await?;
    // The numbers of generated orders are only in the results of the run.
    let without = rows.iter().filter(|(_, number, ..)| number.is_none());
    let without: Vec<_> = without.map(|(id, ..)| *id).collect();
    let mut generated = BTreeMap::new();
    if dimension == Dimension::Order && !without.is_empty() {
        let found: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT DISTINCT sales_order_id, sales_order_number FROM sim_line_result
             WHERE sim_run_id = $1 AND sales_order_id = ANY($2)
               AND sales_order_number IS NOT NULL",
        )
        .bind(run)
        .bind(without)
        .fetch_all(db)
        .await?;
        generated.extend(found);
    }
    let rows = rows.into_iter().map(|(id, number, name, fact)| Record {
        id,
        details: detail
            .filter(|_| number.is_some())
            .map(|key| facts([(key, fact)])),
        label: number
            .or_else(|| generated.remove(&id))
            .unwrap_or_else(|| id.to_string()),
        name,
    });
    Ok(rows.collect())
}

// ---- The answer ----

/// All rows in the order of the request.
struct Sorted {
    groups: Vec<Group>,
    /// One value for each group, requested metric and statistic.
    cells: Vec<Option<Decimal>>,
    order: Vec<usize>,
    stride: usize,
    best: Option<Vec<BestPolicies>>,
}

impl Sorted {
    /// Joins the tables of the sources and sorts their groups.
    fn new(tables: Vec<Table>) -> Self {
        let Some(first) = tables.first() else {
            return Self {
                groups: Vec::new(),
                cells: Vec::new(),
                order: Vec::new(),
                stride: 0,
                best: None,
            };
        };
        let plan = Arc::clone(&first.plan);
        let query = &plan.query;
        let width = width(query);
        let stride = query.metrics.len() * width;
        let (groups, mut all) = join(tables, &plan, width);
        let best = distances(&plan, &groups, &mut all);
        let value = |row: usize, metric: usize, name: usize, part: Part| {
            let cells = &all[row * stride + metric * width..][..width];
            cell(query, cells, part, name)
        };
        let mut order: Vec<_> = (0..groups.len()).collect();
        order.sort_unstable_by(|a, b| {
            for (key, descending) in &query.sort {
                let turn = |found: std::cmp::Ordering| {
                    if *descending { found.reverse() } else { found }
                };
                let found = match *key {
                    SortKey::Dimension(place) => turn(groups[*a][place].cmp(&groups[*b][place])),
                    SortKey::Value(metric, name, part) => {
                        match (value(*a, metric, name, part), value(*b, metric, name, part)) {
                            (Some(a), Some(b)) => turn(a.cmp(&b)),
                            // A missing value is the last one in both directions.
                            (a, b) => a.is_none().cmp(&b.is_none()),
                        }
                    }
                };
                if found.is_ne() {
                    return found;
                }
            }
            groups[*a].cmp(&groups[*b])
        });
        Self {
            groups,
            cells: all,
            order,
            stride,
            best,
        }
    }
}

type Joined = (Vec<Group>, Vec<Option<Decimal>>);

fn join(tables: Vec<Table>, plan: &Plan, width: usize) -> Joined {
    let query = &plan.query;
    let place = |metric: &Metric| {
        let mut metrics = query.metrics.iter();
        metrics.position(|row| row.key == metric.key).unwrap_or(0)
    };
    let mut tables = tables.into_iter();
    // One source has the metrics in the order of the request.
    if tables.len() == 1 {
        return tables
            .next()
            .map(|table| (table.groups, table.cells))
            .unwrap_or_default();
    }
    // A group that a source does not have.
    let absent = [false, true].map(|has_base| blank(query, plan.trials.len(), has_base));
    let mut rows = BTreeMap::<Group, Vec<Option<Decimal>>>::new();
    for table in tables {
        let all = table.metrics.len() * width;
        for (group, cells) in table.groups.iter().zip(table.cells.chunks(all.max(1))) {
            let row = match rows.entry(*group) {
                Entry::Occupied(row) => row.into_mut(),
                Entry::Vacant(row) => row.insert(absent[usize::from(plan.has_base(group))].clone()),
            };
            for (metric, cells) in table.metrics.iter().zip(cells.chunks(width.max(1))) {
                let from = place(metric) * width;
                row[from..from + width].copy_from_slice(cells);
            }
        }
    }
    let groups = rows.keys().copied().collect();
    (groups, rows.into_values().flatten().collect())
}

async fn page(
    db: &mut PgConnection,
    run: &RunRecord,
    plan: &Plan,
    bases: &[Case],
    sorted: &Sorted,
) -> Result<MetricAnswer, Error> {
    let query = &plan.query;
    let names = statistic_names(query.statistics.as_deref());
    let chosen = sorted.order.iter().skip(query.offset).take(query.limit);
    let chosen: Vec<_> = chosen.copied().collect();
    let rows = chosen.iter().map(|row| {
        let group = sorted.groups[*row];
        let by = query.by.iter().zip(group);
        let cells = &sorted.cells[row * sorted.stride..][..sorted.stride];
        let part = |part: Part| metric_values(query, &names, cells, part);
        let (base_unit, base_units) = plan.history.labels(query, group);
        let coverage_basis = query
            .metrics
            .iter()
            .filter(|m| m.choice == Some("days_of_supply"))
            .map(|m| {
                let valued = plan.history.at_cost(query, m, group);
                (m.key, if valued { "value" } else { "quantity" })
            })
            .collect();
        MetricRow {
            coverage_basis,
            base_unit,
            base_units,
            by: by
                .map(|(dimension, number)| (dimension.key(), plan.value(*dimension, number)))
                .collect(),
            values: part(Part::Shown),
            comparison: query.base.as_ref().map(|_| {
                if plan.has_base(&group) {
                    RowComparison {
                        base: Some(part(Part::Base)),
                        difference: Some(part(Part::Difference)),
                        percent: Some(part(Part::Percent)),
                    }
                } else {
                    RowComparison::default()
                }
            }),
        }
    });
    let rows = rows.collect();
    let groups: Vec<_> = chosen.iter().map(|row| sorted.groups[*row]).collect();
    let texts = describe(db, run, plan, bases, &query.by, &groups).await?;
    Ok(MetricAnswer {
        metrics: texts.metrics,
        statistics: names,
        dimensions: texts.dimensions,
        filters: texts.filters,
        base: texts.base,
        failed: plan.failed.clone(),
        rows,
        total: sorted.groups.len(),
        best: None,
        without_cost: None,
    })
}

/// The parts of an answer that explain its rows.
pub(super) struct Texts {
    pub(super) metrics: Vec<AnswerMetric>,
    pub(super) dimensions: Vec<AnswerDimension>,
    pub(super) filters: Vec<AnswerDimension>,
    pub(super) base: Option<AnswerBase>,
}

/// Describes the first dimensions of the groups, the filters, the metrics and the base.
pub(super) async fn describe(
    db: &mut PgConnection,
    run: &RunRecord,
    plan: &Plan,
    bases: &[Case],
    by: &[Dimension],
    groups: &[Group],
) -> Result<Texts, Error> {
    let query = &plan.query;
    let entries = run.settings["policies"].as_array().into_iter().flatten();
    let policies: Vec<_> = entries.filter_map(Value::as_object).map(named).collect();
    let conditions = conditions(&run.settings);
    // The texts of the policies or of the conditions by their number.
    let numbered = |dimension: Dimension, number: u32| {
        let entries = match dimension {
            Dimension::Policy => &policies,
            _ => &conditions,
        };
        let place = usize::try_from(number).ok().and_then(|n| n.checked_sub(1));
        let entry = place.and_then(|place| entries.get(place)).cloned();
        let (name, details) = entry.unzip();
        Member {
            partial: None,
            value: KeyValue::Number(number),
            label: name.unwrap_or_else(|| number.to_string()),
            name: None,
            details,
        }
    };
    let extended = query.metrics.iter().any(|m| m.choice.is_some());
    let period = |d, key| Member {
        value: KeyValue::Date(date_of(key)),
        label: date_of(key).to_string(),
        name: None,
        details: None,
        partial: Some(plan.calendar.partial(d, key)),
    };
    let mut dimensions = Vec::with_capacity(by.len());
    for (place, dimension) in by.iter().enumerate() {
        let numbers = groups.iter().map(|group| group[place]);
        let numbers: BTreeSet<_> = numbers.collect();
        let members = match dimension {
            Dimension::Policy | Dimension::Condition => {
                let members = numbers.into_iter();
                Some(members.map(|number| numbered(*dimension, number)).collect())
            }
            d if extended && d.value_type() == DimensionType::Date => {
                Some(numbers.into_iter().map(|n| period(*d, n)).collect())
            }
            Dimension::Trial | Dimension::Day | Dimension::Week | Dimension::Month => None,
            // The axis of a chart needs every class.
            Dimension::ItemType => Some(
                numbers
                    .into_iter()
                    .map(|n| item_member(item_type(n)))
                    .collect(),
            ),
            Dimension::Reason | Dimension::OrderType => Some(
                numbers
                    .into_iter()
                    .map(|n| activity::member(activity::class(*dimension, n)))
                    .collect(),
            ),
            Dimension::LateClass => Some(LateClass::ALL.map(class_member).into()),
            _ => {
                let rows = plan.records.get(dimension).map(|records| &records.rows);
                let rows = numbers.into_iter().filter_map(|number| {
                    let row = usize::try_from(number).ok()?;
                    rows?.get(row).cloned().map(record_member)
                });
                Some(rows.collect())
            }
        };
        dimensions.push(described(*dimension, members));
    }

    let mut filters = Vec::new();
    let used: BTreeSet<_> = query
        .filters
        .used()
        .iter()
        .map(|(_, row, _)| *row)
        .collect();
    for dimension in used.into_iter().filter(|row| !by.contains(row)) {
        let members = match dimension {
            Dimension::Policy | Dimension::Condition => {
                let numbers = match dimension {
                    Dimension::Policy => &query.filters.policy,
                    _ => &query.filters.condition,
                };
                let members = numbers.iter().flatten();
                Some(members.map(|number| numbered(dimension, *number)).collect())
            }
            d if extended && d.value_type() == DimensionType::Date => {
                let keys: BTreeSet<_> = plan
                    .calendar
                    .days
                    .keys()
                    .map(|&n| match d {
                        Dimension::Week => date_number(week(date_of(n))),
                        Dimension::Month => date_number(month(date_of(n))),
                        _ => n,
                    })
                    .collect();
                Some(keys.into_iter().map(|n| period(d, n)).collect())
            }
            Dimension::Trial | Dimension::Day | Dimension::Week | Dimension::Month => None,
            Dimension::BaseUnit => Some(
                plan.history
                    .units
                    .values()
                    .filter(|u| query.filters.ids[&dimension].contains(&u.id))
                    .map(|u| Member {
                        value: KeyValue::Id(u.id),
                        label: u.code.clone(),
                        name: u.symbol.clone(),
                        partial: None,
                        details: None,
                    })
                    .collect(),
            ),
            Dimension::ItemType => Some(
                (0..3)
                    .map(item_type)
                    .filter(|k| {
                        query
                            .filters
                            .item_type
                            .as_ref()
                            .is_some_and(|v| v.contains(*k))
                    })
                    .map(item_member)
                    .collect(),
            ),
            Dimension::Reason | Dimension::OrderType => {
                let filter = if dimension == Dimension::Reason {
                    &query.filters.reason
                } else {
                    &query.filters.order_type
                };
                Some(
                    dimension
                        .activity_classes()
                        .iter()
                        .filter(|k| filter.as_ref().is_some_and(|v| v.contains(**k)))
                        .map(|k| activity::member(k))
                        .collect(),
                )
            }
            Dimension::LateClass => {
                let classes = query.filters.late_class.iter().flatten();
                Some(classes.copied().map(class_member).collect())
            }
            _ => {
                let ids = query.filters.ids.get(&dimension).into_iter().flatten();
                let ids = ids.copied().collect();
                let records =
                    read_records(db, run.id, [&plan.cases, bases], dimension, ids).await?;
                let records = Records::new(records);
                Some(records.rows.into_iter().map(record_member).collect())
            }
        };
        filters.push(described(dimension, members));
    }
    // A live symbol cannot describe the unit at the start of an old run.
    if query.metrics.iter().any(|m| m.choice.is_some()) {
        for dimension in dimensions.iter_mut().chain(&mut filters) {
            if !matches!(dimension.key, "item" | "line") {
                continue;
            }
            for member in dimension.members.iter_mut().flatten() {
                if let Some(unit) = member.details.as_mut().and_then(|d| d.get_mut("unit")) {
                    *unit = Value::Null;
                }
            }
        }
    }
    let metrics = query.metrics.iter().map(|metric| AnswerMetric {
        measurement: metric.header(),
        key: metric.key,
        label: if plan.history.valued_coverage.contains_key(metric.key)
            && !plan.history.quantity_coverage.contains(metric.key)
        {
            "Days of supply at estimated cost"
        } else if metric.choice == Some("days_of_supply") {
            "Days of supply"
        } else {
            metric.label
        },
        unit: metric.unit,
        better: metric.better,
        date_basis: metric.date_basis(),
        difference_unit: query.base.as_ref().map(|_| metric.unit.of_difference()),
    });
    let label = |dimension: Dimension, number: Option<u32>| {
        number.map(|value| NumberLabel {
            value,
            label: numbered(dimension, value).label,
        })
    };
    let base = query.base.as_ref().map(|base| AnswerBase {
        policy: label(Dimension::Policy, base.policy),
        condition: label(Dimension::Condition, base.condition),
        difference: base.difference,
        trials: plan.trials.len(),
    });
    Ok(Texts {
        metrics: metrics.collect(),
        dimensions,
        filters,
        base,
    })
}

/// Returns one part of a row, for each metric and statistic that has it.
fn metric_values(
    query: &Query,
    names: &[&'static str],
    cells: &[Option<Decimal>],
    part: Part,
) -> MetricValues {
    let metrics = query.metrics.iter().zip(cells.chunks(width(query)));
    let of_metric = |cells: &[Option<Decimal>]| {
        let names = names.iter().enumerate();
        names
            .filter_map(|(place, name)| {
                let value = cell(query, cells, part, place);
                let counted = query.statistics.as_ref();
                let counted = counted.is_some_and(|rows| rows[place] == MetricStatistic::Count);
                let cell = match (counted, query.has_count(part)) {
                    (true, false) => return None,
                    (true, true) => Cell::Count(value.unwrap_or_default()),
                    (false, _) => Cell::Value(value),
                };
                Some((*name, cell))
            })
            .collect()
    };
    metrics
        .map(|(metric, cells)| (metric.key, of_metric(cells)))
        .collect()
}

fn described(dimension: Dimension, members: Option<Vec<Member>>) -> AnswerDimension {
    AnswerDimension {
        key: dimension.key(),
        label: dimension.label(),
        value_type: dimension.value_type(),
        members,
    }
}

fn class_member(class: LateClass) -> Member {
    Member {
        partial: None,
        value: KeyValue::Class(class.key()),
        label: class.label().to_owned(),
        name: None,
        details: None,
    }
}

fn record_member(record: Record) -> Member {
    Member {
        partial: None,
        value: KeyValue::Id(record.id),
        label: record.label,
        name: record.name,
        details: record.details,
    }
}

#[cfg(test)]
mod tests {
    use super::{Dimension, Query, check_expansion};
    #[sqlx::test(migrations = false)]
    async fn center_limit_counts_the_selected_slice(
        mut db: sqlx::pool::PoolConnection<sqlx::Postgres>,
    ) -> anyhow::Result<()> {
        sqlx::raw_sql("CREATE TEMP TABLE sim_center_daily AS SELECT
            '00000000-0000-0000-0000-000000000000'::uuid sim_run_id, date '2026-01-01' first_day, ARRAY[1,1] open_seconds,
            ARRAY[1,2,3,4] run_seconds;
            CREATE TEMP TABLE sim_center_detail AS SELECT sim_run_id,1 policy_number,1 condition_number,run_seconds gap_s FROM sim_center_daily;").execute(&mut *db).await?;
        let mut filters = super::MetricFilters::default();
        let cases = [super::Case {
            policy: 1,
            condition: 1,
        }];
        let source = ("sim_center_detail", "gap_s", 2);
        assert!(
            super::check_detail(
                &mut db,
                super::Uuid::nil(),
                &filters,
                &cases,
                super::Place::CenterDays,
                source,
                2
            )
            .await
            .is_err()
        );
        filters.day.from = Some("2026-01-02".parse()?);
        super::check_detail(
            &mut db,
            super::Uuid::nil(),
            &filters,
            &cases,
            super::Place::CenterDays,
            source,
            2,
        )
        .await?;
        Ok(())
    }

    #[sqlx::test(migrations = false)]
    async fn empty_purchases_still_count_vendor_values(
        mut db: sqlx::pool::PoolConnection<sqlx::Postgres>,
    ) -> anyhow::Result<()> {
        sqlx::raw_sql("CREATE TEMP TABLE sim_vendor_result AS SELECT
            '00000000-0000-0000-0000-000000000000'::uuid sim_run_id,1 policy_number,1 condition_number,ARRAY[0,0] orders FROM generate_series(1,2);
            CREATE TEMP TABLE sim_purchase_day AS SELECT *,current_date AS day FROM sim_vendor_result LIMIT 0;").execute(&mut *db).await?;
        let cases = [super::Case {
            policy: 1,
            condition: 1,
        }];
        let source = ("sim_purchase_day", "orders", 4);
        let filters = super::MetricFilters::default();
        super::check_detail(
            &mut db,
            super::Uuid::nil(),
            &filters,
            &cases,
            super::Place::PurchaseDays,
            source,
            4,
        )
        .await?;
        assert!(
            super::check_detail(
                &mut db,
                super::Uuid::nil(),
                &filters,
                &cases,
                super::Place::PurchaseDays,
                source,
                3
            )
            .await
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn calendar_expansion_counts_each_trial() {
        let q = Query {
            by: vec![Dimension::Customer, Dimension::Day],
            count_by: Some(&[Dimension::Day]),
            ..Query::default()
        };
        assert!(check_expansion(&q, 500 * 365, 1000).is_err());
        assert!(check_expansion(&q, 500 * 365, 1).is_ok());
    }
}
