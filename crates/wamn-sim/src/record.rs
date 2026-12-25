//! What a stored run says about its conditions, its progress and its origin.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Map, Value};
use sim_core::settings::STORED_DATA;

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

    /// Returns the number of entries of `vary` that were equal to an earlier one.
    #[must_use]
    pub fn left_out(&self) -> u64 {
        self.generated_from()["left_out"].as_u64().unwrap_or(0)
    }

    /// Estimates the rest of the calculation in seconds.
    ///
    /// The speed counts only the plans that the run really made. The estimate expects that
    /// each open trial leaves out as many of its possible plans as the ended ones did.
    ///
    /// Absent if the run does not calculate, if somebody canceled it, and without a sign
    /// of life in the last minute. It is also absent until as many trials ended as the run
    /// has threads, or all trials if it has fewer. Before that, nobody knows how many plans
    /// a trial needs.
    #[must_use]
    pub fn remaining_seconds(&self, now: DateTime<Utc>) -> Option<u64> {
        let started = self.calculation_started_at?;
        let each = self.seconds_per_replan?;
        let threads = self.settings["threads"].as_u64().unwrap_or(1);
        let first = threads.min(self.trials_total.into()).max(1);
        let working = self.status == RunStatus::Running && self.cancel_requested_at.is_none();
        let early = u64::from(self.trials_done) < first;
        if !working || early || now - self.heartbeat_at > ALIVE {
            return None;
        }
        let worked = (self.heartbeat_at - started).num_milliseconds();
        let made = Decimal::new(worked, 3).checked_div(each)?.round();
        let (done, ended) = (Decimal::from(self.replans_done), self.trials_done);
        let left_out = (done - made).max(Decimal::ZERO);
        let open_trials = self.trials_total.saturating_sub(ended);
        let left_out = left_out.checked_mul(open_trials.into())? / Decimal::from(ended);
        let open = Decimal::from(self.replans_total) - done - left_out;
        let rest = open.max(Decimal::ZERO).checked_mul(each)?;
        rest.ceil().to_u64()
    }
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
