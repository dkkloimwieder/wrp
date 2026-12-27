//! What each order and each sale of a trial waited for.
//!
//! The main loop writes these records. They change no decision and no result.
//!
//! Units in stock have no origin in [World]. So the records keep the usable stock of each
//! node as layers, one for each order that brought units. MRP gives the stock to the needs
//! in the order of their rank. In the same order, the needs own the oldest units. The newest
//! layer that a need takes is the order that it waited for.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{ExtKey, OrderType, PlannedOrderId, PoolNodeKey, ReqId};
use rust_decimal::Decimal;
use sched_core::{SchedTime, TimeInterval};

use crate::SimError;
use crate::assign::Need;
use crate::ids::{JobId, NeedKey, PurchaseId, SaleId, SupplyKey, TransferId};
use crate::stock::{add, subtract};
use crate::world::{ProcessingLot, World};

/// Units that came last for an operation, a transfer or a sale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Goods {
    /// Item, site and pool of the units.
    pub node: Arc<PoolNodeKey>,
    /// Order that brought them. Absent for the stock of the start.
    pub order: Option<SupplyKey>,
    /// Time at which the units became usable.
    pub usable_at: SchedTime,
    // Decides between two orders of one second.
    days_late: i64,
}

/// The condition that became true last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    /// The last missing part was not usable.
    Part,
    /// The operation before it was not finished, with its move, wait and queue time.
    PreviousOperation,
    /// Ready work waited for its station or for its planned start.
    Station,
    /// No plan allowed the start before.
    ReleaseDate,
}

/// The start of an operation and the times at which its conditions became true.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationRecord {
    /// Position in the route.
    pub operation: usize,
    /// Station, absent for an operation without work.
    pub station: Option<sched_core::ExtKey>,
    /// End of the operation before it with its passive times. Absent for the first one.
    pub previous_at: Option<SchedTime>,
    /// The last parts that it took. Absent if it took none.
    pub part: Option<Goods>,
    /// First time at which a plan allowed the start.
    pub released_at: SchedTime,
    /// First time at which an empty and open station could begin the ready work.
    pub open_at: SchedTime,
    /// Start of the work. The station was free and open for it from here on.
    pub started_at: SchedTime,
    /// End without random events from the same start.
    pub normal_end_at: SchedTime,
    /// End with the random times, but without a stop.
    pub end_without_stop_at: SchedTime,
    /// Real end, absent if it is after the run.
    pub ended_at: Option<SchedTime>,
    /// Units that the operation worked on.
    pub units: Decimal,
    /// Seconds of run without random events.
    pub normal_s: u64,
    /// Real seconds of setup.
    pub setup_s: u64,
}

impl OperationRecord {
    /// Returns the condition that became true last.
    ///
    /// For equal times the order is part, previous operation, station, release date.
    #[must_use]
    pub fn reason(&self) -> WaitReason {
        if self.started_at > self.open_at {
            WaitReason::Station
        } else {
            self.ready_reason()
        }
    }

    /// Returns why the work was not ready before, without the wait for its station.
    #[must_use]
    pub fn ready_reason(&self) -> WaitReason {
        let part = self.part.as_ref().map(|part| part.usable_at);
        if part.is_some() && part >= self.previous_at.max(Some(self.released_at)) {
            WaitReason::Part
        } else if self.previous_at >= Some(self.released_at) {
            WaitReason::PreviousOperation
        } else {
            WaitReason::ReleaseDate
        }
    }
}

/// A job, also one from before the start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRecord {
    /// Item, site and pool that get the units.
    pub node: Arc<PoolNodeKey>,
    /// Source, which gives the work centers of the operations.
    pub item_source_id: ExtKey,
    /// BOM revision, which gives the route.
    pub bom_revision_id: ExtKey,
    /// Days by which missing hours delayed the planned lot, and their work center.
    pub capacity_delay: Option<(u32, ExtKey)>,
    /// First time at which a plan allowed the start.
    pub released_at: SchedTime,
    /// Operations that started in the run, in route order.
    pub operations: Vec<OperationRecord>,
}

/// A purchase, also one from before the start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurchaseRecord {
    /// Item, site and pool that get the goods.
    pub node: Arc<PoolNodeKey>,
    /// Vendor, if known.
    pub vendor_id: Option<ExtKey>,
    /// Date of the order, if known.
    pub ordered_on: Option<NaiveDate>,
    /// First promised date, which never changes.
    pub promised_on: NaiveDate,
    /// Real arrival. It can be after the run.
    pub arrives_on: NaiveDate,
}

