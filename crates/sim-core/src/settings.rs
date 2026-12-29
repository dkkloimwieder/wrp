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

use crate::registry::{self, Place};
use crate::{SimError, error};

mod conditions;
mod extra_hours;
mod items;
mod start;
mod variants;

pub use crate::random::Distribution;
pub use conditions::{Condition, STORED_DATA};
pub use extra_hours::{ExtraHours, MAX_EXTRA_HOURS};
pub use items::{
    ByGroup, Change, ItemChanges, ItemEntry, ItemGroup, ItemSettings, MAX_ITEM_ENTRIES,
    PlanningChoice,
};
pub use start::{
    DEFAULT_PEAK_DAYS, DEFAULT_QUANTITY, DataSetChoice, GENERATORS, GeneratedOrders,
    GeneratedStock, Generator, OrdersFrom, StartPreset, StockFrom,
};
pub use variants::{
    EQUAL_VARIANT, EventChoice, EventKey, EventVariants, Events, LOW_ABOVE_HIGH, LateVariant,
    OutageVariant, Range, StopVariant,
};

/// Most trials of a run.
const MAX_TRIALS: u32 = 1_000;
/// Most policies of a run.
pub const MAX_POLICIES: usize = 1_000;
/// Keep the former maximum work of 50 cases with 1,000 trials and 4,016 schedules each.
pub const MAX_REPLANS: u64 = 200_800_000;
/// Most simulated days, warm-up included, without the extra days.
const MAX_DAYS: u32 = 3_650;
/// Counted days of a run that names none.
pub const DEFAULT_DAYS: u32 = 90;
/// Highest number of extra days, one complete year.
///
/// Each yearly closure is then in the extra days. A line that is still open after a
/// year waits for something that does not come.
const MAX_EXTRA_DAYS: u32 = 366;
/// Highest seed. A web page reads a JSON number exactly up to this value.
const MAX_SEED: u64 = (1 << 53) - 1;
/// Most cases of a run. A case is one policy in one condition.
pub const MAX_CASES: usize = 1_000;
/// Release window of a new run that names none.
///
/// A policy with more days between two plans uses that number of days.
pub const DEFAULT_RELEASE_DAYS: u32 = 7;
/// Days between two schedules of a new run that names none.
pub const DEFAULT_SCHEDULE_DAYS: u32 = 1;
/// Priority rule of a new run that names none.
///
/// Change only this line for another default. The input, the settings list and the API
/// document read it. A stored run always names its rule, and [Policy::new] keeps the rule of
/// an old run.
pub const DEFAULT_PRIORITY_RULE: PriorityRule = PriorityRule::DueDate;
/// Most characters of a name of a policy or a condition. Two long labels fit.
const MAX_NAME: usize = 200;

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
    #[serde(default = "default_days")]
    pub days: u32,
    /// Most calendar days after the counted days in which a trial waits for its open lines.
    ///
    /// A trial ends as soon as every counted line is shipped. Zero ends each trial with
    /// the last counted day.
    #[serde(default = "default_extra_days")]
    pub max_extra_days: u32,
    /// Holding cost of one year in percent of the stock value. Absent means the system setting.
    ///
    /// No decision reads it.
    #[serde(
        default,
        with = "rust_decimal::serde::str_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub holding_cost_pct: Option<Decimal>,
    /// Repetitions of each policy with other random events.
    #[serde(default = "one")]
    pub trials: u32,
    /// Start value of the random events.
    #[serde(default)]
    pub seed: u64,
    /// Worker threads. Absent means the number of processors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<u32>,
    /// One choice that filled the omitted values of the generated orders and stock.
    #[serde(default)]
    pub start_preset: Option<StartPreset>,
    /// Where all orders come from. The choice is the same for all policies and conditions.
    #[serde(default)]
    pub orders_from: OrdersFrom,
    /// Settings of the generated orders. Present only with generated orders.
    #[serde(default)]
    pub generated_orders: Option<GeneratedOrders>,
    /// The data set of the orders. Present only with orders of a data set.
    #[serde(default)]
    pub orders_data_set: Option<DataSetChoice>,
    /// Where the opening stock comes from. Read it with [Self::effective_stock_from].
    #[serde(default)]
    pub stock_from: Option<StockFrom>,
    /// Settings of the generated stock. Present only with generated stock.
    #[serde(default)]
    pub generated_stock: Option<GeneratedStock>,
    /// The data set of the stock. Present only with stock of a data set.
    #[serde(default)]
    pub stock_data_set: Option<DataSetChoice>,
    /// Policies to compare. The first one is the base of the comparison.
    pub policies: Vec<Policy>,
    /// Outside conditions. Each policy runs in each of them.
    ///
    /// The list is never empty. An omitted or empty list in JSON gives one
    /// entry with the name [STORED_DATA] and without a change. A run needs the
    /// matrix of these entries and the event variants, see [crate::matrix].
    #[serde(
        default = "conditions::stored_data",
        deserialize_with = "conditions::read_list"
    )]
    pub conditions: Vec<Condition>,
    /// Variants of the random events. An event without a variant never happens.
    #[serde(default)]
    pub event_variants: EventVariants,
}

