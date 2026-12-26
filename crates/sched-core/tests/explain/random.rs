//! Random plants, checked against plain searches and walks.

use std::collections::BTreeMap;
use std::sync::Arc;

use proptest::prelude::RngExt;
use proptest::test_runner::{RngAlgorithm, TestRng};
use sched_core::explain::{
    Explanation, HolderKey, HolderSums, LateSums, Sale, SaleResult, Saved, SavedSums,
};
use sched_core::{LoadTarget, TimeInterval, TransferRoute, apply_lag, project, run_s};

use super::{
    EdgeLag, ExtKey, Facts, HOUR, Holder, MaterialConstraintMode, NodeKey, PartItem,
    PriorityPolicy, Reason, ResourceSelector, RunDuration, SchedError, SchedTime, SchedulingResult,
    SchedulingSnapshot, SiteWorkingDay, SnapshotBuilder, Supply, TransferRef, op_key, operation,
};
use crate::common::keys::{
    check_shuffle_and_replacement, relabel, source_key, transfer_key, visit_node,
};
use crate::common::shuffle;

const CASES: u32 = 300;
const DAYS: i64 = 12;

/// A small shop with shifts, a group, transfers, parts, sales and ejected supplies.
fn plant(rng: &mut TestRng) -> (SchedulingSnapshot, Facts) {
    let horizon = DAYS * 24 * HOUR;
    let mut b = SnapshotBuilder::default();
    b.config(
        sched_core::Direction::Forward,
        MaterialConstraintMode::On,
        horizon,
    );
    b.finite(
        [
            PriorityPolicy::DueDate,
            PriorityPolicy::PriorityDueDate,
            PriorityPolicy::CriticalRatio,
            PriorityPolicy::LatestStart,
        ][rng.random_range(0..4_usize)],
    );
    b.local_days(u32::try_from(DAYS).unwrap() + 4);
    for day in 0..DAYS {
        b.bucket(&format!("{day:02}"), day * 24 * HOUR, (day + 1) * 24 * HOUR);
    }
    let sites = ["west", "east"].map(|name| ExtKey(name.into()));
    let mut resources = Vec::new();
    for name in ["a", "b", "c", "d"] {
        let mut shifts = Vec::new();
        for day in 0..DAYS {
            if rng.random_bool(0.8) {
                let start = day * 24 + rng.random_range(0..8_i64);
                let pause = start + rng.random_range(2..6_i64);
                let end = pause + rng.random_range(1..8_i64);
                shifts.push((start * HOUR, pause * HOUR));
                shifts.push((
                    (pause + rng.random_range(0..2_i64)) * HOUR,
                    (end + 1) * HOUR,
                ));
            }
        }
        let calendar = b.calendar(name, &shifts);
        b.normal_week(&calendar, rng.random_range(0..=604_800));
        resources.push(b.resource(name, &calendar));
    }
    let group = b.group("group", &resources[1..]);
    b.group("other", &resources[..2]);
    let mut nodes: Vec<NodeKey> = Vec::new();
    let mut supplies: Vec<(Supply, NodeKey)> = Vec::new();
    let mut edges = Vec::new();
    for i in 0..rng.random_range(4..18_usize) {
        let mut added: Vec<NodeKey> = Vec::new();
        if rng.random_bool(0.8) {
            let route: Vec<_> = (1..=rng.random_range(1..=3))
                .map(|line| {
                    let selector = match rng.random_range(0..5_usize) {
                        index @ 0..3 => ResourceSelector::Specific(resources[index].clone()),
                        _ => group.clone(),
                    };
                    let hours = rng.random_range(0..14_u64);
                    let mut op = operation(
                        &format!("op{line}"),
                        line,
                        selector,
                        RunDuration::FixedSeconds(hours * 3600),
                    );
                    op.base_setup_s = rng.random_range(0..3_u64) * 3600;
                    op.setup_interruptible = rng.random_bool(0.3);
                    op.run_interruptible = rng.random_bool(0.7);
                    op.queue_s = rng.random_range(0..3_u64) * 3600;
                    op
                })
                .collect();
            let names: Vec<_> = route.iter().map(|op| op.op_id.0.clone()).collect();
            let due = rng.random_range(1..DAYS) * 24 * HOUR;
            let order = b.order(&format!("order-{i:02}"), due, route);
            added.extend(names.iter().map(|name| NodeKey::from(op_key(&order, name))));
            supplies.push((Supply::Order(order), added[added.len() - 1].clone()));
        } else {
            let pair = if rng.random_bool(0.5) {
                [&sites[0], &sites[1]]
            } else {
                [&sites[1], &sites[0]]
            };
            let planned = rng.random_range(-1..DAYS / 2) * 24 * HOUR;
            let days = rng.random_range(0..3_u32);
            let trip = b.transfer(&format!("transfer-{i:02}"), pair, planned, days, horizon);
            added.push(trip.clone().into());
            supplies.push((Supply::Transfer(trip), added[0].clone()));
        }
        for to in &added {
            for from in &nodes {
                if rng.random_bool(0.06) {
                    let lag = if rng.random_bool(0.5) {
                        EdgeLag::WallSeconds(rng.random_range(0..5_u64) * 3600)
                    } else {
                        EdgeLag::WorkingDays {
                            site_day_table_id: sites[rng.random_range(0..2_usize)].clone(),
                            days: rng.random_range(0..2_u32),
                        }
                    };
                    edges.push((from.clone(), to.clone(), lag));
                }
            }
        }
        nodes.extend(added);
    }
    for (from, to, lag) in edges {
        b.edge(from, to, lag);
    }
    let mut s = b.build();
    let mut facts = Facts::default();
    for site in &sites {
        let mut days = Vec::new();
        for day in &s.local_days {
            if rng.random_bool(0.8) {
                days.push(SiteWorkingDay {
                    day_start_at: day.start_at,
                    day_end_at: day.end_at,
                    cutoff_at: SchedTime(day.start_at.0 + rng.random_range(0..10_i64) * HOUR),
                });
            }
        }
        s.site_day_tables.push(sched_core::SiteDayTable {
            id: site.clone(),
            working_days: days.clone(),
        });
        facts.receiving_days.insert(site.clone(), days);
    }
    for order in &mut s.orders {
        order.site_location_id = sites[rng.random_range(0..2_usize)].clone();
        order.priority = rng.random_range(0..3);
        if rng.random_bool(0.2) {
            order.earliest_start_at = Some(SchedTime(rng.random_range(-1..DAYS) * 12 * HOUR));
        }
        if rng.random_bool(0.2) {
            order.due_at = s.config.horizon_end_at;
            order.without_due_time = true;
        } else if rng.random_bool(0.1) {
            // A due time after the end of the schedule.
            order.due_at = SchedTime((DAYS + 2) * 24 * HOUR);
        }
    }
    for transfer in &s.transfers {
        facts.goods_processing.insert(
            transfer.transfer_ref.clone(),
            EdgeLag::WorkingDays {
                site_day_table_id: transfer.dst_site_location_id.clone(),
                days: rng.random_range(0..2_u32),
            },
        );
    }
    let bad = Supply::Transfer(TransferRef::PlannedOrder(ExtKey("bad".into())));
    facts
        .ejected
        .insert(bad.clone(), "planned_transfer:bad".into());
    for node in &nodes {
        for item in ["bolt", "nut", "axle"] {
            if rng.random_bool(0.1) {
                let date = rng
                    .random_bool(0.95)
                    .then(|| rng.random_range(1..DAYS) * 12 * HOUR);
                facts.part(&mut s, node.clone(), item, date);
            }
        }
    }
    if rng.random_bool(0.1) {
        s.config.material_mode = MaterialConstraintMode::Off;
    }
    for _ in 0..rng.random_range(1..6_usize) {
        let mut rows = Vec::new();
        for _ in 0..rng.random_range(1..4_usize) {
            let need = rng.random_range(1..DAYS) * 24 * HOUR;
            let supply = if rng.random_bool(0.05) {
                bad.clone()
            } else {
                supplies[rng.random_range(0..supplies.len())].0.clone()
            };
            rows.push((supply, need));
        }
        facts.sale(rows);
    }
    (s, facts)
}

