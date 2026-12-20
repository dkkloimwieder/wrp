//! Extend the display boundary along the Day 0 sourcing graph.

use std::collections::BTreeMap;

use chrono::{Days, NaiveDate};
use mrp_core::{LotSizingRule, NodeKey, PlanningSnapshot, graph, schedule::CalendarIndex};

use crate::{Error, error};

// Carry both starts through the whole chain. A need after the first delivery
// can still require a release in the display window until the second delivery.
#[derive(Clone, Copy)]
struct Dates {
    at_boundary_date: NaiveDate,
    // None means the hypothetical later start has no known delivery bound.
    after_boundary_date: Option<NaiveDate>,
}

impl Dates {
    fn latest(self, other: Self) -> Self {
        Self {
            at_boundary_date: self.at_boundary_date.max(other.at_boundary_date),
            after_boundary_date: self
                .after_boundary_date
                .zip(other.after_boundary_date)
                .map(|(a, b)| a.max(b)),
        }
    }
}

pub(super) fn calculate(snapshot: &PlanningSnapshot) -> Result<NaiveDate, Error> {
    let graph = graph::build(snapshot).map_err(error::scheduling)?;
    let calendars = CalendarIndex::new(snapshot).map_err(error::scheduling)?;
    let policies: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .filter(|p| p.replenishes_stock())
        .map(|p| ((&p.item_id, &p.site_location_id), p))
        .collect();
    let mut sources = BTreeMap::new();
    for source in &snapshot.sources {
        sources
            .entry((&source.item_id, &source.site_location_id))
            .or_insert_with(Vec::new)
            .push(source);
    }

    let boundary = Dates {
        at_boundary_date: snapshot.display_horizon_date,
        after_boundary_date: Some(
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
        if let (Some(policy), Some(routes)) = (policies.get(&key), sources.get(&key)) {
            let processing = policy.gr_processing_days;
            for source in routes {
                let route = calendars.for_source(source).map_err(error::scheduling)?;
                let order = route
                    .schedule_release(
                        start.at_boundary_date,
                        processing,
                        policy.planning_time_fence_days,
                    )
                    .map_err(error::scheduling)?;
                end = end.latest(Dates {
                    at_boundary_date: order.available_date,
                    after_boundary_date: start.after_boundary_date.and_then(|date| {
                        route.demand_limit(date.max(order.release_date), processing)
                    }),
                });
            }
            // A POQ lot starting at t sees demand through t + W - 1, in calendar days.
            // Carry both bounds forward so parent releases can fill that window.
            if policy.lot_sizing_rule == LotSizingRule::Poq
                && let Some(days) = policy.period_order_days
            {
                let extra = Days::new(days.saturating_sub(1).into());
                end.at_boundary_date = end
                    .at_boundary_date
                    .checked_add_days(extra)
                    .ok_or_else(error::horizon)?;
                end.after_boundary_date = end
                    .after_boundary_date
                    .and_then(|date| date.checked_add_days(extra));
            }
        }
        latest = latest.latest(end);
        horizons.insert(node, end);
    }
    // Apply the inclusive cutoff only once. Passing a weekend deadline to
    // the next route as a start would move it to the next working week.
    let last_need = latest
        .after_boundary_date
        .and_then(|date| date.pred_opt())
        .unwrap_or(NaiveDate::MAX);
    Ok(latest.at_boundary_date.max(last_need))
}
