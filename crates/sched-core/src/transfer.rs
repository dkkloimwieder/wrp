//! Dispatch and arrival of one transfer.

use crate::validate::Validated;
use crate::{LocalDay, SchedTime, SchedTransfer, SiteWorkingDay};

const DAY_S: i64 = 86_400;

/// Calendars and transit time that decide when a transfer leaves and arrives.
///
/// Use [Self::first_trip] to get the same dispatch and arrival as [crate::schedule].
#[derive(Debug, Clone, Copy)]
pub struct TransferRoute<'a> {
    /// Working days of the origin, ordered and disjoint.
    pub src_days: &'a [SiteWorkingDay],
    /// Working days of the destination, ordered and disjoint.
    pub dst_days: &'a [SiteWorkingDay],
    /// Consecutive dates of the planning time zone, open or closed.
    pub local_days: &'a [LocalDay],
    /// Calendar days in transit at the same local time.
    pub transit_days: u32,
}

/// Departure and physical arrival, before goods processing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trip {
    /// Departure from the origin on an open day.
    pub dispatch_at: SchedTime,
    /// Arrival at the destination on an open day.
    pub arrival_at: SchedTime,
}

/// Resolves the calendars of a validated transfer.
pub(crate) fn route<'a>(view: &Validated<'a>, transfer: &SchedTransfer) -> TransferRoute<'a> {
    TransferRoute {
        src_days: &view.site_day_tables[&transfer.src_site_location_id].working_days,
        dst_days: &view.site_day_tables[&transfer.dst_site_location_id].working_days,
        local_days: view.local_days,
        transit_days: transfer.transit_days,
    }
}

impl TransferRoute<'_> {
    /// Returns the first trip that leaves at or after the given instant.
    ///
    /// The ready time is the latest of the origin of the snapshot, the planned
    /// dispatch, the bound of every supply with its lag and the date of external
    /// parts. The caller compares the arrival with its horizon.
    ///
    /// Without transit days the goods leave and arrive at one instant, on the
    /// first day that is open at both sites. Otherwise the arrival keeps the
    /// local time of the dispatch, or moves to the start of the next working day
    /// of the destination. Return `None` if the given days end before the trip.
    pub fn first_trip(&self, ready_at: SchedTime) -> Option<Trip> {
        if self.transit_days == 0 {
            let at = first_common_open(self.src_days, self.dst_days, ready_at)?;
            return Some(Trip {
                dispatch_at: at,
                arrival_at: at,
            });
        }
        let dispatch_at = first_open(self.src_days, ready_at)?;
        let nominal = add_local_days(self.local_days, dispatch_at, self.transit_days)?;
        Some(Trip {
            dispatch_at,
            arrival_at: first_open(self.dst_days, nominal)?,
        })
    }

    /// Returns the latest dispatch that still arrives by the given instant.
    pub(crate) fn latest_dispatch(&self, arrive_by: SchedTime) -> Option<SchedTime> {
        let mut dispatch_at = last_open(self.dst_days, arrive_by)?;
        if self.transit_days == 0 {
            loop {
                let common = last_open(self.src_days, dispatch_at)?;
                dispatch_at = last_open(self.dst_days, common)?;
                if common == dispatch_at {
                    return Some(common);
                }
            }
        }
        let days = usize::try_from(self.transit_days).ok()?;
        let nominal = move_days(self.local_days, dispatch_at, false, |i| i.checked_sub(days))?;
        dispatch_at = last_open(self.src_days, nominal)?;
        // A clock change on either day can make this trip late by the size of
        // the change at most. No later dispatch arrives in time.
        while self
            .first_trip(dispatch_at)
            .is_none_or(|trip| trip.arrival_at > arrive_by)
        {
            dispatch_at = last_open(self.src_days, SchedTime(dispatch_at.0.checked_sub(1)?))?;
        }
        Some(dispatch_at)
    }
}

