//! Change objects of the item settings and of the conditions in JSON.

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use sim_core::registry::{Mode, Setting, ValueType};
use sim_core::settings::{FaultCode, ItemGroup, SettingFault};

const ONE_MODE: &str = "must have exactly one of set and percent";
pub(crate) const DECIMAL: &str = "must be a decimal number as text, such as \"12.5\"";

/// Reads one change, or one change for each item group if `grouped` is true.
///
/// Returns only the parts without a fault, so no later rule judges a wrong
/// value again. Null means the same as an omitted value.
pub(crate) fn read_change(
    value: &Value,
    setting: &Setting,
    grouped: bool,
    path: &str,
    faults: &mut Vec<SettingFault>,
) -> Option<Value> {
    let Value::Object(object) = value else {
        faults.push(SettingFault::new(
            path,
            "must be an object with set or percent",
        ));
        return None;
    };
    let present = |name: &str| object.get(name).filter(|value| !value.is_null());
    let groups = ItemGroup::ALL.into_iter().filter(|_| grouped);
    let modes = [Mode::Set, Mode::Percent];
    let mut unknown = false;
    for name in object.keys() {
        let known = modes.iter().any(|mode| mode.key() == name)
            || groups.clone().any(|group| group.key() == name);
        if !known {
            unknown = true;
            let place = format!("{path}.{name}");
            faults.push(SettingFault::new(place, "is not a known setting"));
        }
    }
    let modes = modes.into_iter();
    let modes: Vec<_> = modes
        .filter_map(|mode| Some((mode, present(mode.key())?)))
        .collect();
    let groups: Vec<_> = groups
        .filter_map(|group| Some((group, present(group.key())?)))
        .collect();
    match (&modes[..], &groups[..]) {
        ([(mode, value)], []) => read_mode(value, setting, *mode, path, faults),
        ([], [_, ..]) => {
            let mut read = Map::new();
            for (group, value) in groups {
                let place = format!("{path}.{}", group.key());
                if let Some(message) = setting.group_fault(group) {
                    faults.push(SettingFault {
                        code: FaultCode::UnsupportedMode,
                        field: place,
                        message,
                    });
                } else if let Some(change) = read_change(value, setting, false, &place, faults) {
                    read.insert(group.key().to_owned(), change);
                }
            }
            (!read.is_empty()).then_some(Value::Object(read))
        }
        ([_, ..], [_, ..]) => {
            faults.push(SettingFault::new(
                path,
                "must have either one change for all items or one change for each group",
            ));
            None
        }
        _ => {
            // The unknown name is probably the misspelled mode.
            if !unknown {
                faults.push(SettingFault::new(path, ONE_MODE));
            }
            None
        }
    }
}

fn read_mode(
    value: &Value,
    setting: &Setting,
    mode: Mode,
    path: &str,
    faults: &mut Vec<SettingFault>,
) -> Option<Value> {
    let field = format!("{path}.{}", mode.key());
    if let Some(message) = setting.mode_fault(mode) {
        faults.push(SettingFault {
            code: FaultCode::UnsupportedMode,
            field,
            message,
        });
        return None;
    }
    let value_type = match mode {
        Mode::Set => setting.value_type,
        Mode::Percent => ValueType::Decimal,
    };
    let message = match value_type {
        ValueType::Whole => match whole(value) {
            Some(number) => setting.number_fault(mode, number),
            None => Some("must be a whole number".to_owned()),
        },
        ValueType::Decimal => match value.as_str().and_then(decimal) {
            Some(number) => setting.number_fault(mode, number),
            None => Some(DECIMAL.to_owned()),
        },
        ValueType::Choice | ValueType::Flag | ValueType::Text => {
            let choices = setting.choices.unwrap_or_default().iter();
            let choices: Vec<_> = choices.map(|choice| json!(choice.value)).collect();
            let known: Vec<_> = choices.iter().filter_map(Value::as_str).collect();
            (!choices.contains(value)).then(|| format!("must be one of: {}", known.join(", ")))
        }
    };
    if let Some(message) = message {
        faults.push(SettingFault::new(field, message));
        return None;
    }
    Some(json!({mode.key(): value}))
}

/// Reads a whole JSON number.
pub(crate) fn whole(value: &Value) -> Option<Decimal> {
    let number = value.as_i64().map(Decimal::from);
    number.or_else(|| value.as_u64().map(Decimal::from))
}

/// Reads a decimal text without loss.
pub(crate) fn decimal(text: &str) -> Option<Decimal> {
    if text.contains('_') {
        return None;
    }
    Decimal::from_str_exact(text).ok()
}
