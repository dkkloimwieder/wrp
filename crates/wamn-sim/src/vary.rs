//! The list `vary`: settings that a run compares with several values.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use rust_decimal::Decimal;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use sim_core::matrix::unique_name;
use sim_core::registry::{self, Mode, Place, Setting, ValueType};
use sim_core::settings::{
    Condition, DEFAULT_RELEASE_DAYS, FaultCode, ItemGroup, MAX_CASES, Policy, RunSettings,
    SettingFault, too_many_cases,
};

use crate::change::{decimal, read_change};
use crate::settings::read_policy_value;
use crate::{Error, error};

/// Most entries of the list.
const MAX_ENTRIES: usize = 20;
/// Most values of an entry. The first policy or condition is one more case.
const MAX_VALUES: usize = 999;
/// Most characters of a text value in a name.
const MAX_TEXT: usize = 60;
const RELEASE_DAYS: &str = "release_days";
const FIELDS: [&str; 4] = ["place", "setting", "group", "values"];

/// One setting with the values that the run compares.
///
/// Each value gives one more policy or condition, a copy of the first one with
/// this change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vary {
    /// The part of the input that has the setting.
    pub place: Place,
    /// The key of the setting.
    pub setting: String,
    /// The only item group that changes. Absent means all items.
    pub group: Option<ItemGroup>,
    /// The values in the form of the setting.
    ///
    /// Null means the stored value. A policy setting has no stored value, so it
    /// never has null.
    pub values: Vec<Value>,
}

/// Reads the list and adds every fault with its path.
///
/// Entries with a fault are not in the answer.
pub(crate) fn read(
    list: Option<&Value>,
    combinations: bool,
    faults: &mut Vec<SettingFault>,
) -> Vec<Vary> {
    let empty = Vec::new();
    let entries = match list {
        None | Some(Value::Null) => &empty,
        Some(Value::Array(entries)) => entries,
        Some(_) => {
            faults.push(SettingFault::new("vary", "must be a list"));
            return Vec::new();
        }
    };
    if entries.len() > MAX_ENTRIES {
        let message = format!("must have at most {MAX_ENTRIES} entries");
        faults.push(SettingFault::new("vary", message));
    }
    if combinations && entries.len() != 2 {
        faults.push(SettingFault::new(
            "vary_combinations",
            "needs exactly 2 entries in vary",
        ));
    }
    let mut known = BTreeSet::new();
    let mut read = Vec::new();
    for (index, entry) in entries.iter().take(MAX_ENTRIES).enumerate() {
        let path = format!("vary[{index}]");
        let Some(entry) = read_entry(entry, &path, faults) else {
            continue;
        };
        if known.insert((entry.place, entry.setting.clone(), entry.group)) {
            read.push(entry);
        } else {
            let message = "must differ from every other entry with this group";
            faults.push(SettingFault::new(format!("{path}.setting"), message));
        }
    }
    read
}

fn read_entry(entry: &Value, path: &str, faults: &mut Vec<SettingFault>) -> Option<Vary> {
    let Value::Object(entry) = entry else {
        faults.push(SettingFault::new(path, "must be an object"));
        return None;
    };
    for name in entry.keys().filter(|name| !FIELDS.contains(&&***name)) {
        let field = format!("{path}.{name}");
        faults.push(SettingFault::new(field, "is not a known setting"));
    }
    let before = faults.len();
    let setting = read_setting(entry, path, faults)?;
    let group = read_group(entry, setting, path, faults);
    let values = read_values(entry, setting, path, faults);
    (faults.len() == before).then(|| Vary {
        place: setting.place,
        setting: setting.key.to_owned(),
        group,
        values,
    })
}

// Null means the same as an omitted value.
fn field<'a>(entry: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    entry.get(name).filter(|value| !value.is_null())
}

fn read_setting(
    entry: &Map<String, Value>,
    path: &str,
    faults: &mut Vec<SettingFault>,
) -> Option<&'static Setting> {
    let mut wrong = |name: &str, message: String| {
        faults.push(SettingFault::new(format!("{path}.{name}"), message));
    };
    let place = field(entry, "place");
    // The matrix already compares the variants of the events, and all policies have one start.
    let places = Place::ALL.into_iter();
    let known = places.filter(|place| {
        let mut settings = registry::SETTINGS.iter();
        settings.any(|setting| setting.place == *place && setting.vary)
    });
    let found = place
        .and_then(Value::as_str)
        .and_then(|text| known.clone().find(|place| place.key() == text));
    if found.is_none() {
        let names: Vec<_> = known.map(Place::key).collect();
        wrong(
            "place",
            match place {
                None => "is required".to_owned(),
                Some(_) => format!("must be one of: {}", names.join(", ")),
            },
        );
    }
    let Some(key) = field(entry, "setting") else {
        wrong("setting", "is required".to_owned());
        return None;
    };
    let Some(key) = key.as_str() else {
        wrong("setting", "must be text".to_owned());
        return None;
    };
    // Without a place, nobody can know the setting.
    let place = found?;
    let Some(setting) = registry::setting(place, key) else {
        let message = format!("is not a setting of {}", place.key());
        wrong("setting", message);
        return None;
    };
    if !setting.vary {
        wrong("setting", "cannot be in vary".to_owned());
        return None;
    }
    Some(setting)
}

