//! Pool balances and stable input order for the stages of netting.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use super::{
    early,
    places::{LotPlan, Place},
};
use crate::{
    DemandOccurrence, DemandRef, EnabledSupply, ExtKey, HardAllocation, NodeKey, PastOrder,
    PlanError, PlannedOrderId, PlanningSnapshot, PoolNodeKey, ReqId, Requirement, SupplyOccurrence,
    SupplyRef, SupplyType, TriggerType, error,
    graph::SourcingGraph,
    qty,
    schedule::{CalendarIndex, add_gr_days},
};

/// Each graph node owns its pools in ascending demand pool ID order.
pub(super) type PendingNodes<'a> = BTreeMap<NodeKey, BTreeMap<ExtKey, PoolState<'a>>>;

/// Break equal date and priority ties before comparing business keys.
/// Descendants of a refill inherit its rank through every level of explosion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum DemandRank {
    Regular,
    SafetyStockRefill,
}

/// Numeric priority and tie rank travel together through planned lots.
pub(super) type Priority = (i32, DemandRank);

/// The pool supplies the node. Ordinary planned inputs need no owned keys.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PendingDemand<'a> {
    pub(super) need_date: NaiveDate,
    pub(super) priority: Priority,
    pub(super) quantity: Decimal,
    pub(super) key: super::Lineage<'a>,
    pub(super) details: Option<Box<Details<'a>>>,
}

/// Snapshot references and phantom paths cannot be inferred from an order.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Details<'a> {
    pub(super) demand: DemandRef,
    pub(super) fulfilled_qty: Decimal,
    pub(super) enables_supply: Option<EnabledSupply>,
    pub(super) line: Option<ExtKey>,
    pub(super) phantom_parent: Option<ReqId>,
    // Keep the unrounded quantity through every phantom level.
    pub(super) basis: Option<qty::RequirementBasis>,
    /// Set for the parts of real orders with a history.
    pub(super) part: Option<RealPart<'a>>,
}

/// Part of a real order that takes the place of its planned lot.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RealPart<'a> {
    /// None for units that are missing in the stock. No order needs them.
    pub(super) order: Option<&'a PastOrder>,
    /// BOM lines from the order to the part, see [super::lineage::part_path].
    pub(super) path: String,
    pub(super) row: RealRow,
}

/// Real date of a need that netting sees on another date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RealRow {
    pub(super) need_date: NaiveDate,
    /// The order already took the units, so the output has no such need.
    pub(super) early: bool,
}

/// Position of a parent among the parents of equal needs.
type ParentKey<'k> = (&'k PoolNodeKey, TriggerType, NaiveDate, u32);

impl From<DemandOccurrence> for PendingDemand<'_> {
    fn from(row: DemandOccurrence) -> Self {
        Self {
            need_date: row.need_date,
            priority: (row.priority, DemandRank::Regular),
            quantity: row.quantity,
            key: super::Lineage::text(row.durable_key),
            details: Some(Box::new(Details {
                demand: row.demand,
                fulfilled_qty: row.fulfilled_qty,
                enables_supply: row.enables_supply,
                line: row.bom_operation_line_id,
                phantom_parent: None,
                basis: None,
                part: None,
            })),
        }
    }
}

