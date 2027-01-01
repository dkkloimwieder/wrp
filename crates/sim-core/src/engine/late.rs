//! The way back from a late sale to its first order, at the end of a trial.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chrono::NaiveDate;
use mrp_core::{ExtKey, OrderType, PlannedOrderId, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::{SchedTime, TransferRoute};

use super::{Engine, Place, Planner};
use crate::ids::{JobId, PurchaseId, SaleId, SupplyKey, TransferId, WorkRef};
use crate::late_days::{LateLine, LateReason, LateStep, ReasonDays, RestInput, StepType, book};
use crate::stations::begin;
use crate::stats::{days_after, shipped_late_on};
use crate::waits::{Goods, OperationRecord, WaitReason, Waiting, missing_part};
use crate::{SimError, error};

/// The end of a step if the step before it ends at another time.
///
/// An earlier input never gives a later end.
enum Normal {
    /// A promised time.
    At(SchedTime),
    /// Goods processing after the date of a receipt.
    Receipt(Arc<PoolNodeKey>),
    /// Goods processing after work or a trip.
    Processing(Arc<PoolNodeKey>),
    /// Departure and trip.
    Trip(TransferId),
    /// An operation at its open station, by its position in the records of the job.
    Work(JobId, usize),
    /// Move, wait and queue time.
    Seconds(i64),
    /// No time of its own.
    Nothing,
}

struct PathStep {
    /// Absent for the passive time between two operations.
    shown: Option<LateStep>,
    end_at: SchedTime,
    normal: Normal,
}

/// The way back from a sale. The step next to the sale comes first.
struct Path {
    steps: Vec<PathStep>,
    moved: Vec<(u32, ExtKey)>,
    /// Item of the first order and the start of the path.
    first: (Arc<PoolNodeKey>, SchedTime),
}

fn seconds(from: SchedTime, until: SchedTime) -> u64 {
    u64::try_from(until.0.saturating_sub(from.0)).unwrap_or(0)
}

fn step(step: StepType, order: SupplyKey, node: &Arc<PoolNodeKey>, end_at: SchedTime) -> LateStep {
    LateStep {
        step,
        order,
        node: node.clone(),
        vendor_id: None,
        origin_site_location_id: None,
        operation: None,
        work_center_id: None,
        start_at: None,
        end_at,
        normal_end_at: None,
        reasons: Vec::new(),
    }
}

/// Keeps extra seconds. [book] makes days of them.
fn extra(reason: LateReason, micros: u64) -> Option<ReasonDays> {
    (micros > 0).then_some(ReasonDays { reason, micros })
}

impl Path {
    fn push(&mut self, shown: LateStep, normal: Normal) {
        self.steps.push(PathStep {
            end_at: shown.end_at,
            shown: Some(shown),
            normal,
        });
    }

    /// Adds a wait of an operation for its station.
    fn wait(
        &mut self,
        order: SupplyKey,
        node: &Arc<PoolNodeKey>,
        operation: (ExtKey, usize),
        from: SchedTime,
        until: SchedTime,
    ) {
        let mut row = step(StepType::Wait, order, node, until);
        row.operation = Some(operation);
        row.start_at = Some(from);
        row.normal_end_at = Some(from);
        let wait = extra(LateReason::StationWait, seconds(from, until));
        row.reasons = wait.into_iter().collect();
        self.push(row, Normal::Nothing);
    }

    fn processing(
        &mut self,
        order: SupplyKey,
        node: &Arc<PoolNodeKey>,
        from: SchedTime,
        until: SchedTime,
    ) {
        let normal = match order {
            SupplyKey::Purchase(_) => Normal::Receipt(node.clone()),
            _ => Normal::Processing(node.clone()),
        };
        if from < until {
            let mut row = step(StepType::Processing, order, node, until);
            row.start_at = Some(from);
            self.push(row, normal);
        }
    }
}

impl<P: Planner> Engine<'_, P> {
    /// Explains each late or open sales line of the counted days.
    ///
    /// A line has the release that decides about it: an open one, then the one with the most
    /// late days. `last_date` is the first date after the trial.
    pub(super) fn late_lines(
        &self,
        end_at: SchedTime,
        last_date: NaiveDate,
    ) -> Result<Vec<LateLine>, SimError> {
        let last_day = last_date.pred_opt().unwrap_or(last_date);
        let mut lines = BTreeMap::<&ExtKey, (bool, u32, Reverse<SaleId>)>::new();
        for (index, sale) in self.world.sales().iter().enumerate() {
            let need_date = sale.order.need_date;
            if !self.counted.contains(&need_date) {
                continue;
            }
            let date = match sale.shipped_at {
                Some(at) => shipped_late_on(self.clock, need_date, at)?,
                None => Some(last_day),
            };
            let days = date.map_or(0, |date| days_after(date, need_date));
            let row = (sale.shipped_at.is_none(), days, Reverse(SaleId(index)));
            let line = lines.entry(&sale.order.line).or_insert(row);
            *line = row.max(*line);
        }
        let late = lines.into_iter().filter(|(_, row)| row.1 > 0);
        late.map(|(_, (_, days, Reverse(sale)))| self.late_line(sale, days, end_at))
            .collect()
    }

    fn late_line(&self, id: SaleId, days: u32, end_at: SchedTime) -> Result<LateLine, SimError> {
        let sale = &self.world.sales()[id.0];
        let need_date = sale.order.need_date;
        let need_at = self.clock.day(need_date)?.first_midnight_at;
        let sold = Arc::new(sale.order.node.clone());
        let end_at = sale.shipped_at.unwrap_or(end_at);
        let mut path = Path {
            steps: Vec::new(),
            moved: Vec::new(),
            first: (sold.clone(), need_at),
        };
        let mut gap_s = 0;
        if sale.shipped_at.is_some() {
            if let Some(goods) = self.waits.sales.get(&id) {
                gap_s = seconds(goods.usable_at.max(need_at), end_at);
                self.follow(&mut path, goods.clone(), sold.clone())?;
            }
        } else if let Some(wait) = self.waits.open.get(&Waiting::Sale(id)) {
            let part = wait.part.clone().unwrap_or_else(|| sold.clone());
            self.follow_open(&mut path, wait.order, part, end_at)?;
        }

        let mut at = path.first.1;
        for row in path.steps.iter().rev() {
            // The real end is the latest one, also if a calendar ends before.
            let normal = self.normal_end(row, at)?.unwrap_or(row.end_at);
            at = normal.min(row.end_at);
        }
        let gap = i64::try_from(gap_s).unwrap_or(i64::MAX);
        let ship_at = SchedTime(at.max(need_at).0.saturating_add(gap)).min(end_at);
        let without_extra = shipped_late_on(self.clock, need_date, ship_at)?;
        let shown = path.steps.into_iter().rev();
        let mut steps: Vec<_> = shown.filter_map(|row| row.shown).collect();
        let rest = RestInput {
            without_extra: without_extra.map_or(0, |date| days_after(date, need_date)),
            gap_s,
            sold: &sold,
            moved: &path.moved,
            first: &path.first.0,
        };
        let rest = book(days, &mut steps, &rest);
        let line = LateLine {
            line: sale.order.line.clone(),
            late_days: days,
            shipped_at: sale.shipped_at,
            steps,
            rest,
        };
        let booked: u64 = line.booked().values().sum();
        assert_eq!(
            booked,
            u64::from(days) * 1_000_000,
            "the booked days of {id:?} are not its late days"
        );
        Ok(line)
    }

    /// Goes back from usable goods. `user` is the item that took them.
    fn follow(
        &self,
        path: &mut Path,
        goods: Goods,
        user: Arc<PoolNodeKey>,
    ) -> Result<(), SimError> {
        let mut next = Some((goods, user));
        while let Some((goods, user)) = next {
            path.first = (user, goods.usable_at);
            next = match goods.order {
                Some(order) => self.order(path, order, goods.usable_at)?,
                None => None,
            };
        }
        Ok(())
    }

    /// Adds the steps of an order whose goods arrived. Returns the goods that it waited for.
    fn order(
        &self,
        path: &mut Path,
        order: SupplyKey,
        usable_at: SchedTime,
    ) -> Result<Option<(Goods, Arc<PoolNodeKey>)>, SimError> {
        match order {
            SupplyKey::Purchase(id) => {
                let row = &self.waits.purchases[&id];
                let arrived_at = self.receipt_at(id, row.arrives_on).min(usable_at);
                path.processing(order, &row.node, arrived_at, usable_at);
                let late = row.arrives_on.signed_duration_since(row.promised_on);
                let late = u64::try_from(late.num_days()).unwrap_or(0) * 86_400;
                self.purchase_step(path, id, arrived_at, late);
                Ok(None)
            }
            SupplyKey::Transfer(id) => {
                let row = &self.waits.transfers[&id];
                path.processing(order, &row.node, row.arrives_at, usable_at);
                Ok(self.trip_step(path, id, row.arrives_at))
            }
            SupplyKey::Job(id) => {
                let job = &self.waits.jobs[&id];
                let last = job.operations.last().and_then(|row| row.ended_at);
                let ended_at = last.unwrap_or(usable_at);
                path.processing(order, &job.node, ended_at, usable_at);
                Ok(self.job_steps(path, id, &job.operations, None))
            }
            SupplyKey::Planned(_) => Ok(None),
        }
    }

    // The receiving cutoff of a date, or its midnight outside the clock.
    fn receipt_at(&self, id: PurchaseId, date: NaiveDate) -> SchedTime {
        let site = &self.waits.purchases[&id].node.site_location_id;
        let cutoff = self.clock.cutoff(site, date);
        cutoff.unwrap_or_else(|_| self.clock.midnight(date))
    }

    fn purchase_step(&self, path: &mut Path, id: PurchaseId, end_at: SchedTime, late_s: u64) {
        let row = &self.waits.purchases[&id];
        let promised_at = self.receipt_at(id, row.promised_on);
        let start_at = row.ordered_on.map(|date| self.clock.midnight(date));
        let mut shown = step(
            StepType::Purchase,
            SupplyKey::Purchase(id),
            &row.node,
            end_at,
        );
        shown.vendor_id.clone_from(&row.vendor_id);
        shown.start_at = start_at;
        shown.normal_end_at = Some(promised_at);
        shown.reasons = extra(LateReason::LateDelivery, late_s)
            .into_iter()
            .collect();
        path.push(shown, Normal::At(promised_at));
        path.first = (row.node.clone(), start_at.unwrap_or(promised_at));
    }

    /// Adds a trip until its arrival or the end of the trial.
    fn trip_step(
        &self,
        path: &mut Path,
        id: TransferId,
        end_at: SchedTime,
    ) -> Option<(Goods, Arc<PoolNodeKey>)> {
        let row = &self.waits.transfers[&id];
        let mut shown = step(
            StepType::Transfer,
            SupplyKey::Transfer(id),
            &row.node,
            end_at,
        );
        shown.origin_site_location_id = Some(row.origin_site_location_id.clone());
        shown.start_at = Some(row.departed_at);
        shown.normal_end_at = Some(row.promised_at);
        let late = extra(LateReason::LateTransfer, seconds(row.promised_at, end_at));
        shown.reasons = late.into_iter().collect();
        path.push(shown, Normal::Trip(id));
        let start_at = row.planned_at.unwrap_or(row.departed_at);
        path.first = (row.node.clone(), start_at);
        // Otherwise the transfer waited only for its planned departure.
        let goods = row
            .goods
            .as_ref()
            .filter(|goods| goods.usable_at >= start_at);
        goods.map(|goods| (goods.clone(), row.node.clone()))
    }

    /// Goes back over the operations of a job until one waited for a part or for the release.
    ///
    /// The last operation can wait until `waits_until`. Then it has no work yet.
    fn job_steps(
        &self,
        path: &mut Path,
        id: JobId,
        rows: &[OperationRecord],
        waits_until: Option<SchedTime>,
    ) -> Option<(Goods, Arc<PoolNodeKey>)> {
        let job = &self.waits.jobs[&id];
        let order = SupplyKey::Job(id);
        path.moved.extend(job.capacity_delay.clone());
        path.first = (job.node.clone(), job.released_at);
        for (place, row) in rows.iter().enumerate().rev() {
            let waits = waits_until.filter(|_| place + 1 == rows.len());
            if waits.is_none() {
                let end_at = row.ended_at.unwrap_or(self.trial_end);
                let total = seconds(row.normal_end_at, end_at);
                let stop = total.min(seconds(row.end_without_stop_at, end_at));
                let mut shown = step(StepType::Work, order, &job.node, end_at);
                shown.operation = Some((job.item_source_id.clone(), row.operation));
                shown.start_at = Some(row.started_at);
                shown.normal_end_at = Some(row.normal_end_at);
                let slow = extra(LateReason::SlowWork, total - stop);
                shown.reasons = slow
                    .into_iter()
                    .chain(extra(LateReason::Stop, stop))
                    .collect();
                path.push(shown, Normal::Work(id, place));
            }
            if row.started_at > row.open_at {
                let operation = (job.item_source_id.clone(), row.operation);
                path.wait(order, &job.node, operation, row.open_at, row.started_at);
            }
            path.first.1 = row.released_at;
            match (row.ready_reason(), &row.part, row.previous_at) {
                (WaitReason::Part, Some(goods), _) => {
                    return Some((goods.clone(), job.node.clone()));
                }
                (WaitReason::PreviousOperation, _, Some(at)) => {
                    path.first.1 = at;
                    let before = place.checked_sub(1).map(|place| &rows[place]);
                    let ended_at = before.and_then(|row| row.ended_at)?;
                    path.steps.push(PathStep {
                        shown: None,
                        end_at: at,
                        normal: Normal::Seconds(at.0 - ended_at.0),
                    });
                }
                _ => return None,
            }
        }
        None
    }

    /// Goes back from units that did not come before the end of the trial.
    ///
    /// The normal time of work that did not start stays in the rest.
    fn follow_open(
        &self,
        path: &mut Path,
        mut order: Option<SupplyKey>,
        mut part: Arc<PoolNodeKey>,
        end_at: SchedTime,
    ) -> Result<(), SimError> {
        let mut known = BTreeSet::new();
        loop {
            path.first = (part.clone(), end_at);
            let Some(next) = order.filter(|order| known.insert(*order)) else {
                return Ok(());
            };
            let mut goods = None;
            let mut missing = None;
            if self.world.processing().contains_key(&next) {
                goods = self.order(path, next, end_at)?;
            } else {
                match next {
                    SupplyKey::Purchase(id) => {
                        let promised_on = self.waits.purchases[&id].promised_on;
                        let late = seconds(self.receipt_at(id, promised_on), end_at);
                        self.purchase_step(path, id, end_at, late);
                    }
                    SupplyKey::Transfer(id) if self.world.transfers().contains_key(&id) => {
                        goods = self.trip_step(path, id, end_at);
                    }
                    SupplyKey::Transfer(id) => {
                        path.first.0 = self.world.ordered()[&id].node.clone();
                        missing = self.missing(Waiting::Transfer(id));
                    }
                    SupplyKey::Job(id) => {
                        missing = self.missing(Waiting::Job(id));
                        if missing.is_some() {
                            path.moved
                                .extend(self.waits.jobs[&id].capacity_delay.clone());
                        } else {
                            goods = self.open_job(path, id, end_at)?;
                        }
                    }
                    SupplyKey::Planned(id) => {
                        let lot = &self.world.lots()[&id];
                        path.first.0 = lot.node.clone();
                        path.moved.extend(lot.capacity_delay.clone());
                        let needs = match lot.order_type {
                            OrderType::Purchase => Vec::new(),
                            OrderType::Transfer => self.world.assignments().of_planned_transfer(id),
                            OrderType::Work => {
                                self.world.parts(WorkRef::Planned(id), 0, self.scope)
                            }
                        };
                        missing = missing_part(&self.world, &needs);
                        if missing.is_none() && lot.order_type == OrderType::Work {
                            goods = self.open_lot(path, id, end_at)?;
                        }
                    }
                }
            }
            if let Some((goods, user)) = goods {
                return self.follow(path, goods, user);
            }
            let Some((node, supplier)) = missing else {
                return Ok(());
            };
            (part, order) = (node, supplier);
        }
    }

    fn missing(&self, waiting: Waiting) -> Option<(Arc<PoolNodeKey>, Option<SupplyKey>)> {
        let wait = self.waits.open.get(&waiting)?;
        Some((wait.part.clone()?, wait.order))
    }

    /// Goes back from a job that runs or waits for something else than a part.
    fn open_job(
        &self,
        path: &mut Path,
        id: JobId,
        end_at: SchedTime,
    ) -> Result<Option<(Goods, Arc<PoolNodeKey>)>, SimError> {
        let rows = &self.waits.jobs[&id].operations;
        let wait = self.waits.open.get(&Waiting::Job(id));
        let runs = rows.last().is_some_and(|row| row.ended_at.is_none());
        if runs || wait.is_none_or(|wait| wait.reason != WaitReason::Station) {
            return Ok(self.job_steps(path, id, rows, None));
        }
        // The next operation is ready and waits for its station.
        let job = &self.world.jobs()[&id];
        let next = rows.last().map_or(0, |row| row.operation + 1);
        let next = job.first_waiting().unwrap_or(next);
        let work = WorkRef::Job(id);
        let previous_at = self.after_predecessor(work, next)?.filter(|_| next > 0);
        let parts = self.world.parts(work, next, self.scope);
        let part = self.waits.newest(&self.world, &parts)?;
        let released_at = self.waits.jobs[&id].released_at;
        let part_at = part.as_ref().map(|part| part.usable_at);
        let ready_at = Some(released_at).max(previous_at).max(part_at);
        let ready_at = ready_at.unwrap_or(released_at).min(end_at);
        let units = job.operations[next].open_units(job.expected_units(next));
        let open_at = self.open_at((work, next), &job.bom_revision_id, units, ready_at, end_at)?;
        let mut rows = rows.clone();
        rows.push(OperationRecord {
            operation: next,
            station: None,
            previous_at,
            part,
            released_at,
            open_at,
            started_at: end_at,
            normal_end_at: end_at,
            end_without_stop_at: end_at,
            ended_at: None,
            units: job.expected_units(next),
            normal_s: 0,
            setup_s: 0,
        });
        Ok(self.job_steps(path, id, &rows, Some(end_at)))
    }

    /// Goes back from a planned lot that has the parts of its first operation.
    ///
    /// Without a release ahead, a lot is a job only from its start on. So ready work that waits
    /// for its station can still be a lot.
    fn open_lot(
        &self,
        path: &mut Path,
        id: PlannedOrderId,
        end_at: SchedTime,
    ) -> Result<Option<(Goods, Arc<PoolNodeKey>)>, SimError> {
        let lot = &self.world.lots()[&id];
        let (Some(released_at), Some(revision)) =
            (self.waits.allowed_since(id), &lot.bom_revision_id)
        else {
            return Ok(None);
        };
        let work = WorkRef::Planned(id);
        let parts = self.world.parts(work, 0, self.scope);
        let part = self.waits.newest(&self.world, &parts)?;
        let part = part.filter(|part| part.usable_at >= released_at);
        let ready_at = part.as_ref().map_or(released_at, |part| part.usable_at);
        let open_at = self.open_at((work, 0), revision, lot.start_qty, ready_at, end_at)?;
        path.first.1 = released_at;
        if open_at < end_at {
            let operation = (lot.item_source_id.clone(), 0);
            path.wait(
                SupplyKey::Planned(id),
                &lot.node,
                operation,
                open_at,
                end_at,
            );
        }
        Ok(part.map(|part| (part, lot.node.clone())))
    }

    /// Returns when an empty and open station can begin an operation that is ready.
    fn open_at(
        &self,
        place: (WorkRef, usize),
        revision: &ExtKey,
        units: Decimal,
        ready_at: SchedTime,
        end_at: SchedTime,
    ) -> Result<SchedTime, SimError> {
        let Some(Place::Station(index)) = self.places.get(&place) else {
            return Ok(ready_at);
        };
        let station = &self.stations[*index];
        let mut step = self.step(revision, place.1)?.clone();
        step.remaining_qty = units;
        let run_s = sched_core::run_s(&format!("{:?}", place.0), &step, station.efficiency)?;
        let run = begin(station.id, station.calendar, &step, run_s, ready_at);
        Ok(run.map_or(end_at, |run| run.start_at.min(end_at)))
    }

    /// Returns the end of a step if the step before it ends at this time. Absent if no
    /// calendar has it.
    fn normal_end(&self, row: &PathStep, at: SchedTime) -> Result<Option<SchedTime>, SimError> {
        Ok(match &row.normal {
            Normal::At(at) => Some(*at),
            Normal::Receipt(node) => {
                let date = self.clock.date_at(at.max(SchedTime(0)))?;
                let ready = self.ready_after(self.clock.midnight(date), node);
                ready.ok().map(|ready| ready.max(at))
            }
            Normal::Processing(node) => self.ready_after(at, node).ok(),
            Normal::Trip(id) => {
                let trip = &self.waits.transfers[id];
                let Some((planned_at, transit_days)) = trip.planned_at.zip(trip.transit_days)
                else {
                    return Ok(Some(trip.promised_at));
                };
                let route = TransferRoute {
                    src_days: self.working_days(&trip.origin_site_location_id)?,
                    dst_days: self.working_days(&trip.node.site_location_id)?,
                    local_days: &self.schedule.local_days,
                    transit_days,
                };
                let trip = route.first_trip(at.max(planned_at));
                trip.map(|trip| trip.arrival_at)
            }
            Normal::Work(id, place) => {
                let job = &self.waits.jobs[id];
                let row = &job.operations[*place];
                let station = row.station.as_ref();
                let station = station.and_then(|id| self.station_numbers.get(id));
                let Some(station) = station.map(|index| &self.stations[*index]) else {
                    return Ok(Some(at));
                };
                let mut step = self.step(&job.bom_revision_id, row.operation)?.clone();
                step.remaining_qty = row.units;
                let run = begin(station.id, station.calendar, &step, row.normal_s, at);
                run.map(|run| run.end_at)
            }
            Normal::Seconds(seconds) => {
                let end = at.0.checked_add(*seconds);
                Some(SchedTime(end.ok_or_else(|| {
                    error::arithmetic_overflow("number of seconds")
                })?))
            }
            Normal::Nothing => Some(at),
        })
    }
}