fn read_group(
    entry: &Map<String, Value>,
    setting: &Setting,
    path: &str,
    faults: &mut Vec<SettingFault>,
) -> Option<ItemGroup> {
    let value = field(entry, "group")?;
    let path = format!("{path}.group");
    if setting.place != Place::ItemSettings {
        let message = "is possible only for item_settings";
        faults.push(SettingFault::new(path, message));
        return None;
    }
    let text = value.as_str();
    let group = ItemGroup::ALL.into_iter();
    let Some(group) = group.clone().find(|group| Some(group.key()) == text) else {
        let names: Vec<_> = group.map(ItemGroup::key).collect();
        let message = format!("must be one of: {}", names.join(", "));
        faults.push(SettingFault::new(path, message));
        return None;
    };
    if let Some(message) = setting.group_fault(group) {
        faults.push(SettingFault {
            code: FaultCode::UnsupportedMode,
            field: path,
            message,
        });
        return None;
    }
    Some(group)
}

fn read_values(
    entry: &Map<String, Value>,
    setting: &Setting,
    path: &str,
    faults: &mut Vec<SettingFault>,
) -> Vec<Value> {
    let path = format!("{path}.values");
    let values = match field(entry, "values") {
        Some(Value::Array(values)) => values,
        Some(_) => {
            faults.push(SettingFault::new(path, "must be a list"));
            return Vec::new();
        }
        None => {
            faults.push(SettingFault::new(path, "is required"));
            return Vec::new();
        }
    };
    if !(1..=MAX_VALUES).contains(&values.len()) {
        let message = format!("must have from 1 to {MAX_VALUES} values");
        faults.push(SettingFault::new(&path, message));
    }
    let mut read = Vec::new();
    for (index, value) in values.iter().take(MAX_VALUES).enumerate() {
        let path = format!("{path}[{index}]");
        if setting.place == Place::Policy {
            read.extend(read_plain(value, setting, &path, faults));
        } else if value.is_null() {
            read.push(Value::Null);
        } else {
            read.extend(read_change(value, setting, false, &path, faults));
        }
    }
    read
}

/// Reads a plain value of a policy with the type and the limits of its setting.
fn read_plain(
    value: &Value,
    setting: &Setting,
    path: &str,
    faults: &mut Vec<SettingFault>,
) -> Option<Value> {
    if value.is_null() {
        let message = "must not be null, because a policy setting has no stored value";
        faults.push(SettingFault::new(path, message));
        return None;
    }
    let read = read_policy_value(setting.key, value, path, faults)?;
    let text = read.as_str();
    let message = match setting.value_type {
        ValueType::Decimal => text
            .and_then(decimal)
            .and_then(|number| setting.number_fault(Mode::Set, number)),
        ValueType::Text => text
            .is_some_and(|text| text.trim().is_empty())
            .then(|| "must not be empty".to_owned()),
        // The type check of these values contains their limits.
        ValueType::Whole | ValueType::Flag | ValueType::Choice => None,
    };
    if let Some(message) = message {
        faults.push(SettingFault::new(path, message));
        return None;
    }
    Some(read)
}

/// The settings with one more entry for each value of `vary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Expanded {
    pub(crate) settings: RunSettings,
    /// What the user wrote, for the stored settings. Absent without `vary`.
    pub(crate) generated_from: Option<Value>,
    pub(crate) origins: Origins,
    /// What a value of `vary` changes beside its own setting.
    pub(crate) warnings: Vec<String>,
    /// For each policy, the omitted settings whose default depends on another setting.
    pub(crate) from_default: Vec<Vec<&'static str>>,
}

/// The values of `vary` behind each policy and condition that no user wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Origins {
    policies: BTreeMap<usize, Origin>,
    conditions: BTreeMap<usize, Origin>,
}

/// One entry that came from `vary`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    name: String,
    /// The key of the setting and the path of the value, one or two.
    values: Vec<(String, String)>,
}