impl PendingDemand<'_> {
    pub(super) fn snapshot(&self) -> Option<&Details<'_>> {
        self.details
            .as_deref()
            .filter(|d| super::is_snapshot_requirement(&d.demand, d.phantom_parent))
    }

    // The planned lot of a parent and its real order give the same key.
    fn parent<'k>(&'k self, lots: &'k [LotPlan]) -> Option<ParentKey<'k>> {
        let details = self.details.as_deref();
        if let Some(part) = details.and_then(|d| d.part.as_ref()) {
            let order = part.order?;
            let origin = &order.origin;
            let trigger = origin.group.trigger_type;
            return Some((&order.node, trigger, origin.plan_date, origin.number));
        }
        let id = match (&self.key, details) {
            (super::Lineage::Planned(id, _), _) => PlannedOrderId(id.get()),
            (_, Some(d)) => match d.enables_supply {
                Some(EnabledSupply::PlannedOrder(id)) => id,
                _ => return None,
            },
            _ => return None,
        };
        let lot = &lots[id.slot()];
        let place = &lot.place;
        Some((&lot.node, place.trigger_type, place.plan_date, place.number))
    }

    fn part_path(&self) -> Cow<'_, str> {
        let part = self.details.as_deref().and_then(|d| d.part.as_ref());
        part.map_or_else(|| self.key.below_order(), |part| part.path.as_str().into())
    }

    // Parents of one priority and date sort by their lots and not by their IDs. The
    // IDs change after a release.
    fn compare_parents(&self, other: &Self, lots: &[LotPlan]) -> std::cmp::Ordering {
        // Texts of other needs keep their place before or after all orders.
        const ORDERS: &str = "order:";
        match (self.parent(lots), other.parent(lots)) {
            (Some(a), Some(b)) => a
                .cmp(&b)
                .then_with(|| self.part_path().cmp(&other.part_path())),
            (Some(_), None) => ORDERS.cmp(&other.key.path()).then(std::cmp::Ordering::Less),
            (None, Some(_)) => (*self.key.path())
                .cmp(ORDERS)
                .then(std::cmp::Ordering::Greater),
            (None, None) => self.key.compare(&other.key),
        }
    }

    pub(super) fn ties(&self) -> (Cow<'_, DemandRef>, Option<&ExtKey>, Option<ReqId>) {
        if let Some(d) = &self.details {
            return (Cow::Borrowed(&d.demand), d.line.as_ref(), d.phantom_parent);
        }
        let (_, demand, line) = self.key.planned_demand();
        (Cow::Owned(demand), line, None)
    }
}

/// One balance per supply, shared by hard matching and the soft supply queue.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct PoolState<'a> {
    pub(super) demands: Vec<PendingDemand<'a>>,
    /// Unassigned quantities in requirement order, independent of dated coverage.
    pub(super) open_qty: BTreeMap<ReqId, Decimal>,
    /// Only phantom rows continue expansion without a new lot quantity.
    pub(super) phantom_basis: BTreeMap<ReqId, qty::RequirementBasis>,
    /// Priority includes the rank inherited from the parent lot.
    pub(super) requirement_priority: BTreeMap<ReqId, Priority>,
    /// A refill can gain regular priority during assignment, before explosion.
    pub(super) planned_order_priority: BTreeMap<PlannedOrderId, Priority>,
    pub(super) allocations: Vec<&'a HardAllocation>,
    /// Includes individually reserved stock, which never enters the queue.
    pub(super) supplies: BTreeMap<SupplyRef, SupplyBalance<'a>>,
    /// Immediately usable free stock followed by eligible dated receipts.
    pub(super) queue: VecDeque<SupplyRef>,
    /// External receipts without reliable dates, still available to hard matches.
    pub(super) uncertain: Vec<SupplyRef>,
    /// Needs beyond the cutoff on a retained dependency chain.
    pub(super) future_inputs: BTreeSet<ReqId>,
    /// Latest receipt date accepted by a shortage group in this pool.
    pub(super) running_cutoff: Option<NaiveDate>,
    /// Latest distant receipt counted toward safety stock, for projection only.
    pub(super) refill_receipt_date: Option<NaiveDate>,
    /// Verified receipts after the calculation horizon.
    pub(super) beyond_horizon: VecDeque<SupplyRef>,
    /// Supplies that a second assignment gave back after they left their queue.
    pub(super) returned: Vec<SupplyRef>,
    /// Orders behind the units that count from their expected date.
    pub(super) free_parts: BTreeMap<SupplyRef, SupplyRef>,
    /// Groups for shortages with a real order, by first day.
    pub(super) groups: Vec<RealGroup>,
    /// Numbers of the lots in each group.
    pub(super) numbers: BTreeMap<(NaiveDate, TriggerType), BTreeSet<u32>>,
    /// Later days of needs that hours moved, see [super::moved].
    pub(super) plan_days: BTreeMap<ReqId, NaiveDate>,
    /// Needs of real orders with their real dates.
    pub(super) real_rows: BTreeMap<ReqId, RealRow>,
    /// Plan dates and units of real orders for shortages.
    pub(super) real_units: Vec<(NaiveDate, Decimal)>,
    /// Free stock before the units of early goods moved to their plan dates.
    pub(super) early_stock: Option<Decimal>,
    pub(super) rework: Rework,
}

