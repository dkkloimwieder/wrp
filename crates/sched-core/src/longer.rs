//! Longer shifts for a calculation with extra hours.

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

/// Lets a station work longer after its last shift of each day.
///
/// A shift that starts today and ends tomorrow belongs to today. The extra time ends at the
/// start of the next shift or at `end_at` at the latest. A day without a shift stays closed.
///
/// Give sorted disjoint intervals and the first instant of each date in order.
#[must_use]
pub fn longer_shifts(
    open: &[TimeInterval],
    midnights: &[SchedTime],
    end_at: SchedTime,
    extra_s: u32,
) -> LongerShifts {
    let day = |at: SchedTime| midnights.partition_point(|midnight| *midnight <= at);
    let mut added = Vec::new();
    let mut cut = false;
    for (index, shift) in open.iter().enumerate() {
        let next = open.get(index + 1).map(|next| next.start_at);
        if extra_s == 0 || next.is_some_and(|next| day(next) == day(shift.start_at)) {
            continue;
        }
        let wanted = SchedTime(shift.end_at.0.saturating_add(extra_s.into()));
        // Shifts without a gap are one interval. Then only the last of its days gets more time.
        let last = SchedTime(shift.end_at.0.saturating_sub(1));
        cut |= next.is_some_and(|next| wanted > next) || day(last) > day(shift.start_at) + 1;
        let until = wanted.min(next.unwrap_or(end_at)).min(end_at);
        if shift.end_at < until {
            added.push(TimeInterval {
                start_at: shift.end_at,
                end_at: until,
            });
        }
    }
    LongerShifts {
        open: intervals::union(open, &added),
        added,
        cut,
    }
}

#[cfg(test)]
mod tests {
    use super::{SchedTime, TimeInterval, longer_shifts};

    const HOUR: i64 = 3_600;

    fn hours(rows: &[(i64, i64)]) -> Vec<TimeInterval> {
        let rows = rows.iter();
        rows.map(|(start, end)| TimeInterval {
            start_at: SchedTime(start * HOUR),
            end_at: SchedTime(end * HOUR),
        })
        .collect()
    }

    fn longer(open: &[(i64, i64)], extra: u32) -> (Vec<TimeInterval>, bool) {
        let midnights: Vec<_> = (0..5).map(|day| SchedTime(day * 24 * HOUR)).collect();
        let end_at = SchedTime(5 * 24 * HOUR);
        let found = longer_shifts(&hours(open), &midnights, end_at, extra * 3_600);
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
        assert_eq!(longer(&[(0, 120)], 2), (hours(&[(0, 120)]), true));
    }
}