/// A transfer that left its origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRecord {
    /// Item, site and pool that get the goods.
    pub node: Arc<PoolNodeKey>,
    /// Site that sent the goods.
    pub origin_site_location_id: ExtKey,
    /// Planned departure of the order, which never changes. Absent for a transfer from before the start.
    pub planned_at: Option<SchedTime>,
    /// Days of the trip. Absent for a transfer from before the start.
    pub transit_days: Option<u32>,
    /// The last goods that it took. Absent for a transfer from before the start.
    pub goods: Option<Goods>,
    /// Departure.
    pub departed_at: SchedTime,
    /// First promised arrival, which never changes.
    pub promised_at: SchedTime,
    /// Real arrival. It can be after the run.
    pub arrives_at: SchedTime,
}

/// Work that still waits at the end of a trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Waiting {
    /// The next operation of a job.
    Job(JobId),
    /// The first operation of a planned work order, which is a job only from its start on.
    Lot(PlannedOrderId),
    /// A transfer that did not leave.
    Transfer(TransferId),
    /// A sale that is due.
    Sale(SaleId),
}

/// What open work waits for now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenWait {
    /// The condition that is not true.
    pub reason: WaitReason,
    /// The missing part.
    pub part: Option<Arc<PoolNodeKey>>,
    /// The order that should bring its last units. Absent if no order does.
    pub order: Option<SupplyKey>,
    /// Start of the wait. All other conditions are true from here on.
    pub since: SchedTime,
    /// Scheduled station of the next operation, with the position of the operation.
    pub station: Option<(sched_core::ExtKey, usize)>,
}

/// Usable units of one order.
#[derive(Debug, Clone, Copy)]
struct Layer {
    order: Option<SupplyKey>,
    usable_at: SchedTime,
    days_late: i64,
    units: Decimal,
}

/// The needs of each node by rank.
///
/// Nothing reads the nodes in order, and a hash map is faster to build.
type Ranks = HashMap<Arc<PoolNodeKey>, Vec<(ReqId, NeedKey)>>;

/// The records of one trial.
#[derive(Debug, Clone, Default)]
pub struct Waits {
    /// Jobs by number.
    pub jobs: BTreeMap<JobId, JobRecord>,
    /// Purchases by number.
    pub purchases: BTreeMap<PurchaseId, PurchaseRecord>,
    /// Transfers that left, by number.
    pub transfers: BTreeMap<TransferId, TransferRecord>,
    /// The last goods of each shipped sale.
    pub sales: BTreeMap<SaleId, Goods>,
    /// Work that waits at the end.
    pub open: BTreeMap<Waiting, OpenWait>,
    /// Source of each planned work order in [Self::open].
    pub lots: BTreeMap<PlannedOrderId, ExtKey>,
    /// Stops of the stations until the end of each repair.
    pub stops: Vec<(sched_core::ExtKey, TimeInterval)>,
    // Oldest units first.
    layers: BTreeMap<Arc<PoolNodeKey>, Vec<Layer>>,
    // Needs of the present plan by rank. Built when the first need of a plan asks for its place.
    ranks: Option<Ranks>,
    // First time at which each planned work order could start, if it is before the next schedule.
    allowed: BTreeMap<PlannedOrderId, (Arc<PoolNodeKey>, SchedTime)>,
    // The same times of the plan before, the earliest last.
    overdue: BTreeMap<Arc<PoolNodeKey>, Vec<SchedTime>>,
}

impl Waits {
    /// Starts with the orders and the stock of the world.
    pub(crate) fn new(world: &World) -> Self {
        let stock = world.stock().iter();
        let stock = stock.filter(|(_, balance)| !balance.usable().is_zero());
        let layers = stock.map(|(node, balance)| {
            let layer = Layer {
                order: None,
                usable_at: SchedTime(0),
                days_late: 0,
                units: balance.usable(),
            };
            (Arc::new(node.clone()), vec![layer])
        });
        let mut waits = Self {
            layers: layers.collect(),
            ..Self::default()
        };
        for id in world.jobs().keys() {
            waits.add_job(world, *id, SchedTime(0), None);
        }
        waits
    }

    /// Adds a job that can start from this time on.
    pub(crate) fn add_job(
        &mut self,
        world: &World,
        id: JobId,
        released_at: SchedTime,
        capacity_delay: Option<(u32, ExtKey)>,
    ) {
        let job = &world.jobs()[&id];
        let record = JobRecord {
            node: job.node.clone(),
            item_source_id: job.item_source_id.clone(),
            bom_revision_id: job.bom_revision_id.clone(),
            capacity_delay,
            released_at,
            operations: Vec::new(),
        };
        self.jobs.insert(id, record);
        self.rename(
            (0..job.lines.len()).map(|line| NeedKey::JobLine(id, line)),
            world,
        );
    }

