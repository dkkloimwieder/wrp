//! Planning output before persistence assigns database identifiers.
//!
//! A [PoolNodeKey] groups the item, site and demand pool columns. Typed
//! references pair each ledger discriminator with its corresponding key.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{DemandRef, EnabledSupply, ExtKey, PlannedOrderId, PoolNodeKey, ReqId, SupplyRef};

/// Publication states of a run in the section 3.3 ledger.
///
/// Persistence owns these transitions independently of the planning result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Admitted and still executing.
    Running,
    /// Published as the authoritative run.
    Published,
    /// Simulation finished successfully.
    Completed,
    /// Authoritative run failed the publication freshness checks.
    Stale,
    /// Execution failed.
    Failed,
    /// Replaced by a newer published run.
    Superseded,
}

/// Type of order to create when converting a firm planned order.
#[cfg_attr(feature = "test-util", derive(PartialOrd, Ord))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderType {
    /// Purchase from a vendor.
    Purchase,
    /// Production work order.
    Work,
    /// Transfer between sites.
    Transfer,
}

/// Reason a new order was planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerType {
    /// Dated demand exceeded available supply.
    MrpShortage,
    /// Free stock fell below the safety stock target.
    SafetyStockRefill,
    /// Inventory position reached the reorder point.
    RopTrigger,
}

/// Origin of a match between a requirement and supply.
#[cfg_attr(feature = "test-util", derive(PartialOrd, Ord))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeggingType {
    /// Existing reservation backed by an allocation line.
    Hard,
    /// Assignment made by planning.
    Soft,
}

/// Subject of an action message with the key required by its target type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum ActionTarget {
    /// The message's item, site and pool, without a separate target ID.
    ItemSitePool,
    /// Requirement in this run.
    Requirement(ReqId),
    /// Free inventory from this lot in the message's item, site and pool.
    LotInventory(ExtKey),
    /// Existing purchase line.
    PurchaseOrderLine(ExtKey),
    /// Scheduled purchase release.
    PurchaseOrderLineRelease(ExtKey),
    /// Existing work order.
    WorkOrder(ExtKey),
    /// Transfer quantity already in transit.
    TransferInTransit(ExtKey),
    /// Transfer quantity still at the origin.
    TransferAwaitingDispatch(ExtKey),
    /// Firm planned order.
    FirmPlannedOrder(ExtKey),
    /// Planned order in this run.
    PlannedOrder(PlannedOrderId),
}

/// Planner recommendation or exception.
#[cfg_attr(feature = "test-util", derive(PartialOrd, Ord))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionType {
    /// Demand lacks known coverage or free stock falls below a hard floor.
    Shortage,
    /// An input delays its dependent supply.
    LateComponent,
    /// Ideal release precedes day zero.
    PastDueRelease,
    /// Other bookings delay this lot beyond its target date.
    CapacityDelay,
    /// Engineering must define the outstanding supply.
    EngineeringHold,
    /// Reserved inventory cannot yet be used.
    BlockedAllocation,
    /// Actual assignments form a cycle with unknown completion.
    DependencyCycle,
    /// Move a receipt earlier.
    RescheduleIn,
    /// Move a receipt later.
    RescheduleOut,
    /// Open supply remains unassigned over the horizon.
    ExcessWithinHorizon,
    /// Cancel the entire outstanding receipt.
    Cancel,
    /// Reduce the outstanding receipt to the suggested quantity.
    DecreaseQty,
    /// Review an existing receipt displaced by other supply.
    ReviewDisplacedReceipt,
    /// Free stock remains unused at the end of the lot's last usable day.
    ExpiringStock,
}

/// Complete business result of one planning run.
///
/// [Planning](crate::plan) visits parents before components and transfer origins,
/// choosing the smallest ready [node](crate::NodeKey) at each step. Within
/// each node the planner visits pools by ascending pool ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanningResult {
    /// Planned replenishment lots in ascending [PlannedOrderId] order.
    pub planned_orders: Vec<PlannedOrder>,
    /// Original and derived needs in ascending [ReqId] order.
    pub requirements: Vec<Requirement>,
    /// Assignments in pool visit order, hard before soft within each pool.
    ///
    /// Hard pegs follow demand and supply business keys, then allocation line ID,
    /// [SupplyRef], [DemandRef] and quantity.
    ///
    /// A retained need takes eligible supply after the cutoff before free stock.
    /// The ordinary queue offers free stock first, then supply by netting date.
    /// Within each pass, soft pegs follow [ReqId], then consumption order.
    /// Existing receipts precede new lots on the same day, with business
    /// key and [SupplyRef] breaking ties within each group.
    /// Propagation preserves this order.
    pub peggings: Vec<Pegging>,
    /// Netting messages in pool visit order followed by propagation messages.
    ///
    /// Each pool emits blocked allocations in hard peg order, holds or
    /// shortages by [ReqId], past-due releases and capacity delays each by
    /// [PlannedOrderId], then quantity
    /// advice and displaced receipt reviews, each by [SupplyRef]. Expiring
    /// stock follows the reviews in ascending lot ID order. Propagation
    /// appends dependency cycles first and late components second, each by
    /// [SupplyRef]. Cycles with the same target use the other end of the back
    /// edge as the tie breaker. Hard safety stock shortages follow in pool
    /// visit order, then by date. Rescheduling recommendations come last in
    /// business key order, then by supply type and ID.
    pub actions: Vec<ActionMessage>,
    /// Seconds by planned order, operation and local date, in key order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_order_loads: Vec<crate::PlannedOrderLoad>,
    /// Nonempty days by finite work center and local date, in key order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capacity_loads: Vec<crate::CapacityLoad>,
}

