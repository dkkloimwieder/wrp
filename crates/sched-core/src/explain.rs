//! Reasons, gaps and late sales behind a finite schedule.
//!
//! [crate::schedule_explained] returns an [Explanation] next to the result. It
//! reads the snapshot and the finished schedule and changes no decision.
//!
//! Each operation or transfer has one holder at most: the part, the transfer or the
//! operation that decided its start. So all holders together form trees. The path of
//! a sale goes from its last supply along the holders to the root of its tree.
//!
//! Positions count from zero. An operation or a transfer has its position in the
//! [crate::SchedulingResult].

mod days;
mod gaps;
mod reasons;
mod sales;
mod saved;
mod shop;
mod sums;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::material::{PartDates, PartItem, Supply};
use crate::validate::Validated;
use crate::{
    CapacityMode, EdgeLag, ExceptionType, ExtKey, NodeKey, OrderRef, SchedError, SchedTime,
    SchedulingResult, SchedulingSnapshot, SiteWorkingDay, TransferRef, error,
};
use shop::Shop;

/// One sales line with the production and transfers that supply it directly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sale {
    /// At least one supply. Leave out purchases and stock.
    pub supplies: Vec<SaleSupply>,
}

/// One direct supply of a sale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaleSupply {
    /// The order or transfer. It has no usable time if the schedule does not contain it.
    pub supply: Supply,
    /// Midnight after the need date. Goods that are usable then are on time.
    pub need_end_at: SchedTime,
}

/// Numbers that keep an explanation small.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExplainLimits {
    /// Holders to return for each type. Work centers have no limit.
    ///
    /// Half of the places are for the most sales without a date and half for the most days
    /// late. Free places of one half go to the other one.
    pub holders_per_type: usize,
    /// Parts with saved values, and also orders with saved values.
    ///
    /// They share the places by the same rule.
    pub saved_holders: usize,
    /// Operations and transfers that can get a new time for all saved values together.
    ///
    /// The limit counts work and not time, so equal input gives an equal explanation.
    pub recalculated: usize,
}

impl Default for ExplainLimits {
    fn default() -> Self {
        Self {
            holders_per_type: 2_000,
            saved_holders: 100,
            recalculated: 2_000_000,
        }
    }
}

/// Facts that the schedule itself does not need.
#[derive(Debug, Clone, Copy)]
pub struct ExplainContext<'a> {
    /// Parts of each operation and transfer, see [crate::material::MaterialLinks].
    pub parts: &'a BTreeMap<NodeKey, PartDates>,
    /// Durable keys of the ejected supplies that block each operation or transfer.
    pub ejected_supplies: &'a BTreeMap<NodeKey, BTreeSet<String>>,
    /// Durable keys of all ejected orders and transfers.
    pub ejected: &'a BTreeMap<Supply, String>,
    /// Sales lines that wait for production or transfers.
    pub sales: &'a [Sale],
    /// Goods processing of each transfer at its destination.
    pub goods_processing: &'a BTreeMap<TransferRef, EdgeLag>,
    /// Working days of each destination, also after the horizon.
    pub receiving_days: &'a BTreeMap<ExtKey, Vec<SiteWorkingDay>>,
    /// Numbers that keep the explanation small.
    pub limits: ExplainLimits,
}

/// Why work starts when it does, why it has no place or why a station does nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reason {
    /// An external part arrives last.
    Part,
    /// A transfer brings the goods last.
    Transfer,
    /// The operation of another order supplies the goods last.
    SupplyingOrder,
    /// The operation before it in the same order ends last.
    PreviousOperation,
    /// The order or the transfer cannot start earlier.
    ReleaseDate,
    /// The work is ready when the schedule starts.
    ScheduleStart,
    /// The work is ready, but its station has other work.
    Station,
    /// Only for a gap. The next operation is ready, but does not fit before the closing time.
    DoesNotFit,
    /// Only for a gap. The station has no later operation.
    NoMoreWork,
    /// Only for work without a place, with the reason of the schedule.
    Unplaced(
        /// Reason in the result.
        ExceptionType,
    ),
}

/// What held other work, or the first step of the path of a sale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Holder {
    /// Position in the operations of the result.
    Operation(
        /// Position from zero.
        usize,
    ),
    /// Position in the transfers of the result.
    Transfer(
        /// Position from zero.
        usize,
    ),
    /// Position in [Explanation::parts].
    Part(
        /// Position from zero.
        usize,
    ),
    /// Position in [Explanation::ejected].
    Ejected(
        /// Position from zero.
        usize,
    ),
}