impl Origins {
    /// Moves a fault of a made entry to the value of `vary` that the user can correct.
    pub(crate) fn rename(&self, fault: SettingFault) -> SettingFault {
        let made = |list: &str, noun: &str, origins: &BTreeMap<usize, Origin>| {
            let rest = fault.field.strip_prefix(list)?.strip_prefix('[')?;
            let (index, rest) = rest.split_once(']')?;
            let origin = origins.get(&index.parse().ok()?)?;
            let mut keys = rest.split('.').filter(|key| !key.is_empty());
            let key = keys.find(|key| *key != Place::ItemSettings.key());
            let key = key.unwrap_or_default();
            if let Some((_, path)) = origin.values.iter().find(|(own, _)| own == key) {
                return Some((path.clone(), fault.message.clone()));
            }
            let mut known = registry::SETTINGS.iter();
            let label = known
                .find(|setting| setting.key == key)
                .map_or(key, |setting| setting.label);
            let (_, path) = origin.values.first()?;
            let name = &origin.name;
            let message = &fault.message;
            let text = format!("gives the {noun} {name:?}, in which {label} {message}");
            Some((path.clone(), text))
        };
        let moved = made("policies", "policy", &self.policies);
        match moved.or_else(|| made("conditions", "condition", &self.conditions)) {
            Some((field, message)) => SettingFault {
                field,
                message,
                ..fault
            },
            None => fault,
        }
    }

    /// Moves each fault and reports equal ones only once.
    pub(crate) fn rename_all(&self, faults: &[SettingFault]) -> Vec<SettingFault> {
        let mut moved = Vec::new();
        let mut seen = HashSet::new();
        for fault in faults {
            let fault = self.rename(fault.clone());
            if seen.insert(fault.clone()) {
                moved.push(fault);
            }
        }
        moved
    }
}

/// The entries of one list of the settings.
struct List<T> {
    entries: Vec<T>,
    pending: Vec<Vec<(usize, usize)>>,
    /// The fields of the first entry that each copy starts with.
    first: Map<String, Value>,
    /// Adds the values of a copy that depend on its other values.
    fill: fn(&mut Map<String, Value>),
    /// The entries without their name, in one form for each meaning.
    known: HashSet<T>,
    names: BTreeSet<String>,
    origins: BTreeMap<usize, Origin>,
    left_out: u32,
}

impl<T: Serialize + DeserializeOwned + Eq + std::hash::Hash> List<T> {
    fn new(
        entries: Vec<T>,
        name: impl Fn(&T) -> &str,
        same_lists: impl Fn(usize, usize) -> bool,
        fill: fn(&mut Map<String, Value>),
    ) -> Result<Self, Error> {
        let first = entries.first().map(object).transpose()?;
        let names = entries.iter().map(|entry| name(entry).to_owned());
        let names = names.collect();
        // Neither list can vary. Only written policies with the same lists
        // can match a generated policy. Keep them out of every comparison key.
        let compact = |fields: &mut Map<String, Value>| {
            fields.remove("extra_hours");
            if let Some(Value::Object(items)) = fields.get_mut("item_settings") {
                items.remove("items");
            }
        };
        let mut first = first.unwrap_or_default();
        compact(&mut first);
        let mut known = HashSet::new();
        for (index, entry) in entries.iter().enumerate() {
            if same_lists(0, index) {
                let mut fields = object(entry)?;
                compact(&mut fields);
                known.insert(nameless(&fields)?);
            }
        }
        Ok(Self {
            known,
            pending: Vec::new(),
            names,
            entries,
            first,
            fill,
            origins: BTreeMap::new(),
            left_out: 0,
        })
    }

    // A pair of lists can describe nearly a million cases. Count distinct
    // rows and columns before making the product. Keep their original positions
    // so names, order and fault paths stay the same after removing duplicates.
    fn pairs(&mut self, vary: &[Vary], other: usize, events: usize) -> Result<(), Error> {
        let mut indices = [Vec::new(), Vec::new()];
        let product = vary[0].values.len() * vary[1].values.len();
        if product <= MAX_CASES {
            for (axis, row) in vary.iter().enumerate() {
                indices[axis].extend(0..row.values.len());
            }
        } else {
            let mut axes = [HashSet::<T>::new(), HashSet::new()];
            for axis in 0..2 {
                for index in 0..vary[axis].values.len() {
                    let mut fields = self.first.clone();
                    for (n, row) in vary.iter().enumerate() {
                        let value = if n == axis { index } else { 0 };
                        change(&mut fields, row, setting(row, n)?, &row.values[value]);
                    }
                    (self.fill)(&mut fields);
                    if axes[axis].insert(nameless(&fields)?) {
                        indices[axis].push(index);
                    }
                }
            }
            let distinct = axes[0].len() * axes[1].len();
            if distinct > MAX_CASES {
                let overlap = self.overlap(vary, &axes)?;
                let total = self.entries.len() + distinct - overlap;
                let (policies, conditions) = if vary[0].place == Place::Conditions {
                    (other, total)
                } else {
                    (total, other)
                };
                if let Some(fault) = too_many_cases(policies, conditions, events, "vary") {
                    return Err(error::invalid_settings(vec![fault]));
                }
            }
            self.left_out += u32::try_from(product - distinct)
                .unwrap_or_else(|_| unreachable!("two lists have fewer than a million pairs"));
        }
        for &one in &indices[0] {
            for &two in &indices[1] {
                self.add(vary, &[(0, one), (1, two)])?;
            }
        }
        Ok(())
    }

