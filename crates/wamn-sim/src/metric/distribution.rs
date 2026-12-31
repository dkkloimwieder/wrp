//! The distribution of a metric: in how many units is its value high or low.
//!
//! One value for each counted unit and trial comes first. Then each trial has its
//! share of the units in each class, and then come the statistics over the
//! trials. The units of all trials are never put together.

mod classes;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rust_decimal::Decimal;
use serde::Serialize;
use sim_core::report::summary;
use sim_core::result::round_stored;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub use classes::{ClassLimits, DistributionClass, MAX_CLASSES, MIN_CLASSES};

use super::compare::{Found, Side, Values, too_many_rows};
use super::read::{
    AnswerBase, AnswerDimension, AnswerMetric, Cell, FailedCase, Group, KeyValue, LinesWithoutCost,
    Plan, Sides, blocking, class_number, date_number, describe, lines_without_cost, month, prepare,
    week,
};
use super::{
    Better, DAYS_PAST_NEED, Dimension, Faults, LateClass, METRICS, Metric, MetricFault,
    MetricFaultCode, MetricFilters, MetricRequest, NOT_SHIPPED, OPEN_LATE_LINES, Query, Recorded,
    Sizes, check, conditions, keys, list, recorded,
};
use crate::store::{CaseNumbers as Case, READ_ONLY, record as read_record};
use crate::{Error, RunRecord, RunStatus};
use classes::{LATE_CHANGES, Rule, fixed, late_change, late_classes};

/// Most groups of an answer.
pub const MAX_GROUPS: usize = 500;
/// Most dimensions that separate the groups.
pub const MAX_GROUP_DIMENSIONS: usize = 6;
/// Closed classes of a request without a number of classes.
pub const DEFAULT_CLASSES: u32 = 12;
/// The same if a trial is the counted unit.
pub const DEFAULT_TRIAL_CLASSES: u32 = 8;

/// How a distribution uses its base.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DistributionForm {
    /// The share of each class minus the share of the base.
    Shares,
    /// The classes of the differences of each unit to the same unit of the base.
    Differences,
}

impl DistributionForm {
    /// Both forms in the order of the list.
    pub const ALL: [Self; 2] = [Self::Shares, Self::Differences];

    /// Returns the key in requests and answers.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Shares => "shares",
            Self::Differences => "differences",
        }
    }

    /// Returns the text for a user.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Shares => "Difference of the shares",
            Self::Differences => "Distribution of the differences",
        }
    }

    /// Reads a form from its key.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|row| row.key() == key)
    }
}

/// A request for [read_distribution] with keys that nobody has checked yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DistributionRequest {
    /// The unit of the horizontal axis.
    pub unit: Option<String>,
    /// Key of the metric.
    pub metric: String,
    /// Keys of the dimensions whose values are counted.
    pub count_by: Vec<String>,
    /// Keys of the dimensions that separate the rows.
    pub by: Vec<String>,
    /// The values of the dimensions to read.
    pub filters: MetricFilters,
    /// Number of the policy that is the base of all rows.
    pub base_policy: Option<u32>,
    /// Number of the condition that is the base of all rows.
    pub base_condition: Option<u32>,
    /// How to use the base. Absent means the difference of the shares.
    pub form: Option<DistributionForm>,
    /// Most closed classes, from [MIN_CLASSES] to [MAX_CLASSES].
    pub classes: Option<u32>,
    /// The limits of the classes. Absent means that the service chooses them.
    pub limits: Option<ClassLimits>,
    /// A number to compare each value with.
    pub target: Option<Decimal>,
}

/// The answer of a [DistributionRequest].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DistributionAnswer {
    /// Historical base unit of the shared quantity axis.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_unit: Option<super::BaseUnit>,
    /// The metric.
    pub metric: AnswerMetric,
    /// The dimensions whose values are counted.
    pub count_by: Vec<&'static str>,
    /// How the answer uses the base, or null without one.
    pub form: Option<DistributionForm>,
    /// The base of the rows, or null if the request has none.
    pub base: Option<AnswerBase>,
    /// The classes from low to high.
    pub classes: Vec<DistributionClass>,
    /// The limits of all classes for another request, or null for fixed classes.
    pub limits: Option<Vec<String>>,
    /// Whether every value of the metric is a whole number.
    pub whole_numbers: bool,
    /// The dimensions that separate the rows.
    pub dimensions: Vec<AnswerDimension>,
    /// The other dimensions with a filter.
    pub filters: Vec<AnswerDimension>,
    /// The selected policies and conditions without results.
    pub failed: Vec<FailedCase>,
    /// The cases with sales lines that a metric by value leaves out. Absent for other metrics.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub without_cost: Option<Vec<LinesWithoutCost>>,
    /// One row for each group.
    pub rows: Vec<DistributionRow>,
}

/// The shares of one group.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DistributionRow {
    /// The value of each dimension.
    pub by: BTreeMap<&'static str, KeyValue>,
    /// Number of trials with a value.
    pub trials: usize,
    /// Mean number of units with a value in such a trial.
    pub units: Cell,
    /// Incomplete weeks omitted from sums. Distinct orders keep these weeks.
    pub left_out_weeks: usize,
    /// Incomplete calendar months omitted from a distribution of sums.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left_out_months: Option<usize>,
    /// Mean number of units that only one side has. Absent without differences.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units_without_base: Option<Cell>,
    /// The classes in the order of the answer.
    pub classes: Vec<ClassShare>,
    /// The shares on both sides of the target, or null without a target.
    pub target: Option<TargetShare>,
}

/// One class of a row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClassShare {
    /// The key of the class.
    pub key: String,
    /// Mean number of units in the class.
    pub units: Cell,
    /// Percent of the units in the class.
    pub share: Option<Share>,
    /// Percent of the units in this class and in all later ones. Null if they have no order.
    pub at_or_above: Option<Share>,
    /// The base. Absent if the answer has no difference of shares.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<ClassComparison>,
}

/// The shares of the base of a class and the differences in percent points.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClassComparison {
    /// The share of the base.
    pub base_share: Option<Share>,
    /// The share of the base in this class and in all later ones.
    pub base_at_or_above: Option<Share>,
    /// The share minus that of the base.
    pub difference: Option<Share>,
    /// The share in this class and in all later ones minus that of the base.
    pub difference_at_or_above: Option<Share>,
}

/// The shares of the units above and below a target. An equal value is on neither side.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TargetShare {
    /// The target.
    pub value: Cell,
    /// The bad side, `above` or `below`, or null if the metric has no better direction.
    pub beyond: Option<&'static str>,
    /// Percent of the units above the target.
    pub above: Option<Share>,
    /// Percent of the units below the target.
    pub below: Option<Share>,
    /// The base. Absent if the answer has no difference of shares.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<TargetComparison>,
}

