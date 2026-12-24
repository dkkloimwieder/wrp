//! Settings of a simulation from JSON, with every fault at once.
//!
//! The service and the command read the same document. An error of the JSON
//! reader names no field and stops at the first fault. So the document is first
//! compared with a description of its fields. Each value of a wrong type gets a
//! placeholder, and the rules of `sim_core` then check all other values.

use std::num::NonZero;
use std::thread::available_parallelism;

use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sim_core::settings::{
    CombineDays, Events, MAX_POLICIES, MAX_STOCK_ITEMS, RunSettings, SettingFault,
};
use sqlx::{PgConnection, PgPool};

use crate::{Error, error};

/// Most characters of a note.
const MAX_NOTE: usize = 500;

/// The settings of a new run as its user wrote them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulationSettings {
    /// A text that tells runs apart.
    pub note: Option<String>,
    /// All other settings. An absent value means a default.
    pub run: RunSettings,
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
    pub run: RunSettings,
    /// The planning time zone. The start data must have the same one.
    pub timezone: String,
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
    List(&'static [Field]),
    Texts,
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

const RANGE: &[Field] = &[
    required("low", Shape::Decimal),
    required("likely", Shape::Decimal),
    required("high", Shape::Decimal),
];

const LATE: &[Field] = &[
    required("percent", Shape::Decimal),
    required("days", Shape::Object(RANGE)),
];

const EVENTS: &[Field] = &[
    optional(
        "station_stops",
        Shape::Object(&[
            required("mean_open_hours", Shape::Decimal),
            required("repair_hours", Shape::Object(RANGE)),
        ]),
    ),
    optional("setup_time_factor", Shape::Object(RANGE)),
    optional("run_time_factor", Shape::Object(RANGE)),
    optional("late_purchases", Shape::Object(LATE)),
    optional("late_transfers", Shape::Object(LATE)),
    optional("part_use_factor", Shape::Object(RANGE)),
    optional("assembly_scrap_pct", Shape::Object(RANGE)),
];

const POLICY: &[Field] = &[
    required("name", Shape::Text),
    optional("replan_days", Shape::Whole(1, DAYS)),
    optional("display_horizon_days", Shape::Whole(1, DAYS)),
    optional("combine_days", Shape::CombineDays),
    optional("plan_capacity", Shape::Flag),
    optional("capacity_limit_pct", Shape::Decimal),
    optional("capacity_buffer_days", Shape::Whole(0, DAYS)),
    optional("max_days_early", Shape::Whole(-1, DAYS)),
    optional("material_scope", Shape::OneOf(&["operation", "order"])),
    optional(
        "priority_policy",
        Shape::OneOf(&["due_date", "priority_due_date", "critical_ratio"]),
    ),
    optional("forecast_scenario", Shape::Text),
];

const RUN: &[Field] = &[
    optional("note", Shape::Text),
    required("start_date", Shape::Date),
    optional("warm_up_days", Shape::Whole(0, DAYS)),
    required("days", Shape::Whole(1, DAYS)),
    optional("max_extra_days", Shape::Whole(0, DAYS)),
    optional("trials", Shape::Whole(1, DAYS)),
    optional("seed", Shape::Whole(0, EXACT)),
    optional("threads", Shape::Whole(1, DAYS)),
    optional("stock_items", Shape::Texts),
    required("policies", Shape::List(POLICY)),
    optional("events", Shape::Object(EVENTS)),
];

/// What the first pass over the document found.
#[derive(Default)]
struct Found {
    faults: Vec<SettingFault>,
    /// Paths of the values that got a placeholder.
    placeholders: Vec<String>,
}

impl Found {
    fn replace(&mut self, path: &str, message: impl Into<String>, shape: &Shape) -> Value {
        self.faults.push(fault(path, message));
        self.placeholders.push(path.to_owned());
        placeholder(shape)
    }
}

/// Reads the settings of a run and reports every fault together.
///
/// In a list with too many policies, the entries after the first one too many
/// are not checked. So a wrong document can neither take much time nor give a
/// fault for each of its entries.
///
/// Null means the same as an omitted value.
///
/// # Errors
///
/// Returns [invalid settings](Error::is_invalid_settings).
/// [Error::setting_faults] names the field of each fault.
pub fn parse_settings(document: &Value) -> Result<SimulationSettings, Error> {
    let mut found = Found::default();
    let mut fields = match document {
        Value::Object(fields) => read_object(fields, RUN, "", &mut found),
        _ => {
            return Err(error::invalid_settings(vec![fault(
                "settings",
                "must be a JSON object",
            )]));
        }
    };
    let Found {
        mut faults,
        placeholders,
    } = found;
    let note = match fields.remove("note") {
        Some(Value::String(note)) => Some(note),
        _ => None,
    };
    if note
        .as_ref()
        .is_some_and(|note| note.chars().count() > MAX_NOTE)
    {
        faults.push(fault(
            "note",
            format!("must have at most {MAX_NOTE} characters"),
        ));
    }
    let run: RunSettings = serde_json::from_value(Value::Object(fields)).map_err(|source| {
        // The description of the fields accepts only values that this reader accepts.
        error::invalid_settings(vec![fault("settings", source.to_string())])
    })?;
    if let Err(invalid) = run.validate(processors()) {
        // A rule must not judge a placeholder.
        let real = invalid
            .setting_faults()
            .iter()
            .filter(|rule| !placeholders.iter().any(|path| depends(&rule.field, path)))
            .cloned();
        faults.extend(real);
    }
    if faults.is_empty() {
        Ok(SimulationSettings { note, run })
    } else {
        Err(error::invalid_settings(faults))
    }
}

/// Returns the number of processors, the highest and the default number of threads.
pub fn processors() -> u32 {
    let count = available_parallelism().map_or(1, NonZero::get);
    u32::try_from(count).unwrap_or(u32::MAX)
}

fn fault(field: impl Into<String>, message: impl Into<String>) -> SettingFault {
    SettingFault {
        field: field.into(),
        message: message.into(),
    }
}

// A rule can judge the placeholder, a part of it, or the range around it.
fn depends(rule: &str, placeholder: &str) -> bool {
    let inside = |inner: &str, outer: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '[']))
    };
    inside(rule, placeholder) || (rule.starts_with("events.") && inside(placeholder, rule))
}