/// Returns the first instant on a working day at or after the given one.
///
/// A site is open for the whole local day, independent of its shifts and its
/// receiving cutoff. The days must be ordered and disjoint. Return `None` after
/// the last working day.
pub fn first_open(days: &[SiteWorkingDay], at: SchedTime) -> Option<SchedTime> {
    let day = days.get(days.partition_point(|day| day.day_end_at <= at))?;
    Some(at.max(day.day_start_at))
}

/// Returns the first instant at or after the given one on a day that is open at both sites.
///
/// Return `None` if the sites have no later common working day.
pub fn first_common_open(
    src_days: &[SiteWorkingDay],
    dst_days: &[SiteWorkingDay],
    at: SchedTime,
) -> Option<SchedTime> {
    let mut at = first_open(src_days, at)?;
    loop {
        let common = first_open(dst_days, at)?;
        if common == at {
            return Some(at);
        }
        at = first_open(src_days, common)?;
    }
}

/// Returns the same local time on a later date.
///
/// The clock shows one time twice after it goes back, and skips times when it
/// goes forward. Use the first midnight for a new day. For other times use the later instant
/// and read a skipped time on the old clock.
///
/// The days must be consecutive. Return `None` if they do not cover both dates.
pub fn add_local_days(local_days: &[LocalDay], at: SchedTime, days: u32) -> Option<SchedTime> {
    let days = usize::try_from(days).ok()?;
    move_days(local_days, at, days > 0, |index| index.checked_add(days))
}

fn last_open(days: &[SiteWorkingDay], at: SchedTime) -> Option<SchedTime> {
    let next = days.partition_point(|day| day.day_start_at <= at);
    let day = days.get(next.checked_sub(1)?)?;
    Some(SchedTime(at.0.min(day.day_end_at.0.checked_sub(1)?)))
}

fn move_days(
    days: &[LocalDay],
    at: SchedTime,
    forward: bool,
    target: impl FnOnce(usize) -> Option<usize>,
) -> Option<SchedTime> {
    let index = days.partition_point(|day| day.end_at <= at);
    let from = days.get(index).filter(|day| day.start_at <= at)?;
    let target = target(index)?;
    let to = days.get(target)?;
    let mut clock_s = at.0.checked_sub(from.start_at.0)?;
    if from.clock_change_at.is_some_and(|change| change <= at) {
        clock_s = clock_s.checked_add(clock_step(from)?)?;
    }
    // The inverse search needs the latest possible dispatch.
    if forward && clock_s == 0 {
        return Some(to.start_at);
    }
    // A rollback after midnight can repeat the end of the previous date.
    // Resolve that wall time on the later offset, just as within a day.
    if let Some(next) = days.get(target + 1)
        && let Some(change) = next.clock_change_at
        && let Some(later) = next.end_at.0.checked_sub(2 * DAY_S)?.checked_add(clock_s)
        && later >= change.0
    {
        return Some(SchedTime(later));
    }
    let old_clock = to.start_at.0.checked_add(clock_s)?;
    let new_clock = old_clock.checked_sub(clock_step(to)?)?;
    let changed = to
        .clock_change_at
        .is_some_and(|change| change.0 <= new_clock);
    Some(SchedTime(if changed { new_clock } else { old_clock }))
}

// How far the clock goes forward on a day, negative if it goes back.
fn clock_step(day: &LocalDay) -> Option<i64> {
    DAY_S.checked_sub(day.end_at.0.checked_sub(day.start_at.0)?)
}

#[cfg(test)]
mod tests {
    use super::{DAY_S, TransferRoute, add_local_days, first_common_open, first_open};
    use crate::{LocalDay, SchedTime, SiteWorkingDay};

    // Ten dates with one clock change on the sixth, given in seconds.
    fn local_days(change: i64, step: i64) -> Vec<LocalDay> {
        (0..10)
            .map(|i| {
                let later = |t| if i > 5 { t - step } else { t };
                LocalDay {
                    start_at: SchedTime(later(i * DAY_S)),
                    end_at: SchedTime(later((i + 1) * DAY_S) - if i == 5 { step } else { 0 }),
                    clock_change_at: (i == 5).then_some(SchedTime(5 * DAY_S + change)),
                }
            })
            .collect()
    }

