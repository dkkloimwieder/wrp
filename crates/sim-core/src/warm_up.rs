//! The longest chain of lead times, for the length of the warm-up.

use chrono::NaiveDate;

use crate::SimError;
use crate::input::PlanningInputs;
use crate::item_settings::ItemContext;

/// Returns the calendar days that the longest chain of an item with an open sale takes.
///
/// Nothing calls it yet, and the answer is always zero.
///
/// # Errors
///
/// Returns an error if a date is outside the calendars.
#[expect(
    unused_variables,
    reason = "the length of the warm-up is not built yet"
)]
pub fn longest_chain(
    inputs: &PlanningInputs,
    context: &ItemContext,
    start: NaiveDate,
) -> Result<u32, SimError> {
    Ok(0)
}
