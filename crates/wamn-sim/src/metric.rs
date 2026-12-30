//! Metrics of a stored run: one registry and the check of a request.
//!
//! [METRICS] preserves the original list. [list_units] includes all choices.
//! Select a unit for trial supply costs. Original requests keep pooled means.
//! Zero plan quantities keep the saved unit. Only selected trials supply groups in the answer.
//! Automatic class limits use hidden trials too. Overdue percentages give each day one vote.
//! The distance to the best policy requires compatible historical units across policies.
//! Plan changes use the date of the comparison. Supply costs use arrival or completion.
//! The list and the read of the
//! interface follow from it. For each group of an answer, the read first
//! calculates one value for each trial and then the statistics over the
//! trials. So it never calculates a statistic from another statistic.

mod best;
pub(crate) mod compare;
mod distribution;
mod read;
mod units;
pub use units::{ListedUnit, UnavailableCase, UnitHeader, measures};

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{Map, Value};
use sim_core::result::{TrialValues, WorkCenterHours};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub use best::{BestPolicies, BestPolicy, LargestDistance};
pub use distribution::{
    ClassComparison, ClassLimits, ClassShare, DEFAULT_CLASSES, DEFAULT_TRIAL_CLASSES,
    DistributionAnswer, DistributionClass, DistributionForm, DistributionRequest, DistributionRow,
    MAX_CLASSES, MAX_GROUP_DIMENSIONS, MAX_GROUPS, MIN_CLASSES, Share, TargetComparison,
    TargetShare, read_distribution,
};
pub use read::{
    AnswerBase, AnswerDimension, AnswerMetric, BaseUnit, CaseSide, Cell, FailedCase, KeyValue,
    LinesWithoutCost, Member, MetricAnswer, MetricRow, MetricValues, NumberLabel, RowComparison,
};

use compare::Part;

use crate::store::{READ_ONLY, record as read_record};
use crate::{Error, RunStatus, record};

/// Most metrics of one request.
pub const MAX_METRICS: usize = 4;
/// Most dimensions of one request.
pub const MAX_DIMENSIONS: usize = 7;
const LEGACY_DIMENSIONS: usize = 3;
/// Most rows of one page.
pub const MAX_METRIC_LIMIT: u32 = 10_000;
/// Rows of a page without a limit.
pub const DEFAULT_METRIC_LIMIT: u32 = 1_000;

/// A value that can separate the rows of an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dimension {
    /// The number of a policy.
    Policy,
    /// The number of a condition, one entry of the world outside of a policy.
    Condition,
    /// The number of a trial.
    Trial,
    /// A calendar day or the need date.
    Day,
    /// The Monday of the calendar week.
    Week,
    /// The first day of the calendar month.
    Month,
    /// An item.
    Item,
    /// Source classification at this site.
    ItemType,
    /// Historical unit ID. Used only as a filter.
    BaseUnit,
    /// A site.
    Site,
    /// A customer.
    Customer,
    /// A sales order.
    Order,
    /// A sales line.
    Line,
    /// A work center.
    WorkCenter,
    /// A class of days late.
    LateClass,
    /// A booked reason for late days.
    Reason,
    /// A make, buy or transfer order.
    OrderType,
    /// A vendor.
    Vendor,
}

impl Dimension {
    /// Class keys for order activity and late bookings.
    #[must_use]
    pub fn activity_classes(self) -> &'static [&'static str] {
        match self {
            Self::Reason => &[
                "late_delivery",
                "late_transfer",
                "station_wait",
                "stop",
                "slow_work",
                "no_free_hours",
                "started_too_late",
            ],
            Self::OrderType => &["make", "buy", "transfer"],
            _ => &[],
        }
    }

    /// All dimensions in the order of the list.
    pub const ALL: [Self; 18] = [
        Self::Policy,
        Self::Condition,
        Self::Trial,
        Self::Day,
        Self::Week,
        Self::Month,
        Self::Item,
        Self::ItemType,
        Self::BaseUnit,
        Self::Site,
        Self::Customer,
        Self::Order,
        Self::Line,
        Self::WorkCenter,
        Self::LateClass,
        Self::Reason,
        Self::OrderType,
        Self::Vendor,
    ];

    /// Returns the key in requests and answers.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Policy => "policy",
            Self::Condition => "condition",
            Self::Trial => "trial",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::ItemType => "item_type",
            Self::BaseUnit => "base_unit",
            Self::Item => "item",
            Self::Site => "site",
            Self::Customer => "customer",
            Self::Order => "order",
            Self::Line => "line",
            Self::WorkCenter => "work_center",
            Self::LateClass => "late_class",
            Self::Reason => "reason",
            Self::OrderType => "order_type",
            Self::Vendor => "vendor",
        }
    }

    /// Returns the text for a user.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Policy => "Policy",
            Self::Condition => "Condition",
            Self::Trial => "Trial",
            Self::Day => "Day",
            Self::Week => "Week",
            Self::Month => "Month",
            Self::ItemType => "Item type",
            Self::BaseUnit => "Base unit",
            Self::Item => "Item",
            Self::Site => "Site",
            Self::Customer => "Customer",
            Self::Order => "Sales order",
            Self::Line => "Sales line",
            Self::WorkCenter => "Work center",
            Self::LateClass => "Days late",
            Self::Reason => "Reason",
            Self::OrderType => "Order type",
            Self::Vendor => "Vendor",
        }
    }

    /// Returns the type of its values.
    #[must_use]
    pub const fn value_type(self) -> DimensionType {
        match self {
            Self::Policy | Self::Condition | Self::Trial => DimensionType::Number,
            Self::Day | Self::Week | Self::Month => DimensionType::Date,
            Self::Reason | Self::OrderType | Self::LateClass | Self::ItemType => {
                DimensionType::Class
            }
            _ => DimensionType::Id,
        }
    }

    /// Returns the names of its filters. The second and third one of a date are its limits.
    #[must_use]
    pub const fn filters(self) -> &'static [&'static str] {
        match self {
            Self::Policy => &["policy"],
            Self::Condition => &["condition"],
            Self::Trial => &["trial"],
            Self::Day => &["day", "day_from", "day_to"],
            Self::Week => &["week", "week_from", "week_to"],
            Self::Month => &["month", "month_from", "month_to"],
            Self::ItemType => &["item_type"],
            Self::BaseUnit => &["base_unit"],
            Self::Item => &["item"],
            Self::Site => &["site"],
            Self::Customer => &["customer"],
            Self::Order => &["order"],
            Self::Line => &["line"],
            Self::WorkCenter => &["work_center"],
            Self::LateClass => &["late_class"],
            Self::Reason => &["reason"],
            Self::OrderType => &["order_type"],
            Self::Vendor => &["vendor"],
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|row| row.key() == key)
    }
}

/// The type of the values of a dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DimensionType {
    /// A whole number from 1.
    Number,
    /// A date.
    Date,
    /// The ID of a record.
    Id,
    /// One of a few fixed keys.
    Class,
}

/// A class of days late.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LateClass {
    /// Shipped by the end of the need date.
    OnTime,
    /// 1 day late.
    One,
    /// 2 or 3 days late.
    UpTo3,
    /// 4 to 7 days late.
    UpTo7,
    /// 8 to 14 days late.
    UpTo14,
    /// 15 to 30 days late.
    UpTo30,
    /// More than 30 days late.
    Over30,
    /// Not shipped at the end of the last extra day.
    NotShipped,
}

impl LateClass {
    /// All classes from early to late.
    pub const ALL: [Self; 8] = [
        Self::OnTime,
        Self::One,
        Self::UpTo3,
        Self::UpTo7,
        Self::UpTo14,
        Self::UpTo30,
        Self::Over30,
        Self::NotShipped,
    ];

    /// Returns the key in requests and answers.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::OnTime => "0",
            Self::One => "1",
            Self::UpTo3 => "2-3",
            Self::UpTo7 => "4-7",
            Self::UpTo14 => "8-14",
            Self::UpTo30 => "15-30",
            Self::Over30 => "over_30",
            Self::NotShipped => "not_shipped",
        }
    }

    /// Returns the text for a user.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::OnTime => "On time",
            Self::One => "1 day",
            Self::UpTo3 => "2 to 3 days",
            Self::UpTo7 => "4 to 7 days",
            Self::UpTo14 => "8 to 14 days",
            Self::UpTo30 => "15 to 30 days",
            Self::Over30 => "More than 30 days",
            Self::NotShipped => "Not shipped",
        }
    }

    /// Reads a class from its key.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|class| class.key() == key)
    }

    // The days late of a shipped line.
    fn of_days(days: u32) -> Self {
        match days {
            0 => Self::OnTime,
            1 => Self::One,
            2..=3 => Self::UpTo3,
            4..=7 => Self::UpTo7,
            8..=14 => Self::UpTo14,
            15..=30 => Self::UpTo30,
            _ => Self::Over30,
        }
    }
}

/// A statistic over the trials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricStatistic {
    /// The mean, rounded to six places.
    Mean,
    /// The lowest value.
    Min,
    /// The value at 10 percent by nearest rank.
    P10,
    /// The value at 25 percent by nearest rank.
    P25,
    /// The value at 50 percent by nearest rank.
    P50,
    /// The value at 75 percent by nearest rank.
    P75,
    /// The value at 90 percent by nearest rank.
    P90,
    /// The highest value.
    Max,
    /// The sum.
    Sum,
    /// The number of trials with a value.
    Count,
    /// The low end of the 95 percent range of the mean.
    MeanLow,
    /// The high end of the 95 percent range of the mean.
    MeanHigh,
    /// The distance of the mean to the best mean of the selected policies.
    DistanceToBest,
}

impl MetricStatistic {
    /// All statistics in the order of the list.
    pub const ALL: [Self; 13] = [
        Self::Mean,
        Self::Min,
        Self::P10,
        Self::P25,
        Self::P50,
        Self::P75,
        Self::P90,
        Self::Max,
        Self::Sum,
        Self::Count,
        Self::MeanLow,
        Self::MeanHigh,
        Self::DistanceToBest,
    ];

    /// Returns the key in requests and answers.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Mean => "mean",
            Self::Min => "min",
            Self::P10 => "p10",
            Self::P25 => "p25",
            Self::P50 => "p50",
            Self::P75 => "p75",
            Self::P90 => "p90",
            Self::Max => "max",
            Self::Sum => "sum",
            Self::Count => "count",
            Self::MeanLow => "mean_low",
            Self::MeanHigh => "mean_high",
            Self::DistanceToBest => "distance_to_best",
        }
    }

    /// Returns the text for a user.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Mean => "Mean",
            Self::Min => "Lowest value",
            Self::P10 => "10 percent",
            Self::P25 => "25 percent",
            Self::P50 => "50 percent",
            Self::P75 => "75 percent",
            Self::P90 => "90 percent",
            Self::Max => "Highest value",
            Self::Sum => "Sum over the trials",
            Self::Count => "Trials with a value",
            Self::MeanLow => "Range of the mean, low end",
            Self::MeanHigh => "Range of the mean, high end",
            Self::DistanceToBest => "Distance to the best policy",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|row| row.key() == key)
    }
}

/// The unit of a metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricUnit {
    /// The one currency of the catalog.
    Money,
    /// Catalog currency per base unit.
    MoneyPerUnit,
    /// Money times calendar days.
    MoneyDays,
    /// Calendar days.
    Days,
    /// Decimal hours.
    Hours,
    /// Percent, where 100 is the whole.
    Percent,
    /// The difference of two percent values. No metric has it.
    PercentPoints,
    /// A number of records.
    Count,
    /// The base unit of the item.
    ItemUnit,
    /// Average number of waiting jobs.
    Jobs,
}

impl MetricUnit {
    /// Returns the unit of the difference of two values.
    #[must_use]
    pub const fn of_difference(self) -> Self {
        match self {
            // From 80 to 90 percent are 10 points and not 10 percent.
            Self::Percent => Self::PercentPoints,
            other => other,
        }
    }
}

/// How a request compares a row with its base.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DifferenceType {
    /// First the difference of each trial, then the statistics of these differences.
    #[default]
    ByTrial,
    /// First the statistics of both sides, then their difference.
    OfStatistics,
}

impl DifferenceType {
    /// Both types in the order of the list.
    pub const ALL: [Self; 2] = [Self::ByTrial, Self::OfStatistics];