/// Plain copies of the times and holders, read from the public results.
struct Plain<'a> {
    s: &'a SchedulingSnapshot,
    r: &'a SchedulingResult,
    e: &'a Explanation,
    /// Start and end of each operation and then of each transfer.
    windows: Vec<Option<(i64, i64)>>,
    /// Resource position of each operation with bookings.
    stations: Vec<Option<usize>>,
}

impl<'a> Plain<'a> {
    fn new(s: &'a SchedulingSnapshot, r: &'a SchedulingResult, e: &'a Explanation) -> Self {
        let operations = r.operations.iter().map(|o| {
            let window = o.scheduled_start_at.zip(o.scheduled_end_at);
            (NodeKey::from(o.op_key.clone()), window)
        });
        let transfers = r.transfers.iter().map(|t| {
            let window = t.dispatch_at.zip(t.arrival_at);
            (NodeKey::from(t.transfer_ref.clone()), window)
        });
        let mut positions = BTreeMap::new();
        let mut windows = Vec::new();
        for (node, window) in operations.chain(transfers) {
            positions.insert(node, windows.len());
            windows.push(window.map(|(start, end)| (start.0, end.0)));
        }
        let mut stations = vec![None; windows.len()];
        for booking in &r.bookings {
            let LoadTarget::Resource(id) = &booking.target else {
                unreachable!("finite bookings name one resource");
            };
            let node = positions[&NodeKey::from(booking.op_key.clone())];
            stations[node] = e.stations.iter().position(|s| s == id);
        }
        Self {
            s,
            r,
            e,
            windows,
            stations,
        }
    }