    // A written entry occurs in the product if fixing its column gives a
    // known row and its column occurs on the first row. Keep replan_days
    // on the row since its release window can follow it.
    fn overlap(&self, vary: &[Vary], axes: &[HashSet<T>; 2]) -> Result<usize, Error> {
        let column = usize::from(vary[1].setting != "replan_days");
        let row = 1 - column;
        let (a, b) = (&vary[row], &vary[column]);
        let field = setting(b, column)?;
        let mut prototype = self.first.clone();
        change(&mut prototype, a, setting(a, row)?, &a.values[0]);
        let mut count = 0;
        for entry in &self.known {
            let mut written = object(entry)?;
            let value = if b.place == Place::ItemSettings {
                let items = written.get(Place::ItemSettings.key());
                let change = items
                    .and_then(|items| items.get(&b.setting))
                    .unwrap_or(&Value::Null);
                if let Some(group) = b.group {
                    by_group(change, field)
                        .remove(group.key())
                        .unwrap_or(Value::Null)
                } else {
                    change.clone()
                }
            } else {
                written.get(&b.setting).cloned().unwrap_or(Value::Null)
            };
            change(&mut written, b, field, &b.values[0]);
            if axes[row].contains(&nameless::<T>(&written)?) {
                let mut first = prototype.clone();
                change(&mut first, b, field, &value);
                (self.fill)(&mut first);
                count += usize::from(axes[column].contains(&nameless::<T>(&first)?));
            }
        }
        Ok(count)
    }

    /// Counts distinct choices before making any complete copies.
    fn add(&mut self, vary: &[Vary], values: &[(usize, usize)]) -> Result<(), Error> {
        if self.entries.is_empty() {
            return Ok(());
        }
        let mut fields = self.first.clone();
        for &(index, value) in values {
            let row = &vary[index];
            change(&mut fields, row, setting(row, index)?, &row.values[value]);
        }
        (self.fill)(&mut fields);
        if self.known.insert(nameless(&fields)?) {
            self.pending.push(values.to_vec());
        } else {
            self.left_out += 1;
        }
        Ok(())
    }

    fn count(&self) -> usize {
        self.entries.len() + self.pending.len()
    }

    fn build(&mut self, vary: &[Vary]) -> Result<(), Error> {
        self.known.clear();
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut first = object(&self.entries[0])?;
        if !self.first.contains_key(RELEASE_DAYS) {
            first.remove(RELEASE_DAYS);
        }
        for choices in self.pending.drain(..) {
            let mut fields = first.clone();
            let mut texts = Vec::new();
            let mut values = Vec::new();
            for (index, value) in choices {
                let row = &vary[index];
                let field = setting(row, index)?;
                let chosen = &row.values[value];
                change(&mut fields, row, field, chosen);
                texts.push(describe(field, row.group, chosen));
                values.push((
                    row.setting.clone(),
                    format!("vary[{index}].values[{value}]"),
                ));
            }
            (self.fill)(&mut fields);
            let name = unique_name(texts.join("; "), &mut self.names);
            fields.insert("name".to_owned(), json!(name));
            self.origins
                .insert(self.entries.len(), Origin { name, values });
            self.entries.push(entry(fields)?);
        }
        Ok(())
    }
}

fn setting(row: &Vary, index: usize) -> Result<&'static Setting, Error> {
    registry::setting(row.place, &row.setting).ok_or_else(|| {
        let message = format!("is not a setting of {}", row.place.key());
        error::invalid_settings(vec![SettingFault::new(
            format!("vary[{index}].setting"),
            message,
        )])
    })
}

/// Returns the release window of a policy that names none.
///
/// It is long enough for the work until the next MRP run.
fn default_release_days(replan_days: u32) -> u32 {
    DEFAULT_RELEASE_DAYS.max(replan_days)
}

/// Adds an omitted release window, which depends on the days between two MRP runs.
fn fill_release_days(policy: &mut Map<String, Value>) {
    let replan_days = policy.get("replan_days").and_then(Value::as_u64);
    let replan_days = replan_days.and_then(|days| u32::try_from(days).ok());
    let days = default_release_days(replan_days.unwrap_or(0));
    policy.entry(RELEASE_DAYS).or_insert_with(|| json!(days));
}

/// Returns the omitted settings of a policy whose default depends on another setting.
fn followed(release_omitted: bool) -> Vec<&'static str> {
    release_omitted
        .then_some(RELEASE_DAYS)
        .into_iter()
        .collect()
}