    /// Returns the key in requests and answers.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::ByTrial => "by_trial",
            Self::OfStatistics => "of_statistics",
        }
    }

    /// Returns the text for a user.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ByTrial => "Difference in each trial",
            Self::OfStatistics => "Difference of the two values",
        }
    }

    /// Reads a type from its key.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|row| row.key() == key)
    }
}

/// The direction in which a metric is better.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Better {
    /// A lower value is better.
    Lower,
    /// A higher value is better.
    Higher,
}

/// The date used to group a metric by day, week or month.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DateBasis {
    /// The day of the new plan.
    PlanDate,
    /// Arrival for purchases and transfers or completion for jobs.
    SupplyDate,
    /// The day of the simulation.
    CalendarDay,
    /// The date on which the customer needs the goods.
    NeedDate,
    /// The day goods shipped.
    ShipmentDate,
    /// The day a job ended.
    CompletionDate,
    /// The day an order was placed.
    OrderDate,
    /// The first promised receipt date.
    ReceiptDate,
    /// The day goods arrived.
    ArrivalDate,
    /// The day units were lost.
    LossDate,
}

/// Value columns of `sim_daily`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DayColumn {
    Purchased,
    Assembly,
    Finished,
    Stock,
    Wip,
    Transit,
    Processing,
    OpenLateLines,
}

/// The completed jobs of one group in one trial.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct JobCosts {
    output: Decimal,
    at_standard: Decimal,
    scrap: Decimal,
}

impl JobCosts {
    fn difference(&self) -> Option<Decimal> {
        self.at_standard.checked_sub(self.output)
    }
}

/// Production of some work centers on some days in one trial.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RunTime {
    open: Decimal,
    setup: Decimal,
    stop: Decimal,
    /// Seconds without random run times, for all units that the operations worked on.
    standard: Decimal,
    /// Real seconds.
    real: Decimal,
}

/// The supplied units of some items in all trials of a case.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SupplyCost {
    /// The units at estimated cost.
    estimated: Decimal,
    /// The five differences that belong to the supply itself.
    difference: Decimal,
}

/// Results of the sales lines of one group in one trial.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Tally {
    due: u32,
    on_time: u32,
    late: u32,
    /// Sum of the days late.
    late_days: u32,
    most_late: u32,
    most_past: u32,
    /// Sum of the days late and of the days past the need date of open lines.
    past_days: u32,
    /// The lines with an estimated cost.
    values: LineValues,
    /// Whether a sum is too large for a decimal number.
    too_large: bool,
}

/// Values of the sales lines with an estimated cost of one group in one trial.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LineValues {
    lines: u32,
    due: Decimal,
    on_time: Decimal,
    not_shipped: Decimal,
    /// Sum of the value of each line times its days past the need date.
    late_days: Decimal,
}

impl LineValues {
    fn add(self, value: Decimal, days: u32, shipped: bool) -> Option<Self> {
        let when = |chosen: bool| if chosen { value } else { Decimal::ZERO };
        let late_days = value.checked_mul(days.into())?;
        Some(Self {
            lines: self.lines + 1,
            due: self.due.checked_add(value)?,
            on_time: self.on_time.checked_add(when(shipped && days == 0))?,
            not_shipped: self.not_shipped.checked_add(when(!shipped))?,
            late_days: self.late_days.checked_add(late_days)?,
        })
    }
}

impl Tally {
    /// Reads a value of the lines with an estimated cost. Without such a line it is unknown.
    fn valued(&self, read: fn(&LineValues) -> Option<Decimal>) -> Option<Decimal> {
        let known = !self.too_large && (self.values.lines > 0 || self.due == 0);
        known.then(|| read(&self.values)).flatten()
    }
}

/// The purchases from some vendors in one trial.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Purchases {
    highest: Option<Decimal>,
    orders: Decimal,
    deliveries: Decimal,
    on_time: Decimal,
    /// Sum of the days late.
    late_days: Decimal,
    value: Decimal,
    price_difference: Decimal,
    stock_value: Decimal,
    sold_items: Decimal,
}

type OfTrial = fn(&TrialValues) -> Option<Decimal>;

/// The place of the values of a metric.
#[derive(Debug, Clone, Copy)]
enum Source {
    Activity,
    Sales,
    Weekly,
    Shipments,
    /// A column of `sim_result`.
    Trial(OfTrial),
    /// The sum of columns of `sim_daily`. Without days, a column of `sim_result` has the average.
    /// Only the stock value also comes from `sim_site_daily`.
    Days(Option<OfTrial>, &'static [DayColumn]),
    /// Sums over the days of `sim_site_daily`. Without days, `sim_result` has the total.
    Jobs(OfTrial, fn(&JobCosts) -> Option<Decimal>),
    /// `sim_line_result`. Without lines, a column of `sim_result` has the same value.
    Lines(Option<OfTrial>, fn(&Tally) -> Option<Decimal>),
    /// The work centers of `sim_result`, or with a date those of `sim_center_daily`. Without
    /// both, a column of `sim_result` can have the total.
    Centers(Option<OfTrial>, fn(&WorkCenterHours) -> Option<Decimal>),
    /// `sim_center_daily`, also without a date.
    RunTimes(fn(&RunTime) -> Option<Decimal>),
    /// `sim_item_daily`, as units or as value. An old run has `sim_item_stock` in its place.
    Items {
        value: bool,
    },
    /// `sim_item_cost`, which has only sums over all trials.
    Supply(fn(&SupplyCost) -> Option<Decimal>),
    /// `sim_vendor_result`.
    Vendors(fn(&Purchases) -> Option<Decimal>),
}

/// One metric that a user can read.
#[derive(Debug, Clone, Copy)]
pub struct Metric {
    /// The key in requests and answers.
    pub key: &'static str,
    /// The text for a user.
    pub label: &'static str,
    /// The unit of its values.
    pub unit: MetricUnit,
    /// What a value means.
    pub description: &'static str,
    /// The better direction. Absent if it depends on the view.
    pub better: Option<Better>,
    source: Source,
    choice: Option<&'static str>,
}

const TRIALS: &[Dimension] = &[Dimension::Policy, Dimension::Condition, Dimension::Trial];
const DAYS: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Trial,
    Dimension::Day,
    Dimension::Week,
    Dimension::Month,
];
const SITE_DAYS: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Trial,
    Dimension::Day,
    Dimension::Week,
    Dimension::Month,
    Dimension::Site,
];
const LINES: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Trial,
    Dimension::Day,
    Dimension::Week,
    Dimension::Month,
    Dimension::Item,
    Dimension::Site,
    Dimension::Customer,
    Dimension::Order,
    Dimension::Line,
];
const CLASSES: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Trial,
    Dimension::Day,
    Dimension::Week,
    Dimension::Month,
    Dimension::Item,
    Dimension::Site,
    Dimension::Customer,
    Dimension::Order,
    Dimension::Line,
    Dimension::LateClass,
];
const CENTERS: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Trial,
    Dimension::Day,
    Dimension::Week,
    Dimension::Month,
    Dimension::WorkCenter,
];
/// The dimensions of hours without days, as in an old run.
const CENTERS_ONLY: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Trial,
    Dimension::WorkCenter,
];
const STOCK: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Trial,
    Dimension::Day,
    Dimension::Week,
    Dimension::Month,
    Dimension::Item,
    Dimension::Site,
    Dimension::ItemType,
];
const ITEMS: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Trial,
    Dimension::Day,
    Dimension::Week,
    Dimension::Month,
    Dimension::Item,
    Dimension::Site,
];
/// The dimensions of the weekly stock of an old run.
const ITEM_WEEKS: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Trial,
    Dimension::Week,
    Dimension::Item,
    Dimension::Site,
];

const SUPPLY: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Item,
    Dimension::Site,
];

const VENDORS: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Trial,
    Dimension::Vendor,
];

const ONLY_MEAN: &[MetricStatistic] = &[MetricStatistic::Mean];
const NO_SUM: &[MetricStatistic] = &[
    MetricStatistic::Mean,
    MetricStatistic::Min,
    MetricStatistic::P10,
    MetricStatistic::P25,
    MetricStatistic::P50,
    MetricStatistic::P75,
    MetricStatistic::P90,
    MetricStatistic::Max,
    MetricStatistic::Count,
];

/// The statistics that only the total of a policy has.
const TOTAL_STATISTICS: &[MetricStatistic] = &[
    MetricStatistic::MeanLow,
    MetricStatistic::MeanHigh,
    MetricStatistic::DistanceToBest,
];
const ALL_OF_ROWS: &[MetricStatistic] = &[
    MetricStatistic::Mean,
    MetricStatistic::Min,
    MetricStatistic::P10,
    MetricStatistic::P25,
    MetricStatistic::P50,
    MetricStatistic::P75,
    MetricStatistic::P90,
    MetricStatistic::Max,
    MetricStatistic::Sum,
    MetricStatistic::Count,
];

const SECONDS_PER_HOUR: Decimal = Decimal::from_parts(3600, 0, 0, false, 0);

/// The key of the only average over time that a run stores by site.
const STOCK_VALUE: &str = "stock_value";
/// The key of the metric that also counts lines by class of days late.
const LINES_DUE: &str = "lines_due";
/// The keys of the metrics that count a shared station for each of its work centers.
const STOP_HOURS: &str = "stop_hours";
const STOP_OPEN_HOURS: &str = "stop_open_hours";
/// The metric whose values of two vendors have no sum.
const VENDOR_SOLD_ITEMS: &str = "vendor_sold_items";
/// The percent of the value of the sales lines.
const VALUE_ON_TIME: &str = "value_on_time_pct";
const LATE_VALUE_DAYS: &str = "late_value_days";
/// The two results of a line for its class of days late.
const DAYS_PAST_NEED: &str = "days_past_need";
const NOT_SHIPPED: &str = "lines_not_shipped";
const OPEN_LATE_LINES: &str = "open_late_lines";

const WEEKS_ONLY: &str = "This run saved weeks only. A week can cross a month.";

impl Metric {
    fn weeks_only(&self, tables: Recorded) -> bool {
        (self.weekly() || self.key == STOP_OPEN_HOURS) && !tables.center_days
            || self.recorded(tables) == ITEM_WEEKS
    }

