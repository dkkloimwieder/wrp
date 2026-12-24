//! The check of settings without a start.

use std::sync::atomic::AtomicBool;

use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::Value;
use sim_core::item_settings::ItemChange;
use sim_core::settings::SettingFault;
use sqlx::PgPool;

use crate::{Error, error};

/// What a start with these settings would do.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CheckAnswer {
    /// Whether a start is possible.
    pub can_start: bool,
    /// Every fault of the settings and every problem of the data.
    pub errors: Vec<Value>,
    /// Facts that do not prevent a start.
    pub warnings: Vec<String>,
    /// The counted days of the run.
    pub days: u32,
    /// The warm-up of the run. Absent if a fault leaves it unknown.
    pub warm_up_days: Option<u32>,
    /// The longest chain of lead times in calendar days.
    pub longest_chain_days: Option<u32>,
    /// Number, name and changes of each policy.
    pub policies: Vec<Value>,
    /// Number, name, changes and event variants of each condition.
    pub conditions: Vec<Value>,
    /// Entries of `vary` that are equal to an earlier one.
    pub left_out: u32,
    /// The first check of each case. Absent if the data was not read.
    pub cases: Option<Vec<CheckedCase>>,
    /// Trials of all cases.
    pub trials: u32,
    /// Replans of all cases and trials.
    pub replans: u32,
    /// The expected time. Absent without an earlier run.
    pub estimate: Option<Estimate>,
}

/// The first check of one policy in one condition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedCase {
    /// The number of the policy, from 1.
    pub policy_number: u32,
    /// The number of the condition, from 1.
    pub condition_number: u32,
    /// Why the changed data of this case is not valid.
    pub error_message: Option<String>,
    /// What the item settings change.
    pub item_changes: Vec<ItemChange>,
}

/// The expected time of a calculation without the read of the data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Estimate {
    /// The seconds of the complete calculation.
    pub seconds: u64,
    /// The seconds for each replan in the measured run.
    #[serde(with = "rust_decimal::serde::str")]
    pub seconds_per_replan: Decimal,
    /// The ID of the run that was measured.
    pub from_run: String,
    /// The threads of the measured run.
    pub from_run_threads: u32,
    /// The threads of the new run.
    pub threads: u32,
}

/// Checks settings against the data and stores nothing.
///
/// The work ends before its next step when `stop` is true.
///
/// # Errors
///
/// Always returns invalid settings, because the check is not built yet.
#[expect(unused_variables, reason = "the check is not built yet")]
pub async fn check_settings(
    pool: &PgPool,
    document: &Value,
    stop: &AtomicBool,
) -> Result<CheckAnswer, Error> {
    let fault = SettingFault::new(
        "settings",
        "cannot be checked, because this is not built yet",
    );
    Err(error::invalid_settings(vec![fault]))
}