/// One set of planning rules.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// Unique name in the results.
    pub name: String,
    /// Days from one plan to the next.
    #[serde(default = "one")]
    pub replan_days: u32,
    /// Days from one schedule to the next. Each plan also makes a new schedule.
    ///
    /// Absent means the days between two plans. Read it with [Self::effective_schedule_days].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_days: Option<u32>,
    /// Days before its release date at which a planned work order becomes a real job.
    ///
    /// Zero and absent mean at its start. Read it with [Self::effective_release_days].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_days: Option<u32>,
    /// Finish dates and hours that MRP uses for released jobs.
    ///
    /// Absent in a stored policy means the original plan. Read it with [Self::effective_released_work_dates].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_work_dates: Option<ReleasedWorkDates>,
    /// Whether a released order runs with fewer units if units that it waits for are lost.
    ///
    /// Absent means no. Read it with [Self::effective_short_production].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_short_production: Option<bool>,
    /// Calendar days that each plan covers.
    #[serde(default = "default_display_horizon")]
    pub display_horizon_days: u32,
    /// Grouping of needs. Absent means the system setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combine_days: Option<CombineDays>,
    /// Start of a grouping window. Absent uses the system setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combine_start: Option<mrp_core::CombineStart>,
    /// Calendar days to look ahead for open orders.
    #[serde(
        default,
        deserialize_with = "tolerance",
        skip_serializing_if = "Option::is_none"
    )]
    pub open_order_tolerance_days: Option<Option<u32>>,
    /// One day or a week of capacity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_period_days: Option<u32>,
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
    /// Working days of the site between the end of a lot and its receipt, for lots that
    /// cover sales or forecasts. Absent means the system setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_buffer_days: Option<u32>,
    /// Calendar days that a lot may start before its release date, or -1 for no limit.
    #[serde(default)]
    pub max_days_early: i32,
    /// Parts that a job needs before it starts.
    #[serde(default)]
    pub material_scope: MaterialScope,
    /// Which MRP assignments bind a schedule.
    #[serde(default)]
    pub supply_links: sched_core::shared::SupplyLinks,
    /// Order in which the scheduler places work.
    #[serde(default = "default_priority_rule")]
    pub priority_policy: PriorityRule,
    /// Forecast that MRP uses.
    #[serde(default = "default_scenario")]
    pub forecast_scenario: String,
    /// Changes of the stored item settings.
    #[serde(default, skip_serializing_if = "ItemSettings::is_empty")]
    pub item_settings: ItemSettings,
    /// Which vendor MRP prefers for an item with several purchase sources.
    #[serde(default)]
    pub vendor_choice: VendorChoice,
    /// Work centers with longer days in the factory and in the plans of this policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_hours: Vec<ExtraHours>,
}

fn one() -> u32 {
    1
}

fn default_days() -> u32 {
    DEFAULT_DAYS
}

fn default_extra_days() -> u32 {
    180
}

// The default of a normal MRP run.
fn default_display_horizon() -> u32 {
    180
}

fn default_priority_rule() -> PriorityRule {
    DEFAULT_PRIORITY_RULE
}

fn default_scenario() -> String {
    "baseline".to_owned()
}

/// Finish dates and hours that MRP uses for released jobs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleasedWorkDates {
    /// The dates and hours of the plan that released the job.
    Planned,
    /// The dates and hours of the last schedule.
    #[default]
    Schedule,
}

