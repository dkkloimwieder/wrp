//! Parts of the input that the simulation does not use yet.
//!
//! The reader knows them and checks them, but a run must not ignore them
//! silently. Whoever builds a part removes its line here.

use sim_core::registry::Place;
use sim_core::settings::{RunSettings, SettingFault};

use crate::Vary;

const MESSAGE: &str = "is not built yet";

const CONDITIONS: &[&str] = &[
    "supplier_lead_time_days",
    "transfer_days",
    "setup_time",
    "sales_qty",
    "sales_known_days",
];

/// Returns whether a run uses this setting.
pub(crate) fn is_built(place: Place, key: &str) -> bool {
    match place {
        Place::Conditions => !CONDITIONS.contains(&key),
        Place::Policy | Place::ItemSettings | Place::EventVariants => true,
    }
}

/// Returns a fault for each part of valid settings that has no effect yet.
pub(crate) fn faults(run: &RunSettings, vary: &[Vary]) -> Vec<SettingFault> {
    let mut faults = Vec::new();
    for (index, condition) in run.conditions.iter().enumerate() {
        let keys = condition.keys().into_iter();
        for key in keys.filter(|key| CONDITIONS.contains(key)) {
            let field = format!("conditions[{index}].{key}");
            faults.push(SettingFault::new(field, MESSAGE));
        }
    }
    for (index, entry) in vary.iter().enumerate() {
        if !is_built(entry.place, &entry.setting) {
            let field = format!("vary[{index}].setting");
            faults.push(SettingFault::new(field, MESSAGE));
        }
    }
    faults
}