    /// Returns every dimension that a complete run can answer.
    #[must_use]
    pub fn dimensions(&self) -> &'static [Dimension] {
        if self.key == "late_reasons" {
            return &[
                Dimension::Policy,
                Dimension::Condition,
                Dimension::Trial,
                Dimension::Day,
                Dimension::Week,
                Dimension::Month,
                Dimension::Item,
                Dimension::Site,
                Dimension::Customer,
                Dimension::Order,
                Dimension::Line,
                Dimension::Reason,
            ];
        }
        if self.key == "plan_changes" {
            return STOCK;
        }
        if self.received() {
            return SITE_DAYS;
        }
        if self.order_activity() || self.trial_supply() {
            return &[
                Dimension::Policy,
                Dimension::Condition,
                Dimension::Trial,
                Dimension::Day,
                Dimension::Week,
                Dimension::Month,
                Dimension::Item,
                Dimension::Site,
                Dimension::OrderType,
                Dimension::ItemType,
            ];
        }
        if self.station_detail() {
            return CENTERS;
        }
        if self.purchase_detail() {
            return &[
                Dimension::Policy,
                Dimension::Condition,
                Dimension::Trial,
                Dimension::Day,
                Dimension::Week,
                Dimension::Month,
                Dimension::Vendor,
            ];
        }
        if self.cost_detail() {
            return SITE_DAYS;
        }
        if self.release_metric() {
            return LINES;
        }
        if self.stock() {
            return STOCK;
        }
        match self.source {
            Source::Activity => unreachable!("activity dimensions are defined by the measure"),
            Source::Weekly => units::WEEKLY,
            Source::Shipments => SITE_DAYS,
            Source::Trial(_) => TRIALS,
            Source::Days(..) if self.key == STOCK_VALUE => SITE_DAYS,
            Source::Days(..) => DAYS,
            Source::Jobs(..) => SITE_DAYS,
            // Any other count of lines already selects some classes.
            Source::Lines(..) | Source::Sales if self.key == LINES_DUE => CLASSES,
            Source::Lines(..) | Source::Sales => LINES,
            Source::Centers(..) if self.key == STOP_OPEN_HOURS => CENTERS_ONLY,
            Source::Centers(..) | Source::RunTimes(_) => CENTERS,
            Source::Items { .. } => ITEMS,
            Source::Supply(_) => SUPPLY,
            Source::Vendors(_) => VENDORS,
        }
    }

    /// Returns the dimensions that need a place in the answer or exactly one value.
    ///
    /// A run with several conditions also needs one of them, because no answer
    /// mixes two conditions.
    #[must_use]
    pub fn required(&self, several_conditions: bool) -> Vec<Dimension> {
        let mut required = vec![Dimension::Policy];
        if several_conditions {
            required.push(Dimension::Condition);
        }
        if self.choice.is_none() && matches!(self.source, Source::Items { .. }) {
            required.push(Dimension::Item);
        }
        // Two vendors can share a sold item, so their numbers have no sum.
        if self.key == VENDOR_SOLD_ITEMS {
            required.push(Dimension::Vendor);
        }
        required
    }

    /// Returns the dimensions with values that have no exact sum.
    ///
    /// A filter with several values of such a dimension needs the dimension in
    /// the rows. The stops of two work centers can be those of one station.
    #[must_use]
    pub fn single_value(&self) -> &'static [Dimension] {
        if [STOP_HOURS, STOP_OPEN_HOURS].contains(&self.key) {
            &[Dimension::WorkCenter]
        } else {
            &[]
        }
    }

    /// Whether a group without any fact has zero and not an unknown value.
    fn is_sum(&self) -> bool {
        if self.trial_supply() || self.key == "plan_changes" || self.received() {
            return self.aggregation() == "sum";
        }
        if self.order_activity() || self.key == "late_reasons" {
            return !matches!(
                self.choice,
                Some("average_size" | "orders_pct" | "days_pct")
            );
        }
        if self.unit == MetricUnit::Percent {
            return false;
        }

        match self.source {
            // An old run does not have every column, and nobody knows its value.
            Source::Trial(_) | Source::Vendors(_) => false,
            _ if self.release_metric() => true,
            Source::Jobs(..) | Source::Supply(_) | Source::Shipments | Source::Sales => true,
            Source::Lines(..) => {
                self.choice == Some("total_days")
                    || matches!(
                        self.unit,
                        MetricUnit::Count | MetricUnit::Money | MetricUnit::MoneyDays
                    )
            }
            _ => self.unit == MetricUnit::Count,
        }
    }

    /// Whether the metric adds the costs of completed jobs.
    fn is_job_cost(&self) -> bool {
        matches!(self.source, Source::Jobs(..))
    }

    /// Whether a longer day has more weight in the metric.
    fn is_average_over_time(&self) -> bool {
        self.unit != MetricUnit::Percent
            && (self.key == OPEN_LATE_LINES
                || self.unit != MetricUnit::Count
                    && matches!(self.source, Source::Days(..) | Source::Items { .. }))
    }

    /// Whether to omit incomplete periods when counting weeks or months.
    fn is_sum_over_days(&self) -> bool {
        if self.order_activity()
            || self.key == "late_reasons"
            || self.purchase_detail()
            || self.cost_detail()
            || self.trial_supply()
            || self.received()
            || self.key == "plan_changes"
        {
            return self.aggregation() == "sum";
        }
        match self.source {
            Source::Sales => self.aggregation() == "sum",
            Source::Shipments => self.aggregation() == "sum",
            Source::Jobs(..) => self.is_sum(),
            Source::Lines(..) => self.is_sum(),
            Source::Centers(..) | Source::RunTimes(_) | Source::Weekly => {
                self.unit == MetricUnit::Hours || self.cost()
            }
            _ => false,
        }
    }

    /// Whether the metric needs the estimated cost of the sales lines.
    fn is_line_value(&self) -> bool {
        let by_value = matches!(self.unit, MetricUnit::Money | MetricUnit::MoneyDays);
        matches!(self.source, Source::Lines(..) | Source::Sales)
            && (by_value || self.key == VALUE_ON_TIME || self.choice == Some("value_pct"))
    }

    /// Returns the statistics over the trials. Only a number of lines has a sum.
    #[must_use]
    pub fn statistics(&self) -> &'static [MetricStatistic] {
        match self.source {
            Source::Lines(..) if self.unit == MetricUnit::Count => ALL_OF_ROWS,
            Source::Supply(_) => ONLY_MEAN,
            _ => NO_SUM,
        }
    }

    /// Returns the statistics that need rows only by policy and condition.
    ///
    /// In a ranking of many items, some differences look real by chance.
    #[must_use]
    pub fn total_statistics(&self) -> &'static [MetricStatistic] {
        let from = match self.source {
            // Such a metric has no values of single trials.
            Source::Supply(_) => 2,
            _ => 0,
        };
        let until = if self.better.is_some() { 3 } else { 2 };
        &TOTAL_STATISTICS[from..until]
    }

    /// Returns the possible types of a difference to a base.
    #[must_use]
    pub fn differences(&self) -> &'static [DifferenceType] {
        match self.source {
            Source::Supply(_) => &[DifferenceType::OfStatistics],
            _ => &DifferenceType::ALL,
        }
    }

    /// Returns the date used for calendar groups, if the metric has one.
    #[must_use]
    pub fn date_basis(&self) -> Option<DateBasis> {
        if self.key == "plan_changes" {
            return Some(DateBasis::PlanDate);
        }
        if self.trial_supply() {
            return Some(DateBasis::SupplyDate);
        }
        if self.received() {
            return Some(DateBasis::ArrivalDate);
        }
        if self.order_activity() {
            return Some(match (self.key, self.choice) {
                ("reduced_orders", _) | (_, Some("setup_hours" | "setup_cost")) => {
                    DateBasis::CalendarDay
                }
                _ => DateBasis::OrderDate,
            });
        }
        if self.purchase_detail() {
            return Some(match self.key {
                "vendor_orders" => DateBasis::OrderDate,
                "vendor_purchase_value" | "vendor_price_difference" => DateBasis::ArrivalDate,
                _ => DateBasis::ReceiptDate,
            });
        }
        if self.cost_detail() {
            return Some(if self.key == "scrapped_value" {
                DateBasis::LossDate
            } else {
                DateBasis::CompletionDate
            });
        }
        match self.source {
            Source::Centers(..) if self.key == STOP_OPEN_HOURS && self.choice.is_none() => None,
            Source::Jobs(..) if self.choice.is_some() => Some(DateBasis::CompletionDate),
            Source::Days(..)
            | Source::Jobs(..)
            | Source::Items { .. }
            | Source::Centers(..)
            | Source::RunTimes(_) => Some(DateBasis::CalendarDay),
            Source::Activity | Source::Lines(..) | Source::Sales => Some(DateBasis::NeedDate),
            Source::Weekly => Some(DateBasis::CalendarDay),
            Source::Shipments => Some(DateBasis::ShipmentDate),
            Source::Trial(_) | Source::Supply(_) | Source::Vendors(_) => None,
        }
    }

    /// Returns the dimensions that a run with these tables can answer.
    fn recorded(&self, tables: Recorded) -> &'static [Dimension] {
        if self.release_metric() {
            if tables.releases {
                return LINES;
            }
            return match (self.key, self.choice) {
                (OPEN_LATE_LINES, Some("lines")) if tables.days => DAYS,
                (OPEN_LATE_LINES, Some("lines_pct")) if tables.days && tables.lines => DAYS,
                ("shipped_goods", Some("value")) if tables.sites => SITE_DAYS,
                _ => &[],
            };
        }
        if self.choice.is_some() && !self.has_facts(tables) {
            return &[];
        }
        if self.trial_supply() || self.key == "plan_changes" {
            let dims = self.dimensions();
            return if tables.facts {
                dims
            } else {
                &dims[..dims.len() - 1]
            };
        }
        if self.received() {
            return if tables.supplies { SITE_DAYS } else { TRIALS };
        }
        if self.order_activity() {
            if !tables.orders {
                return TRIALS;
            }
            return if tables.facts {
                self.dimensions()
            } else {
                &self.dimensions()[..9]
            };
        }
        if self.station_detail() && tables.centers {
            return if tables.center_days {
                CENTERS
            } else if tables.waits || self.weekly() {
                units::WEEKLY
            } else {
                CENTERS_ONLY
            };
        }
        if self.purchase_detail() && !tables.purchase_days {
            return if self.choice == Some("highest_days") || !tables.vendors {
                &[]
            } else {
                VENDORS
            };
        }
        if self.cost_detail()
            && !(if self.key == "scrapped_value" {
                tables.scrap_days
            } else {
                tables.cost_days
            })
        {
            return TRIALS;
        }
        if self.stock_type().is_some() && self.choice.is_some() && !tables.items {
            if self.quantity() {
                return &[];
            }
            return if tables.days {
                DAYS
            } else if self.choice == Some("value") {
                TRIALS
            } else {
                &[]
            };
        }
        if self.stock() && tables.items {
            if tables.facts {
                return STOCK;
            }
            if self.stock_type().is_some() {
                return if tables.days {
                    DAYS
                } else if self.choice == Some("value") {
                    TRIALS
                } else {
                    &[]
                };
            }
            return ITEMS;
        }
        let (stored, total) = match self.source {
            Source::Activity => (tables.reasons, None),
            Source::Weekly => (tables.centers, None),
            Source::Shipments => (tables.sites, None),
            Source::Sales => (tables.lines, None),
            Source::Days(..) if self.key == STOCK_VALUE && self.choice.is_some() => {
                return if tables.items || tables.item_weeks && (tables.sites || tables.days) {
                    ITEMS
                } else if tables.item_weeks {
                    ITEM_WEEKS
                } else if tables.sites {
                    SITE_DAYS
                } else if tables.days {
                    DAYS
                } else {
                    TRIALS
                };
            }
            Source::Items { .. }
                if self.key == STOCK_VALUE && self.choice == Some("stock_pct") && !tables.items =>
            {
                return if tables.sites {
                    SITE_DAYS
                } else if tables.days {
                    DAYS
                } else {
                    TRIALS
                };
            }
            Source::Trial(_) | Source::Supply(_) => return self.dimensions(),
            Source::Centers(..) if self.key == STOP_OPEN_HOURS && !tables.waits => {
                return CENTERS_ONLY;
            }
            Source::Centers(..) if !tables.centers => return CENTERS_ONLY,
            Source::Centers(..) | Source::RunTimes(_) => (tables.centers, None),
            // A run records the sites only together with the days.
            Source::Days(..) if tables.days && !tables.sites => return DAYS,
            Source::Items { .. } if tables.item_weeks => return ITEM_WEEKS,
            Source::Days(total, _) => (tables.days, total),
            Source::Jobs(total, _) => (tables.sites, Some(total)),
            Source::Lines(total, _) => (tables.lines, total),
            Source::Items { .. } => (tables.items, None),
            Source::Vendors(_) => (
                tables.vendors || self.purchase_detail() && tables.purchase_days,
                None,
            ),
        };
        match (stored, total) {
            (true, _) => self.dimensions(),
            (false, Some(_)) => TRIALS,
            (false, None) => &[],
        }
    }

    /// Returns why a run without the table of this metric answers less.
    fn reason(&self, tables: Recorded) -> &'static str {
        if (self.trial_supply() && tables.supplies || self.key == "plan_changes" && tables.plans)
            && !tables.facts
        {
            return crate::facts::ITEMS;
        }
        if self.order_activity() {
            if !tables.orders {
                return crate::facts::ORDERS;
            }
            if self.choice == Some("orders_pct") && !tables.periods {
                return crate::facts::PERIODS;
            }
            if !tables.facts {
                return crate::facts::ITEMS;
            }
        }
        if self.release_metric() && !tables.releases {
            return crate::facts::RELEASES;
        }
        if self.cost() && !tables.rates {
            return crate::facts::RATES;
        }
        if let Some((_, reason)) = self.detail() {
            return reason;
        }
        if self.choice == Some("days_of_supply") && !tables.demand {
            return crate::facts::DEMAND;
        }
        if !tables.facts
            && (self.stock() && tables.items
                || self.quantity()
                    && (self.release_metric()
                        || tables.lines && matches!(self.source, Source::Sales)
                        || self.stock_type().is_some()))
        {
            return crate::facts::ITEMS;
        }
        match self.source {
            _ if self.key == STOCK_VALUE && self.choice.is_some() && !tables.items => {
                "This run has no complete daily stock by item."
            }
            _ if self.key == STOP_OPEN_HOURS && self.choice.is_some() && !tables.waits => {
                "This run has no weekly stops."
            }
            Source::Weekly => "This run did not save the weekly hours.",
            Source::Sales => "This run has no single sales lines.",
            Source::Shipments => "This run has no shipment values by site.",
            _ if self.choice.is_some() && !self.has_facts(tables) => {
                "This run did not save the values needed for this unit."
            }
            Source::Jobs(..) => "This run has no values by day and site.",
            Source::Days(..) if tables.days => "This run has no values by site.",
            Source::Items { .. } if tables.item_weeks => {
                "This old run has the stock of some items for each week and not for each day."
            }
            Source::Items { .. } => "This run has no stock history of items.",
            Source::Centers(..) | Source::RunTimes(_) => {
                "This run has no hours of work centers by day."
            }
            Source::Lines(..) => "This run has no single sales lines.",
            Source::Vendors(_) => "This run has no values of vendors.",
            _ => "This run has no values by day.",
        }
    }
}

