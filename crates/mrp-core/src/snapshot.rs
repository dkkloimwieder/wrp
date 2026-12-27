//! Normalized planning inputs from a single database snapshot.
//!
//! Dates share the planning timezone. Stock, supply, demand and allocation
//! quantities use each item's family base unit. BOM ratios retain their
//! original units so explosion can round only the final requirement.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{
    DemandRef, EnabledSupply, ExtKey, OrderType, PlanHistory, PoolNodeKey, SupplyRef, SupplyType,
};

/// Calendar anchor of a group of shortages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CombineStart {
    /// Count from the first uncovered need.
    #[serde(alias = "FirstNeed")]
    FirstNeed,
    /// Count from Monday 1970-01-05.
    #[default]
    #[serde(alias = "Fixed")]
    Fixed,
}

/// Temporary selection for stage 1.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Netting {
    /// Existing planner.
    #[default]
    Present,
    /// Net independently of capacity placement.
    MrpDates {
        /// How to start a grouping window.
        #[serde(default)]
        combine_start: CombineStart,
    },
}

impl Netting {
    pub(crate) fn present(&self) -> bool {
        *self == Self::Present
    }
}

/// Dates fixed when a planned lot becomes real.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MrpDates {
    /// Empty shop release.
    pub start: NaiveDate,
    /// First need.
    pub due: NaiveDate,
}

fn tolerance() -> u32 {
    5
}

/// All data needed to replay one planning run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanningSnapshot {
    /// Calendar days to look ahead for open orders.
    #[serde(default = "tolerance")]
    pub open_order_tolerance_days: u32,
    /// Netting choice (temporary, stage 1).
    #[serde(default, skip_serializing_if = "Netting::present")]
    pub netting: Netting,
    /// Maximum planned orders plus requirements, including phantom parents and children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_plan_rows: Option<i64>,
    /// Work center time and operation rates when capacity planning is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<crate::CapacityInput>,
    /// Day zero for scheduling and overdue checks.
    pub snapshot_date: NaiveDate,
    /// Last day shown to the planner.
    pub display_horizon_date: NaiveDate,
    /// Last planning day after extending for cumulative lead times.
    pub calc_horizon_date: NaiveDate,
    /// Shared pool for unrestricted components and stock policies.
    pub common_pool_id: ExtKey,
    /// Subsidiary for a scoped simulation, or None for consolidated planning.
    pub scope_subsidiary_id: Option<ExtKey>,
    /// Ownership and working calendar of each referenced site.
    pub sites: Vec<SiteDef>,
    /// Site and vendor calendars, including dated overrides.
    pub calendars: Vec<CalendarDef>,
    /// Planning rules by item and site.
    pub policies: Vec<ItemPlanningPolicy>,
    /// Sourcing routes for the calculation interval.
    pub sources: Vec<ItemSource>,
    /// Site-specific BOM revisions selected during extraction.
    pub boms: Vec<BomRevisionDef>,
    /// Nettable opening balances partitioned by ownership pool.
    pub opening_stock: Vec<OpeningStock>,
    /// Reserved stock without a known availability date.
    pub blocked_inventory: Vec<BlockedInventory>,
    /// Existing receipts, including firm orders beyond the calculation horizon.
    pub supplies: Vec<SupplyOccurrence>,
    /// Open needs, forecast buckets and sales retained for forecast consumption.
    pub demands: Vec<DemandOccurrence>,
    /// Active reservation portions assigned to specific occurrences.
    pub hard_allocations: Vec<HardAllocation>,
    /// Verified orders with all outstanding inputs loaded, including distant receipts.
    ///
    /// An empty input list alone cannot distinguish a job without inputs from
    /// one whose future lines were omitted. Older snapshots make no such claim.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub retained_orders: BTreeSet<EnabledSupply>,
    /// Values of earlier plans, only from the simulation.
    ///
    /// `None` for a snapshot of the database. An empty history is not the same,
    /// because it asks for the [origin of each lot](crate::CompactPlanningResult::lot_origin).
    /// With a history, a part need that rounds to zero is 0.000001 and not an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<PlanHistory>,
}

