//! Positions of the work, stations and parts of one schedule.
//!
//! Positions are much faster than text keys. Work has one position for each operation
//! and then one for each transfer, in the order of the result.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use super::{Center, ExplainContext, Holder, Part, Reason};
use crate::material::{PartItem, Supply};
use crate::transfer::{self, Trip};
use crate::validate::{Validated, node_sort_key};
use crate::{
    EdgeLag, ExceptionType, ExtKey, LoadBucketDef, LoadTarget, MaterialConstraintMode,
    MaterialStatus, NodeKey, ResourceBooking, ResourceSelector, SchedOperation, SchedOrder,
    SchedTime, SchedTransfer, SchedulingResult, SchedulingSnapshot, SiteWorkingDay, TimeInterval,
    crp, duration, intervals,
};

/// A dependency on earlier work.
#[derive(Debug, Clone, Copy)]
pub(super) struct Edge<'a> {
    /// Position of the work that must end first.
    pub(super) from: usize,
    lag: &'a EdgeLag,
    days: &'a [SiteWorkingDay],
}

/// One operation with its order and its place.
#[derive(Debug)]
pub(super) struct Operation<'a> {
    pub(super) order: usize,
    input: &'a SchedOperation,
    run_s: u64,
    /// Station and position in its queue. None without work or without a place.
    pub(super) place: Option<(usize, usize)>,
    pub(super) bookings: &'a [ResourceBooking],
}

/// One order. Its operations have consecutive positions.
#[derive(Debug)]
pub(super) struct Order<'a> {
    pub(super) input: &'a SchedOrder,
    pub(super) operations: std::ops::Range<usize>,
}

/// One resource with its operations by start.
#[derive(Debug)]
pub(super) struct Station<'a> {
    pub(super) id: &'a ExtKey,
    pub(super) calendar: &'a [TimeInterval],
    pub(super) queue: Vec<usize>,
    /// Positions of the work centers that count it.
    pub(super) centers: Vec<usize>,
}

/// One work center and its stations.
#[derive(Debug)]
pub(super) struct CenterStations {
    pub(super) center: Center,
    pub(super) stations: Vec<usize>,
}

/// One lower limit of a start.
#[derive(Debug, Clone, Copy)]
pub(super) struct Condition {
    pub(super) at: SchedTime,
    pub(super) reason: Reason,
    pub(super) holder: Option<Holder>,
}

/// The finished schedule by position.
#[derive(Debug)]
pub(super) struct Shop<'a> {
    pub(super) snapshot: &'a SchedulingSnapshot,
    view: &'a Validated<'a>,
    pub(super) horizon: SchedTime,
    pub(super) operations: Vec<Operation<'a>>,
    pub(super) transfers: Vec<&'a SchedTransfer>,
    pub(super) orders: Vec<Order<'a>>,
    /// Start and end of all work, or why it has no place.
    pub(super) windows: Vec<Result<(SchedTime, SchedTime), ExceptionType>>,
    /// Positions in the order of placement.
    pub(super) sequence: Vec<usize>,
    /// Place of each position in this order.
    pub(super) rank: Vec<usize>,
    edges: Lists<Edge<'a>>,
    dates: Lists<(Option<usize>, SchedTime)>,
    /// First part without a date for blocked work.
    pub(super) missing_part: BTreeMap<usize, usize>,
    /// First ejected supply for blocked work.
    pub(super) ejected_supply: BTreeMap<usize, usize>,
    pub(super) stations: Vec<Station<'a>>,
    pub(super) centers: Vec<CenterStations>,
    pub(super) parts: Vec<Part>,
    pub(super) ejected: Vec<(&'a str, &'a Supply)>,
    /// Load buckets by start.
    pub(super) buckets: Vec<&'a LoadBucketDef>,
}

/// One list for each position in a single allocation.
#[derive(Debug)]
pub(super) struct Lists<T> {
    first: Vec<usize>,
    items: Vec<T>,
}

impl<T> Lists<T> {
    pub(super) fn collect<I: IntoIterator<Item = T>>(lists: impl Iterator<Item = I>) -> Self {
        let mut result = Self {
            first: vec![0],
            items: Vec::new(),
        };
        for list in lists {
            result.items.extend(list);
            result.first.push(result.items.len());
        }
        result
    }

    pub(super) fn get(&self, index: usize) -> &[T] {
        &self.items[self.first[index]..self.first[index + 1]]
    }
}