/// One planned lot with ideal, attainable and projected dates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct PlannedOrder {
    /// Run-local key referenced by pegs, derived requirements and actions.
    pub id: PlannedOrderId,
    /// Item, receiving site and ownership pool.
    pub node: PoolNodeKey,
    /// Route selected for this planned order.
    pub item_source_id: ExtKey,
    /// Operational order type.
    pub order_type: OrderType,
    /// Whether the transfer crosses subsidiary boundaries.
    pub intercompany: bool,
    /// Vendor for a purchase.
    pub vendor_id: Option<ExtKey>,
    /// Dispatch site for a transfer.
    pub src_site_location_id: Option<ExtKey>,
    /// BOM selected for production.
    pub bom_id: Option<ExtKey>,
    /// Specific production revision used to derive components.
    pub bom_revision_id: Option<ExtKey>,
    /// One-based position within a split replenishment.
    pub split_index: u32,
    /// Expected good units of this lot in family base units.
    pub quantity: Decimal,
    /// Units started, at least the good units and equal to them without a yield loss.
    #[serde(default)]
    pub start_qty: Decimal,
    /// Empty shop start before scheduling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mrp_start_date: Option<NaiveDate>,
    /// First MRP need of this lot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mrp_due_date: Option<NaiveDate>,
    /// Ideal release computed backward from need.
    pub required_release_date: NaiveDate,
    /// Attainable release on or after day zero.
    pub release_date: NaiveDate,
    /// Nominal physical receipt or completion.
    pub receipt_date: NaiveDate,
    /// Nominal availability after goods processing.
    pub available_date: NaiveDate,
    /// Settled availability after input delays, if known.
    pub projected_available_date: Option<NaiveDate>,
    /// Whether the ideal release precedes day zero.
    pub past_due: bool,
    /// Replenishment trigger.
    pub trigger_type: TriggerType,
}

impl PlannedOrder {
    pub(crate) fn set_schedule(&mut self, dates: crate::schedule::Schedule) {
        self.required_release_date = dates.required_release_date;
        self.release_date = dates.release_date;
        self.receipt_date = dates.receipt_date;
        self.available_date = dates.available_date;
        self.past_due = dates.past_due;
    }
}

impl Serialize for PlannedOrder {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

// Results written before planned yields have no start quantity.
impl<'de> Deserialize<'de> for PlannedOrder {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut order = Self::deserialize(deserializer)?;
        if order.start_qty.is_zero() {
            order.start_qty = order.quantity;
        }
        Ok(order)
    }
}

/// One need and its coverage after dependency reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirement {
    /// Run-local key referenced by pegs, children and actions.
    pub id: ReqId,
    /// Item, consuming site and ownership pool.
    pub node: PoolNodeKey,
    /// Demand type and external or planned order key.
    pub demand: DemandRef,
    /// BOM input line retained for lineage and firming.
    pub bom_operation_line_id: Option<ExtKey>,
    /// Supply type and key dependent on this need, if any.
    pub enables_supply: Option<EnabledSupply>,
    /// Parent need retained through expansion.
    pub parent_requirement_id: Option<ReqId>,
    /// Date by which the item must be usable.
    pub need_date: NaiveDate,
    /// Total required quantity in family base units.
    pub required_qty: Decimal,
    /// Quantity covered by known supply on or before need.
    pub covered_on_time_qty: Decimal,
    /// Quantity covered by known supply after need.
    pub covered_late_qty: Decimal,
    /// Unassigned quantity plus all uncertain assignments.
    pub uncovered_qty: Decimal,
    /// Full coverage date, unknown when any quantity remains uncovered.
    pub projected_coverage_date: Option<NaiveDate>,
    /// Whether this need is at risk of missing its date.
    pub at_risk: bool,
}

/// Assignment of a supply quantity to a requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pegging {
    /// Requirement receiving this quantity.
    pub requirement_id: ReqId,
    /// Hard reservation or soft planning assignment.
    pub pegging_type: PeggingType,
    /// Original allocation line for hard pegs only.
    pub allocation_line_id: Option<ExtKey>,
    /// Supply type, supply key and individual inventory key as applicable.
    pub supply: SupplyRef,
    /// Settled date, absent for immediately usable stock or uncertain supply.
    pub effective_avail_date: Option<NaiveDate>,
    /// Distinguishes unknown availability from immediately usable stock.
    pub supply_uncertain: bool,
    /// Assigned quantity in family base units.
    pub pegged_qty: Decimal,
    /// Whether known availability falls after need.
    pub late: bool,
}

/// Planner-facing exception or suggested change to an order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionMessage {
    /// Item, site and ownership pool affected.
    pub node: PoolNodeKey,
    /// Target type and its key, omitted for a node-wide message.
    pub target: ActionTarget,
    /// Recommendation or exception code.
    pub action_type: ActionType,
    /// Current scheduled date, if applicable.
    pub scheduled_date: Option<NaiveDate>,
    /// Recommended replacement date, if any.
    pub suggested_date: Option<NaiveDate>,
    /// Currently scheduled quantity in family base units, if applicable.
    pub scheduled_qty: Option<Decimal>,
    /// Recommended quantity in family base units, if any.
    pub suggested_qty: Option<Decimal>,
    /// Explanation for the planner.
    pub reason: String,
}