/// Priority rules that the finite scheduler supports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorityRule {
    /// Earliest due date first.
    #[default]
    DueDate,
    /// Priority, then earliest due date in stored runs only.
    PriorityDueDate,
    /// Lowest critical ratio first.
    CriticalRatio,
    /// Earliest latest start first, see [PriorityPolicy::LatestStart].
    LatestStart,
}

impl PriorityRule {
    /// Returns the name of the rule in JSON.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::DueDate => "due_date",
            Self::PriorityDueDate => "priority_due_date",
            Self::CriticalRatio => "critical_ratio",
            Self::LatestStart => "latest_start",
        }
    }
}

impl From<PriorityRule> for PriorityPolicy {
    fn from(rule: PriorityRule) -> Self {
        match rule {
            PriorityRule::DueDate => Self::DueDate,
            PriorityRule::PriorityDueDate => Self::PriorityDueDate,
            PriorityRule::CriticalRatio => Self::CriticalRatio,
            PriorityRule::LatestStart => Self::LatestStart,
        }
    }
}

/// Order of the purchase sources of an item at a site.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VendorChoice {
    /// The stored priority.
    #[default]
    Stored,
    /// The lowest price first.
    Cheapest,
    /// The shortest lead time first.
    Fastest,
    /// The fewest days late on average first.
    MostReliable,
}

fn tolerance<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<u32>>, D::Error> {
    Option::deserialize(d).map(Some)
}

/// Grouping of needs for items that can only be made.
///
/// In JSON this is a number of days or the text `"item"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

/// What a fault of a setting is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultCode {
    /// A wrong type, a wrong value or an unknown name.
    InvalidSetting,
    /// The setting does not have this mode or this item group.
    UnsupportedMode,
    /// Two settings change the same thing.
    ConflictingSettings,
    /// The event that the setting needs has no variant.
    MissingEvent,
    /// The run has more policies in conditions than the limit.
    TooManyCases,
    /// The daily values of all items and work centers are too many to store.
    TooManyValues,
}

impl FaultCode {
    /// All codes in the order of the documents.
    pub const ALL: [Self; 6] = [
        Self::InvalidSetting,
        Self::UnsupportedMode,
        Self::ConflictingSettings,
        Self::MissingEvent,
        Self::TooManyCases,
        Self::TooManyValues,
    ];
}

/// One wrong setting.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct SettingFault {
    /// What the fault is about.
    pub code: FaultCode,
    /// Place of the value in the settings, for example `policies[1].capacity_limit_pct`.
    pub field: String,
    /// What the value must be. The text continues a sentence that starts with the field.
    pub message: String,
}

impl SettingFault {
    /// Creates the fault of a wrong type, a wrong value or an unknown name.
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: FaultCode::InvalidSetting,
            field: field.into(),
            message: message.into(),
        }
    }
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
            self.0.push(SettingFault::new(field, message));
        }
    }

    fn add(&mut self, code: FaultCode, field: String, message: String) {
        self.0.push(SettingFault {
            code,
            field,
            message,
        });
    }

    /// Checks a name against its own rules and the names before it.
    fn check_name<'a>(
        &mut self,
        name: &'a str,
        path: &str,
        limit: usize,
        names: &mut BTreeSet<&'a str>,
    ) {
        let empty = name.trim().is_empty();
        self.check(!empty, path, "must not be empty");
        self.check(
            empty || names.insert(name),
            path,
            "must differ from every other name",
        );
        self.check(
            name.chars().count() <= limit,
            path,
            format!("must have at most {limit} characters"),
        );
    }
}

/// Returns the fault of a run with too many cases, or nothing.
///
/// `list` is the field that makes the number too large if no event has several
/// variants.
#[must_use]
pub fn too_many_cases(
    policies: usize,
    conditions: usize,
    combinations: usize,
    list: &str,
) -> Option<SettingFault> {
    let cases = policies
        .saturating_mul(conditions)
        .saturating_mul(combinations);
    if cases <= MAX_CASES {
        return None;
    }
    let count = |number: usize, one: &str, many: &str| {
        let noun = if number == 1 { one } else { many };
        format!("{number} {noun}")
    };
    let mut factors = vec![
        count(policies, "policy", "policies"),
        count(conditions, "condition", "conditions"),
    ];
    let mut field = list;
    if combinations > 1 {
        factors.push(format!("{combinations} event combinations"));
        field = "event_variants";
    }
    let factors = factors.join(" * ");
    Some(SettingFault {
        code: FaultCode::TooManyCases,
        field: field.to_owned(),
        message: format!("gives {factors} = {cases} cases. The limit is {MAX_CASES}."),
    })
}

