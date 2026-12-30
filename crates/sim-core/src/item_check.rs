//! Values of items and work centers that need a check, from the records of a trial.
//!
//! Only values that no other result has are here. The stock and the hours of each day come
//! from the charts, and the late days from [crate::late_days].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;

use chrono::{Datelike, Days, NaiveDate};
use mrp_core::{ExtKey, PlannedOrderId, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::{SchedTime, TimeInterval};
use serde::Serialize;

use crate::SimError;
use crate::assign::PlannedLot;
use crate::basis::{CostBasis, per, plus, times};
use crate::calendar::SimClock;
use crate::ids::{JobId, SupplyKey};
use crate::input::{Case, StartData};
use crate::late_days::{DAY_S, LateLine, LateReason, MICROS};
use crate::result::round_stored;
use crate::stock::{add, subtract};
use crate::waits::{WaitReason, Waiting, Waits};
use crate::world::{Sale, World};

/// Days after a plan whose receipts count for the plan change.
const CHANGE_DAYS: u64 = 28;

/// A real order with the receipt date and the units of its plan, which never change.
#[derive(Debug, Clone)]
struct RealOrder {
    node: Arc<PoolNodeKey>,
    /// Absent for an order from before the start.
    placed_on: Option<NaiveDate>,
    receipt_date: NaiveDate,
    units: Decimal,
}

type Receipts = HashMap<(Arc<PoolNodeKey>, NaiveDate), Decimal>;

/// The receipts of a plan and the days that it shows.
#[derive(Debug, Clone)]
struct LastPlan {
    receipts: Receipts,
    /// Last day of the plan for every item. Absent if later sales are unknown to the plan.
    until: Option<NaiveDate>,
    /// Last receipt of each item.
    last_receipts: HashMap<Arc<PoolNodeKey>, NaiveDate>,
}

impl LastPlan {
    /// Whether the plan shows this day of an item.
    ///
    /// Without all sales, the needs of a part end before those of the sold item by all lead
    /// times between them. So only the days up to the last order of the item are sure.
    fn shows(&self, node: &Arc<PoolNodeKey>, day: NaiveDate) -> bool {
        let last = self.until.or_else(|| self.last_receipts.get(node).copied());
        last.is_some_and(|last| day <= last)
    }
}

/// One independent event list per recording, aligned with the original orders.
#[derive(Debug, Clone)]
struct Events {
    rows: Vec<(SupplyKey, Option<SchedTime>)>,
    limit: usize,
}

impl Events {
    fn new(bytes: usize) -> Self {
        Self {
            rows: Vec::new(),
            limit: bytes / size_of::<(SupplyKey, Option<SchedTime>)>(),
        }
    }

    fn push(slot: &mut Option<Self>, id: SupplyKey) {
        let Some(events) = slot else { return };
        let n = events.rows.len();
        if n == events.limit {
            *slot = None;
            return;
        }
        if n == events.rows.capacity() {
            events.rows.reserve_exact(n.max(4).min(events.limit - n));
        }
        events.rows.push((id, None));
    }

    // Real IDs share a growing sequence. Transfers already in transit at opening
    // leave gaps in it. They cannot be reduced.
    fn mark(&mut self, id: SupplyKey, now: SchedTime) {
        let number = |key| match key {
            SupplyKey::Job(j) => j.0,
            SupplyKey::Transfer(t) => t.0,
            SupplyKey::Purchase(p) => p.0,
            SupplyKey::Planned(_) => unreachable!("only real orders can close"),
        };
        let i = self
            .rows
            .binary_search_by_key(&number(id), |row| number(row.0))
            .unwrap_or_else(|_| unreachable!("the real order was recorded"));
        self.rows[i].1 = Some(now);
    }
}

/// The real orders of a trial and the changes between its plans.
#[derive(Debug, Clone, Default)]
pub struct OrderBook {
    real: Vec<RealOrder>,
    reductions: Option<Events>,
    closures: Option<Events>,
    /// Units of the last plan by receipt date, with the real orders.
    last: Option<LastPlan>,
    /// Changed and planned units.
    changes: HashMap<Arc<PoolNodeKey>, (Decimal, Decimal)>,
}

impl OrderBook {
    /// Starts with the open orders.
    pub(crate) fn new(world: &World, limits: (usize, usize)) -> Self {
        let purchases = world.purchases().iter();
        let purchases = purchases.map(|(id, row)| {
            (
                SupplyKey::Purchase(*id),
                &row.node,
                row.receipt_date,
                row.quantity,
            )
        });
        let ordered = world.ordered().iter();
        let ordered = ordered.map(|(id, row)| {
            (
                SupplyKey::Transfer(*id),
                &row.node,
                row.receipt_date,
                row.quantity,
            )
        });
        let jobs = world.jobs().iter();
        let jobs = jobs.map(|(id, row)| {
            (
                SupplyKey::Job(*id),
                &row.node,
                row.receipt_date,
                row.quantity,
            )
        });
        let mut book = Self {
            reductions: Some(Events::new(limits.0)),
            closures: Some(Events::new(limits.1)),
            ..Self::default()
        };
        for (id, node, receipt_date, units) in purchases.chain(ordered).chain(jobs) {
            book.add(id, node, None, receipt_date, units);
        }
        book
    }

    pub(crate) fn discard_events(&mut self) {
        self.reductions = None;
        self.closures = None;
    }

    pub(crate) fn reduced(&mut self, id: SupplyKey, now: SchedTime) {
        if let Some(events) = &mut self.reductions {
            events.mark(id, now);
        }
    }
    pub(crate) fn closed(&mut self, id: SupplyKey, now: SchedTime) {
        if let Some(events) = &mut self.closures {
            events.mark(id, now);
        }
    }

    /// Adds an order with the values of its plan.
    pub(crate) fn add(
        &mut self,
        id: SupplyKey,
        node: &Arc<PoolNodeKey>,
        placed_on: Option<NaiveDate>,
        receipt_date: NaiveDate,
        units: Decimal,
    ) {
        Events::push(&mut self.reductions, id);
        Events::push(&mut self.closures, id);
        self.real.push(RealOrder {
            node: node.clone(),
            placed_on,
            receipt_date,
            units,
        });
    }

    /// Compares a new plan with the last one. The orders of both count with the real ones, so
    /// an order that becomes real is no change. A day that the last plan could not show is no
    /// change either. `until` is the last day that the new plan shows for every item.
    pub(crate) fn planned(
        &mut self,
        date: NaiveDate,
        lots: &BTreeMap<PlannedOrderId, PlannedLot>,
        counted: &Range<NaiveDate>,
        until: Option<NaiveDate>,
        observer: &mut dyn crate::engine::Observer,
    ) -> Result<(), SimError> {
        let mut next = Receipts::new();
        let planned = lots.values();
        let planned = planned.map(|lot| (&lot.node, lot.receipt_date, lot.quantity));
        let real = self.real.iter().filter(|row| row.receipt_date >= date);
        let real = real.map(|row| (&row.node, row.receipt_date, row.units));
        for (node, day, units) in planned.chain(real) {
            let sum = next.entry((node.clone(), day)).or_default();
            *sum = add(*sum, units)?;
        }
        let end = date.checked_add_days(Days::new(CHANGE_DAYS));
        let days = date..end.unwrap_or(NaiveDate::MAX);
        if let Some(last) = &self.last
            && counted.contains(&date)
        {
            let old = last.receipts.iter();
            let shown = |key: &(Arc<PoolNodeKey>, NaiveDate)| {
                days.contains(&key.1) && last.shows(&key.0, key.1)
            };
            for (key, units) in old.filter(|(key, _)| shown(key)) {
                let now = next.get(key).copied().unwrap_or_default();
                let row = self.changes.entry(key.0.clone()).or_default();
                let changed = subtract(now, *units)?.abs();
                row.0 = add(row.0, changed)?;
                observer.plan_change(date, &key.0, changed, *units);
                row.1 = add(row.1, *units)?;
            }
            let new = next.iter().filter(|(key, _)| shown(key));
            for (key, units) in new.filter(|(key, _)| !last.receipts.contains_key(*key)) {
                let row = self.changes.entry(key.0.clone()).or_default();
                row.0 = add(row.0, *units)?;
                observer.plan_change(date, &key.0, *units, Decimal::ZERO);
            }
        }
        let mut last_receipts = HashMap::new();
        for (node, day) in next.keys() {
            let last = last_receipts.entry(node.clone()).or_insert(*day);
            *last = (*day).max(*last);
        }
        self.last = Some(LastPlan {
            receipts: next,
            until,
            last_receipts,
        });
        Ok(())
    }
}

impl TrialRecords<'_> {
    pub(crate) fn activity(&self, facts: &mut crate::recording::Recordings, trial: usize) {
        if let Some(rows) = &mut facts.orders
            && self.order_days(rows, trial).is_none()
        {
            facts.orders = None;
        }
        if let Some(rows) = &mut facts.periods
            && self.periods(rows, trial).is_none()
        {
            facts.periods = None;
        }
    }

    // A reduction follows Ledger::reduced. A midnight end closes the preceding day.
    fn end_day(&self, at: SchedTime) -> Option<NaiveDate> {
        self.clock.date_at(SchedTime((at.0 - 1).max(0))).ok()
    }

    fn periods(&self, out: &mut crate::recording::OrderPeriods, trial: usize) -> Option<()> {
        let period = self.basis.period();
        for (row, &(id, closed)) in self
            .orders
            .real
            .iter()
            .zip(&self.orders.closures.as_ref()?.rows)
        {
            if matches!(id, SupplyKey::Purchase(_)) {
                continue;
            }
            let first = row
                .placed_on
                .unwrap_or(period.first_date())
                .max(period.first_date());
            let last = match closed {
                Some(at) if period.contains_end(at) => self
                    .end_day(at)?
                    .max(row.placed_on.unwrap_or(NaiveDate::MIN)),
                Some(_) => continue,
                None => period.end_date().pred_opt()?,
            };
            if first <= last {
                out.budget.reserve(1, 64)?;
                let rows = &mut out.rows[trial];
                // The 64 bytes cover two slots per interval, even for the first one.
                if rows.len() == rows.capacity() {
                    rows.reserve_exact(rows.len().max(1));
                }
                rows.push((
                    self.basis.costed_position(&row.node)?,
                    order_type(id),
                    first,
                    last,
                ));
            }
        }
        Some(())
    }

    fn order_days(&self, out: &mut crate::recording::OrderDays, trial: usize) -> Option<()> {
        let period = self.basis.period();
        for (row, &(id, reduced)) in self
            .orders
            .real
            .iter()
            .zip(&self.orders.reductions.as_ref()?.rows)
        {
            if let Some(date) = row.placed_on.filter(|d| period.contains_date(*d)) {
                let value = out.day(
                    trial,
                    self.basis.costed_position(&row.node)?,
                    date,
                    order_type(id),
                )?;
                value.orders = value.orders.checked_add(1)?;
                value.quantity = value.quantity.checked_add(row.units)?;
            }
            if let Some(at) = reduced.filter(|t| period.contains_end(*t)) {
                let value = out.day(
                    trial,
                    self.basis.costed_position(&row.node)?,
                    // A replan can create and reduce an order at the same midnight.
                    self.end_day(at)?
                        .max(row.placed_on.unwrap_or(NaiveDate::MIN)),
                    order_type(id),
                )?;
                value.reduced = value.reduced.checked_add(1)?;
            }
        }
        for job in self.waits.jobs.values() {
            for op in &job.operations {
                let date = self.clock.date_at(op.started_at).ok()?;
                if op.setup_s == 0 || !period.contains_date(date) {
                    continue;
                }
                let value = out.day(trial, self.basis.costed_position(&job.node)?, date, "make")?;
                let rate = self.basis.rate_of(&job.item_source_id, op.operation);
                let cost = per(times(rate, op.setup_s.into()).ok()?, 3600.into()).ok()?;
                value.setup_s = value.setup_s.checked_add(i64::try_from(op.setup_s).ok()?)?;
                value.setup_cost = value.setup_cost.checked_add(cost)?;
            }
        }
        Some(())
    }
}

