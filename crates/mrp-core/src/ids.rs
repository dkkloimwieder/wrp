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

// Netting assigns both sequences from one, in append order. The corresponding
// vectors already fit in memory, so these internal positions must fit usize.
#[expect(clippy::expect_used, reason = "only netting assigns run-local IDs")]
fn ledger_slot(id: u64) -> usize {
    id.checked_sub(1)
        .and_then(|slot| usize::try_from(slot).ok())
        .expect("run-local IDs start at one and must fit their ledger")
}

impl ReqId {
    #[expect(
        clippy::expect_used,
        reason = "the ledger only contains IDs assigned by netting"
    )]
    pub(crate) fn from_slot(slot: usize) -> Self {
        Self(u64::try_from(slot).expect("requirement positions must fit the ID sequence") + 1)
    }

    pub(crate) fn slot(self) -> usize {
        ledger_slot(self.0)
    }
}

/// Sequential planned order identifier mapped to a UUID during persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PlannedOrderId(
    /// Sequence number within the run.
    pub u64,
);

impl PlannedOrderId {
    #[expect(clippy::expect_used, reason = "only netting assigns run-local IDs")]
    pub(crate) fn from_slot(slot: usize) -> Self {
        Self(u64::try_from(slot).expect("order positions must fit the ID sequence") + 1)
    }

    pub(crate) fn slot(self) -> usize {
        ledger_slot(self.0)
    }
}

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
pub enum SupplyType {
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
    /// Firm planned order awaiting conversion.
    FirmPlannedOrder,
    /// Planned order generated in this run.
    PlannedOrder,
}

/// Identifies the supply behind a reservation or peg.
///
/// Encodes the ledger's supply type, supply ID and inventory ID together.
/// The two legs of a transfer share an external ID and differ by type.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplyRef {
    /// Free stock without an expiry date.
    AggregatedInventory(PoolNodeKey),
    /// Free stock from one expiring lot.
    LotInventory {
        /// Item, site and pool holding the stock.
        node: PoolNodeKey,
        /// Lot shared by the contributing inventory rows.
        lot_id: ExtKey,
    },
    /// Individually reserved stock, including blocked stock.
    HardInventory {
        /// Permanent text key of the inventory row.
        inventory_id: ExtKey,
    },
    /// Existing order, release, transfer leg or firm planned order.
    External {
        /// Occurrence type, excluding inventory and planned orders.
        supply_type: SupplyType,
        /// Durable key of the supplying row.
        id: ExtKey,
    },
    /// Supply created by this run.
    Planned(PlannedOrderId),
}

/// Demand type and row identifier, also used to break ties between equal business keys.
///
/// Only the last two variants are generated during planning. Their keys are
/// resolved to planned order UUIDs when writing the requirement ledger.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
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
    /// Frozen component or dispatch line of a firm planned order.
    FirmPlannedOrderLine(ExtKey),
    /// Component of a planned work order.
    PlannedWorkOrder(PlannedOrderId),
    /// Origin dispatch for a planned transfer.
    PlannedTransferOrder(PlannedOrderId),
}

/// Supply whose availability depends on the coverage of a requirement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum EnabledSupply {
    /// Existing job consuming the input.
    WorkOrder(ExtKey),
    /// Undispatched leg dependent on origin availability.
    TransferAwaitingDispatch(ExtKey),
    /// Firm planned order dependent on a frozen line.
    FirmPlannedOrder(ExtKey),
    /// Planned order dependent on a component or origin dispatch.
    PlannedOrder(PlannedOrderId),
}