/// Rework inputs keep their pegs through later exchanges.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Rework {
    pub(super) inputs: BTreeMap<ReqId, SupplyRef>,
    // Each job points to the jobs whose outputs it uses.
    edges: BTreeMap<SupplyRef, BTreeSet<SupplyRef>>,
}

impl Rework {
    pub(super) fn register(&mut self, id: ReqId, job: SupplyRef) {
        self.edges.entry(job.clone()).or_default();
        self.inputs.insert(id, job);
    }

    pub(super) fn circular(&self, id: ReqId, supply: &SupplyRef) -> bool {
        let Some(job) = self.inputs.get(&id) else {
            return false;
        };
        if !self.edges.contains_key(supply) {
            return false;
        }
        let mut pending = vec![supply];
        let mut seen = BTreeSet::new();
        while let Some(other) = pending.pop() {
            if other == job {
                return true;
            }
            if seen.insert(other) {
                pending.extend(&self.edges[other]);
            }
        }
        false
    }

    pub(super) fn record(&mut self, id: ReqId, supply: &SupplyRef) {
        if let Some(job) = self.inputs.get(&id)
            && self.edges.contains_key(supply)
        {
            self.edges
                .entry(job.clone())
                .or_default()
                .insert(supply.clone());
        }
    }
}

/// Group of lots that an earlier plan formed and that has a real order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct RealGroup {
    pub(super) first_day: NaiveDate,
    /// Day after the last need. No limit for period order quantity.
    pub(super) end: Option<NaiveDate>,
    /// First day whose needs do not belong to the orders of the group.
    pub(super) served_until: NaiveDate,
}

/// Nominal timing and unassigned quantity before dependency propagation.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SupplyBalance<'a> {
    /// Empty for planned lots, which sort by their ID after existing receipts.
    pub(super) durable_key: &'a str,
    /// Original receipt for action targeting and the fixed date of uncertain supply.
    pub(super) receipt: Option<&'a SupplyOccurrence>,
    pub(super) remaining_qty: Decimal,
    /// Date from which the supply covers needs. On-hand inventory has no date.
    ///
    /// An order that comes later than planned keeps its place, so MRP plans no
    /// second order for its need.
    pub(super) netting_date: Option<NaiveDate>,
    /// Date on which a receipt is really expected, if it is not the netting date.
    pub(super) later_date: Option<NaiveDate>,
    /// Only free stock from an expiring lot has a last usable day.
    pub(super) last_usable_date: Option<NaiveDate>,
    /// True for blocked inventory and receipts whose date cannot be used.
    pub(super) uncertain: bool,
    /// Group of a new lot or of a real order with a history.
    pub(super) place: Option<Place>,
    /// Whether the order comes before its plan date and earlier than planned.
    pub(super) ahead: bool,
    /// Units that are already in stock, but only count from their plan date on.
    pub(super) early: bool,
}

// Within a netting date, expiring stock precedes the aggregate and existing
// receipts precede planned orders. SupplyRef breaks equal expiry ties by lot ID.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum QueueOrder {
    Expiring(NaiveDate),
    Existing,
    Planned,
}

impl SupplyBalance<'_> {
    /// Whether this is a safety stock refill of this day or a later one.
    pub(super) fn is_refill(&self, day: NaiveDate) -> bool {
        self.place.is_some_and(|place| {
            place.trigger_type == TriggerType::SafetyStockRefill && place.first_day >= day
        })
    }

    /// Returns the nominal date on which the units are usable.
    pub(super) fn expected_date(&self) -> Option<NaiveDate> {
        self.later_date.or(self.netting_date)
    }

    fn queue_key<'a>(
        &'a self,
        key: &'a SupplyRef,
    ) -> (
        Option<NaiveDate>,
        QueueOrder,
        Option<NaiveDate>,
        &'a str,
        &'a SupplyRef,
    ) {
        let order = match self.last_usable_date {
            Some(date) => QueueOrder::Expiring(date),
            None if matches!(key, SupplyRef::Planned(_)) => QueueOrder::Planned,
            None => QueueOrder::Existing,
        };
        // Of two late orders with one first date, the first one to arrive comes first.
        let late = self.later_date.filter(|_| self.place.is_none());
        (self.netting_date, order, late, self.durable_key, key)
    }
}

