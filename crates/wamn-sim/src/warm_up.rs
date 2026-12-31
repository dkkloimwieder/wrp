//! The length of the warm-up and its warning.

use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use mrp_core::{ExtKey, NodeKey, PlanningSnapshot};
use sim_core::input::{PlanningInputs, SalesDetails};
use sim_core::settings::{Condition, RunSettings};
use sim_core::warm_up::{LEAST_DAYS, longest_chain};
use sim_core::{SimError, conditions};
use sqlx::PgConnection;
use uuid::Uuid;
use wamn_mrp::{ExtractOptions, extract_on};

use crate::generate::factory::Factory;
use crate::generate::profile::DemandProfile;
use crate::generate::stock::longest_lead_days;
use crate::{Error, Progress, given, start};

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
    let days = in_conditions(&inputs, settings, |snapshot| longest_chain(snapshot, sold))?;
    Ok(days.into_iter().max().unwrap_or(0))
}

/// Calculates a value once for each condition with other data.
fn in_conditions<T>(
    inputs: &PlanningInputs,
    settings: &RunSettings,
    value: impl Fn(&PlanningSnapshot) -> Result<T, SimError>,
) -> Result<Vec<T>, SimError> {
    let mut done: Vec<&Condition> = Vec::new();
    let mut values = Vec::new();
    for condition in &settings.conditions {
        if done.iter().any(|known| known.has_same_data(condition)) {
            continue;
        }
        done.push(condition);
        values.push(if condition.changes_data() {
            let mut changed = inputs.clone();
            conditions::apply(&mut changed, condition, settings.seed)?;
            value(&changed.snapshot)?
        } else {
            value(&inputs.snapshot)?
        });
    }
    Ok(values)
}

/// Returns the longest lead time of an item that the sales need, in calendar days.
///
/// The slowest condition decides. The answer is absent if a calendar gives no date.
pub(crate) fn longest_lead(
    inputs: &PlanningInputs,
    settings: &RunSettings,
    factory: &Factory,
    profile: &DemandProfile,
) -> Result<Option<u64>, SimError> {
    let days = in_conditions(inputs, settings, |snapshot| {
        Ok(longest_lead_days(factory, snapshot, profile).ok())
    })?;
    // The value of a condition without a date is not known.
    Ok(days
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .and_then(|days| days.into_iter().max()))
}

/// The generated stock in the days that the warm-up must have.
pub(crate) struct StockDays {
    /// Whether some items start with less than their calculated stock.
    pub(crate) is_low: bool,
    /// The longest lead time of an item that the sales need.
    pub(crate) longest_lead: u64,
    /// Whole days of the need that the stock of each item covers.
    pub(crate) covers: Vec<u64>,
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
    let start_at: DateTime<Utc> = sqlx::query_scalar(concat!(
        "SELECT ",
        wamn_mrp::day_start_sql!("$1", "timezone"),
        " FROM system_setting WHERE singleton_key"
    ))
    .bind(settings.start_date)
    .fetch_one(&mut *db)
    .await?;
    let given = given::sold(db, settings).await?;
    let options = ExtractOptions {
        // The hours of the work centers do not change a lead time.
        plan_capacity: Some(false),
        // The chain needs the sold items and none of their orders.
        rows: given::rows(settings, given.is_some().then(|| Arc::from([]))),
        ..ExtractOptions::new(start_at)
    };
    let read = match extract_on(db, &options).await {
        Ok(read) => read,
        Err(error) if error.is_database() => return Err(error.into()),
        Err(_) => return Ok(LEAST_DAYS),
    };
    let (sold, details) = match given {
        Some(sold) => (sold, SalesDetails::default()),
        None => (sold(db).await?, start::sales_details(db).await?),
    };
    let settings = settings.clone();
    let work = move |_: &Progress| {
        let through = read.snapshot.calc_horizon_date;
        let inputs = PlanningInputs::new(read.snapshot, &details, Vec::new())?;
        chain(&inputs, through, &settings, &sold)
    };
    let days = Arc::<Progress>::default().blocking(work).await?;
    Ok(days.map_or(LEAST_DAYS, |days| days.max(LEAST_DAYS)))
}

/// Returns the one warning about the warm-up, if it needs one.
///
/// A low stock shows an effect only with a short warm-up. So a warm-up below the chain is
/// no mistake then.
pub(crate) fn warning(days: u32, chain: u32, stock: Option<&StockDays>) -> Option<String> {
    let count = |days: u64| match days {
        1 => "1 day".to_owned(),
        days => format!("{days} days"),
    };
    let warm_up = u64::from(days);
    if let Some(stock) = stock.filter(|stock| stock.is_low) {
        let longest = stock.longest_lead;
        return Some(if warm_up < longest {
            "The counted days begin while the low opening stock has an effect. Compare only \
             policies of this run or of runs with the same start."
                .to_owned()
        } else {
            format!(
                "The opening stock is low, but the warm-up ({}) is not shorter than the longest \
                 lead time of an item ({}). The counted days show almost nothing of it. For an \
                 effect, use a warm-up below {}.",
                count(warm_up),
                count(longest),
                count(longest)
            )
        });
    }
    too_short(days, chain).or_else(|| {
        let covers = stock.map(|stock| &stock.covers[..]).unwrap_or_default();
        let items = covers.iter().filter(|cover| **cover > warm_up).count();
        let items = match items {
            0 => return None,
            1 => "1 item".to_owned(),
            items => format!("{items} items"),
        };
        Some(format!(
            "The opening stock of {items} covers more days than the warm-up has ({days}). It can \
             still change the counted days."
        ))
    })
}

/// Returns a warning about a warm-up that is probably too short.
fn too_short(days: u32, chain: u32) -> Option<String> {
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
