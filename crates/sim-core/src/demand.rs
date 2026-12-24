//! Average daily demand of each item, for the item settings in days.

use crate::SimError;
use crate::input::PlanningInputs;
use crate::item_settings::ItemContext;
use crate::settings::RunSettings;

/// The average daily demand of each item and site in one condition.
///
/// Every policy uses the same values.
#[derive(Debug, Clone, Default)]
pub struct AverageDemand {}

/// Calculates the average demand over all simulated days.
///
/// The inputs have the changes of the condition and the stored item settings.
///
/// # Errors
///
/// Returns an error if a quantity is too large.
#[expect(unused_variables, reason = "the item settings are not built yet")]
pub fn average_demand(
    inputs: &PlanningInputs,
    context: &ItemContext,
    settings: &RunSettings,
) -> Result<AverageDemand, SimError> {
    Ok(AverageDemand::default())
}