/// The shares of the base beside a target and the differences in percent points.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TargetComparison {
    /// The share of the base above the target.
    pub base_above: Option<Share>,
    /// The share of the base below the target.
    pub base_below: Option<Share>,
    /// The share above the target minus that of the base.
    pub difference_above: Option<Share>,
    /// The share below the target minus that of the base.
    pub difference_below: Option<Share>,
}

/// The statistics of a share over the trials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Share {
    /// The mean, rounded to six places.
    pub mean: Cell,
    /// The share at 10 percent by nearest rank, or null if the unit is a trial.
    pub p10: Cell,
    /// The share at 90 percent by nearest rank, or null if the unit is a trial.
    pub p90: Cell,
}

impl Metric {
    /// Returns the units that a distribution can count, each as a set of dimensions.
    #[must_use]
    pub fn count_by(&self) -> Vec<&'static [Dimension]> {
        if !self.dimensions().contains(&Dimension::Trial) {
            return Vec::new();
        }
        let mut counts: Vec<_> = self.dimensions().chunks(1).collect();
        use Dimension::{Day, Month, Week, WorkCenter};
        if self.dimensions().contains(&WorkCenter) {
            for pair in [
                &[WorkCenter, Day],
                &[WorkCenter, Week],
                &[WorkCenter, Month],
            ] {
                if self.dimensions().contains(&pair[1]) {
                    counts.push(pair);
                }
            }
        }
        counts
    }

    pub(super) fn legacy_counts(&self) -> &'static [&'static [Dimension]] {
        use Dimension::{Day, Item, Line, Trial, Vendor, Week, WorkCenter};
        let dimensions = self.dimensions();
        match dimensions {
            // One line is only 0 or 1 in a number of lines.
            _ if [DAYS_PAST_NEED, super::LATE_VALUE_DAYS].contains(&self.key) => {
                &[&[Line], &[Item], &[Week], &[Trial]]
            }
            _ if dimensions.contains(&Line) => &[&[Item], &[Week], &[Trial]],
            // No job ends on many of the days, so most of their costs are 0.
            _ if self.is_job_cost() => &[&[Week], &[Trial]],
            _ if dimensions.contains(&WorkCenter) && dimensions.contains(&Day) => &[
                &[Day],
                &[Week],
                &[WorkCenter],
                &[WorkCenter, Week],
                &[Trial],
            ],
            _ if dimensions.contains(&WorkCenter) && dimensions.contains(&Week) => {
                &[&[Week], &[WorkCenter], &[WorkCenter, Week], &[Trial]]
            }
            _ if dimensions.contains(&WorkCenter) => &[&[WorkCenter], &[Trial]],
            _ if dimensions.contains(&Vendor) => &[&[Vendor], &[Trial]],
            _ if dimensions.contains(&Day) => &[&[Day], &[Week], &[Trial]],
            _ if dimensions.contains(&Trial) => &[&[Trial]],
            _ => &[],
        }
    }

    /// Returns the units that a run with these tables can count.
    pub(super) fn recorded_counts(&self, tables: Recorded) -> Vec<&'static [Dimension]> {
        let stored = self.recorded(tables);
        let units = if self.choice.is_some() {
            self.count_by()
        } else {
            self.legacy_counts().to_vec()
        }
        .into_iter();
        units
            .filter(|unit| unit.iter().all(|row| stored.contains(row)))
            .collect()
    }

    /// Whether every value of a counted unit is a whole number.
    fn is_whole(&self, unit: &[Dimension]) -> bool {
        match self.key {
            // Over several days this is an average.
            OPEN_LATE_LINES => self.unit == super::MetricUnit::Count && unit == [Dimension::Day],
            DAYS_PAST_NEED => unit == [Dimension::Line],
            _ => self.unit == super::MetricUnit::Count,
        }
    }
}

/// Returns the key of a counted unit.
pub(super) fn unit_key(unit: &[Dimension]) -> String {
    keys(unit).join(",")
}

/// A possible request.
#[derive(Debug, Clone)]
struct Checked {
    /// The dimensions of the rows and then those of the counted unit.
    query: Query,
    unit: &'static [Dimension],
    form: Option<DistributionForm>,
    classes: u32,
    limits: Option<ClassLimits>,
    target: Option<Decimal>,
}