/// Names each made policy whose filled release window differs from the first policy.
fn release_warnings(policies: &List<Policy>) -> Vec<String> {
    let first = &policies.entries[0];
    let label = registry::setting(Place::Policy, RELEASE_DAYS)
        .map_or(RELEASE_DAYS, |setting| setting.label);
    let mut warnings = Vec::new();
    for (index, origin) in &policies.origins {
        let chosen = origin.values.iter().any(|(key, _)| key == RELEASE_DAYS);
        let policy = &policies.entries[*index];
        let days = (policy.release_days, first.release_days);
        if let (false, (Some(own), Some(base))) = (chosen || days.0 == days.1, days) {
            let name = &policy.name;
            warnings.push(format!(
                "Policy {name} also has another {label}: {own} and not {base}."
            ));
        }
    }
    warnings
}

fn object(entry: &impl Serialize) -> Result<Map<String, Value>, Error> {
    match serde_json::to_value(entry) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(_) => unreachable!("a policy and a condition are JSON objects"),
        Err(source) => Err(sqlx::Error::Encode(Box::new(source)).into()),
    }
}

// The values of vary have the rules of their settings, so this always works for them.
fn entry<T: DeserializeOwned>(fields: Map<String, Value>) -> Result<T, Error> {
    serde_json::from_value(Value::Object(fields)).map_err(|source| {
        let fault = SettingFault::new("vary", format!("has a wrong value: {source}"));
        error::invalid_settings(vec![fault])
    })
}

/// Returns an entry that is equal to every entry with the same effect.
///
/// It has no name, and each item setting has one change for each of its groups.
fn nameless<T: DeserializeOwned>(fields: &Map<String, Value>) -> Result<T, Error> {
    let mut fields = fields.clone();
    fields.insert("name".to_owned(), json!(""));
    if let Some(Value::Object(items)) = fields.get_mut(Place::ItemSettings.key()) {
        for (key, value) in items.iter_mut() {
            if let Some(setting) = registry::setting(Place::ItemSettings, key) {
                *value = Value::Object(by_group(value, setting));
            }
        }
    }
    entry(fields)
}

/// Returns the changes of an item setting with one entry for each group that it changes.
fn by_group(value: &Value, setting: &Setting) -> Map<String, Value> {
    let modes = [Mode::Set, Mode::Percent];
    match value {
        Value::Object(changes) if modes.iter().any(|mode| changes.contains_key(mode.key())) => {
            let groups = setting.groups.iter();
            groups
                .map(|group| (group.key().to_owned(), value.clone()))
                .collect()
        }
        Value::Object(changes) => changes.clone(),
        _ => Map::new(),
    }
}

/// Puts one value of `vary` into an entry. Null removes the change.
fn change(fields: &mut Map<String, Value>, row: &Vary, setting: &Setting, value: &Value) {
    let key = row.setting.clone();
    if row.place != Place::ItemSettings {
        if value.is_null() {
            fields.remove(&key);
        } else {
            fields.insert(key, value.clone());
        }
        return;
    }
    let place = Place::ItemSettings.key();
    let items = fields.entry(place).or_insert_with(|| json!({}));
    let Value::Object(items) = items else {
        unreachable!("the item settings are a JSON object");
    };
    let value = match row.group {
        // The other groups keep what the first policy has.
        Some(group) => {
            let mut groups = by_group(items.get(&key).unwrap_or(&Value::Null), setting);
            if value.is_null() {
                groups.remove(group.key());
            } else {
                groups.insert(group.key().to_owned(), value.clone());
            }
            Value::Object(groups)
        }
        None => value.clone(),
    };
    if value.as_object().is_some_and(|value| !value.is_empty()) {
        items.insert(key, value);
    } else {
        items.remove(&key);
    }
}

/// Returns the label of a setting with its value, for the name of an entry.
fn describe(setting: &Setting, group: Option<ItemGroup>, value: &Value) -> String {
    let group = group.map(|group| format!(", {}", group.plural()));
    let group = group.unwrap_or_default();
    format!("{}{group}: {}", setting.label, value_text(setting, value))
}

fn value_text(setting: &Setting, value: &Value) -> String {
    let percent = value.get(Mode::Percent.key()).and_then(Value::as_str);
    if let Some(percent) = percent.and_then(decimal) {
        let sign = if percent > Decimal::ZERO { "+" } else { "" };
        return format!("{sign}{} %", percent.normalize());
    }
    let value = value.get(Mode::Set.key()).unwrap_or(value);
    let mut choices = setting.choices.unwrap_or_default().iter();
    if let Some(choice) = choices.find(|choice| json!(choice.value) == *value) {
        return choice.label.to_owned();
    }
    match value {
        Value::Null => "stored".to_owned(),
        Value::String(text) => match decimal(text) {
            Some(number) if setting.value_type == ValueType::Decimal => {
                number.normalize().to_string()
            }
            _ => text.chars().take(MAX_TEXT).collect(),
        },
        other => other.to_string(),
    }
}

