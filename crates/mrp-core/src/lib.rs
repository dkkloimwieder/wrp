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
    // Steps 3–4 group by pool and net each node in graph order.
    let (mut result, requirement_keys) = net::run(snapshot, &graph, &calendars)?;
    // Steps 5–6 propagate delays, reconcile coverage and check conservation.
    propagate::run(snapshot, &calendars, &requirement_keys, &mut result)?;
    Ok(result)
}
