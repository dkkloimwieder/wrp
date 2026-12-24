//! Averages, highest values, hours and sales lines of the counted days.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sched_core::{BookingPhase, SchedTime, TimeInterval};

use crate::basis::{CostBasis, Period, StockGroup, hours, per, plus, times};
use crate::calendar::SimClock;
use crate::result::{TrialValues, work_center_hours};
use crate::stock::add;
use crate::world::{Sale, WorkSegment};
use crate::{SimError, error};

/// Goods whose standard value changes with time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holding {
    Stock(StockGroup),
    Wip,
    Transit,
    Processing,
}

/// Standard values that change with time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Holdings<T> {
    pub(crate) purchased: T,
    pub(crate) assembly: T,
    pub(crate) finished: T,
    /// The complete stock.
    pub(crate) stock: T,
    pub(crate) wip: T,
    pub(crate) transit: T,
    pub(crate) processing: T,
}

impl<T> Holdings<T> {
    fn all_mut(&mut self) -> [&mut T; 7] {
        [
            &mut self.purchased,
            &mut self.assembly,
            &mut self.finished,
            &mut self.stock,
            &mut self.wip,
            &mut self.transit,
            &mut self.processing,
        ]
    }

    fn all(&self) -> [&T; 7] {
        [
            &self.purchased,
            &self.assembly,
            &self.finished,
            &self.stock,
            &self.wip,
            &self.transit,
            &self.processing,
        ]
    }
}

impl Holdings<Decimal> {
    /// Adds a value, which is negative if goods leave.
    pub(crate) fn change(&mut self, holding: Holding, value: Decimal) -> Result<(), SimError> {
        let group = match holding {
            Holding::Stock(group) => {
                self.stock = add(self.stock, value)?;
                match group {
                    StockGroup::Purchased => &mut self.purchased,
                    StockGroup::Assembly => &mut self.assembly,
                    StockGroup::Finished => &mut self.finished,
                }
            }
            Holding::Wip => &mut self.wip,
            Holding::Transit => &mut self.transit,
            Holding::Processing => &mut self.processing,
        };
        *group = add(*group, value)?;
        Ok(())
    }
}

/// Average and highest value over the counted time.
#[derive(Debug, Clone, Copy, Default)]
struct Track {
    // Value times seconds.
    area: Decimal,
    highest: Decimal,
}

/// Counted seconds of a work center.
#[derive(Debug, Clone, Copy, Default)]
struct Seconds {
    setup: u64,
    run: u64,
    stop: u64,
}

/// Values that grow while the factory runs.
#[derive(Debug)]
pub(crate) struct Stats {
    period: Period,
    now: SchedTime,
    held: Holdings<Decimal>,
    tracks: Holdings<Track>,
    centers: Vec<Seconds>,
    // A station of two work centers stops once.
    stop_s: u64,
}

impl Stats {
    /// Starts at time zero without any goods.
    pub(crate) fn new(basis: &CostBasis) -> Self {
        Self {
            period: basis.period(),
            now: SchedTime(0),
            held: Holdings::default(),
            tracks: Holdings::default(),
            centers: vec![Seconds::default(); basis.work_centers().len()],
            stop_s: 0,
        }
    }

    pub(crate) fn now(&self) -> SchedTime {
        self.now
    }

    pub(crate) fn held(&self) -> &Holdings<Decimal> {
        &self.held
    }

    pub(crate) fn held_mut(&mut self) -> &mut Holdings<Decimal> {
        &mut self.held
    }

    /// Counts the present values until this time.
    ///
    /// So a value that exists only between two events of one second never counts.
    pub(crate) fn advance(&mut self, now: SchedTime) -> Result<(), SimError> {
        assert!(
            now >= self.now,
            "time runs back from {:?} to {now:?}",
            self.now
        );
        let span = TimeInterval {
            start_at: self.now,
            end_at: now,
        };
        self.now = now;
        let seconds = self.period.counted_s(span);
        if seconds > 0 {
            for (track, value) in self.tracks.all_mut().into_iter().zip(self.held.all()) {
                track.area = plus(track.area, times(*value, seconds.into())?)?;
                track.highest = track.highest.max(*value);
            }
        }
        Ok(())
    }

    /// Counts the hours of an operation at a work center.
    pub(crate) fn work(&mut self, center: usize, segments: &[WorkSegment]) {
        let row = &mut self.centers[center];
        for segment in segments {
            let sum = match segment.phase {
                BookingPhase::Setup => &mut row.setup,
                BookingPhase::Run => &mut row.run,
            };
            *sum += self.period.counted_s(segment.interval);
        }
    }