impl<'a> PoolState<'a> {
    // Planned lots in the ordinary queue can arrive after retained receipts.
    // Merge by date for both POQ passes, taking ordinary supply first on ties.
    pub(super) fn lookahead(
        &self,
        with_capacity: bool,
    ) -> impl Iterator<Item = (&SupplyRef, &SupplyBalance<'a>)> + Clone {
        let balance = |key| (key, &self.supplies[key]);
        let mut ordinary = self.queue.iter().map(balance).peekable();
        let mut distant = self.beyond_horizon.iter().map(balance).peekable();
        std::iter::from_fn(move || {
            if with_capacity
                && let Some((_, next)) = distant.peek()
                && ordinary
                    .peek()
                    .is_none_or(|(_, s)| next.netting_date < s.netting_date)
            {
                distant.next()
            } else {
                ordinary.next()
            }
        })
    }

    // Only a pass that skipped older receipts can leave empty lots in the queue.
    pub(super) fn remove_spent_lots(&mut self, cursor: usize) {
        if cursor > 0 {
            self.queue
                .retain(|key| !self.supplies[key].remaining_qty.is_zero());
        }
    }

    pub(super) fn distant_floor_supply(
        &self,
    ) -> impl Iterator<Item = (&SupplyRef, &SupplyBalance<'a>)> {
        self.beyond_horizon
            .iter()
            .map(|key| (key, &self.supplies[key]))
            .take_while(|(_, balance)| {
                balance.netting_date <= self.running_cutoff.max(self.refill_receipt_date)
            })
    }

    /// Sorts the needs by date. The lots are there only with capacity.
    pub(super) fn sort_demands(&mut self, lots: Option<&[LotPlan]>) {
        self.demands.sort_unstable_by(|a, b| {
            (a.need_date, a.priority)
                .cmp(&(b.need_date, b.priority))
                .then_with(|| match lots {
                    Some(lots) => a.compare_parents(b, lots),
                    None => a.key.compare(&b.key),
                })
                .then_with(|| a.ties().cmp(&b.ties()))
        });
    }

    /// Restores the order of both queues after a second assignment.
    pub(super) fn sort_queue(&mut self, horizon: NaiveDate) {
        for key in self.returned.drain(..) {
            let balance = &self.supplies[&key];
            if balance.receipt.is_some() && balance.netting_date > Some(horizon) {
                self.beyond_horizon.push_back(key);
            } else {
                self.queue.push_back(key);
            }
        }
        let supplies = &self.supplies;
        for queue in [&mut self.queue, &mut self.beyond_horizon] {
            queue.make_contiguous().sort_unstable_by(|a, b| {
                let (left, right) = (&supplies[a], &supplies[b]);
                left.queue_key(a).cmp(&right.queue_key(b))
            });
        }
    }

    /// Returns the first day and the end of the group with real orders on this day.
    pub(super) fn real_group(&self, day: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
        let group = self.group_on(day)?;
        Some((group.first_day, group.served_until))
    }

    /// Returns the day before which a new shortage group must end.
    pub(super) fn group_limit(&self, day: NaiveDate) -> Option<NaiveDate> {
        self.group_on(day)?.end
    }

    fn group_on(&self, day: NaiveDate) -> Option<&RealGroup> {
        self.groups
            .iter()
            .rev()
            .find(|group| group.first_day <= day && day < group.served_until)
    }

