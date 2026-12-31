//! Dates of a run in seconds, and calendars cut to the horizon of one plan.
//!
//! PostgreSQL fills every table before the run. The simulation makes no time
//! zone calculation. All instants count seconds from the local midnight of
//! the start date.

use std::collections::BTreeMap;

use chrono::{Days, NaiveDate};
use mrp_core::ExtKey;
use sched_core::{
    LocalDay, PreExpandedCalendar, SchedTime, SiteDayTable, SiteWorkingDay, TimeInterval,
};

use crate::{SimError, error};

/// Bounds of one date in the planning time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockDay {
    /// First instant of the date.
    pub first_midnight_at: SchedTime,
    /// The interval and clock change used by the scheduler.
    pub local: LocalDay,
}

/// Dates, midnights and receiving cutoffs of the whole run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimClock {
    start_date: NaiveDate,
    days: Vec<ClockDay>,
    cutoffs: BTreeMap<ExtKey, Vec<SchedTime>>,
}

impl SimClock {
    /// Builds the clock from consecutive dates and one cutoff for each site and date.
    ///
    /// # Errors
    ///
    /// Returns an invalid clock if time zero is not a midnight of the start
    /// date, if the dates are not consecutive, or if a site has another
    /// number of cutoffs than there are dates.
    pub fn new(
        start_date: NaiveDate,
        days: Vec<ClockDay>,
        cutoffs: BTreeMap<ExtKey, Vec<SchedTime>>,
    ) -> Result<Self, SimError> {
        let midnight = |day: &ClockDay| day.first_midnight_at..=day.local.start_at;
        if !days
            .first()
            .is_some_and(|day| midnight(day).contains(&SchedTime(0)))
        {
            return Err(error::invalid_clock(
                "time zero must be a midnight of the start date",
            ));
        }
        // A skipped date may share its boundary with the next date, but
        // the clock must cover some time after the start of the run.
        if days.last().is_some_and(|day| day.local.end_at.0 <= 0) {
            return Err(error::invalid_clock(
                "the clock must cover time after midnight",
            ));
        }
        if days.iter().any(|day| {
            day.first_midnight_at > day.local.start_at
                || day.local.start_at > day.local.end_at
                || (day.local.start_at == day.local.end_at
                    && day.local.clock_change_at != Some(day.local.start_at))
        }) || days.array_windows().any(|[day, next]| {
            day.local.end_at != next.local.start_at
                || next.first_midnight_at < day.local.start_at
                || (next.first_midnight_at == day.local.start_at
                    && day.local.end_at != day.local.start_at)
        }) {
            return Err(error::invalid_clock("the dates must be consecutive"));
        }
        if u64::try_from(days.len())
            .ok()
            .and_then(|count| start_date.checked_add_days(Days::new(count)))
            .is_none()
        {
            return Err(error::invalid_clock("the last date is not supported"));
        }
        if let Some((site, _)) = cutoffs.iter().find(|(_, list)| list.len() != days.len()) {
            return Err(error::invalid_clock(format!(
                "site {} needs one cutoff for each date",
                site.0
            )));
        }
        Ok(Self {
            start_date,
            days,
            cutoffs,
        })
    }

    /// Returns the date of day zero.
    pub fn start_date(&self) -> NaiveDate {
        self.start_date
    }

    /// Returns every date of the clock in order.
    pub fn days(&self) -> &[ClockDay] {
        &self.days
    }

    /// Returns the first instant after the last date.
    ///
    /// The simulation uses it for every later time that no calendar covers.
    pub fn end_at(&self) -> SchedTime {
        // The clock has at least the start date.
        self.days
            .last()
            .map_or(SchedTime(0), |day| day.local.end_at)
    }

    /// Returns the number of a date, with zero for the start date.
    ///
    /// # Errors
    ///
    /// Returns an error for a date outside the clock.
    pub fn day_index(&self, date: NaiveDate) -> Result<usize, SimError> {
        usize::try_from(date.signed_duration_since(self.start_date).num_days())
            .ok()
            .filter(|index| *index < self.days.len())
            .ok_or_else(|| error::outside_clock(date.to_string()))
    }