    fn open(days: &[LocalDay], closed: &[usize]) -> Vec<SiteWorkingDay> {
        let open = days.iter().enumerate().filter(|(i, _)| !closed.contains(i));
        open.map(|(_, day)| SiteWorkingDay {
            day_start_at: day.start_at,
            day_end_at: day.end_at,
            cutoff_at: day.start_at,
        })
        .collect()
    }

    #[test]
    fn latest_dispatch_is_the_greatest_that_arrives_in_time() {
        const TICK: i64 = 600;
        for (change, step) in [
            (2 * 3600, 3600),
            (3 * 3600, -3600),
            (0, 3600),
            (24 * 3600, -3600),
        ] {
            let days = local_days(change, step);
            for (west, east) in [
                (&[][..], &[][..]),
                (&[3, 4][..], &[5][..]),
                (&[0, 5][..], &[4, 6, 9][..]),
            ] {
                let (src, dst) = (open(&days, west), open(&days, east));
                for transit_days in 0..=3 {
                    let route = TransferRoute {
                        src_days: &src,
                        dst_days: &dst,
                        local_days: &days,
                        transit_days,
                    };
                    let last = days[9].end_at.0;
                    // One second before a tick covers the last second of a day.
                    let instants = || (0..=last / TICK).flat_map(|i| [i * TICK - 1, i * TICK]);
                    let trips: Vec<_> = instants()
                        .map(|t| (t, route.first_trip(SchedTime(t))))
                        .collect();
                    for by in (0..=last).step_by(1800) {
                        let expected = trips
                            .iter()
                            .filter(|(t, trip)| {
                                trip.is_some_and(|trip| {
                                    trip.dispatch_at.0 == *t && trip.arrival_at.0 <= by
                                })
                            })
                            .map(|&(t, _)| SchedTime(t))
                            .max();
                        assert_eq!(
                            route.latest_dispatch(SchedTime(by)).filter(|t| t.0 >= 0),
                            expected,
                            "change {change}, step {step}, closed {west:?} and {east:?}, \
                             transit {transit_days}, by {by}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn casey_late_evening() {
        // Casey repeats 23:30 when day five rolls back three hours at 02:00.
        // One transit day from 23:30 on day three takes 27 hours.
        let days = local_days(7200, -10800);
        let dispatch = SchedTime(4 * DAY_S - 1800);
        assert_eq!(
            add_local_days(&days, dispatch, 1),
            Some(SchedTime(dispatch.0 + 27 * 3600))
        );
    }

    #[test]
    fn transit_to_repeated_midnight_uses_first_instant() {
        let days = local_days(3600, -3600);
        // The first midnight is 24 hours after the previous one, not 25.
        assert_eq!(
            add_local_days(&days, days[4].start_at, 1),
            Some(days[5].start_at)
        );
    }

    #[test]
    fn helpers_return_none_outside_their_days() {
        let days = local_days(2 * 3600, 3600);
        let (src, dst) = (open(&days, &[0, 2, 8, 9]), open(&days, &[1, 3, 8, 9]));
        let at = |date: i64| SchedTime(date * DAY_S);
        assert_eq!(first_open(&src, at(0)), Some(at(1)));
        assert_eq!(
            first_open(&src, SchedTime(at(1).0 + 5)),
            Some(SchedTime(at(1).0 + 5))
        );
        assert_eq!(first_common_open(&src, &dst, at(1)), Some(at(4)));
        assert_eq!(first_open(&src, days[8].start_at), None);
        assert_eq!(first_common_open(&src, &dst, days[8].start_at), None);
        assert_eq!(add_local_days(&days, at(1), 2), Some(at(3)));
        assert_eq!(add_local_days(&days, at(1), 9), None);
        assert_eq!(add_local_days(&days, at(1), u32::MAX), None);
        assert_eq!(add_local_days(&days, SchedTime(-1), 0), None);
        assert_eq!(add_local_days(&[], at(1), 0), None);
    }
}