    /// Learns the new keys of needs whose order became real.
    pub(crate) fn rename(&mut self, keys: impl Iterator<Item = NeedKey>, world: &World) {
        let Some(ranks) = &mut self.ranks else { return };
        for key in keys {
            let need = world.assignments().need(key);
            if let Some(need) = need
                && let Some(rows) = ranks.get_mut(need.node())
                && let Ok(place) = rows.binary_search_by_key(&need.rank(), |row| row.0)
            {
                rows[place].1 = key;
            }
        }
    }

    /// Forgets the ranks and the lots of the last plan.
    pub(crate) fn planned(&mut self) {
        self.ranks = None;
        self.overdue.clear();
        for (node, at) in std::mem::take(&mut self.allowed).into_values() {
            self.overdue.entry(node).or_default().push(at);
        }
        for times in self.overdue.values_mut() {
            times.sort_unstable_by(|a, b| b.cmp(a));
        }
    }

    /// Keeps since when each planned work order can start.
    ///
    /// Each plan makes new lots. The first lot of an item that can start at once is the one
    /// that waited longest in the plan before.
    pub(crate) fn scheduled(
        &mut self,
        world: &World,
        earliest_starts: &BTreeMap<PlannedOrderId, SchedTime>,
        now: SchedTime,
        until: SchedTime,
    ) {
        let lots = world.lots().values();
        for lot in lots.filter(|lot| lot.order_type == OrderType::Work) {
            let mut at = earliest_starts.get(&lot.id).map_or(now, |at| *at.max(&now));
            if at >= until || self.allowed.contains_key(&lot.id) {
                continue;
            }
            if at == now
                && let Some(before) = self.overdue.get_mut(&lot.node).and_then(Vec::pop)
            {
                at = before;
            }
            self.allowed.insert(lot.id, (lot.node.clone(), at));
        }
    }

    /// Keeps the time of the plan before for a lot that becomes real ahead of its schedule.
    ///
    /// The rule is the one of [Self::scheduled].
    pub(crate) fn keep_time(&mut self, lot: PlannedOrderId, node: &Arc<PoolNodeKey>) {
        if let Some(at) = self.overdue.get_mut(node).and_then(Vec::pop) {
            self.allowed.insert(lot, (node.clone(), at));
        }
    }

    /// Returns since when a planned work order can start, if it is before the next schedule.
    pub(crate) fn allowed_since(&self, lot: PlannedOrderId) -> Option<SchedTime> {
        self.allowed.get(&lot).map(|(_, at)| *at)
    }

    /// Returns since when a planned work order could start, and forgets the order.
    pub(crate) fn release(&mut self, lot: PlannedOrderId, now: SchedTime) -> SchedTime {
        let known = self.allowed.remove(&lot);
        known.map_or(now, |(_, at)| at.min(now))
    }

    /// Adds units that became usable.
    pub(crate) fn arrived(&mut self, supply: SupplyKey, lot: &ProcessingLot, now: SchedTime) {
        let days_late = match supply {
            SupplyKey::Purchase(id) => self.purchases.get(&id).map(|row| {
                let late = row.arrives_on.signed_duration_since(row.promised_on);
                late.num_days()
            }),
            SupplyKey::Transfer(id) => self.transfers.get(&id).map(|row| {
                // Only the order of two values counts.
                (row.arrives_at.0 - row.promised_at.0) / 86_400
            }),
            SupplyKey::Job(_) | SupplyKey::Planned(_) => None,
        };
        let layers = self.layers.entry(lot.node.clone()).or_default();
        layers.push(Layer {
            order: Some(supply),
            usable_at: now,
            days_late: days_late.unwrap_or(0),
            units: lot.quantity,
        });
    }

    /// Takes the units of some needs and returns those that came last.
    ///
    /// Call it before the world takes the same units.
    pub(crate) fn take(
        &mut self,
        world: &World,
        needs: &[(NeedKey, Decimal)],
    ) -> Result<Option<Goods>, SimError> {
        let mut last: Option<Goods> = None;
        for (key, quantity) in needs {
            let Some(need) = world.assignments().need(*key) else {
                continue;
            };
            let goods = self.take_one(world, need, *quantity)?;
            let newer =
                |a: &Goods, b: &Goods| (a.usable_at, a.days_late) > (b.usable_at, b.days_late);
            if let Some(goods) = goods
                && last.as_ref().is_none_or(|last| newer(&goods, last))
            {
                last = Some(goods);
            }
        }
        Ok(last)
    }