    /// Returns the due time. An order without one comes after all others.
    fn due_at(&self, index: usize) -> SchedTime {
        let id = &self.r.operations[index].op_key.order_ref;
        let order = self.s.orders.iter().find(|o| o.order_ref == *id).unwrap();
        if order.without_due_time {
            SchedTime(i64::MAX)
        } else {
            order.due_at
        }
    }

    fn days(&self, site: &ExtKey) -> &[SiteWorkingDay] {
        let table = self.s.site_day_tables.iter().find(|t| t.id == *site);
        &table.unwrap().working_days
    }

    fn calendar(&self, station: usize) -> &[TimeInterval] {
        let id = &self.e.stations[station];
        let resource = self.s.resources.iter().find(|r| r.id == *id).unwrap();
        let calendars = &mut self.s.calendars.iter();
        let calendar = calendars.find(|c| c.calendar_id == resource.calendar_id);
        &calendar.unwrap().intervals
    }

    fn open(&self, station: usize, from: i64, to: i64) -> u64 {
        // The generator uses whole hours, so an hourly count is exact.
        let hours = (from.div_euclid(HOUR)..to.div_euclid(HOUR)).filter(|hour| {
            let at = SchedTime(hour * HOUR);
            self.calendar(station)
                .iter()
                .any(|w| w.start_at <= at && at < w.end_at)
        });
        u64::try_from(hours.count()).unwrap() * 3600
    }

    fn place(&self, index: usize, from: i64) -> i64 {
        self.window(index, from).0
    }

    /// Returns the first start and end on the station of the operation.
    fn window(&self, index: usize, from: i64) -> (i64, i64) {
        let Some(station) = self.stations[index] else {
            return (from, from);
        };
        let key = &self.r.operations[index].op_key;
        let order = self.s.orders.iter().find(|o| o.order_ref == key.order_ref);
        let op = order
            .unwrap()
            .operations
            .iter()
            .find(|op| op.op_id == key.op_id);
        let op = op.unwrap();
        let seconds = run_s("order", op, rust_decimal::Decimal::ONE).unwrap();
        let window = project(self.calendar(station), op, seconds, SchedTime(from)).unwrap();
        (window.start_at.0, window.end_at.0)
    }

    fn holder(&self, node: usize) -> Option<Holder> {
        let operations = &self.e.operations;
        match node.checked_sub(operations.len()) {
            None => operations[node].holder,
            Some(transfer) => self.e.transfers[transfer].holder,
        }
    }

    /// Walks from a holder to the root of its tree.
    fn path(&self, first: Holder) -> Vec<Holder> {
        let mut path = vec![first];
        loop {
            let node = match path[path.len() - 1] {
                Holder::Operation(index) => index,
                Holder::Transfer(index) => self.e.operations.len() + index,
                Holder::Part(_) | Holder::Ejected(_) => return path,
            };
            assert!(
                path.len() <= self.windows.len(),
                "the holders form a circle"
            );
            match self.holder(node) {
                Some(holder) => path.push(holder),
                None => return path,
            }
        }
    }

    /// Cuts a path after its first wait for a station.
    fn own_path<'p>(&self, path: &'p [Holder]) -> &'p [Holder] {
        let waits = |step: &Holder| match step {
            Holder::Operation(index) => self.e.operations[*index].reason == Reason::Station,
            _ => false,
        };
        match path.iter().position(waits) {
            Some(last) => &path[..=last],
            None => path,
        }
    }

    /// Whether a path has a wait at a station of a work center.
    fn waits_at(&self, path: &[Holder], center: usize) -> bool {
        path.iter().any(|step| {
            let Holder::Operation(index) = step else {
                return false;
            };
            self.e.operations[*index].reason == Reason::Station
                && center_has(self, center, self.stations[*index].unwrap())
        })
    }

    fn on_path(&self, path: &[Holder], holder: &HolderKey) -> bool {
        path.iter().any(|step| match (step, holder) {
            (Holder::Part(a), HolderKey::Part(b)) => a == b,
            (Holder::Operation(a), HolderKey::Operation(b)) => a == b,
            (Holder::Operation(a), HolderKey::Order(b)) => {
                self.r.operations[*a].op_key.order_ref == *b
            }
            (Holder::Transfer(a), HolderKey::Transfer(b)) => {
                self.r.transfers[*a].transfer_ref == *b
            }
            (Holder::Ejected(a), key) => match (&self.e.ejected[*a], key) {
                (Supply::Order(a), HolderKey::Order(b)) => a == b,
                (Supply::Transfer(a), HolderKey::Transfer(b)) => a == b,
                _ => false,
            },
            _ => false,
        })
    }
}

