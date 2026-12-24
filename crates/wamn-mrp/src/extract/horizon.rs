//! Extend the display boundary along the sourcing graph for the current interval.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Days, NaiveDate};
use mrp_core::{
    DemandOccurrence, DemandRef, ExtKey, ItemPlanningPolicy, ItemSource, LotSizingRule, NodeKey,
    PlanningSnapshot, SourceType, graph, schedule::CalendarIndex,
};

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

/// Item and site with the source that has no valid schedule.
/// Without a source, the grouping period of the policy exceeds the date range.
pub(super) type RouteFault = (NodeKey, Option<ExtKey>, Error);

/// A break in source coverage with a known next effective date.
#[derive(Debug)]
pub(super) struct Gap {
    start: NaiveDate,
    next: NaiveDate,
}

// Merge overlapping and consecutive periods before scheduling any route.
pub(super) fn gaps(
    snapshot: &PlanningSnapshot,
    sources: &[ItemSource],
) -> BTreeMap<NodeKey, Vec<Gap>> {
    let mut periods = BTreeMap::new();
    for source in sources {
        if source.active
            && source
                .expiration_date
                .is_none_or(|end| end >= snapshot.snapshot_date)
        {
            periods
                .entry((&source.item_id, &source.site_location_id))
                .or_insert_with(Vec::new)
                .push(source);
        }
    }
    let mut gaps = BTreeMap::new();
    for policy in snapshot.policies.iter().filter(|p| p.requires_route()) {
        let Some(routes) = periods.get_mut(&(&policy.item_id, &policy.site_location_id)) else {
            continue;
        };
        if policy.phantom {
            routes.retain(|s| s.source_type == SourceType::Make);
        }
        if routes.len() < 2 {
            continue;
        }
        routes.sort_unstable_by_key(|s| s.effective_date);
        let mut through = routes[0].expiration_date;
        for source in &routes[1..] {
            let Some(end) = through else { break };
            if let Some(start) = end.succ_opt()
                && let Some(next) = source.effective_date
                && start < next
            {
                let node = NodeKey {
                    item_id: policy.item_id.clone(),
                    site_location_id: policy.site_location_id.clone(),
                };
                gaps.entry(node)
                    .or_insert_with(Vec::new)
                    .push(Gap { start, next });
            }
            through = source.expiration_date.map(|date| date.max(end));
        }
    }
    gaps
}

pub(super) fn calculate(
    snapshot: &mut PlanningSnapshot,
    gaps: &BTreeMap<NodeKey, Vec<Gap>>,
    mut editing: Option<&mut super::catalog::Faults>,
) -> Result<NaiveDate, Error> {
    loop {
        let mut failed = Vec::new();
        let collect = editing.is_some().then_some(&mut failed);
        match (try_calculate(snapshot, gaps, collect), &mut editing) {
            (Err(error), Some(faults)) => faults.record_cycle(snapshot, error)?,
            (Ok(date), Some(faults)) => {
                faults.record_routes(snapshot, failed);
                return Ok(date);
            }
            (result, None) => return result,
        }
    }
}

