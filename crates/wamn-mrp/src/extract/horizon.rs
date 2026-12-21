//! Extend the display boundary along the sourcing graph for the current interval.

use std::collections::BTreeMap;

use chrono::{Days, NaiveDate};
use mrp_core::{LotSizingRule, PlanningSnapshot, graph, schedule::CalendarIndex};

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
    let revisions: BTreeMap<_, _> = snapshot.boms.iter().map(|r| (&r.id, r)).collect();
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
    let mut horizons = BTreeMap::new();
    let mut latest = boundary;
    for node in graph.order.iter().rev() {
        let key = (&node.item_id, &node.site_location_id);
        let mut end = boundary;
        if let (Some(policy), Some(routes)) = (policies.get(&key), sources.get(&key)) {
            let processing = policy.gr_processing_days;
            for source in routes {
                // Only the inputs of this route can delay its release.
                let start = if let Some(origin) = &source.src_site_location_id {
                    // An origin outside the planning scope has no local dependencies.
                    horizons
                        .get(&(&node.item_id, origin))
                        .copied()
                        .unwrap_or(boundary)
                } else if let Some(id) = &source.bom_revision_id {
                    revisions[id]
                        .components
                        .iter()
                        .map(|line| horizons[&(&line.component_item_id, &node.site_location_id)])
                        .fold(boundary, Dates::latest)
                } else {
                    boundary
                };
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
        } else {
            // Phantoms pass component dates through without scheduling a lot.
            end = graph.nodes[node]
                .children
                .iter()
                .map(|child| horizons[&(&child.item_id, &child.site_location_id)])
                .fold(boundary, Dates::latest);
        }
        latest = latest.latest(end);
        horizons.insert(key, end);
    }
    // Apply the inclusive cutoff only once. Passing a weekend deadline to
    // the next route as a start would move it to the next working week.
    let last_need = latest
        .after_boundary_date
        .and_then(|date| date.pred_opt())
        .unwrap_or(NaiveDate::MAX);
    Ok(latest.at_boundary_date.max(last_need))
}