impl PlanningSnapshot {
    /// Returns the availability date of a future receipt and whether to keep it without a reservation.
    ///
    /// Capacity planning needs all such orders. Otherwise a free receipt can
    /// serve a group only if all its inputs are already within the horizon.
    pub fn future_receipt(
        &self,
        row: &SupplyOccurrence,
        grouped: bool,
        missing_inputs: bool,
    ) -> Option<(NaiveDate, bool)> {
        let date = row.available_date?;
        if date <= self.calc_horizon_date
            || row.fixed_receipt_date? < self.snapshot_date
            || row.remaining_qty <= Decimal::ZERO
        {
            return None;
        }
        Some((
            date,
            self.capacity.is_some() || (grouped && !missing_inputs),
        ))
    }

    /// Returns the items whose quantities are whole numbers of base units.
    pub fn whole_items(&self) -> BTreeSet<&ExtKey> {
        let policies = self.policies.iter().filter(|row| row.whole_units);
        let sources = self.sources.iter().filter(|row| row.whole_units);
        policies
            .map(|row| &row.item_id)
            .chain(sources.map(|row| &row.item_id))
            .collect()
    }

    /// Return split lot balances in ascending quantity order for netting and reconciliation.
    pub(crate) fn expiring_stock(&self) -> Vec<(&PoolNodeKey, &ExtKey, &ExpiringStock)> {
        let mut lots: Vec<_> = self
            .opening_stock
            .iter()
            .flat_map(|stock| {
                stock
                    .expiring
                    .iter()
                    .map(|(id, lot)| (&stock.node, id, lot))
            })
            .collect();
        lots.sort_unstable_by_key(|&(node, id, lot)| (node, id, lot.free_qty));
        lots
    }
}

/// Site ownership and calendar used for scheduling and transfer scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteDef {
    /// Site location key.
    pub site_location_id: ExtKey,
    /// Subsidiary owning the site.
    pub subsidiary_id: ExtKey,
    /// Site working calendar key.
    pub calendar_id: ExtKey,
}

/// Weekly work schedule with overrides for individual dates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarDef {
    /// Calendar key referenced by sites or vendors.
    pub id: ExtKey,
    /// Working weekdays, bit zero for Monday through bit six for Sunday (1–127).
    pub workday_mask: u8,
    /// Date overrides taking precedence over the mask, true for an open day.
    pub exceptions: BTreeMap<NaiveDate, bool>,
}

/// Replenishment method at one item and site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanningMethod {
    /// Match existing supply only.
    None,
    /// Plan against dated material requirements.
    Mrp,
    /// Replenish at the reorder point.
    Rop,
}

/// Policy for grouping replenishment before applying source constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LotSizingRule {
    /// Lot for lot.
    L4l,
    /// Fixed order quantity.
    Foq,
    /// Period order quantity.
    Poq,
    /// Reorder up to maximum stock.
    MinMax,
}

/// Treatment of a dip below safety stock in the common pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyStockPolicy {
    /// Refill the floor without reporting the dip as a shortage.
    Soft,
    /// Treat the dip as a shortage on its date.
    Hard,
}