impl<'a> Shop<'a> {
    pub(super) fn new(
        snapshot: &'a SchedulingSnapshot,
        view: &'a Validated<'a>,
        result: &'a SchedulingResult,
        sequence: Vec<&'a NodeKey>,
        context: &ExplainContext<'a>,
        makers: &'a BTreeMap<NodeKey, (NodeKey, EdgeLag)>,
    ) -> Self {
        let mut nodes = sequence.clone();
        nodes.sort_by_cached_key(|node| node_sort_key(view, node));
        assert_eq!(
            nodes.len(),
            result.operations.len() + result.transfers.len(),
            "the result misses placed work"
        );
        // Only lookups use this map, so its order does not matter.
        let positions: HashMap<&NodeKey, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, &node)| (node, i))
            .collect();
        let sequence: Vec<_> = sequence.iter().map(|node| positions[node]).collect();
        let mut rank = vec![0; nodes.len()];
        for (index, &node) in sequence.iter().enumerate() {
            rank[node] = index;
        }
        let windows = result
            .operations
            .iter()
            .map(|op| (op.scheduled_start_at, op.scheduled_end_at, op.status_reason));
        let trips = result
            .transfers
            .iter()
            .map(|t| (t.dispatch_at, t.arrival_at, t.status_reason));
        let windows = windows
            .chain(trips)
            .map(|(start, end, reason)| match (start.zip(end), reason) {
                (Some(window), _) => Ok(window),
                (None, Some(reason)) => Err(reason),
                (None, None) => unreachable!("work without a place has a reason"),
            })
            .collect();

        let mut stations = stations(snapshot, view);
        let (operations, orders) = operations_by_order(view, result, &nodes);
        let mut shop = Self {
            snapshot,
            view,
            horizon: snapshot.config.horizon_end_at,
            transfers: nodes[operations.len()..]
                .iter()
                .map(|node| match node {
                    NodeKey::Transfer(id) => view.transfers[id],
                    NodeKey::Operation(_) => unreachable!("transfers follow all operations"),
                })
                .collect(),
            edges: Lists::collect(nodes.iter().map(|&node| {
                view.predecessors[node]
                    .iter()
                    .chain(makers.get(node))
                    .map(|(from, lag)| Edge {
                        from: positions[from],
                        lag,
                        days: crp::days(view, lag),
                    })
            })),
            centers: centers(snapshot, view, &mut stations),
            buckets: view.load_buckets.values().copied().collect(),
            ejected: context
                .ejected
                .iter()
                .map(|(supply, name)| (name.as_str(), supply))
                .collect(),
            operations,
            orders,
            windows,
            sequence,
            rank,
            dates: Lists::collect(std::iter::empty::<Vec<_>>()),
            missing_part: BTreeMap::new(),
            ejected_supply: BTreeMap::new(),
            stations,
            parts: Vec::new(),
        };
        shop.buckets
            .sort_unstable_by_key(|b| (b.start_at, b.end_at));
        shop.ejected.sort_unstable();
        shop.fill_queues();
        shop.add_material(snapshot, &nodes, context);
        shop
    }

    fn fill_queues(&mut self) {
        let by_id: HashMap<&ExtKey, usize> = self
            .stations
            .iter()
            .enumerate()
            .map(|(index, station)| (station.id, index))
            .collect();
        let mut work: Vec<_> = self
            .operations
            .iter()
            .enumerate()
            .filter_map(|(index, op)| {
                let LoadTarget::Resource(id) = &op.bookings.first()?.target else {
                    unreachable!("a finite booking has one resource");
                };
                Some((self.windows[index].ok()?.0, index, by_id[id]))
            })
            .collect();
        work.sort_unstable();
        for (_, index, station) in work {
            let queue = &mut self.stations[station].queue;
            self.operations[index].place = Some((station, queue.len()));
            queue.push(index);
        }
    }

    fn add_material(
        &mut self,
        snapshot: &SchedulingSnapshot,
        nodes: &[&NodeKey],
        context: &ExplainContext<'a>,
    ) {
        let material = snapshot.config.material_mode == MaterialConstraintMode::On;
        // The first use orders equal item numbers of two sites without an identifier.
        let mut first_use = BTreeMap::<(&Arc<PartItem>, &ExtKey), usize>::new();
        let mut needs = Vec::with_capacity(nodes.len());
        for (index, node) in nodes.iter().enumerate() {
            let needed = context.parts.get(node).filter(|_| material);
            let site = self.site(index);
            for item in needed.into_iter().flat_map(|parts| parts.keys()) {
                first_use.entry((item, site)).or_insert(index);
            }
            needs.push(needed);
        }
        let mut parts: Vec<_> = first_use
            .into_iter()
            .map(|((item, site), index)| (&item.number, index, item, site))
            .collect();
        parts.sort_unstable();
        let positions: BTreeMap<_, _> = parts
            .iter()
            .enumerate()
            .map(|(position, &(_, _, item, site))| ((item, site), position))
            .collect();
        let mut dates = Vec::with_capacity(nodes.len());
        for (index, needed) in needs.into_iter().enumerate() {
            let site = self.site(index);
            let mut list = Vec::new();
            for (item, date) in needed.into_iter().flatten() {
                let part = positions[&(item, site)];
                match date {
                    Some(at) => list.push((Some(part), *at)),
                    None => {
                        self.missing_part.entry(index).or_insert(part);
                    }
                }
            }
            // The caller can leave the item out. Its date still holds the work.
            if material
                && let MaterialStatus::ReadyAt(at) = self.material_status(index)
                && at.0 > 0
                && !list.iter().any(|&(_, date)| date == at)
            {
                list.push((None, at));
            }
            dates.push(list);
            if let Some(name) = context
                .ejected_supplies
                .get(nodes[index])
                .and_then(BTreeSet::first)
                && let Ok(ejected) = self.ejected.binary_search_by(|(key, _)| (*key).cmp(name))
            {
                self.ejected_supply.insert(index, ejected);
            }
        }
        self.dates = Lists::collect(dates.into_iter());
        self.parts = parts
            .into_iter()
            .map(|(_, _, item, site)| Part {
                item: item.clone(),
                site_location_id: site.clone(),
            })
            .collect();
    }

    /// Returns the site that needs the parts of an operation or a transfer.
    fn site(&self, index: usize) -> &'a ExtKey {
        match self.operations.get(index) {
            Some(op) => &self.orders[op.order].input.site_location_id,
            None => &self.transfers[index - self.operations.len()].src_site_location_id,
        }
    }

    fn material_status(&self, index: usize) -> MaterialStatus {
        match self.operations.get(index) {
            Some(op) => op.input.material_status,
            None => self.transfers[index - self.operations.len()].material_status,
        }
    }

    /// Returns the holder at a position.
    pub(super) fn holder(&self, index: usize) -> Holder {
        match index.checked_sub(self.operations.len()) {
            None => Holder::Operation(index),
            Some(transfer) => Holder::Transfer(transfer),
        }
    }

    /// Returns the end of an operation or the arrival of a transfer with a place.
    pub(super) fn end(&self, index: usize) -> Option<SchedTime> {
        self.windows[index].ok().map(|(_, end_at)| end_at)
    }

    /// Returns the parts of an operation or a transfer with their dates.
    pub(super) fn dates(&self, index: usize) -> &[(Option<usize>, SchedTime)] {
        self.dates.get(index)
    }

    /// Returns the dependencies of an operation or a transfer.
    pub(super) fn edges(&self, index: usize) -> &[Edge<'a>] {
        self.edges.get(index)
    }

    /// Lists all lower limits of a start except the station.
    ///
    /// Give the end of earlier work. Return None if the horizon cuts a lag.
    pub(super) fn conditions(
        &self,
        index: usize,
        end: impl Fn(usize) -> Option<SchedTime>,
        mut add: impl FnMut(Condition),
    ) -> Option<()> {
        for &(part, at) in self.dates.get(index) {
            add(Condition {
                at,
                reason: Reason::Part,
                holder: part.map(Holder::Part),
            });
        }
        let order = self.operations.get(index).map(|op| op.order);
        for edge in self.edges(index) {
            let holder = self.holder(edge.from);
            let reason = match holder {
                Holder::Operation(from) if order == Some(self.operations[from].order) => {
                    Reason::PreviousOperation
                }
                Holder::Operation(_) => Reason::SupplyingOrder,
                _ => Reason::Transfer,
            };
            add(Condition {
                at: duration::apply_lag(end(edge.from)?, edge.lag, edge.days, self.horizon)?,
                reason,
                holder: Some(holder),
            });
        }
        let release = match order {
            Some(order) => self.orders[order].input.earliest_start_at,
            None => self.transfers[index - self.operations.len()].planned_dispatch_at,
        };
        if let Some(at) = release {
            add(Condition {
                at,
                reason: Reason::ReleaseDate,
                holder: None,
            });
        }
        add(Condition {
            at: SchedTime(0),
            reason: Reason::ScheduleStart,
            holder: None,
        });
        Some(())
    }

    /// Returns the first start and end at or after a time on the station of the operation.
    ///
    /// Work without a station needs no open time.
    pub(super) fn place(&self, index: usize, from: SchedTime) -> Option<(SchedTime, SchedTime)> {
        let op = &self.operations[index];
        let Some((station, _)) = op.place else {
            return Some((from, from));
        };
        crate::project(self.stations[station].calendar, op.input, op.run_s, from)
            .map(|window| (window.start_at, window.end_at))
    }

    /// Returns the first trip of a transfer that is ready at a time.
    pub(super) fn trip(&self, index: usize, ready_at: SchedTime) -> Option<Trip> {
        let transfer = self.transfers[index - self.operations.len()];
        transfer::route(self.view, transfer).first_trip(ready_at)
    }

    /// Returns the open seconds of a station from a start to an end.
    pub(super) fn open_s(&self, station: usize, start_at: SchedTime, end_at: SchedTime) -> u64 {
        intervals::open_s(
            self.stations[station].calendar,
            TimeInterval { start_at, end_at },
        )
    }

    /// Returns the position of the load bucket that contains a time.
    pub(super) fn day(&self, at: SchedTime) -> Option<usize> {
        let day = self.buckets.partition_point(|b| b.end_at <= at);
        (day < self.buckets.len()).then_some(day)
    }

    /// Divides a time over the load buckets. Each part has the position of its bucket.
    pub(super) fn split(
        &self,
        start_at: SchedTime,
        end_at: SchedTime,
    ) -> impl Iterator<Item = (usize, TimeInterval)> {
        let first = self.buckets.partition_point(|b| b.end_at <= start_at);
        self.buckets[first..]
            .iter()
            .enumerate()
            .take_while(move |(_, bucket)| bucket.start_at < end_at)
            .map(move |(offset, bucket)| {
                let span = TimeInterval {
                    start_at: bucket.start_at.max(start_at),
                    end_at: bucket.end_at.min(end_at),
                };
                (first + offset, span)
            })
    }
}