    /// Returns the lowest free number of a group.
    ///
    /// Lots of one group can become real one by one. The others then keep their places.
    pub(super) fn next_number(&mut self, first_day: NaiveDate, trigger: TriggerType) -> u32 {
        let taken = self.numbers.entry((first_day, trigger)).or_default();
        let gap = (1..)
            .zip(taken.iter())
            .find(|(number, used)| number != *used);
        let number = gap.map_or_else(
            || taken.last().map_or(1, |last| last + 1),
            |(number, _)| number,
        );
        taken.insert(number);
        number
    }

    fn index_supplies(&mut self, snapshot: &PlanningSnapshot) {
        let mut eligible = Vec::new();
        for (key, balance) in &self.supplies {
            if matches!(key, SupplyRef::HardInventory { .. }) {
                continue;
            }
            if balance.uncertain {
                self.uncertain.push(key.clone());
            } else if balance.remaining_qty > Decimal::ZERO {
                eligible.push(balance.queue_key(key));
            }
        }
        eligible.sort_unstable();
        for (date, .., key) in eligible {
            if date <= Some(snapshot.calc_horizon_date) {
                self.queue.push_back(key.clone());
            } else if self.supplies[key].receipt.is_some_and(|r| {
                r.dependent_order()
                    .is_none_or(|order| snapshot.retained_orders.contains(&order))
            }) {
                self.beyond_horizon.push_back(key.clone());
            }
        }
    }

    /// Retain the lot balance and make any surplus available in chronological order.
    pub(super) fn add_lot(
        &mut self,
        key: SupplyRef,
        balance: SupplyBalance<'a>,
    ) -> Result<(), PlanError> {
        // New lots always enter the ordinary queue.
        if balance.remaining_qty > Decimal::ZERO {
            let position = balance.queue_key(&key);
            let index = self
                .queue
                .partition_point(|other| self.supplies[other].queue_key(other) < position);
            self.queue.insert(index, key.clone());
        }
        let previous = self.supplies.insert(key, balance);
        if previous.is_some() {
            return Err(error::internal_invariant(
                "each planned order must have a unique supply key",
            ));
        }
        Ok(())
    }
}

/// Returns the output of the open production order that has this need.
pub(super) fn output_of_user(row: &Requirement) -> Option<SupplyRef> {
    let (supply_type, id) = match row.enables_supply.as_ref()? {
        EnabledSupply::WorkOrder(id) => (SupplyType::WorkOrder, id),
        EnabledSupply::FirmPlannedOrder(id) => (SupplyType::FirmPlannedOrder, id),
        // A transfer takes its goods at another site.
        EnabledSupply::TransferAwaitingDispatch(_) | EnabledSupply::PlannedOrder(_) => return None,
    };
    let id = id.clone();
    Some(SupplyRef::External { supply_type, id })
}

/// Returns the physical receipt date that counts, before goods processing.
pub(crate) fn physical_date(receipt: &SupplyOccurrence) -> Option<NaiveDate> {
    receipt.revised_eta_date.or(receipt.fixed_receipt_date)
}

/// Whether an open order is past its receipt date.
///
/// MRP expects its units on Day 0, so its need does not get a second order.
pub(crate) fn is_overdue(receipt: &SupplyOccurrence, snapshot_date: NaiveDate) -> bool {
    physical_date(receipt).is_some_and(|date| date < snapshot_date)
}

/// Returns the nominal usable date of a receipt. `None` marks an uncertain receipt.
pub(crate) fn receipt_timing(
    receipt: &SupplyOccurrence,
    snapshot_date: NaiveDate,
    calendars: &CalendarIndex<'_>,
) -> Result<Option<NaiveDate>, PlanError> {
    let changed = if is_overdue(receipt, snapshot_date) {
        Some(snapshot_date)
    } else {
        receipt.revised_eta_date
    };
    let Some(date) = changed else {
        return Ok(receipt.available_date);
    };
    let site = calendars.site(&receipt.node.site_location_id)?;
    add_gr_days(&site, date, receipt.gr_processing_days).map(Some)
}

