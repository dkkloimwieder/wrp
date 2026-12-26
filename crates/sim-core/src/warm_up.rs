//! The longest chain of lead times, for the length of the warm-up.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Days, NaiveDate};
use cost_core::preferred_sources;
use mrp_core::schedule::CalendarIndex;
use mrp_core::{ItemSource, NodeKey, PlanningSnapshot, SourceType, graph};

use crate::{SimError, error};

/// Fewest warm-up days of a run that does not name them.
pub const LEAST_DAYS: u32 = 120;
/// Days of the run whose orders show the longest lead time.
const LEAD_TIME_DAYS: u64 = 7;

/// Returns the calendar days until an order of one source gives usable units.
///
/// The days have goods processing in them, and the parts of the item are ready. The answer
/// is the longest time of an order on each of the seven days from `first`, so a weekend
/// counts. A make source uses its stored lead time and no estimate from its hours.
///
/// # Errors
///
/// Returns an error for a source without a calendar and for a date outside the numbers.
pub fn own_days(
    calendars: &CalendarIndex<'_>,
    source: &ItemSource,
    processing_days: u32,
    first: NaiveDate,
) -> Result<u64, SimError> {
    let route = calendars.for_source(source)?;
    let mut longest = 0;
    for days in 0..LEAD_TIME_DAYS {
        let day = first.checked_add_days(Days::new(days));
        let day = day.ok_or_else(|| error::outside_clock("the first week"))?;
        let order = route.forward(day, processing_days)?;
        let days = (order.available_date - day).num_days();
        longest = longest.max(u64::try_from(days).unwrap_or(0));
    }
    Ok(longest)
}

/// Returns the calendar days until an order for a sold item gives usable units.
///
/// The order starts on the date of the snapshot, and no item has stock. So the parts come
/// first, level by level, and then the lead time of the item itself. Each item uses the
/// source that sets its standard cost, with the stored lead time. The longest of the
/// `sold` items counts.
///
/// An item without a source or without a calendar adds no days, because the checks of
/// the start data report it.
///
/// # Errors
///
/// Returns an error for a cycle of sources or for a missing BOM revision.
pub fn longest_chain(
    snapshot: &PlanningSnapshot,
    sold: &BTreeSet<NodeKey>,
) -> Result<u32, SimError> {
    let start = snapshot.snapshot_date;
    let graph = graph::build(snapshot)?;
    let calendars = CalendarIndex::new(snapshot)?;
    let sources = preferred_sources(snapshot);
    let revisions: BTreeMap<_, _> = snapshot.boms.iter().map(|row| (&row.id, row)).collect();
    let policies = snapshot.policies.iter();
    let policies: BTreeMap<_, _> = policies
        .map(|row| ((&row.item_id, &row.site_location_id), row))
        .collect();
    let mut usable = BTreeMap::new();
    // The reverse order has every part before its parents.
    for node in graph.order.iter().rev() {
        let mut date = start;
        if let Some(source) = sources.get(node) {
            let ready = |item, site| usable.get(&(item, site)).copied().unwrap_or(start);
            let parts = match source.source_type {
                SourceType::Buy => start,
                SourceType::Transfer => source
                    .src_site_location_id
                    .as_ref()
                    .map_or(start, |origin| ready(&node.item_id, origin)),
                SourceType::Make => {
                    let revision = source.bom_revision_id.as_ref();
                    let revision = revision.and_then(|id| revisions.get(id));
                    let lines = revision.into_iter().flat_map(|row| &row.components);
                    let lines =
                        lines.map(|line| ready(&line.component_item_id, &node.site_location_id));
                    lines.max().unwrap_or(start)
                }
            };
            let policy = policies.get(&(&node.item_id, &node.site_location_id));
            date = match policy {
                // Nobody makes a phantom, so it only passes on the date of its parts.
                Some(policy) if policy.phantom => parts,
                _ => {
                    let processing = policy.map_or(0, |policy| policy.gr_processing_days);
                    let route = calendars.for_source(source);
                    let order = route.and_then(|route| route.forward(parts, processing));
                    order.map_or(parts, |order| order.available_date)
                }
            };
        }
        usable.insert((&node.item_id, &node.site_location_id), date);
    }
    let dates = sold
        .iter()
        .filter_map(|node| usable.get(&(&node.item_id, &node.site_location_id)));
    let days = dates.map(|date| (*date - start).num_days()).max();
    Ok(days.and_then(|days| u32::try_from(days).ok()).unwrap_or(0))
}
