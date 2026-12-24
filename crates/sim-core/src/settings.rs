//! Settings of a simulation run and of its planning policies.
//!
//! The settings come from a JSON file. Unknown fields are errors, so a
//! misspelled name cannot change a run silently. Decimal values are text, as in
//! the Planning API.

use std::collections::BTreeSet;
use std::fmt;

use chrono::{Days, NaiveDate};
use rust_decimal::Decimal;
use sched_core::{PriorityPolicy, material::MaterialScope};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::{SimError, error};

/// Most trials of a run.
const MAX_TRIALS: u32 = 1_000;
/// Most policies of a run.
pub const MAX_POLICIES: usize = 50;
/// Most simulated days, warm-up included, without the extra days.
///
/// With the other limits a run has at most 200,800,000 replans, so every
/// counter fits a 32-bit integer.
const MAX_DAYS: u32 = 3_650;
/// Highest number of extra days, one complete year.
///
/// Each yearly closure is then in the extra days. A line that is still open after a
/// year waits for something that does not come.
const MAX_EXTRA_DAYS: u32 = 366;
/// Highest seed. A web page reads a JSON number exactly up to this value.
const MAX_SEED: u64 = (1 << 53) - 1;
/// Most items whose stock history a user can ask for.
pub const MAX_STOCK_ITEMS: usize = 100;
/// Most characters of a policy name.
const MAX_NAME: usize = 100;
/// Highest value of an event range, the same limit as in the event functions.
const MAX_EVENT_VALUE: u32 = 100_000;
/// Event values have at most this many decimal places.
const EVENT_SCALE: u32 = 6;

/// All inputs of a run except the data from the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSettings {
    /// First simulated date.
    pub start_date: NaiveDate,
    /// Simulated days before the results count.
    #[serde(default)]
    pub warm_up_days: u32,
    /// Counted days after the warm-up.
    pub days: u32,
    /// Most calendar days after the counted days in which a trial waits for its open lines.
    ///
    /// A trial ends as soon as every counted line is shipped. Zero ends each trial with
    /// the last counted day.
    #[serde(default = "default_extra_days")]
    pub max_extra_days: u32,
    /// Repetitions of each policy with other random events.
    #[serde(default = "one")]
    pub trials: u32,
    /// Start value of the random events.
    #[serde(default)]
    pub seed: u64,
    /// Worker threads. Absent means the number of processors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<u32>,
    /// Numbers of items whose stock history comes first.
    ///
    /// The items with sales follow until the limit of the history.
    #[serde(default)]
    pub stock_items: Vec<String>,
    /// Policies to compare. The first one is the base of the comparison.
    pub policies: Vec<Policy>,
    /// Random events. Absent means none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<Events>,
}

/// One set of planning rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// Unique name in the results.
    pub name: String,
    /// Days from one plan to the next.
    #[serde(default = "one")]
    pub replan_days: u32,
    /// Calendar days that each plan covers.
    #[serde(default = "default_display_horizon")]
    pub display_horizon_days: u32,
    /// Grouping of needs. Absent means the system setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combine_days: Option<CombineDays>,
    /// Whether MRP plans with capacity. Absent means the system setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_capacity: Option<bool>,
    /// Usable percent of the open hours. A limit on the work center wins.
    ///
    /// Absent means the system setting.
    #[serde(
        default,
        with = "rust_decimal::serde::str_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub capacity_limit_pct: Option<Decimal>,
    /// Days between the planned end of a lot and its need. Absent means the system setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_buffer_days: Option<u32>,
    /// Calendar days that a lot may start before its release date, or -1 for no limit.
    #[serde(default)]
    pub max_days_early: i32,
    /// Parts that a job needs before it starts.
    #[serde(default)]
    pub material_scope: MaterialScope,
    /// Order in which the scheduler places work.
    #[serde(default)]
    pub priority_policy: PriorityRule,
    /// Forecast that MRP uses.
    #[serde(default = "default_scenario")]
    pub forecast_scenario: String,
}

fn one() -> u32 {
    1
}

fn default_extra_days() -> u32 {
    180
}

// The default of a normal MRP run.
fn default_display_horizon() -> u32 {
    180
}

fn default_scenario() -> String {
    "baseline".to_owned()
}

/// Priority rules that the finite scheduler supports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorityRule {
    /// Earliest due date first.
    #[default]
    DueDate,
    /// Priority, then earliest due date.
    PriorityDueDate,
    /// Lowest critical ratio first.
    CriticalRatio,
}