fn receipt_balance<'a>(
    receipt: &'a SupplyOccurrence,
    past: Option<&PastOrder>,
    snapshot_date: NaiveDate,
    calendars: &CalendarIndex<'_>,
) -> Result<SupplyBalance<'a>, PlanError> {
    let expected = receipt_timing(receipt, snapshot_date, calendars)?;
    let mut netting_date = expected;
    // An overdue order keeps its old date, so it stays before other supplies.
    let overdue = physical_date(receipt).filter(|date| *date < snapshot_date);
    let first = receipt.wanted_date.or(overdue);
    if let Some(order) = past {
        netting_date = expected.map(|_| order.origin.plan_date);
    } else if let (Some(wanted), Some(expected)) = (first, expected) {
        let site = calendars.site(&receipt.node.site_location_id)?;
        let wanted = add_gr_days(&site, wanted, receipt.gr_processing_days)?;
        netting_date = Some(wanted.min(expected));
    }
    let ahead = past.is_some_and(|order| {
        let planned = order.origin.available_date;
        let planned = planned.map_or(order.origin.plan_date, |date| {
            date.min(order.origin.plan_date)
        });
        expected.is_some_and(|date| date < planned)
    });
    Ok(SupplyBalance {
        durable_key: &receipt.durable_key,
        receipt: Some(receipt),
        remaining_qty: receipt.remaining_qty,
        netting_date,
        later_date: expected.filter(|_| expected != netting_date),
        last_usable_date: None,
        uncertain: expected.is_none(),
        place: past.map(early::place),
        ahead,
        early: false,
    })
}

/// Returns the pool only when its site is in the graph's subsidiary scope.
pub(super) fn pool_mut<'a, 's>(
    pending: &'a mut PendingNodes<'s>,
    key: &PoolNodeKey,
) -> Option<&'a mut PoolState<'s>> {
    let pools = pending.get_mut(&NodeKey {
        item_id: key.item_id.clone(),
        site_location_id: key.site_location_id.clone(),
    })?;
    Some(pools.entry(key.demand_pool_id.clone()).or_default())
}

