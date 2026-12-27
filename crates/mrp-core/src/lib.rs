//! Pure, deterministic material requirements planning from an in-memory snapshot.
//!
//! The pipeline has three stages. Extraction builds a [PlanningSnapshot] from
//! operational data. This crate owns planning, where [plan] computes orders,
//! assignments, coverage and actions. Persistence stores the [PlanningResult]
//! and controls publication. Extraction and persistence belong to `wamn-mrp`.

#![warn(missing_docs)]
#![cfg_attr(not(test), warn(clippy::unreachable, clippy::panic_in_result_fn))]

mod calendar;
mod capacity;
mod compact;
mod error;
#[cfg(feature = "test-util")]
#[cfg_attr(
    not(test),
    expect(clippy::unreachable, reason = "Fixtures reject inconsistent test data")
)]
pub mod fixture;
pub mod graph;
mod history;
pub mod horizon;
mod ids;
mod joins;
pub mod lot_sizing;
mod net;
mod pages;
pub mod pooling;
mod propagate;
pub mod qty;
mod result;
pub mod schedule;
mod snapshot;
mod sourcing;
mod validate;
pub mod window;

#[doc(inline)]
pub use calendar::Calendar;
#[doc(inline)]
pub use capacity::{
    CapacityDay, CapacityInput, CapacityLoad, CapacityOperation, ExistingOrder, PlannedOrderLoad,
    ReleasedOperation, RemainingOperation, StoredOperation, WorkCenterCapacity,
};
#[doc(inline)]
pub use compact::{
    CapacityDelay, CompactPlanningResult, PeggingView, PlannedOrderView, RequirementView,
};
#[doc(inline)]
pub use error::PlanError;
#[doc(inline)]
pub use history::{
    EarlyPart, LotGroup, LotGroupId, LotOrigin, OpenPart, PastGroup, PastOrder, PlanHistory,
};
#[doc(inline)]
pub use ids::{
    DemandRef, EnabledSupply, ExtKey, NodeKey, PlannedOrderId, PoolNodeKey, ReqId, SupplyRef,
    SupplyType,
};
#[doc(inline)]
pub use result::{
    ActionMessage, ActionTarget, ActionType, OrderType, Pegging, PeggingType, PlannedOrder,
    PlanningResult, Requirement, RunStatus, TriggerType,
};
#[doc(inline)]
pub use snapshot::{
    BlockedInventory, BomComponentLine, BomRevisionDef, CalendarDef, DemandOccurrence,
    ExpiringStock, HardAllocation, ItemPlanningPolicy, ItemSource, LotSizingRule, OpeningStock,
    PlanningMethod, PlanningSnapshot, SafetyStockPolicy, SiteDef, SourceType, SupplyOccurrence,
};
#[doc(inline)]
pub use sourcing::sources_for;
#[doc(inline)]
pub use validate::{CatalogFault, catalog_faults, validate, validate_catalog_change};

/// Plans what to buy, make and transfer to meet demand in a snapshot.
///
/// Always validates the snapshot, then matches supply, plans replenishment
/// and propagates input delays through actual assignments. Reordering input
/// rows leaves the result unchanged, including run-local IDs and the order
/// of the vectors documented on [PlanningResult].
///
/// # Errors
///
/// Returns [PlanError] if validation fails (including a sourcing cycle),
/// a lot cannot be sized, a date cannot be scheduled or a quantity cannot
/// be computed safely. An [internal invariant failure](PlanError::is_internal_invariant)
/// also stops planning. Cycles in actual assignments produce unknown coverage
/// and a [dependency cycle action](ActionType::DependencyCycle).
pub fn plan(snapshot: &PlanningSnapshot) -> Result<PlanningResult, PlanError> {
    Ok(plan_compact(snapshot)?.into_owned())
}

/// Plans a snapshot for streaming persistence without materializing the full owned result.
///
/// # Errors
/// Returns the same errors as [plan].
pub fn plan_compact(snapshot: &PlanningSnapshot) -> Result<CompactPlanningResult<'_>, PlanError> {
    plan_stages::<false>(snapshot, |_| {})
}

fn plan_stages<const RECORD: bool>(
    snapshot: &PlanningSnapshot,
    mut finished: impl FnMut(&str),
) -> Result<CompactPlanningResult<'_>, PlanError> {
    // Section 6.2 steps 1–2 validate and build the calendar index and sourcing graph.
    let (calendars, graph) = validate::prepare(snapshot)?;
    finished("prepare");
    let mut pass = |separate: &std::collections::BTreeSet<PoolNodeKey>| -> Result<_, PlanError> {
        // Steps 3–4 group by pool and net each node in graph order.
        let (mut result, mut inputs) = net::run::<RECORD>(snapshot, &graph, &calendars, separate)?;
        finished("net");

        // With capacity, each lot now gets its hours and its real dates.
        capacity::by_date::run(snapshot, &calendars, &mut inputs, &mut result)?;
        finished("hours");
        if snapshot.history.is_some() {
            let dates = result
                .planned_orders
                .iter()
                .map(|order| order.available_date);
            result.lot_origins = Some(history::lot_origins(&inputs.lots, dates));
        }
        // Steps 5–6 propagate delays, reconcile coverage and check conservation.
        propagate::run(snapshot, &calendars, inputs, &mut result)?;
        finished("propagate");
        Ok(result)
    };
    let first = pass(&Default::default())?;
    let separate = joins::nodes(snapshot, &first);
    if !separate.is_empty() {
        match pass(&separate) {
            Ok(second) if joins::score(&second) < joins::score(&first) => return Ok(second),
            Ok(_) => {}
            Err(e) if e.is_plan_row_limit_exceeded() || e.is_lot_limit_exceeded() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(first)
}
