//! Working-day arithmetic for site and vendor calendars.

use std::iter::successors;

use chrono::{Datelike, NaiveDate};

use crate::{CalendarDef, PlanError, error};

pub(crate) const CLOSED_DAY_LIMIT: u32 = 366;

/// A working calendar borrowed from a planning snapshot.
///
/// Each working day found resets the count of consecutive closed dates.
/// A search returns a [scheduling conflict](PlanError::is_scheduling_conflict)
/// after 366 consecutive closed dates or if it runs out of representable dates.
/// For a common working day, both calendars must be open on the same date.
#[derive(Debug)]
pub struct Calendar<'a> {
    def: &'a CalendarDef,
}

impl<'a> Calendar<'a> {
    /// Borrows the weekly schedule and dated exceptions.
    pub fn new(def: &'a CalendarDef) -> Self {
        Self { def }
    }

    /// Returns whether the date is open, giving dated exceptions priority.
    pub fn is_working_day(&self, date: NaiveDate) -> bool {
        self.def.exceptions.get(&date).copied().unwrap_or_else(|| {
            let bit = date.weekday().num_days_from_monday();
            self.def.workday_mask & (1 << bit) != 0
        })
    }

    /// Finds the first working day on or after the given date.
    pub fn next_working_day(&self, date: NaiveDate) -> Result<NaiveDate, PlanError> {
        self.add_working_days(date, 0)
    }

    /// Finds the last working day on or before the given date.
    pub fn prev_working_day(&self, date: NaiveDate) -> Result<NaiveDate, PlanError> {
        self.sub_working_days(date, 0)
    }

    /// Finds the n-th working day strictly after the start, even if the start is closed.
    ///
    /// Zero returns the first working day on or after the start.
    pub fn add_working_days(&self, start: NaiveDate, n: u32) -> Result<NaiveDate, PlanError> {
        search(start, n, NaiveDate::succ_opt, |date| {
            self.is_working_day(date)
        })
        .ok_or_else(|| error::calendar_exhausted(self.def.id.clone()))
    }

    /// Finds the n-th working day strictly before the start, even if the start is closed.
    ///
    /// Zero returns the last working day on or before the start.
    pub fn sub_working_days(&self, start: NaiveDate, n: u32) -> Result<NaiveDate, PlanError> {
        search(start, n, NaiveDate::pred_opt, |date| {
            self.is_working_day(date)
        })
        .ok_or_else(|| error::calendar_exhausted(self.def.id.clone()))
    }

    /// Finds the first day on or after the start when both sites are open.
    pub fn common_working_day(
        &self,
        destination: &Calendar<'_>,
        start: NaiveDate,
    ) -> Result<NaiveDate, PlanError> {
        self.find_common_day(destination, start, NaiveDate::succ_opt)
            .ok_or_else(|| {
                error::scheduling_conflict(self.def.id.clone(), destination.def.id.clone())
            })
    }

    /// Finds the last shared working day in the backward window, if any.
    pub(crate) fn prev_common_working_day(
        &self,
        destination: &Calendar<'_>,
        deadline: NaiveDate,
    ) -> Option<NaiveDate> {
        self.find_common_day(destination, deadline, NaiveDate::pred_opt)
    }

    fn find_common_day(
        &self,
        destination: &Calendar<'_>,
        start: NaiveDate,
        step: fn(&NaiveDate) -> Option<NaiveDate>,
    ) -> Option<NaiveDate> {
        search(start, 0, step, |date| {
            self.is_working_day(date) && destination.is_working_day(date)
        })
    }
}