fn order_type(id: SupplyKey) -> &'static str {
    match id {
        SupplyKey::Job(_) => "make",
        SupplyKey::Transfer(_) => "transfer",
        SupplyKey::Purchase(_) => "buy",
        SupplyKey::Planned(_) => unreachable!("only real orders have activity"),
    }
}

/// Values of one item at one site in one trial.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PlaceValues {
    waiting_days: u32,
    orders: u32,
    order_qty: Decimal,
    setup_s: u64,
    setup_cost: Decimal,
    late_deliveries: u32,
    delaying_deliveries: u32,
    planned_qty: Decimal,
    changed_qty: Decimal,
}

/// The values of one trial.
#[derive(Debug, Default)]
pub(crate) struct TrialCheck {
    /// One entry for each place of the basis.
    places: Vec<PlaceValues>,
    /// Average and lowest stock of each place.
    pub(crate) stock: Vec<(Decimal, Decimal)>,
    /// Values by work center and Monday.
    weeks: BTreeMap<(usize, NaiveDate), WeekValues>,
    /// Place and late days of each late line that belong to it, rounded up.
    line_days: Vec<(usize, u32)>,
    /// Place and days late of each late delivery, rounded up.
    delivery_days: Vec<(usize, u32)>,
}

/// Open seconds of a work center in one week and trial, and the late days behind it.
#[derive(Debug, Clone, Copy, Default)]
struct WeekValues {
    waiting: u64,
    stopped: u64,
    held: u64,
    gap: u64,
    late_days_behind: u64,
}