/// Finds the holder of a wait from the front of the queue, as the scheduler does.
fn check_waits(p: &Plain<'_>, hits: &mut BTreeMap<&'static str, u32>) {
    for (index, row) in p.e.operations.iter().enumerate() {
        let Some((start, _)) = p.windows[index] else {
            assert!(matches!(row.reason, Reason::Unplaced(_)));
            continue;
        };
        let ready = row.ready_at.unwrap().0;
        let first = p.place(index, ready);
        assert_eq!(row.first_start_at, Some(SchedTime(first)));
        assert_eq!(row.reason == Reason::Station, first < start);
        let Some(station) = p.stations[index] else {
            assert_eq!((first, row.wait_s), (start, Some(0)));
            continue;
        };
        assert_eq!(row.wait_s, Some(p.open(station, first, start)));
        let improved = row.improved_start_at.unwrap().0;
        assert_eq!(row.gain_s, Some(p.open(station, improved, start)));
        assert!(improved <= start);
        if row.reason != Reason::Station {
            assert_eq!(row.holder_due_later, Some(false));
            continue;
        }
        *hits.entry("station waits").or_default() += 1;
        let Some(Holder::Operation(before)) = row.holder else {
            unreachable!("each wait has an operation as its holder");
        };
        let later = p.due_at(before) > p.due_at(index);
        assert_eq!(row.holder_due_later, Some(later));
        if later {
            *hits.entry("less urgent work first").or_default() += 1;
        }
        let mut queue: Vec<_> = (0..p.stations.len())
            .filter(|&other| p.stations[other] == Some(station))
            .map(|other| (p.windows[other].unwrap(), other))
            .collect();
        queue.sort_unstable();
        let mut window = p.window(index, ready);
        let mut holder = None;
        for ((from, to), other) in queue.into_iter().filter(|(_, other)| *other != index) {
            if window.0 < to && from < window.1 {
                window = p.window(index, to);
                holder = Some(Holder::Operation(other));
            }
        }
        assert_eq!(window.0, start);
        // This search also meets work that the scheduler placed later. If its end gives the
        // same start, the real holder comes after it.
        if row.holder != holder {
            let (Some(Holder::Operation(real)), Some(Holder::Operation(found))) =
                (row.holder, holder)
            else {
                unreachable!("each wait has an operation as its holder");
            };
            let (found, real) = (p.windows[found].unwrap(), p.windows[real].unwrap());
            assert!(found.1 <= real.0 && real.1 <= start);
            assert_eq!(p.place(index, real.1), start);
            *hits.entry("later work in a gap").or_default() += 1;
        }
    }
}

fn check_gaps(p: &Plain<'_>) {
    for station in 0..p.e.stations.len() {
        let gaps: Vec<_> = p.e.gaps.iter().filter(|g| g.station == station).collect();
        for gap in &gaps {
            assert!(gap.open_s > 0);
            assert_eq!(gap.open_s, p.open(station, gap.start_at.0, gap.end_at.0));
            assert!(p.open(station, gap.start_at.0, gap.start_at.0 + HOUR) > 0);
            let row = gap.next.map(|next| &p.e.operations[next]);
            match gap.reason {
                Reason::NoMoreWork => assert!(row.is_none()),
                Reason::DoesNotFit => assert!(row.unwrap().ready_at.unwrap() <= gap.start_at),
                reason => assert_eq!(row.unwrap().reason, reason),
            }
        }
        // Every open hour belongs to one operation or to one gap.
        let work: u64 = (0..p.e.operations.len())
            .filter(|&index| p.stations[index] == Some(station))
            .map(|index| {
                let (start, end) = p.windows[index].unwrap();
                p.open(station, start, end)
            })
            .sum();
        let idle: u64 = gaps.iter().map(|g| g.open_s).sum();
        assert_eq!(work + idle, p.open(station, 0, DAYS * 24 * HOUR));
    }
    for day in &p.e.center_days {
        let g = &day.gaps;
        let gaps = g.part
            + g.transfer
            + g.supplying_order
            + g.previous_operation
            + g.release_date
            + g.does_not_fit
            + g.no_more_work;
        assert_eq!(day.open_s, day.setup_s + day.run_s + day.held_s + gaps);
    }
}