/// Item and site planning policy, including Phase 2 replenishment settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemPlanningPolicy {
    /// Item and site numbers separated by NUL.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub durable_key: String,
    /// Item governed by this policy.
    pub item_id: ExtKey,
    /// Whether each quantity of the item is a whole number of base units.
    ///
    /// All policies and sources of one item have the same value.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole_units: bool,
    /// Site governed by this policy.
    pub site_location_id: ExtKey,
    /// Replenishment strategy.
    pub planning_method: PlanningMethod,
    /// Expand this nonstock item before matching supply.
    pub phantom: bool,
    /// Preserve the parent pool when this item is a component.
    pub pool_isolated: bool,
    /// Hold unmet demand pending engineering approval.
    pub requires_engineering_def: bool,
    /// Site working days from goods receipt to usable stock.
    pub gr_processing_days: u32,
    /// Rule for sizing replenishment lots.
    pub lot_sizing_rule: LotSizingRule,
    /// Units started per fixed lot for FOQ.
    pub fixed_order_qty: Option<Decimal>,
    /// Number of days grouped into one POQ window.
    pub period_order_days: Option<u32>,
    /// Calendar days in a shortage group. Zero keeps needs separate.
    #[serde(default)]
    pub combine_days: u32,
    /// Site working days that a purchase arrives before its need.
    ///
    /// The days shrink if the time is too short, so they never make a need later. They
    /// change no order at a reorder point.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub order_early_days: u32,
    /// Target minimum free balance in the common pool.
    pub safety_stock_qty: Decimal,
    /// Response to a safety stock shortfall.
    pub safety_stock_policy: SafetyStockPolicy,
    /// Inventory position at or below which ROP replenishment triggers.
    pub reorder_point_qty: Option<Decimal>,
    /// Target inventory position for min/max replenishment.
    pub max_stock_qty: Option<Decimal>,
    /// Calendar days from day zero during which new orders cannot be released.
    pub planning_time_fence_days: u32,
    /// Calendar days of pull-in tolerated before recommending an earlier receipt.
    pub reschedule_in_dampener_days: u32,
    /// Calendar days of push-out tolerated before recommending a later receipt.
    pub reschedule_out_dampener_days: u32,
    /// Days to search for forecast buckets before a sale's need date.
    pub forecast_consume_back_days: u32,
    /// Days to search for forecast buckets after a sale's need date.
    pub forecast_consume_fwd_days: u32,
}

impl ItemPlanningPolicy {
    /// Whether MRP is enabled and engineering has cleared this item.
    ///
    /// Phantoms still expand directly without a replenishment order.
    pub fn mrp_enabled(&self) -> bool {
        self.planning_method == PlanningMethod::Mrp && !self.requires_engineering_def
    }

    /// Whether MRP groups shortages at this item and site.
    pub fn combines_needs(&self) -> bool {
        self.combine_days > 0
            && self.mrp_enabled()
            && !self.phantom
            && matches!(
                self.lot_sizing_rule,
                LotSizingRule::L4l | LotSizingRule::Poq
            )
    }

    /// Whether MRP or reorder-point planning can plan stock at this node.
    pub fn replenishes_stock(&self) -> bool {
        !self.phantom && self.requires_route()
    }

    /// Whether planning needs a route to replenish or expand this node.
    pub fn requires_route(&self) -> bool {
        !self.requires_engineering_def
            && (self.phantom || self.planning_method != PlanningMethod::None)
    }
}

/// Route used to replenish an item at a site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceType {
    /// Procure from a vendor.
    Buy,
    /// Produce using a BOM.
    Make,
    /// Move stock from another site.
    Transfer,
}

fn is_zero(days: &u32) -> bool {
    *days == 0
}

fn default_priority() -> u32 {
    1
}

fn is_default_priority(priority: &u32) -> bool {
    *priority == default_priority()
}

fn whole_yield() -> Decimal {
    Decimal::ONE_HUNDRED
}

fn is_whole_yield(yield_pct: &Decimal) -> bool {
    *yield_pct == whole_yield()
}

/// Sourcing route with lot constraints and the selected production unit basis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemSource {
    /// Source row key retained on planned orders.
    pub id: ExtKey,
    /// Item supplied.
    pub item_id: ExtKey,
    /// Whether each quantity of the item is a whole number of base units.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole_units: bool,
    /// Receiving or producing site.
    pub site_location_id: ExtKey,
    /// Procurement, production or transfer.
    pub source_type: SourceType,
    /// Source preference, with 1 the most preferred.
    #[serde(
        default = "default_priority",
        skip_serializing_if = "is_default_priority"
    )]
    pub priority: u32,
    /// Supplier for a buy route.
    pub vendor_id: Option<ExtKey>,
    /// Procurement calendar, falling back to the receiving site's calendar.
    pub vendor_calendar_id: Option<ExtKey>,
    /// Reusable BOM for a make route.
    pub bom_id: Option<ExtKey>,
    /// Selected site-specific revision for a make route.
    pub bom_revision_id: Option<ExtKey>,
    /// Parent base units per stock unit for the section 4.1 denominator.
    ///
    /// The selected parent item determines this rate. A reusable BOM can
    /// serve items with different units. None means no stock unit applies.
    pub parent_stock_rate: Option<Decimal>,
    /// Dispatch site for a transfer route.
    pub src_site_location_id: Option<ExtKey>,
    /// First effective date in the planning timezone, if bounded.
    pub effective_date: Option<NaiveDate>,
    /// Expiration date in the planning timezone, if bounded.
    pub expiration_date: Option<NaiveDate>,
    /// Working days for procurement or production, elapsed days for transfer.
    pub lead_time_days: u32,
    /// Setup time for a make order in producing site working days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_time_fixed_days: Option<Decimal>,
    /// Run time per base unit started in producing site working days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_time_per_unit_days: Option<Decimal>,
    /// Good units per 100 units started, above 0 and at most 100.
    #[serde(default = "whole_yield", skip_serializing_if = "is_whole_yield")]
    pub yield_pct: Decimal,
    /// Minimum units started per order.
    pub min_order_qty: Decimal,
    /// Maximum units started per order, if capped.
    pub max_order_qty: Option<Decimal>,
    /// Required increment of the units started, if any.
    pub order_multiple: Option<Decimal>,
    /// Whether the route is enabled.
    pub active: bool,
}

