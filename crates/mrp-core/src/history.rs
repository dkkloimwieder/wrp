//! Values that the simulation keeps from one plan to the next.
//!
//! After the release of a lot, its needs have other dates and its goods can come
//! early. A new plan would then form other groups and lots. The simulation
//! remembers a few values of the plan that made each order and returns them in
//! [PlanHistory]. The planner then sees the same plan again.
//!
//! MRP writes one [LotOrigin] for each planned lot. The simulation copies it to
//! the real order and never changes it. The database does not store these values,
//! so a snapshot from the database has no history.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{
    DemandRef, LotSizingRule, PlanningSnapshot, PoolNodeKey, SupplyRef, TriggerType,
    compact::Order, pages::Pages,
};

/// Values of a planned lot that a later plan needs after the lot becomes real.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LotOrigin {
    /// Date of the first need that the lot covers, before other work takes hours.
    pub plan_date: NaiveDate,
    /// Release of the lot before other work takes hours. Its parts have this date in a later plan.
    pub plan_release: NaiveDate,
    /// Group of the lot within its item, site and pool.
    pub group: LotGroup,
    /// Position of the lot in its group, from 1. It counts all lots of the group and not one split.
    pub number: u32,
    /// Priority that the parts of the lot inherit.
    pub priority: i32,
    /// Whether the parts of the lot rank as parts of a safety stock refill.
    pub refill_rank: bool,
}

/// First day, end and trigger of a group of lots.
///
/// All lots of one item, site and pool with an equal [LotGroup] belong together.
/// The values do not depend on the run, so they also find the group in a later plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LotGroup {
    /// Day of the first need of the group. For an overdue need or a reorder lot, the day of the plan.
    pub first_day: NaiveDate,
    /// Day after the last need of the group. `None` only for period order quantity, which has no end.
    ///
    /// A new shortage inside the group takes no need from this day on, so the
    /// next group starts at the same need as before.
    pub end: Option<NaiveDate>,
    /// Reason of the lots. A shortage and a refill on one day are two groups.
    pub trigger_type: TriggerType,
}

/// Number of a group of planned lots in one run, from 1.
///
/// Two lots have the same number only if they have the same item, site, pool and
/// [LotGroup]. Do not compare the numbers of two runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LotGroupId(
    /// Sequence number in the order of the first lot of each group.
    pub u64,
);

/// Everything that the planner needs to see its earlier plan again.
///
/// An empty history also has a meaning. It asks the planner for the values of
/// [CompactPlanningResult::lot_origin](crate::CompactPlanningResult::lot_origin).
///
/// The caller removes each value when it ends. The fields say when this is.
///
/// Not final: the planner does not read the rows yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanHistory {
    /// Orders that came from a planned lot, one row for each order.
    ///
    /// A closed order stays until its plan date and its plan release are over.
    /// A closed refill also stays until the days that its refill covers are over.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orders: Vec<PastOrder>,
    /// Groups with at least one real order, one row for each group.
    ///
    /// A group stays until its end. For period order quantity, it stays for the
    /// days of one period after its first day.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<PastGroup>,
}

/// A group of an earlier plan with at least one real order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PastGroup {
    /// Item, site and pool of the lots.
    pub node: PoolNodeKey,
    /// Group from the [LotOrigin] of its orders.
    pub group: LotGroup,
}

/// A real order with the values of the lot from which it came.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PastOrder {
    /// Key of the order in the supplies of the snapshot. A closed order keeps it only as a key.
    pub supply: SupplyRef,
    /// Item, receiving site and pool of the order.
    pub node: PoolNodeKey,
    /// Values of the planned lot.
    pub origin: LotOrigin,
    /// Planned release of the order, with the hours of other work. It never changes.
    ///
    /// It is the real need date of the parts of the order. MRP needs it for
    /// parts that a closed order took early, because they have no demand row.
    pub release_date: NaiveDate,
    /// Open parts of the order, one row for each of its demand rows in the snapshot.
    ///
    /// The simulation fills this for each plan, for each part that the job did
    /// not take yet. A transfer has no BOM line and needs no row. MRP sorts these
    /// parts like the parts of a planned lot, also below a phantom item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_parts: Vec<OpenPart>,
    /// Good units of the order that are in stock before its plan date.
    ///
    /// Goods in processing are still an open supply and do not count here. Zero
    /// from the plan date on. A safety stock refill keeps the value for the days
    /// that it covers after its plan date: `combine_days` of the item, or
    /// `period_order_days` for period order quantity if this is more.
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub early_units: Decimal,
    /// Parts that the order took before its plan release. Empty from the plan release on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub early_parts: Vec<EarlyPart>,
}

/// BOM lines of one open part of an order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenPart {
    /// Demand row of the part in the snapshot.
    pub demand: DemandRef,
    /// Durable keys of the BOM lines from the order to the part, one for each level.
    ///
    /// A part of the order itself has one key. A part below a phantom has more.
    pub line_path: Vec<String>,
}

/// Units of one part that an order took before its plan release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarlyPart {
    /// Item, site and pool from which the units came.
    pub node: PoolNodeKey,
    /// Durable keys of the BOM lines from the order to the part, one for each level.
    ///
    /// The planner sorts the parts of one order by these keys. Empty for a transfer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub line_path: Vec<String>,
    /// Units taken, in the base unit of the item.
    pub quantity: Decimal,
}

// Simple values until the planner records the real ones: the group is the nominal
// availability of the lot, and the dates already contain the hours of other work.
pub(crate) fn lot_origins(
    snapshot: &PlanningSnapshot,
    orders: &Pages<Order<'_>>,
) -> Vec<(LotOrigin, LotGroupId)> {
    let periods: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .map(|p| {
            let period = p.lot_sizing_rule == LotSizingRule::Poq;
            ((&p.item_id, &p.site_location_id), period)
        })
        .collect();
    let mut groups = BTreeMap::<(&PoolNodeKey, LotGroup), (LotGroupId, u32)>::new();
    let mut last = 0;
    orders
        .iter()
        .map(|order| {
            let node: &PoolNodeKey = &order.node;
            let period = periods[&(&node.item_id, &node.site_location_id)];
            let first_day = order.available_date;
            let group = LotGroup {
                first_day,
                end: first_day.succ_opt().filter(|_| !period),
                trigger_type: order.trigger_type(),
            };
            let (id, number) = groups.entry((node, group)).or_insert_with(|| {
                last += 1;
                (LotGroupId(last), 0)
            });
            *number += 1;
            let origin = LotOrigin {
                plan_date: order.available_date,
                plan_release: order.release_date,
                group,
                number: *number,
                priority: 0,
                refill_rank: order.trigger_type() == TriggerType::SafetyStockRefill,
            };
            (origin, *id)
        })
        .collect()
}