/// Compares the sums of the trees with one walk for each sale and gap.
fn check_sums(p: &Plain<'_>, hits: &mut BTreeMap<&'static str, u32>) {
    let late: Vec<(&SaleResult, Vec<Holder>)> =
        p.e.sales
            .iter()
            .filter(|sale| sale.times.is_some_and(|t| t.late_s > 0))
            .map(|sale| (sale, p.path(sale.last.unwrap())))
            .collect();
    let is_late = |index: usize| {
        let key = HolderKey::Operation(index);
        late.iter().any(|(_, path)| p.on_path(path, &key))
    };
    for (index, row) in p.e.operations.iter().enumerate() {
        assert_eq!(row.late_sale, is_late(index));
    }
    for row in &p.e.holders {
        if let HolderKey::Center(center) = row.holder {
            check_center(p, center, row, &late);
            continue;
        }
        let mut own = LateSums::default();
        for (sale, path) in &late {
            if p.on_path(p.own_path(path), &row.holder) {
                let times = sale.times.unwrap();
                own.sales += 1;
                own.seconds += times.late_s;
                own.days += times.late_days;
            }
        }
        assert_eq!(row.own, Some(own), "{:?}", row.holder);
        let open = p.e.sales.iter().filter(|s| s.times.is_none());
        let open = open.filter(|s| {
            s.last
                .is_some_and(|last| p.on_path(&p.path(last), &row.holder))
        });
        let open = u64::try_from(open.count()).unwrap();
        assert_eq!(row.unscheduled_sales, Some(open));
        let mut expected = [0; 6];
        for (sale, path) in &late {
            if p.on_path(path, &row.holder) {
                let times = sale.times.unwrap();
                expected[0] += 1;
                expected[1] += times.late_s;
                expected[2] += times.late_days;
            }
        }
        for gap in &p.e.gaps {
            let Some(next) = gap.next.filter(|_| gap.reason != Reason::DoesNotFit) else {
                continue;
            };
            assert_eq!(gap.before_late_sale, is_late(next));
            let Some(holder) = p.e.operations[next].holder else {
                continue;
            };
            if p.on_path(&[holder], &row.holder) {
                expected[3] += gap.open_s;
            }
            if p.on_path(&p.path(holder), &row.holder) {
                expected[4] += gap.open_s;
                expected[5] += if is_late(next) { gap.open_s } else { 0 };
            }
        }
        let actual = [
            row.late.sales,
            row.late.seconds,
            row.late.days,
            row.gap_s.unwrap(),
            row.gap_path_s,
            row.gap_late_s,
        ];
        assert_eq!(actual, expected, "{:?}", row.holder);
        assert!(open > 0 || actual.iter().any(|value| *value > 0));
        *hits
            .entry(match row.holder {
                HolderKey::Part(_) => "parts",
                HolderKey::Order(_) => "orders",
                HolderKey::Operation(_) => "operations",
                HolderKey::Transfer(_) => "transfers",
                HolderKey::Center(_) => unreachable!("checked above"),
            })
            .or_default() += 1;
    }
    // The row of a day counts each late sale whose path has a wait that begins there.
    for day in &p.e.center_days {
        let bucket =
            p.s.load_buckets
                .iter()
                .find(|b| b.bucket_id == day.bucket_id);
        let bucket = bucket.unwrap();
        let waits = |path: &[Holder]| {
            path.iter().any(|step| {
                let Holder::Operation(index) = step else {
                    return false;
                };
                let row = &p.e.operations[*index];
                row.reason == Reason::Station
                    && center_has(p, day.center, p.stations[*index].unwrap())
                    && (bucket.start_at..bucket.end_at).contains(&row.first_start_at.unwrap())
            })
        };
        let sales = late.iter().filter(|(_, path)| waits(path));
        let days: Vec<u64> = sales.map(|(s, _)| s.times.unwrap().late_days).collect();
        assert_eq!(day.late_sales, u64::try_from(days.len()).unwrap());
        assert_eq!(day.late_days, days.iter().sum::<u64>());
        if !days.is_empty() {
            *hits.entry("days with a late sale").or_default() += 1;
        }
    }
}

/// Compares the row of a work center with one walk for each sale and gap.
fn check_center(
    p: &Plain<'_>,
    center: usize,
    row: &HolderSums,
    late: &[(&SaleResult, Vec<Holder>)],
) {
    let mut sums = LateSums::default();
    for (sale, path) in late {
        if p.waits_at(path, center) {
            let times = sale.times.unwrap();
            sums.sales += 1;
            sums.seconds += times.late_s;
            sums.days += times.late_days;
        }
    }
    assert_eq!(row.late, sums);
    let mut gaps = [0, 0];
    for gap in &p.e.gaps {
        let holder = gap.next.and_then(|next| p.e.operations[next].holder);
        if let Some(holder) = holder
            && gap.reason != Reason::DoesNotFit
            && !center_has(p, center, gap.station)
            && p.waits_at(&p.path(holder), center)
        {
            gaps[0] += gap.open_s;
            gaps[1] += if gap.before_late_sale { gap.open_s } else { 0 };
        }
    }
    assert_eq!([row.gap_path_s, row.gap_late_s], gaps);
}