    /// Returns the bounds of a date.
    ///
    /// # Errors
    ///
    /// Returns an error for a date outside the clock.
    pub fn day(&self, date: NaiveDate) -> Result<&ClockDay, SimError> {
        Ok(&self.days[self.day_index(date)?])
    }

    /// Returns the midnight of any date. A date before or after the clock keeps its order
    /// among these dates.
    pub(crate) fn midnight(&self, date: NaiveDate) -> SchedTime {
        let index = date.signed_duration_since(self.start_date).num_days();
        match usize::try_from(index).map(|index| self.days.get(index)) {
            Ok(Some(day)) => day.first_midnight_at,
            Ok(None) => {
                let last = i64::try_from(self.days.len()).unwrap_or(i64::MAX);
                let later = index.saturating_sub(last).saturating_mul(86_400);
                SchedTime(self.end_at().0.saturating_add(later))
            }
            // The due time of an old need keeps its order among other old needs.
            // An earlier clock change moves it by one hour, but never past another date.
            Err(_) => {
                let start = self.days.first().map_or(0, |day| day.first_midnight_at.0);
                SchedTime(start.saturating_add(index.saturating_mul(86_400)))
            }
        }
    }

    /// Returns the date that the local clock shows at an instant.
    ///
    /// # Errors
    ///
    /// Returns an error for an instant outside the clock.
    pub fn date_at(&self, at: SchedTime) -> Result<NaiveDate, SimError> {
        let outside = || error::outside_clock(format!("second {}", at.0));
        if self.days.last().is_none_or(|day| at >= day.local.end_at) {
            return Err(outside());
        }
        self.days
            .partition_point(|day| day.first_midnight_at <= at)
            .checked_sub(1)
            .and_then(|index| u64::try_from(index).ok())
            .and_then(|index| self.start_date.checked_add_days(Days::new(index)))
            .ok_or_else(outside)
    }

    /// Adds the seconds of a span to the dates on which they lie, as in the capacity of MRP.
    ///
    /// Seconds after the last date have no date and do not count.
    ///
    /// # Errors
    ///
    /// Returns an error for a span that starts before the clock.
    pub(crate) fn add_seconds(
        &self,
        span: TimeInterval,
        days: &mut BTreeMap<NaiveDate, i64>,
    ) -> Result<(), SimError> {
        let end_at = span.end_at.min(self.end_at());
        let mut from = span.start_at;
        while from < end_at {
            let date = self.date_at(from)?;
            let next = self.day_index(date)? + 1;
            let next = self.days.get(next).map(|day| day.first_midnight_at);
            let until = next.map_or(end_at, |midnight| midnight.min(end_at));
            *days.entry(date).or_default() += until.0 - from.0;
            from = until;
        }
        Ok(())
    }

    /// Returns the receiving cutoff of a site on a date, open or closed.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown site or a date outside the clock.
    pub fn cutoff(&self, site: &ExtKey, date: NaiveDate) -> Result<SchedTime, SimError> {
        let index = self.day_index(date)?;
        self.cutoffs
            .get(site)
            .map(|cutoffs| cutoffs[index])
            .ok_or_else(|| error::outside_clock(format!("the receiving cutoff of site {}", site.0)))
    }
}

/// The part of the run that one schedule covers.
///
/// The scheduler counts seconds from `now`. The simulation counts them from
/// the start of the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Horizon {
    now: SchedTime,
    end_at: SchedTime,
}

impl Horizon {
    /// Covers a positive number of seconds from an instant.
    ///
    /// # Errors
    ///
    /// Returns an error if the length is zero or the end is too large.
    pub fn new(now: SchedTime, seconds: u64) -> Result<Self, SimError> {
        now.0
            .checked_add_unsigned(seconds)
            .filter(|end| *end > now.0)
            .map(|end| Self {
                now,
                end_at: SchedTime(end),
            })
            .ok_or_else(|| error::outside_clock(format!("a horizon of {seconds} seconds")))
    }

    /// Returns the instant of the plan.
    pub fn now(self) -> SchedTime {
        self.now
    }

