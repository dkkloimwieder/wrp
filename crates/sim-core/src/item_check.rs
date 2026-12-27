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
use crate::ids::SupplyKey;
use crate::input::{Case, StartData};
use crate::late_days::{DAY_S, LateLine, LateReason, MICROS};
use crate::result::round_stored;
use crate::settings::ItemGroup;
use crate::stock::{add, subtract};
use crate::waits::{WaitReason, Waits};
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

/// The real orders of a trial and the changes between its plans.
#[derive(Debug, Clone, Default)]
pub struct OrderBook {
    real: Vec<RealOrder>,
    /// Units of the last plan by receipt date, with the real orders.
    last: Option<Receipts>,
    /// Changed and planned units.
    changes: HashMap<Arc<PoolNodeKey>, (Decimal, Decimal)>,
}

impl OrderBook {
    /// Starts with the open orders.
    pub(crate) fn new(world: &World) -> Self {
        let purchases = world.purchases().values();
        let purchases = purchases.map(|row| (&row.node, row.receipt_date, row.quantity));
        let ordered = world.ordered().values();
        let ordered = ordered.map(|row| (&row.node, row.receipt_date, row.quantity));
        let jobs = world.jobs().values();
        let jobs = jobs.map(|row| (&row.node, row.receipt_date, row.quantity));
        let mut book = Self::default();
        for (node, receipt_date, units) in purchases.chain(ordered).chain(jobs) {
            book.add(node, None, receipt_date, units);
        }
        book
    }

    /// Adds an order with the values of its plan.
    pub(crate) fn add(
        &mut self,
        node: &Arc<PoolNodeKey>,
        placed_on: Option<NaiveDate>,
        receipt_date: NaiveDate,
        units: Decimal,
    ) {
        self.real.push(RealOrder {
            node: node.clone(),
            placed_on,
            receipt_date,
            units,
        });
    }

    /// Compares a new plan with the last one. The orders of both count with the real ones, so
    /// an order that becomes real is no change.
    pub(crate) fn planned(
        &mut self,
        date: NaiveDate,
        lots: &BTreeMap<PlannedOrderId, PlannedLot>,
        counted: &Range<NaiveDate>,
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
            for (key, units) in last.iter().filter(|(key, _)| days.contains(&key.1)) {
                let now = next.get(key).copied().unwrap_or_default();
                let row = self.changes.entry(key.0.clone()).or_default();
                row.0 = add(row.0, subtract(now, *units)?.abs())?;
                row.1 = add(row.1, *units)?;
            }
            let new = next.iter().filter(|(key, _)| days.contains(&key.1));
            for (key, units) in new.filter(|(key, _)| !last.contains_key(*key)) {
                let row = self.changes.entry(key.0.clone()).or_default();
                row.0 = add(row.0, *units)?;
            }
        }
        self.last = Some(next);
        Ok(())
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
    /// Waiting and stopped open seconds by work center and Monday.
    weeks: BTreeMap<(usize, NaiveDate), [u64; 2]>,
    /// Place and late days of each late line that belong to it, rounded up.
    line_days: Vec<(usize, u32)>,
    /// Place and days late of each late delivery, rounded up.
    delivery_days: Vec<(usize, u32)>,
}

/// What a trial left behind.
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
    /// Returns an error if an item has no cost, if a time is outside the clock or if a sum is
    /// too large.
    pub(crate) fn check(&self) -> Result<TrialCheck, SimError> {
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
        self.count_station_waits(&mut found)?;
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
            let late = row.arrives_at > row.promised_at && row.promised_at < self.end_at;
            if late && period.contains_date(self.clock.date_at(row.promised_at)?) {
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
                *sums.entry(self.basis.position(node)?).or_default() += micros;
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
                let place = self.basis.position(node)?;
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

    // Open seconds in which ready work waited while other work or a stop held its station.
    fn count_station_waits(&self, found: &mut TrialCheck) -> Result<(), SimError> {
        let mut busy = BTreeMap::<&sched_core::ExtKey, Vec<TimeInterval>>::new();
        for (station, stop) in &self.waits.stops {
            busy.entry(station).or_default().push(*stop);
        }
        for (station, rows) in &busy {
            let stops = common(&merged(rows.clone()), self.basis.open_of(station));
            for center in self.basis.centers_of(station) {
                for row in &stops {
                    self.by_week(*row, |week, seconds| {
                        found.weeks.entry((*center, week)).or_default()[1] += seconds;
                    })?;
                }
            }
        }
        let operations = self.waits.jobs.values().flat_map(|job| {
            let rows = job.operations.iter();
            rows.map(move |row| (&job.item_source_id, row))
        });
        for (_, row) in operations.clone() {
            if let Some(station) = &row.station {
                busy.entry(station).or_default().push(TimeInterval {
                    start_at: row.started_at,
                    end_at: row.ended_at.unwrap_or(self.end_at),
                });
            }
        }
        let held: BTreeMap<_, _> = busy
            .into_iter()
            .map(|(station, rows)| {
                let open = common(&merged(rows), self.basis.open_of(station));
                (station, open)
            })
            .collect();
        let started = operations.filter_map(|(source, row)| {
            let wait = (row.open_at, row.started_at);
            Some((source, row.operation, row.station.as_ref()?, wait))
        });
        let open = self.waits.open.iter().filter_map(|(waiting, wait)| {
            let crate::waits::Waiting::Job(id) = waiting else {
                return None;
            };
            let source = &self.waits.jobs.get(id)?.item_source_id;
            let (station, operation) = wait.station.as_ref()?;
            let ready = wait.reason == WaitReason::Station;
            ready.then_some((source, *operation, station, (wait.since, self.end_at)))
        });
        for (source, operation, station, (from, until)) in started.chain(open) {
            let Some(center) = self.basis.center_position(source, operation) else {
                continue;
            };
            let held = held.get(station).map_or(&[][..], Vec::as_slice);
            let first = held.partition_point(|row| row.end_at <= from);
            for row in held[first..].iter().take_while(|row| row.start_at < until) {
                let row = TimeInterval {
                    start_at: row.start_at.max(from),
                    end_at: row.end_at.min(until),
                };
                self.by_week(row, |week, seconds| {
                    found.weeks.entry((center, week)).or_default()[0] += seconds;
                })?;
            }
        }
        Ok(())
    }

    /// Cuts the counted part of an interval at the end of each week.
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

/// Sums of one case. The order of the trials does not change them.
#[derive(Debug, Default)]
pub(crate) struct CheckSums {
    places: Vec<PlaceSum>,
    weeks: BTreeMap<(usize, NaiveDate), Vec<[u64; 2]>>,
}

impl CheckSums {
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
            row.or_insert_with(|| vec![[0; 2]; trials])[trial] = seconds;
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
                made: place.group != ItemGroup::Purchased,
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
            let of = |place: usize| rows.iter().map(|row| row[place]).collect();
            CenterWeekRow {
                policy_number,
                condition_number,
                work_center_id: centers[center].id.clone(),
                week,
                waiting_seconds: of(0),
                stop_open_seconds: of(1),
            }
        });
        Ok((items, weeks.collect()))
    }
}