fn check_request(
    request: &DistributionRequest,
    tables: Recorded,
    sizes: Sizes,
) -> Result<Checked, Vec<MetricFault>> {
    let mut faults = Faults(Vec::new());
    let registry: Vec<_> = super::measures().collect();
    let all: Vec<_> = registry
        .iter()
        .take(if request.unit.is_some() {
            registry.len()
        } else {
            METRICS.len()
        })
        .map(|metric| metric.key)
        .collect();
    let given = Vec::from_iter(Some(request.metric.clone()).filter(|key| !key.is_empty()));
    faults.size("metric", "metrics", given.len(), 1, &all);
    let unknown = MetricFaultCode::UnknownMetric;
    let metric = faults.read("metric", "metric", &given, unknown, &all, |key| {
        registry.iter().position(|metric| metric.key == key)
    });
    let Some(metric) = metric.first().map(|place| registry[*place]) else {
        return Err(faults.0);
    };
    // Missing and unknown keys still get the original choices. Only a
    // supported new count opts into the extended list on its own.
    let matches_count = |dims: &[Dimension]| {
        dims.len() == request.count_by.len()
            && dims
                .iter()
                .all(|d| request.count_by.iter().any(|key| key == d.key()))
    };
    let new_count = !metric
        .legacy_counts()
        .iter()
        .any(|dims| matches_count(dims))
        && super::units::default_unit(metric)
            .count_by()
            .into_iter()
            .any(matches_count);
    let extended = super::units::new_period(metric, &request.by, &request.filters)
        || metric.key == OPEN_LATE_LINES
            && (super::units::sales_dimensions(&request.by, &request.filters)
                || tables.releases && !tables.days)
        || request.unit.is_some()
        || request.filters.item_type.is_some()
        || request.filters.ids.contains_key(&Dimension::BaseUnit)
        || request.by.iter().any(|k| k == "item_type")
        || ((metric.stock_type().is_some() || metric.key == super::STOCK_VALUE)
            && (request
                .by
                .iter()
                .any(|k| k == "item" || metric.stock_type().is_some() && k == "site")
                || request.filters.ids.contains_key(&Dimension::Item)
                || metric.stock_type().is_some()
                    && request.filters.ids.contains_key(&Dimension::Site)))
        || new_count
        || request.count_by.iter().any(|d| d == "month")
        || request.by.len() + request.count_by.len() > super::LEGACY_DIMENSIONS
        || request.by.iter().any(|key| key == "month")
        || request.filters.month != super::DateFilter::default()
        || !METRICS.iter().any(|m| m.key == metric.key);
    let metric = if extended {
        super::units::select(
            metric,
            request.unit.as_deref().unwrap_or("default"),
            &mut faults,
        )
    } else {
        metric
    };
    let unit = check_unit(request, metric, tables, &mut faults);
    let Some(unit) = unit.filter(|_| faults.0.is_empty()) else {
        return Err(faults.0);
    };
    check_groups(request, unit, &mut faults);
    if !faults.0.is_empty() {
        return Err(faults.0);
    }
    let by_trial = unit == [Dimension::Trial];
    let of_unit = unit.iter().filter(|row| **row != Dimension::Trial);
    let of_unit = of_unit.map(|row| row.key().to_owned());
    let inner = MetricRequest {
        units: metric.choice.map(str::to_owned).into_iter().collect(),
        metrics: vec![metric.key.to_owned()],
        by: request.by.iter().cloned().chain(of_unit).collect(),
        filters: request.filters.clone(),
        base_policy: request.base_policy,
        base_condition: request.base_condition,
        ..MetricRequest::default()
    };
    // Without a dimension of the rows, a distribution over the trials has one row.
    let query = check(&inner, tables, sizes, false).unwrap_or_else(|found| {
        faults.0.extend(found);
        Query::default()
    });
    let has_base = request.base_policy.is_some() || request.base_condition.is_some();
    if request.form.is_some() && !has_base {
        faults.missing_base("form");
    }
    let mut classes = |field: &str, message: String| {
        let code = MetricFaultCode::UnsupportedClasses;
        faults.add(code, field, Some(metric), message, None);
    };
    let is_late = is_late(metric, unit);
    for (field, given) in [
        ("classes", request.classes.is_some()),
        ("limits", request.limits.is_some()),
    ] {
        if is_late && given {
            classes(field, "Lines by days late have fixed classes.".into());
        }
    }
    if request.classes.is_some() && request.limits.is_some() {
        classes("limits", "Use classes or limits, not both.".into());
    }
    let whole = request.limits.as_ref().is_none_or(ClassLimits::is_whole);
    if metric.is_whole(unit) && !whole {
        let label = metric.label;
        let text = format!("{label} has whole numbers. Use only whole numbers in limits.");
        classes("limits", text);
    }
    if !faults.0.is_empty() {
        return Err(faults.0);
    }
    let mut query = query;
    // An item with due lines is a unit, also without a line in the selected classes.
    query.keeps_empty = true;
    query.count_by = Some(unit);
    if is_late {
        // The days alone do not say whether the line shipped.
        query
            .metrics
            .extend(METRICS.iter().find(|row| row.key == NOT_SHIPPED));
    }
    Ok(Checked {
        query,
        unit,
        form: has_base.then(|| request.form.unwrap_or(DistributionForm::Shares)),
        classes: request.classes.unwrap_or(if by_trial {
            DEFAULT_TRIAL_CLASSES
        } else {
            DEFAULT_CLASSES
        }),
        limits: request.limits.clone(),
        target: request.target,
    })
}

/// Whether the units have the fixed classes of the days late.
fn is_late(metric: &Metric, unit: &[Dimension]) -> bool {
    metric.key == DAYS_PAST_NEED && unit == [Dimension::Line]
}

fn check_unit(
    request: &DistributionRequest,
    metric: &Metric,
    tables: Recorded,
    faults: &mut Faults,
) -> Option<&'static [Dimension]> {
    let units = if metric.choice.is_some() {
        metric.count_by()
    } else {
        metric.legacy_counts().to_vec()
    };
    let names = |units: &[&[Dimension]]| -> Vec<String> {
        units.iter().map(|unit| unit_key(unit)).collect()
    };
    if metric.weeks_only(tables) && request.count_by.iter().any(|d| d == "month") {
        faults.add(
            MetricFaultCode::NotRecorded,
            "count_by",
            Some(metric),
            super::WEEKS_ONLY.into(),
            None,
        );
        return None;
    }
    let possible = names(&units);
    let possible: Vec<_> = possible.iter().map(String::as_str).collect();
    if possible.is_empty() {
        let message = format!(
            "{} has only a mean over all trials, so it has no distribution.",
            metric.label
        );
        let code = MetricFaultCode::UnsupportedCount;
        faults.add(code, "metric", Some(metric), message, None);
        return None;
    }
    faults.size(
        "count_by",
        "dimensions",
        request.count_by.len(),
        2,
        &possible,
    );
    if !faults.0.is_empty() {
        return None;
    }
    let mut given: Vec<_> = request.count_by.iter().map(String::as_str).collect();
    given.sort_unstable();
    let same = |unit: &&&[Dimension]| {
        let mut unit = keys(unit);
        unit.sort_unstable();
        unit == given
    };
    let Some(unit) = units.iter().find(same) else {
        let message = format!(
            "{} cannot be counted by {}. Possible are {}.",
            metric.label,
            request.count_by.join(" and "),
            list(&possible).replace("work_center,week", "work_center and week")
        );
        let code = MetricFaultCode::UnsupportedCount;
        faults.add(code, "count_by", Some(metric), message, Some(possible));
        return None;
    };
    let stored = metric.recorded_counts(tables);
    if !stored.contains(unit) {
        let stored = names(&stored);
        let stored = stored.iter().map(String::as_str).collect();
        let message = metric.reason(tables).to_owned();
        let code = MetricFaultCode::NotRecorded;
        faults.add(code, "count_by", Some(metric), message, Some(stored));
    }
    Some(unit)
}

