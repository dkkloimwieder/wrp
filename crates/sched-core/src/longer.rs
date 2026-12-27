//! Longer shifts for a calculation with extra hours.

use std::collections::BTreeMap;

use crate::{SchedTime, TimeInterval, intervals};

/// Open time of a station with extra hours.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LongerShifts {
    /// Sorted open intervals with the extra time.
    pub open: Vec<TimeInterval>,
    /// Only the extra time, in order.
    pub added: Vec<TimeInterval>,
    /// Whether the next shift takes a part of the extra time of a day.
    pub cut: bool,
}

/// The stored shifts of a calendar before anything joins or cuts them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredShifts {
    /// Each shift and each special opening, also those from before the start.
    pub shifts: Vec<TimeInterval>,
    /// Closed times that win over every shift.
    pub closed: Vec<TimeInterval>,
}

/// Lets a station work longer after its last shift of each day.
///
/// A shift that starts today and ends tomorrow belongs to today. The extra time ends at the
/// start of the next shift or at `end_at` at the latest, and a closed time stays closed. A day
/// on which no shift has open time gets none.
///
/// Give the open time from second zero on, which joins shifts that touch, and the first
/// instant of each date in order.
#[must_use]
pub fn longer_shifts(
    open: &[TimeInterval],
    stored: &StoredShifts,
    midnights: &[SchedTime],
    end_at: SchedTime,
    extra_s: u32,
) -> LongerShifts {
    let mut closed = stored.closed.clone();
    closed.sort_unstable_by_key(|span| span.start_at);
    let closed = intervals::union(&closed, &[]);
    // Shifts from before the first date can count as one day, because only the last one of
    // them can reach into the run.
    let day = |at: SchedTime| midnights.partition_point(|midnight| *midnight <= at);
    let mut last_ends = BTreeMap::<usize, SchedTime>::new();
    for shift in &stored.shifts {
        let next = closed.partition_point(|span| span.end_at < shift.end_at);
        let works = closed
            .get(next)
            .is_none_or(|span| span.start_at > shift.start_at);
        if works {
            let end = last_ends.entry(day(shift.start_at)).or_insert(shift.end_at);
            *end = shift.end_at.max(*end);
        }
    }
    let mut added = Vec::new();
    let mut cut = false;
    for from in last_ends.into_values().filter(|_| extra_s > 0) {
        let wanted = SchedTime(from.0.saturating_add(extra_s.into()));
        let next = open.get(open.partition_point(|span| span.end_at <= from));
        let next = next.map_or(end_at, |span| span.start_at.max(from));
        cut |= next < wanted.min(end_at);
        let mut start_at = from.max(SchedTime(0));
        let until = wanted.min(next).min(end_at);
        let first = closed.partition_point(|span| span.end_at <= start_at);
        for span in &closed[first..] {
            if span.start_at >= until {
                break;
            }
            if start_at < span.start_at {
                let end_at = span.start_at;
                added.push(TimeInterval { start_at, end_at });
            }
            start_at = span.end_at;
        }
        if start_at < until {
            let end_at = until;
            added.push(TimeInterval { start_at, end_at });
        }
    }
    added.sort_unstable_by_key(|span| span.start_at);
    let added = intervals::union(&added, &[]);
    LongerShifts {
        open: intervals::union(open, &added),
        added,
        cut,
    }
}

#[cfg(test)]
mod tests {
    use super::{SchedTime, StoredShifts, TimeInterval, intervals, longer_shifts};

    const HOUR: i64 = 3_600;

    fn hours(rows: &[(i64, i64)]) -> Vec<TimeInterval> {
        let rows = rows.iter();
        rows.map(|(start, end)| TimeInterval {
            start_at: SchedTime(start * HOUR),
            end_at: SchedTime(end * HOUR),
        })
        .collect()
    }