impl From<PriorityRule> for PriorityPolicy {
    fn from(rule: PriorityRule) -> Self {
        match rule {
            PriorityRule::DueDate => Self::DueDate,
            PriorityRule::PriorityDueDate => Self::PriorityDueDate,
            PriorityRule::CriticalRatio => Self::CriticalRatio,
        }
    }
}

/// Grouping of needs for items that can only be made.
///
/// In JSON this is a number of days or the text `"item"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CombineDays {
    /// Use the planning policy of each item.
    Item,
    /// Combine needs within this many calendar days.
    Days(u32),
}

impl Serialize for CombineDays {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Item => serializer.serialize_str("item"),
            Self::Days(days) => serializer.serialize_u32(*days),
        }
    }
}

impl<'de> Deserialize<'de> for CombineDays {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl de::Visitor<'_> for Visitor {
            type Value = CombineDays;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a whole number of days or \"item\"")
            }

            fn visit_u64<E: de::Error>(self, days: u64) -> Result<CombineDays, E> {
                u32::try_from(days)
                    .map(CombineDays::Days)
                    .map_err(|_| E::invalid_value(de::Unexpected::Unsigned(days), &self))
            }

            fn visit_i64<E: de::Error>(self, days: i64) -> Result<CombineDays, E> {
                u32::try_from(days)
                    .map(CombineDays::Days)
                    .map_err(|_| E::invalid_value(de::Unexpected::Signed(days), &self))
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<CombineDays, E> {
                match text {
                    "item" => Ok(CombineDays::Item),
                    _ => Err(E::invalid_value(de::Unexpected::Str(text), &self)),
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// Random events. An absent event never happens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Events {
    /// Stations that stop and need a repair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub station_stops: Option<StationStopEvents>,
    /// Factor on the setup time of each operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_time_factor: Option<EventRange>,
    /// Factor on the run time of each operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_time_factor: Option<EventRange>,
    /// Purchases that arrive after their promised date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_purchases: Option<LateEvents>,
    /// Transfers that arrive after their promised date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_transfers: Option<LateEvents>,
    /// Factor on the BOM quantity without its allowance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_use_factor: Option<EventRange>,
    /// Percent of the started units that a lot loses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly_scrap_pct: Option<EventRange>,
}

/// Stops of every station.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StationStopEvents {
    /// Mean open hours from one repair to the next stop.
    #[serde(with = "rust_decimal::serde::str")]
    pub mean_open_hours: Decimal,
    /// Elapsed hours of a repair.
    pub repair_hours: EventRange,
}

/// Orders that arrive late.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LateEvents {
    /// Percent of the orders that are late.
    #[serde(with = "rust_decimal::serde::str")]
    pub percent: Decimal,
    /// Calendar days late, rounded to whole days and at least one.
    pub days: EventRange,
}

/// Low, likely and high value of a triangular distribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventRange {
    /// Lowest value.
    #[serde(with = "rust_decimal::serde::str")]
    pub low: Decimal,
    /// Most frequent value.
    #[serde(with = "rust_decimal::serde::str")]
    pub likely: Decimal,
    /// Highest value.
    #[serde(with = "rust_decimal::serde::str")]
    pub high: Decimal,
}

/// One wrong setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingFault {
    /// Place of the value in the settings, for example `policies[1].capacity_limit_pct`.
    pub field: String,
    /// What the value must be. The text continues a sentence that starts with the field.
    pub message: String,
}

impl fmt::Display for SettingFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.field, self.message)
    }
}

#[derive(Default)]
struct Faults(Vec<SettingFault>);

impl Faults {
    fn check(&mut self, valid: bool, field: impl Into<String>, message: impl Into<String>) {
        if !valid {
            self.0.push(SettingFault {
                field: field.into(),
                message: message.into(),
            });
        }
    }
}

