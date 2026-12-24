//! Report route errors of the calculation horizon and check the final source coverage.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::{
    DemandOccurrence, DemandRef, ExtKey, ItemPlanningPolicy, NodeKey, PlanError, PlanningSnapshot,
    SourceType,
    horizon::{self, Gaps},
    schedule::CalendarIndex,
};

use crate::{Error, error};

/// Item and site with the source that has no valid schedule.
/// Without a source, the grouping period of the policy exceeds the date range.
pub(super) type RouteFault = (NodeKey, Option<ExtKey>, Error);

fn horizon_error(source: PlanError) -> Error {
    if source.is_horizon_out_of_range() {
        error::horizon()
    } else {
        error::scheduling(source)
    }
}

pub(super) fn calculate(
    snapshot: &mut PlanningSnapshot,
    gaps: &Gaps,
    mut editing: Option<&mut super::catalog::Faults>,
) -> Result<NaiveDate, Error> {
    loop {
        let mut failed = Vec::new();
        let collect = editing.is_some().then_some(&mut failed);
        let result = horizon::calculate(snapshot, gaps, collect).map_err(horizon_error);
        match (result, &mut editing) {
            (Err(error), Some(faults)) => faults.record_cycle(snapshot, error)?,
            (Ok(date), Some(faults)) => {
                let failed = failed
                    .into_iter()
                    .map(|f| (f.node, f.source_id, horizon_error(f.error)))
                    .collect();
                faults.record_routes(snapshot, failed);
                return Ok(date);
            }
            (result, None) => return result,
        }
    }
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