/// Lists the operations with their bookings, and the orders that contain them.
///
/// Operations and bookings have the same order in the result, and operations of one
/// order follow each other.
fn operations_by_order<'a>(
    view: &'a Validated<'a>,
    result: &'a SchedulingResult,
    nodes: &[&'a NodeKey],
) -> (Vec<Operation<'a>>, Vec<Order<'a>>) {
    let mut operations = Vec::with_capacity(result.operations.len());
    let mut orders = Vec::<Order<'a>>::new();
    let mut bookings = result.bookings.as_slice();
    for (index, (row, node)) in result.operations.iter().zip(nodes).enumerate() {
        let key = &row.op_key;
        assert_eq!(
            node.as_operation(),
            Some(key),
            "the result has another order of its operations"
        );
        match orders.last_mut() {
            Some(order) if order.input.order_ref == key.order_ref => {
                order.operations.end = index + 1;
            }
            _ => orders.push(Order {
                input: view.orders[&key.order_ref],
                operations: index..index + 1,
            }),
        }
        let count = bookings.iter().take_while(|b| b.op_key == *key).count();
        let (own, rest) = bookings.split_at(count);
        bookings = rest;
        operations.push(Operation {
            order: orders.len() - 1,
            input: view.operations[key],
            run_s: row.run_s,
            place: None,
            bookings: own,
        });
    }
    assert!(bookings.is_empty(), "a booking has no operation");
    (operations, orders)
}