/// An operation by its job and its position in the records of the job.
type Work = (JobId, usize);

/// Intervals of each station.
type PerStation<'a> = BTreeMap<&'a sched_core::ExtKey, Vec<TimeInterval>>;

/// What the stations did in their open time.
struct StationTimes<'a> {
    /// Open time with an operation or a stop, in order.
    blocked: PerStation<'a>,
    /// Open time with a stop, in order.
    stopped: PerStation<'a>,
    /// Start, end and operation in the order of the starts.
    work: BTreeMap<&'a sched_core::ExtKey, Vec<(SchedTime, SchedTime, Work)>>,
}

/// Returns the parts of sorted intervals between two times.
fn within(
    rows: Option<&Vec<TimeInterval>>,
    from: SchedTime,
    until: SchedTime,
) -> impl Iterator<Item = TimeInterval> {
    let rows = rows.map_or(&[][..], Vec::as_slice);
    let first = rows.partition_point(|row| row.end_at <= from);
    let rows = rows[first..].iter();
    let rows = rows.take_while(move |row| row.start_at < until);
    rows.map(move |row| TimeInterval {
        start_at: row.start_at.max(from),
        end_at: row.end_at.min(until),
    })
}

fn seconds(rows: impl Iterator<Item = TimeInterval>) -> u64 {
    rows.map(|row| row.end_at.0.abs_diff(row.start_at.0)).sum()
}

impl StationTimes<'_> {
    /// Returns the last operation that held a station during a wait. Absent if the station was
    /// only free, stopped or closed.
    fn holder(
        &self,
        station: &sched_core::ExtKey,
        from: SchedTime,
        until: SchedTime,
    ) -> Option<Work> {
        let blocked = seconds(within(self.blocked.get(station), from, until));
        if blocked == seconds(within(self.stopped.get(station), from, until)) {
            return None;
        }
        let rows = self.work.get(station)?;
        let last = rows.partition_point(|row| row.0 < until).checked_sub(1)?;
        Some(rows[last]).filter(|row| row.1 > from).map(|row| row.2)
    }
}

/// Waits, orders and late paths at the end of the counted days.
///
/// A sale without an estimated cost has no item row. It still counts in shipment results.
pub(crate) struct TrialRecords<'a> {
    pub(crate) basis: &'a CostBasis,
    pub(crate) clock: &'a SimClock,
    pub(crate) waits: &'a Waits,
    pub(crate) orders: &'a OrderBook,
    pub(crate) sales: &'a [Sale],
    pub(crate) late_lines: &'a [LateLine],
    pub(crate) end_at: SchedTime,
}

fn whole_days(days: u64) -> u32 {
    u32::try_from(days).unwrap_or(u32::MAX)
}

fn monday(date: NaiveDate) -> NaiveDate {
    let days = date.weekday().num_days_from_monday();
    date.checked_sub_days(Days::new(days.into()))
        .unwrap_or(date)
}

/// Merges intervals that touch or overlap.
fn merged(mut rows: Vec<TimeInterval>) -> Vec<TimeInterval> {
    rows.sort_unstable_by_key(|row| (row.start_at, row.end_at));
    let mut merged = Vec::<TimeInterval>::with_capacity(rows.len());
    for row in rows.into_iter().filter(|row| row.start_at < row.end_at) {
        match merged.last_mut() {
            Some(last) if row.start_at <= last.end_at => last.end_at = last.end_at.max(row.end_at),
            _ => merged.push(row),
        }
    }
    merged
}

/// Returns the common time of two sorted lists.
fn common(a: &[TimeInterval], b: &[TimeInterval]) -> Vec<TimeInterval> {
    let mut found = Vec::new();
    let (mut i, mut j) = (0, 0);
    while let (Some(x), Some(y)) = (a.get(i), b.get(j)) {
        let row = TimeInterval {
            start_at: x.start_at.max(y.start_at),
            end_at: x.end_at.min(y.end_at),
        };
        if row.start_at < row.end_at {
            found.push(row);
        }
        if x.end_at <= y.end_at {
            i += 1;
        } else {
            j += 1;
        }
    }
    found
}

