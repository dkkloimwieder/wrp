//! Changes of the item settings of a policy in the planning inputs.
//!
//! Only the planner sees these changes. The standard costs and all stock values
//! use the stored data.

use cost_core::StandardCosts;
use mrp_core::PlanningSnapshot;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::SimError;
use crate::demand::AverageDemand;
use crate::input::{CaseStart, PlanningInputs};
use crate::settings::{ItemGroup, Policy, RunSettings};

/// Facts about the stored items that every case shares.
#[derive(Debug, Clone, Default)]
pub struct ItemContext {}

impl ItemContext {
    /// Collects the facts from the stored data.
    ///
    /// # Errors
    ///
    /// Returns invalid start data if an item has no group.
    #[expect(unused_variables, reason = "the item settings are not built yet")]
    pub fn new(snapshot: &PlanningSnapshot, costs: &StandardCosts) -> Result<Self, SimError> {
        Ok(Self::default())
    }
}

/// What one setting changed for the items of one group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemChange {
    /// The key of the setting.
    pub setting: &'static str,
    /// The group of the items.
    pub group: ItemGroup,
    /// Items at a site to which the setting can apply.
    pub items: u32,
    /// Items at a site with another value than before.
    pub changed: u32,
    /// Items at a site that keep their planning method.
    pub not_possible: u32,
    /// Average of the stored values. Absent without a value.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub average_before: Option<Decimal>,
    /// Average of the changed values. Absent without a value.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub average_after: Option<Decimal>,
}

/// Applies the item settings of a policy and returns what they changed.
///
/// The inputs already have the changes of their condition.
///
/// # Errors
///
/// Returns an error if a changed value is outside the numbers of MRP.
#[expect(unused_variables, reason = "the item settings are not built yet")]
pub fn apply(
    inputs: &mut PlanningInputs,
    policy: &Policy,
    context: &ItemContext,
    demand: &AverageDemand,
) -> Result<Vec<ItemChange>, SimError> {
    Ok(Vec::new())
}

/// Returns the warnings about item settings without the expected effect.
#[must_use]
#[expect(unused_variables, reason = "the item settings are not built yet")]
pub fn warnings(cases: &[CaseStart], settings: &RunSettings) -> Vec<String> {
    Vec::new()
}