/// Calculates the end of all work again without one holder, by a plain recursion.
struct Again<'a> {
    p: &'a Plain<'a>,
    facts: &'a Facts,
    removed: Option<&'a HolderKey>,
    ends: BTreeMap<usize, i64>,
}

impl Again<'_> {
    fn is_removed(&self, index: usize) -> bool {
        let row = self.p.r.operations.get(index);
        row.is_some_and(|op| self.removed == Some(&HolderKey::Order(op.op_key.order_ref.clone())))
    }

    fn node(&self, index: usize) -> NodeKey {
        match index.checked_sub(self.p.r.operations.len()) {
            None => self.p.r.operations[index].op_key.clone().into(),
            Some(trip) => self.p.r.transfers[trip].transfer_ref.clone().into(),
        }
    }

    fn after(&mut self, from: &NodeKey, lag: &EdgeLag) -> i64 {
        let count = self.p.windows.len();
        let from = (0..count).find(|&i| self.node(i) == *from).unwrap();
        let end = SchedTime(self.end(from));
        let days = match lag {
            EdgeLag::WallSeconds(_) => &[][..],
            EdgeLag::WorkingDays {
                site_day_table_id, ..
            } => self.p.days(site_day_table_id),
        };
        let horizon = self.p.s.config.horizon_end_at;
        apply_lag(end, lag, days, horizon).unwrap().0
    }

    fn end(&mut self, index: usize) -> i64 {
        if let Some(end) = self.ends.get(&index) {
            return *end;
        }
        let end = self.calculate(index);
        self.ends.insert(index, end);
        end
    }

    fn calculate(&mut self, index: usize) -> i64 {
        let s = self.p.s;
        let node = self.node(index);
        let mut ready = 0;
        for edge in s.precedence_edges.iter().filter(|e| e.successor == node) {
            ready = ready.max(self.after(&edge.predecessor, &edge.lag));
        }
        let (site, release) = match &node {
            NodeKey::Operation(key) => {
                let order = s.orders.iter().find(|o| o.order_ref == key.order_ref);
                let order = order.unwrap();
                let step = order.operations.iter().position(|op| op.op_id == key.op_id);
                // The generator gives the steps of a route in their order.
                if let Some(before) = step.unwrap().checked_sub(1) {
                    let before = &order.operations[before];
                    let after = &order.operations[step.unwrap()];
                    let lag = before.wait_s + before.move_s + after.queue_s;
                    let from = op_key(&order.order_ref, &before.op_id.0).into();
                    ready = ready.max(self.after(&from, &EdgeLag::WallSeconds(lag)));
                }
                (&order.site_location_id, order.earliest_start_at)
            }
            NodeKey::Transfer(id) => {
                let trip = s.transfers.iter().find(|t| t.transfer_ref == *id).unwrap();
                (&trip.src_site_location_id, trip.planned_dispatch_at)
            }
        };
        ready = ready.max(release.map_or(0, |at| at.0));
        if s.config.material_mode == MaterialConstraintMode::On {
            for (item, date) in self.facts.parts.get(&node).into_iter().flatten() {
                let gone = matches!(self.removed, Some(HolderKey::Part(index)) if {
                    let part = &self.p.e.parts[*index];
                    part.item == *item && part.site_location_id == *site
                });
                if !gone {
                    ready = ready.max(date.unwrap().0);
                }
            }
        }
        if let NodeKey::Transfer(id) = &node {
            let trip = s.transfers.iter().find(|t| t.transfer_ref == *id).unwrap();
            let route = TransferRoute {
                src_days: self.p.days(&trip.src_site_location_id),
                dst_days: self.p.days(&trip.dst_site_location_id),
                local_days: &s.local_days,
                transit_days: trip.transit_days,
            };
            return route.first_trip(SchedTime(ready)).unwrap().arrival_at.0;
        }
        if self.is_removed(index) {
            return ready;
        }
        let start = self.p.windows[index].unwrap().0;
        let before = (0..self.p.stations.len())
            .filter(|&other| {
                self.p.stations[index].is_some()
                    && self.p.stations[other] == self.p.stations[index]
                    && self.p.windows[other].unwrap().0 < start
                    && !self.is_removed(other)
            })
            .max_by_key(|&other| self.p.windows[other].unwrap().0);
        if let Some(before) = before {
            ready = ready.max(self.end(before));
        }
        self.p.window(index, ready).1
    }

    /// Returns the seconds late of a sale, or None without a date.
    fn late_s(&mut self, sale: &Sale) -> Option<u64> {
        let mut late_s = 0;
        for row in &sale.supplies {
            let count = self.p.windows.len();
            let nodes = (0..count).filter(|&i| match (self.node(i), &row.supply) {
                (NodeKey::Operation(a), Supply::Order(b)) => a.order_ref == *b,
                (NodeKey::Transfer(a), Supply::Transfer(b)) => a == *b,
                _ => false,
            });
            let last = nodes.max().filter(|&last| self.p.windows[last].is_some())?;
            let mut end = self.end(last);
            if let Supply::Transfer(id) = &row.supply {
                let lag = &self.facts.goods_processing[id];
                let EdgeLag::WorkingDays {
                    site_day_table_id, ..
                } = lag
                else {
                    unreachable!("goods processing counts working days");
                };
                let days = &self.facts.receiving_days[site_day_table_id];
                let horizon = self.p.s.config.horizon_end_at;
                end = apply_lag(SchedTime(end), lag, days, horizon)?.0;
            }
            late_s = late_s.max(u64::try_from(end - row.need_end_at.0).unwrap_or(0));
        }
        Some(late_s)
    }
}