impl TrialRecords<'_> {
    /// Calculates the values of the trial.
    ///
    /// # Errors
    ///
    /// Returns an error if an order has no cost, if a time is outside the clock or if a sum is
    /// too large.
    pub(crate) fn check(
        &self,
        days: &mut [crate::recording::CenterDay],
        duplicate: impl FnMut(usize, NaiveDate, u64),
    ) -> Result<TrialCheck, SimError> {
        let mut found = TrialCheck {
            places: vec![PlaceValues::default(); self.basis.places().len()],
            stock: Vec::new(),
            weeks: BTreeMap::new(),
            line_days: Vec::new(),
            delivery_days: Vec::new(),
        };
        self.count_orders(&mut found)?;
        self.count_deliveries(&mut found)?;
        self.count_line_days(&mut found)?;
        self.count_waiting_days(&mut found)?;
        self.count_station_waits(&mut found, days, duplicate)?;
        for row in &mut found.places {
            row.setup_cost = round_stored(row.setup_cost);
        }
        Ok(found)
    }

    fn count_orders(&self, found: &mut TrialCheck) -> Result<(), SimError> {
        let period = self.basis.period();
        let counted = |date: &NaiveDate| period.contains_date(*date);
        let placed = self.orders.real.iter();
        for order in placed.filter(|row| row.placed_on.as_ref().is_some_and(counted)) {
            let row = &mut found.places[self.basis.position(&order.node)?];
            row.orders += 1;
            row.order_qty = add(row.order_qty, order.units)?;
        }
        for (node, (changed, planned)) in &self.orders.changes {
            let row = &mut found.places[self.basis.position(node)?];
            row.changed_qty = add(row.changed_qty, *changed)?;
            row.planned_qty = add(row.planned_qty, *planned)?;
        }
        for job in self.waits.jobs.values() {
            let place = self.basis.position(&job.node)?;
            for operation in &job.operations {
                if !counted(&self.clock.date_at(operation.started_at)?) {
                    continue;
                }
                let rate = self.basis.rate_of(&job.item_source_id, operation.operation);
                let cost = times(rate, operation.setup_s.into())?;
                let row = &mut found.places[place];
                row.setup_s += operation.setup_s;
                row.setup_cost = plus(row.setup_cost, per(cost, Decimal::from(3_600))?)?;
            }
        }
        Ok(())
    }

    // Goods that nobody received before the end of the trial are late too.
    fn count_deliveries(&self, found: &mut TrialCheck) -> Result<(), SimError> {
        let period = self.basis.period();
        let late = [LateReason::LateDelivery, LateReason::LateTransfer];
        let steps = self.late_lines.iter().flat_map(|line| &line.steps);
        let delays = |reasons: &[crate::late_days::ReasonDays]| {
            let mut reasons = reasons.iter();
            reasons.any(|row| row.micros > 0 && late.contains(&row.reason))
        };
        let delaying: BTreeSet<_> = steps
            .filter(|step| delays(&step.reasons))
            .map(|step| step.order)
            .collect();
        let mut count = |node: &PoolNodeKey, order, days| {
            let place = self.basis.position(node)?;
            found.delivery_days.push((place, whole_days(days)));
            let row = &mut found.places[place];
            row.late_deliveries += 1;
            row.delaying_deliveries += u32::from(delaying.contains(&order));
            Ok::<_, SimError>(())
        };
        for (id, row) in &self.waits.purchases {
            if row.arrives_on > row.promised_on && period.contains_date(row.promised_on) {
                let days = (row.arrives_on - row.promised_on).num_days();
                count(&row.node, SupplyKey::Purchase(*id), days.unsigned_abs())?;
            }
        }
        for (id, row) in &self.waits.transfers {
            // An opening transfer can have a promise before the clock starts.
            if row.arrives_at > row.promised_at && period.contains_arrival(row.promised_at) {
                let seconds = row.arrives_at.0.abs_diff(row.promised_at.0);
                count(&row.node, SupplyKey::Transfer(*id), seconds.div_ceil(DAY_S))?;
            }
        }
        Ok(())
    }

    fn count_line_days(&self, found: &mut TrialCheck) -> Result<(), SimError> {
        for line in self.late_lines {
            let mut sums = BTreeMap::<usize, u64>::new();
            for (node, micros) in line.item_micros() {
                // Uncosted sales still have late days but no item check row.
                if let Some(place) = self.basis.costed_position(node) {
                    *sums.entry(place).or_default() += micros;
                }
            }
            let days = sums.into_iter().filter(|(_, micros)| *micros > 0);
            let days = days.map(|(place, micros)| (place, whole_days(micros.div_ceil(MICROS))));
            found.line_days.extend(days);
        }
        Ok(())
    }

    // The last missing part of an operation and the last goods of a transfer or a sale count.
    fn count_waiting_days(&self, found: &mut TrialCheck) -> Result<(), SimError> {
        let mut days = BTreeSet::new();
        let mut count = |node: &PoolNodeKey, from: SchedTime, until: SchedTime| {
            let from = from.max(SchedTime(0));
            if from < until {
                // A sale can wait for an item outside the cost basis.
                let Some(place) = self.basis.costed_position(node) else {
                    return Ok(());
                };
                let last = self.clock.date_at(SchedTime(until.0 - 1))?;
                let dates = self.clock.date_at(from)?.iter_days();
                let dates = dates.take_while(|date| *date <= last);
                let counted = dates.filter(|date| self.basis.period().contains_date(*date));
                days.extend(counted.map(|date| (place, date)));
            }
            Ok::<_, SimError>(())
        };
        for row in self.waits.jobs.values().flat_map(|job| &job.operations) {
            if let Some(part) = &row.part {
                let from = Some(row.released_at).max(row.previous_at);
                count(&part.node, from.unwrap_or(row.released_at), part.usable_at)?;
            }
        }
        for row in self.waits.transfers.values() {
            if let Some((goods, planned_at)) = row.goods.as_ref().zip(row.planned_at) {
                count(&goods.node, planned_at, goods.usable_at)?;
            }
        }
        for (id, goods) in &self.waits.sales {
            let need_date = self.sales[id.0].order.need_date;
            count(&goods.node, self.clock.midnight(need_date), goods.usable_at)?;
        }
        for wait in self.waits.open.values() {
            if let Some(node) = &wait.part {
                count(node, wait.since, self.end_at)?;
            }
        }
        for (place, _) in days {
            found.places[place].waiting_days += 1;
        }
        Ok(())
    }

    fn in_open_time<'b>(&self, busy: &PerStation<'b>) -> PerStation<'b> {
        let rows = busy.iter().map(|(station, rows)| {
            let open = common(&merged(rows.clone()), self.basis.open_of(station));
            (*station, open)
        });
        rows.collect()
    }

    fn station_times(&self) -> StationTimes<'_> {
        let mut busy = PerStation::new();
        for (station, stop) in &self.waits.stops {
            busy.entry(station).or_default().push(*stop);
        }
        let stopped = self.in_open_time(&busy);
        let mut work = BTreeMap::<_, Vec<_>>::new();
        for (id, job) in &self.waits.jobs {
            for (place, row) in job.operations.iter().enumerate() {
                if let Some(station) = &row.station {
                    let (start_at, end_at) = (row.started_at, row.ended_at.unwrap_or(self.end_at));
                    let entry = work.entry(station).or_default();
                    entry.push((start_at, end_at, (*id, place)));
                    let entry = busy.entry(station).or_default();
                    entry.push(TimeInterval { start_at, end_at });
                }
            }
        }
        for rows in work.values_mut() {
            rows.sort_unstable();
        }
        StationTimes {
            blocked: self.in_open_time(&busy),
            stopped,
            work,
        }
    }

    // Open seconds in which ready work waited while other work or a stop held its station, and
    // the open seconds of the stations without both.
    fn count_station_waits(
        &self,
        found: &mut TrialCheck,
        days: &mut [crate::recording::CenterDay],
        mut duplicate: impl FnMut(usize, NaiveDate, u64),
    ) -> Result<(), SimError> {
        let times = self.station_times();
        let first = self.basis.period().first_date();
        let count = days.len() / self.basis.work_centers().len().max(1);
        let index = |center: usize, date: NaiveDate| {
            center * count
                + usize::try_from((date - first).num_days())
                    .unwrap_or_else(|_| unreachable!("a counted day follows the start"))
        };
        for station in self.basis.stations() {
            let mut weekly = BTreeMap::<_, u64>::new();
            let mut gaps = BTreeMap::<_, u64>::new();
            for row in self.basis.open_of(station) {
                self.by_week(*row, |week, seconds| {
                    *weekly.entry(week).or_default() += seconds
                })?;
                self.by_day(*row, |day, seconds| {
                    *gaps.entry(day).or_default() += seconds
                })?;
            }
            for row in times.blocked.get(station).into_iter().flatten() {
                self.by_week(*row, |week, seconds| {
                    *weekly.entry(week).or_default() -= seconds
                })?;
                self.by_day(*row, |day, seconds| {
                    *gaps.entry(day).or_default() -= seconds
                })?;
            }
            for center in self.basis.centers_of(station) {
                for (week, gap) in &weekly {
                    found.weeks.entry((*center, *week)).or_default().gap += gap;
                }
                for (day, gap) in &gaps {
                    if let Some(d) = days.get_mut(index(*center, *day)) {
                        d.gap += gap;
                    }
                }
                let first_center = Some(center) == self.basis.centers_of(station).iter().min();
                for row in times.stopped.get(station).into_iter().flatten() {
                    self.by_day(*row, |day, seconds| {
                        if let Some(d) = days.get_mut(index(*center, day)) {
                            d.stopped += seconds;
                            if first_center {
                                d.stopped_once += seconds;
                            }
                        }
                    })?;
                    self.by_week(*row, |week, seconds| {
                        found.weeks.entry((*center, week)).or_default().stopped += seconds;
                        if !first_center {
                            duplicate(*center, week, seconds);
                        }
                    })?;
                }
            }
        }
        let started = self.waits.jobs.values().flat_map(|job| {
            job.operations.iter().filter_map(|row| {
                let wait = (row.open_at, row.started_at);
                Some((
                    &job.item_source_id,
                    row.operation,
                    row.station.as_ref()?,
                    wait,
                ))
            })
        });
        let open = self.waits.open.iter().filter_map(|(waiting, wait)| {
            let source = match waiting {
                Waiting::Job(id) => &self.waits.jobs.get(id)?.item_source_id,
                Waiting::Lot(id) => self.waits.lots.get(id)?,
                Waiting::Transfer(_) | Waiting::Sale(_) => return None,
            };
            let (station, operation) = wait.station.as_ref()?;
            let ready = wait.reason == WaitReason::Station;
            ready.then_some((source, *operation, station, (wait.since, self.end_at)))
        });
        for (source, operation, station, (from, until)) in started.chain(open) {
            let Some(center) = self.basis.center_position(source, operation) else {
                continue;
            };
            for row in within(times.blocked.get(station), from, until) {
                self.by_day(row, |day, seconds| {
                    if let Some(d) = days.get_mut(index(center, day)) {
                        d.waiting += seconds;
                    }
                })?;
                self.by_week(row, |week, seconds| {
                    let row = found.weeks.entry((center, week)).or_default();
                    row.waiting += seconds;
                    row.held += seconds;
                })?;
            }
            for row in within(times.stopped.get(station), from, until) {
                self.by_week(row, |week, seconds| {
                    found.weeks.entry((center, week)).or_default().held -= seconds;
                })?;
            }
        }
        for line in self.late_lines {
            let last = line.shipped_at.unwrap_or(self.end_at);
            let last = self.clock.date_at(SchedTime(last.0 - 1))?;
            let need = last.checked_sub_days(Days::new(line.late_days.into()));
            let week = monday(need.unwrap_or(last));
            for center in self.centers_behind(line, &times) {
                let row = found.weeks.entry((center, week)).or_default();
                row.late_days_behind += u64::from(line.late_days);
            }
        }
        Ok(())
    }

    /// Finds the work centers at which a late sale waited for other jobs.
    ///
    /// At a wait behind another job, the way goes on with this job and what it waited for. The
    /// work centers of the steps with booked days count too.
    fn centers_behind(&self, line: &LateLine, times: &StationTimes<'_>) -> BTreeSet<usize> {
        let mut centers = BTreeSet::new();
        for step in &line.steps {
            let waits = step
                .reasons
                .iter()
                .any(|row| row.micros > 0 && row.reason == LateReason::StationWait);
            if let (true, Some((source, operation)), Some(from)) =
                (waits, &step.operation, step.start_at)
                && let Some(station) = self.station_of(step.order, *operation)
                && times.holder(station, from, step.end_at).is_some()
            {
                centers.extend(self.basis.center_position(source, *operation));
            }
        }
        let mut next = line.steps.last().and_then(|step| match step.order {
            // The next operation can still wait for its station.
            SupplyKey::Job(id) => self.last_work(id, times, &mut centers),
            // The step of the lot has its work center already.
            SupplyKey::Planned(id) => {
                let wait = self.waits.open.get(&Waiting::Lot(id))?;
                times.holder(&wait.station.as_ref()?.0, wait.since, self.end_at)
            }
            order => self.work_before(order),
        });
        let mut known = BTreeSet::new();
        while let Some((id, place)) = next.filter(|work| known.insert(*work)) {
            let job = &self.waits.jobs[&id];
            let row = &job.operations[place];
            let holder = row.station.as_ref();
            let holder =
                holder.and_then(|station| times.holder(station, row.open_at, row.started_at));
            if holder.is_some() {
                centers.extend(
                    self.basis
                        .center_position(&job.item_source_id, row.operation),
                );
                next = holder;
                continue;
            }
            next = match (row.ready_reason(), &row.part) {
                (WaitReason::Part, Some(goods)) => {
                    goods.order.and_then(|order| self.work_before(order))
                }
                (WaitReason::PreviousOperation, _) => place.checked_sub(1).map(|place| (id, place)),
                _ => None,
            };
        }
        centers
    }

    fn station_of(&self, order: SupplyKey, operation: usize) -> Option<&sched_core::ExtKey> {
        let waiting = |key| Some(&self.waits.open.get(&key)?.station.as_ref()?.0);
        match order {
            SupplyKey::Job(id) => {
                let mut rows = self.waits.jobs.get(&id)?.operations.iter();
                let started = rows.find(|row| row.operation == operation);
                started.map_or_else(|| waiting(Waiting::Job(id)), |row| row.station.as_ref())
            }
            SupplyKey::Planned(id) => waiting(Waiting::Lot(id)),
            SupplyKey::Transfer(_) | SupplyKey::Purchase(_) => None,
        }
    }

    /// Returns the last operation of a job, or the job before its next operation at the station.
    fn last_work(
        &self,
        id: JobId,
        times: &StationTimes<'_>,
        centers: &mut BTreeSet<usize>,
    ) -> Option<Work> {
        let job = self.waits.jobs.get(&id)?;
        let wait = self.waits.open.get(&Waiting::Job(id));
        if let Some(wait) = wait.filter(|wait| wait.reason == WaitReason::Station)
            && let Some((station, operation)) = &wait.station
            && let Some(holder) = times.holder(station, wait.since, self.end_at)
        {
            centers.extend(self.basis.center_position(&job.item_source_id, *operation));
            return Some(holder);
        }
        Some((id, job.operations.len().checked_sub(1)?))
    }

    /// Follows transfers back to the last operation of a job. Absent for a purchase.
    fn work_before(&self, mut order: SupplyKey) -> Option<Work> {
        loop {
            order = match order {
                SupplyKey::Job(id) => {
                    let rows = self.waits.jobs.get(&id)?.operations.len();
                    return Some((id, rows.checked_sub(1)?));
                }
                SupplyKey::Transfer(id) => {
                    let row = self.waits.transfers.get(&id)?;
                    let goods = row.goods.as_ref()?;
                    // Otherwise the transfer waited only for its planned departure.
                    row.planned_at.filter(|at| goods.usable_at > *at)?;
                    goods.order?
                }
                SupplyKey::Purchase(_) | SupplyKey::Planned(_) => return None,
            };
        }
    }

    // Weekly checks have always used the later midnight. Daily charts use the first.
    fn by_week(
        &self,
        row: TimeInterval,
        mut count: impl FnMut(NaiveDate, u64),
    ) -> Result<(), SimError> {
        let period = self.basis.period();
        let mut from = row.start_at.max(period.counted_from());
        let until = row.end_at.min(period.end_at());
        while from < until {
            let week = monday(self.clock.date_at(from)?);
            let next = week
                .checked_add_days(Days::new(7))
                .unwrap_or(NaiveDate::MAX);
            let end = self.clock.midnight(next).min(until);
            // Never stands still, also not at a repeated midnight.
            let end = if end > from { end } else { until };
            count(week, end.0.abs_diff(from.0));
            from = end;
        }
        Ok(())
    }

    /// Cuts the counted part of an interval at the end of each day.
    fn by_day(
        &self,
        row: TimeInterval,
        mut count: impl FnMut(NaiveDate, u64),
    ) -> Result<(), SimError> {
        let period = self.basis.period();
        let mut from = row.start_at.max(period.counted_from());
        let until = row.end_at.min(period.end_at());
        while from < until {
            let day = self.clock.date_at(from)?;
            let next = day.checked_add_days(Days::new(1)).unwrap_or(NaiveDate::MAX);
            let end = self.clock.day(next)?.first_midnight_at.min(until);
            // Never stands still, also not at a repeated midnight.
            let end = if end > from { end } else { until };
            count(day, end.0.abs_diff(from.0));
            from = end;
        }
        Ok(())
    }
}