/// Reports the work above the limit before the counters narrow to 32 bits.
#[must_use]
pub fn work_fault(count: u64) -> Option<SettingFault> {
    (count > MAX_REPLANS).then(|| {
        SettingFault::new(
            "replans_total",
            format!("is {count}. The limit is {MAX_REPLANS}."),
        )
    })
}

impl RunSettings {
    /// Creates settings with the default of every other value.
    pub fn new(start_date: NaiveDate, policies: Vec<Policy>) -> Self {
        Self {
            start_date,
            warm_up_days: 0,
            days: DEFAULT_DAYS,
            max_extra_days: default_extra_days(),
            holding_cost_pct: None,
            trials: 1,
            seed: 0,
            threads: None,
            start_preset: None,
            orders_from: OrdersFrom::default(),
            generated_orders: None,
            orders_data_set: None,
            stock_from: None,
            generated_stock: None,
            stock_data_set: None,
            policies,
            conditions: conditions::stored_data(),
            event_variants: EventVariants::default(),
        }
    }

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
            self.holding_cost_pct.is_none_or(|pct| {
                (Decimal::ZERO..=Decimal::ONE_THOUSAND).contains(&pct) && pct.scale() <= 6
            }),
            "holding_cost_pct",
            "must be from 0 to 1000 with at most 6 decimal places",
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
        self.validate_start(&mut faults);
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
            faults.check_name(&policy.name, &path("name"), MAX_NAME, &mut names);
            policy.validate(path, &mut faults);
            // Results need the first date after the run, even if every plan ends earlier.
            let horizon = Days::new(policy.display_horizon_days.into());
            faults.check(
                end_date.is_none_or(|end| end.checked_add_days(horizon).is_some()),
                path("display_horizon_days"),
                "goes past the last supported date",
            );
        }
        faults.check(
            !self.conditions.is_empty(),
            "conditions",
            "must have at least 1 entry",
        );
        // The names of the matrix come from the program, so they have no limit.
        let made = self
            .conditions
            .iter()
            .any(|c| !c.event_variants.0.is_empty());
        let limit = if made { usize::MAX } else { MAX_NAME };
        let mut names = BTreeSet::new();
        for (index, condition) in self.conditions.iter().enumerate() {
            let path = format!("conditions[{index}]");
            faults.check_name(&condition.name, &format!("{path}.name"), limit, &mut names);
            condition.validate(&path, &mut faults);
        }
        self.event_variants.validate(&mut faults);
        faults.check(
            !made || self.has_matrix(),
            "conditions",
            "must name one variant of each event",
        );
        self.check_needed_events(&mut faults);
        // Too many policies have a fault already.
        if self.policies.len() <= MAX_POLICIES {
            let combinations = if made {
                1
            } else {
                self.event_variants.combinations()
            };
            let (policies, conditions) = (self.policies.len(), self.conditions.len());
            let many = too_many_cases(policies, conditions, combinations, "conditions");
            if many.is_none()
                && self.trials <= MAX_TRIALS
                && self.simulated_days() <= MAX_DAYS.into()
                && self.max_extra_days <= MAX_EXTRA_DAYS
                && let Some(count) = self
                    .replans()
                    .and_then(|total| total.checked_mul(u64::try_from(combinations).ok()?))
                && let Some(fault) = work_fault(count)
            {
                faults.0.push(fault);
            }
            faults.0.extend(many);
        }
        if faults.0.is_empty() {
            Ok(())
        } else {
            Err(error::invalid_settings(faults.0))
        }
    }

    // A planner that expects scrap or extra parts makes no sense without the real event.
    fn check_needed_events(&self, faults: &mut Faults) {
        for (index, policy) in self.policies.iter().enumerate() {
            for key in policy.item_settings.keys() {
                let setting = registry::setting(Place::ItemSettings, key);
                let event = setting.and_then(|setting| setting.needs_event);
                if let Some(event) = event.filter(|event| self.event_variants.count(*event) == 0) {
                    let label = registry::event(event).label;
                    faults.add(
                        FaultCode::MissingEvent,
                        format!("policies[{index}].item_settings.{key}"),
                        format!("needs at least one variant of the event {label}"),
                    );
                }
            }
        }
    }

    /// Returns whether every condition names one variant of each event that is on.
    ///
    /// Without variants this is always true.
    pub fn has_matrix(&self) -> bool {
        let mut conditions = self.conditions.iter();
        conditions.all(|condition| self.event_variants.fits(&condition.event_variants))
    }

    /// Returns the number of cases. A case is one policy in one condition.
    ///
    /// Before the matrix of the event variants, this is the number without them.
    pub fn cases(&self) -> usize {
        self.policies.len().saturating_mul(self.conditions.len())
    }

    /// Returns the random events of the condition at this position.
    pub fn events_of(&self, condition: usize) -> Events {
        let condition = self.conditions.get(condition);
        condition.map_or_else(Events::default, |condition| {
            self.event_variants.choose(&condition.event_variants)
        })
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

    /// Iterates over the dates on which a policy can make a schedule, extra days included.
    ///
    /// Each plan makes one, and the days until the next schedule count again from it. So
    /// every date of [Self::replan_dates] is also here.
    pub fn schedule_dates(&self, policy: &Policy) -> impl Iterator<Item = NaiveDate> + use<> {
        let (start, days) = (self.start_date, self.most_days());
        let replan = u64::from(policy.replan_days.max(1));
        let schedule = schedule_step(policy);
        (0..days)
            .filter(move |day| (day % replan).is_multiple_of(schedule))
            .map_while(move |day| start.checked_add_days(Days::new(day)))
    }

    /// Returns the number of schedules that a policy can make in one trial with all extra days.
    ///
    /// A plan always comes with a schedule, so this is also the number of days with a plan
    /// or a schedule. The totals and the progress count with it.
    pub fn plans(&self, policy: &Policy) -> u64 {
        schedules_in(self.most_days(), policy)
    }

    /// Returns the number of MRP runs that a policy can make in one trial with all extra days.
    pub fn mrp_runs(&self, policy: &Policy) -> u64 {
        mrp_runs_in(self.most_days(), policy)
    }

    /// Returns the number of schedules that a policy makes in one trial until the last
    /// counted day.
    pub fn counted_schedules(&self, policy: &Policy) -> u64 {
        schedules_in(self.simulated_days(), policy)
    }

    /// Returns the MRP runs of all cases and trials until the last counted day.
    ///
    /// Returns `None` if the number is too large. Valid settings always have a number.
    pub fn counted_mrp_runs(&self) -> Option<u64> {
        self.sum_of(|policy| mrp_runs_in(self.simulated_days(), policy))
    }

    /// Returns the schedules of all cases and trials until the last counted day.
    ///
    /// Every completed run makes them, so an estimate of its time counts them. The extra
    /// days are not in it, because nobody knows how many a trial needs.
    pub fn counted_replans(&self) -> Option<u64> {
        self.sum_of(|policy| self.counted_schedules(policy))
    }

    /// Returns the schedules of all cases and trials if each trial uses all extra days.
    ///
    /// Returns `None` if the number is too large. Valid settings always have a number.
    pub fn replans(&self) -> Option<u64> {
        self.sum_of(|policy| self.plans(policy))
    }

    fn sum_of(&self, count: impl Fn(&Policy) -> u64) -> Option<u64> {
        self.policies
            .iter()
            .try_fold(0_u64, |sum, policy| sum.checked_add(count(policy)))?
            .checked_mul(u64::try_from(self.conditions.len()).ok()?)?
            .checked_mul(self.trials.into())
    }
}