impl RunSettings {
    /// Checks every setting and reports all faults together.
    ///
    /// The caller gives the most threads that it allows.
    ///
    /// # Errors
    ///
    /// Returns invalid settings with the path and the message of each fault.
    pub fn validate(&self, max_threads: u32) -> Result<(), SimError> {
        let mut faults = Faults::default();
        faults.check(self.days >= 1, "days", "must be at least 1");
        // The path names the value that can correct the fault.
        let (path, other) = if self.warm_up_days < MAX_DAYS {
            ("days", "warm_up_days")
        } else {
            ("warm_up_days", "days")
        };
        faults.check(
            self.simulated_days() <= MAX_DAYS.into(),
            path,
            format!("must be at most {MAX_DAYS} together with {other}"),
        );
        faults.check(
            self.max_extra_days <= MAX_EXTRA_DAYS,
            "max_extra_days",
            format!("must be at most {MAX_EXTRA_DAYS}"),
        );
        faults.check(
            (1..=MAX_TRIALS).contains(&self.trials),
            "trials",
            format!("must be from 1 to {MAX_TRIALS}"),
        );
        faults.check(
            self.threads
                .is_none_or(|threads| (1..=max_threads).contains(&threads)),
            "threads",
            format!("must be from 1 to {max_threads}"),
        );
        faults.check(
            (1..=MAX_POLICIES).contains(&self.policies.len()),
            "policies",
            format!("must have from 1 to {MAX_POLICIES} entries"),
        );
        faults.check(
            self.seed <= MAX_SEED,
            "seed",
            format!("must be at most {MAX_SEED}"),
        );
        faults.check(
            self.stock_items.len() <= MAX_STOCK_ITEMS,
            "stock_items",
            format!("must have at most {MAX_STOCK_ITEMS} entries"),
        );
        let mut numbers = BTreeSet::new();
        for (index, number) in self.stock_items.iter().enumerate() {
            faults.check(
                numbers.insert(number),
                format!("stock_items[{index}]"),
                "must differ from every other item",
            );
        }
        // Too many days are a fault already, so the date checks use the limit.
        let days = self.simulated_days().min(MAX_DAYS.into());
        let days = days + u64::from(self.max_extra_days.min(MAX_EXTRA_DAYS));
        let end_date = self.start_date.checked_add_days(Days::new(days));
        faults.check(
            end_date.is_some(),
            "start_date",
            "leaves no room for the days of the run",
        );
        let mut names = BTreeSet::new();
        for (index, policy) in self.policies.iter().enumerate() {
            let path = |name: &str| format!("policies[{index}].{name}");
            let empty = policy.name.trim().is_empty();
            faults.check(!empty, path("name"), "must not be empty");
            faults.check(
                empty || names.insert(policy.name.as_str()),
                path("name"),
                "must differ from every other name",
            );
            faults.check(
                policy.name.chars().count() <= MAX_NAME,
                path("name"),
                format!("must have at most {MAX_NAME} characters"),
            );
            policy.validate(path, &mut faults);
            // Results need the first date after the run, even if every plan ends earlier.
            let horizon = Days::new(policy.display_horizon_days.into());
            faults.check(
                end_date.is_none_or(|end| end.checked_add_days(horizon).is_some()),
                path("display_horizon_days"),
                "goes past the last supported date",
            );
        }
        if let Some(events) = &self.events {
            events.validate(&mut faults);
        }
        if faults.0.is_empty() {
            Ok(())
        } else {
            Err(error::invalid_settings(faults.0))
        }
    }

    /// Returns the number of simulated days, warm-up included and extra days not included.
    pub fn simulated_days(&self) -> u64 {
        u64::from(self.warm_up_days) + u64::from(self.days)
    }

    /// Returns the first date whose results count.
    ///
    /// Returns `None` past the last supported date. Valid settings always have a date.
    pub fn counted_from(&self) -> Option<NaiveDate> {
        self.start_date
            .checked_add_days(Days::new(self.warm_up_days.into()))
    }

    /// Returns the first date after the counted days.
    ///
    /// Returns `None` past the last supported date. Valid settings always have a date.
    pub fn end_date(&self) -> Option<NaiveDate> {
        self.start_date
            .checked_add_days(Days::new(self.simulated_days()))
    }

    /// Returns the first date after the last possible extra day.
    ///
    /// Returns `None` past the last supported date. Valid settings always have a date.
    pub fn last_date(&self) -> Option<NaiveDate> {
        self.start_date
            .checked_add_days(Days::new(self.most_days()))
    }

    fn most_days(&self) -> u64 {
        self.simulated_days() + u64::from(self.max_extra_days)
    }

    /// Iterates over the dates on which a policy can make a plan, extra days included.
    ///
    /// A valid policy replans at least every day of the run, so the step is positive.
    pub fn replan_dates(&self, policy: &Policy) -> impl Iterator<Item = NaiveDate> + use<> {
        let (start, days) = (self.start_date, self.most_days());
        (0..)
            .step_by(usize::try_from(policy.replan_days.max(1)).unwrap_or(usize::MAX))
            .take_while(move |day| *day < days)
            .map_while(move |day| start.checked_add_days(Days::new(day)))
    }