/// Groups validated inputs by item, site and pool before graph traversal.
pub(super) fn group<'a>(
    snapshot: &'a PlanningSnapshot,
    graph: &SourcingGraph,
    calendars: &CalendarIndex<'_>,
) -> Result<(PendingNodes<'a>, BTreeSet<EnabledSupply>), PlanError> {
    let mut pending = graph
        .order
        .iter()
        .cloned()
        .map(|node| (node, BTreeMap::new()))
        .collect();
    // Combine small fractions before a large balance can exhaust decimal precision.
    let mut opening: Vec<_> = snapshot.opening_stock.iter().collect();
    opening.sort_unstable_by_key(|stock| (&stock.node, stock.free_qty));
    for stock in opening {
        let Some(pool) = pool_mut(&mut pending, &stock.node) else {
            continue;
        };
        if stock.free_qty > Decimal::ZERO {
            let key = SupplyRef::AggregatedInventory(stock.node.clone());
            let free = pool.supplies.entry(key).or_default();
            free.remaining_qty = qty::checked_add(free.remaining_qty, stock.free_qty)?;
        }
        for (id, &remaining_qty) in &stock.hard_inventory {
            pool.supplies.insert(
                SupplyRef::HardInventory {
                    inventory_id: id.clone(),
                },
                SupplyBalance {
                    remaining_qty,
                    ..Default::default()
                },
            );
        }
    }
    for (node, lot_id, lot) in snapshot.expiring_stock() {
        let Some(pool) = pool_mut(&mut pending, node) else {
            continue;
        };
        let key = SupplyRef::LotInventory {
            node: node.clone(),
            lot_id: lot_id.clone(),
        };
        let balance = pool.supplies.entry(key).or_default();
        balance.last_usable_date = Some(lot.last_usable_date);
        balance.remaining_qty = qty::checked_add(balance.remaining_qty, lot.free_qty)?;
    }
    for blocked in &snapshot.blocked_inventory {
        if let Some(pool) = pool_mut(&mut pending, &blocked.node) {
            pool.supplies.insert(
                SupplyRef::HardInventory {
                    inventory_id: blocked.inventory_id.clone(),
                },
                SupplyBalance {
                    durable_key: "",
                    receipt: None,
                    remaining_qty: blocked.quantity,
                    netting_date: None,
                    later_date: None,
                    last_usable_date: None,
                    uncertain: true,
                    place: None,
                    ahead: false,
                    early: false,
                },
            );
        }
    }
    let history = snapshot
        .netting
        .present()
        .then(|| early::History::new(snapshot));
    // Evaluate ETA arithmetic in key order so calendar errors are stable too.
    let mut receipts: Vec<_> = snapshot.supplies.iter().collect();
    receipts.sort_unstable_by_key(|r| (&r.durable_key, r.supply_type, &r.id));
    for receipt in receipts {
        if let Some(pool) = pool_mut(&mut pending, &receipt.node) {
            let key = SupplyRef::External {
                supply_type: receipt.supply_type,
                id: receipt.id.clone(),
            };
            let past = history.as_ref().and_then(|h| h.order(&key));
            let balance = receipt_balance(receipt, past, snapshot.snapshot_date, calendars)?;
            pool.supplies.insert(key, balance);
        }
    }

    let demands: BTreeMap<_, _> = snapshot.demands.iter().map(|d| (&d.demand, d)).collect();
    let mut roots = Vec::new();
    let mut upstream = BTreeMap::<_, Vec<_>>::new();
    for allocation in &snapshot.hard_allocations {
        // Validation guarantees both endpoints belong to the same pool.
        let demand = demands[&allocation.demand];
        if let Some(pool) = pool_mut(&mut pending, &demand.node) {
            pool.allocations.push(allocation);
            let SupplyRef::External { supply_type, id } = &allocation.supply else {
                continue;
            };
            let supplier = match supply_type {
                SupplyType::WorkOrder => EnabledSupply::WorkOrder(id.clone()),
                SupplyType::TransferAwaitingDispatch => {
                    EnabledSupply::TransferAwaitingDispatch(id.clone())
                }
                _ => continue,
            };
            if demand.need_date <= snapshot.calc_horizon_date {
                roots.push(supplier);
            } else if let Some(parent) = &demand.enables_supply {
                upstream.entry(parent).or_default().push(supplier);
            }
        }
    }
    for demand in demands.values() {
        if matches!(demand.demand, DemandRef::Forecast(_))
            && demand.node.demand_pool_id != snapshot.common_pool_id
        {
            continue;
        }
        if let Some(pool) = pool_mut(&mut pending, &demand.node) {
            pool.demands.push(history.as_ref().map_or_else(
                || PendingDemand::from((*demand).clone()),
                |h| h.demand(demand),
            ));
        }
    }
    if let Some(history) = history {
        history.add_early_goods(&mut pending)?;
    }
    for pool in pending.values_mut().flat_map(|pools| pools.values_mut()) {
        // A split hard claim can connect several receipts to one job. Its peg
        // order also determines which dependency propagation visits first.
        pool.allocations.sort_unstable_by_key(|a| {
            (
                &demands[&a.demand].durable_key,
                pool.supplies[&a.supply].durable_key,
                &a.allocation_line_id,
                &a.supply,
                &a.demand,
                a.open_qty,
            )
        });
        pool.index_supplies(snapshot);
    }
    // A future allocation continues a chain but cannot start one. Visit
    // each order once, even for shared inputs and dependency cycles.
    // Existing job inputs need not follow the current sourcing graph. Mark
    // their chains before visiting any pool, even if the component sorts first.
    let mut retained = snapshot.retained_orders.clone();
    while let Some(order) = roots.pop() {
        if let Some(suppliers) = upstream.remove(&order) {
            roots.extend(suppliers);
        }
        retained.insert(order);
    }
    Ok((pending, retained))
}

/// Gives a new lot the priority of a need that it covers.
///
/// The first need sets it. A regular need goes before the refill of the safety stock.
pub(super) fn raise_lot(
    lots: &mut BTreeMap<PlannedOrderId, Priority>,
    lot: PlannedOrderId,
    priority: Priority,
) {
    let own = lots.entry(lot).or_insert(priority);
    if own.1 == DemandRank::SafetyStockRefill && priority.1 == DemandRank::Regular {
        *own = priority;
    }
}