    /// Counts the elapsed hours of a repair that starts now.
    pub(crate) fn stop(&mut self, centers: &[usize], until: SchedTime) {
        let seconds = self.period.counted_s(TimeInterval {
            start_at: self.now,
            end_at: until,
        });
        self.stop_s += seconds;
        for center in centers {
            self.centers[*center].stop += seconds;
        }
    }

    /// Writes the values and hours into the result of the trial.
    pub(crate) fn fill(&self, basis: &CostBasis, values: &mut TrialValues) -> Result<(), SimError> {
        let seconds = Decimal::from(self.period.seconds());
        let tracks = &self.tracks;
        for (track, average, highest) in [
            (
                &tracks.purchased,
                &mut values.purchased_value_avg,
                &mut values.purchased_value_max,
            ),
            (
                &tracks.assembly,
                &mut values.assembly_value_avg,
                &mut values.assembly_value_max,
            ),
            (
                &tracks.finished,
                &mut values.finished_value_avg,
                &mut values.finished_value_max,
            ),
            (
                &tracks.stock,
                &mut values.stock_value_avg,
                &mut values.stock_value_max,
            ),
            (
                &tracks.wip,
                &mut values.wip_value_avg,
                &mut values.wip_value_max,
            ),
            (
                &tracks.transit,
                &mut values.transit_value_avg,
                &mut values.transit_value_max,
            ),
            (
                &tracks.processing,
                &mut values.processing_value_avg,
                &mut values.processing_value_max,
            ),
        ] {
            *average = per(track.area, seconds)?;
            *highest = track.highest;
        }
        let sum = |read: fn(&Seconds) -> u64| hours(self.centers.iter().map(read).sum());
        values.setup_hours = sum(|row| row.setup);
        values.run_hours = sum(|row| row.run);
        values.stop_hours = hours(self.stop_s);
        values.work_centers = basis
            .work_centers()
            .iter()
            .zip(&self.centers)
            .map(|(center, row)| {
                work_center_hours(
                    center.id.clone(),
                    hours(row.setup),
                    hours(row.run),
                    hours(row.stop),
                    hours(center.open_s),
                )
            })
            .collect();
        Ok(())
    }
}

/// Counted releases of one sales line.
#[derive(Debug, Clone, Copy, Default)]
struct Line {
    /// Most days late of a shipped release, zero if all were on time.
    days_late: u32,
    /// Most days past the need date of a release that is not shipped.
    age: Option<u32>,
}

fn days_after(date: NaiveDate, need_date: NaiveDate) -> u32 {
    let days = date.signed_duration_since(need_date).num_days();
    u32::try_from(days).unwrap_or_default()
}

/// Counts the sales lines with a need date in the counted days.
///
/// Only the releases with such a need date decide about their line. Goods
/// that leave exactly at midnight leave at the end of the day before.
pub(crate) fn count_sales(
    sales: &[Sale],
    clock: &SimClock,
    period: Period,
    values: &mut TrialValues,
) -> Result<(), SimError> {
    let last_day = period.end_date().pred_opt().unwrap_or(period.end_date());
    let mut lines = BTreeMap::<_, Line>::new();
    for sale in sales {
        let need_date = sale.order.need_date;
        if !period.contains_date(need_date) {
            continue;
        }
        let line = lines.entry(&sale.order.line).or_default();
        match sale.shipped_at {
            Some(at) if at > clock.day(need_date)?.first_midnight_at => {
                let shipped_on = clock.date_at(SchedTime(at.0 - 1))?;
                line.days_late = line.days_late.max(days_after(shipped_on, need_date));
            }
            Some(_) => {}
            None => line.age = line.age.max(Some(days_after(last_day, need_date))),
        }
    }
    let average = |days: &[u32]| {
        let sum: u64 = days.iter().copied().map(u64::from).sum();
        Decimal::from(sum).checked_div(days.len().into())
    };
    let count = |lines: usize| {
        u32::try_from(lines).map_err(|_| error::arithmetic_overflow("number of sales lines"))
    };
    let ages: Vec<_> = lines.values().filter_map(|line| line.age).collect();
    let late: Vec<_> = lines
        .values()
        .filter(|line| line.age.is_none() && line.days_late > 0)
        .map(|line| line.days_late)
        .collect();
    values.lines_due = count(lines.len())?;
    values.lines_late = count(late.len())?;
    values.lines_not_shipped = count(ages.len())?;
    values.lines_on_time = values.lines_due - values.lines_late - values.lines_not_shipped;
    values.average_days_late = average(&late);
    values.max_days_late = late.iter().max().copied();
    values.average_age_not_shipped = average(&ages);
    Ok(())
}