const fn metric(
    key: &'static str,
    label: &'static str,
    unit: MetricUnit,
    better: Option<Better>,
    source: Source,
    description: &'static str,
) -> Metric {
    Metric {
        key,
        label,
        unit,
        description,
        better,
        source,
        choice: None,
    }
}

const LOWER: Option<Better> = Some(Better::Lower);

// The average over time of a value at standard cost.
const fn average(
    key: &'static str,
    label: &'static str,
    total: OfTrial,
    columns: &'static [DayColumn],
    description: &'static str,
) -> Metric {
    let source = Source::Days(Some(total), columns);
    metric(key, label, MetricUnit::Money, LOWER, source, description)
}

const fn trial_money(
    key: &'static str,
    label: &'static str,
    better: Option<Better>,
    read: OfTrial,
    description: &'static str,
) -> Metric {
    let source = Source::Trial(read);
    metric(key, label, MetricUnit::Money, better, source, description)
}

// A sum over the completed jobs.
const fn job_cost(
    key: &'static str,
    label: &'static str,
    better: Option<Better>,
    total: OfTrial,
    read: fn(&JobCosts) -> Option<Decimal>,
    description: &'static str,
) -> Metric {
    let source = Source::Jobs(total, read);
    metric(key, label, MetricUnit::Money, better, source, description)
}

// A cost of an item for the whole run.
const fn supply(
    key: &'static str,
    label: &'static str,
    better: Option<Better>,
    read: fn(&SupplyCost) -> Option<Decimal>,
    description: &'static str,
) -> Metric {
    let source = Source::Supply(read);
    metric(key, label, MetricUnit::Money, better, source, description)
}

const fn hours(
    key: &'static str,
    label: &'static str,
    better: Option<Better>,
    total: OfTrial,
    center: fn(&WorkCenterHours) -> Option<Decimal>,
    description: &'static str,
) -> Metric {
    let source = Source::Centers(Some(total), center);
    metric(key, label, MetricUnit::Hours, better, source, description)
}

const fn lines(
    key: &'static str,
    label: &'static str,
    better: Option<Better>,
    total: OfTrial,
    read: fn(&Tally) -> Option<Decimal>,
    description: &'static str,
) -> Metric {
    let source = Source::Lines(Some(total), read);
    metric(key, label, MetricUnit::Count, better, source, description)
}

const fn days_late(
    key: &'static str,
    label: &'static str,
    total: Option<OfTrial>,
    read: fn(&Tally) -> Option<Decimal>,
    description: &'static str,
) -> Metric {
    let source = Source::Lines(total, read);
    metric(key, label, MetricUnit::Days, LOWER, source, description)
}

const fn line_value(
    key: &'static str,
    label: &'static str,
    unit: MetricUnit,
    better: Option<Better>,
    read: fn(&Tally) -> Option<Decimal>,
    description: &'static str,
) -> Metric {
    let source = Source::Lines(None, read);
    metric(key, label, unit, better, source, description)
}

const fn purchases(
    key: &'static str,
    label: &'static str,
    unit: MetricUnit,
    better: Option<Better>,
    read: fn(&Purchases) -> Option<Decimal>,
    description: &'static str,
) -> Metric {
    metric(key, label, unit, better, Source::Vendors(read), description)
}

fn ratio(sum: u32, count: u32) -> Option<Decimal> {
    Decimal::from(sum).checked_div(count.into())
}

/// Every metric in the order of the list.
pub const METRICS: &[Metric] = &[
    average(
        STOCK_VALUE,
        "Stock value",
        |v| Some(v.stock_value_avg),
        &[DayColumn::Stock],
        "Average value of the usable stock at estimated cost.",
    ),
    average(
        "purchased_value",
        "Stock value of purchased items",
        |v| Some(v.purchased_value_avg),
        &[DayColumn::Purchased],
        "Average value of the usable stock of purchased items at estimated cost.",
    ),
    average(
        "assembly_value",
        "Stock value of assemblies",
        |v| Some(v.assembly_value_avg),
        &[DayColumn::Assembly],
        "Average value of the usable stock of assemblies that other items use, at estimated cost.",
    ),
    average(
        "finished_value",
        "Stock value of finished items",
        |v| Some(v.finished_value_avg),
        &[DayColumn::Finished],
        "Average value of the usable stock of finished items at estimated cost.",
    ),
    average(
        "wip_value",
        "Work in progress",
        |v| Some(v.wip_value_avg),
        &[DayColumn::Wip],
        "Average value of the parts and the finished work of open jobs at estimated cost.",
    ),
    average(
        "transit_value",
        "Goods in transit",
        |v| Some(v.transit_value_avg),
        &[DayColumn::Transit],
        "Average value of the goods between two sites at estimated cost.",
    ),
    average(
        "processing_value",
        "Received goods in processing",
        |v| Some(v.processing_value_avg),
        &[DayColumn::Processing],
        "Average value of the received goods that are not usable yet, at estimated cost.",
    ),
    average(
        "inventory_value",
        "Inventory with work in progress and transit",
        |v| {
            v.stock_value_avg
                .checked_add(v.wip_value_avg)?
                .checked_add(v.transit_value_avg)?
                .checked_add(v.processing_value_avg)
        },
        &[
            DayColumn::Stock,
            DayColumn::Wip,
            DayColumn::Transit,
            DayColumn::Processing,
        ],
        "Average value of the stock, the work in progress, the goods in transit and the received goods in processing at estimated cost.",
    ),
    trial_money(
        "stock_value_peak",
        "Highest stock value",
        LOWER,
        |v| Some(v.stock_value_max),
        "Highest value of the usable stock in a trial at estimated cost.",
    ),
    trial_money(
        "purchased_value_peak",
        "Highest stock value of purchased items",
        LOWER,
        |v| Some(v.purchased_value_max),
        "Highest value of the usable stock of purchased items in a trial at estimated cost.",
    ),
    trial_money(
        "assembly_value_peak",
        "Highest stock value of assemblies",
        LOWER,
        |v| Some(v.assembly_value_max),
        "Highest value of the usable stock of assemblies in a trial at estimated cost.",
    ),
    trial_money(
        "finished_value_peak",
        "Highest stock value of finished items",
        LOWER,
        |v| Some(v.finished_value_max),
        "Highest value of the usable stock of finished items in a trial at estimated cost.",
    ),
    trial_money(
        "wip_value_peak",
        "Highest work in progress",
        LOWER,
        |v| Some(v.wip_value_max),
        "Highest value of the work in progress in a trial at estimated cost.",
    ),
    trial_money(
        "transit_value_peak",
        "Highest value of goods in transit",
        LOWER,
        |v| Some(v.transit_value_max),
        "Highest value of the goods between two sites in a trial at estimated cost.",
    ),
    trial_money(
        "processing_value_peak",
        "Highest value of received goods in processing",
        LOWER,
        |v| Some(v.processing_value_max),
        "Highest value of the received goods that are not usable yet in a trial, at estimated cost.",
    ),
    metric(
        OPEN_LATE_LINES,
        "Late lines at the end of the day",
        MetricUnit::Count,
        LOWER,
        Source::Days(None, &[DayColumn::OpenLateLines]),
        "Sales lines that were due and not shipped at the end of a day. Over several days this is the average.",
    ),
    lines(
        LINES_DUE,
        "Sales lines",
        None,
        |v| Some(v.lines_due.into()),
        |t| Some(t.due.into()),
        "Sales lines with a need date in the counted days. Day and week are those of the need date.",
    ),
    lines(
        "lines_on_time",
        "Lines on time",
        Some(Better::Higher),
        |v| Some(v.lines_on_time.into()),
        |t| Some(t.on_time.into()),
        "Sales lines that shipped by the end of their need date.",
    ),
    lines(
        "lines_late",
        "Lines shipped late",
        LOWER,
        |v| Some(v.lines_late.into()),
        |t| Some(t.late.into()),
        "Sales lines that shipped after their need date.",
    ),
    lines(
        NOT_SHIPPED,
        "Lines not shipped",
        LOWER,
        |v| Some(v.lines_not_shipped.into()),
        |t| Some((t.due - t.on_time - t.late).into()),
        "Sales lines that did not ship before the end of the last extra day.",
    ),
    lines(
        "missed_lines",
        "Missed lines",
        LOWER,
        |v| Some(v.missed_lines().into()),
        |t| Some((t.due - t.on_time).into()),
        "Sales lines that shipped late or did not ship.",
    ),
    days_late(
        "average_days_late",
        "Average days late",
        Some(|v| v.average_days_late),
        |t| ratio(t.late_days, t.late),
        "Average days late of the lines that shipped late. Lines that did not ship are not in it.",
    ),
    days_late(
        "max_days_late",
        "Most days late",
        Some(|v| v.max_days_late.map(Decimal::from)),
        |t| (t.late > 0).then(|| t.most_late.into()),
        "Highest number of days late of the lines that shipped late. Lines that did not ship are not in it.",
    ),
    days_late(
        "average_days_late_all",
        "Average days late with open lines",
        Some(TrialValues::average_days_late_all),
        |t| ratio(t.past_days, t.due - t.on_time),
        "Average days late of the lines that shipped late and of the lines that did not ship. A line that did not ship has the days until the end of the last extra day. Lines on time are not in it.",
    ),
    days_late(
        DAYS_PAST_NEED,
        "Days past the need date",
        None,
        |t| ratio(t.past_days, t.due),
        "Average over all lines. A line on time has 0 days. A line that did not ship has the days until the end of the last extra day.",
    ),
    line_value(
        VALUE_ON_TIME,
        "Value on time",
        MetricUnit::Percent,
        Some(Better::Higher),
        |t| {
            t.valued(|v| {
                let part = v.on_time.checked_mul(Decimal::ONE_HUNDRED)?;
                part.checked_div(v.due)
            })
        },
        "Value of the sales lines that shipped by the end of their need date, in percent of the value of all due lines. The value of a line is its quantity at estimated cost. A line without an estimated cost is not in it.",
    ),
    line_value(
        LATE_VALUE_DAYS,
        "Late value days",
        MetricUnit::MoneyDays,
        LOWER,
        |t| t.valued(|v| Some(v.late_days)),
        "Sum over the sales lines of the value at estimated cost times the days late. A line that did not ship has the days until the end of the last extra day, so its part is a minimum. A line without an estimated cost is not in it.",
    ),
    line_value(
        "not_shipped_value",
        "Value not shipped",
        MetricUnit::Money,
        LOWER,
        |t| t.valued(|v| Some(v.not_shipped)),
        "Value at estimated cost of the sales lines that did not ship before the end of the last extra day. A line without an estimated cost is not in it.",
    ),
    hours(
        "setup_hours",
        "Setup hours",
        LOWER,
        |v| Some(v.setup_hours),
        |c| Some(c.setup_hours),
        "Hours of setup.",
    ),
    hours(
        "run_hours",
        "Run hours",
        None,
        |v| Some(v.run_hours),
        |c| Some(c.run_hours),
        "Hours of production.",
    ),
    hours(
        STOP_HOURS,
        "Stop hours",
        LOWER,
        |v| Some(v.stop_hours),
        |c| Some(c.stop_hours),
        "Hours of station stops. A station of two work centers counts for both of them, but only once in the total.",
    ),
    hours(
        STOP_OPEN_HOURS,
        "Stop hours in open hours",
        LOWER,
        |v| v.stop_open_hours,
        |c| c.stop_open_hours,
        "The part of the stop hours in the open hours of the stations, without nights and weekends. A station of two work centers counts for both of them, but only once in the total. An old run has no value.",
    ),
    metric(
        "load_pct",
        "Load",
        MetricUnit::Percent,
        None,
        Source::Centers(None, |c| c.load_pct),
        "Setup and run hours in percent of the open hours of the same days. It comes from the sums of the hours, also for several days or work centers. A station of two work centers gives its open hours to both of them. A day without open hours has no value.",
    ),
    metric(
        "standard_hours",
        "Planned run hours",
        MetricUnit::Hours,
        None,
        Source::RunTimes(|t| t.standard.checked_div(SECONDS_PER_HOUR)),
        "Hours of production at the planned speed, for all units that the operations worked on, also for units that became scrap. Setup is not in it.",
    ),
    metric(
        "efficiency_pct",
        "Efficiency",
        MetricUnit::Percent,
        Some(Better::Higher),
        Source::RunTimes(|t| {
            t.standard
                .checked_mul(Decimal::ONE_HUNDRED)?
                .checked_div(t.real)
        }),
        "Planned run hours in percent of the real run hours. 100 is the planned speed. It comes from the sums of the hours. Without run hours there is no value.",
    ),
    job_cost(
        "output_standard_cost",
        "Output at estimated cost",
        None,
        |v| Some(v.output_standard_cost),
        |c| Some(c.output),
        "Good units of the completed jobs at estimated cost. The day is the one on which the job was completed.",
    ),
    job_cost(
        "job_cost_at_standard",
        "Cost of completed jobs",
        None,
        |v| Some(v.job_cost_at_standard),
        |c| Some(c.at_standard),
        "Cost of the completed jobs with parts at estimated cost. The output and the five differences of lot size, run time, material, scrap and source add up to it. The day is the one on which the job was completed.",
    ),
    job_cost(
        "job_cost_difference",
        "Cost of completed jobs above the estimate",
        LOWER,
        |v| v.job_cost_at_standard.checked_sub(v.output_standard_cost),
        JobCosts::difference,
        "Cost of the completed jobs minus their output at estimated cost. It is the sum of the five differences of lot size, run time, material, scrap and source. The day is the one on which the job was completed.",
    ),
    trial_money(
        "cause_lot_size",
        "Cost difference from the lot size",
        LOWER,
        |v| Some(v.cause_lot_size),
        "Cost of the jobs above the estimate, because their lots differ from the normal lot size.",
    ),
    trial_money(
        "cause_run_time",
        "Cost difference from the run time",
        LOWER,
        |v| Some(v.cause_run_time),
        "Cost of the jobs above the estimate, because the run time differs from the rate of the operation.",
    ),
    trial_money(
        "cause_material",
        "Cost difference from the material",
        LOWER,
        |v| Some(v.cause_material),
        "Cost of the jobs above the estimate, because the quantity of parts used differs from the plan.",
    ),
    job_cost(
        "cause_scrap",
        "Cost difference from the scrap",
        LOWER,
        |v| Some(v.cause_scrap),
        |c| Some(c.scrap),
        "Cost of the jobs above the estimate, because the number of good units differs from the planned yield. The day is the one on which the job was completed.",
    ),
    trial_money(
        "cause_source",
        "Cost difference from the source",
        LOWER,
        |v| Some(v.cause_source),
        "Cost of the jobs above the estimate, because they used a source that is not the preferred one.",
    ),
    trial_money(
        "cause_source_received",
        "Cost difference from the source of received goods",
        LOWER,
        |v| Some(v.cause_source_received),
        "Cost of the units bought or received by transfer above the estimate, because their source is not the preferred one. It is not part of the cost of completed jobs.",
    ),
    trial_money(
        "loss_value",
        "Cost of jobs without good units",
        LOWER,
        |v| Some(v.loss_value),
        "Cost of the completed jobs without a good unit. It is already part of the cost of completed jobs.",
    ),
    trial_money(
        "scrapped_value",
        "Value of the scrapped units",
        LOWER,
        |v| v.scrapped_value,
        "Parts at estimated cost and work of the lost units until their loss, also of open jobs. The good units carry this cost, or the cost of jobs without good units has it. So do not add it to another cost.",
    ),
    metric(
        "reduced_orders",
        "Orders with fewer units",
        MetricUnit::Count,
        LOWER,
        Source::Trial(|v| v.reduced_orders.map(Decimal::from)),
        "Work orders and transfers whose quantity fell for the first time in the counted days. The reason is scrap, a lost unit of a part or a use of parts above the plan. The planned loss is used first, so it reduces no order. Each order counts once.",
    ),
    metric(
        "item_stock_quantity",
        "Stock quantity of an item",
        MetricUnit::ItemUnit,
        None,
        Source::Items { value: false },
        "Average usable units in all demand pools. A run stores every item for every day. Only usable stock counts, so stock in inspection, defective, held or expired stock and stock at a location that is not nettable are not in it.",
    ),
    metric(
        "item_stock_value",
        "Stock value of an item",
        MetricUnit::Money,
        LOWER,
        Source::Items { value: true },
        "Average value of the usable units in all demand pools at estimated cost. A run stores every item for every day. Only usable stock counts, so stock in inspection, defective, held or expired stock and stock at a location that is not nettable are not in it.",
    ),
    supply(
        "item_supply_standard_cost",
        "Estimated cost of the supplied units",
        None,
        |c| Some(c.estimated),
        "Units that were made, bought or received by transfer in the counted days, at estimated cost.",
    ),
    supply(
        "item_supply_cost",
        "Cost of the supplied units",
        None,
        |c| c.estimated.checked_add(c.difference),
        "Cost of the units that were made, bought or received by transfer in the counted days, with parts at estimated cost.",
    ),
    supply(
        "item_supply_cost_difference",
        "Cost of the supplied units above the estimate",
        LOWER,
        |c| Some(c.difference),
        "Cost of the supplied units minus their estimated cost. It is the sum of the five differences of lot size, run time, material, scrap and source.",
    ),
    purchases(
        "vendor_orders",
        "Purchases",
        MetricUnit::Count,
        None,
        |p| Some(p.orders),
        "Purchases that the run placed in the counted days.",
    ),
    purchases(
        "vendor_on_time_pct",
        "Purchases on time",
        MetricUnit::Percent,
        Some(Better::Higher),
        |p| (p.on_time * Decimal::ONE_HUNDRED).checked_div(p.deliveries),
        "Share of the purchases that arrived on their first receipt date. All purchases with this date in the counted days count, also those that did not arrive.",
    ),
    purchases(
        "vendor_average_days_late",
        "Average days late of the purchases",
        MetricUnit::Days,
        LOWER,
        |p| p.late_days.checked_div(p.deliveries - p.on_time),
        "Average calendar days late of the late purchases, without those on time. A purchase that did not arrive counts until the end of the counted days.",
    ),
    purchases(
        "vendor_purchase_value",
        "Value of the purchases",
        MetricUnit::Money,
        None,
        |p| Some(p.value),
        "Units received in the counted days at the price of their vendor.",
    ),
    purchases(
        "vendor_price_difference",
        "Price above the cheapest vendor",
        MetricUnit::Money,
        LOWER,
        |p| Some(p.price_difference),
        "Value of the received units minus the same units at the lowest price of a purchase source that is valid on their first receipt date.",
    ),
    purchases(
        "vendor_stock_value",
        "Stock value of the items from a vendor",
        MetricUnit::Money,
        LOWER,
        |p| Some(p.stock_value),
        "Average value of the usable stock at estimated cost, at the sites that buy the items. Several vendors of an item share it by the ordered units. Without an order, the first vendor of the policy has it.",
    ),
    purchases(
        VENDOR_SOLD_ITEMS,
        "Sold items that need a vendor",
        MetricUnit::Count,
        None,
        |p| Some(p.sold_items),
        "Sold items that contain an item from this vendor at any level. The first purchase source of each item in this policy decides. All trials have the same number.",
    ),
];

