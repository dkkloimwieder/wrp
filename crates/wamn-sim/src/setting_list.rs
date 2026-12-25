//! The list of all settings with their labels, limits and present defaults.

use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::registry::{DISTRIBUTIONS, DefaultValue, EVENTS, Place, SETTINGS, Setting};
use sim_core::settings::ItemGroup;
use sqlx::PgPool;

use crate::{Error, unbuilt};

/// Returns every setting of a policy, of its items, of a condition and every event.
///
/// The defaults of a policy come from the present system settings, and the choices of
/// the forecast are the scenarios with a forecast. `available` is false for a setting
/// that a start refuses, because it is not built yet.
///
/// # Errors
///
/// Returns an error for a database failure.
pub async fn setting_list(pool: &PgPool) -> Result<Value, Error> {
    let system: (bool, Decimal, i32, Option<i32>) = sqlx::query_as(
        "SELECT plan_capacity, capacity_limit_pct, capacity_buffer_days, combine_days
         FROM system_setting WHERE singleton_key",
    )
    .fetch_one(pool)
    .await?;
    let scenarios: Vec<String> = sqlx::query_scalar(
        "SELECT 'baseline' UNION SELECT scenario FROM demand_forecast ORDER BY 1",
    )
    .fetch_all(pool)
    .await?;
    let (plan_capacity, limit, buffer, combine_days) = system;
    let default = |setting: &Setting| match setting.default {
        DefaultValue::Stored => Value::Null,
        DefaultValue::Whole(number) => json!(number),
        DefaultValue::Text(text) => json!(text),
        DefaultValue::Flag(value) => json!(value),
        DefaultValue::System => match setting.key {
            "plan_capacity" => json!(plan_capacity),
            "capacity_limit_pct" => json!(limit.normalize().to_string()),
            "capacity_buffer_days" => json!(buffer),
            "combine_days" => combine_days.map_or_else(|| json!("item"), |days| json!(days)),
            other => unreachable!("the system setting {other:?} has no column here"),
        },
    };
    let mut settings = Vec::with_capacity(SETTINGS.len() + EVENTS.len());
    for setting in SETTINGS {
        let mut row = json!(setting);
        row["default"] = default(setting);
        row["available"] = json!(unbuilt::is_built(setting.place, setting.key));
        if setting.place == Place::Policy && setting.key == "forecast_scenario" {
            let choices = scenarios.iter();
            let choices = choices.map(|name| json!({"value": name, "label": name}));
            row["choices"] = choices.collect();
        }
        settings.push(row);
    }
    settings.extend(EVENTS.iter().map(|event| json!(event)));
    let groups = ItemGroup::ALL.into_iter();
    let groups = groups.map(|group| json!({"value": group.key(), "label": group.label()}));
    Ok(json!({
        "groups": groups.collect::<Vec<_>>(),
        "distributions": DISTRIBUTIONS,
        "settings": settings
    }))
}