/// Checks the dimensions of the rows against the counted unit.
fn check_groups(request: &DistributionRequest, unit: &[Dimension], faults: &mut Faults) {
    let given = |key: &str| request.by.iter().any(|row| row == key);
    let mut unsupported = |message: String| {
        let code = MetricFaultCode::UnsupportedDimension;
        faults.add(code, "by", None, message, None);
    };
    let counted = unit.iter().filter(|row| **row != Dimension::Trial);
    for key in counted.map(|row| row.key()).filter(|key| given(key)) {
        unsupported(format!("{key} is already the counted unit."));
    }
    if given(Dimension::Trial.key()) {
        unsupported("The shares go over the trials. Remove trial from by.".into());
    }
    if given(Dimension::Day.key()) && unit.contains(&Dimension::Week) {
        unsupported("A day is a part of a week, so no row by day can count weeks.".into());
    }
    if (unit.contains(&Dimension::Month) && (given("day") || given("week")))
        || (unit.contains(&Dimension::Week) && given("month"))
    {
        faults.add(
            MetricFaultCode::IncompatibleDimensions,
            "count_by",
            None,
            "A counted period must fit inside the period of its group.".into(),
            None,
        );
    }
    if (unit.contains(&Dimension::Policy) && request.base_policy.is_some())
        || (unit.contains(&Dimension::Condition) && request.base_condition.is_some())
    {
        faults.add(
            MetricFaultCode::IncompatibleDimensions,
            "count_by",
            None,
            "A counted dimension cannot have a fixed base.".into(),
            None,
        );
    }
    let most = if unit.len() > 1 {
        MAX_GROUP_DIMENSIONS - 1
    } else {
        MAX_GROUP_DIMENSIONS
    };
    if request.by.len() > most {
        let plural = if most == 1 { "" } else { "s" };
        let message =
            format!("With this counted unit, by can have at most {most} dimension{plural}.");
        faults.add(MetricFaultCode::TooMany, "by", None, message, None);
    }
}

// ---- The units ----

/// The counted days that the date filters leave.
///
/// A large run has no values by day. Then the days come from its settings.
#[derive(Debug, Clone, Default)]
pub(super) struct Calendar {
    pub(super) first: Option<chrono::NaiveDate>,
    /// The counted seconds of each day.
    pub(super) days: BTreeMap<u32, u64>,
    months: BTreeMap<u32, (u32, u64)>,
    /// The number of days and the seconds of each week.
    weeks: BTreeMap<u32, (u32, u64)>,
}

impl Calendar {
    pub(super) fn partial(&self, d: Dimension, key: u32) -> bool {
        match d {
            Dimension::Week => self.weeks.get(&key).is_none_or(|v| v.0 != 7),
            Dimension::Month => {
                let first = super::read::date_of(key);
                let length = first
                    .checked_add_months(chrono::Months::new(1))
                    .map(|end| (end - first).num_days());
                self.months
                    .get(&key)
                    .is_none_or(|v| Some(i64::from(v.0)) != length)
            }
            _ => false,
        }
    }
}

pub(super) async fn calendar(
    db: &mut PgConnection,
    run: Uuid,
    filters: &MetricFilters,
) -> sqlx::Result<Calendar> {
    let days: Vec<(chrono::NaiveDate, i32)> = sqlx::query_as(concat!(
        "WITH recorded AS MATERIALIZED (
                 SELECT DISTINCT day, seconds FROM sim_daily WHERE sim_run_id = $1
             ), local_dates AS (
                 SELECT (settings->>'start_date')::date
                            + coalesce((settings->>'warm_up_days')::integer, 0) + n AS day,
                        coalesce(settings->>'timezone', 'UTC') AS zone
                 FROM sim_run, generate_series(0, (settings->>'days')::integer) n
                 WHERE id = $1 AND (SELECT count(*) FROM recorded) < (settings->>'days')::integer
             )",
        include_str!("../../../wamn-mrp/src/extract/day_starts.sql"),
        ", bounds AS (
                 SELECT day, start_at AS counted_from,
                        lead(start_at) OVER (ORDER BY day) AS end_at
                 FROM day_starts
             )
             SELECT day, seconds FROM recorded
             UNION ALL
             SELECT day, extract(epoch FROM end_at - counted_from)::integer
             FROM bounds WHERE end_at IS NOT NULL
               -- Summary rows require positive seconds. Keep skipped dates in the calendar.
               AND (end_at = counted_from OR NOT EXISTS (SELECT FROM recorded))"
    ))
    .bind(run)
    .fetch_all(db)
    .await?;
    let mut calendar = Calendar::default();
    for (day, seconds) in days {
        calendar.first = Some(calendar.first.map_or(day, |d| d.min(day)));
        let monday = week(day);
        if filters.includes(day) {
            let seconds = u64::try_from(seconds).unwrap_or_default();
            calendar.days.insert(date_number(day), seconds);
            let m = calendar.months.entry(date_number(month(day))).or_default();
            *m = (m.0 + 1, m.1 + seconds);
            let week = calendar.weeks.entry(date_number(monday)).or_default();
            *week = (week.0 + 1, week.1 + seconds);
        }
    }
    Ok(calendar)
}

/// What a value means for the classes and the target.
#[derive(Debug, Clone, Copy)]
enum Seen {
    /// A number that the limits put into a class.
    Number(Decimal),
    /// The place of a fixed class and the side of the target.
    Fixed(usize, Against),
}

/// What the target compares.
#[derive(Debug, Clone, Copy)]
enum Against {
    Number(Decimal),
    Above,
    Below,
    Neither,
}

/// One counted unit of a case on both sides.
struct Unit<'a> {
    row: Group,
    /// Elapsed time for a time average, otherwise 1. Absent for an incomplete sum.
    weight: Option<u64>,
    period: u32,
    missing_base: bool,
    shown: Option<&'a Values>,
    base: Option<&'a Values>,
    /// Number of trials in which only one side has the unit.
    without_base: u64,
}

/// What the calculation reads for each case.
#[derive(Debug)]
struct Shape {
    metric: &'static Metric,
    unit: &'static [Dimension],
    /// The dimensions of the rows.
    by: Vec<Dimension>,
    calendar: Calendar,
    differences: bool,
    target: Option<Decimal>,
}

impl Shape {
    fn has(&self, dimension: Dimension) -> bool {
        self.unit.contains(&dimension)
    }

    /// Returns every unit of a case that at least one side has.
    fn units<'a>(&self, case: Case, shown: &'a Side, base: Option<&'a Side>) -> Vec<Unit<'a>> {
        let others = base.into_iter().flat_map(BTreeMap::keys);
        let keys: BTreeSet<_> = shown.keys().chain(others).collect();
        let place = |dimension: Dimension| {
            let place = self.unit.iter().position(|row| *row == dimension);
            place.map(|place| self.by.len() + place)
        };
        let period = [Dimension::Day, Dimension::Week, Dimension::Month]
            .into_iter()
            .find_map(|d| Some((d, place(d)?)));
        let units = keys.into_iter().map(|key| {
            let mut row = Group::default();
            row[..self.by.len()].copy_from_slice(&key[..self.by.len()]);
            for (place, dimension) in row.iter_mut().zip(&self.by) {
                match dimension {
                    Dimension::Policy => *place = case.policy,
                    Dimension::Condition => *place = case.condition,
                    _ => {}
                }
            }
            let weight = period.map_or(Some(1), |(d, i)| {
                let key = key[i];
                if self.metric.is_average_over_time() {
                    let seconds = match d {
                        Dimension::Day => self.calendar.days.get(&key).copied(),
                        Dimension::Week => self.calendar.weeks.get(&key).map(|v| v.1),
                        _ => self.calendar.months.get(&key).map(|v| v.1),
                    };
                    Some(seconds.unwrap_or(1))
                } else if self.metric.is_sum_over_days() && self.calendar.partial(d, key) {
                    None
                } else {
                    Some(1)
                }
            });
            let sides = (shown.get(key), base.and_then(|base| base.get(key)));
            let one_side = sides.0.xor(sides.1).filter(|_| base.is_some());
            let facts = one_side.into_iter().flat_map(|side| &side.facts);
            let facts = facts.filter(|fact| **fact).count();
            Unit {
                row,
                weight,
                missing_base: base.is_none(),
                period: period.map_or(0, |(_, i)| key[i]),
                shown: sides.0,
                base: sides.1,
                without_base: u64::try_from(facts).unwrap_or_default(),
            }
        });
        units.collect()
    }

