//! Maximum cumulative lead time over the Day 0 sourcing graph.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::{Calendar, NodeKey, PlanningSnapshot, graph};

use crate::{Error, error};

pub(super) fn calculate(snapshot: &PlanningSnapshot) -> Result<NaiveDate, Error> {
    let days = cumulative_days(snapshot)?;
    let mut latest = snapshot.display_horizon_date;
    for def in &snapshot.calendars {
        let date = Calendar::new(def)
            .add_working_days(snapshot.display_horizon_date, days)
            .map_err(error::scheduling)?;
        latest = latest.max(date);
    }
    Ok(latest)
}

fn cumulative_days(snapshot: &PlanningSnapshot) -> Result<u32, Error> {
    // Core orders parents before components and transfer origins, and detects
    // cycles without recursing through potentially deep bills of materials.
    let graph = graph::build(snapshot).map_err(error::scheduling)?;
    let gr: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .map(|p| ((&p.item_id, &p.site_location_id), p.gr_processing_days))
        .collect();
    let mut days = BTreeMap::<NodeKey, u32>::new();
    for source in &snapshot.sources {
        let processing = gr
            .get(&(&source.item_id, &source.site_location_id))
            .copied()
            .unwrap_or(0);
        let lead = source
            .lead_time_days
            .checked_add(processing)
            .ok_or_else(error::horizon)?;
        let node = NodeKey {
            item_id: source.item_id.clone(),
            site_location_id: source.site_location_id.clone(),
        };
        // Multiple active routes are a validation error. Keep the largest
        // contribution here so extraction never has to choose between them.
        let own = days.entry(node).or_default();
        *own = (*own).max(lead);
    }
    let mut longest = 0;
    for node in graph.order.into_iter().rev() {
        let upstream = graph.nodes[&node]
            .children
            .iter()
            .filter_map(|child| days.get(child))
            .max()
            .copied()
            .unwrap_or(0);
        let total = days.entry(node).or_default();
        *total = total.checked_add(upstream).ok_or_else(error::horizon)?;
        longest = longest.max(*total);
    }
    Ok(longest)
}
