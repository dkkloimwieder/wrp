//! Conditions of a run: the world outside of our own decisions.

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};

use super::items::{check_change, plain};
use super::{Change, EventChoice, Faults};
use crate::registry::Place;

/// Name of the condition of a run that has no list of conditions.
pub const STORED_DATA: &str = "stored data";

/// One set of outside conditions. Each policy runs in each of them.
///
/// An absent change keeps the stored data.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    /// Unique name in the results.
    pub name: String,
    /// Real and planned lead time of purchases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_lead_time_days: Option<Change<u32>>,
    /// Real and planned days of a transfer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_days: Option<Change<u32>>,
    /// Real and planned setup times.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_time: Option<Change<Decimal>>,
    /// Open quantity of each sales line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sales_qty: Option<Change<Decimal>>,
    /// Days before its need date on which a plan sees a sale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sales_known_days: Option<Change<u32>>,
    /// The variant of each random event that is on.
    ///
    /// [crate::matrix::matrix] sets it. An entry of the settings does not have it.
    #[serde(skip)]
    pub event_variants: EventChoice,
}

impl Condition {
    /// Creates a condition with a name and without a change.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            supplier_lead_time_days: None,
            transfer_days: None,
            setup_time: None,
            sales_qty: None,
            sales_known_days: None,
            event_variants: EventChoice::default(),
        }
    }

    /// Returns whether the planning inputs or the factory differ from the stored data.
    ///
    /// The events and the notice of sales change only the trials.
    #[must_use]
    pub fn changes_data(&self) -> bool {
        !self.has_same_data(&Self::new(STORED_DATA))
    }

    /// Returns whether two conditions have the same planning inputs and the same factory.
    #[must_use]
    pub fn has_same_data(&self, other: &Self) -> bool {
        self.data_key() == other.data_key()
    }

    /// Returns the changes shared by cases with the same planning and factory data.
    pub fn data_key(&self) -> impl Eq + std::hash::Hash + use<> {
        (
            self.supplier_lead_time_days,
            self.transfer_days,
            self.setup_time,
            self.sales_qty,
        )
    }

    /// Returns the days before its need date on which a plan sees a sale.
    ///
    /// Absent means that a plan sees every sale from the start on.
    #[must_use]
    pub fn known_days(&self) -> Option<u32> {
        match self.sales_known_days {
            Some(Change::Set(days)) => Some(days),
            // The rules refuse a percent.
            Some(Change::Percent(_)) | None => None,
        }
    }

    /// Returns the keys of the changes that are present.
    #[must_use]
    pub fn keys(&self) -> Vec<&'static str> {
        // A new field does not compile until it is here.
        let Self {
            name: _,
            event_variants: _,
            supplier_lead_time_days,
            transfer_days,
            setup_time,
            sales_qty,
            sales_known_days,
        } = self;
        let rows = [
            ("supplier_lead_time_days", supplier_lead_time_days.is_some()),
            ("transfer_days", transfer_days.is_some()),
            ("setup_time", setup_time.is_some()),
            ("sales_qty", sales_qty.is_some()),
            ("sales_known_days", sales_known_days.is_some()),
        ];
        let present = rows.into_iter().filter(|(_, present)| *present);
        present.map(|(key, _)| key).collect()
    }

    /// Checks every change.
    pub(super) fn validate(&self, path: &str, faults: &mut Faults) {
        // A new field does not compile until it is here.
        let Self {
            name: _,
            event_variants: _,
            supplier_lead_time_days,
            transfer_days,
            setup_time,
            sales_qty,
            sales_known_days,
        } = self;
        let rows = [
            (
                "supplier_lead_time_days",
                supplier_lead_time_days.as_ref().map(plain),
            ),
            ("transfer_days", transfer_days.as_ref().map(plain)),
            ("setup_time", setup_time.as_ref().map(plain)),
            ("sales_qty", sales_qty.as_ref().map(plain)),
            ("sales_known_days", sales_known_days.as_ref().map(plain)),
        ];
        for (key, change) in rows {
            if let Some(change) = change {
                let field = format!("{path}.{key}");
                check_change(Place::Conditions, key, &field, None, change, faults);
            }
        }
    }
}

/// Returns the conditions of a run that names none.
pub(super) fn stored_data() -> Vec<Condition> {
    vec![Condition::new(STORED_DATA)]
}

/// Reads the list. An empty list means the same as an omitted one.
pub(super) fn read_list<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Condition>, D::Error> {
    let list = Vec::deserialize(deserializer)?;
    Ok(if list.is_empty() { stored_data() } else { list })
}
