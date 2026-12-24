//! Rows of `sim_case`: the end of each policy in each condition.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sim_core::input::Case;
use sim_core::item_settings::ItemChange;
use sim_core::registry::{self, Place};
use sim_core::result::CaseTrials;
use sim_core::settings::ItemGroup;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::store::decode;

// The keys are the column names of the table.
#[derive(Serialize)]
pub(crate) struct CaseRow<'a> {
    sim_run_id: &'a str,
    policy_number: usize,
    condition_number: usize,
    status: &'static str,
    error_message: Option<&'a str>,
    item_changes: &'a [ItemChange],
}

/// Returns the row of a case.
///
/// `messages` has the readable text of each failed case.
pub(crate) fn row<'a>(
    sim_run_id: &'a str,
    case: &'a CaseTrials,
    messages: &'a BTreeMap<Case, String>,
) -> CaseRow<'a> {
    let failure = case.outcome.as_ref().err();
    CaseRow {
        sim_run_id,
        policy_number: case.case.policy + 1,
        condition_number: case.case.condition + 1,
        status: if case.outcome.is_ok() {
            "completed"
        } else {
            "failed"
        },
        error_message: failure
            .map(|message| messages.get(&case.case).unwrap_or(message))
            .map(String::as_str),
        item_changes: &case.item_changes,
    }
}

/// The stored end of a case.
pub(crate) struct CaseEnd {
    pub(crate) case: Case,
    /// The message of a failed case.
    pub(crate) failure: Option<String>,
    pub(crate) item_changes: Vec<ItemChange>,
}

#[derive(Deserialize)]
struct StoredChange {
    setting: String,
    group: ItemGroup,
    items: u32,
    changed: u32,
    not_possible: u32,
    #[serde(with = "rust_decimal::serde::str_option")]
    average_before: Option<Decimal>,
    #[serde(with = "rust_decimal::serde::str_option")]
    average_after: Option<Decimal>,
}

/// Reads the cases of a run in their order. An old run has none.
pub(crate) async fn read(db: &mut PgConnection, id: Uuid) -> sqlx::Result<Vec<CaseEnd>> {
    let rows: Vec<(i32, i32, Option<String>, String)> = sqlx::query_as(
        "SELECT policy_number, condition_number, error_message, item_changes::text
         FROM sim_case WHERE sim_run_id = $1 ORDER BY policy_number, condition_number",
    )
    .bind(id)
    .fetch_all(db)
    .await?;
    let position = |number: i32| usize::try_from(number - 1).map_err(decode);
    rows.into_iter()
        .map(|(policy, condition, failure, changes)| {
            let changes: Vec<StoredChange> = serde_json::from_str(&changes).map_err(decode)?;
            Ok(CaseEnd {
                case: Case {
                    policy: position(policy)?,
                    condition: position(condition)?,
                },
                failure,
                item_changes: changes.into_iter().filter_map(item_change).collect(),
            })
        })
        .collect()
}

// A later program can drop a setting. Nobody then knows its name and its unit.
fn item_change(stored: StoredChange) -> Option<ItemChange> {
    let setting = registry::setting(Place::ItemSettings, &stored.setting)?;
    Some(ItemChange {
        setting: setting.key,
        group: stored.group,
        items: stored.items,
        changed: stored.changed,
        not_possible: stored.not_possible,
        average_before: stored.average_before,
        average_after: stored.average_after,
    })
}