    /// Reads the value of one side.
    fn seen(&self, values: Option<&Values>, trial: usize, trials: usize) -> Option<Seen> {
        let values = values?;
        let value = values.found.get(trial)?.value()?;
        if !is_late(self.metric, self.unit) {
            return Some(Seen::Number(value));
        }
        let (days, shipped) = late(values, value, trial, trials)?;
        Some(if shipped {
            let class = LateClass::of_days(u32::try_from(days).unwrap_or(u32::MAX));
            Seen::Fixed(place_of(class), Against::Number(days))
        } else {
            Seen::Fixed(place_of(LateClass::NotShipped), Against::Above)
        })
    }

    /// Reads the difference of the two sides.
    fn difference(&self, unit: &Unit<'_>, trial: usize, trials: usize) -> Option<Seen> {
        if self.metric.choice.is_some() && unit.missing_base {
            return None;
        }
        let zero = Found::Value(Decimal::ZERO);
        // A missing item has no late line. A missing line is not in the order book.
        let is_zero = self.metric.is_sum() && !self.has(Dimension::Line);
        let absent = if is_zero { zero } else { Found::Missing };
        let of = |side: Option<&Values>| {
            let found = side.map_or(Some(absent), |side| side.found.get(trial).copied());
            found?.compared()
        };
        let (shown, base) = (of(unit.shown)?, of(unit.base)?);
        if !is_late(self.metric, self.unit) {
            return shown.checked_sub(base).map(Seen::Number);
        }
        let shown = late(unit.shown?, shown, trial, trials)?;
        let base = late(unit.base?, base, trial, trials)?;
        let place = |key: &str| LATE_CHANGES.iter().position(|row| row.0 == key);
        Some(match (shown.1, base.1) {
            (true, true) => {
                let days = shown.0.checked_sub(base.0)?;
                Seen::Fixed(late_change(days), Against::Number(days))
            }
            (true, false) => Seen::Fixed(place("only_here")?, Against::Below),
            (false, true) => Seen::Fixed(place("only_base")?, Against::Above),
            (false, false) => Seen::Fixed(place("neither")?, Against::Neither),
        })
    }
}

fn place_of(class: LateClass) -> usize {
    usize::try_from(class_number(class)).unwrap_or_default()
}

/// Returns the days of a line and whether it shipped.
///
/// The number of lines that did not ship follows the days of all trials.
fn late(values: &Values, days: Decimal, trial: usize, trials: usize) -> Option<(Decimal, bool)> {
    let open = values.found.get(trials + trial)?.value()?;
    Some((days, open.is_zero()))
}

// ---- The shares ----

/// The units of one trial, or of all trials if the unit is a trial.
#[derive(Debug, Clone)]
struct Counts {
    units: u32,
    weight: u64,
    /// The units and their weight at each place of the classes.
    places: Vec<(u32, u64)>,
    /// The weight at each place and at all later ones.
    from: Vec<u64>,
    above: u64,
    below: u64,
}

impl Counts {
    fn new(places: usize) -> Self {
        Self {
            units: 0,
            weight: 0,
            places: vec![(0, 0); places],
            from: vec![0; places],
            above: 0,
            below: 0,
        }
    }

    fn add(&mut self, place: usize, weight: u64, against: Against, target: Option<Decimal>) {
        self.units += 1;
        self.weight += weight;
        self.places[place].0 += 1;
        self.places[place].1 += weight;
        let side = match (against, target) {
            (Against::Number(value), Some(target)) => value.cmp(&target),
            (Against::Above, Some(_)) => std::cmp::Ordering::Greater,
            (Against::Below, Some(_)) => std::cmp::Ordering::Less,
            (Against::Neither, _) | (_, None) => std::cmp::Ordering::Equal,
        };
        match side {
            std::cmp::Ordering::Greater => self.above += weight,
            std::cmp::Ordering::Less => self.below += weight,
            std::cmp::Ordering::Equal => {}
        }
    }

    /// Adds the weights from the last place to the first one.
    fn close(&mut self) {
        let mut sum = 0;
        for (from, (_, weight)) in self.from.iter_mut().zip(&self.places).rev() {
            sum += weight;
            *from = sum;
        }
    }

    /// Returns a part of the weight in percent. Without a unit there is none.
    fn percent(&self, part: u64) -> Option<Decimal> {
        let part = Decimal::from(part).checked_mul(Decimal::ONE_HUNDRED)?;
        part.checked_div(self.weight.into())
    }
}

/// Both sides of one row.
#[derive(Debug)]
struct RowCounts {
    shown: Vec<Counts>,
    base: Vec<Counts>,
    left_out: BTreeSet<u32>,
    without_base: u64,
}

/// Which end of the classes has a value.
#[derive(Debug, Clone, Copy, Default)]
struct Ends {
    start: bool,
    end: bool,
}

/// The numbers of a row before the answer knows all classes.
#[derive(Debug)]
struct RowShares {
    group: Group,
    row: DistributionRow,
}

/// A calculation of the statistics of one share on both sides.
struct Statistics<'a> {
    counts: &'a RowCounts,
    by_trial: bool,
}

impl Statistics<'_> {
    fn of(&self, values: impl Iterator<Item = Option<Decimal>>) -> Option<Share> {
        let found = summary(values.flatten().collect());
        // A share over all trials has no distribution.
        let rank = |value: Option<Decimal>| {
            let value = value.filter(|_| !self.by_trial);
            Cell::Value(value.map(round_stored))
        };
        Some(Share {
            mean: Cell::Value(Some(found.mean?)),
            p10: rank(found.p10),
            p90: rank(found.p90),
        })
    }

    /// Returns the share, that of the base and the difference in each trial.
    fn sides(&self, part: impl Fn(&Counts) -> u64) -> [Option<Share>; 3] {
        let read = |counts: &Counts| counts.percent(part(counts));
        let RowCounts { shown, base, .. } = self.counts;
        let pairs = shown.iter().zip(base);
        [
            self.of(shown.iter().map(read)),
            self.of(base.iter().map(read)),
            self.of(pairs.map(|(shown, base)| read(shown)?.checked_sub(read(base)?))),
        ]
    }
}