fn mrp_runs_in(days: u64, policy: &Policy) -> u64 {
    days.div_ceil(policy.replan_days.max(1).into())
}

// The last interval between two plans can end early with the run.
fn schedules_in(days: u64, policy: &Policy) -> u64 {
    let replan = u64::from(policy.replan_days.max(1));
    let (complete, rest) = (days / replan, days % replan);
    complete * policy.schedules_per_mrp_run() + rest.div_ceil(schedule_step(policy))
}

fn schedule_step(policy: &Policy) -> u64 {
    policy.effective_schedule_days().max(1).into()
}

impl Policy {
    /// Creates a policy with a name and the default of every other setting.
    ///
    /// The settings of the release and the short production are absent, so the policy works
    /// as in a run from before these settings.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            replan_days: one(),
            schedule_days: None,
            release_days: None,
            released_work_dates: Some(ReleasedWorkDates::Schedule),
            allow_short_production: None,
            display_horizon_days: default_display_horizon(),
            combine_days: None,
            combine_start: None,
            open_order_tolerance_days: None,
            capacity_period_days: None,
            plan_capacity: None,
            capacity_limit_pct: None,
            capacity_buffer_days: None,
            max_days_early: 0,
            material_scope: MaterialScope::default(),
            supply_links: Default::default(),
            priority_policy: PriorityRule::default(),
            forecast_scenario: default_scenario(),
            item_settings: ItemSettings::default(),
            vendor_choice: VendorChoice::default(),
            extra_hours: Vec::new(),
        }
    }

    /// Returns the days from one schedule to the next.
    ///
    /// Without a value this is the behavior of an old run: only a plan makes a schedule.
    #[must_use]
    pub fn effective_schedule_days(&self) -> u32 {
        self.schedule_days.unwrap_or(self.replan_days)
    }

    /// Returns the number of schedules from one plan to the next. The first one comes with
    /// the plan.
    #[must_use]
    pub fn schedules_per_mrp_run(&self) -> u64 {
        u64::from(self.replan_days.max(1)).div_ceil(schedule_step(self))
    }

    /// Returns the days before the release date at which a work order becomes a real job.
    ///
    /// Without a value this is the behavior of an old run: a job is real at its start.
    #[must_use]
    pub fn effective_release_days(&self) -> u32 {
        self.release_days.unwrap_or(0)
    }

    /// Returns which dates and hours MRP uses for released jobs.
    #[must_use]
    pub fn effective_released_work_dates(&self) -> ReleasedWorkDates {
        self.released_work_dates
            .unwrap_or(ReleasedWorkDates::Planned)
    }

    /// Returns whether released orders run with fewer units if units below them are lost.
    ///
    /// Without a value this is the behavior of an old run: the orders wait until the units
    /// are made again.
    #[must_use]
    pub fn effective_short_production(&self) -> bool {
        self.allow_short_production.unwrap_or(false)
    }

    fn validate(&self, path: impl Fn(&str) -> String, faults: &mut Faults) {
        faults.check(self.priority_policy != PriorityRule::PriorityDueDate, path("priority_policy"), "priority_due_date is only available in stored runs. Choose due_date, critical_ratio or latest_start.");
        faults.check(
            self.replan_days >= 1,
            path("replan_days"),
            "must be at least 1",
        );
        // Otherwise a need between two plans could be in neither of them.
        let label = registry::setting(Place::Policy, "replan_days")
            .map_or("replan_days", |setting| setting.label);
        faults.check(
            self.schedule_days != Some(0),
            path("schedule_days"),
            "must be at least 1",
        );
        // An interval of zero days between two plans is a fault already.
        faults.check(
            self.replan_days == 0 || self.effective_schedule_days() <= self.replan_days,
            path("schedule_days"),
            format!("must be at most {label}"),
        );
        // Otherwise the released work ends before the next plan releases more.
        let release = self.effective_release_days();
        faults.check(
            release == 0 || release >= self.replan_days,
            path("release_days"),
            format!("must be 0 or at least {label}"),
        );
        faults.check(
            self.display_horizon_days >= self.replan_days.max(1),
            path("display_horizon_days"),
            format!("must be at least {label}"),
        );
        faults.check(
            self.capacity_limit_pct
                .is_none_or(|pct| (Decimal::ONE..=Decimal::ONE_HUNDRED).contains(&pct)),
            path("capacity_limit_pct"),
            "must be from 1 to 100",
        );
        // The database stores day counts as 32-bit integers.
        faults.check(
            matches!(self.capacity_period_days, None | Some(1 | 7)),
            path("capacity_period_days"),
            "must be 1 or 7",
        );
        let combined = match self.combine_days {
            Some(CombineDays::Days(days)) => Some(days),
            Some(CombineDays::Item) | None => None,
        };
        for (name, days) in [
            ("release_days", self.release_days),
            ("combine_days", combined),
            (
                "open_order_tolerance_days",
                self.open_order_tolerance_days.flatten(),
            ),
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
        self.item_settings.validate(&path("item_settings"), faults);
        extra_hours::validate(&self.extra_hours, &path("extra_hours"), faults);
    }
}