/// Site-specific BOM revision shared by eligible parent items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BomRevisionDef {
    /// Revision key.
    pub id: ExtKey,
    /// Reusable BOM owning this revision.
    pub bom_id: ExtKey,
    /// Site approved for this revision.
    pub site_location_id: ExtKey,
    /// Material inputs used when exploding a new planned order or phantom.
    pub components: Vec<BomComponentLine>,
}

/// Material input ratio before base-unit conversion and scrap allowance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BomComponentLine {
    /// Business key for ordering ties. Equal or empty keys fall back to the reference.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub durable_key: String,
    /// Source line retained for requirement lineage.
    pub bom_operation_line_id: ExtKey,
    /// Component consumed.
    pub component_item_id: ExtKey,
    /// Component line units per stock unit of the selected parent.
    pub quantity_per_unit: Decimal,
    /// Component base units per line unit, paired with [ItemSource::parent_stock_rate].
    pub comp_rate: Decimal,
    /// Fractional markup applied once to the net component requirement.
    pub scrap_allowance_rate: Decimal,
}

/// Nettable opening stock with reserved quantities excluded from the free balance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpeningStock {
    /// Item, site and pool owning the balance.
    pub node: PoolNodeKey,
    /// Unreserved base units without an expiration date.
    pub free_qty: Decimal,
    /// Unreserved stock with an expiration date, keyed by lot ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub expiring: BTreeMap<ExtKey, ExpiringStock>,
    /// Reserved quantities keyed by permanent inventory ID.
    pub hard_inventory: BTreeMap<ExtKey, Decimal>,
}

/// Free stock of one expiring lot at a site and demand pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpiringStock {
    /// Final day the lot can cover demand in the planning timezone.
    pub last_usable_date: NaiveDate,
    /// Unreserved base units in this lot.
    pub free_qty: Decimal,
}

/// Hard-allocated non-nettable stock that prevents substitution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedInventory {
    /// Permanent inventory key used by the allocation.
    pub inventory_id: ExtKey,
    /// Item, site and pool of the reserved stock.
    pub node: PoolNodeKey,
    /// Locked quantity excluded from dated coverage.
    pub quantity: Decimal,
}

