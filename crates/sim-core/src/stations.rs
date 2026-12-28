//! Work on stations: the schedule that the factory follows, and stops.
//!
//! The scheduler and the factory use the same function for shifts and
//! interruptions. So without random events every operation has the times of
//! its schedule.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use sched_core::{
    BookingPhase, ExtKey, LoadTarget, OpKey, OperationWindow, SchedOperation, SchedTime,
    SchedulingResult, SchedulingSnapshot, TimeInterval, TransferRef, project,
};

use crate::calendar::{Horizon, SimClock};
use crate::events::{StationStops, station_stop};
use crate::ids::{SaleId, TransferId, WorkRef};
use crate::random::Trial;
use crate::sched_input::has_progress;
use crate::world::{OperationRun, WorkSegment, World};
use crate::{SimError, error};

/// Times of work, sales and transfers of one plan, in seconds of the run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schedule {
    /// Times when shared sales may take their units.
    pub sale_times: BTreeMap<SaleId, SchedTime>,
    /// Scheduled operations by their sort key. Equal starts keep this order.
    pub operations: Vec<ScheduledWork>,
    /// Scheduled transfers in any order.
    pub transfers: Vec<ScheduledDispatch>,
    /// Earliest start of each planned lot and each job without progress that has one.
    pub earliest_starts: BTreeMap<WorkRef, SchedTime>,
    /// Seconds of each scheduled operation by date, if MRP uses the days of the schedule.
    pub hours: WorkHours,
}

/// Seconds by date for operations, which have a position in their route.
pub type WorkHours = BTreeMap<(WorkRef, usize), BTreeMap<NaiveDate, i64>>;

/// One operation with its place in the schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledWork {
    /// Job or planned lot.
    pub work: WorkRef,
    /// Position in the route.
    pub operation: usize,
    /// Station, absent for an operation without work.
    pub station: Option<ExtKey>,
    /// Scheduled start.
    pub start_at: SchedTime,
    /// Scheduled end.
    pub end_at: SchedTime,
}

/// One ordered transfer with its place in the schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledDispatch {
    /// Transfer that waits for its departure.
    pub transfer: TransferId,
    /// Site that sends the goods.
    pub origin: ExtKey,
    /// Calendar days in transit.
    pub transit_days: u32,
    /// Scheduled departure.
    pub dispatch_at: SchedTime,
}

