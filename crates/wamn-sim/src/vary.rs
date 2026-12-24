//! The list `vary`: settings that a run compares with several values.

use std::collections::BTreeSet;

use serde_json::{Map, Value};
use sim_core::registry::{self, Mode, Place, Setting, ValueType};
use sim_core::settings::{FaultCode, ItemGroup, RunSettings, SettingFault};

use crate::change::{decimal, read_change};
use crate::settings::read_policy_value;
use crate::{Error, error};

/// Most entries of the list.
const MAX_ENTRIES: usize = 20;
/// Most values of an entry. The first policy or condition is one more case.
const MAX_VALUES: usize = 49;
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
}

/// Adds a policy or a condition for each value of `vary`.
///
/// The system settings are already in the settings.
///
/// # Errors
///
/// Returns [invalid settings](Error::is_invalid_settings) for each value that the
/// rules of the complete run refuse.
#[expect(unused_variables, reason = "the combinations are not built yet")]
pub(crate) fn expand(
    settings: RunSettings,
    vary: &[Vary],
    combinations: bool,
) -> Result<Expanded, Error> {
    if !vary.is_empty() {
        let fault = SettingFault::new("vary", "is not built yet");
        return Err(error::invalid_settings(vec![fault]));
    }
    Ok(Expanded {
        settings,
        generated_from: None,
    })
}
