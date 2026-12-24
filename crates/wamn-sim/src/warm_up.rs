//! The length of the warm-up and its warning.

use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use mrp_core::{ExtKey, NodeKey};
use sim_core::input::PlanningInputs;
use sim_core::settings::{Condition, RunSettings};
use sim_core::warm_up::{LEAST_DAYS, longest_chain};
use sim_core::{SimError, conditions};
use sqlx::PgConnection;
use uuid::Uuid;
use wamn_mrp::{ExtractOptions, extract_on};

use crate::{Error, Progress, start};

/// Reads the items and sites with an open sale on any date.
///
/// A line without an open quantity is no sale. A line without a quantity has it in its
/// releases.
pub(crate) async fn sold(db: &mut PgConnection) -> Result<BTreeSet<NodeKey>, Error> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT DISTINCT l.item_id, h.site_location_id FROM sales_order_line l
         JOIN sales_order h ON h.id = l.sales_order_id
         JOIN sales_order_status hs ON hs.id = h.status_id
         JOIN sales_order_line_status ls ON ls.id = l.status_id
         WHERE hs.open AND ls.open
           AND coalesce(l.ordered_quantity > l.fulfilled_quantity, true)",
    )
    .fetch_all(db)
    .await?;
    let key = |id: Uuid| ExtKey(id.to_string());
    let rows = rows.into_iter();
    Ok(rows
        .map(|(item, site)| NodeKey {
            item_id: key(item),
            site_location_id: key(site),
        })
        .collect())
}

/// Returns the longest chain of lead times over all conditions, in calendar days.
///
/// All cases have the same days, so the slowest condition decides. A source that starts
/// after `through` does not count. So the extra days change nothing.
pub(crate) fn chain(
    inputs: &PlanningInputs,
    through: NaiveDate,
    settings: &RunSettings,
    sold: &BTreeSet<NodeKey>,
) -> Result<u32, SimError> {
    let mut inputs = inputs.clone();
    inputs.snapshot.calc_horizon_date = through;
    let mut done: Vec<&Condition> = Vec::new();
    let mut longest = 0;
    for condition in &settings.conditions {
        if done.iter().any(|known| known.has_same_data(condition)) {
            continue;
        }
        done.push(condition);
        let days = if condition.changes_data() {
            let mut changed = inputs.clone();
            conditions::apply(&mut changed, condition, settings.seed)?;
            longest_chain(&changed.snapshot, sold)?
        } else {
            longest_chain(&inputs.snapshot, sold)?
        };
        longest = longest.max(days);
    }
    Ok(longest)
}

/// Returns the warm-up of a run that does not name one.
///
/// If MRP refuses the item data, this is the lowest number of days. The run then
/// fails, or the check answers, with the complete list of the problems.
///
/// # Errors
///
/// Returns an error for a database failure.
pub(crate) async fn default_days(
    db: &mut PgConnection,
    settings: &RunSettings,
) -> Result<u32, Error> {
    let start_at: DateTime<Utc> = sqlx::query_scalar(
        "SELECT $1::date::timestamp AT TIME ZONE timezone FROM system_setting WHERE singleton_key",
    )
    .bind(settings.start_date)
    .fetch_one(&mut *db)
    .await?;
    let options = ExtractOptions {
        // The hours of the work centers do not change a lead time.
        plan_capacity: Some(false),
        ..ExtractOptions::new(start_at)
    };
    let read = match extract_on(db, &options).await {
        Ok(read) => read,
        Err(error) if error.is_database() => return Err(error.into()),
        Err(_) => return Ok(LEAST_DAYS),
    };
    let details = start::sales_details(db).await?;
    let (sold, settings) = (sold(db).await?, settings.clone());
    let work = move |_: &Progress| {
        let through = read.snapshot.calc_horizon_date;
        let inputs = PlanningInputs::new(read.snapshot, &details, Vec::new())?;
        chain(&inputs, through, &settings, &sold)
    };
    let days = Arc::<Progress>::default().blocking(work).await?;
    Ok(days.map_or(LEAST_DAYS, |days| days.max(LEAST_DAYS)))
}

/// Returns a warning about a warm-up that is probably too short.
pub(crate) fn warning(days: u32, chain: u32) -> Option<String> {
    let count = |days: u32| match days {
        1 => "1 day".to_owned(),
        days => format!("{days} days"),
    };
    let effect = "The results can depend on the start.";
    if days < chain {
        return Some(format!(
            "The warm-up has {}, but the longest chain of lead times has {}. {effect}",
            count(days),
            count(chain)
        ));
    }
    (days < LEAST_DAYS).then(|| {
        format!(
            "The warm-up has {}, which is less than the usual {LEAST_DAYS} days. {effect}",
            count(days)
        )
    })
}