/// Compares the saved values with a complete second calculation of the schedule.
fn check_saved(p: &Plain<'_>, facts: &Facts, hits: &mut BTreeMap<&'static str, u32>) {
    let again = |removed| Again {
        p,
        facts,
        removed,
        ends: BTreeMap::new(),
    };
    // Without a removal, the rule gives the stored times.
    let mut same = again(None);
    for index in (0..p.windows.len()).filter(|&index| p.windows[index].is_some()) {
        assert_eq!(same.end(index), p.windows[index].unwrap().1);
    }
    for (index, row) in p.e.holders.iter().enumerate() {
        let calculated = matches!(row.holder, HolderKey::Part(_) | HolderKey::Order(_));
        assert_eq!(row.saved.is_some(), calculated);
        let Some(saved) = row.saved else { continue };
        let mut without = again(Some(&row.holder));
        let mut sums = SavedSums::default();
        for (number, (sale, result)) in facts.sales.iter().zip(&p.e.sales).enumerate() {
            let mut pairs = p.e.holder_sales.iter();
            let pair = pairs.find(|pair| pair.holder == index && pair.sale == number);
            let path = result.last.map(|last| p.path(last)).unwrap_or_default();
            let late = result.times.map(|times| times.late_s);
            let behind = p.on_path(&path, &row.holder) && late != Some(0);
            assert_eq!(pair.is_some(), behind);
            let new = result.times.and_then(|_| without.late_s(sale));
            let difference = late.zip(new).map(|(late, new)| {
                assert!(new <= late, "a removal makes sale {number} later");
                Saved {
                    seconds: late - new,
                    days: late.div_ceil(86_400) - new.div_ceil(86_400),
                }
            });
            let Some(pair) = pair else {
                // Only sales behind the holder can get earlier.
                assert_eq!(difference.unwrap_or_default(), Saved::default());
                continue;
            };
            assert_eq!(pair.own, p.on_path(p.own_path(&path), &row.holder));
            assert_eq!(pair.saved, difference);
            let sum = if pair.own {
                &mut sums.own
            } else {
                &mut sums.other
            };
            sum.seconds += difference.unwrap_or_default().seconds;
            sum.days += difference.unwrap_or_default().days;
        }
        assert_eq!(saved, sums, "{:?}", row.holder);
        if sums.own.seconds > 0 {
            *hits.entry("saved own").or_default() += 1;
        }
        if sums.other.seconds > 0 {
            *hits.entry("saved other").or_default() += 1;
        }
    }
}

fn center_has(p: &Plain<'_>, center: usize, station: usize) -> bool {
    let id = &p.e.stations[station];
    match &p.e.centers[center] {
        super::Center::Resource(resource) => resource == id,
        super::Center::Group(group) => {
            let groups = &mut p.s.resource_groups.iter();
            let group = groups.find(|g| g.id == *group).unwrap();
            group.member_resource_ids.contains(id)
        }
    }
}

/// Turns the letters around, so a key that is not in the snapshot gets another place.
fn other_key(key: &ExtKey) -> ExtKey {
    ExtKey(key.0.chars().rev().collect())
}

fn rename_supply(supply: &mut Supply, change: impl Fn(&ExtKey) -> ExtKey) {
    let id = match supply {
        Supply::Order(order) => source_key(order),
        Supply::Transfer(transfer) => transfer_key(transfer),
        Supply::Inventory | Supply::External => return,
    };
    *id = change(id);
}

