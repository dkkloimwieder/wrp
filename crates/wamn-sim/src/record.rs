//! What a stored run says about its conditions, its progress and its origin.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Map, Value, json};
use sim_core::settings::{OrdersFrom, STORED_DATA, StockFrom};

use crate::store::differences;
use crate::{RunRecord, RunStatus};

/// A run without a newer sign of life is probably dead.
const ALIVE: TimeDelta = TimeDelta::seconds(60);

/// One condition of a stored run.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredCondition {
    /// The name in the results.
    pub name: String,
    /// The changes of its entry in the settings.
    pub settings: Map<String, Value>,
    /// The number of the variant of each random event that is on, from 1.
    pub event_variants: Map<String, Value>,
}

impl RunRecord {
    /// Returns the conditions in the order of their numbers.
    ///
    /// The start stored the matrix, so nobody makes it again. A run from before the
    /// conditions has one with the stored data.
    #[must_use]
    pub fn conditions(&self) -> Vec<StoredCondition> {
        conditions(&self.settings)
    }

    /// Returns for each condition the settings that differ from the first condition.
    ///
    /// The variants of the events are not in it.
    #[must_use]
    pub fn condition_changes(&self) -> Vec<BTreeMap<String, Value>> {
        condition_changes(&self.conditions())
    }

    /// Returns the names of the settings that are not the same in all conditions.
    ///
    /// An event with several variants has the name `event_variants.` and its key.
    #[must_use]
    pub fn varied_conditions(&self) -> BTreeSet<String> {
        let conditions = self.conditions();
        let variants: Vec<BTreeMap<_, _>> = conditions
            .iter()
            .map(|row| {
                let events = row.event_variants.iter();
                events
                    .map(|(event, number)| (format!("event_variants.{event}"), number))
                    .collect()
            })
            .collect();
        let events = differences(&variants).into_iter();
        let settings = self.condition_changes().into_iter();
        settings
            .flat_map(BTreeMap::into_keys)
            .chain(events.flat_map(BTreeMap::into_keys))
            .collect()
    }

    /// Returns what the user wrote before `vary` made more entries, or null.
    #[must_use]
    pub fn generated_from(&self) -> &Value {
        &self.settings["generated_from"]
    }

    /// Returns for each policy the settings that its user left out and whose default depends
    /// on another setting, for example `release_days`.
    ///
    /// The list is empty for a run from before this information.
    #[must_use]
    pub fn from_default(&self) -> Vec<&Value> {
        from_default(&self.settings)
    }

    /// Returns whether the settings name the release of work orders.
    ///
    /// A run from before these settings has none. It made a job real at its start, made a
    /// schedule only with each MRP run, and used the planned dates of its jobs.
    #[must_use]
    pub fn has_release_settings(&self) -> bool {
        has_policy_key(&self.settings, "release_days")
    }

    /// Returns whether the settings name the short production.
    ///
    /// A run from before this setting has none. Its orders kept their quantity and waited until
    /// lost units were made again.
    #[must_use]
    pub fn has_short_production(&self) -> bool {
        has_policy_key(&self.settings, "allow_short_production")
    }

    /// Returns the source of the orders, the source of the stock and the preset of the start.
    ///
    /// The preset is null without generated orders. A run from before these choices used the
    /// rows of the database.
    #[must_use]
    pub fn start_choices(&self) -> [(&'static str, Value); 3] {
        [
            ("orders_from", json!(OrdersFrom::Live)),
            ("stock_from", json!(StockFrom::Live)),
            ("start_preset", Value::Null),
        ]
        .map(|(name, old)| (name, self.settings.get(name).cloned().unwrap_or(old)))
    }

    /// Returns the settings of the start that its user left out and whose default depends on
    /// another setting, for example `generated_orders.min_days`.
    ///
    /// The list is empty for a run from before this information.
    #[must_use]
    pub fn start_from_default(&self) -> Value {
        let paths = self.settings.get("start_from_default").cloned();
        paths.unwrap_or_else(|| json!([]))
    }

    /// Returns the number of entries of `vary` that were equal to an earlier one.
    #[must_use]
    pub fn left_out(&self) -> u64 {
        self.generated_from()["left_out"].as_u64().unwrap_or(0)
    }

    /// Estimates the rest of the calculation in seconds.
    ///
    /// This is the number of open units at the speed of those that the run really made. An MRP
    /// run with its schedule is one unit, and a schedule alone is 0.4 units.
    /// It is never 0 while a trial is open.
    ///
    /// Absent if the run does not calculate, if somebody canceled it, and without a sign
    /// of life in the last minute. It is also absent until as many trials ended as the run
    /// has threads, or all trials if it has fewer. Before that, nobody knows how many plans
    /// a trial needs.
    #[must_use]
    pub fn remaining_seconds(&self, now: DateTime<Utc>) -> Option<u64> {
        let each = self.seconds_per_replan?;
        let threads = self.settings["threads"].as_u64().unwrap_or(1);
        let first = threads.min(self.trials_total.into()).max(1);
        let working = self.status == RunStatus::Running && self.cancel_requested_at.is_none();
        let early = u64::from(self.trials_done) < first;
        if !working || early || now - self.heartbeat_at > ALIVE {
            return None;
        }
        let rest = each.checked_mul(self.open_replans?.into())?;
        rest.ceil().to_u64()
    }
}

// A start stores each setting of its time in every policy.
fn has_policy_key(settings: &Value, key: &str) -> bool {
    let policies = settings["policies"].as_array();
    let mut policies = policies.into_iter().flatten();
    policies.any(|policy| policy.get(key).is_some())
}

/// Does the work of [RunRecord::condition_changes] for conditions without a run.
pub(crate) fn condition_changes(conditions: &[StoredCondition]) -> Vec<BTreeMap<String, Value>> {
    let entries: Vec<BTreeMap<_, _>> = conditions
        .iter()
        .map(|row| row.settings.iter().map(|(k, v)| (k.clone(), v)).collect())
        .collect();
    differences(&entries)
        .into_iter()
        .map(|row| row.into_iter().map(|(k, v)| (k, v.clone())).collect())
        .collect()
}

/// Does the work of [RunRecord::from_default] for settings without a run.
pub(crate) fn from_default(settings: &Value) -> Vec<&Value> {
    static NONE: Value = Value::Array(Vec::new());
    let policies = settings["policies"].as_array().map_or(0, Vec::len);
    let stored = |index| settings["from_default"].get(index).unwrap_or(&NONE);
    (0..policies).map(stored).collect()
}

pub(crate) fn conditions(settings: &Value) -> Vec<StoredCondition> {
    let Some(matrix) = settings["condition_matrix"].as_array() else {
        return vec![StoredCondition {
            name: STORED_DATA.to_owned(),
            settings: Map::new(),
            event_variants: Map::new(),
        }];
    };
    let read = |row: &Value| {
        let entry = row["condition"].as_u64().and_then(|n| n.checked_sub(1));
        let entry = entry.and_then(|index| usize::try_from(index).ok());
        let entry = entry.and_then(|index| settings["conditions"].get(index));
        let mut changes = entry
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        changes.remove("name");
        let variants = row["event_variants"].as_object();
        StoredCondition {
            name: row["name"].as_str().unwrap_or_default().to_owned(),
            settings: changes,
            event_variants: variants.cloned().unwrap_or_default(),
        }
    };
    matrix.iter().map(read).collect()
}
