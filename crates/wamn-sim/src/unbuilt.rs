//! Parts of the input that the simulation does not use yet.
//!
//! The reader knows them and checks them, but a run must not ignore them
//! silently. Whoever builds a part removes its line here.

use sim_core::registry::Place;
use sim_core::settings::{Condition, EventChoice, RunSettings, STORED_DATA, SettingFault};

use crate::Vary;

const MESSAGE: &str = "is not built yet";

const ITEM_SETTINGS: &[&str] = &[
    "safety_stock_qty",
    "safety_stock_days",
    "order_period_days",
    "fixed_order_qty",
    "reorder_point_qty",
    "max_stock_qty",
    "order_early_days",
    "planned_yield_pct",
    "scrap_allowance_pct",
    "planning_method",
    "forecast_qty",
];

/// Returns whether a run uses this setting.
pub(crate) fn is_built(place: Place, key: &str) -> bool {
    match place {
        Place::ItemSettings => !ITEM_SETTINGS.contains(&key),
        Place::Conditions => false,
        Place::Policy | Place::EventVariants => true,
    }
}

/// Returns a fault for each part of valid settings that has no effect yet.
pub(crate) fn faults(run: &RunSettings, vary: &[Vary]) -> Vec<SettingFault> {
    let mut faults = Vec::new();
    for (index, policy) in run.policies.iter().enumerate() {
        let keys = policy.item_settings.keys().into_iter();
        for key in keys.filter(|key| ITEM_SETTINGS.contains(key)) {
            let field = format!("policies[{index}].item_settings.{key}");
            faults.push(SettingFault::new(field, MESSAGE));
        }
    }
    // The result tables have no column for the condition yet. The start gives the only
    // condition its event variants, and they are part of the stored settings.
    let conditions = run.conditions.iter().map(|condition| Condition {
        event_variants: EventChoice::default(),
        ..condition.clone()
    });
    if !conditions.eq([Condition::new(STORED_DATA)]) {
        faults.push(SettingFault::new("conditions", MESSAGE));
    }
    if run.event_variants.combinations() > 1 {
        let message = format!("with several variants of one event {MESSAGE}");
        faults.push(SettingFault::new("event_variants", message));
    }
    for (index, entry) in vary.iter().enumerate() {
        if !is_built(entry.place, &entry.setting) {
            let field = format!("vary[{index}].setting");
            faults.push(SettingFault::new(field, MESSAGE));
        }
    }
    faults
}