    /// Returns the units of some needs that came last, without taking them.
    pub(crate) fn newest(
        &self,
        world: &World,
        needs: &[(NeedKey, Decimal)],
    ) -> Result<Option<Goods>, SimError> {
        let nodes = needs.iter().filter_map(|(key, _)| {
            let node = world.assignments().need(*key)?.shared_node();
            let layers = self.layers.get(&node)?.clone();
            Some((node, layers))
        });
        let mut copy = Self {
            layers: nodes.collect(),
            ..Self::default()
        };
        copy.take(world, needs)
    }

    fn take_one(
        &mut self,
        world: &World,
        need: &Need,
        quantity: Decimal,
    ) -> Result<Option<Goods>, SimError> {
        let node = need.shared_node();
        let several = self.layers.get(&node).is_some_and(|rows| rows.len() > 1);
        let older = if several {
            self.older_units(world, need, quantity)?
        } else {
            Decimal::ZERO
        };
        let Some(layers) = self.layers.get_mut(&node) else {
            return Ok(None);
        };
        let all = layers
            .iter()
            .try_fold(Decimal::ZERO, |sum, row| add(sum, row.units))?;
        // Two parts of one job can take units of one node.
        let mut skip = older.min(subtract(all, quantity)?).max(Decimal::ZERO);
        let mut rest = quantity;
        let mut last: Option<Layer> = None;
        for layer in layers.iter_mut() {
            let kept = skip.min(layer.units);
            skip = subtract(skip, kept)?;
            let units = rest.min(subtract(layer.units, kept)?);
            if units.is_zero() {
                continue;
            }
            layer.units = subtract(layer.units, units)?;
            rest = subtract(rest, units)?;
            let time = (layer.usable_at, layer.days_late);
            if last.is_none_or(|last| time > (last.usable_at, last.days_late)) {
                last = Some(*layer);
            }
        }
        layers.retain(|layer| !layer.units.is_zero());
        Ok(last.map(|layer| Goods {
            node,
            order: layer.order,
            usable_at: layer.usable_at,
            days_late: layer.days_late,
        }))
    }

    // Units of the same node that belong to others and are older. A need that takes free
    // units takes them after all reserved ones.
    fn older_units(
        &mut self,
        world: &World,
        need: &Need,
        quantity: Decimal,
    ) -> Result<Decimal, SimError> {
        let assignments = world.assignments();
        if quantity > need.reserved() {
            let reserved = world.stock().balance(need.node()).reserved();
            return subtract(reserved, need.reserved());
        }
        let ranks = self.ranks.get_or_insert_with(|| {
            let mut ranks = Ranks::new();
            for (key, need) in assignments.needs() {
                let rows = ranks.entry(need.shared_node()).or_default();
                rows.push((need.rank(), key));
            }
            for rows in ranks.values_mut() {
                rows.sort_unstable();
            }
            ranks
        });
        let rows = ranks.get(need.node()).into_iter().flatten();
        rows.take_while(|(rank, _)| *rank < need.rank())
            .filter_map(|(_, key)| assignments.need(*key))
            .try_fold(Decimal::ZERO, |sum, other| add(sum, other.reserved()))
    }

    /// Checks that the layers have exactly the usable stock.
    ///
    /// # Panics
    ///
    /// Panics at the first difference, because it shows a program error.
    pub(crate) fn check(&self, world: &World) {
        for (node, balance) in world.stock().iter() {
            let layers = self.layers.get(node).into_iter().flatten();
            let units: Decimal = layers.map(|row| row.units).sum();
            assert_eq!(
                units,
                balance.usable(),
                "the orders behind the stock of {node:?} do not match it"
            );
        }
    }
}

/// Returns the part of some open needs that comes last, and the order that brings it.
///
/// Absent means that all units are there.
pub(crate) fn missing_part(
    world: &World,
    needs: &[(NeedKey, Decimal)],
) -> Option<(Arc<PoolNodeKey>, Option<SupplyKey>)> {
    let missing = needs.iter().filter_map(|(key, quantity)| {
        let need = world.assignments().need(*key)?;
        let free = world.stock().balance(need.node()).free();
        if *quantity <= need.reserved() + free {
            return None;
        }
        // Units that nobody brings, or an order without a date, come last.
        let claims = world.assignments().claims_of(*key);
        let last = claims
            .map(|(supply, claim)| (claim.ready.is_none(), claim.ready, supply))
            .max();
        let nobody = world.assignments().uncovered(*key).ok()? > free;
        let order = last.map(|(_, _, supply)| supply).filter(|_| !nobody);
        let ready = last.and_then(|(_, ready, _)| ready).filter(|_| !nobody);
        Some(((ready.is_none(), ready), need.shared_node(), order))
    });
    // The first part wins if two come on one day.
    let last = missing.reduce(|a, b| if b.0 > a.0 { b } else { a });
    last.map(|(_, node, order)| (node, order))
}
