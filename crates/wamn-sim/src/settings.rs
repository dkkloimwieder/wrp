//! Settings of a simulation from JSON, with every fault at once.
//!
//! The service and the command read the same document. An error of the JSON
//! reader names no field and stops at the first fault. So the document is first
//! compared with a description of its fields. Each value of a wrong type gets a
//! placeholder, and the rules of `sim_core` then check all other values.

use std::collections::BTreeSet;
use std::num::NonZero;
use std::thread::available_parallelism;

use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sim_core::matrix::matrix;
use sim_core::registry::{self, Place, SETTINGS, ValueType};
use sim_core::settings::{
    CombineDays, Condition, DEFAULT_SCHEDULE_DAYS, EQUAL_VARIANT, EventKey, FaultCode,
    LOW_ABOVE_HIGH, MAX_POLICIES, OrdersFrom, ReleasedWorkDates, RunSettings, SettingFault,
    StartPreset, StockFrom, too_many_cases,
};
use sqlx::{PgConnection, PgPool};

use crate::change::{self, decimal, read_change};
use crate::{Error, UsedDataSet, Vary, error, start_choice, start_read, vary, warm_up};

/// Most characters of a note.
const MAX_NOTE: usize = 500;

/// The settings of a new run as its user wrote them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulationSettings {
    /// A text that tells runs apart.
    pub note: Option<String>,
    /// All other settings. An absent value means a default.
    pub run: RunSettings,
    /// Settings that the run compares with several values.
    pub vary: Vec<Vary>,
    /// Whether the run has every pair of values of the two entries of `vary`.
    pub vary_combinations: bool,
    /// Whether the start calculates the warm-up from the lead times.
    ///
    /// The number in `run` then has no meaning.
    pub warm_up_omitted: bool,
    /// Fields of the start that the user left out and whose default depends on another value.
    pub start_from_default: Vec<&'static str>,
    /// The first run and the changes of a test. Absent for every other run.
    pub test: Option<Value>,
}

impl From<RunSettings> for SimulationSettings {
    /// Creates settings without a note and without `vary`. The warm-up is the one of the run.
    fn from(run: RunSettings) -> Self {
        Self {
            note: None,
            run,
            vary: Vec::new(),
            vary_combinations: false,
            warm_up_omitted: false,
            start_from_default: Vec::new(),
            test: None,
        }
    }
}

/// Settings with a value in place of every default.
///
/// The system settings are read only once. A later change has no effect on the
/// run, so its stored settings always describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompleteSettings {
    /// A text that tells runs apart.
    pub note: Option<String>,
    /// All other settings. The threads and every value of a policy are present.
    ///
    /// The conditions are the matrix of the entries and the event variants.
    pub run: RunSettings,
    /// The conditions before the matrix. A new start makes the same matrix from them.
    pub entries: Vec<Condition>,
    /// What the user wrote before `vary` made more entries. Absent without `vary`.
    pub generated_from: Option<Value>,
    /// For each policy, the settings that its user left out and whose default depends on
    /// another setting.
    pub from_default: Vec<Vec<&'static str>>,
    /// Fields of the start that the user left out and whose default depends on another value.
    pub start_from_default: Vec<&'static str>,
    /// The data sets that the run uses, with their names at the start.
    pub data_sets: Vec<UsedDataSet>,
    /// The first run and the changes of a test. Absent for every other run.
    pub test: Option<Value>,
    /// The planning time zone. The start data must have the same one.
    pub timezone: String,
    /// Preferred sales line date for all policies.
    pub sales_date: String,
}

struct Field {
    name: &'static str,
    required: bool,
    shape: Shape,
}

