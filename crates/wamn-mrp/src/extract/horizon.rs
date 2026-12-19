//! Extend the display boundary along the Day 0 sourcing graph.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::{NodeKey, PlanningSnapshot, graph, schedule::CalendarIndex};

use crate::{Error, error};

// Carry both starts through the whole chain. A need after the first delivery
// can still require a release in the display window until the second delivery.
#[derive(Clone, Copy)]
struct Dates {
    at_boundary: NaiveDate,
    // None means the hypothetical later start has no known delivery bound.
    after_boundary: Option<NaiveDate>,
}

impl Dates {
    fn latest(self, other: Self) -> Self {
        Self {
            at_boundary: self.at_boundary.max(other.at_boundary),
            after_boundary: self
                .after_boundary
                .zip(other.after_boundary)
                .map(|(a, b)| a.max(b)),
        }
    }
}

pub(super) fn calculate(snapshot: &PlanningSnapshot) -> Result<NaiveDate, Error> {
    let graph = graph::build(snapshot).map_err(error::scheduling)?;
    let calendars = CalendarIndex::new(snapshot).map_err(error::scheduling)?;
    let gr: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .filter(|p| p.mrp_enabled() && !p.phantom)
        .map(|p| ((&p.item_id, &p.site_location_id), p.gr_processing_days))
        .collect();
    let mut sources = BTreeMap::new();
    for source in &snapshot.sources {
        sources
            .entry((&source.item_id, &source.site_location_id))
            .or_insert_with(Vec::new)
            .push(source);
    }

    let boundary = Dates {
        at_boundary: snapshot.display_horizon_date,
        after_boundary: Some(
            snapshot
                .display_horizon_date
                .succ_opt()
                .ok_or_else(error::horizon)?,
        ),
    };
    // Component availability gates production, and origin availability gates
    // dispatch. Reverse graph order visits every child before its parents.
    let mut horizons = BTreeMap::<NodeKey, Dates>::new();
    let mut latest = boundary;
    for node in graph.order.into_iter().rev() {
        let start = graph.nodes[&node]
            .children
            .iter()
            .map(|child| horizons[child])
            .fold(boundary, Dates::latest);
        let mut end = start;
        let key = (&node.item_id, &node.site_location_id);
        // Phantoms pass their component dates straight through. Bound every
        // candidate for replenished items and leave ambiguity to validation.
        if let (Some(&processing), Some(routes)) = (gr.get(&key), sources.get(&key)) {
            for source in routes {
                let route = calendars.for_source(source).map_err(error::scheduling)?;
                end = end.latest(Dates {
                    at_boundary: route
                        .forward(start.at_boundary, processing)
                        .map_err(error::scheduling)?
                        .available_date,
                    after_boundary: start
                        .after_boundary
                        .and_then(|date| route.demand_limit(date, processing)),
                });
            }
        }
        latest = latest.latest(end);
        horizons.insert(node, end);
    }
    // Apply the inclusive cutoff only once. Passing a weekend deadline to
    // the next route as a start would move it to the next working week.
    let last_need = latest
        .after_boundary
        .and_then(|date| date.pred_opt())
        .unwrap_or(NaiveDate::MAX);
    Ok(latest.at_boundary.max(last_need))
}