/// The start of one operation or transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartReason {
    /// The last condition of the start, or why there is no place.
    pub reason: Reason,
    /// What decided this condition, if anything did.
    pub holder: Option<Holder>,
    /// Latest time of all conditions except the station. None without a place.
    pub ready_at: Option<SchedTime>,
    /// Start on the same station without other work. None for a transfer or without a place.
    pub first_start_at: Option<SchedTime>,
    /// Open seconds of the station from the first start to the start.
    pub wait_s: Option<u64>,
    /// Start without the last condition. The order of the work on the station stays.
    pub improved_start_at: Option<SchedTime>,
    /// Open seconds of the station from the improved start to the start.
    pub gain_s: Option<u64>,
    /// Whether the station did the work of an order with a later due time first.
    ///
    /// An order without a due time counts as later than each order with one.
    pub holder_due_later: Option<bool>,
    /// Whether the work is on the path of a late sale.
    pub late_sale: bool,
}

/// Open time in which a station has no operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    /// Position in [Explanation::stations].
    pub station: usize,
    /// First open second.
    pub start_at: SchedTime,
    /// Start of the next gap or operation, or the end of the horizon.
    pub end_at: SchedTime,
    /// Open seconds.
    pub open_s: u64,
    /// What the next operation waits for.
    pub reason: Reason,
    /// Position of the next operation in the result.
    pub next: Option<usize>,
    /// Whether the next operation is on the path of a late sale.
    pub before_late_sale: bool,
}

/// One item at one site, with all its deliveries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// The item.
    pub item: Arc<PartItem>,
    /// Site that needs it.
    pub site_location_id: ExtKey,
}

/// A group of stations, or one station with its own rows.
///
/// A station has its own rows outside of all groups or if an operation names it. A
/// station of several groups counts in each one, so never add work centers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Center {
    /// All stations of the group, also for operations that name one of them.
    Group(
        /// Group identifier.
        ExtKey,
    ),
    /// One station.
    Resource(
        /// Resource identifier.
        ExtKey,
    ),
}

/// Open seconds of the gaps of a work center on one day, by reason.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GapSeconds {
    /// Waiting for a part.
    pub part: u64,
    /// Waiting for a transfer.
    pub transfer: u64,
    /// Waiting for another order.
    pub supplying_order: u64,
    /// Waiting for the operation before.
    pub previous_operation: u64,
    /// Waiting for the release date.
    pub release_date: u64,
    /// The next operation does not fit before the closing time.
    pub does_not_fit: u64,
    /// No later operation.
    pub no_more_work: u64,
}

/// Seconds of one work center on one day of the load buckets.
///
/// The open seconds are the sum of setup, run, held time and gaps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CenterDay {
    /// Position in [Explanation::centers].
    pub center: usize,
    /// Identifier of the load bucket.
    pub bucket_id: ExtKey,
    /// Open time.
    pub open_s: u64,
    /// Setup.
    pub setup_s: u64,
    /// Production.
    pub run_s: u64,
    /// Time between setup and run in which an operation holds a station and does nothing.
    pub held_s: u64,
    /// Open time on this day in which operations wait for their station.
    pub wait_s: u64,
    /// Time without an operation.
    pub gaps: GapSeconds,
    /// Late sales with a wait on their path that begins here on this day.
    pub late_sales: u64,
    /// Days late of these sales.
    pub late_days: u64,
}

/// The end of one sale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaleResult {
    /// Position of the supply that decides the end, or of the first one without a time.
    pub supply: usize,
    /// First step of the path. None if the schedule does not know the supply.
    pub last: Option<Holder>,
    /// End and delay. None if one supply has no usable time.
    pub times: Option<SaleTimes>,
}

/// The time at which all goods of a sale are usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaleTimes {
    /// When the deciding supply is usable.
    pub usable_at: SchedTime,
    /// Seconds after midnight at the end of the need date, zero if on time.
    pub late_s: u64,
    /// The same delay in days, rounded up.
    pub late_days: u64,
}

/// The subject of one [HolderSums].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HolderKey {
    /// Position in [Explanation::parts].
    Part(
        /// Position from zero.
        usize,
    ),
    /// All operations of an order, or an ejected order.
    Order(
        /// Order identity.
        OrderRef,
    ),
    /// Position in the operations of the result.
    Operation(
        /// Position from zero.
        usize,
    ),
    /// A transfer, also an ejected one.
    Transfer(
        /// Transfer identity.
        TransferRef,
    ),
    /// Position in [Explanation::centers]. It holds work that waits for its stations.
    Center(
        /// Position from zero.
        usize,
    ),
}

