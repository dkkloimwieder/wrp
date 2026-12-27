//! Averages, highest values, hours and sales lines of the counted days.
//!
//! Each average has one calculation. The area of the run is the sum of the
//! areas of its days, and the counters of the sales lines come from the same
//! results as the charts.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;
use sched_core::{BookingPhase, SchedTime, TimeInterval};

use crate::basis::{CostBasis, Period, hours, per, plus, times};
use crate::calendar::SimClock;
use crate::charts::LineResult;
use crate::result::{TrialValues, WorkCenterHours, round_stored, work_center_hours};
use crate::settings::ItemGroup;
use crate::stock::add;
use crate::world::{Sale, WorkSegment};
use crate::{SimError, error};

/// Goods whose standard value changes with time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holding {
    Stock(ItemGroup),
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
                    ItemGroup::Purchased => &mut self.purchased,
                    ItemGroup::Assembly => &mut self.assembly,
                    ItemGroup::Finished => &mut self.finished,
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

/// Counted seconds of a work center.
#[derive(Debug, Clone, Copy, Default)]
struct Seconds {
    setup: u64,
    run: u64,
    stop: u64,
    stop_open: u64,
}

/// Values that grow while the factory runs.
#[derive(Debug)]
pub(crate) struct Stats<'a> {
    period: Period,
    // Midnights after the counted days, or nothing if nobody needs the days.
    day_ends: &'a [SchedTime],
    now: SchedTime,
    held: Holdings<Decimal>,
    highest: Holdings<Decimal>,
    // Value times seconds of each complete day, then of the time after them.
    days: Vec<Holdings<Decimal>>,
    area: Holdings<Decimal>,
    centers: Vec<Seconds>,
    // A station of two work centers stops once.
    stop_s: u64,
    stop_open_s: u64,
}

