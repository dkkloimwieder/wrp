//! The list of all settings with their labels, limits and present defaults.

use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::problems::PROBLEMS;
use sim_core::registry::{DISTRIBUTIONS, DefaultValue, EVENTS, Place, SETTINGS, Setting};
use sim_core::settings::{DEFAULT_DAYS, GeneratedOrders, GeneratedStock, ItemGroup, StartPreset};
use sqlx::PgPool;

use crate::Error;
use crate::generate::catalog;

/// Describes a preset with the values that it fills.
///
/// A value that follows another setting is null, because only a start knows it.
fn preset(preset: StartPreset) -> Value {
    let mut orders = json!(GeneratedOrders::new(preset, DEFAULT_DAYS));
    for name in ["min_days", "sales_days", "peak_day"] {
        orders[name] = Value::Null;
    }
    json!({
        "value": preset,
        "label": preset.label(),
        "help": preset.help(),
        "policy": {
            "plan_capacity": StartPreset::PLAN_CAPACITY,
            "combine_days": StartPreset::COMBINE_DAYS,
        },
        "generated_orders": orders,
        "generated_stock": GeneratedStock::default(),
    })
}

/// Returns every setting of the start, of a policy, of its items, of a condition and every
/// event.
///
/// The defaults of a policy come from the present system settings, the choices of
/// the forecast are the scenarios with a forecast, and those of a site are the sites of the
/// database. `available` is true for each setting,
/// because a start accepts all of them.
///
/// # Errors
///
/// Returns an error for a database failure.
pub async fn setting_list(pool: &PgPool) -> Result<Value, Error> {
    let system: (
        bool,
        Decimal,
        i32,
        Option<i32>,
        Decimal,
        Option<i32>,
        i32,
        String,
    ) = sqlx::query_as(
        "SELECT plan_capacity, capacity_limit_pct, capacity_buffer_days, combine_days,
                holding_cost_pct, open_order_tolerance_days, capacity_period_days, combine_start
         FROM system_setting WHERE singleton_key",
    )
    .fetch_one(pool)
    .await?;
    let scenarios: Vec<String> = sqlx::query_scalar(
        "SELECT 'baseline' UNION SELECT scenario FROM demand_forecast ORDER BY 1",
    )
    .fetch_all(pool)
    .await?;
    let sites = catalog::sites(&mut *pool.acquire().await?, None, None).await?;
    let (plan_capacity, limit, buffer, combine_days, holding_cost_pct, tolerance, period, start) =
        system;
    let default = |setting: &Setting| match setting.default {
        DefaultValue::Stored => Value::Null,
        DefaultValue::Whole(number) => json!(number),
        DefaultValue::Text(text) => json!(text),
        DefaultValue::Flag(value) => json!(value),
        DefaultValue::System => match setting.key {
            "combine_start" => json!(start),
            "capacity_period_days" => json!(period),
            "open_order_tolerance_days" => json!(tolerance),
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
        row["available"] = json!(true);
        if setting.place == Place::Policy && setting.key == "forecast_scenario" {
            let choices = scenarios.iter();
            let choices = choices.map(|name| json!({"value": name, "label": name}));
            row["choices"] = choices.collect();
        }
        if setting.place == Place::GeneratedOrders && setting.key == "site" {
            let choices = sites.iter();
            let choices = choices.map(|site| json!({"value": site.number, "label": site.number}));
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
        "presets": StartPreset::ALL.map(preset),
        // The default of the start field holding_cost_pct.
        "holding_cost_pct": holding_cost_pct.normalize().to_string(),
        "problems": PROBLEMS,
        "settings": settings
    }))
}