/// Late sales with their delays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LateSums {
    /// Number of sales.
    pub sales: u64,
    /// Sum of the seconds late.
    pub seconds: u64,
    /// Sum of the days late, each rounded up.
    pub days: u64,
}

/// Delay that disappears without a holder.
///
/// The station and the order of all other work stay. Only a new schedule proves the effect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Saved {
    /// Seconds late before minus seconds late after the removal.
    pub seconds: u64,
    /// The same difference in days late, each rounded up.
    pub days: u64,
}

/// Saved values of all sales behind one holder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SavedSums {
    /// Sales with the holder on their path before the first wait for a station.
    pub own: Saved,
    /// All other sales.
    pub other: Saved,
}

/// What one holder held.
///
/// The values of two holders overlap, so never add them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderSums {
    /// The holder.
    pub holder: HolderKey,
    /// Late sales with the holder on their path.
    pub late: LateSums,
    /// The part of them with the holder before the first wait for a station.
    ///
    /// None for a work center.
    pub own: Option<LateSums>,
    /// Sales without a date with the holder on their path. None for a work center.
    pub unscheduled_sales: Option<u64>,
    /// Seconds of the gaps whose next operation waits directly for the holder.
    ///
    /// None for a work center, because it never holds an operation directly.
    pub gap_s: Option<u64>,
    /// Seconds of the gaps whose next operation has the holder on its path.
    ///
    /// The gaps at the stations of a work center do not count for this center.
    pub gap_path_s: u64,
    /// The part of `gap_path_s` before operations on the path of a late sale.
    pub gap_late_s: u64,
    /// Delay that disappears without the holder.
    ///
    /// None without a calculation: for operations, transfers and work centers, and beyond
    /// one of the [ExplainLimits]. Zero means that nothing is saved.
    pub saved: Option<SavedSums>,
}

/// One sale behind a holder with saved values, late or without a date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderSale {
    /// Position in [Explanation::holders].
    pub holder: usize,
    /// Position in [Explanation::sales].
    pub sale: usize,
    /// Whether the holder is on the path before the first wait for a station.
    pub own: bool,
    /// Delay that disappears without the holder. None for a sale without a date or
    /// without a calculation.
    pub saved: Option<Saved>,
}

/// Number of holders with a value above zero, before the limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HolderCounts {
    /// Parts.
    pub parts: usize,
    /// Orders.
    pub orders: usize,
    /// Operations.
    pub operations: usize,
    /// Transfers.
    pub transfers: usize,
    /// All work centers, also those without a value.
    pub work_centers: usize,
}

/// Why the work of a finite schedule starts when it does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Explanation {
    /// One entry for each operation of the result, in the same order.
    pub operations: Vec<StartReason>,
    /// One entry for each transfer of the result, in the same order.
    pub transfers: Vec<StartReason>,
    /// Parts in the order of item number and first use.
    pub parts: Vec<Part>,
    /// Ejected orders and transfers in the order of their durable keys.
    pub ejected: Vec<Supply>,
    /// Resources in the order of their durable keys.
    pub stations: Vec<ExtKey>,
    /// Groups and then single stations, each in the order of their durable keys.
    pub centers: Vec<Center>,
    /// Gaps by station and time.
    pub gaps: Vec<Gap>,
    /// One entry for each work center and load bucket.
    pub center_days: Vec<CenterDay>,
    /// One entry for each sale, in the order of the input.
    pub sales: Vec<SaleResult>,
    /// Direct production and transfer flags for each sale.
    pub sale_sources: Vec<(bool, bool)>,
    /// Original line and release for each explained sale.
    pub sale_rows: Vec<(usize, Vec<usize>)>,
    /// Holders by type, each with the largest values first.
    pub holders: Vec<HolderSums>,
    /// Sales behind the parts and orders with saved values, by holder and sale.
    pub holder_sales: Vec<HolderSale>,
    /// Number of holders before the limit.
    pub counts: HolderCounts,
    /// Whether [ExplainLimits::recalculated] stopped the calculation of saved values.
    ///
    /// The holder at that point and all later ones then have none.
    pub saved_stopped: bool,
}