/// Adds a policy or a condition for each value of `vary`.
///
/// The system settings are already in the settings, so equal entries are equal here.
/// This adds an omitted release window, because it depends on the days between two MRP
/// runs. If the first policy has none, each copy of it gets its own.
/// A made entry that is equal to an earlier one is left out. Nobody loses an entry
/// that the user wrote.
///
/// # Errors
///
/// Returns [invalid settings](Error::is_invalid_settings) for too many cases, and
/// for each value that the rules of the complete run refuse.
pub(crate) fn expand(
    settings: RunSettings,
    vary: &[Vary],
    combinations: bool,
) -> Result<Expanded, Error> {
    let mut settings = settings;
    let release_omitted = settings
        .policies
        .first()
        .is_some_and(|p| p.release_days.is_none());
    let mut from_default = Vec::new();
    for policy in &mut settings.policies {
        from_default.push(followed(policy.release_days.is_none()));
        let days = default_release_days(policy.replan_days);
        policy.release_days.get_or_insert(days);
    }
    if vary.is_empty() {
        return Ok(Expanded {
            settings,
            generated_from: None,
            origins: Origins::default(),
            warnings: Vec::new(),
            from_default,
        });
    }
    let written = (settings.policies.len(), settings.conditions.len());
    // Move the lists out before serializing comparison keys. Only policies
    // with the same lists can duplicate a generated policy.
    let items: Vec<_> = settings
        .policies
        .iter_mut()
        .map(|p| std::mem::take(&mut p.item_settings.items))
        .collect();
    let hours: Vec<_> = settings
        .policies
        .iter_mut()
        .map(|p| std::mem::take(&mut p.extra_hours))
        .collect();
    let mut policies = List::<Policy>::new(
        settings.policies,
        |policy| &policy.name,
        |a, b| hours[a] == hours[b] && items[a] == items[b],
        fill_release_days,
    )?;
    if release_omitted {
        policies.first.remove(RELEASE_DAYS);
    }
    let mut conditions = List::<Condition>::new(
        settings.conditions,
        |condition| &condition.name,
        |_, _| true,
        |_| (),
    )?;
    let of_condition = |entry: usize| vary[entry].place == Place::Conditions;
    let values = |entry: usize| (0..vary[entry].values.len()).map(move |value| (entry, value));
    let events = settings.event_variants.combinations();
    // Every policy runs in every condition, so a mixed pair has all combinations already.
    if combinations && vary.len() == 2 && of_condition(0) == of_condition(1) {
        if of_condition(0) {
            conditions.pairs(vary, written.0, events)?;
        } else {
            policies.pairs(vary, written.1, events)?;
        }
    } else {
        for value in (0..vary.len()).flat_map(values) {
            if of_condition(value.0) {
                conditions.add(vary, &[value])?;
            } else {
                policies.add(vary, &[value])?;
            }
        }
    }
    let count = (policies.count(), conditions.count());
    if let Some(fault) = too_many_cases(count.0, count.1, events, "vary") {
        return Err(error::invalid_settings(vec![fault]));
    }
    crate::settings::check_entries(
        items.iter().map(Vec::len),
        items.first().map_or(0, Vec::len),
        policies.pending.len(),
        0,
    )?;
    for ((policy, items), hours) in policies.entries.iter_mut().zip(items).zip(hours) {
        policy.item_settings.items = items;
        policy.extra_hours = hours;
    }
    policies.build(vary)?;
    conditions.build(vary)?;
    let warnings = release_warnings(&policies);
    // The made policies come after the written ones, in the order of their positions.
    from_default.extend(policies.origins.values().map(|origin| {
        let chosen = origin.values.iter().any(|(key, _)| key == RELEASE_DAYS);
        followed(release_omitted && !chosen)
    }));
    settings.policies = policies.entries;
    settings.conditions = conditions.entries;
    let origins = Origins {
        policies: policies.origins,
        conditions: conditions.origins,
    };
    let rows = vary.iter().map(|row| {
        json!({
            "place": row.place.key(), "setting": row.setting,
            "group": row.group.map(ItemGroup::key), "values": row.values
        })
    });
    let generated_from = json!({
        "vary": rows.collect::<Vec<_>>(), "vary_combinations": combinations,
        "policies": written.0, "conditions": written.1,
        "left_out": policies.left_out + conditions.left_out
    });
    Ok(Expanded {
        settings,
        generated_from: Some(generated_from),
        origins,
        warnings,
        from_default,
    })
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;

    /// A run whose first policy changes one item setting for all items.
    fn run(items: &Value) -> RunSettings {
        let policy = json!({"name": "base", "item_settings": items});
        let start = NaiveDate::from_ymd_opt(2026, 1, 5);
        serde_json::from_value(json!({"start_date": start, "policies": [policy]})).unwrap()
    }

    fn vary(place: Place, setting: &str, group: Option<ItemGroup>, values: &Value) -> Vary {
        Vary {
            place,
            setting: setting.into(),
            group,
            values: values.as_array().unwrap().clone(),
        }
    }

    fn items(expanded: &Expanded) -> Vec<(String, Value)> {
        let policies = expanded.settings.policies.iter().skip(1);
        policies
            .map(|row| (row.name.clone(), json!(row.item_settings)))
            .collect()
    }

    #[test]
    fn a_group_changes_alone_and_null_means_the_stored_value() {
        let five = json!({"set": 5});
        let base = run(&json!({"safety_stock_days": five}));
        let place = Place::ItemSettings;
        let purchased = Some(ItemGroup::Purchased);
        let values = json!([{"set": 20}, null, {"set": 5}]);
        let list = [
            vary(place, "safety_stock_days", purchased, &values),
            vary(place, "order_early_days", None, &json!([null, {"set": 3}])),
            vary(
                place,
                "fixed_order_qty",
                None,
                &json!([{"percent": "-20.0"}]),
            ),
            vary(place, "planning_method", None, &json!([{"set": "rop"}])),
        ];
        let expanded = expand(base, &list, false).unwrap();
        let groups = json!({"assembly": five, "finished": five});
        let mut all = groups.clone();
        all["purchased"] = json!({"set": 20});
        let with = |key: &str, value: Value| json!({"safety_stock_days": five, key: value});
        assert_eq!(
            items(&expanded),
            [
                (
                    "Safety stock in days, purchased items: 20".into(),
                    json!({"safety_stock_days": all})
                ),
                (
                    "Safety stock in days, purchased items: stored".into(),
                    json!({"safety_stock_days": groups})
                ),
                (
                    "Order early: 3".into(),
                    with("order_early_days", json!({"set": 3}))
                ),
                (
                    "Fixed order quantity: -20 %".into(),
                    with("fixed_order_qty", json!({"percent": "-20.0"}))
                ),
                (
                    "Planning method: Reorder point".into(),
                    with("planning_method", json!({"set": "rop"}))
                ),
            ]
        );
        // The value of the first policy again, once as a group and once as null.
        let from = expanded.generated_from.unwrap();
        assert_eq!(from["left_out"], 2);
        assert_eq!(
            (&from["policies"], &from["conditions"]),
            (&json!(1), &json!(1))
        );
        assert_eq!(from["vary"][0]["group"], "purchased");
        assert_eq!(from["vary"][0]["values"], values);
    }

    #[test]
    fn null_without_a_group_removes_the_complete_setting() {
        let base = run(&json!({"safety_stock_days": {"purchased": {"set": 5}}}));
        let list = [vary(
            Place::ItemSettings,
            "safety_stock_days",
            None,
            &json!([null]),
        )];
        let expanded = expand(base, &list, false).unwrap();
        let name = "Safety stock in days: stored".to_owned();
        assert_eq!(items(&expanded), [(name, json!({}))]);
    }

    #[test]
    fn conditions_and_policies_multiply_and_two_conditions_give_pairs() {
        let lead = json!([{"percent": "20"}, {"set": 40}]);
        let lead = vary(Place::Conditions, "supplier_lead_time_days", None, &lead);
        let sales = vary(
            Place::Conditions,
            "sales_qty",
            None,
            &json!([{"percent": "-10"}]),
        );
        let early = vary(Place::Policy, "max_days_early", None, &json!([14, -1]));
        let names = |vary: &[Vary]| {
            let settings = expand(run(&json!({})), vary, true).unwrap().settings;
            let policies = settings.policies.into_iter().map(|row| row.name);
            let conditions = settings.conditions.into_iter().map(|row| row.name);
            (policies.collect::<Vec<_>>(), conditions.collect::<Vec<_>>())
        };
        let (policies, conditions) = names(&[lead.clone(), early]);
        assert_eq!(policies, ["base", "Early start: 14", "Early start: -1"]);
        assert_eq!(
            conditions,
            [
                "stored data",
                "Supplier lead time: +20 %",
                "Supplier lead time: 40"
            ]
        );
        let (policies, conditions) = names(&[lead, sales]);
        assert_eq!(policies, ["base"]);
        assert_eq!(
            conditions,
            [
                "stored data",
                "Supplier lead time: +20 %; Sales quantity: -10 %",
                "Supplier lead time: 40; Sales quantity: -10 %"
            ]
        );
    }

    #[test]
    fn an_omitted_release_window_follows_the_days_of_each_copy() {
        let place = Place::Policy;
        let replan = vary(place, "replan_days", None, &json!([1, 7, 30]));
        let release = vary(place, "release_days", None, &json!([7, 40]));
        let expanded = expand(run(&json!({})), &[replan.clone(), release.clone()], false).unwrap();
        let policies = expanded.settings.policies.iter();
        let windows = policies.map(|row| (row.name.as_str(), row.release_days));
        assert_eq!(
            windows.collect::<Vec<_>>(),
            [
                ("base", Some(7)),
                ("Days between MRP runs: 7", Some(7)),
                ("Days between MRP runs: 30", Some(30)),
                ("Release window: 40", Some(40)),
            ]
        );
        // The value 7 is the filled value of the first policy.
        assert_eq!(expanded.generated_from.unwrap()["left_out"], 2);
        let also =
            "Policy Days between MRP runs: 30 also has another Release window: 30 and not 7.";
        assert_eq!(expanded.warnings, [also]);
        // The user or vary wrote the window of the last one.
        let followed = [
            vec![RELEASE_DAYS],
            vec![RELEASE_DAYS],
            vec![RELEASE_DAYS],
            vec![],
        ];
        assert_eq!(expanded.from_default, followed);
        assert!(expanded.settings.validate(1).is_ok());

        // Both values of a pair decide, and nobody fills a value that the user wrote.
        let expanded = expand(run(&json!({})), &[replan.clone(), release], true).unwrap();
        assert_eq!(expanded.warnings, Vec::<String>::new());
        let faults = expanded.settings.validate(1).unwrap_err();
        let faults = expanded.origins.rename_all(faults.setting_faults());
        let texts: Vec<_> = faults.iter().map(ToString::to_string).collect();
        let short = "must be 0 or at least Days between MRP runs";
        assert_eq!(texts, [format!("vary[1].values[0] {short}")]);

        let mut written = run(&json!({}));
        written.policies[0].release_days = Some(7);
        written.policies.push(Policy::new("own"));
        let expanded = expand(written, &[replan], false).unwrap();
        let followed: [Vec<&str>; 4] = [vec![], vec![RELEASE_DAYS], vec![], vec![]];
        assert_eq!(expanded.from_default, followed);
        assert_eq!(expanded.warnings, Vec::<String>::new());
        let faults = expanded.settings.validate(1).unwrap_err();
        assert_eq!(
            expanded.origins.rename_all(faults.setting_faults())[0].to_string(),
            format!(
                "vary[0].values[2] gives the policy \"Days between MRP runs: 30\", \
                 in which Release window {short}"
            )
        );
    }

    #[test]
    fn a_fault_of_a_made_entry_names_the_value() {
        let list = [
            vary(Place::Policy, "replan_days", None, &json!([7, 200])),
            vary(
                Place::Policy,
                "display_horizon_days",
                None,
                &json!([60, 90]),
            ),
        ];
        let expanded = expand(run(&json!({})), &list, true).unwrap();
        let faults = expanded.settings.validate(1).unwrap_err();
        let faults = expanded.origins.rename_all(faults.setting_faults());
        let texts: Vec<_> = faults.iter().map(ToString::to_string).collect();
        assert_eq!(
            texts,
            [
                "vary[1].values[0] must be at least Days between MRP runs",
                "vary[1].values[1] must be at least Days between MRP runs"
            ]
        );
        let expanded = expand(run(&json!({})), &list[..1], false).unwrap();
        let faults = expanded.settings.validate(1).unwrap_err();
        let faults = expanded.origins.rename_all(faults.setting_faults());
        assert_eq!(
            faults[0].to_string(),
            "vary[0].values[1] gives the policy \"Days between MRP runs: 200\", \
             in which Planning horizon must be at least Days between MRP runs"
        );
        // The path of an entry of the user stays.
        let own = SettingFault::new("policies[0].name", "must not be empty");
        assert_eq!(expanded.origins.rename(own.clone()), own);
    }

    #[test]
    fn counting_values_defers_policy_copies() {
        let mut list = List::new(
            vec![Policy::new("base")],
            |p| &p.name,
            |_, _| true,
            fill_release_days,
        )
        .unwrap();
        let vary = [Vary {
            place: Place::Policy,
            setting: "replan_days".into(),
            group: None,
            values: vec![json!(3)],
        }];
        list.add(&vary, &[(0, 0)]).unwrap();
        assert_eq!(list.entries.len(), 1);
    }

    #[test]
    fn written_item_quantities_compare_by_value() {
        let mut base =
            run(&json!({"items":[{"item":"a","site":"b","safety_stock_qty":{"set":"1.00"}}]}));
        let mut other = base.policies[0].clone();
        other.name = "other".into();
        other.item_settings.items[0].safety_stock_qty =
            Some(sim_core::settings::Change::Set(1.into()));
        other.replan_days = 2;
        base.policies.push(other);
        let values = [vary(Place::Policy, "replan_days", None, &json!([2, 3]))];
        let expanded = expand(base, &values, false).unwrap();
        let policies = &expanded.settings.policies;
        assert_eq!(policies.len(), 3);
        assert_eq!(policies[2].item_settings, policies[0].item_settings);
    }
}