/// Returns the name and the settings of each condition of a run.
///
/// The settings also have the number of the variant of each event, so an event can be
/// an axis of a chart.
fn conditions(settings: &Value) -> Vec<(String, Map<String, Value>)> {
    let conditions = record::conditions(settings).into_iter();
    conditions
        .map(|condition| {
            let mut details = condition.settings;
            details.insert("event_variants".into(), condition.event_variants.into());
            (condition.name, details)
        })
        .collect()
}

/// Separates the name of a policy or a condition from its other settings.
fn named(settings: &Map<String, Value>) -> (String, Map<String, Value>) {
    let mut settings = settings.clone();
    let name = match settings.remove("name") {
        Some(Value::String(name)) => name,
        _ => String::new(),
    };
    (name, settings)
}

/// The tables for charts that have rows of a run.
#[derive(Debug, Clone, Copy)]
struct Recorded {
    plans: bool,
    supplies: bool,
    reasons: bool,
    orders: bool,
    periods: bool,
    reduction_share: bool,
    center_days: bool,
    purchase_days: bool,
    cost_days: bool,
    scrap_days: bool,
    releases: bool,
    facts: bool,
    rates: bool,
    demand: bool,
    waits: bool,
    gaps: bool,
    stops: bool,
    scrap: bool,
    reduced: bool,
    days: bool,
    sites: bool,
    lines: bool,
    items: bool,
    /// The stock of some items by week, from before migration 0024.
    item_weeks: bool,
    centers: bool,
    vendors: bool,
}

async fn recorded(db: &mut PgConnection, run: Uuid) -> sqlx::Result<Recorded> {
    let keys: Option<Vec<String>> =
        sqlx::query_scalar("SELECT recorded_metric_facts FROM sim_run WHERE id=$1")
            .bind(run)
            .fetch_one(&mut *db)
            .await?;
    let has = |name: &str| keys.iter().flatten().any(|k| k == name);
    let (days, sites, lines, items, item_weeks, centers, vendors) = sqlx::query_as(
        // A run without due lines has no rows of lines, and zero lines are the right answer.
        "SELECT EXISTS (SELECT FROM sim_daily WHERE sim_run_id = $1),
                EXISTS (SELECT FROM sim_site_daily WHERE sim_run_id = $1),
                EXISTS (SELECT FROM sim_line_result WHERE sim_run_id = $1)
                    OR NOT EXISTS (SELECT FROM sim_result WHERE sim_run_id = $1 AND lines_due > 0),
                EXISTS (SELECT FROM sim_item_daily WHERE sim_run_id = $1),
                EXISTS (SELECT FROM sim_item_stock WHERE sim_run_id = $1),
                EXISTS (SELECT FROM sim_center_daily WHERE sim_run_id = $1),
                EXISTS (SELECT FROM sim_vendor_result WHERE sim_run_id = $1)",
    )
    .bind(run)
    .fetch_one(&mut *db)
    .await?;
    let (waits,gaps,stops,scrap,reduced) = sqlx::query_as(
        "SELECT
    EXISTS(SELECT FROM sim_item_check WHERE sim_run_id=$1) OR EXISTS(SELECT FROM sim_center_week WHERE sim_run_id=$1),
    EXISTS(SELECT FROM sim_center_week WHERE sim_run_id=$1 AND gap_seconds IS NOT NULL)
        OR EXISTS(SELECT FROM sim_item_check WHERE sim_run_id=$1 AND daily_demand IS NOT NULL),
    EXISTS(SELECT FROM sim_result WHERE sim_run_id=$1 AND stop_open_hours IS NOT NULL),
    EXISTS(SELECT FROM sim_result WHERE sim_run_id=$1 AND scrapped_value IS NOT NULL),
    EXISTS(SELECT FROM sim_result WHERE sim_run_id=$1 AND reduced_orders IS NOT NULL)",
    ).bind(run).fetch_one(&mut *db).await?;
    let keys: Vec<Vec<String>> = sqlx::query_scalar(
        "SELECT DISTINCT recorded_metrics FROM sim_case_recording
         JOIN sim_case USING(sim_run_id,policy_number,condition_number)
         WHERE sim_run_id=$1 AND status='completed'",
    )
    .bind(run)
    .fetch_all(db)
    .await?;
    let saved = |name: &str| keys.iter().flatten().any(|k| k == name);
    Ok(Recorded {
        reasons: saved("line_reasons"),
        plans: saved("plan_changes"),
        supplies: saved("item_supplies"),
        orders: saved("item_orders"),
        periods: saved("order_periods"),
        reduction_share: keys.iter().any(|case| {
            case.iter().any(|k| k == "item_orders") && case.iter().any(|k| k == "order_periods")
        }),
        center_days: saved("center_details"),
        purchase_days: saved("purchase_days"),
        cost_days: saved("job_reasons"),
        scrap_days: saved("scrap_days"),
        releases: saved("sales_releases"),
        facts: has("item_facts"),
        rates: has("center_rates"),
        demand: has("demand"),
        waits,
        gaps,
        stops,
        scrap,
        reduced,
        days,
        sites,
        lines,
        items,
        item_weeks,
        centers,
        vendors,
    })
}