/// Explains a result of the finite scheduler from its own view and placement order.
pub(crate) fn explain(
    snapshot: &SchedulingSnapshot,
    view: &Validated<'_>,
    result: &SchedulingResult,
    sequence: Vec<&NodeKey>,
    context: &ExplainContext<'_>,
    makers: &BTreeMap<NodeKey, (NodeKey, EdgeLag)>,
) -> Result<Explanation, SchedError> {
    if snapshot.pools.is_empty()
        && let Some(index) = context.sales.iter().position(|s| s.supplies.is_empty())
    {
        return Err(error::invalid_snapshot(format!(
            "sale {index} has no supply"
        )));
    }
    let mut sale_rows = Vec::new();
    let mut external = BTreeMap::new();
    let mut lines = Vec::new();
    let shared = snapshot
        .pools
        .iter()
        .any(|p| !p.sales.is_empty() || !p.reserved_sales.is_empty());
    if shared {
        let replay = crate::shared::replay(snapshot, result)?;
        for (i, line) in context.sales.iter().enumerate() {
            let mut sale = Sale::default();
            let mut positions = Vec::new();
            let mut dates = Vec::new();
            for (j, row) in line.supplies.iter().enumerate() {
                let direct = [(row.supply.clone(), None)];
                let sources = if row.supply == Supply::Inventory {
                    let Some(sources) = replay.sales.get(&(i, j)) else {
                        continue;
                    };
                    sources.as_slice()
                } else {
                    &direct
                };
                for (supply, date) in sources {
                    if let Some(t) = date {
                        dates.push((positions.len(), *t));
                    }
                    sale.supplies.push(SaleSupply {
                        supply: supply.clone(),
                        need_end_at: row.need_end_at,
                    });
                    positions.push(j);
                }
            }
            if dates.len() < positions.len() {
                for (j, t) in dates {
                    external.insert((lines.len(), j), t);
                }
                sale_rows.push((i, positions));
                lines.push(sale);
            }
        }
    }
    let context = &ExplainContext {
        sales: if shared { &lines } else { context.sales },
        ..*context
    };
    let shop = Shop::new(snapshot, view, result, sequence, context, makers);
    let mut reasons = reasons::all(&shop);
    let mut gaps = gaps::all(&shop, &reasons);
    let sale_sources = context
        .sales
        .iter()
        .map(|line| {
            let made = line
                .supplies
                .iter()
                .any(|s| matches!(s.supply, Supply::Order(_)));
            let transferred = line
                .supplies
                .iter()
                .any(|s| matches!(s.supply, Supply::Transfer(_)));
            (made, transferred)
        })
        .collect();
    let supplies = sales::Supplies::new(&shop, context, external);
    let sales = sales::all(&supplies);
    let forest = sums::Forest::new(&shop, &reasons, &sales, &mut gaps);
    for (node, reason) in reasons.iter_mut().enumerate() {
        reason.late_sale = forest.is_late(node);
    }
    let center_days = days::all(&shop, &reasons, &gaps, &forest);
    let (mut holders, counts) = sums::holders(&shop, &forest, &reasons, context);
    let (holder_sales, saved_stopped) =
        saved::all(&shop, &forest, &supplies, context, &sales, &mut holders);
    drop(supplies);
    let transfers = reasons.split_off(shop.operations.len());
    Ok(Explanation {
        operations: reasons,
        transfers,
        ejected: shop.ejected.iter().map(|&(_, s)| s.clone()).collect(),
        stations: shop.stations.iter().map(|s| s.id.clone()).collect(),
        centers: shop.centers.into_iter().map(|c| c.center).collect(),
        parts: shop.parts,
        gaps,
        center_days,
        sales,
        sale_rows,
        sale_sources,
        holders,
        holder_sales,
        counts,
        saved_stopped,
    })
}

/// Rejects a snapshot that has no finite schedule to explain.
pub(crate) fn check(snapshot: &SchedulingSnapshot) -> Result<(), SchedError> {
    if snapshot.config.capacity_mode != CapacityMode::Finite {
        return Err(error::unsupported_feature(
            "only a finite schedule has an explanation",
        ));
    }
    // Each second belongs to one day.
    let mut days: Vec<_> = snapshot.load_buckets.iter().collect();
    days.sort_unstable_by_key(|b| b.start_at);
    let mut end_at = SchedTime(0);
    for day in days {
        if day.start_at != end_at {
            end_at = SchedTime(-1);
            break;
        }
        end_at = day.end_at;
    }
    if end_at != snapshot.config.horizon_end_at {
        return Err(error::invalid_snapshot(
            "an explanation needs load buckets that cover the horizon one time",
        ));
    }
    Ok(())
}