/// Remaining receipt from a purchase, job, transfer leg or firm planned order.
///
/// Timing belongs to the original order, even when the current route differs.
/// In-transit transfers and purchases anchor directly. Other receipts can
/// depend on inputs through [DemandOccurrence::enables_supply].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupplyOccurrence {
    /// Original MRP dates, if this order came from a dated plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mrp_dates: Option<MrpDates>,
    /// Business key for ordering ties. Equal or empty keys fall back to the reference.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub durable_key: String,
    /// External occurrence type, excluding inventory and planned orders.
    pub supply_type: SupplyType,
    /// Order line, release, work order, transfer line or firm planned order key.
    pub id: ExtKey,
    /// Destination item, site and pool.
    pub node: PoolNodeKey,
    /// Outstanding base units before hard matching, excluding withheld units.
    pub remaining_qty: Decimal,
    /// Base units already received, built or dispatched for this occurrence.
    /// The order total is `received_qty + remaining_qty + withheld_qty`.
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub received_qty: Decimal,
    /// Base units reserved for demand beyond the calculation horizon.
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub withheld_qty: Decimal,
    /// Units started for the whole order, if they differ from its good units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_qty: Option<Decimal>,
    /// True only for a work order with built output or consumed input.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub started: bool,
    /// Scheduled physical receipt before goods processing, if known.
    pub fixed_receipt_date: Option<NaiveDate>,
    /// First receipt date of the order, before goods processing.
    ///
    /// Set it only if it is before the expected receipt. The order then still covers
    /// the need for which somebody placed it, and MRP plans no second order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wanted_date: Option<NaiveDate>,
    /// Date on which a late order could be usable without the hours of other work.
    ///
    /// Set it only for an order that a plan made for the safety stock. Such an order counts
    /// for the stock from this date on, so MRP plans no second one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refill_date: Option<NaiveDate>,
    /// Revised receipt estimate, if supplied for an overdue order.
    pub revised_eta_date: Option<NaiveDate>,
    /// Nominal usable date after processing, including a firm planned order's frozen floor.
    pub available_date: Option<NaiveDate>,
    /// Production start or origin dispatch date, if known.
    pub start_date: Option<NaiveDate>,
    /// Remaining work days or elapsed transit days, with None for unknown duration.
    pub remaining_run_days: Option<u32>,
    /// Destination working days for goods processing on this receipt.
    pub gr_processing_days: u32,
    /// Original purchase, work or transfer type of a firm planned order.
    pub firm_planned_order_type: Option<OrderType>,
    /// Original dispatch site for transfer scheduling, including firmed transfers.
    pub src_site_location_id: Option<ExtKey>,
    /// Source stored when the planned order was firmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_source_id: Option<ExtKey>,
    /// Vendor of the purchase order owning this line or release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_id: Option<ExtKey>,
    /// BOM of the existing work order, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bom_id: Option<ExtKey>,
    /// Calendar recorded for the purchase order's vendor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_calendar_id: Option<ExtKey>,
}

impl SupplyOccurrence {
    /// Identifies the order whose material or dispatch requirements enable this receipt.
    pub fn dependent_order(&self) -> Option<EnabledSupply> {
        match self.supply_type {
            SupplyType::WorkOrder => Some(EnabledSupply::WorkOrder(self.id.clone())),
            SupplyType::TransferAwaitingDispatch => {
                Some(EnabledSupply::TransferAwaitingDispatch(self.id.clone()))
            }
            SupplyType::FirmPlannedOrder
                if self.firm_planned_order_type != Some(OrderType::Purchase) =>
            {
                Some(EnabledSupply::FirmPlannedOrder(self.id.clone()))
            }
            _ => None,
        }
    }
}

/// Demand with its stable input identity and dependency links.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DemandOccurrence {
    /// Business key for ordering ties. Equal or empty keys fall back to the reference.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub durable_key: String,
    /// External demand type and row identifier.
    pub demand: DemandRef,
    /// Item, site and pool at which the need arises.
    pub node: PoolNodeKey,
    /// Date the quantity is needed at this node.
    pub need_date: NaiveDate,
    /// Outstanding quantity before hard matching, including any applied scrap.
    pub quantity: Decimal,
    /// Fulfilled portion of a sales line or release retained for forecast consumption.
    ///
    /// This is additional to the open quantity, which is zero for a fully shipped sale.
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub fulfilled_qty: Decimal,
    /// Lower values sort first among needs on the same day.
    pub priority: i32,
    /// Receipt that depends on this input, if any.
    pub enables_supply: Option<EnabledSupply>,
    /// Durable parent demand, resolved to a requirement ID during planning.
    pub parent: Option<DemandRef>,
    /// Originating material line, absent for manually added inputs.
    pub bom_operation_line_id: Option<ExtKey>,
}

/// Open portion of one allocation line after release and transfer splitting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardAllocation {
    /// Original allocation line key shared by all split portions.
    pub allocation_line_id: ExtKey,
    /// Individual inventory or external receipt locked by this portion.
    pub supply: SupplyRef,
    /// Specific demand occurrence covered by this portion.
    pub demand: DemandRef,
    /// Reserved quantity still unconsumed on this pair.
    pub open_qty: Decimal,
}