    /// Returns the replans of all policies and trials if each trial uses all extra days.
    ///
    /// Returns `None` if the number is too large. Valid settings always have a number.
    pub fn replans(&self) -> Option<u64> {
        let days = self.most_days();
        self.policies
            .iter()
            .try_fold(0_u64, |sum, policy| {
                sum.checked_add(days.div_ceil(policy.replan_days.max(1).into()))
            })?
            .checked_mul(self.trials.into())
    }
}

impl Policy {
    /// Creates a policy with a name and the default of every other setting.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            replan_days: one(),
            display_horizon_days: default_display_horizon(),
            combine_days: None,
            plan_capacity: None,
            capacity_limit_pct: None,
            capacity_buffer_days: None,
            max_days_early: 0,
            material_scope: MaterialScope::default(),
            priority_policy: PriorityRule::default(),
            forecast_scenario: default_scenario(),
        }
    }

    fn validate(&self, path: impl Fn(&str) -> String, faults: &mut Faults) {
        faults.check(
            self.replan_days >= 1,
            path("replan_days"),
            "must be at least 1",
        );
        // Otherwise a need between two plans could be in neither of them.
        faults.check(
            self.display_horizon_days >= self.replan_days.max(1),
            path("display_horizon_days"),
            "must be at least replan_days",
        );
        faults.check(
            self.capacity_limit_pct
                .is_none_or(|pct| (Decimal::ONE..=Decimal::ONE_HUNDRED).contains(&pct)),
            path("capacity_limit_pct"),
            "must be from 1 to 100",
        );
        // The database stores day counts as 32-bit integers.
        let combined = match self.combine_days {
            Some(CombineDays::Days(days)) => Some(days),
            Some(CombineDays::Item) | None => None,
        };
        for (name, days) in [
            ("combine_days", combined),
            ("capacity_buffer_days", self.capacity_buffer_days),
        ] {
            faults.check(
                days.is_none_or(|days| i32::try_from(days).is_ok()),
                path(name),
                format!("must be at most {}", i32::MAX),
            );
        }
        faults.check(
            self.max_days_early >= -1,
            path("max_days_early"),
            "must be at least -1",
        );
        faults.check(
            !self.forecast_scenario.trim().is_empty(),
            path("forecast_scenario"),
            "must not be empty",
        );
    }
}

impl Events {
    fn validate(&self, faults: &mut Faults) {
        let limit = Decimal::from(MAX_EVENT_VALUE);
        if let Some(stops) = &self.station_stops {
            let path = "events.station_stops.mean_open_hours";
            let mean = stops.mean_open_hours;
            faults.check(
                Decimal::ZERO < mean && mean <= limit,
                path,
                format!("must be above 0 and at most {limit}"),
            );
            check_places(path, mean, faults);
            stops
                .repair_hours
                .validate("events.station_stops.repair_hours", limit, faults);
        }
        for (path, factor) in [
            ("events.setup_time_factor", &self.setup_time_factor),
            ("events.run_time_factor", &self.run_time_factor),
            ("events.part_use_factor", &self.part_use_factor),
        ] {
            if let Some(range) = factor {
                range.validate(path, limit, faults);
            }
        }
        for (path, late) in [
            ("events.late_purchases", &self.late_purchases),
            ("events.late_transfers", &self.late_transfers),
        ] {
            if let Some(late) = late {
                let hundred = Decimal::ONE_HUNDRED;
                check_value(&format!("{path}.percent"), late.percent, hundred, faults);
                late.days.validate(&format!("{path}.days"), limit, faults);
            }
        }
        if let Some(range) = &self.assembly_scrap_pct {
            range.validate("events.assembly_scrap_pct", Decimal::ONE_HUNDRED, faults);
        }
    }
}

impl EventRange {
    fn validate(&self, path: &str, limit: Decimal, faults: &mut Faults) {
        for (part, value) in [
            ("low", self.low),
            ("likely", self.likely),
            ("high", self.high),
        ] {
            check_value(&format!("{path}.{part}"), value, limit, faults);
        }
        faults.check(
            self.low <= self.likely && self.likely <= self.high,
            path,
            "must have low <= likely <= high",
        );
    }
}

fn check_value(path: &str, value: Decimal, limit: Decimal, faults: &mut Faults) {
    faults.check(
        (Decimal::ZERO..=limit).contains(&value),
        path,
        format!("must be from 0 to {limit}"),
    );
    check_places(path, value, faults);
}

fn check_places(path: &str, value: Decimal, faults: &mut Faults) {
    faults.check(
        value.normalize().scale() <= EVENT_SCALE,
        path,
        format!("must have at most {EVENT_SCALE} decimal places"),
    );
}