fn search(
    start: NaiveDate,
    n: u32,
    step: fn(&NaiveDate) -> Option<NaiveDate>,
    is_open: impl Fn(NaiveDate) -> bool,
) -> Option<NaiveDate> {
    let first = if n == 0 { start } else { step(&start)? };
    let mut remaining = n.max(1);
    let mut consecutive_closed = 0;
    for date in successors(Some(first), step) {
        if is_open(date) {
            consecutive_closed = 0;
            remaining -= 1;
            if remaining == 0 {
                return Some(date);
            }
        } else {
            consecutive_closed += 1;
            if consecutive_closed == CLOSED_DAY_LIMIT {
                return None;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use proptest::prelude::*;

    use super::Calendar;
    use crate::{CalendarDef, ExtKey, PlanError, fixture::day};

    const WEEKDAYS: u8 = 0b001_1111;
    const DAILY: u8 = 0b111_1111;

    fn schedule(name: &str, workday_mask: u8) -> CalendarDef {
        CalendarDef {
            id: ExtKey(name.into()),
            workday_mask,
            exceptions: Default::default(),
        }
    }

    #[test]
    fn mask_runs_from_monday_to_sunday() {
        for weekday in 0..7 {
            let def = schedule("weekly", 1 << weekday);
            let calendar = Calendar::new(&def);
            for date in 0..7 {
                assert_eq!(calendar.is_working_day(day(date)), date == weekday);
            }
        }
    }

    #[test]
    fn zero_and_one_day_offsets_across_a_weekend() -> Result<(), PlanError> {
        let def = schedule("weekdays", WEEKDAYS);
        let calendar = Calendar::new(&def);
        let (friday, saturday, monday) = (day(4), day(5), day(7));

        assert_eq!(calendar.next_working_day(friday)?, friday);
        assert_eq!(calendar.prev_working_day(monday)?, monday);
        assert_eq!(calendar.add_working_days(friday, 0)?, friday);
        assert_eq!(calendar.sub_working_days(monday, 0)?, monday);
        assert_eq!(calendar.add_working_days(saturday, 0)?, monday);
        assert_eq!(calendar.sub_working_days(saturday, 0)?, friday);
        assert_eq!(calendar.add_working_days(saturday, 1)?, monday);
        assert_eq!(calendar.sub_working_days(saturday, 1)?, friday);
        assert_eq!(calendar.add_working_days(friday, 1)?, monday);
        assert_eq!(calendar.sub_working_days(monday, 1)?, friday);
        Ok(())
    }

    #[test]
    fn exceptions_close_friday_and_open_saturday() -> Result<(), PlanError> {
        let mut def = schedule("weekdays", WEEKDAYS);
        def.exceptions.insert(day(4), false);
        def.exceptions.insert(day(5), true);
        let calendar = Calendar::new(&def);

        assert_eq!(calendar.next_working_day(day(4))?, day(5));
        assert_eq!(calendar.prev_working_day(day(6))?, day(5));
        assert_eq!(calendar.add_working_days(day(3), 1)?, day(5));
        assert_eq!(calendar.sub_working_days(day(5), 1)?, day(3));
        Ok(())
    }

    #[test]
    fn row_06_five_working_days_on_an_all_days_calendar() -> Result<(), PlanError> {
        let def = schedule("daily", DAILY);
        let calendar = Calendar::new(&def);
        assert_eq!(calendar.add_working_days(day(0), 5)?, day(5));
        assert_eq!(calendar.sub_working_days(day(2), 5)?, day(-3));
        Ok(())
    }

    #[test]
    fn offsets_can_exceed_366_working_days_within_the_date_range() -> Result<(), PlanError> {
        let def = schedule("daily", DAILY);
        let calendar = Calendar::new(&def);
        assert_eq!(calendar.add_working_days(day(0), 367)?, day(367));
        assert_eq!(calendar.sub_working_days(day(0), 367)?, day(-367));
        for result in [
            calendar.add_working_days(NaiveDate::MAX, 1),
            calendar.sub_working_days(NaiveDate::MIN, 1),
        ] {
            assert!(result.is_err_and(|error| error.is_scheduling_conflict()
                && error.exhausted_calendar() == Some(&def.id)
                && error.conflicting_calendars().is_none()));
        }
        Ok(())
    }

    #[test]
    fn each_working_day_resets_the_closed_day_count() -> Result<(), PlanError> {
        let mut def = schedule("shutdowns", DAILY);
        def.exceptions = (1..366)
            .chain(367..732)
            .map(|offset| (day(offset), false))
            .collect();
        let calendar = Calendar::new(&def);
        assert_eq!(calendar.add_working_days(day(0), 2)?, day(732));
        assert_eq!(calendar.sub_working_days(day(732), 2)?, day(0));

        def.exceptions.insert(day(732), false);
        let calendar = Calendar::new(&def);
        for result in [
            calendar.add_working_days(day(0), 2),
            calendar.sub_working_days(day(734), 2),
        ] {
            assert!(result.is_err_and(|e| e.is_scheduling_conflict()));
        }
        Ok(())
    }

    #[test]
    fn three_hundred_weekdays_span_sixty_weeks() -> Result<(), PlanError> {
        let def = schedule("weekdays", WEEKDAYS);
        let calendar = Calendar::new(&def);
        assert_eq!(calendar.add_working_days(day(0), 300)?, day(420));
        assert_eq!(calendar.sub_working_days(day(420), 300)?, day(0));
        Ok(())
    }

    #[test]
    fn inclusive_search_counts_the_start_in_its_366_dates() -> Result<(), PlanError> {
        let mut def = schedule("shutdown", DAILY);
        def.exceptions = (0..366).map(|offset| (day(offset), false)).collect();
        let calendar = Calendar::new(&def);
        assert_eq!(calendar.next_working_day(day(1))?, day(366));
        assert_eq!(calendar.prev_working_day(day(364))?, day(-1));
        assert!(
            calendar
                .next_working_day(day(0))
                .is_err_and(|e| e.is_scheduling_conflict())
        );
        assert!(
            calendar
                .prev_working_day(day(365))
                .is_err_and(|e| e.is_scheduling_conflict())
        );
        Ok(())
    }

    #[test]
    fn first_common_weekday_from_saturday_is_monday() -> Result<(), PlanError> {
        let source = schedule("source", WEEKDAYS);
        let destination = schedule("destination", WEEKDAYS);
        let (saturday, monday) = (day(5), day(7));
        let first =
            Calendar::new(&source).common_working_day(&Calendar::new(&destination), saturday)?;
        assert_eq!(first, monday);
        Ok(())
    }

    #[test]
    fn disjoint_weeks_can_share_an_exception_inside_the_window() -> Result<(), PlanError> {
        let source = schedule("source", WEEKDAYS);
        let mut destination = schedule("destination", 0b110_0000);
        let calendar = Calendar::new(&source);
        let result = calendar.common_working_day(&Calendar::new(&destination), day(0));
        assert!(result.is_err_and(|error| error.is_scheduling_conflict()
            && error.conflicting_calendars() == Some((&source.id, &destination.id))));

        destination.exceptions.insert(day(365), true);
        let other = Calendar::new(&destination);
        assert_eq!(calendar.common_working_day(&other, day(0))?, day(365));
        assert_eq!(calendar.common_working_day(&other, day(365))?, day(365));
        assert!(
            calendar
                .common_working_day(&other, day(-1))
                .is_err_and(|e| e.is_scheduling_conflict())
        );
        Ok(())
    }

    proptest! {
        #[test]
        fn adding_then_subtracting_returns_to_a_working_start(
            mask in 1u8..=DAILY,
            start in -365i32..=365,
            exceptions in prop::collection::btree_map(0i32..=365, any::<bool>(), 0..=12),
            n in 0u32..=400,
        ) {
            let mut def = schedule("generated", mask);
            def.exceptions = exceptions.into_iter()
                .map(|(offset, open)| (day(start + offset), open))
                .collect();
            let calendar = Calendar::new(&def);
            let start = calendar.next_working_day(day(start))?;
            prop_assert!(calendar.is_working_day(start));
            let end = calendar.add_working_days(start, n)?;
            prop_assert!(calendar.is_working_day(end));
            prop_assert_eq!(calendar.sub_working_days(end, n)?, start);
        }
    }
}