impl<'a> Stats<'a> {
    /// Starts at time zero without any goods.
    pub(crate) fn new(basis: &CostBasis, day_ends: &'a [SchedTime]) -> Self {
        Self {
            period: basis.period(),
            day_ends,
            now: SchedTime(0),
            held: Holdings::default(),
            highest: Holdings::default(),
            days: Vec::with_capacity(day_ends.len()),
            area: Holdings::default(),
            centers: vec![Seconds::default(); basis.work_centers().len()],
            stop_s: 0,
            stop_open_s: 0,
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
        while let Some(&end) = self.day_ends.get(self.days.len())
            && end <= now
        {
            self.count_until(end)?;
            self.days.push(std::mem::take(&mut self.area));
        }
        self.count_until(now)
    }

    fn count_until(&mut self, now: SchedTime) -> Result<(), SimError> {
        let span = TimeInterval {
            start_at: self.now,
            end_at: now,
        };
        self.now = now;
        let seconds = self.period.counted_s(span);
        if seconds > 0 {
            for (area, value) in self.area.all_mut().into_iter().zip(self.held.all()) {
                *area = plus(*area, times(*value, seconds.into())?)?;
            }
            for (highest, value) in self.highest.all_mut().into_iter().zip(self.held.all()) {
                *highest = (*highest).max(*value);
            }
        }
        Ok(())
    }

    /// Returns the value times seconds of each complete counted day.
    pub(crate) fn days(&self) -> &[Holdings<Decimal>] {
        &self.days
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

    /// Counts the elapsed hours of a repair and those in which the station is open.
    pub(crate) fn stop(&mut self, centers: &[usize], repair: TimeInterval, open_s: u64) {
        let seconds = self.period.counted_s(repair);
        self.stop_s += seconds;
        self.stop_open_s += open_s;
        for center in centers {
            self.centers[*center].stop += seconds;
            self.centers[*center].stop_open += open_s;
        }
    }

    /// Writes the values and hours into the result of the trial.
    pub(crate) fn fill(&self, basis: &CostBasis, values: &mut TrialValues) -> Result<(), SimError> {
        let seconds = Decimal::from(self.period.seconds());
        let mut areas = self.area;
        for day in &self.days {
            for (sum, area) in areas.all_mut().into_iter().zip(day.all()) {
                *sum = plus(*sum, *area)?;
            }
        }
        let tops = &self.highest;
        for (area, top, average, highest) in [
            (
                areas.purchased,
                tops.purchased,
                &mut values.purchased_value_avg,
                &mut values.purchased_value_max,
            ),
            (
                areas.assembly,
                tops.assembly,
                &mut values.assembly_value_avg,
                &mut values.assembly_value_max,
            ),
            (
                areas.finished,
                tops.finished,
                &mut values.finished_value_avg,
                &mut values.finished_value_max,
            ),
            (
                areas.stock,
                tops.stock,
                &mut values.stock_value_avg,
                &mut values.stock_value_max,
            ),
            (
                areas.wip,
                tops.wip,
                &mut values.wip_value_avg,
                &mut values.wip_value_max,
            ),
            (
                areas.transit,
                tops.transit,
                &mut values.transit_value_avg,
                &mut values.transit_value_max,
            ),
            (
                areas.processing,
                tops.processing,
                &mut values.processing_value_avg,
                &mut values.processing_value_max,
            ),
        ] {
            *average = per(area, seconds)?;
            *highest = top;
        }
        let sum = |read: fn(&Seconds) -> u64| hours(self.centers.iter().map(read).sum());
        values.setup_hours = sum(|row| row.setup);
        values.run_hours = sum(|row| row.run);
        values.stop_hours = hours(self.stop_s);
        values.stop_open_hours = Some(hours(self.stop_open_s));
        values.work_centers = basis
            .work_centers()
            .iter()
            .zip(&self.centers)
            .map(|(center, row)| WorkCenterHours {
                stop_open_hours: Some(round_stored(hours(row.stop_open))),
                ..work_center_hours(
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

/// The counted releases of one sales line at the end of the run.
#[derive(Debug, Clone, Default)]
pub(crate) struct LineEnd {
    /// Most days late of a shipped release, zero if all were on time.
    days_late: u32,
    /// Most days past the need date of a release that is not shipped.
    age: Option<u32>,
    /// Days at whose end a release was due and not shipped, without the last date.
    open_late: Vec<(NaiveDate, NaiveDate)>,
}

impl LineEnd {
    pub(crate) fn result(&self) -> LineResult {
        // The settings limit a run to 3650 days.
        let days = |days| u16::try_from(days).unwrap_or(u16::MAX);
        match self.age {
            Some(age) => LineResult::NotShipped {
                open_days: days(age),
            },
            None => LineResult::Shipped {
                days_late: days(self.days_late),
            },
        }
    }

    /// Returns the open and late days of each release, the earliest need date first.
    pub(crate) fn open_late(&self) -> &[(NaiveDate, NaiveDate)] {
        &self.open_late
    }
}

pub(crate) fn days_after(date: NaiveDate, need_date: NaiveDate) -> u32 {
    let days = date.signed_duration_since(need_date).num_days();
    u32::try_from(days).unwrap_or_default()
}

/// Returns the date of a shipment after the need date. A shipment at midnight belongs to the
/// day before. Absent means on time.
pub(crate) fn shipped_late_on(
    clock: &SimClock,
    need_date: NaiveDate,
    at: SchedTime,
) -> Result<Option<NaiveDate>, SimError> {
    if at <= clock.day(need_date)?.first_midnight_at {
        return Ok(None);
    }
    clock.date_at(SchedTime(at.0 - 1)).map(Some)
}

/// Counts the sales lines with a need date in the counted days, and the extra days.
///
/// Only the releases with such a need date decide about their line. Goods
/// that leave exactly at midnight leave at the end of the day before. A line that is
/// not shipped stayed open until the last extra day of the period. The answer has one
/// entry for each line in the order of the keys.
///
/// The books closed with some sales still open. Their positions decide about the late
/// lines of the last counted day, also if such a sale ships later.
pub(crate) fn count_sales(
    sales: &[Sale],
    clock: &SimClock,
    period: Period,
    open_at_end: &BTreeSet<usize>,
    values: &mut TrialValues,
) -> Result<Vec<LineEnd>, SimError> {
    let day_before = |date: NaiveDate| date.pred_opt().unwrap_or(date);
    let last_counted_day = day_before(period.end_date());
    let last_day = day_before(period.last_date());
    let mut extra_days = 0;
    let mut lines = BTreeMap::<_, LineEnd>::new();
    for (position, sale) in sales.iter().enumerate() {
        let need_date = sale.order.need_date;
        if !period.contains_date(need_date) {
            continue;
        }
        let line = lines.entry(&sale.order.line).or_default();
        match sale.shipped_at {
            Some(at) => {
                let Some(shipped_on) = shipped_late_on(clock, need_date, at)? else {
                    continue;
                };
                extra_days = extra_days.max(days_after(shipped_on, last_counted_day));
                let days_late = days_after(shipped_on, need_date);
                if open_at_end.contains(&position) {
                    line.open_late.push((need_date, period.end_date()));
                } else if days_late > 0 {
                    line.open_late.push((need_date, shipped_on));
                }
                line.days_late = line.days_late.max(days_late);
            }
            None => {
                extra_days = extra_days.max(days_after(last_day, last_counted_day));
                line.age = line.age.max(Some(days_after(last_day, need_date)));
                line.open_late.push((need_date, period.end_date()));
            }
        }
    }
    let mut lines: Vec<_> = lines.into_values().collect();
    for line in &mut lines {
        line.open_late.sort_unstable();
    }
    let average = |days: &[u32]| {
        let sum: u64 = days.iter().copied().map(u64::from).sum();
        Decimal::from(sum).checked_div(days.len().into())
    };
    let count = |lines: usize| {
        u32::try_from(lines).map_err(|_| error::arithmetic_overflow("number of sales lines"))
    };
    let ages: Vec<_> = lines.iter().filter_map(|line| line.age).collect();
    let late: Vec<_> = lines
        .iter()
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
    values.extra_days = Some(extra_days);
    Ok(lines)
}