    fn longer(shifts: &[(i64, i64)], extra: u32) -> (Vec<TimeInterval>, bool) {
        with_closed(shifts, &[], shifts, extra)
    }

    /// Gives the open time in the form of a calendar, which joins shifts that touch.
    fn with_closed(
        shifts: &[(i64, i64)],
        closed: &[(i64, i64)],
        open: &[(i64, i64)],
        extra: u32,
    ) -> (Vec<TimeInterval>, bool) {
        let midnights: Vec<_> = (0..5).map(|day| SchedTime(day * 24 * HOUR)).collect();
        let end_at = SchedTime(5 * 24 * HOUR);
        let stored = StoredShifts {
            shifts: hours(shifts),
            closed: hours(closed),
        };
        let open = intervals::union(&hours(open), &[]);
        let found = longer_shifts(&open, &stored, &midnights, end_at, extra * 3_600);
        (found.open, found.cut)
    }

    #[test]
    fn only_the_last_shift_of_a_day_gets_longer() {
        // Two shifts on the first day, none on the second and one on the third.
        let open = [(6, 10), (12, 16), (54, 62)];
        let more = hours(&[(6, 10), (12, 18), (54, 64)]);
        assert_eq!(longer(&open, 2), (more, false));
        assert_eq!(longer(&open, 0), (hours(&open), false));
    }

    #[test]
    fn a_night_shift_belongs_to_the_day_of_its_start() {
        // From 22:00 to 06:00, and the next day starts with a shift at 07:00.
        let open = [(8, 16), (22, 30), (31, 39)];
        assert_eq!(
            longer(&open, 1),
            (hours(&[(8, 16), (22, 39 + 1)]), false),
            "the extra hour fills the gap"
        );
        assert_eq!(longer(&open, 2), (hours(&[(8, 16), (22, 41)]), true));
    }

    #[test]
    fn extra_time_can_pass_midnight_and_ends_with_the_calendar() {
        assert_eq!(longer(&[(14, 23)], 4), (hours(&[(14, 27)]), false));
        assert_eq!(longer(&[(110, 118)], 4), (hours(&[(110, 120)]), false));
    }

    #[test]
    fn a_station_that_is_always_open_gets_no_time() {
        let shifts: Vec<_> = (0..5).map(|day| (day * 24, day * 24 + 24)).collect();
        assert_eq!(longer(&shifts, 2), (hours(&[(0, 120)]), true));
    }

    #[test]
    fn a_shift_that_touches_the_night_shift_is_not_the_last_one() {
        // From 06:00 to 14:00 and from 22:00 to 06:00. No day has time after its night shift.
        let shifts = [(6, 14), (22, 30), (30, 38), (46, 54), (54, 62)];
        let (open, cut) = longer(&shifts, 2);
        // Only the last day has no night shift.
        assert_eq!(open, hours(&[(6, 14), (22, 38), (46, 64)]));
        assert!(cut);
    }

    #[test]
    fn a_closed_time_in_the_night_stays_closed() {
        // The second night has no work from 01:00 to 03:00.
        let shifts = [(22, 30), (46, 54)];
        let open = [(22, 25), (27, 30), (46, 54)];
        assert_eq!(
            with_closed(&shifts, &[(25, 27)], &open, 2),
            (hours(&[(22, 25), (27, 32), (46, 56)]), false)
        );
        // The extra time itself can be closed too, and a day without work gets none.
        let open = [(22, 30)];
        assert_eq!(
            with_closed(&shifts, &[(31, 33), (46, 54)], &open, 4),
            (hours(&[(22, 31), (33, 34)]), false)
        );
    }

    #[test]
    fn the_night_shift_before_the_start_gets_its_extra_time() {
        let open = [(0, 6), (22, 30)];
        assert_eq!(
            with_closed(&[(-26, -18), (-2, 6), (22, 30)], &[], &open, 2),
            (hours(&[(0, 8), (22, 32)]), false)
        );
    }
}