/// Gives the facts the keys of a relabeled snapshot.
fn rename(facts: Facts, change: impl Fn(&ExtKey) -> ExtKey) -> Facts {
    let node = |mut key: NodeKey| {
        visit_node(&mut key, &mut |id| *id = change(id));
        key
    };
    let item = |part: &PartItem| {
        Arc::new(PartItem {
            number: part.number.clone(),
            id: change(&part.id),
        })
    };
    let parts = facts.parts.into_iter().map(|(key, dates)| {
        let dates = dates.iter().map(|(part, date)| (item(part), *date));
        (node(key), dates.collect())
    });
    let mut sales = facts.sales;
    for row in sales.iter_mut().flat_map(|sale| &mut sale.supplies) {
        rename_supply(&mut row.supply, &change);
    }
    let ejected = facts.ejected.into_iter().map(|(mut supply, name)| {
        rename_supply(&mut supply, &change);
        (supply, name)
    });
    // The lag of a transfer only names the site for the reader.
    let goods_processing = facts.goods_processing.into_iter().map(|(mut id, lag)| {
        let key = transfer_key(&mut id);
        *key = change(key);
        (id, lag)
    });
    let supplies = facts.ejected_supplies.into_iter();
    let days = facts.receiving_days.into_iter();
    Facts {
        parts: parts.collect(),
        ejected_supplies: supplies.map(|(key, names)| (node(key), names)).collect(),
        ejected: ejected.collect(),
        sales,
        goods_processing: goods_processing.collect(),
        receiving_days: days.map(|(site, days)| (change(&site), days)).collect(),
        limits: facts.limits,
    }
}

/// Puts the first keys back into an explanation.
fn restore(e: &mut Explanation, change: impl Fn(&ExtKey) -> ExtKey) {
    for part in &mut e.parts {
        part.item = Arc::new(PartItem {
            number: part.item.number.clone(),
            id: change(&part.item.id),
        });
        part.site_location_id = change(&part.site_location_id);
    }
    for supply in &mut e.ejected {
        rename_supply(supply, &change);
    }
    for id in &mut e.stations {
        *id = change(id);
    }
    for center in &mut e.centers {
        let (super::Center::Group(id) | super::Center::Resource(id)) = center;
        *id = change(id);
    }
    for day in &mut e.center_days {
        day.bucket_id = change(&day.bucket_id);
    }
    for row in &mut e.holders {
        let id = match &mut row.holder {
            HolderKey::Order(order) => source_key(order),
            HolderKey::Transfer(transfer) => transfer_key(transfer),
            HolderKey::Part(_) | HolderKey::Operation(_) | HolderKey::Center(_) => continue,
        };
        *id = change(id);
    }
}

#[test]
fn random_plants_agree_with_plain_searches() -> Result<(), SchedError> {
    let mut hits = BTreeMap::new();
    for case in 0..CASES {
        let mut seed = [0; 32];
        seed[..4].copy_from_slice(&case.to_le_bytes());
        let mut rng = TestRng::from_seed(RngAlgorithm::ChaCha, &seed);
        let (mut s, facts) = plant(&mut rng);
        let (r, e) = facts.explain(&s)?;
        assert_eq!(check_shuffle_and_replacement(s.clone(), seed)?, r);
        let plain = Plain::new(&s, &r, &e);
        check_waits(&plain, &mut hits);
        check_gaps(&plain);
        check_sums(&plain, &mut hits);
        check_saved(&plain, &facts, &mut hits);
        shuffle(&mut s, seed);
        assert_eq!(
            facts.explain(&s)?.1,
            e,
            "case {case}: another order of the rows"
        );
        let keys = relabel(&mut s);
        let mut renamed = rename(facts, |k| {
            keys.get(k).cloned().unwrap_or_else(|| other_key(k))
        })
        .explain(&s)?
        .1;
        let old: BTreeMap<_, _> = keys.into_iter().map(|(a, b)| (b, a)).collect();
        restore(&mut renamed, |k| {
            old.get(k).cloned().unwrap_or_else(|| other_key(k))
        });
        assert_eq!(renamed, e, "case {case}: other identifiers");
    }
    eprintln!("{CASES} plants: {hits:?}");
    for event in [
        "station waits",
        "less urgent work first",
        "parts",
        "orders",
        "operations",
        "transfers",
        "days with a late sale",
        "saved own",
        "saved other",
    ] {
        assert!(
            hits.get(event).is_some_and(|n| *n >= 100),
            "too few cases with {event}: {hits:?}"
        );
    }
    Ok(())
}