impl Schedule {
    /// Reads the answer of the scheduler for this factory with its current plan.
    ///
    /// `routes` has the active operations of every BOM revision in line
    /// number order. The schedule leaves out all work without a place. With `hours_by`,
    /// the schedule also has the seconds of its work by date.
    ///
    /// # Errors
    ///
    /// Returns an invalid plan if the schedule names an order or an operation
    /// that the factory does not have.
    pub fn read(
        snapshot: &SchedulingSnapshot,
        result: &SchedulingResult,
        horizon: Horizon,
        world: &World,
        routes: &BTreeMap<ExtKey, Vec<SchedOperation>>,
        hours_by: Option<&SimClock>,
    ) -> Result<Self, SimError> {
        let unknown = |name: &dyn std::fmt::Debug| {
            error::invalid_plan(format!("the schedule has the unknown order {name:?}"))
        };
        let mut stations = BTreeMap::<&OpKey, &ExtKey>::new();
        for booking in &result.bookings {
            if let LoadTarget::Resource(id) = &booking.target {
                stations.insert(&booking.op_key, id);
            }
        }
        let mut spans = BTreeMap::<&OpKey, Vec<TimeInterval>>::new();
        if hours_by.is_some() {
            // One station does the work. Other requirements use the same time.
            let of_station = result.bookings.iter().filter(|booking| {
                let station = stations.get(&booking.op_key);
                matches!(&booking.target, LoadTarget::Resource(id) if station == Some(&id))
            });
            for booking in of_station {
                spans
                    .entry(&booking.op_key)
                    .or_default()
                    .push(TimeInterval {
                        start_at: horizon.absolute(booking.start_at)?,
                        end_at: horizon.absolute(booking.end_at)?,
                    });
            }
        }
        let mut hours = WorkHours::new();
        let mut operations = Vec::with_capacity(result.operations.len());
        for row in &result.operations {
            let (Some(start), Some(end)) = (row.scheduled_start_at, row.scheduled_end_at) else {
                continue;
            };
            let key = &row.op_key;
            let work =
                WorkRef::from_order_ref(&key.order_ref).ok_or_else(|| unknown(&key.order_ref))?;
            let revision = match work {
                WorkRef::Job(id) => world.jobs().get(&id).map(|job| &job.bom_revision_id),
                WorkRef::Planned(id) => {
                    let lot = world.lots().get(&id);
                    lot.and_then(|lot| lot.bom_revision_id.as_ref())
                }
            };
            let operation = revision
                .and_then(|id| routes.get(&ExtKey(id.0.clone())))
                .and_then(|route| route.iter().position(|step| step.op_id == key.op_id))
                .ok_or_else(|| unknown(key))?;
            if let Some((clock, span)) = hours_by.zip(spans.remove(key)) {
                let days = hours.entry((work, operation)).or_default();
                for span in span {
                    clock.add_seconds(span, days)?;
                }
            }
            operations.push(ScheduledWork {
                work,
                operation,
                station: stations.get(key).map(|id| ExtKey::clone(id)),
                start_at: horizon.absolute(start)?,
                end_at: horizon.absolute(end)?,
            });
        }

        let trips: BTreeMap<_, _> = snapshot
            .transfers
            .iter()
            .map(|row| (&row.transfer_ref, row))
            .collect();
        let mut transfers = Vec::with_capacity(result.transfers.len());
        for row in &result.transfers {
            let Some(at) = row.dispatch_at else { continue };
            // The next plan can still change a planned transfer, so it does not leave.
            if matches!(row.transfer_ref, TransferRef::PlannedOrder(_)) {
                continue;
            }
            let transfer = TransferId::from_transfer_ref(&row.transfer_ref);
            let input = trips.get(&row.transfer_ref);
            let (Some(transfer), Some(input)) = (transfer, input) else {
                return Err(unknown(&row.transfer_ref));
            };
            transfers.push(ScheduledDispatch {
                transfer,
                origin: input.src_site_location_id.clone(),
                transit_days: input.transit_days,
                dispatch_at: horizon.absolute(at)?,
            });
        }

        let mut earliest_starts = BTreeMap::new();
        for order in &snapshot.orders {
            if let Some(at) = order.earliest_start_at
                && let Some(work) = WorkRef::from_order_ref(&order.order_ref)
                && !matches!(work, WorkRef::Job(id)
                    if world.jobs().get(&id).is_none_or(has_progress))
            {
                earliest_starts.insert(work, horizon.absolute(at)?);
            }
        }
        let mut parts = BTreeMap::new();
        for &(line, _, at) in &result.sale_times {
            let at = horizon.absolute(at)?;
            let (count, latest) = parts.entry(SaleId(line)).or_insert((0, at));
            *count += 1;
            *latest = (*latest).max(at);
        }
        let sale_times = parts
            .into_iter()
            .filter_map(|(id, (count, at))| {
                (count == world.assignments().of_sale(id).len()).then_some((id, at))
            })
            .collect();
        Ok(Self {
            sale_times,
            operations,
            transfers,
            earliest_starts,
            hours,
        })
    }
}

/// The stops of one station for the whole run, one after the other.
///
/// Each stop has its start and the end of its repair. The list depends only
/// on the trial, the station and its calendar, never on a plan. So every
/// policy sees the same stops, also on a station without work.
#[derive(Debug, Clone)]
pub struct StationStopList<'a> {
    trial: Trial,
    station: &'a str,
    stops: StationStops,
    calendar: &'a [TimeInterval],
    free_from: SchedTime,
    number: u32,
}

impl<'a> StationStopList<'a> {
    /// Starts the list at time zero.
    ///
    /// `station` is the durable key of the resource. The intervals of the
    /// calendar are sorted and disjoint.
    pub fn new(
        trial: Trial,
        station: &'a str,
        stops: StationStops,
        calendar: &'a [TimeInterval],
    ) -> Self {
        Self {
            trial,
            station,
            stops,
            calendar,
            free_from: SchedTime(0),
            number: 0,
        }
    }
}

impl Iterator for StationStopList<'_> {
    type Item = TimeInterval;

    // The next stop is after so many open seconds from the last repair. If
    // these end with a shift, the station stops at the start of the next one.
    fn next(&mut self) -> Option<TimeInterval> {
        self.number = self.number.checked_add(1)?;
        let stop = station_stop(self.trial, self.station, self.number, self.stops);
        let mut rest = stop.open_s;
        while let [shift, later @ ..] = self.calendar {
            let from = shift.start_at.max(self.free_from);
            let open = u64::try_from(shift.end_at.0.saturating_sub(from.0)).unwrap_or(0);
            if rest < open {
                let start_at = SchedTime(from.0.checked_add_unsigned(rest)?);
                let end_at = SchedTime(start_at.0.checked_add_unsigned(stop.repair_s)?);
                self.free_from = end_at;
                return Some(TimeInterval { start_at, end_at });
            }
            rest -= open;
            self.calendar = later;
        }
        None
    }
}

// Random events can make work longer than every shift. If it must not pause,
// it would then never start. Such work pauses at the end of the shift.
fn place(
    calendar: &[TimeInterval],
    op: &SchedOperation,
    run_s: u64,
    from: SchedTime,
) -> Option<OperationWindow> {
    project(calendar, op, run_s, from).or_else(|| {
        let mut op = op.clone();
        op.setup_interruptible = true;
        op.run_interruptible = true;
        project(calendar, &op, run_s, from)
    })
}