// Returns the present known fields, with a placeholder for each value of a wrong type.
fn read_object(
    object: &Map<String, Value>,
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
    for name in object.keys() {
        if !fields.iter().any(|field| field.name == name) {
            found
                .faults
                .push(fault(place(name), "is not a known setting"));
        }
    }
    let mut read = Map::new();
    for field in fields {
        let value = match object.get(field.name) {
            None | Some(Value::Null) if !field.required => continue,
            None | Some(Value::Null) => {
                found.replace(&place(field.name), "is required", &field.shape)
            }
            Some(value) => read_value(value, &field.shape, &place(field.name), found),
        };
        read.insert(field.name.to_owned(), value);
    }
    read
}

fn read_value(value: &Value, shape: &Shape, path: &str, found: &mut Found) -> Value {
    let text = value.as_str();
    let message = match shape {
        Shape::Object(fields) => match value {
            Value::Object(object) => {
                return Value::Object(read_object(object, fields, path, found));
            }
            _ => "must be an object".to_owned(),
        },
        Shape::List(fields) => match value {
            Value::Array(entries) => {
                // One entry too many already breaks the rule for the number of policies.
                let read = entries.iter().take(MAX_POLICIES + 1).enumerate();
                let read = read.map(|(index, entry)| {
                    let shape = Shape::Object(fields);
                    read_value(entry, &shape, &format!("{path}[{index}]"), found)
                });
                return Value::Array(read.collect());
            }
            _ => "must be a list".to_owned(),
        },
        Shape::Texts => match value {
            Value::Array(entries) => {
                let read = entries.iter().take(MAX_STOCK_ITEMS + 1).enumerate();
                let read = read.map(|(index, entry)| {
                    read_value(entry, &Shape::Text, &format!("{path}[{index}]"), found)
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
        Shape::Decimal if text.is_some_and(is_decimal) => return value.clone(),
        Shape::Decimal => "must be a decimal number as text, such as \"12.5\"".to_owned(),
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

// The reader of dates also accepts 2026-1-5 and years that PostgreSQL cannot store.
fn is_date(text: &str) -> bool {
    text.parse::<NaiveDate>()
        .is_ok_and(|date| (1..=9999).contains(&date.year()) && date.to_string() == text)
}

fn is_decimal(text: &str) -> bool {
    !text.contains('_') && Decimal::from_str_exact(text).is_ok()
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
        Shape::List(_) | Shape::Texts => json!([]),
        Shape::Object(fields) => fields
            .iter()
            .filter(|field| field.required)
            .map(|field| (field.name.to_owned(), placeholder(&field.shape)))
            .collect(),
    }
}

/// Replaces every omitted value with its default or its system setting.
///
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
    complete(&mut *pool.acquire().await?, settings).await
}

pub(crate) async fn complete(
    db: &mut PgConnection,
    settings: SimulationSettings,
) -> Result<CompleteSettings, Error> {
    // Not every caller gets its settings from parse_settings.
    settings.run.validate(processors())?;
    let (timezone, plan_capacity, limit, buffer, combine_days): (
        String,
        bool,
        Decimal,
        i32,
        Option<i32>,
    ) = sqlx::query_as(
        "SELECT timezone, plan_capacity, capacity_limit_pct, capacity_buffer_days, combine_days
         FROM system_setting WHERE singleton_key",
    )
    .fetch_one(db)
    .await?;
    let SimulationSettings { note, mut run } = settings;
    run.threads.get_or_insert_with(processors);
    for policy in &mut run.policies {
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
    Ok(CompleteSettings {
        note,
        run,
        timezone,
    })
}

// These fields are results of the start. A new start does not accept them.
const ADDED: [&str; 3] = ["timezone", "counted_from", "end_date"];

/// Builds the stored settings. Every field is present, and an event that is off is null.
pub(crate) fn document(settings: &CompleteSettings) -> Result<Value, Error> {
    let encode = |source| Error::from(sqlx::Error::Encode(Box::new(source)));
    let run = &settings.run;
    let mut events =
        serde_json::to_value(run.events.as_ref().unwrap_or(&Events::default())).map_err(encode)?;
    for field in EVENTS {
        // Indexing adds a missing field with the value null.
        let _ = &mut events[field.name];
    }
    let mut document = serde_json::to_value(run).map_err(encode)?;
    document["note"] = json!(settings.note);
    document["events"] = events;
    document["timezone"] = json!(settings.timezone);
    document["counted_from"] = json!(run.counted_from());
    document["end_date"] = json!(run.end_date());
    Ok(document)
}

/// Removes the fields that the start added, so that a new start accepts the settings.
pub(crate) fn without_added(stored: &Value) -> Value {
    let mut settings = stored.clone();
    if let Some(fields) = settings.as_object_mut() {
        for name in ADDED {
            fields.remove(name);
        }
    }
    settings
}