    /// Returns the end of the schedule in seconds of the run.
    pub fn end_at(self) -> SchedTime {
        self.end_at
    }

    /// Converts an instant of the run for the scheduler.
    ///
    /// # Errors
    ///
    /// Returns an error if the result is too large.
    pub fn relative(self, at: SchedTime) -> Result<SchedTime, SimError> {
        at.0.checked_sub(self.now.0)
            .map(SchedTime)
            .ok_or_else(|| error::outside_clock(format!("second {}", at.0)))
    }

    /// Converts an instant of the scheduler for the run.
    ///
    /// # Errors
    ///
    /// Returns an error if the result is too large.
    pub fn absolute(self, at: SchedTime) -> Result<SchedTime, SimError> {
        at.0.checked_add(self.now.0)
            .map(SchedTime)
            .ok_or_else(|| error::outside_clock(format!("second {}", at.0)))
    }

    /// Cuts a calendar to the horizon and counts its seconds from `now`.
    ///
    /// A station with a running operation or a repair is closed until its
    /// end. Give the calendar of such a station its own identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if an instant is too large.
    pub fn calendar(
        self,
        calendar: &PreExpandedCalendar,
        closed_until: Option<SchedTime>,
    ) -> Result<PreExpandedCalendar, SimError> {
        let from = closed_until.map_or(self.now, |end| end.max(self.now));
        let open = &calendar.intervals;
        let first = open.partition_point(|span| span.end_at <= from);
        let last = open.partition_point(|span| span.start_at < self.end_at);
        let mut intervals = Vec::with_capacity(last.saturating_sub(first));
        // A closure past the horizon leaves no open time.
        if from < self.end_at {
            for span in &open[first..last] {
                intervals.push(TimeInterval {
                    start_at: self.relative(span.start_at.max(from))?,
                    end_at: self.relative(span.end_at.min(self.end_at))?,
                });
            }
        }
        Ok(PreExpandedCalendar {
            calendar_id: calendar.calendar_id.clone(),
            intervals,
            weekly_open_s: calendar.weekly_open_s,
        })
    }

    /// Returns the working days from the first one that ends after `now`.
    ///
    /// The last day starts at or before the end of the horizon, as in a
    /// scheduling run on the database.
    ///
    /// # Errors
    ///
    /// Returns an error if an instant is too large.
    pub fn site_days(self, table: &SiteDayTable) -> Result<SiteDayTable, SimError> {
        let days = &table.working_days;
        let first = days.partition_point(|day| day.day_end_at <= self.now);
        let last = days.partition_point(|day| day.day_start_at <= self.end_at);
        let mut working_days = Vec::with_capacity(last.saturating_sub(first));
        for day in days.iter().take(last).skip(first) {
            working_days.push(SiteWorkingDay {
                day_start_at: self.relative(day.day_start_at)?,
                day_end_at: self.relative(day.day_end_at)?,
                cutoff_at: self.relative(day.cutoff_at)?,
            });
        }
        Ok(SiteDayTable {
            id: table.id.clone(),
            working_days,
        })
    }

    /// Returns the local days from the one that contains `now` past the horizon.
    ///
    /// # Errors
    ///
    /// Returns an error if the clock ends before the horizon.
    pub fn local_days(self, clock: &SimClock) -> Result<Vec<LocalDay>, SimError> {
        let days = clock.days();
        if days
            .last()
            .is_none_or(|day| day.local.end_at <= self.end_at)
        {
            return Err(error::outside_clock("the end of the schedule"));
        }
        let first = days.partition_point(|day| day.local.end_at <= self.now);
        let last = days.partition_point(|day| day.local.start_at <= self.end_at);
        days[first..last]
            .iter()
            .map(|day| {
                Ok(LocalDay {
                    start_at: self.relative(day.local.start_at)?,
                    end_at: self.relative(day.local.end_at)?,
                    clock_change_at: day
                        .local
                        .clock_change_at
                        .map(|at| self.relative(at))
                        .transpose()?,
                })
            })
            .collect()
    }
}