/// Values of an item at a site over all trials of a case. The field names are the column names
/// of `sim_item_check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemCheckRow {
    /// Number of the policy, from one.
    pub policy_number: u32,
    /// Number of the condition, from one.
    pub condition_number: u32,
    /// The item.
    pub item_id: ExtKey,
    /// The site.
    pub site_location_id: ExtKey,
    /// Whether the site makes the item.
    pub made: bool,
    /// Standard cost of one unit.
    pub standard_cost: Decimal,
    /// Average usable stock, the mean of the trials.
    pub stock_qty: Decimal,
    /// Lowest stock of each trial, then the value at 10 percent of the trials.
    pub untouched_qty: Decimal,
    /// Dates on which work or a sale waited for the item, over all trials.
    pub waiting_days: u32,
    /// Orders of the counted days, over all trials.
    pub orders: u32,
    /// Units of these orders.
    pub order_qty: Decimal,
    /// Setup of the operations that started on the counted days, over all trials.
    pub setup_seconds: u64,
    /// Its cost at the rates of the work centers.
    pub setup_cost: Decimal,
    /// Late purchases and transfers with a promised date in the counted days, over all trials.
    pub late_deliveries: u32,
    /// Those of them that delayed a sale.
    pub delaying_deliveries: u32,
    /// Units of the next 28 days in all plans before the last one, over all trials.
    pub planned_qty: Decimal,
    /// Units of these days that changed in the next plan.
    pub changed_qty: Decimal,
    /// Average units of one day in the common pool, not rounded.
    pub daily_demand: Decimal,
    /// Late days of a line that belong to the item, rounded up, at 90 percent of these lines
    /// in all trials. 0 without such a line.
    pub late_days_p90: u32,
    /// Days late of a late delivery, rounded up, at 90 percent of the late deliveries of all
    /// trials. 0 without one.
    pub delivery_days_late_p90: u32,
}