/// Everything that a user can choose for [read_metrics].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetricList {
    /// All metrics.
    pub metrics: Vec<ListedMetric>,
    /// All dimensions.
    pub dimensions: Vec<ListedDimension>,
    /// All statistics.
    pub statistics: Vec<Label>,
    /// All types of a difference to a base.
    pub differences: Vec<Label>,
    /// Both ways of a distribution to use a base.
    pub forms: Vec<Label>,
    /// Most metrics of one request.
    pub max_metrics: usize,
    /// Most dimensions of one request.
    pub max_dimensions: usize,
}

/// A metric of the list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ListedMetric {
    /// The unit used when a request omits it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_unit: Option<&'static str>,
    /// Choices in display order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<Vec<ListedUnit>>,
    /// Filters of the default unit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filters: Option<Vec<&'static str>>,
    /// The key in requests and answers.
    pub key: &'static str,
    /// The text for a user.
    pub label: &'static str,
    /// The unit of its values.
    pub unit: MetricUnit,
    /// What a value means.
    pub description: &'static str,
    /// The better direction, or null if it depends on the view.
    pub better: Option<Better>,
    /// The date used for calendar groups, or null for an undated measure.
    pub date_basis: Option<DateBasis>,
    /// Keys of the possible dimensions and filters.
    pub dimensions: Vec<&'static str>,
    /// Keys of the dimensions that need a place in the answer or exactly one value.
    pub required: Vec<&'static str>,
    /// Keys of the dimensions that need a place in the answer if their filter has several values.
    pub single_value: Vec<&'static str>,
    /// Keys of the possible statistics.
    pub statistics: Vec<&'static str>,
    /// Keys of the statistics that need rows only by policy and condition.
    pub total_statistics: Vec<&'static str>,
    /// Keys of the possible types of a difference to a base.
    pub differences: Vec<&'static str>,
    /// Keys of the units that a distribution can count.
    pub count_by: Vec<String>,
    /// Whether the run can answer the metric, or null without a run.
    pub available: Option<bool>,
    /// What the run did not store.
    pub reason: Option<String>,
}

/// A dimension of the list.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ListedDimension {
    /// The key in requests and answers.
    pub key: &'static str,
    /// The text for a user.
    pub label: &'static str,
    /// The type of its values.
    #[serde(rename = "type")]
    pub value_type: DimensionType,
    /// Names of its filters.
    pub filters: &'static [&'static str],
}

/// A key with its text.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Label {
    /// The key in requests and answers.
    pub key: &'static str,
    /// The text for a user.
    pub label: &'static str,
}

fn keys(dimensions: &[Dimension]) -> Vec<&'static str> {
    dimensions.iter().map(|row| row.key()).collect()
}

/// Lists all metrics. With a run, only the dimensions that this run can answer.
///
/// # Errors
///
/// Returns [an unknown run](Error::is_unknown_run) or a database failure.
pub async fn list_metrics(pool: &PgPool, run: Option<Uuid>) -> Result<MetricList, Error> {
    registry(pool, run, false).await
}

/// Lists the measures with the units available for each one.
///
/// # Errors
/// Returns an error for an unknown run or a failed database read.
pub async fn list_units(pool: &PgPool, run: Option<Uuid>) -> Result<MetricList, Error> {
    registry(pool, run, true).await
}

async fn registry(pool: &PgPool, run: Option<Uuid>, extended: bool) -> Result<MetricList, Error> {
    // The tables of the run, or its state if it has no results.
    let mut state = None;
    let mut missing = Vec::new();
    let mut missing_releases = Vec::new();
    let mut gaps = BTreeMap::new();
    let mut several = false;
    if let Some(id) = run {
        let mut tx = pool.begin_with(READ_ONLY).await?;
        let record = read_record(&mut tx, id).await?;
        let status = record.status;
        several = conditions(&record.settings).len() > 1;
        state = Some(if status == RunStatus::Completed {
            let tables = recorded(&mut tx, id).await?;
            if extended {
                for (key, available) in [
                    ("line_reasons", tables.reasons),
                    ("plan_changes", tables.plans),
                    ("item_supplies", tables.supplies),
                    ("item_orders", tables.orders),
                    ("order_periods", tables.periods),
                    ("center_details", tables.center_days),
                    ("purchase_days", tables.purchase_days),
                    ("job_reasons", tables.cost_days),
                    ("scrap_days", tables.scrap_days),
                ] {
                    if available {
                        gaps.insert(key, read::history::missing_cases(&mut tx, id, key).await?);
                    }
                }
            }
            if extended && tables.releases {
                missing_releases =
                    read::history::missing_cases(&mut tx, id, "sales_releases").await?;
            }
            if extended && tables.rates && !tables.center_days {
                missing = read::history::missing_cases(&mut tx, id, "shared_stops").await?;
            }
            Ok(tables)
        } else {
            Err(status)
        });
        tx.commit().await?;
    }
    let describe = |metric: &Metric| {
        let all = metric.dimensions();
        let names = |rows: &[MetricStatistic]| rows.iter().map(|row| row.key()).collect();
        let units = match state {
            None if extended => metric.count_by(),
            None => metric.legacy_counts().to_vec(),
            Some(Err(_)) => Vec::new(),
            Some(Ok(tables)) => metric.recorded_counts(tables),
        };
        let (dimensions, reason) = match state {
            None => (all, None),
            Some(Err(status)) => (&[][..], Some(status_text(status))),
            Some(Ok(tables)) => {
                let found = metric.recorded(tables);
                let missing = found.len() < all.len() || metric.quantity() && !tables.facts;
                (found, missing.then(|| metric.reason(tables).to_owned()))
            }
        };
        ListedMetric {
            default_unit: None,
            units: None,
            filters: metric.choice.map(|_| {
                dimensions
                    .iter()
                    .flat_map(|d| d.filters().iter().copied())
                    .chain(
                        (dimensions.contains(&Dimension::Item)
                            && !matches!(state,Some(Ok(t)) if !t.facts))
                        .then_some("base_unit"),
                    )
                    .collect()
            }),
            key: metric.key,
            label: metric.label,
            unit: metric.unit,
            description: metric.description,
            better: metric.better,
            date_basis: metric.date_basis(),
            dimensions: dimensions
                .iter()
                .filter(|d| {
                    extended
                        || !matches!(
                            d,
                            Dimension::Reason
                                | Dimension::OrderType
                                | Dimension::Month
                                | Dimension::ItemType
                                | Dimension::BaseUnit
                        )
                })
                .map(|d| d.key())
                .collect(),
            required: keys(&metric.required(several)),
            single_value: keys(metric.single_value()),
            statistics: names(metric.statistics()),
            total_statistics: names(metric.total_statistics()),
            differences: metric.differences().iter().map(|row| row.key()).collect(),
            count_by: units
                .iter()
                .map(|unit| distribution::unit_key(unit))
                .collect(),
            available: state.map(|_| !dimensions.is_empty()),
            reason,
        }
    };
    let metrics = if extended {
        measures()
            .map(|m| {
                let default = units::default_unit(m);
                let mut row = describe(default);
                row.default_unit = default.choice;
                row.units = Some(
                    units::options(m)
                        .map(|unit| {
                            let mut listed = unit.listed(describe(unit));
                            if unit.release_metric() && !missing_releases.is_empty() {
                                listed.options.reason = Some(crate::facts::RELEASES.into());
                                listed.unavailable_cases = missing_releases
                                    .iter()
                                    .map(|c| UnavailableCase {
                                        policy: c.policy,
                                        condition: c.condition,
                                        reason: crate::facts::RELEASES,
                                    })
                                    .collect();
                            }
                            if unit.key == STOP_OPEN_HOURS && unit.cost() && !missing.is_empty() {
                                listed.options.reason = Some(crate::facts::SHARED.into());
                                listed.unavailable_cases = missing
                                    .iter()
                                    .map(|c| UnavailableCase {
                                        policy: c.policy,
                                        condition: c.condition,
                                        reason: crate::facts::SHARED,
                                    })
                                    .collect();
                            }
                            if let Some((key, reason)) = unit.detail()
                                && let Some(cases) = gaps.get(key)
                                && !cases.is_empty()
                            {
                                listed.options.reason = Some(reason.into());
                                listed.unavailable_cases = cases
                                    .iter()
                                    .map(|c| UnavailableCase {
                                        policy: c.policy,
                                        condition: c.condition,
                                        reason,
                                    })
                                    .collect();
                            }
                            if unit.key == "reduced_orders"
                                && unit.choice == Some("orders_pct")
                                && let Some(cases) = gaps.get("order_periods")
                            {
                                for c in cases {
                                    if !listed
                                        .unavailable_cases
                                        .iter()
                                        .any(|r| r.policy == c.policy && r.condition == c.condition)
                                    {
                                        listed.options.reason = Some(crate::facts::PERIODS.into());
                                        listed.unavailable_cases.push(UnavailableCase {
                                            policy: c.policy,
                                            condition: c.condition,
                                            reason: crate::facts::PERIODS,
                                        });
                                    }
                                }
                            }
                            listed
                        })
                        .collect(),
                );
                row
            })
            .collect()
    } else {
        METRICS.iter().map(describe).collect()
    };
    let dimensions = Dimension::ALL.map(|row| ListedDimension {
        key: row.key(),
        label: row.label(),
        value_type: row.value_type(),
        filters: row.filters(),
    });
    let statistics = MetricStatistic::ALL.map(|row| Label {
        key: row.key(),
        label: row.label(),
    });
    let differences = DifferenceType::ALL.map(|row| Label {
        key: row.key(),
        label: row.label(),
    });
    let forms = DistributionForm::ALL.map(|row| Label {
        key: row.key(),
        label: row.label(),
    });
    Ok(MetricList {
        metrics,
        dimensions: dimensions
            .into_iter()
            .filter(|d| {
                extended
                    || !matches!(
                        d.key,
                        "reason" | "order_type" | "month" | "item_type" | "base_unit"
                    )
            })
            .collect(),
        statistics: statistics.into(),
        differences: differences.into(),
        forms: forms.into(),
        max_metrics: MAX_METRICS,
        max_dimensions: if extended {
            MAX_DIMENSIONS
        } else {
            LEGACY_DIMENSIONS
        },
    })
}

/// Returns the sentence for a user about the state of a run.
#[must_use]
pub fn status_text(status: RunStatus) -> String {
    format!("The simulation has status '{}'.", status.name())
}

/// A request for [read_metrics] with keys that nobody has checked yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricRequest {
    /// One unit for all measures or one per measure.
    pub units: Vec<String>,
    /// Keys of the metrics.
    pub metrics: Vec<String>,
    /// Keys of the dimensions that separate the rows.
    pub by: Vec<String>,
    /// Keys of the statistics. Absent means the mean.
    pub statistics: Option<Vec<String>>,
    /// The values of the dimensions to read.
    pub filters: MetricFilters,
    /// Number of the policy that is the base of all rows.
    pub base_policy: Option<u32>,
    /// Number of the condition that is the base of all rows.
    pub base_condition: Option<u32>,
    /// How to compare. Absent means in each trial.
    pub difference: Option<DifferenceType>,
    /// Sort keys. A key with `-` in front sorts from high to low.
    pub sort: Vec<String>,
    /// Most rows of the answer.
    pub limit: u32,
    /// Rows to skip.
    pub offset: u32,
}

/// The values of each dimension to read. An absent filter means all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricFilters {
    /// Numbers of policies.
    pub policy: Option<BTreeSet<u32>>,
    /// Numbers of conditions.
    pub condition: Option<BTreeSet<u32>>,
    /// Numbers of trials.
    pub trial: Option<BTreeSet<u32>>,
    /// Days.
    pub day: DateFilter,
    /// Mondays of weeks.
    pub week: DateFilter,
    /// First days of calendar months.
    pub month: DateFilter,
    /// Records of the dimensions with an ID.
    pub ids: BTreeMap<Dimension, BTreeSet<Uuid>>,
    /// Selected reasons for late days.
    pub reason: Option<BTreeSet<String>>,
    /// Selected real order types.
    pub order_type: Option<BTreeSet<String>>,
    /// Selected historical item types.
    pub item_type: Option<BTreeSet<String>>,
    /// Classes of days late.
    pub late_class: Option<BTreeSet<LateClass>>,
}

