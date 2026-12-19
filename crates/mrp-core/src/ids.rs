//! Durable input keys and references local to one planning run.

use serde::{Deserialize, Serialize};

/// Stable external business key, including permanent text inventory identifiers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ExtKey(
    /// The key exactly as supplied by extraction.
    pub String,
);

/// Sequential requirement identifier mapped to a UUID during persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ReqId(
    /// Sequence number within the run.
    pub u64,
);

/// Sequential proposal identifier mapped to a UUID during persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ProposalId(
    /// Sequence number within the run.
    pub u64,
);

/// Item and site sharing a planning policy and sourcing route.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NodeKey {
    /// Item being planned.
    pub item_id: ExtKey,
    /// Site where the item is needed.
    pub site_location_id: ExtKey,
}

/// Item, site and ownership pool within which supply can cover demand.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PoolNodeKey {
    /// Item being planned.
    pub item_id: ExtKey,
    /// Site where the item is needed.
    pub site_location_id: ExtKey,
    /// Pool that owns the stock or requirement.
    pub demand_pool_id: ExtKey,
}

/// Supply types accepted by the pegging ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplyKind {
    /// Free or individually reserved on-hand stock.
    Inventory,
    /// Open purchase line balance outside specific releases.
    PurchaseOrderLine,
    /// One scheduled purchase release.
    PurchaseOrderLineRelease,
    /// Remaining good output of an existing job.
    WorkOrder,
    /// Dispatched transfer quantity awaiting receipt.
    TransferInTransit,
    /// Transfer quantity still dependent on origin stock.
    TransferAwaitingDispatch,
    /// Firmed proposal awaiting conversion.
    Commitment,
    /// Proposal generated in this run.
    PlannedOrder,
}

/// Identifies the supply behind a reservation or peg.
///
/// Encodes the ledger's supply type, supply ID and inventory ID together.
/// The two legs of a transfer share an external ID and differ by kind.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplyRef {
    /// Free stock without an individual inventory ID.
    AggregatedInventory(PoolNodeKey),
    /// Individually reserved stock, including blocked stock.
    HardInventory {
        /// Permanent text key of the inventory row.
        inventory_id: ExtKey,
    },
    /// Existing order, release, transfer leg or commitment.
    External {
        /// Occurrence type, excluding inventory and planned orders.
        kind: SupplyKind,
        /// Durable key of the supplying row.
        id: ExtKey,
    },
    /// Supply created by this run.
    Planned(ProposalId),
}

/// Demand type and row identifier, also used to break ties between equal business keys.
///
/// Only the last two variants are generated during planning. Their keys are
/// resolved to planned order UUIDs when writing the requirement ledger.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "demand_type", content = "demand_id", rename_all = "snake_case")]
pub enum DemandRef {
    /// Open sales line balance outside specific releases.
    SalesOrderLine(ExtKey),
    /// One scheduled sales release.
    SalesOrderLineRelease(ExtKey),
    /// Forecast bucket for the selected scenario.
    Forecast(ExtKey),
    /// Remaining input of an existing work order.
    WorkOrderOperationLine(ExtKey),
    /// Origin dispatch for an existing transfer.
    TransferOrderLine(ExtKey),
    /// Frozen component or dispatch line of a firmed commitment.
    CommitmentLine(ExtKey),
    /// Component of a proposed work order.
    PlannedWorkOrder(ProposalId),
    /// Origin dispatch for a proposed transfer.
    PlannedTransferOrder(ProposalId),
}

/// Supply whose availability depends on the coverage of a requirement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(
    tag = "enables_supply_type",
    content = "enables_supply_id",
    rename_all = "snake_case"
)]
pub enum EnabledSupply {
    /// Existing job consuming the input.
    WorkOrder(ExtKey),
    /// Undispatched leg dependent on origin availability.
    TransferAwaitingDispatch(ExtKey),
    /// Firmed order dependent on a frozen line.
    Commitment(ExtKey),
    /// Proposal dependent on a component or origin dispatch.
    PlannedOrder(ProposalId),
}
