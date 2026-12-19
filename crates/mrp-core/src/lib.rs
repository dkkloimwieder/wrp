//! Pure, deterministic material requirements planning from an in-memory snapshot.
//!
//! The pipeline has three stages. Extraction builds a [PlanningSnapshot] from
//! operational data. This crate owns planning, where [plan] computes orders,
//! assignments, coverage and actions. Persistence stores the [PlanningResult]
//! and controls publication. Extraction and persistence belong to `wamn-mrp`.

#![warn(missing_docs)]

mod calendar;
mod error;
#[cfg(feature = "test-util")]
pub mod fixture;
pub mod graph;
mod ids;
pub mod lot_sizing;
mod net;
mod propagate;
pub mod qty;
mod result;
pub mod schedule;
mod snapshot;
mod validate;

#[doc(inline)]
pub use calendar::Calendar;
#[doc(inline)]
pub use error::PlanError;
#[doc(inline)]
pub use ids::{
    DemandRef, EnabledSupply, ExtKey, NodeKey, PoolNodeKey, ProposalId, ReqId, SupplyKind,
    SupplyRef,
};
#[doc(inline)]
pub use result::{
    Action, ActionMessage, ActionTarget, AllocationKind, OrderType, Pegging, PlannedOrder,
    PlanningResult, Requirement, RunStatus, TriggerKind,
};
#[doc(inline)]
pub use snapshot::{
    BlockedInventory, BomComponentLine, BomRevisionDef, CalendarDef, DemandOccurrence,
    HardAllocation, ItemPlanningPolicy, ItemSource, LotSizingRule, OpeningStock, PlanningMethod,
    PlanningSnapshot, SafetyStockPolicy, SiteDef, SourceType, SupplyOccurrence,
};
#[doc(inline)]
pub use validate::validate;

/// Plans what to buy, make and transfer to meet demand in a snapshot.
///
/// Always validates the snapshot, then matches supply, proposes replenishment
/// and propagates input delays through actual assignments. Reordering input
/// rows leaves the result unchanged, including run-local IDs and the order
/// of all four vectors documented on [PlanningResult].
///
/// # Errors
///
/// Returns [PlanError] if validation fails (including a sourcing cycle),
/// an [active policy is unsupported](PlanError::is_unsupported_policy),
/// a lot cannot be sized, a date cannot be scheduled or a quantity cannot
/// be computed safely. Cycles in actual assignments produce unknown coverage
/// and a [dependency cycle action](Action::DependencyCycle).
///
/// # Panics
///
/// Panics only if an internal invariant fails, such as assigning more
/// supply than is available.
pub fn plan(snapshot: &PlanningSnapshot) -> Result<PlanningResult, PlanError> {
    // Section 6.2 steps 1–2 validate and build the calendar index and sourcing graph.
    let (calendars, graph) = validate::prepare(snapshot)?;
    check_supported_policies(snapshot, &graph)?;
    // Steps 3–4 group by pool and net each node in graph order.
    let (mut result, requirement_keys) = net::run(snapshot, &graph, &calendars)?;
    // Steps 5–6 propagate delays, reconcile coverage and check conservation.
    propagate::run(snapshot, &calendars, &requirement_keys, &mut result)?;
    Ok(result)
}

// The graph gives a stable order and excludes sites outside a scoped simulation.
// Check even nodes without open demand, before netting can skip their empty pools.
fn check_supported_policies(
    snapshot: &PlanningSnapshot,
    graph: &graph::SourcingGraph,
) -> Result<(), PlanError> {
    use std::collections::{BTreeMap, BTreeSet};

    let policies: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .filter(|p| p.planning_method != PlanningMethod::None)
        .map(|p| ((&p.item_id, &p.site_location_id), p))
        .collect();
    let forecasts: BTreeSet<_> = snapshot
        .demands
        .iter()
        .filter(|d| matches!(d.demand, DemandRef::Forecast(_)))
        .map(|d| (&d.node.item_id, &d.node.site_location_id))
        .collect();
    for node in graph.nodes.keys() {
        let key = (&node.item_id, &node.site_location_id);
        let Some(p) = policies.get(&key) else {
            continue;
        };
        let unsupported = |policy| Err(error::unsupported_policy(node, policy));
        // E8.3 (wrp-46r.3) implements reorder point planning and min_max.
        if p.planning_method == PlanningMethod::Rop {
            return unsupported(match p.lot_sizing_rule {
                LotSizingRule::MinMax => "rop (min_max)",
                _ => "rop (foq)",
            });
        }
        // E8.1 (wrp-46r.1) implements fixed and period lots for MRP.
        if matches!(p.lot_sizing_rule, LotSizingRule::Foq | LotSizingRule::Poq) {
            return Err(error::unsupported_lot_sizing(
                node.clone(),
                p.lot_sizing_rule,
            ));
        }
        // E8.2 (wrp-46r.2) implements forecast consumption.
        if forecasts.contains(&key) {
            return unsupported("forecast");
        }
        // E8.4 (wrp-46r.4) implements both soft and hard safety stock.
        if p.safety_stock_qty > rust_decimal::Decimal::ZERO {
            return unsupported(match p.safety_stock_policy {
                SafetyStockPolicy::Soft => "safety_stock_qty (soft)",
                SafetyStockPolicy::Hard => "safety_stock_qty (hard)",
            });
        }
        // E8.5 (wrp-46r.5) implements the time fence and both dampeners.
        if p.planning_time_fence_days > 0 {
            return unsupported("planning_time_fence_days");
        }
        if p.reschedule_in_dampener_days > 0 {
            return unsupported("reschedule_in_dampener_days");
        }
        if p.reschedule_out_dampener_days > 0 {
            return unsupported("reschedule_out_dampener_days");
        }
    }
    Ok(())
}