/// Dates to read. All present limits apply together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DateFilter {
    /// Single dates.
    pub list: Option<BTreeSet<NaiveDate>>,
    /// First date.
    pub from: Option<NaiveDate>,
    /// Last date.
    pub to: Option<NaiveDate>,
}

impl DateFilter {
    fn contains(&self, date: NaiveDate) -> bool {
        self.list.as_ref().is_none_or(|list| list.contains(&date))
            && self.from.is_none_or(|from| from <= date)
            && self.to.is_none_or(|to| date <= to)
    }
}

impl MetricFilters {
    /// Returns the name of each filter in use with its dimension and its number of values.
    ///
    /// A limit of a date has no number of values.
    fn used(&self) -> Vec<(&'static str, Dimension, Option<usize>)> {
        let mut used = Vec::new();
        for dimension in Dimension::ALL {
            let names = dimension.filters();
            let count = match dimension {
                Dimension::Policy => self.policy.as_ref().map(BTreeSet::len),
                Dimension::Condition => self.condition.as_ref().map(BTreeSet::len),
                Dimension::Trial => self.trial.as_ref().map(BTreeSet::len),
                Dimension::Reason => self.reason.as_ref().map(BTreeSet::len),
                Dimension::OrderType => self.order_type.as_ref().map(BTreeSet::len),
                Dimension::ItemType => self.item_type.as_ref().map(BTreeSet::len),
                Dimension::LateClass => self.late_class.as_ref().map(BTreeSet::len),
                Dimension::Day | Dimension::Week | Dimension::Month => {
                    let dates = if dimension == Dimension::Day {
                        &self.day
                    } else if dimension == Dimension::Month {
                        &self.month
                    } else {
                        &self.week
                    };
                    for (name, limit) in names[1..].iter().zip([dates.from, dates.to]) {
                        used.extend(limit.map(|_| (*name, dimension, None)));
                    }
                    dates.list.as_ref().map(BTreeSet::len)
                }
                _ => self.ids.get(&dimension).map(BTreeSet::len),
            };
            used.extend(count.map(|count| (names[0], dimension, Some(count))));
        }
        used
    }
}

/// Why a metric request is well formed but not possible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MetricFault {
    /// The type of the fault.
    pub code: MetricFaultCode,
    /// The name of the parameter.
    pub field: String,
    /// The metric that does not support the request.
    pub metric: Option<String>,
    /// A sentence for a user.
    pub message: String,
    /// The possible keys, if there is a list of them.
    pub allowed: Option<Vec<String>>,
}

/// The type of a [MetricFault].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricFaultCode {
    /// The registry has no such unit.
    UnknownUnit,
    /// The measure does not support this unit.
    UnsupportedUnit,
    /// The lists have different lengths.
    UnitCount,
    /// The base units differ.
    MixedUnits,
    /// The run has no saved base units.
    UnknownBaseUnit,
    /// These dimensions cannot be combined.
    IncompatibleDimensions,
    /// The period does not start on the required date.
    InvalidPeriod,

    /// `metric` or `by` is absent.
    MissingParameter,
    /// There is no such metric.
    UnknownMetric,
    /// There is no such dimension.
    UnknownDimension,
    /// There is no such statistic.
    UnknownStatistic,
    /// The request has too many metrics or dimensions.
    TooMany,
    /// The same key occurs twice.
    RepeatedValue,
    /// The metric does not have the dimension.
    UnsupportedDimension,
    /// The metric needs a dimension or one value of it.
    MissingDimension,
    /// The metric does not have the statistic.
    UnsupportedStatistic,
    /// Single trials have no statistic.
    StatisticOfOneTrial,
    /// The answer does not contain the sort key.
    UnsupportedSort,
    /// The run did not store the values that the request needs.
    NotRecorded,
    /// A difference needs a base.
    MissingBase,
    /// The run does not have the base.
    UnknownBase,
    /// The request cannot have this type of difference.
    UnsupportedDifference,
    /// The values of the two sides do not allow this type of difference.
    NotComparable,
    /// The answer has too many rows.
    TooManyRows,
    /// A distribution cannot count this unit of the metric.
    UnsupportedCount,
    /// The classes or the limits of a distribution are not possible.
    UnsupportedClasses,
}

impl MetricFaultCode {
    /// All codes.
    pub const ALL: [Self; 26] = [
        Self::UnknownUnit,
        Self::UnsupportedUnit,
        Self::UnitCount,
        Self::MixedUnits,
        Self::UnknownBaseUnit,
        Self::IncompatibleDimensions,
        Self::InvalidPeriod,
        Self::MissingParameter,
        Self::UnknownMetric,
        Self::UnknownDimension,
        Self::UnknownStatistic,
        Self::TooMany,
        Self::RepeatedValue,
        Self::UnsupportedDimension,
        Self::MissingDimension,
        Self::UnsupportedStatistic,
        Self::StatisticOfOneTrial,
        Self::UnsupportedSort,
        Self::NotRecorded,
        Self::MissingBase,
        Self::UnknownBase,
        Self::UnsupportedDifference,
        Self::NotComparable,
        Self::TooManyRows,
        Self::UnsupportedCount,
        Self::UnsupportedClasses,
    ];
}

/// What one sort key compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortKey {
    /// Position of the dimension in the request.
    Dimension(usize),
    /// Position of the metric and of the statistic in the request, and the part of the row.
    Value(usize, usize, Part),
}

/// The base of a request. A missing number is the one of the row.
#[derive(Debug, Clone, Copy)]
struct Base {
    policy: Option<u32>,
    condition: Option<u32>,
    difference: DifferenceType,
}

/// Numbers of policies and conditions of a run.
#[derive(Debug, Clone, Copy)]
struct Sizes {
    policies: usize,
    conditions: usize,
}

/// A possible request.
#[derive(Debug, Clone, Default)]
struct Query {
    metrics: Vec<&'static Metric>,
    by: Vec<Dimension>,
    /// Absent if each row has the values of a single trial.
    statistics: Option<Vec<MetricStatistic>>,
    filters: MetricFilters,
    /// Whether a group with due lines stays if no line has a selected class of days late.
    keeps_empty: bool,
    /// The counted dimensions of a distribution, absent on a page.
    count_by: Option<&'static [Dimension]>,
    base: Option<Base>,
    /// Whether the sort goes from high to low.
    sort: Vec<(SortKey, bool)>,
    limit: usize,
    offset: usize,
}

impl Query {
    /// Whether a part of a row has the number of trials.
    fn has_count(&self, part: Part) -> bool {
        match part {
            Part::Shown | Part::Base => true,
            Part::Difference => {
                let base = self.base.as_ref();
                base.is_some_and(|base| base.difference == DifferenceType::ByTrial)
            }
            Part::Percent => false,
        }
    }
}

struct Faults(Vec<MetricFault>);

impl Faults {
    fn add(
        &mut self,
        code: MetricFaultCode,
        field: &str,
        metric: Option<&Metric>,
        message: String,
        allowed: Option<Vec<&str>>,
    ) {
        let fault = MetricFault {
            code,
            field: field.to_owned(),
            metric: metric.map(|metric| metric.key.to_owned()),
            message,
            allowed: allowed.map(|keys| keys.into_iter().map(str::to_owned).collect()),
        };
        // Several dimensions of by can have the same reason. A user needs it once.
        if !self.0.contains(&fault) {
            self.0.push(fault);
        }
    }

    fn missing_base(&mut self, field: &str) {
        let message = "Select a base with base_policy or base_condition.".to_owned();
        self.add(MetricFaultCode::MissingBase, field, None, message, None);
    }

    /// Reads a list of keys. An unknown or repeated key is a fault.
    fn read<T: Copy + PartialEq>(
        &mut self,
        field: &str,
        noun: &str,
        given: &[String],
        unknown: MetricFaultCode,
        all: &[&str],
        find: impl Fn(&str) -> Option<T>,
    ) -> Vec<T> {
        let mut found = Vec::new();
        for key in given {
            match find(key) {
                None => {
                    let message = format!("There is no {noun} {key}.");
                    self.add(unknown, field, None, message, Some(all.to_vec()));
                }
                Some(value) if found.contains(&value) => {
                    let message = format!("{field} contains {key} twice.");
                    self.add(MetricFaultCode::RepeatedValue, field, None, message, None);
                }
                Some(value) => found.push(value),
            }
        }
        found
    }

    fn size(&mut self, field: &str, nouns: &str, given: usize, most: usize, all: &[&str]) {
        if given == 0 {
            let message = format!("Add the parameter {field}.");
            let code = MetricFaultCode::MissingParameter;
            self.add(code, field, None, message, Some(all.to_vec()));
        } else if given > most {
            let message = format!("A request can have at most {most} {nouns}.");
            self.add(MetricFaultCode::TooMany, field, None, message, None);
        }
    }
}

fn list(keys: &[&str]) -> String {
    keys.join(", ")
}

/// Whether a sort key names a part of a row that only a base gives.
fn is_difference(key: &str) -> bool {
    key.starts_with("difference.") || key.starts_with("percent.")
}

