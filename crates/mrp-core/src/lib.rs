//! Pure, deterministic material requirements planning from an in-memory snapshot.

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