enum Shape {
    Text,
    Date,
    /// A decimal number as text, because JSON readers round a number.
    Decimal,
    /// A whole number with its lowest value and the highest one of its type.
    Whole(i64, i64),
    Flag,
    CombineDays,
    OneOf(&'static [&'static str]),
    Object(&'static [Field]),
    /// An object with every setting of a place in the registry.
    Settings(Place),
    /// An object with these fields and every change of a place in the registry.
    Changes(Place, &'static [Field]),
    List(&'static Shape),
    /// A value with its own reader.
    Any,
    /// An old field with the text that names the new one.
    Replaced(&'static str),
    /// An old field without an effect. A client can still send it, and old runs have it.
    Ignored,
}

const fn required(name: &'static str, shape: Shape) -> Field {
    Field {
        name,
        required: true,
        shape,
    }
}

const fn optional(name: &'static str, shape: Shape) -> Field {
    Field {
        name,
        required: false,
        shape,
    }
}

// The rules of sim_core set the real upper limits.
const DAYS: i64 = i32::MAX as i64;
const EXACT: i64 = (1 << 53) - 1;

const DISTRIBUTION: Field = optional(
    "distribution",
    Shape::OneOf(&["normal", "even", "long_tail"]),
);

const ENDS: Shape = Shape::Object(&[
    required("low", Shape::Decimal),
    required("high", Shape::Decimal),
]);

const RANGES: Shape = Shape::List(&Shape::Object(&[
    required("low", Shape::Decimal),
    required("high", Shape::Decimal),
    DISTRIBUTION,
]));

const LATE: Shape = Shape::List(&Shape::Object(&[
    required("percent", Shape::Decimal),
    required("days", ENDS),
    DISTRIBUTION,
]));

const STOPS: Shape = Shape::List(&Shape::Object(&[
    required("mean_open_hours", Shape::Decimal),
    required("repair_hours", ENDS),
    DISTRIBUTION,
]));

const OUTAGES: Shape = Shape::List(&Shape::Object(&[
    required("mean_days_between", Shape::Decimal),
    required("days", ENDS),
    DISTRIBUTION,
]));

const EVENT_VARIANTS: &[Field] = &[
    optional("setup_time_pct", RANGES),
    optional("run_time_pct", RANGES),
    optional("variable_consumption_pct", RANGES),
    optional("random_scrap_pct", RANGES),
    optional("late_purchases", LATE),
    optional("late_transfers", LATE),
    optional("station_stops", STOPS),
    optional("vendor_performance", Shape::List(&Shape::Flag)),
    optional("vendor_outages", OUTAGES),
];

const DATA_SET: Shape = Shape::Object(&[required("id", Shape::Text)]);

/// The old choice of the items with a stock history. Every run now has all items.
const STOCK_ITEMS: &str = "stock_items";

/// The old form of the random events. It has no equal form with two values.
const OLD_EVENTS: Field = optional("events", Shape::Replaced("is replaced by event_variants"));

/// An own change of one item. Its other fields are the settings of a group.
const ITEM_ENTRY: &[Field] = &[required("item", Shape::Text), required("site", Shape::Text)];

const ITEM_LIST: &[Field] = &[optional(
    "items",
    Shape::List(&Shape::Changes(Place::ItemSettings, ITEM_ENTRY)),
)];

const POLICY: &[Field] = &[
    required("name", Shape::Text),
    optional("replan_days", Shape::Whole(1, DAYS)),
    optional("schedule_days", Shape::Whole(1, DAYS)),
    optional("release_days", Shape::Whole(0, DAYS)),
    optional(
        "released_work_dates",
        Shape::OneOf(&["planned", "schedule"]),
    ),
    optional("allow_short_production", Shape::Flag),
    optional("display_horizon_days", Shape::Whole(1, DAYS)),
    optional("combine_days", Shape::CombineDays),
    optional("combine_start", Shape::OneOf(&["fixed", "first_need"])),
    optional("open_order_tolerance_days", Shape::Whole(0, DAYS)),
    optional("capacity_period_days", Shape::Whole(1, 7)),
    optional("plan_capacity", Shape::Flag),
    optional("capacity_limit_pct", Shape::Decimal),
    optional("capacity_buffer_days", Shape::Whole(0, DAYS)),
    optional("max_days_early", Shape::Whole(-1, DAYS)),
    optional("material_scope", Shape::OneOf(&["operation", "order"])),
    optional("supply_links", Shape::OneOf(&["shared", "fixed"])),
    optional(
        "priority_policy",
        Shape::OneOf(&["due_date", "critical_ratio", "latest_start"]),
    ),
    optional("forecast_scenario", Shape::Text),
    optional(
        "item_settings",
        Shape::Changes(Place::ItemSettings, ITEM_LIST),
    ),
    optional(
        "vendor_choice",
        Shape::OneOf(&["stored", "cheapest", "fastest", "most_reliable"]),
    ),
    optional(
        "extra_hours",
        Shape::List(&Shape::Object(&[
            required("work_center", Shape::Text),
            required("site", Shape::Text),
            required("hours", Shape::Decimal),
        ])),
    ),
];

const CONDITION: &[Field] = &[required("name", Shape::Text), OLD_EVENTS];

const RUN: &[Field] = &[
    optional("note", Shape::Text),
    required("start_date", Shape::Date),
    optional("warm_up_days", Shape::Whole(0, DAYS)),
    optional("days", Shape::Whole(1, DAYS)),
    optional("max_extra_days", Shape::Whole(0, DAYS)),
    optional("holding_cost_pct", Shape::Decimal),
    optional("trials", Shape::Whole(1, DAYS)),
    optional("seed", Shape::Whole(0, EXACT)),
    optional("threads", Shape::Whole(1, DAYS)),
    optional(STOCK_ITEMS, Shape::Ignored),
    optional(
        "start_preset",
        Shape::OneOf(&["steady", "seasonal", "demo"]),
    ),
    optional(
        "orders_from",
        Shape::OneOf(&["live", "generated", "data_set"]),
    ),
    optional("generated_orders", Shape::Settings(Place::GeneratedOrders)),
    optional("orders_data_set", DATA_SET),
    optional(
        "stock_from",
        Shape::OneOf(&["live", "generated", "data_set", "none"]),
    ),
    optional("generated_stock", Shape::Settings(Place::GeneratedStock)),
    optional("stock_data_set", DATA_SET),
    required("policies", Shape::List(&Shape::Object(POLICY))),
    optional(
        "conditions",
        Shape::List(&Shape::Changes(Place::Conditions, CONDITION)),
    ),
    OLD_EVENTS,
    optional("event_variants", Shape::Object(EVENT_VARIANTS)),
    optional("vary", Shape::Any),
    optional("vary_combinations", Shape::Flag),
];

/// What the first pass over the document found.
#[derive(Default)]
struct Found {
    faults: Vec<SettingFault>,
    /// Paths of the values that got a placeholder.
    placeholders: Vec<String>,
    // Decode each item directly. Never build a second JSON list for a policy.
    items: Vec<Vec<sim_core::settings::ItemEntry>>,
}

impl Found {
    fn replace(&mut self, path: &str, message: impl Into<String>, shape: &Shape) -> Value {
        self.faults.push(SettingFault::new(path, message));
        self.placeholders.push(path.to_owned());
        placeholder(shape)
    }
}

const MAX_ITEM_ENTRIES: usize = 200_000;

/// Count written entries plus first-policy entries times new policies for vary.
/// For a test, count selected entries times test policies plus every requested
/// change once, even an update or a work center. This can differ from stored rows.
pub(crate) fn check_entries(
    mut written: impl Iterator<Item = usize>,
    base: usize,
    copies: usize,
    changes: usize,
) -> Result<(), Error> {
    let count = base
        .checked_mul(copies)
        .and_then(|n| n.checked_add(changes))
        .and_then(|n| written.try_fold(n, usize::checked_add));
    if count.is_some_and(|n| n <= MAX_ITEM_ENTRIES) {
        return Ok(());
    }
    let total = count.map_or_else(|| format!("more than {}", usize::MAX), |n| n.to_string());
    let message = format!(
        "gives {total} item entries. The limit is {MAX_ITEM_ENTRIES}. A change for a group or for all items does not count."
    );
    Err(error::invalid_settings(vec![SettingFault::new(
        if changes == 0 { "policies" } else { "items" },
        message,
    )]))
}

pub(crate) fn item_count(policy: &Value) -> usize {
    policy["item_settings"]["items"]
        .as_array()
        .map_or(0, Vec::len)
}

/// Reads the settings of a run and reports every fault together.
///
/// In a list with too many policies or conditions, the entries after the first one
/// too many are not checked. So a wrong document can neither take much time nor give a
/// fault for each of its entries.
///
/// Null means the same as an omitted value.
///
/// # Errors
///
/// Returns [invalid settings](Error::is_invalid_settings).
/// [Error::setting_faults] names the field of each fault.
pub fn parse_settings(document: &Value) -> Result<SimulationSettings, Error> {
    let written = document["policies"]
        .as_array()
        .into_iter()
        .flatten()
        .map(item_count);
    check_entries(written, 0, 0, 0)?;
    parse_counted(document)
}

// A test has already counted its changes before building its policies.
pub(crate) fn parse_counted(document: &Value) -> Result<SimulationSettings, Error> {
    let mut found = Found::default();
    let mut fields = match document {
        Value::Object(fields) => read_object(fields, None, RUN, "", &mut found),
        _ => {
            return Err(error::invalid_settings(vec![SettingFault::new(
                "settings",
                "must be a JSON object",
            )]));
        }
    };
    let Found {
        mut faults,
        placeholders,
        items,
    } = found;
    let note = match fields.remove("note") {
        Some(Value::String(note)) => Some(note),
        _ => None,
    };
    if note
        .as_ref()
        .is_some_and(|note| note.chars().count() > MAX_NOTE)
    {
        faults.push(SettingFault::new(
            "note",
            format!("must have at most {MAX_NOTE} characters"),
        ));
    }
    let vary_combinations = fields.remove("vary_combinations") == Some(json!(true));
    let vary = vary::read(
        fields.remove("vary").as_ref(),
        vary_combinations,
        &mut faults,
    );
    let start_from_default = start_choice::Request {
        fields: &mut fields,
        placeholders: &placeholders,
        faults: &mut faults,
    }
    .fill();
    let warm_up_omitted = !fields.contains_key("warm_up_days");
    let mut run: RunSettings = serde_json::from_value(Value::Object(fields)).map_err(|source| {
        // The description of the fields accepts only values that this reader accepts.
        error::invalid_settings(vec![SettingFault::new("settings", source.to_string())])
    })?;
    for (policy, entries) in run.policies.iter_mut().zip(items) {
        policy.item_settings.items = entries;
    }
    if let Err(invalid) = run.validate(processors()) {
        // A rule must not judge a placeholder.
        let rules = invalid.setting_faults().iter();
        let replaced: BTreeSet<_> = placeholders.iter().map(String::as_str).collect();
        let parents: BTreeSet<_> = replaced.iter().flat_map(|path| prefixes(path)).collect();
        let real = rules.filter(|rule| !depends(rule, &replaced, &parents));
        // The lists of the run end after the first entry too many.
        let count = |list: &Value| list.as_array().map_or(1, Vec::len).max(1);
        let events = EventKey::ALL.into_iter();
        let events = events.map(|event| count(&document["event_variants"][event.key()]));
        let combinations = events.fold(1, usize::saturating_mul);
        faults.extend(real.map(|rule| {
            let (policies, conditions) = (&document["policies"], &document["conditions"]);
            let exact = (rule.code == FaultCode::TooManyCases).then(|| {
                too_many_cases(
                    count(policies),
                    count(conditions),
                    combinations,
                    "conditions",
                )
            });
            exact.flatten().unwrap_or_else(|| rule.clone())
        }));
    }
    if faults.is_empty() {
        Ok(SimulationSettings {
            note,
            run,
            vary,
            vary_combinations,
            warm_up_omitted,
            start_from_default,
            test: None,
        })
    } else {
        Err(error::invalid_settings(faults))
    }
}

/// Reads one plain value of a policy setting. A wrong type gives a fault and no value.
pub(crate) fn read_policy_value(
    key: &str,
    value: &Value,
    path: &str,
    faults: &mut Vec<SettingFault>,
) -> Option<Value> {
    let field = POLICY.iter().find(|field| field.name == key)?;
    let mut found = Found::default();
    let read = read_value(value, &field.shape, path, &mut found);
    let valid = found.faults.is_empty();
    faults.extend(found.faults);
    valid.then_some(read)
}

/// Returns the number of processors, the highest and the default number of threads.
pub fn processors() -> u32 {
    let count = available_parallelism().map_or(1, NonZero::get);
    u32::try_from(count).unwrap_or(u32::MAX)
}

// The full path and its enclosing lists and objects.
fn prefixes(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices(['.', '['])
        .map(|(end, _)| &path[..end])
        .chain(std::iter::once(path))
}

// Check only the dependencies of this fault, even in a long list of wrong entries.
fn depends(rule: &SettingFault, replaced: &BTreeSet<&str>, parents: &BTreeSet<&str>) -> bool {
    let missing = |path: &str| prefixes(path).any(|part| replaced.contains(part));
    let field = rule.field.as_str();
    if rule.code == FaultCode::MissingEvent {
        let key = field.rsplit('.').next().unwrap_or(field);
        let setting = registry::setting(Place::ItemSettings, key);
        let event = setting.and_then(|setting| setting.needs_event);
        return event.is_some_and(|event| {
            let list = format!("event_variants.{}", event.key());
            missing(&list) || parents.contains(list.as_str())
        });
    }
    // The rules compare the values of one object with each other.
    for place in [Place::GeneratedOrders, Place::GeneratedStock] {
        if prefixes(field).any(|part| part == place.key()) && parents.contains(place.key()) {
            return true;
        }
    }
    if field == "generated_orders.peak_day" && replaced.contains("days") {
        return true;
    }
    if rule.message == LOW_ABOVE_HIGH {
        return ["low", "high"]
            .iter()
            .any(|end| missing(&format!("{field}.{end}")));
    }
    if rule.message.starts_with(EQUAL_VARIANT) {
        let list = field.split('[').next().unwrap_or(field);
        return missing(field) || parents.contains(list);
    }
    missing(field)
}

// Returns the present known fields, with a placeholder for each value of a wrong type.
//
// With a place, the object also has every change of this place in the registry.
fn read_object(
    object: &Map<String, Value>,
    changes: Option<Place>,
    fields: &[Field],
    path: &str,
    found: &mut Found,
) -> Map<String, Value> {
    let place = |name: &str| {
        if path.is_empty() {
            name.to_owned()
        } else {
            format!("{path}.{name}")
        }
    };
    let changes = SETTINGS.iter().filter(|setting| {
        // A setting without a mode is a plain field.
        Some(setting.place) == changes && !setting.modes.is_empty()
    });
    for name in object.keys() {
        let known = fields.iter().any(|field| field.name == name)
            || changes.clone().any(|setting| setting.key == name);
        if !known {
            found
                .faults
                .push(SettingFault::new(place(name), "is not a known setting"));
        }
    }
    let mut read = Map::new();
    for field in fields {
        let value = match object.get(field.name) {
            Some(Value::Null) if field.name == "open_order_tolerance_days" => Value::Null,
            _ if matches!(field.shape, Shape::Ignored) => continue,
            None | Some(Value::Null) if !field.required => continue,
            None | Some(Value::Null) => {
                found.replace(&place(field.name), "is required", &field.shape)
            }
            Some(_) if let Shape::Replaced(message) = field.shape => {
                found
                    .faults
                    .push(SettingFault::new(place(field.name), message));
                continue;
            }
            Some(value) => read_value(value, &field.shape, &place(field.name), found),
        };
        read.insert(field.name.to_owned(), value);
    }
    for setting in changes {
        let Some(value) = object.get(setting.key).filter(|value| !value.is_null()) else {
            continue;
        };
        // An entry of a single item has no groups.
        let single = fields.iter().any(|field| field.name == "item");
        let grouped = !setting.groups.is_empty() && !single;
        let path = place(setting.key);
        if let Some(change) = read_change(value, setting, grouped, &path, &mut found.faults) {
            read.insert(setting.key.to_owned(), change);
        }
    }
    read
}

fn read_value(value: &Value, shape: &Shape, path: &str, found: &mut Found) -> Value {
    let text = value.as_str();
    let message = match shape {
        Shape::Object(fields) => match value {
            Value::Object(object) => {
                return Value::Object(read_object(object, None, fields, path, found));
            }
            _ => "must be an object".to_owned(),
        },
        Shape::Changes(place, fields) => match value {
            Value::Object(object) => {
                return Value::Object(read_object(object, Some(*place), fields, path, found));
            }
            _ => "must be an object".to_owned(),
        },
        Shape::Settings(place) => match value {
            Value::Object(object) => {
                return Value::Object(read_settings(object, *place, path, found));
            }
            _ => "must be an object".to_owned(),
        },
        Shape::Any | Shape::Replaced(_) | Shape::Ignored => return value.clone(),
        Shape::List(shape) => match value {
            Value::Array(entries) => {
                if matches!(shape, Shape::Changes(Place::ItemSettings, _)) {
                    let mut items = Vec::with_capacity(entries.len());
                    for (index, entry) in entries.iter().enumerate() {
                        let field = format!("{path}[{index}]");
                        let value = read_value(entry, shape, &field, found);
                        match serde_json::from_value(value) {
                            Ok(item) => items.push(item),
                            Err(error) => found
                                .faults
                                .push(SettingFault::new(field, error.to_string())),
                        }
                    }
                    let Some(list) = found.items.last_mut() else {
                        unreachable!("item entries belong to a policy")
                    };
                    *list = items;
                    return Value::Array(Vec::new());
                }
                let read = entries.iter().take(MAX_POLICIES + 1).enumerate();
                let read = read.map(|(index, entry)| {
                    if path == "policies" {
                        found.items.push(Vec::new());
                    }
                    read_value(entry, shape, &format!("{path}[{index}]"), found)
                });
                return Value::Array(read.collect());
            }
            _ => "must be a list".to_owned(),
        },
        Shape::Text => match text {
            // PostgreSQL cannot store this character.
            Some(text) if text.contains('\0') => "must not contain a null character".to_owned(),
            Some(_) => return value.clone(),
            None => "must be text".to_owned(),
        },
        Shape::Date if text.is_some_and(is_date) => return value.clone(),
        Shape::Date => "must be a date such as 2026-01-05".to_owned(),
        Shape::Decimal if text.and_then(decimal).is_some() => return value.clone(),
        Shape::Decimal => change::DECIMAL.to_owned(),
        Shape::Flag if value.is_boolean() => return value.clone(),
        Shape::Flag => "must be true or false".to_owned(),
        Shape::OneOf(names) if text.is_some_and(|text| names.contains(&text)) => {
            return value.clone();
        }
        Shape::OneOf(names) => format!("must be one of: {}", names.join(", ")),
        Shape::CombineDays if text == Some("item") => return value.clone(),
        Shape::CombineDays if value.as_i64().is_some_and(|n| (0..=DAYS).contains(&n)) => {
            return value.clone();
        }
        Shape::CombineDays => {
            format!("must be a whole number from 0 to {DAYS}, or the text \"item\"")
        }
        Shape::Whole(low, high) => match value.as_i64() {
            Some(number) if number < *low => format!("must be at least {low}"),
            Some(number) if number <= *high => return value.clone(),
            None if !value.is_u64() => "must be a whole number".to_owned(),
            _ => format!("must be at most {high}"),
        },
    };
    found.replace(path, message, shape)
}

/// Reads the present settings of a place with the types and the limits of the registry.
fn read_settings(
    object: &Map<String, Value>,
    place: Place,
    path: &str,
    found: &mut Found,
) -> Map<String, Value> {
    for name in object.keys() {
        if registry::setting(place, name).is_none() {
            let field = format!("{path}.{name}");
            let fault = SettingFault::new(field, "is not a known setting");
            found.faults.push(fault);
        }
    }
    let mut read = Map::new();
    for setting in SETTINGS.iter().filter(|setting| setting.place == place) {
        let Some(value) = object.get(setting.key).filter(|value| !value.is_null()) else {
            continue;
        };
        let limit = |limit: Option<Decimal>, other| {
            limit
                .and_then(|limit| i64::try_from(limit).ok())
                .unwrap_or(other)
        };
        let shape = match setting.value_type {
            ValueType::Whole => Shape::Whole(limit(setting.min, 0), limit(setting.max, EXACT)),
            ValueType::Flag => Shape::Flag,
            ValueType::Decimal => Shape::Decimal,
            ValueType::Text | ValueType::Choice => Shape::Text,
        };
        let value = read_value(value, &shape, &format!("{path}.{}", setting.key), found);
        read.insert(setting.key.to_owned(), value);
    }
    read
}

// The reader of dates also accepts 2026-1-5 and years that PostgreSQL cannot store.
fn is_date(text: &str) -> bool {
    text.parse::<NaiveDate>()
        .is_ok_and(|date| (1..=9999).contains(&date.year()) && date.to_string() == text)
}

// The type is right. The value breaks only rules of this field or of the range around it.
fn placeholder(shape: &Shape) -> Value {
    match shape {
        Shape::Text => json!(""),
        Shape::Date => json!("2000-01-01"),
        Shape::Decimal => json!("0"),
        Shape::Whole(..) => json!(0),
        Shape::Flag => json!(false),
        Shape::CombineDays => json!("item"),
        Shape::OneOf(names) => json!(names[0]),
        Shape::Settings(_) => json!({}),
        Shape::List(_) => json!([]),
        Shape::Any | Shape::Replaced(_) | Shape::Ignored => Value::Null,
        Shape::Object(fields) | Shape::Changes(_, fields) => fields
            .iter()
            .filter(|field| field.required)
            .map(|field| (field.name.to_owned(), placeholder(&field.shape)))
            .collect(),
    }
}

/// Replaces every omitted value with its default or its system setting.
///
/// An omitted warm-up needs a read of the item data.
/// [start_run](crate::start_run) does the same. Call this only to read
/// [start_data](crate::start_data) without a run.
///
/// # Errors
///
/// Returns [invalid settings](Error::is_invalid_settings) with every fault, or
/// an error for a database failure.
pub async fn complete_settings(
    pool: &PgPool,
    settings: SimulationSettings,
) -> Result<CompleteSettings, Error> {
    settings.check_written()?;
    let (mut read, mut prepared) = complete(pool, settings).await?;
    prepared.fill_warm_up(&mut read.tx).await?;
    prepared.settings.data_sets = read.sets;
    Ok(prepared.settings)
}

/// Settings with every default except perhaps the warm-up.
pub(crate) struct Prepared {
    pub(crate) settings: CompleteSettings,
    pub(crate) warm_up_omitted: bool,
    pub(crate) origins: vary::Origins,
    /// Facts about the settings that only the check shows.
    pub(crate) warnings: Vec<String>,
}

impl Prepared {
    /// Calculates the warm-up if the user did not name one, and the first day with a sale.
    ///
    /// # Errors
    ///
    /// Returns invalid settings if the run gets too many days, or an error for a
    /// database failure.
    ///
    /// Returns the calculated warm-up, if the user did not name one.
    pub(crate) async fn fill_warm_up(
        &mut self,
        db: &mut PgConnection,
    ) -> Result<Option<u32>, Error> {
        let mut known = None;
        if self.warm_up_omitted {
            let run = &self.settings.run;
            self.settings.run.warm_up_days = warm_up::default_days(db, run).await?;
            self.settings.run.validate(processors())?;
            self.warm_up_omitted = false;
            known = Some(self.settings.run.warm_up_days);
        }
        let run = &mut self.settings.run;
        // Generated stock covers the first weeks. The run cannot know that of another stock.
        let first_sale = match run.effective_stock_from() {
            StockFrom::Generated => 0,
            StockFrom::Live | StockFrom::DataSet | StockFrom::None => run.warm_up_days,
        };
        if let Some(orders) = &mut run.generated_orders {
            orders.min_days.get_or_insert(first_sale);
        }
        Ok(known)
    }
}

impl SimulationSettings {
    // Public callers can construct settings directly, including the test metadata.
    pub(crate) fn check_written(&self) -> Result<(), Error> {
        check_entries(
            self.run
                .policies
                .iter()
                .map(|p| p.item_settings.items.len()),
            0,
            0,
            0,
        )
    }
}

pub(crate) async fn complete(
    pool: &PgPool,
    settings: SimulationSettings,
) -> Result<(start_read::StartRead, Prepared), Error> {
    // Not every caller gets its settings from parse_settings.
    settings.run.validate(processors())?;
    let mut tx = start_read::open(pool, &settings.run).await?;
    type SystemSettings = (
        String,
        String,
        bool,
        Decimal,
        i32,
        Option<i32>,
        Decimal,
        Option<i32>,
        i32,
        String,
    );
    let (
        timezone,
        sales_date,
        plan_capacity,
        limit,
        buffer,
        combine_days,
        holding_cost_pct,
        tolerance,
        period,
        start,
    ): SystemSettings = sqlx::query_as(
        "SELECT timezone, sales_date, plan_capacity, capacity_limit_pct, capacity_buffer_days, combine_days,
                holding_cost_pct, open_order_tolerance_days, capacity_period_days, combine_start
         FROM system_setting WHERE singleton_key",
    )
    .fetch_one(&mut *tx)
    .await?;
    let SimulationSettings {
        note,
        mut run,
        vary,
        vary_combinations,
        warm_up_omitted,
        start_from_default,
        test,
    } = settings;
    if warm_up_omitted {
        // Only the start data gives the number.
        run.warm_up_days = 0;
    }
    run.threads.get_or_insert_with(processors);
    run.holding_cost_pct
        .get_or_insert(holding_cost_pct.normalize());
    for policy in &mut run.policies {
        // The omitted release window depends on vary, so expand fills it.
        policy.schedule_days.get_or_insert(DEFAULT_SCHEDULE_DAYS);
        policy
            .released_work_dates
            .get_or_insert(ReleasedWorkDates::Schedule);
        policy.allow_short_production.get_or_insert(true);
        // The values of a preset come before the system settings.
        if run.start_preset.is_some() {
            policy
                .plan_capacity
                .get_or_insert(StartPreset::PLAN_CAPACITY);
            policy.combine_days.get_or_insert(StartPreset::COMBINE_DAYS);
        }
        policy
            .open_order_tolerance_days
            .get_or_insert(tolerance.map(i32::unsigned_abs));
        policy
            .capacity_period_days
            .get_or_insert(period.unsigned_abs());
        policy.combine_start.get_or_insert(if start == "fixed" {
            mrp_core::CombineStart::Fixed
        } else {
            mrp_core::CombineStart::FirstNeed
        });
        policy.plan_capacity.get_or_insert(plan_capacity);
        policy.capacity_limit_pct.get_or_insert(limit.normalize());
        policy
            .capacity_buffer_days
            .get_or_insert(buffer.unsigned_abs());
        // The database refuses negative days.
        policy
            .combine_days
            .get_or_insert(combine_days.map_or(CombineDays::Item, |days| {
                CombineDays::Days(days.unsigned_abs())
            }));
    }
    // Equal entries are equal only with their system settings.
    let expanded = vary::expand(run, &vary, vary_combinations)?;
    let (mut run, origins) = (expanded.settings, expanded.origins);
    let read = start_read::load(tx, &mut run).await?;
    run.stock_from = Some(run.effective_stock_from());
    // The orders and the stock of one day are the real state, so its first days count too.
    let is_state = run.orders_from == OrdersFrom::DataSet
        && matches!(run.stock_from, Some(StockFrom::Live | StockFrom::DataSet));

    if let Err(invalid) = run.validate(processors()) {
        return Err(error::invalid_settings(
            origins.rename_all(invalid.setting_faults()),
        ));
    }
    let entries = run.conditions;
    run.conditions = matrix(&entries, &run.event_variants);
    Ok((
        read,
        Prepared {
            settings: CompleteSettings {
                note,
                entries,
                generated_from: expanded.generated_from,
                from_default: expanded.from_default,
                start_from_default,
                run,
                data_sets: Vec::new(),
                test,
                timezone,
                sales_date,
            },
            warm_up_omitted: warm_up_omitted && !is_state,
            origins,
            warnings: expanded.warnings,
        },
    ))
}

// These fields are results of the start. A new start does not accept them.
const ADDED: [&str; 10] = [
    "sales_date",
    "timezone",
    "counted_from",
    "end_date",
    "condition_matrix",
    "generated_from",
    "from_default",
    "start_from_default",
    "data_sets",
    "test",
];

/// Builds the stored settings. Every field is present, and an event that is off has an empty list.
pub(crate) fn document(settings: &CompleteSettings) -> Result<Value, Error> {
    let encode = |source| Error::from(sqlx::Error::Encode(Box::new(source)));
    let run = &settings.run;
    let mut document = serde_json::to_value(run).map_err(encode)?;
    for policy in document["policies"].as_array_mut().into_iter().flatten() {
        // Without a change, the types leave the field out.
        if policy["item_settings"].is_null() {
            policy["item_settings"] = json!({});
        }
    }
    // Each entry of the matrix has the number of its entry in the settings.
    let combinations = run.event_variants.combinations();
    let matrix = run.conditions.iter().enumerate();
    let matrix = matrix.map(|(index, condition)| {
        json!({
            "name": condition.name,
            "condition": index / combinations + 1,
            "event_variants": condition.event_variants,
        })
    });
    document["condition_matrix"] = matrix.collect();
    document["conditions"] = serde_json::to_value(&settings.entries).map_err(encode)?;
    document["generated_from"] = json!(settings.generated_from);
    document["from_default"] = json!(settings.from_default);
    document["start_from_default"] = json!(settings.start_from_default);
    document["data_sets"] = json!(settings.data_sets);
    if let Some(test) = &settings.test {
        document["test"] = test.clone();
    }
    document["note"] = json!(settings.note);
    document["sales_date"] = json!(settings.sales_date);
    document["timezone"] = json!(settings.timezone);
    document["counted_from"] = json!(run.counted_from());
    document["end_date"] = json!(run.end_date());
    Ok(document)
}

/// Removes the fields that the start added, so that a new start accepts the settings.
///
/// It also removes the old setting that has no effect any more.
pub(crate) fn without_added(stored: &Value) -> Value {
    let mut settings = stored.clone();
    if let Some(fields) = settings.as_object_mut() {
        for name in ADDED.into_iter().chain([STOCK_ITEMS]) {
            fields.remove(name);
        }
    }
    settings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_matrix_names_the_entry_and_the_variant_of_each_condition() {
        let range = |low: &str| json!({"low": low, "high": "50"});
        let run = json!({
            "start_date": "2026-01-05", "policies": [{"name": "base"}],
            "conditions": [{"name": "today"}, {"name": "later"}],
            "event_variants": {"run_time_pct": [range("0"), range("10")]}
        });
        let mut run: RunSettings = serde_json::from_value(run).unwrap();
        let entries = run.conditions.clone();
        run.conditions = matrix(&entries, &run.event_variants);
        let settings = CompleteSettings {
            note: None,
            run,
            entries,
            generated_from: None,
            from_default: vec![Vec::new()],
            start_from_default: Vec::new(),
            data_sets: Vec::new(),
            test: None,
            timezone: "UTC".into(),
            sales_date: "promised".into(),
        };
        let stored = document(&settings).unwrap();
        let rows = stored["condition_matrix"].as_array().unwrap().iter();
        let places = rows.map(|row| {
            let variant = &row["event_variants"]["run_time_pct"];
            (row["condition"].as_u64(), variant.as_u64())
        });
        let expected = [(1, 1), (1, 2), (2, 1), (2, 2)].map(|(a, b)| (Some(a), Some(b)));
        assert_eq!(places.collect::<Vec<_>>(), expected);
        assert_eq!(stored["conditions"].as_array().map(Vec::len), Some(2));
    }
}
