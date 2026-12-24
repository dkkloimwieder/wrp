//! Changes of a condition in the planning inputs and in the factory.
//!
//! They are real, and the planner knows them.

use std::sync::Arc;

use crate::SimError;
use crate::input::{FactoryData, PlanningInputs};
use crate::settings::{Condition, RunSettings};

/// Applies the lead times, the setup times and the sales of a condition.
///
/// The seed decides which sales lines get one more unit.
///
/// # Errors
///
/// Returns an error if a changed value is outside the numbers of MRP.
#[expect(unused_variables, reason = "the conditions are not built yet")]
pub fn apply(
    inputs: &mut PlanningInputs,
    condition: &Condition,
    seed: u64,
) -> Result<(), SimError> {
    Ok(())
}

/// Returns the factory of a condition. Without a change, it is the stored one.
///
/// # Errors
///
/// Returns an error if a changed setup time is too long.
#[expect(unused_variables, reason = "the conditions are not built yet")]
pub fn factory(
    stored: &Arc<FactoryData>,
    condition: &Condition,
) -> Result<Arc<FactoryData>, SimError> {
    Ok(Arc::clone(stored))
}

/// Returns the warnings about conditions without the expected effect.
#[must_use]
#[expect(unused_variables, reason = "the conditions are not built yet")]
pub fn warnings(settings: &RunSettings, bases: &[Arc<PlanningInputs>]) -> Vec<String> {
    Vec::new()
}