fn stations<'a>(snapshot: &'a SchedulingSnapshot, view: &Validated<'a>) -> Vec<Station<'a>> {
    let mut resources: Vec<_> = snapshot.resources.iter().collect();
    resources.sort_unstable_by_key(|r| &r.durable_key);
    resources
        .into_iter()
        .map(|resource| Station {
            id: &resource.id,
            calendar: &view.calendars[&resource.calendar_id].intervals,
            queue: Vec::new(),
            centers: Vec::new(),
        })
        .collect()
}

/// Lists the work centers and adds their positions to the stations.
fn centers(
    snapshot: &SchedulingSnapshot,
    view: &Validated<'_>,
    stations: &mut [Station<'_>],
) -> Vec<CenterStations> {
    let by_id: BTreeMap<&ExtKey, usize> = stations
        .iter()
        .enumerate()
        .map(|(index, station)| (station.id, index))
        .collect();
    let mut groups: Vec<_> = view.resource_groups.values().collect();
    groups.sort_unstable_by_key(|g| &g.durable_key);
    let mut centers: Vec<_> = groups
        .into_iter()
        .map(|group| {
            let members: BTreeSet<_> = group
                .member_resource_ids
                .iter()
                .map(|id| by_id[id])
                .collect();
            CenterStations {
                center: Center::Group(group.id.clone()),
                stations: members.into_iter().collect(),
            }
        })
        .collect();
    let operations = snapshot.orders.iter().flat_map(|o| &o.operations);
    let named: BTreeSet<_> = operations
        .filter_map(|op| match &op.requirements[0].selector {
            ResourceSelector::Specific(id) => Some(by_id[id]),
            ResourceSelector::Group { .. } => None,
        })
        .collect();
    let grouped: BTreeSet<_> = centers.iter().flat_map(|c| c.stations.clone()).collect();
    for (index, station) in stations.iter().enumerate() {
        if named.contains(&index) || !grouped.contains(&index) {
            centers.push(CenterStations {
                center: Center::Resource(station.id.clone()),
                stations: vec![index],
            });
        }
    }
    for (position, center) in centers.iter().enumerate() {
        for &station in &center.stations {
            stations[station].centers.push(position);
        }
    }
    centers
}