/// Places work whose real time can be longer than the open time that is left.
///
/// Nobody knows the shifts after the clock. One more shift there takes the
/// rest, so the station works as long as it is open before. Work that fits a
/// shift of the calendar keeps its interruption rules and can wait for a later
/// shift. Longer work pauses, because it would never start otherwise.
/// Returns `None` if a time is too large.
fn place_past_clock(
    calendar: &[TimeInterval],
    clock_end: SchedTime,
    op: &SchedOperation,
    run_s: u64,
    from: SchedTime,
) -> Option<OperationWindow> {
    place(calendar, op, run_s, from).or_else(|| {
        let mut op = op.clone();
        let start = calendar.first().map_or(from, |shift| shift.start_at);
        if project(calendar, &op, run_s, start).is_none() {
            op.setup_interruptible = true;
            op.run_interruptible = true;
        }
        let first = calendar.partition_point(|shift| shift.end_at <= from);
        let mut calendar = calendar[first..].to_vec();
        let last = calendar.last().map_or(from, |shift| shift.end_at);
        let start_at = last.max(from).max(clock_end);
        let work_s = op.base_setup_s.checked_add(run_s)?;
        let end_at = SchedTime(start_at.0.checked_add_unsigned(work_s)?);
        calendar.push(TimeInterval { start_at, end_at });
        project(&calendar, &op, run_s, from)
    })
}

/// Plans an operation at the first instant that its station allows.
///
/// `op` has the real setup time and `run_s` is the real run time. Returns
/// `None` if the calendar ends before the work.
pub(crate) fn begin(
    station: &ExtKey,
    calendar: &[TimeInterval],
    op: &SchedOperation,
    run_s: u64,
    from: SchedTime,
) -> Option<OperationRun> {
    let window = place(calendar, op, run_s, from)?;
    Some(whole_run(station, op, run_s, window))
}

/// Plans an operation with its random times, as [begin] does.
///
/// If the open time of the calendar is too short, the work ends after
/// `clock_end`. Returns `None` if a time is too large.
pub(crate) fn begin_random(
    station: &ExtKey,
    calendar: &[TimeInterval],
    clock_end: SchedTime,
    op: &SchedOperation,
    run_s: u64,
    from: SchedTime,
) -> Option<OperationRun> {
    let window = place_past_clock(calendar, clock_end, op, run_s, from)?;
    Some(whole_run(station, op, run_s, window))
}

fn whole_run(
    station: &ExtKey,
    op: &SchedOperation,
    run_s: u64,
    window: OperationWindow,
) -> OperationRun {
    OperationRun {
        station: Some(station.clone()),
        start_at: window.start_at,
        end_at: window.end_at,
        setup_s: op.base_setup_s,
        run_s,
        standard_run_s: run_s,
        segments: segments(window.setup, window.run),
    }
}

fn segments(setup: Vec<TimeInterval>, run: Vec<TimeInterval>) -> Vec<WorkSegment> {
    let phase = |phase| move |interval| WorkSegment { phase, interval };
    setup
        .into_iter()
        .map(phase(BookingPhase::Setup))
        .chain(run.into_iter().map(phase(BookingPhase::Run)))
        .collect()
}

/// Continues a running operation after a repair, without a new setup.
///
/// The work before the stop counts. The interruption rules of the operation
/// also hold for the rest. If the open time of the calendar is too short, the
/// rest ends after `clock_end`. Returns `None` if a time is too large.
pub(crate) fn resume(
    calendar: &[TimeInterval],
    clock_end: SchedTime,
    op: &SchedOperation,
    run: &OperationRun,
    stop: TimeInterval,
) -> Option<OperationRun> {
    let mut done = Vec::with_capacity(run.segments.len());
    let mut rest = op.clone();
    rest.base_setup_s = run.setup_s;
    let mut rest_run = run.run_s;
    for segment in &run.segments {
        let WorkSegment { phase, interval } = *segment;
        let end_at = interval.end_at.min(stop.start_at);
        if interval.start_at >= end_at {
            break;
        }
        let interval = TimeInterval { end_at, ..interval };
        let seconds = end_at.0.abs_diff(interval.start_at.0);
        let left = match phase {
            BookingPhase::Setup => &mut rest.base_setup_s,
            BookingPhase::Run => &mut rest_run,
        };
        *left = left.checked_sub(seconds)?;
        done.push(WorkSegment { phase, interval });
    }
    let window = place_past_clock(calendar, clock_end, &rest, rest_run, stop.end_at)?;
    done.extend(segments(window.setup, window.run));
    Some(OperationRun {
        end_at: window.end_at,
        segments: done,
        ..run.clone()
    })
}