/// Seconds of a work center in one week, with one element for each trial. The field names are
/// the column names of `sim_center_week`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CenterWeekRow {
    /// Number of the policy, from one.
    pub policy_number: u32,
    /// Number of the condition, from one.
    pub condition_number: u32,
    /// The work center.
    pub work_center_id: ExtKey,
    /// The Monday of the week.
    pub week: NaiveDate,
    /// Open seconds in which ready work waited while its station was busy or stopped, summed
    /// over the waiting operations.
    pub waiting_seconds: Vec<u64>,
    /// Open seconds in which its stations were stopped.
    pub stop_open_seconds: Vec<u64>,
    /// The waiting seconds in which other work was on the station, without the stops.
    pub held_seconds: Vec<u64>,
    /// Open seconds of its stations without work and without a stop.
    pub gap_seconds: Vec<u64>,
    /// Late days of the sales with a need date in the week whose way back waits here behind
    /// another job. A sale counts at each such work center, so nobody can add them.
    pub late_days_behind: Vec<u64>,
}

#[derive(Debug, Default)]
struct PlaceSum {
    values: PlaceValues,
    stock: Decimal,
    // The lowest tenth of the trials in rising order.
    lowest: Vec<Decimal>,
    line_days: DayCounts,
    delivery_days: DayCounts,
}

/// How often each number of days occurs.
#[derive(Debug, Default)]
struct DayCounts(BTreeMap<u32, usize>);

impl DayCounts {
    fn add(&mut self, days: u32) {
        *self.0.entry(days).or_default() += 1;
    }

    /// Returns the value with the number ceil(90 * n / 100) of n values, or 0 without one.
    fn p90(&self) -> u32 {
        let all: usize = self.0.values().sum();
        let mut left = (90 * all).div_ceil(100);
        let mut rows = self.0.iter();
        let found = rows.find(|(_, count)| {
            left = left.saturating_sub(**count);
            left == 0
        });
        found.map_or(0, |(days, _)| *days)
    }
}

#[derive(Debug)]
struct DuplicateStops {
    budget: crate::recording::Budget,
    trials: usize,
    rows: BTreeMap<(usize, NaiveDate), Vec<i64>>,
}

/// Sums of one case. The order of the trials does not change them.
#[derive(Debug, Default)]
pub(crate) struct CheckSums {
    duplicates: Option<DuplicateStops>,
    places: Vec<PlaceSum>,
    weeks: BTreeMap<(usize, NaiveDate), Vec<WeekValues>>,
}

impl CheckSums {
    pub(crate) fn start_stops(&mut self, budget: crate::recording::Budget, trials: usize) {
        self.duplicates = Some(DuplicateStops {
            budget,
            trials,
            rows: BTreeMap::new(),
        });
    }

    pub(crate) fn duplicate(&mut self, center: usize, week: NaiveDate, trial: usize, seconds: u64) {
        let Some(stops) = &mut self.duplicates else {
            return;
        };
        let row = match stops.rows.entry((center, week)) {
            std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::btree_map::Entry::Vacant(e) => {
                // Reserve the tree entry, output tuple and all trials before allocating.
                if stops
                    .budget
                    .reserve(stops.trials, 512 + 8 * stops.trials)
                    .is_none()
                {
                    self.duplicates = None;
                    return;
                }
                e.insert(vec![0; stops.trials])
            }
        };
        row[trial] +=
            i64::try_from(seconds).unwrap_or_else(|_| unreachable!("a stop fits in the run"));
    }

