//! The list `vary`: settings that a run compares with several values.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use sim_core::matrix::unique_name;
use sim_core::registry::{self, Mode, Place, Setting, ValueType};
use sim_core::settings::{
    Condition, FaultCode, ItemGroup, Policy, RunSettings, SettingFault, too_many_cases,
};

use crate::change::{decimal, read_change};
use crate::settings::read_policy_value;
use crate::{Error, error};

/// Most entries of the list.
const MAX_ENTRIES: usize = 20;
/// Most values of an entry. The first policy or condition is one more case.
const MAX_VALUES: usize = 49;
/// Most characters of a text value in a name.
const MAX_TEXT: usize = 60;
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
    // The matrix already compares the variants of the events.
    let places = Place::ALL.into_iter();
    let known = places.filter(|place| *place != Place::EventVariants);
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
        for fault in faults {
            let fault = self.rename(fault.clone());
            if !moved.contains(&fault) {
                moved.push(fault);
            }
        }
        moved
    }
}

/// The entries of one list of the settings.
struct List<T> {
    entries: Vec<T>,
    /// The entries without their name, in one form for each meaning.
    known: Vec<T>,
    names: BTreeSet<String>,
    origins: BTreeMap<usize, Origin>,
    left_out: u32,
}

impl<T: Serialize + DeserializeOwned + PartialEq> List<T> {
    fn new(entries: Vec<T>, name: impl Fn(&T) -> &str) -> Result<Self, Error> {
        let names = entries.iter().map(|entry| name(entry).to_owned());
        let names = names.collect();
        let known = entries.iter().map(|entry| nameless(&object(entry)?));
        Ok(Self {
            known: known.collect::<Result<_, _>>()?,
            names,
            entries,
            origins: BTreeMap::new(),
            left_out: 0,
        })
    }

    /// Adds a copy of the first entry with these values, or leaves out an equal one.
    fn add(&mut self, vary: &[Vary], values: &[(usize, usize)]) -> Result<(), Error> {
        let Some(first) = self.entries.first() else {
            return Ok(());
        };
        let mut fields = object(first)?;
        let mut texts = Vec::new();
        let mut paths = Vec::new();
        for (entry, value) in values {
            let row = &vary[*entry];
            let path = format!("vary[{entry}]");
            let Some(setting) = registry::setting(row.place, &row.setting) else {
                let place = row.place.key();
                let message = format!("is not a setting of {place}");
                let fault = SettingFault::new(format!("{path}.setting"), message);
                return Err(error::invalid_settings(vec![fault]));
            };
            let chosen = &row.values[*value];
            change(&mut fields, row, setting, chosen);
            texts.push(describe(setting, row.group, chosen));
            paths.push((row.setting.clone(), format!("{path}.values[{value}]")));
        }
        let same = nameless(&fields)?;
        if self.known.contains(&same) {
            self.left_out += 1;
            return Ok(());
        }
        let name = unique_name(texts.join("; "), &mut self.names);
        fields.insert("name".to_owned(), json!(name));
        let values = paths;
        self.origins
            .insert(self.entries.len(), Origin { name, values });
        self.entries.push(entry(fields)?);
        self.known.push(same);
        Ok(())
    }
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
    if vary.is_empty() {
        return Ok(Expanded {
            settings,
            generated_from: None,
            origins: Origins::default(),
        });
    }
    let written = (settings.policies.len(), settings.conditions.len());
    let mut settings = settings;
    let mut policies = List::<Policy>::new(settings.policies, |policy| &policy.name)?;
    let mut conditions = List::<Condition>::new(settings.conditions, |condition| &condition.name)?;
    let of_condition = |entry: usize| vary[entry].place == Place::Conditions;
    let values = |entry: usize| (0..vary[entry].values.len()).map(move |value| (entry, value));
    let mut add = |values: &[(usize, usize)]| {
        if of_condition(values[0].0) {
            conditions.add(vary, values)
        } else {
            policies.add(vary, values)
        }
    };
    // Every policy runs in every condition, so such a pair has all combinations already.
    if combinations && vary.len() == 2 && of_condition(0) == of_condition(1) {
        for one in values(0) {
            for other in values(1) {
                add(&[one, other])?;
            }
        }
    } else {
        for value in (0..vary.len()).flat_map(values) {
            add(&[value])?;
        }
    }
    let count = (policies.entries.len(), conditions.entries.len());
    let events = settings.event_variants.combinations();
    if let Some(fault) = too_many_cases(count.0, count.1, events, "vary") {
        return Err(error::invalid_settings(vec![fault]));
    }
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
}