fn mean(numbers: impl Iterator<Item = u32>, trials: usize) -> Cell {
    let sum: u64 = numbers.map(u64::from).sum();
    let mean = Decimal::from(sum).checked_div(trials.into());
    Cell::Value(Some(round_stored(mean.unwrap_or_default())))
}

/// How the values get their classes.
#[derive(Debug, Clone)]
enum Classes {
    Limits(ClassLimits),
    Fixed(Vec<(usize, DistributionClass)>),
}

impl Classes {
    fn places(&self) -> usize {
        match self {
            Self::Limits(limits) => limits.places(),
            Self::Fixed(classes) => classes.len(),
        }
    }
}

/// Calculates the rows of one case, with a share for each place of the classes.
fn rows(
    shape: &Shape,
    plan: &Plan,
    classes: &Classes,
    case: Case,
    shown: &Side,
    base: Option<&Side>,
) -> (Vec<RowShares>, Ends) {
    let trials = plan.trials.len();
    let has_base = plan.query.base.is_some();
    let units = shape.units(case, shown, base);
    let mut ends = Ends::default();
    let mut calculate = |group: Group, units: &[Unit<'_>]| {
        let compared = has_base && !shape.differences;
        let mut counts = count(shape, units, classes, trials, compared, &mut ends);
        RowShares {
            group,
            row: finish(shape, &mut counts, classes, compared, trials),
        }
    };
    // The units of a row follow each other, so only the counters of one row are in memory.
    let of_rows = units.chunk_by(|a, b| a.row == b.row).take(MAX_GROUPS + 1);
    let mut rows: Vec<_> = of_rows
        .map(|units| calculate(units[0].row, units))
        .collect();
    let is_case = |row: &Dimension| matches!(row, Dimension::Policy | Dimension::Condition);
    if rows.is_empty() && shape.by.iter().all(is_case) {
        // A missing row always means a failed case.
        let group = plan.group(|dimension| match dimension {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            _ => 0,
        });
        rows.push(calculate(group, &[]));
    }
    (rows, ends)
}