fn try_calculate(
    snapshot: &PlanningSnapshot,
    gaps: &BTreeMap<NodeKey, Vec<Gap>>,
    mut failed: Option<&mut Vec<RouteFault>>,
) -> Result<NaiveDate, Error> {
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
        // A run stops at the first error. An edit collects one for each source.
        // The item then counts as held, without a route or a lead of its own.
        let mut held = false;
        let mut report = |source: Option<&ExtKey>, error| {
            let Some(failed) = failed.as_deref_mut() else {
                return Err(error);
            };
            held = true;
            failed.push((node.clone(), source.cloned(), error));
            Ok(())
        };
        let key = (&node.item_id, &node.site_location_id);
        let mut end = boundary;
        let mut gap_limit = snapshot.display_horizon_date;
        let node_gaps = gaps.get(node);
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
                let scheduled = calendars.for_source(source).and_then(|route| {
                    // Only this node's lead from the display date qualifies a gap.
                    // The ordinary horizon still includes dependencies and the fence.
                    if node_gaps.is_some() {
                        let unfenced = route.forward(snapshot.display_horizon_date, 0)?;
                        gap_limit = gap_limit.max(unfenced.receipt_date);
                    }
                    let order = route.schedule_release(
                        start.at_boundary_date,
                        processing,
                        policy.planning_time_fence_days,
                    )?;
                    Ok((route, order))
                });
                let (route, order) = match scheduled {
                    Ok(scheduled) => scheduled,
                    Err(error) => {
                        report(Some(&source.id), error::scheduling(error))?;
                        continue;
                    }
                };
                end = end.latest(Dates {
                    at_boundary_date: order.available_date,
                    after_boundary_date: start.after_boundary_date.and_then(|date| {
                        route.demand_limit(date.max(order.release_date), processing)
                    }),
                });
            }
            // The group and the POQ window start together. Cover the longer one.
            let days = match policy.lot_sizing_rule {
                LotSizingRule::Poq => policy
                    .period_order_days
                    .unwrap_or_default()
                    .max(policy.combine_days),
                LotSizingRule::L4l if policy.mrp_enabled() => policy.combine_days,
                _ => 0,
            };
            if days > 1 {
                let extra = Days::new(days.saturating_sub(1).into());
                match end.at_boundary_date.checked_add_days(extra) {
                    Some(date) => end.at_boundary_date = date,
                    None => report(None, error::horizon())?,
                }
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
        if held {
            end = boundary;
            gap_limit = snapshot.display_horizon_date;
        }
        // A phantom has no lead of its own, so its limit stays at the display date.
        if let Some(gaps) = node_gaps {
            for gap in gaps.iter().take_while(|g| g.start <= gap_limit) {
                end.at_boundary_date = end.at_boundary_date.max(gap.next);
            }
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

pub(super) fn route_policies(
    snapshot: &PlanningSnapshot,
) -> BTreeMap<(&ExtKey, &ExtKey), &ItemPlanningPolicy> {
    let sites: BTreeSet<_> = snapshot
        .sites
        .iter()
        .filter(|s| {
            snapshot
                .scope_subsidiary_id
                .as_ref()
                .is_none_or(|id| id == &s.subsidiary_id)
        })
        .map(|s| &s.site_location_id)
        .collect();
    snapshot
        .policies
        .iter()
        .filter(|p| p.requires_route() && sites.contains(&p.site_location_id))
        .map(|p| ((&p.item_id, &p.site_location_id), p))
        .collect()
}

// Check the final coverage and index processing days by eligible make source.
// Forecast extraction and release warnings must use exactly the same sources.
pub(super) fn coverage(
    snapshot: &PlanningSnapshot,
    warnings: &mut Vec<String>,
) -> BTreeMap<ExtKey, u32> {
    let policies = route_policies(snapshot);
    let mut ends = BTreeMap::new();
    let mut estimates = BTreeMap::new();
    for source in &snapshot.sources {
        let key = (&source.item_id, &source.site_location_id);
        let Some(policy) = policies.get(&key) else {
            continue;
        };
        if !source.active || (policy.phantom && source.source_type != SourceType::Make) {
            continue;
        }
        let end = source.expiration_date.unwrap_or(NaiveDate::MAX);
        let last = ends.entry(key).or_insert(end);
        *last = (*last).max(end);
        if policy.replenishes_stock() && source.lead_time_per_unit_days.is_some() {
            estimates.insert(source.id.clone(), policy.gr_processing_days);
        }
    }
    for ((item, site), end) in ends {
        if end < snapshot.calc_horizon_date {
            warnings.push(format!(
                "Last source for item {} at site {} ends on {end}",
                item.0, site.0
            ));
        }
    }
    estimates
}

pub(super) fn warnings(
    snapshot: &PlanningSnapshot,
    estimates: &BTreeMap<ExtKey, u32>,
    candidates: &[DemandOccurrence],
    warnings: &mut Vec<String>,
) -> Result<(), Error> {
    if estimates.is_empty() || candidates.is_empty() {
        return Ok(());
    }
    let calendars = CalendarIndex::new(snapshot).map_err(error::scheduling)?;
    let mut by_node = BTreeMap::new();
    for source in &snapshot.sources {
        if let Some(&processing) = estimates.get(&source.id) {
            by_node
                .entry((&source.item_id, &source.site_location_id))
                .or_insert_with(Vec::new)
                .push((source, processing));
        }
    }
    for demand in candidates {
        if demand.quantity.is_zero()
            || demand
                .enables_supply
                .as_ref()
                .is_some_and(|order| snapshot.retained_orders.contains(order))
        {
            continue;
        }
        let item = &demand.node.item_id;
        let site = &demand.node.site_location_id;
        let key = (item, site);
        let Some(routes) = by_node.get(&key) else {
            continue;
        };
        // Report the earliest required start once, even for overlapping sources.
        let mut earliest = NaiveDate::MAX;
        for &(source, processing) in routes {
            let order = source
                .starts_for(demand.quantity)
                .and_then(|starts| calendars.for_quantity(source, starts.units()))
                .and_then(|route| route.schedule(demand.need_date, processing))
                .map_err(error::scheduling)?;
            earliest = earliest.min(order.required_release_date);
        }
        if earliest <= snapshot.display_horizon_date {
            let (label, id) = match &demand.demand {
                DemandRef::SalesOrderLine(id) => ("Sales line", id),
                DemandRef::SalesOrderLineRelease(id) => ("Sales release", id),
                DemandRef::WorkOrderOperationLine(id) => ("Work order input", id),
                DemandRef::TransferOrderLine(id) => ("Transfer line", id),
                DemandRef::FirmPlannedOrderLine(id) => ("Firm planned order line", id),
                DemandRef::Forecast(id) => ("Forecast", id),
                DemandRef::PlannedWorkOrder(_) | DemandRef::PlannedTransferOrder(_) => continue,
            };
            warnings.push(format!(
                "{label} {} for item {} at site {} falls beyond the calculation horizon, estimated release {earliest}",
                id.0, item.0, site.0
            ));
        }
    }
    Ok(())
}