/// Checks a request against the registry, the tables and the conditions of the run.
fn check(
    request: &MetricRequest,
    tables: Recorded,
    sizes: Sizes,
    needs_by: bool,
) -> Result<Query, Vec<MetricFault>> {
    let mut faults = Faults(Vec::new());
    let registry: Vec<_> = measures().collect();
    let extended =
        tables.releases && !tables.days && request.metrics.iter().any(|k| k == OPEN_LATE_LINES)
            || !request.units.is_empty()
            || request
                .metrics
                .iter()
                .any(|key| registry[METRICS.len()..].iter().any(|m| m.key == key))
            || request.new_combination();
    let all_metrics: Vec<_> = registry
        .iter()
        .take(if extended {
            registry.len()
        } else {
            METRICS.len()
        })
        .map(|metric| metric.key)
        .collect();
    let dimension_keys = |dims: &[Dimension]| {
        dims.iter()
            .filter(|d| {
                extended
                    || !matches!(
                        d,
                        Dimension::Reason
                            | Dimension::OrderType
                            | Dimension::Month
                            | Dimension::ItemType
                            | Dimension::BaseUnit
                    )
            })
            .map(|d| d.key())
            .collect::<Vec<_>>()
    };
    let all_dimensions = dimension_keys(&Dimension::ALL);
    let all_statistics = MetricStatistic::ALL.map(MetricStatistic::key);

    faults.size(
        "metric",
        "metrics",
        request.metrics.len(),
        MAX_METRICS,
        &all_metrics,
    );
    let places = faults.read(
        "metric",
        "metric",
        &request.metrics,
        MetricFaultCode::UnknownMetric,
        &all_metrics,
        |key| registry.iter().position(|metric| metric.key == key),
    );
    if request.units.len() > 1 && request.units.len() != request.metrics.len() {
        faults.add(
            MetricFaultCode::UnitCount,
            "unit",
            None,
            "Give one unit or one unit for each metric.".into(),
            None,
        );
    }
    let metrics: Vec<_> = places
        .into_iter()
        .map(|i| {
            let m = registry[i];
            if !extended {
                return m;
            }
            let index = if request.units.len() == 1 {
                0
            } else {
                request
                    .metrics
                    .iter()
                    .position(|name| name == m.key)
                    .unwrap_or_default()
            };
            units::select(
                m,
                request.units.get(index).map_or("default", String::as_str),
                &mut faults,
            )
        })
        .collect();
    if needs_by || !request.by.is_empty() {
        faults.size(
            "by",
            "dimensions",
            request.by.len(),
            MAX_DIMENSIONS,
            &all_dimensions,
        );
    }
    let by = faults.read(
        "by",
        "dimension",
        &request.by,
        MetricFaultCode::UnknownDimension,
        &all_dimensions,
        Dimension::from_key,
    );
    let given = request.statistics.as_deref().unwrap_or_default();
    let mut statistics = faults.read(
        "stat",
        "statistic",
        given,
        MetricFaultCode::UnknownStatistic,
        &all_statistics,
        MetricStatistic::from_key,
    );
    let single = by.contains(&Dimension::Trial);
    if single && request.statistics.is_some() {
        faults.add(
            MetricFaultCode::StatisticOfOneTrial,
            "stat",
            None,
            "Rows by trial have single values. Remove stat, or remove trial from by.".into(),
            None,
        );
    }
    if request.statistics.is_none() {
        statistics.push(MetricStatistic::Mean);
    }

    let month = &request.filters.month;
    for (name, invalid) in [
        ("month", month.list.iter().flatten().any(|d| d.day() != 1)),
        ("month_from", month.from.is_some_and(|d| d.day() != 1)),
        ("month_to", month.to.is_some_and(|d| d.day() != 1)),
    ] {
        if invalid {
            faults.add(
                MetricFaultCode::InvalidPeriod,
                name,
                None,
                "Use the first day of a calendar month.".into(),
                None,
            );
        }
    }
    let filters = request.filters.used();
    let grouped = by.iter().map(|row| ("by", *row));
    let used: Vec<_> = grouped
        .chain(filters.iter().map(|(name, row, _)| (*name, *row)))
        .collect();
    for metric in &metrics {
        let possible = metric.dimensions();
        // Factory and site totals may have days even if item rows have weeks only.
        let stored = if metric.key == STOCK_VALUE
            && metric.choice == Some("value")
            && tables.item_weeks
            && !tables.items
            && used.iter().any(|(_, d)| *d == Dimension::Item)
        {
            ITEM_WEEKS
        } else {
            metric.recorded(tables)
        };
        if metric.weeks_only(tables)
            && let Some((field, _)) = used.iter().find(|(_, d)| *d == Dimension::Month)
        {
            faults.add(
                MetricFaultCode::NotRecorded,
                field,
                Some(metric),
                WEEKS_ONLY.into(),
                Some(keys(stored)),
            );
            continue;
        }
        if metric.choice.is_some() && stored.is_empty() {
            let allowed = units::options(metric)
                .filter(|m| !m.recorded(tables).is_empty())
                .filter_map(|m| m.choice)
                .collect();
            faults.add(
                MetricFaultCode::NotRecorded,
                "unit",
                Some(metric),
                metric.reason(tables).into(),
                Some(allowed),
            );
            continue;
        }
        for (field, dimension) in &used {
            let key = dimension.key();
            if *dimension == Dimension::BaseUnit
                && *field != "by"
                && possible.contains(&Dimension::Item)
            {
                if !tables.facts {
                    faults.add(
                        MetricFaultCode::NotRecorded,
                        field,
                        Some(metric),
                        crate::facts::ITEMS.into(),
                        None,
                    );
                }
                continue;
            }
            if metric.weekly() && !tables.center_days && *dimension == Dimension::Day {
                faults.add(
                    MetricFaultCode::NotRecorded,
                    field,
                    Some(metric),
                    "This run saved weeks only.".into(),
                    Some(keys(stored)),
                );
            } else if !possible.contains(dimension) {
                let allowed = dimension_keys(possible);
                let label = metric.label;
                let message = format!(
                    "{label} has no dimension {key}. Possible are {}.",
                    list(&allowed)
                );
                let code = MetricFaultCode::UnsupportedDimension;
                faults.add(code, field, Some(metric), message, Some(allowed));
            } else if !stored.contains(dimension) {
                let allowed = dimension_keys(stored);
                let possible = if allowed.is_empty() {
                    String::new()
                } else {
                    format!(" Possible are {}.", list(&allowed))
                };
                let message = format!("{}{possible}", metric.reason(tables));
                let code = MetricFaultCode::NotRecorded;
                faults.add(code, field, Some(metric), message, Some(allowed));
            }
        }
        if metric.choice.is_some()
            && metric.key == STOP_OPEN_HOURS
            && !tables.center_days
            && !metric.cost()
            && used.iter().any(|(_, d)| *d == Dimension::Week)
            && !by.contains(&Dimension::WorkCenter)
            && !request.filters.ids.contains_key(&Dimension::WorkCenter)
        {
            let message = "Weekly stops need one work center or a row per work center. Shared stops have no weekly factory total.";
            faults.add(
                MetricFaultCode::IncompatibleDimensions,
                "by",
                Some(metric),
                message.into(),
                Some(vec!["work_center"]),
            );
        }
        let required = metric.required(sizes.conditions > 1);
        for dimension in required.iter().chain(metric.single_value()) {
            let mut filter = filters.iter().filter(|(_, row, _)| row == dimension);
            let possible = match filter.next() {
                Some((_, _, count)) => *count == Some(1),
                None => !required.contains(dimension),
            };
            if !possible && !by.contains(dimension) {
                let key = dimension.key();
                let name = dimension.label().to_lowercase();
                let message = format!("Add {key} to by, or select one {name}.");
                let code = MetricFaultCode::MissingDimension;
                faults.add(code, key, Some(metric), message, None);
            }
        }
        // Rows of single trials already gave the fault about stat.
        for statistic in statistics.iter().filter(|_| !single) {
            let possible = [metric.statistics(), metric.total_statistics()].concat();
            if !possible.contains(statistic) {
                let allowed: Vec<_> = possible.iter().map(|row| row.key()).collect();
                let message = format!(
                    "{} has no statistic {}. Possible are {}.",
                    metric.label,
                    statistic.key(),
                    list(&allowed)
                );
                let code = MetricFaultCode::UnsupportedStatistic;
                faults.add(code, "stat", Some(metric), message, Some(allowed));
            }
        }
    }

    if !single {
        check_totals(request, &by, &statistics, &mut faults);
    }
    let base = check_base(request, sizes, &metrics, single, &mut faults);
    let statistics = (!single).then_some(statistics);
    let mut possible = BTreeMap::new();
    for (place, dimension) in by.iter().enumerate() {
        possible.insert(dimension.key().to_owned(), SortKey::Dimension(place));
    }
    for (place, metric) in metrics.iter().enumerate() {
        for (number, name) in statistic_names(statistics.as_deref()).iter().enumerate() {
            let key = format!("{}.{name}", metric.key);
            for (prefix, part) in [("difference", Part::Difference), ("percent", Part::Percent)] {
                let counted = *name == MetricStatistic::Count.key();
                let of_trials = base.is_some_and(|base| base.difference == DifferenceType::ByTrial);
                if base.is_some() && (!counted || (part == Part::Difference && of_trials)) {
                    let key = format!("{prefix}.{key}");
                    possible.insert(key, SortKey::Value(place, number, part));
                }
            }
            possible.insert(key, SortKey::Value(place, number, Part::Shown));
        }
    }
    let mut sort = Vec::with_capacity(request.sort.len());
    for text in &request.sort {
        let (key, descending) = match text.strip_prefix('-') {
            Some(key) => (key, true),
            None => (text.as_str(), false),
        };
        match possible.get(key) {
            Some(found) => sort.push((*found, descending)),
            None if base.is_none() && is_difference(key) => {
                faults.missing_base("sort");
            }
            None => {
                let allowed: Vec<_> = possible.keys().map(String::as_str).collect();
                let message = format!("The answer has no {key} to sort by.");
                let code = MetricFaultCode::UnsupportedSort;
                faults.add(code, "sort", None, message, Some(allowed));
            }
        }
    }
    if !faults.0.is_empty() {
        return Err(faults.0);
    }
    // A class absent on one side can still have a nonzero denominator there.
    let keeps_empty = base.is_some()
        && metrics
            .iter()
            .any(|m| m.key == LINES_DUE && m.unit == MetricUnit::Percent);
    Ok(Query {
        metrics,
        by,
        statistics,
        filters: request.filters.clone(),
        keeps_empty,
        count_by: None,
        base,
        sort,
        limit: usize::try_from(request.limit).unwrap_or(usize::MAX),
        offset: usize::try_from(request.offset).unwrap_or(usize::MAX),
    })
}

/// Checks the rules of the statistics that only a total has.
fn check_totals(
    request: &MetricRequest,
    by: &[Dimension],
    statistics: &[MetricStatistic],
    faults: &mut Faults,
) {
    let allowed = || Some(ALL_OF_ROWS.iter().map(|row| row.key()).collect());
    let mut add = |message: &str| {
        let code = MetricFaultCode::UnsupportedStatistic;
        faults.add(code, "stat", None, message.into(), allowed());
    };
    let is_total = |row: &Dimension| matches!(row, Dimension::Policy | Dimension::Condition);
    let totals = by.iter().all(is_total);
    let range = [MetricStatistic::MeanLow, MetricStatistic::MeanHigh];
    if statistics.iter().any(|row| range.contains(row)) {
        if !totals {
            add(
                "The range of the mean is only possible for run totals. Use only policy and condition in by.",
            );
        }
        if request.difference == Some(DifferenceType::OfStatistics) {
            add("The range of the mean needs the difference in each trial. Use by_trial.");
        }
    }
    if statistics.contains(&MetricStatistic::DistanceToBest) {
        if !totals || !by.contains(&Dimension::Policy) {
            add(
                "The distance to the best policy is only possible for run totals. Use policy in by, and nothing else except condition.",
            );
        }
        if request.base_policy.is_some() || request.base_condition.is_some() {
            add("The distance to the best policy has its own base. Remove the base.");
        }
        if request.filters.trial.is_some() {
            add(
                "The distance to the best policy uses the mean of all trials. Remove the filter trial.",
            );
        }
    }
}

/// Checks the base of a request, or returns nothing if it has none.
fn check_base(
    request: &MetricRequest,
    sizes: Sizes,
    metrics: &[&Metric],
    single: bool,
    faults: &mut Faults,
) -> Option<Base> {
    for (field, noun, number, most) in [
        ("base_policy", "policy", request.base_policy, sizes.policies),
        (
            "base_condition",
            "condition",
            request.base_condition,
            sizes.conditions,
        ),
    ] {
        // Every difference to an unknown base is wrong, so this is not an empty answer.
        let known = |number: u32| usize::try_from(number).is_ok_and(|n| (1..=most).contains(&n));
        if let Some(number) = number.filter(|number| !known(*number)) {
            let allowed: Vec<_> = (1..=most).map(|number| number.to_string()).collect();
            let allowed = allowed.iter().map(String::as_str).collect();
            let message = format!("The base has no {noun} {number}.");
            let code = MetricFaultCode::UnknownBase;
            faults.add(code, field, None, message, Some(allowed));
        }
    }
    if request.base_policy.is_none() && request.base_condition.is_none() {
        if request.difference.is_some() {
            faults.missing_base("difference");
        }
        return None;
    }
    let difference = request.difference.unwrap_or_default();
    if single && difference == DifferenceType::OfStatistics {
        faults.add(
            MetricFaultCode::UnsupportedDifference,
            "difference",
            None,
            "Rows by trial have single values. Use by_trial, or remove trial from by.".into(),
            Some(vec![DifferenceType::ByTrial.key()]),
        );
    }
    for metric in metrics {
        if !metric.differences().contains(&difference) {
            let possible = metric.differences().iter().map(|row| row.key());
            faults.add(
                MetricFaultCode::NotComparable,
                "difference",
                Some(metric),
                format!("{} has only a mean over all trials.", metric.label),
                Some(possible.collect()),
            );
        }
    }
    Some(Base {
        policy: request.base_policy,
        condition: request.base_condition,
        difference,
    })
}

/// Returns the names of the values in a row of the answer.
fn statistic_names(statistics: Option<&[MetricStatistic]>) -> Vec<&'static str> {
    match statistics {
        Some(rows) => rows.iter().map(|row| row.key()).collect(),
        None => vec!["value"],
    }
}

/// Reads metrics of a completed run.
///
/// Dated purchases use the order, first receipt or arrival date of the measure.
/// A complete recording with no vendors gives zero orders in each factory period.
/// Job reasons use completion days. Lost parts and work use the day of the loss.
/// Undated totals retain the original rounding. Only complete daily recordings
/// can supply a month, even if a weekly total is available.
///
/// # Errors
///
/// Returns [an unknown run](Error::is_unknown_run),
/// [a run without results](Error::is_run_without_results),
/// [a request that is not possible](Error::is_invalid_metric_request) with
/// [every fault](Error::metric_faults), or a database failure.
pub async fn read_metrics(
    pool: &PgPool,
    run: Uuid,
    request: &MetricRequest,
) -> Result<MetricAnswer, Error> {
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
    let query = check(request, tables, sizes, true);
    let query = query.map_err(crate::error::invalid_metric_request)?;
    let answer = read::answer(&mut tx, &record, tables, query).await?;
    tx.commit().await?;
    Ok(answer)
}