    pub(crate) fn shared_stops(&mut self) -> Option<Vec<(usize, NaiveDate, Vec<i64>)>> {
        let stops = self.duplicates.take()?;
        let mut rows = Vec::with_capacity(stops.rows.len());
        for (key, mut duplicates) in stops.rows {
            for (value, week) in duplicates.iter_mut().zip(&self.weeks[&key]) {
                *value = i64::try_from(week.stopped).ok()?.checked_sub(*value)?;
            }
            rows.push((key.0, key.1, duplicates));
        }
        Some(rows)
    }

    /// Adds a trial by its position.
    pub(crate) fn add(
        &mut self,
        (trial, trials): (usize, usize),
        found: TrialCheck,
    ) -> Result<(), SimError> {
        self.places
            .resize_with(found.places.len(), PlaceSum::default);
        for ((sum, row), (average, lowest)) in
            self.places.iter_mut().zip(found.places).zip(found.stock)
        {
            sum.stock = add(sum.stock, average)?;
            let place = sum.lowest.partition_point(|known| *known <= lowest);
            sum.lowest.insert(place, lowest);
            sum.lowest.truncate(trials.div_ceil(10));
            let all = &mut sum.values;
            all.waiting_days += row.waiting_days;
            all.orders += row.orders;
            all.order_qty = add(all.order_qty, row.order_qty)?;
            all.setup_s += row.setup_s;
            all.setup_cost = add(all.setup_cost, row.setup_cost)?;
            all.late_deliveries += row.late_deliveries;
            all.delaying_deliveries += row.delaying_deliveries;
            all.planned_qty = add(all.planned_qty, row.planned_qty)?;
            all.changed_qty = add(all.changed_qty, row.changed_qty)?;
        }
        for (place, days) in found.line_days {
            self.places[place].line_days.add(days);
        }
        for (place, days) in found.delivery_days {
            self.places[place].delivery_days.add(days);
        }
        for (key, seconds) in found.weeks {
            let row = self.weeks.entry(key);
            row.or_insert_with(|| vec![WeekValues::default(); trials])[trial] = seconds;
        }
        Ok(())
    }

    /// Returns the rows of the case. An item without stock and without any other value has none.
    pub(crate) fn rows(
        self,
        data: &StartData,
        case: Case,
        trials: usize,
    ) -> Result<(Vec<ItemCheckRow>, Vec<CenterWeekRow>), SimError> {
        let (policy_number, condition_number) = case.numbers();
        let basis = &data.basis;
        let demand = &data.conditions[case.condition].demand;
        let mut items = Vec::new();
        for (place, sum) in basis.places().iter().zip(self.places) {
            let values = sum.values;
            if sum.stock.is_zero() && values == PlaceValues::default() {
                continue;
            }
            items.push(ItemCheckRow {
                policy_number,
                condition_number,
                item_id: place.node.item_id.clone(),
                site_location_id: place.node.site_location_id.clone(),
                made: place.made,
                standard_cost: place.standard,
                stock_qty: round_stored(per(sum.stock, trials.into())?),
                untouched_qty: sum.lowest.last().copied().unwrap_or_default(),
                waiting_days: values.waiting_days,
                orders: values.orders,
                order_qty: values.order_qty,
                setup_seconds: values.setup_s,
                setup_cost: values.setup_cost,
                late_deliveries: values.late_deliveries,
                delaying_deliveries: values.delaying_deliveries,
                planned_qty: values.planned_qty,
                changed_qty: values.changed_qty,
                daily_demand: demand.of_day(&place.node),
                late_days_p90: sum.line_days.p90(),
                delivery_days_late_p90: sum.delivery_days.p90(),
            });
        }
        let centers = basis.work_centers();
        let weeks = self.weeks.into_iter().map(|((center, week), rows)| {
            let of = |read: fn(&WeekValues) -> u64| rows.iter().map(read).collect();
            CenterWeekRow {
                policy_number,
                condition_number,
                work_center_id: centers[center].id.clone(),
                week,
                waiting_seconds: of(|row| row.waiting),
                stop_open_seconds: of(|row| row.stopped),
                held_seconds: of(|row| row.held),
                gap_seconds: of(|row| row.gap),
                late_days_behind: of(|row| row.late_days_behind),
            }
        });
        Ok((items, weeks.collect()))
    }
}

#[cfg(test)]
mod daily_tests {
    use super::*;
    use crate::basis::{Period, StationCalendar};
    use crate::fixture::{clock, midnight, settings};
    use crate::recording::CenterDay;

    #[test]
    fn a_new_receipt_counts_only_within_previous_visibility() -> Result<(), SimError> {
        use crate::fixture::{date, node};
        #[derive(Default)]
        struct Changes(Vec<(NaiveDate, Decimal, Decimal)>);
        impl crate::engine::Observer for Changes {
            fn plan_change(
                &mut self,
                date: NaiveDate,
                _: &PoolNodeKey,
                changed: Decimal,
                planned: Decimal,
            ) {
                self.0.push((date, changed, planned));
            }
        }
        let mut changes = Changes::default();
        let mut book = OrderBook::default();
        let item = Arc::new(node("wheel", "east"));
        let days = date(1)..date(9);
        let lots = BTreeMap::new();
        book.add(SupplyKey::Job(JobId(1)), &item, None, date(3), 7.into());
        book.planned(date(0), &lots, &days, Some(date(5)), &mut changes)?;
        book.real[0].units = 4.into();
        book.add(SupplyKey::Job(JobId(2)), &item, None, date(4), 6.into());
        book.add(SupplyKey::Job(JobId(3)), &item, None, date(6), 8.into());
        book.planned(date(1), &lots, &days, Some(date(6)), &mut changes)?;
        assert_eq!(
            changes.0,
            vec![(date(1), 3.into(), 7.into()), (date(1), 6.into(), 0.into())]
        );
        Ok(())
    }