/// Counts the units of one row.
fn count(
    shape: &Shape,
    units: &[Unit<'_>],
    classes: &Classes,
    trials: usize,
    compared: bool,
    ends: &mut Ends,
) -> RowCounts {
    let by_trial = shape.has(Dimension::Trial);
    let last = classes.places() - 1;
    let sides = if by_trial { 1 } else { trials };
    let mut row = RowCounts {
        shown: vec![Counts::new(last + 1); sides],
        base: vec![Counts::new(last + 1); if compared { sides } else { 0 }],
        left_out: BTreeSet::new(),
        without_base: 0,
    };
    accumulate(shape, units, classes, trials, &mut row, ends);
    row
}

// A policy or condition contributes to the same counters as the other
// members of its group. Keep trial positions separate until finish.
fn accumulate(
    shape: &Shape,
    units: &[Unit<'_>],
    classes: &Classes,
    trials: usize,
    row: &mut RowCounts,
    ends: &mut Ends,
) {
    let by_trial = shape.has(Dimension::Trial);
    let last = classes.places() - 1;
    for unit in units {
        let Some(weight) = unit.weight else {
            row.left_out.insert(unit.period);
            continue;
        };
        let mut add = |counts: &mut Vec<Counts>, trial: usize, seen: Option<Seen>| {
            let Some(seen) = seen else { return };
            let (place, against) = match (seen, classes) {
                (Seen::Number(value), Classes::Limits(limits)) => {
                    let place = limits.place(value);
                    ends.start |= place == 0;
                    ends.end |= place == last;
                    (place, Against::Number(value))
                }
                (Seen::Number(value), Classes::Fixed(_)) => (0, Against::Number(value)),
                (Seen::Fixed(place, against), _) => (place, against),
            };
            let trial = if by_trial { 0 } else { trial };
            counts[trial].add(place, weight, against, shape.target);
        };
        for trial in 0..trials {
            if shape.differences {
                add(&mut row.shown, trial, shape.difference(unit, trial, trials));
            } else {
                add(&mut row.shown, trial, shape.seen(unit.shown, trial, trials));
                add(&mut row.base, trial, shape.seen(unit.base, trial, trials));
            }
        }
        row.without_base += unit.without_base;
    }
}

fn finish(
    shape: &Shape,
    counts: &mut RowCounts,
    classes: &Classes,
    compared: bool,
    all_trials: usize,
) -> DistributionRow {
    let by_trial = shape.has(Dimension::Trial);
    counts
        .shown
        .iter_mut()
        .chain(&mut counts.base)
        .for_each(Counts::close);
    let statistics = Statistics { counts, by_trial };
    let units = counts.shown.iter().map(|row| row.units);
    let trials = if by_trial {
        usize::try_from(units.clone().sum::<u32>()).unwrap_or_default()
    } else {
        units.clone().filter(|units| *units > 0).count()
    };
    // The number of trials is not a mean.
    let divisor = if by_trial { trials.min(1) } else { trials };
    // The last classes of the changes have no order.
    let ordered = !(shape.differences && is_late(shape.metric, shape.unit));
    let shares = (0..classes.places()).map(|place| {
        let [share, base_share, difference] = statistics.sides(|row| row.places[place].1);
        let above = ordered.then(|| statistics.sides(|row| row.from[place]));
        let [at_or_above, base_at_or_above, difference_at_or_above] = above.unwrap_or_default();
        ClassShare {
            key: String::new(),
            units: mean(counts.shown.iter().map(|row| row.places[place].0), divisor),
            share,
            at_or_above,
            comparison: compared.then_some(ClassComparison {
                base_share,
                base_at_or_above,
                difference,
                difference_at_or_above,
            }),
        }
    });
    let target = shape.target.map(|target| {
        let [above, base_above, difference_above] = statistics.sides(|row| row.above);
        let [below, base_below, difference_below] = statistics.sides(|row| row.below);
        TargetShare {
            value: Cell::Value(Some(target)),
            beyond: shape.metric.better.map(|better| match better {
                Better::Lower => "above",
                Better::Higher => "below",
            }),
            above,
            below,
            comparison: compared.then_some(TargetComparison {
                base_above,
                base_below,
                difference_above,
                difference_below,
            }),
        }
    });
    let without_base = Decimal::from(counts.without_base).checked_div(all_trials.into());
    DistributionRow {
        by: BTreeMap::new(),
        trials,
        units: mean(units, divisor),
        left_out_weeks: if shape.has(Dimension::Week) {
            counts.left_out.len()
        } else {
            0
        },
        left_out_months: shape.metric.choice.map(|_| {
            if shape.has(Dimension::Month) {
                counts.left_out.len()
            } else {
                0
            }
        }),
        units_without_base: shape
            .differences
            .then(|| Cell::Value(Some(round_stored(without_base.unwrap_or_default())))),
        classes: shares.collect(),
        target,
    }
}

// ---- The answer ----

/// Reads the distribution of a metric of a completed run.
///
/// # Errors
///
/// Returns [an unknown run](Error::is_unknown_run),
/// [a run without results](Error::is_run_without_results),
/// [a request that is not possible](Error::is_invalid_metric_request) with
/// [every fault](Error::metric_faults), or a database failure.
pub async fn read_distribution(
    pool: &PgPool,
    run: Uuid,
    request: &DistributionRequest,
) -> Result<DistributionAnswer, Error> {
    // All reads must see the same state of the catalog.
    let mut tx = pool.begin_with(READ_ONLY).await?;
    let record = read_record(&mut tx, run).await?;
    if record.status != RunStatus::Completed {
        return Err(crate::error::run_without_results(run, record.status));
    }
    let tables = recorded(&mut tx, run).await?;
    let sizes = Sizes {
        policies: record.policy_names().len(),
        conditions: conditions(&record.settings).len(),
    };
    let checked = check_request(request, tables, sizes);
    let checked = checked.map_err(crate::error::invalid_metric_request)?;
    let answer = answer(&mut tx, &record, tables, checked).await?;
    tx.commit().await?;
    Ok(answer)
}

fn check_group_count(groups: usize) -> Result<(), Error> {
    if groups <= MAX_GROUPS {
        return Ok(());
    }
    Err(too_many_rows(format!(
        "The answer has more than {MAX_GROUPS} groups. Select fewer policies or items."
    )))
}

async fn answer(
    db: &mut PgConnection,
    run: &RunRecord,
    tables: Recorded,
    checked: Checked,
) -> Result<DistributionAnswer, Error> {
    let Checked {
        query,
        unit,
        form,
        classes: most,
        limits,
        target,
    } = checked;
    let metric = query.metrics[0];
    let counted = unit.iter().filter(|row| **row != Dimension::Trial).count();
    let by = query.by[..query.by.len() - counted].to_vec();
    let retained = if is_late(metric, unit) || limits.is_some() {
        super::read::Retained::FixedLimits
    } else {
        super::read::Retained::AutomaticLimits
    };
    let prepared = prepare(db, run, tables, query, retained).await?;
    let mut plan = prepared.plan.clone();
    plan.order_groups(db, run.id).await?;
    let plan = Arc::new(plan);
    let shape = Arc::new(Shape {
        metric,
        unit,
        by: by.clone(),
        calendar: plan.calendar.clone(),
        differences: form == Some(DistributionForm::Differences),
        target,
    });
    let rule = Rule {
        classes: most,
        whole: metric.is_whole(unit),
        differences: shape.differences,
        all_values: unit == [Dimension::Trial],
    };
    let sides = |plan: &Arc<Plan>| {
        // Both metrics of a request come from the lines, so there is always one table.
        Sides::new(&prepared, Arc::clone(plan))
            .unwrap_or_else(|| unreachable!("a distribution reads one table"))
    };
    let mut classes = if is_late(metric, unit) {
        Classes::Fixed(if shape.differences {
            fixed(LATE_CHANGES)
        } else {
            late_classes()
        })
    } else if let Some(limits) = limits {
        Classes::Limits(limits)
    } else {
        // The limits come from all policies, so they do not move if a user hides one.
        let mut wide = (*plan).clone();
        wide.cases.clone_from(&prepared.every);
        wide.trials = (0..wide.all_trials).collect();
        if !shape.differences {
            wide.query.base = None;
        }
        let bases = wide.cases.iter().filter_map(|case| wide.base_of(*case));
        let missing = bases.filter(|base| !wide.cases.contains(base)).collect();
        wide.without_results = missing;
        wide.order_groups(db, run.id).await?;
        let wide = Arc::new(wide);
        let mut sides = sides(&wide);
        let mut pool = Vec::new();
        // The shown cases come first, so an answer with too many groups ends early.
        let mut cases = wide.cases_by_base();
        cases.sort_by_key(|case| !plan.cases.contains(case));
        let mut groups = BTreeSet::new();
        for case in cases {
            let (shown, base) = sides.read(db, run.id, case).await?;
            let shape = Arc::clone(&shape);
            let trials = wide.trials.len();
            // With hidden trials only the second pass knows which groups are shown.
            let is_shown = plan.trials.len() == trials && plan.cases.contains(&case);
            (pool, groups) = blocking(move || {
                let units = shape.units(case, &shown, base.as_deref());
                if is_shown {
                    for u in &units {
                        groups.insert(u.row);
                        if groups.len() > MAX_GROUPS {
                            break;
                        }
                    }
                }
                if groups.len() > MAX_GROUPS {
                    return Ok::<_, Error>((pool, groups));
                }
                check_pool(metric, pool.len(), units.len(), trials)?;
                for unit in units {
                    let trials_of_unit = 0..unit.weight.map_or(0, |_| trials);
                    pool.extend(trials_of_unit.filter_map(|trial| {
                        let seen = if shape.differences {
                            shape.difference(&unit, trial, trials)
                        } else {
                            shape.seen(unit.shown, trial, trials)
                        };
                        match seen? {
                            Seen::Number(value) => Some(value),
                            Seen::Fixed(..) => None,
                        }
                    }));
                }
                Ok((pool, groups))
            })
            .await??;
            check_group_count(groups.len())?;
        }
        Classes::Limits(blocking(move || ClassLimits::choose(pool, rule)).await?)
    };

    let mut found = Vec::new();
    let mut ends = Ends::default();
    let mut sides = sides(&plan);
    let shared = Arc::new(classes.clone());
    let mut counts = BTreeMap::<Group, RowCounts>::new();
    let compared = plan.query.base.is_some() && !shape.differences;
    let trials = plan.trials.len();
    for case in plan.cases_by_base() {
        let (shown, base) = sides.read(db, run.id, case).await?;
        let (shape, plan, classes) = (Arc::clone(&shape), Arc::clone(&plan), Arc::clone(&shared));
        if shape.has(Dimension::Policy) || shape.has(Dimension::Condition) {
            (counts, ends) = blocking(move || {
                let units = shape.units(case, &shown, base.as_deref());
                for u in &units {
                    let row = counts.entry(u.row).or_insert_with(|| {
                        count(&shape, &[], &classes, trials, compared, &mut ends)
                    });
                    accumulate(
                        &shape,
                        std::slice::from_ref(u),
                        &classes,
                        trials,
                        row,
                        &mut ends,
                    );
                    if counts.len() > MAX_GROUPS {
                        break;
                    }
                }
                (counts, ends)
            })
            .await?;
            check_group_count(counts.len())?;
            continue;
        }
        let work = move || rows(&shape, &plan, &classes, case, &shown, base.as_deref());
        let (rows, of_case) = blocking(work).await?;
        found.extend(rows);
        ends.start |= of_case.start;
        ends.end |= of_case.end;
        check_group_count(found.len())?;
    }
    found.extend(counts.into_iter().map(|(group, mut c)| RowShares {
        group,
        row: finish(&shape, &mut c, &classes, compared, trials),
    }));
    found.sort_by_key(|row| row.group);
    if let Classes::Limits(limits) = &mut classes {
        limits.open(ends.start, ends.end);
    }
    let (limits, described) = match &classes {
        Classes::Limits(limits) => (Some(limits.texts()), limits.classes(rule.whole)),
        Classes::Fixed(classes) => (None, classes.clone()),
    };
    let groups: Vec<_> = found.iter().map(|row| row.group).collect();
    let texts = describe(db, run, &plan, &prepared.bases, &by, &groups).await?;
    let rows = found.into_iter().map(|RowShares { group, mut row }| {
        let values = by.iter().zip(group);
        let values = values.map(|(dimension, n)| (dimension.key(), plan.value(*dimension, n)));
        row.by = values.collect();
        let places = std::mem::take(&mut row.classes);
        let shares = described.iter().filter_map(|(place, class)| {
            let mut share = places.get(*place)?.clone();
            share.key.clone_from(&class.key);
            Some(share)
        });
        row.classes = shares.collect();
        row
    });
    let rows = rows.collect();
    Ok(DistributionAnswer {
        base_unit: plan.axis_unit(),
        metric: AnswerMetric::clone(&texts.metrics[0]),
        count_by: keys(unit),
        form,
        base: texts.base,
        classes: described.into_iter().map(|row| row.1).collect(),
        limits,
        whole_numbers: rule.whole,
        dimensions: texts.dimensions,
        filters: texts.filters,
        failed: plan.failed.clone(),
        without_cost: lines_without_cost(db, run.id, &plan).await?,
        rows,
    })
}

fn check_pool(
    metric: &Metric,
    retained: usize,
    members: usize,
    trials: usize,
) -> Result<(), Error> {
    // Automatic limits keep earlier cases, including hidden ones.
    if metric.release_metric()
        || metric.trial_supply()
        || metric.received()
        || metric.key == "plan_changes"
        || metric.order_activity()
        || metric.key == "late_reasons"
        || metric.purchase_detail()
        || metric.choice.is_some()
            && metric.is_sum()
            && metric.dimensions().contains(&Dimension::Line)
    {
        let total = retained.saturating_add(members.saturating_mul(trials));
        super::read::check_count(total, 1, sim_core::charts::MAX_LINE_VALUES)?;
    }
    Ok(())
}

#[test]
fn automatic_limits_count_hidden_overdue_percentages() -> Result<(), &'static str> {
    let metric = super::measures()
        .find(|m| m.key == OPEN_LATE_LINES)
        .ok_or("metric")?;
    let pct = super::units::options(metric)
        .find(|m| m.choice == Some("orders_pct"))
        .ok_or("unit")?;
    assert!(check_pool(pct, 2_000_000, 400_000, 5).is_ok());
    assert!(check_pool(pct, 4_000_000, 400_000, 5).is_err());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{MetricFilters, Uuid, calendar};

    #[sqlx::test(migrations = false)]
    async fn days_without_recordings_use_first_midnight(
        mut db: sqlx::pool::PoolConnection<sqlx::Postgres>,
    ) -> anyhow::Result<()> {
        sqlx::raw_sql(r#"CREATE TEMP TABLE sim_daily(sim_run_id uuid, day date, seconds integer);
            CREATE TEMP TABLE sim_run AS SELECT
                '00000000-0000-0000-0000-000000000000'::uuid id,
                '{"start_date":"2024-11-02","days":2,"timezone":"America/Havana"}'::jsonb settings"#)
            .execute(&mut *db).await?;
        let days = async |db: &mut sqlx::PgConnection| {
            let result = calendar(db, Uuid::nil(), &MetricFilters::default()).await?;
            Ok::<_, sqlx::Error>(result.days.into_values().collect::<Vec<_>>())
        };
        // Saturday has 24 hours. Both midnight hours belong to Sunday, so it has 25.
        assert_eq!(days(&mut db).await?, [24 * 3600, 25 * 3600]);
        sqlx::query(r#"UPDATE sim_run SET settings = '{"start_date":"1919-03-31","days":1,"timezone":"America/Toronto"}'::jsonb"#).execute(&mut *db).await?;
        assert_eq!(days(&mut db).await?, [84600]);
        sqlx::query("UPDATE sim_run SET settings = settings || jsonb_build_object('timezone', 'America/Havana')").execute(&mut *db).await?;
        // Sunday includes both midnights with or without a warm-up.
        for (start, warm_up, hours) in [("2024-11-02", 1, 25), ("2024-11-03", 0, 25)] {
            sqlx::query(
                "UPDATE sim_run SET settings = settings || jsonb_build_object(
                'start_date', $1::text, 'warm_up_days', $2::int, 'days', 1)",
            )
            .bind(start)
            .bind(warm_up)
            .execute(&mut *db)
            .await?;
            assert_eq!(days(&mut db).await?, [hours * 3600]);
        }
        // Casey repeats three hours after the first midnight.
        sqlx::query(r#"UPDATE sim_run SET settings = '{"start_date":"2010-03-04","days":2,"timezone":"Antarctica/Casey"}'::jsonb"#).execute(&mut *db).await?;
        assert_eq!(days(&mut db).await?, [24 * 3600, 27 * 3600]);
        // The two stored days span three dates. Apia skipped Friday.
        sqlx::raw_sql(r#"UPDATE sim_run SET settings = '{"start_date":"2011-12-29","days":3,"timezone":"Pacific/Apia"}'::jsonb;
            INSERT INTO sim_daily SELECT id, d, 86400 FROM sim_run CROSS JOIN (VALUES (date '2011-12-29'), (date '2011-12-31')) v(d)"#).execute(&mut *db).await?;
        assert_eq!(days(&mut db).await?, [86400, 0, 86400]);
        Ok(())
    }
}