    #[test]
    fn opening_transfer_reduced_at_midnight() -> Result<(), Box<dyn std::error::Error>> {
        use crate::fixture::date;
        use crate::recording::{Allowances, Budget, Recordings};
        use crate::world::{Opening, OrderedTransfer};
        let clock = clock(8, &[]);
        let mut run = settings(4, &["base"]);
        run.warm_up_days = 1;
        let period = Period::new(&clock, &run)?;
        let mut b = mrp_core::fixture::SnapshotBuilder::default();
        let node = Arc::new(b.item("gear"));
        let source = b.buy(&node, 1);
        let snapshot = b.build();
        let mut input = cost_core::CostInput::default();
        input.unit_costs.insert(node.item_id.clone(), Decimal::ONE);
        let costs = cost_core::standard_costs(&snapshot, &input)?;
        let basis = CostBasis::new(&snapshot, &input.unit_costs, &costs, &[], period)?;
        let world = World::new(Opening {
            ordered: vec![(
                "open".into(),
                OrderedTransfer {
                    node,
                    quantity: 10.into(),
                    count: 0,
                    reduced: false,
                    item_source_id: source,
                    origin_site_location_id: ExtKey("west".into()),
                    mrp_dates: None,
                    release_date: date(0),
                    receipt_date: date(4),
                },
            )],
            ..Opening::default()
        })?;
        let mut orders = OrderBook::new(&world, (1024, 1024));
        let id = SupplyKey::Transfer(crate::ids::TransferId(1));
        orders.reduced(id, midnight(3));
        orders.closed(id, midnight(4));
        let job = SupplyKey::Job(JobId(2));
        orders.add(
            job,
            &orders.real[0].node.clone(),
            Some(date(3)),
            date(4),
            10.into(),
        );
        orders.reduced(job, midnight(3));
        orders.closed(job, midnight(3));
        let records = TrialRecords {
            basis: &basis,
            clock: &clock,
            waits: &Waits::default(),
            orders: &orders,
            sales: &[],
            late_lines: &[],
            end_at: midnight(5),
        };
        for (orders_fit, periods_fit) in [(true, true), (false, true), (true, false)] {
            let mut facts = Recordings::default();
            let mut limits = Allowances::new(1);
            if !orders_fit {
                limits.orders = Budget::new(0, 1024, 1);
            }
            if !periods_fit {
                limits.periods = Budget::new(1, 0, 1);
            }
            facts.start(limits, 1, 0, None);
            records.activity(&mut facts, 0);
            assert_eq!(facts.orders.is_some(), orders_fit);
            assert_eq!(facts.periods.is_some(), periods_fit);
            if let Some(days) = facts.orders {
                assert_eq!(days.rows.len(), 2);
                let new = days
                    .rows
                    .get(&(0, date(3), "make"))
                    .ok_or("midnight reduction preceded placement")?[0];
                assert_eq!((new.orders, new.reduced, new.quantity), (1, 1, 10.into()));
                let day = days.rows[&(0, date(2), "transfer")][0];
                assert_eq!((day.orders, day.reduced), (0, 1));
            }
            if let Some(periods) = facts.periods {
                assert_eq!(
                    periods.rows[0],
                    [
                        (0, "transfer", date(1), date(3)),
                        (0, "make", date(3), date(3))
                    ]
                );
            }
        }
        Ok(())
    }

    #[test]
    fn shared_repair_crosses_midnight_and_closed_shifts() -> Result<(), SimError> {
        let clock = clock(5, &[]);
        let period = Period::new(&clock, &settings(3, &["base"]))?;
        let span = |a: i64, b: i64| TimeInterval {
            start_at: SchedTime(a * 3600),
            end_at: SchedTime(b * 3600),
        };
        let station = sched_core::ExtKey("press".into());
        let mut stations = ["a", "b"]
            .map(|name| StationCalendar {
                station: station.clone(),
                work_center_id: ExtKey(name.into()),
                open: vec![span(16, 26), span(54, 62)],
            })
            .to_vec();
        stations.push(StationCalendar {
            station: sched_core::ExtKey("closed".into()),
            work_center_id: ExtKey("c".into()),
            open: vec![],
        });
        let basis = CostBasis::new(
            &mrp_core::fixture::SnapshotBuilder::default().build(),
            &BTreeMap::new(),
            &cost_core::StandardCosts::default(),
            &stations,
            period,
        )?;
        let mut waits = Waits::default();
        waits.stops.push((station, span(22, 57)));
        let mut days = [CenterDay::default(); 9];
        let check = TrialRecords {
            basis: &basis,
            clock: &clock,
            waits: &waits,
            orders: &OrderBook::default(),
            sales: &[],
            late_lines: &[],
            end_at: midnight(3),
        }
        .check(&mut days, |_, _, _| {})?;
        for center in 0..2 {
            let rows = &days[center * 3..center * 3 + 3];
            assert_eq!(
                rows.iter().map(|d| d.stopped).collect::<Vec<_>>(),
                [7200, 7200, 10800]
            );
            assert_eq!(
                rows.iter().map(|d| d.gap).collect::<Vec<_>>(),
                [21600, 0, 18000]
            );
            assert_eq!(check.weeks[&(center, period.first_date())].stopped, 25200);
        }
        assert_eq!(days.iter().map(|d| d.stopped_once).sum::<u64>(), 25200);
        assert!(days[6..].iter().all(|d| d.stopped + d.gap + d.waiting == 0));
        Ok(())
    }

    #[test]
    fn weekly_storage_excludes_optional_stops() {
        let mut sums = CheckSums::default();
        sums.start_stops(crate::recording::Budget::new(2, 1024, 1), 2);
        sums.duplicate(1, crate::fixture::date(0), 0, 3600);
        assert!(sums.duplicates.is_some());
        sums.duplicate(2, crate::fixture::date(0), 1, 3600);
        assert!(sums.duplicates.is_none());
        assert_eq!(size_of::<WeekValues>(), 5 * size_of::<u64>());
    }

    #[test]
    fn real_orders_exclude_optional_events() {
        let mut events = Some(Events::new(size_of::<(SupplyKey, Option<SchedTime>)>()));
        Events::push(&mut events, SupplyKey::Job(JobId(1)));
        assert_eq!(events.as_ref().map(|e| e.rows.capacity()), Some(1));
        Events::push(&mut events, SupplyKey::Job(JobId(2)));
        assert!(events.is_none());
        assert_eq!(
            size_of::<RealOrder>(),
            size_of::<(Arc<PoolNodeKey>, Option<NaiveDate>, NaiveDate, Decimal)>()
        );
    }

    #[test]
    fn repeated_monday_preserves_weekly_gap() -> Result<(), SimError> {
        use crate::fixture::date;
        let mut dates = clock(10, &[]).days().to_vec();
        dates[7].first_midnight_at.0 -= 3600;
        let clock = SimClock::new(date(0), dates, BTreeMap::new())?;
        let period = Period::new(&clock, &settings(9, &["base"]))?;
        let station = StationCalendar {
            station: sched_core::ExtKey("press".into()),
            work_center_id: ExtKey("a".into()),
            open: vec![TimeInterval {
                start_at: SchedTime(midnight(7).0 - 7200),
                end_at: SchedTime(midnight(7).0 + 3600),
            }],
        };
        let basis = CostBasis::new(
            &mrp_core::fixture::SnapshotBuilder::default().build(),
            &BTreeMap::new(),
            &cost_core::StandardCosts::default(),
            &[station],
            period,
        )?;
        let mut days = [CenterDay::default(); 9];
        let check = TrialRecords {
            basis: &basis,
            clock: &clock,
            waits: &Waits::default(),
            orders: &OrderBook::default(),
            sales: &[],
            late_lines: &[],
            end_at: midnight(9),
        }
        .check(&mut days, |_, _, _| {})?;
        assert_eq!((days[6].gap, days[7].gap), (3600, 7200));
        assert_eq!(
            (
                check.weeks[&(0, date(0))].gap,
                check.weeks[&(0, date(7))].gap
            ),
            (7200, 3600)
        );
        Ok(())
    }
}
