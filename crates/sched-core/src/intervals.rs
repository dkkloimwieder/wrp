//! Operations on half-open intervals in elapsed seconds.
//!
//! Calendar inputs are sorted, nonempty intervals within the horizon.
//! A calendar itself may be empty. Touching windows count as continuous.

use crate::{Direction, SchedError, SchedTime, TimeInterval, error};

fn append_coalesced(result: &mut Vec<TimeInterval>, window: TimeInterval) {
    if let Some(last) = result.last_mut()
        && window.start_s <= last.end_s
    {
        last.end_s = last.end_s.max(window.end_s);
    } else {
        result.push(window);
    }
}

fn overlap(a: TimeInterval, b: TimeInterval) -> Option<TimeInterval> {
    let start_s = a.start_s.max(b.start_s);
    let end_s = a.end_s.min(b.end_s);
    (start_s < end_s).then_some(TimeInterval { start_s, end_s })
}

fn length_s(window: TimeInterval) -> u64 {
    window.end_s.0.abs_diff(window.start_s.0)
}

/// Returns the sorted coalesced union of two sorted interval lists (C1).
///
/// Merge all touching and overlapping intervals, including within each
/// input. Two empty inputs yield an empty vector. This operation is total.
pub(crate) fn union(left: &[TimeInterval], right: &[TimeInterval]) -> Vec<TimeInterval> {
    let mut result = Vec::new();
    let mut right = right.iter().copied().peekable();
    for &a in left {
        while let Some(b) = right.next_if(|b| b.start_s <= a.start_s) {
            append_coalesced(&mut result, b);
        }
        append_coalesced(&mut result, a);
    }
    for b in right {
        append_coalesced(&mut result, b);
    }
    result
}

/// Returns the sorted coalesced time common to both calendars (C1–C2).
///
/// Discard zero-length contacts. Disjoint calendars or an empty input
/// yield an empty vector. This operation is total.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Milestone 5 intersects the calendars of primary and secondary requirements"
    )
)]
pub(crate) fn intersection(left: &[TimeInterval], right: &[TimeInterval]) -> Vec<TimeInterval> {
    let mut result = Vec::new();
    let (mut left, mut right) = (left, right);
    while let (Some((&a, rest_a)), Some((&b, rest_b))) = (left.split_first(), right.split_first()) {
        if let Some(common) = overlap(a, b) {
            append_coalesced(&mut result, common);
        }
        if a.end_s <= b.end_s {
            left = rest_a;
        }
        if b.end_s <= a.end_s {
            right = rest_b;
        }
    }
    result
}

/// Books one phase as early as possible at or after `from` (C2–C4).
///
/// Consume every open second for interruptible work. Otherwise choose
/// the first continuous window that fits. Return maximal open segments
/// in chronological order, `Some(vec![])` for zero work even on an empty
/// calendar, or `None` if the work cannot fit. No time may wrap.
pub(crate) fn project_forward(
    calendar: &[TimeInterval],
    from: SchedTime,
    seconds: u64,
    interruptible: bool,
) -> Option<Vec<TimeInterval>> {
    let first = calendar.partition_point(|w| w.end_s <= from);
    let windows = calendar[first..].iter().map(|&w| TimeInterval {
        start_s: w.start_s.max(from),
        ..w
    });
    project(windows, seconds, interruptible, Direction::Forward)
}

/// Books one phase as late as possible ending by `until` (C2–C4).
///
/// Mirror [project_forward], consuming open seconds in reverse or using
/// the last continuous window that fits. Return maximal segments in
/// chronological order, `Some(vec![])` for zero work even on an empty
/// calendar, or `None` if the work cannot fit. No time may wrap.
pub(crate) fn project_backward(
    calendar: &[TimeInterval],
    until: SchedTime,
    seconds: u64,
    interruptible: bool,
) -> Option<Vec<TimeInterval>> {
    let limit = calendar.partition_point(|w| w.start_s < until);
    let windows = calendar[..limit].iter().rev().map(|&w| TimeInterval {
        end_s: w.end_s.min(until),
        ..w
    });
    let mut segments = project(windows, seconds, interruptible, Direction::Backward)?;
    segments.reverse();
    Some(segments)
}

// Windows are clipped to the requested bound and visited in placement order.
fn project(
    windows: impl Iterator<Item = TimeInterval>,
    mut remaining: u64,
    interruptible: bool,
    direction: Direction,
) -> Option<Vec<TimeInterval>> {
    let mut segments = Vec::new();
    let mut windows = windows.peekable();
    while remaining > 0 {
        let mut run = windows.next()?;
        // A shift boundary without a gap must not force a split or a delay.
        while length_s(run) < remaining
            && let Some(next) =
                windows.next_if(|w| w.start_s == run.end_s || w.end_s == run.start_s)
        {
            run.start_s = run.start_s.min(next.start_s);
            run.end_s = run.end_s.max(next.end_s);
        }
        let available = length_s(run);
        if remaining <= available {
            match direction {
                Direction::Forward => {
                    run.end_s = SchedTime(run.start_s.0.checked_add_unsigned(remaining)?);
                }
                Direction::Backward => {
                    run.start_s = SchedTime(run.end_s.0.checked_sub_unsigned(remaining)?);
                }
            }
            segments.push(run);
            break;
        }
        if interruptible {
            segments.push(run);
            remaining = remaining.checked_sub(available)?;
        }
    }
    Some(segments)
}

/// Counts a resource's open seconds inside a half-open window (C11).
///
/// The sorted disjoint calendar bounds the sum by the window length.
/// Empty or disjoint input contributes zero. No error is possible.
pub(crate) fn open_seconds(calendar: &[TimeInterval], window: TimeInterval) -> u64 {
    let first = calendar.partition_point(|w| w.end_s <= window.start_s);
    let limit = calendar.partition_point(|w| w.start_s < window.end_s);
    overlap_seconds(&calendar[first..limit], window).unwrap_or_else(|_| {
        unreachable!("disjoint calendar intervals cannot exceed the window length")
    })
}

/// Sums segment intersections with one half-open bucket (C10–C11).
///
/// Count overlapping bookings separately in any input order. Empty or
/// disjoint input contributes zero. The caller applies quantity weights.
///
/// # Errors
///
/// Return an invalid-duration error if the sum exceeds `u64`.
pub(crate) fn overlap_seconds(
    segments: &[TimeInterval],
    bucket: TimeInterval,
) -> Result<u64, SchedError> {
    segments
        .iter()
        .filter_map(|&segment| overlap(segment, bucket))
        .try_fold(0_u64, |sum, common| {
            sum.checked_add(length_s(common))
                .ok_or_else(|| error::invalid_duration("booking overlap exceeds u64 seconds"))
        })
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prop_assert, prop_assert_eq, proptest};

    use super::{
        SchedTime, TimeInterval, intersection, open_seconds, overlap_seconds, project_backward,
        project_forward, union,
    };

    fn interval(start: i64, end: i64) -> TimeInterval {
        TimeInterval {
            start_s: SchedTime(start),
            end_s: SchedTime(end),
        }
    }

    #[test]
    fn union_merges_touching_nested_and_overlapping_windows() {
        let a = [
            interval(1, 4),
            interval(2, 3),
            interval(4, 6),
            interval(12, 14),
        ];
        let b = [interval(0, 1), interval(5, 7), interval(9, 10)];
        let expected = [interval(0, 7), interval(9, 10), interval(12, 14)];
        assert_eq!(union(&a, &b), expected);
        assert_eq!(union(&b, &a), expected);
        assert_eq!(union(&a, &[]), [interval(1, 6), interval(12, 14)]);
        assert_eq!(union(&[], &a), [interval(1, 6), interval(12, 14)]);
        assert!(union(&[], &[]).is_empty());
    }

    #[test]
    fn intersection_coalesces_common_time_and_discards_contacts() {
        let a = [interval(1, 5), interval(5, 9), interval(11, 12)];
        let b = [
            interval(0, 1),
            interval(2, 3),
            interval(4, 6),
            interval(6, 10),
        ];
        let expected = [interval(2, 3), interval(4, 9)];
        assert_eq!(intersection(&a, &b), expected);
        assert_eq!(intersection(&b, &a), expected);
        assert!(intersection(&a, &[interval(9, 11)]).is_empty());
        assert!(intersection(&a, &[interval(13, 14)]).is_empty());
        assert!(intersection(&a, &[]).is_empty());
        assert!(intersection(&[], &a).is_empty());
    }

    #[test]
    fn forward_uses_the_first_eligible_seconds() {
        let calendar = [interval(2, 6), interval(9, 13)];
        for interruptible in [false, true] {
            let place = |t, d| project_forward(&calendar, SchedTime(t), d, interruptible);
            assert_eq!(place(0, 2), Some(vec![interval(2, 4)]));
            assert_eq!(place(3, 2), Some(vec![interval(3, 5)]));
            assert_eq!(place(6, 1), Some(vec![interval(9, 10)]));
            assert_eq!(place(7, 0), Some(vec![]));
            assert_eq!(place(7, 4), Some(vec![interval(9, 13)]));
            assert_eq!(place(10, 4), None);
            assert_eq!(place(13, 1), None);
            assert_eq!(place(14, 1), None);
        }
    }

    #[test]
    fn backward_uses_the_last_eligible_seconds() {
        let calendar = [interval(2, 6), interval(9, 13)];
        for interruptible in [false, true] {
            let place = |t, d| project_backward(&calendar, SchedTime(t), d, interruptible);
            assert_eq!(place(14, 2), Some(vec![interval(11, 13)]));
            assert_eq!(place(12, 2), Some(vec![interval(10, 12)]));
            assert_eq!(place(9, 1), Some(vec![interval(5, 6)]));
            assert_eq!(place(7, 0), Some(vec![]));
            assert_eq!(place(7, 4), Some(vec![interval(2, 6)]));
            assert_eq!(place(5, 4), None);
            assert_eq!(place(2, 1), None);
            assert_eq!(place(0, 1), None);
        }
    }

    #[test]
    fn only_interruptible_work_can_cross_gaps() {
        let calendar = [interval(2, 6), interval(9, 13)];
        assert_eq!(
            project_forward(&calendar, SchedTime(5), 3, true),
            Some(vec![interval(5, 6), interval(9, 11)])
        );
        assert_eq!(
            project_forward(&calendar, SchedTime(5), 3, false),
            Some(vec![interval(9, 12)])
        );
        assert_eq!(
            project_backward(&calendar, SchedTime(10), 3, true),
            Some(vec![interval(4, 6), interval(9, 10)])
        );
        assert_eq!(
            project_backward(&calendar, SchedTime(10), 3, false),
            Some(vec![interval(3, 6)])
        );
        assert_eq!(project_forward(&calendar, SchedTime(2), 5, false), None);
        assert_eq!(project_backward(&calendar, SchedTime(13), 5, false), None);
        assert_eq!(project_forward(&calendar, SchedTime(2), 9, true), None);
        assert_eq!(project_backward(&calendar, SchedTime(13), 9, true), None);
    }

    #[test]
    fn touching_shifts_form_one_segment_in_both_directions() {
        let calendar = [interval(2, 4), interval(4, 5), interval(5, 8)];
        for interruptible in [false, true] {
            assert_eq!(
                project_forward(&calendar, SchedTime(3), 5, interruptible),
                Some(vec![interval(3, 8)])
            );
            assert_eq!(
                project_backward(&calendar, SchedTime(7), 5, interruptible),
                Some(vec![interval(2, 7)])
            );
        }
    }

    #[test]
    fn only_zero_work_fits_an_empty_calendar() {
        for interruptible in [false, true] {
            let t = SchedTime(3);
            assert_eq!(project_forward(&[], t, 0, interruptible), Some(vec![]));
            assert_eq!(project_backward(&[], t, 0, interruptible), Some(vec![]));
            assert_eq!(project_forward(&[], t, 1, interruptible), None);
            assert_eq!(project_backward(&[], t, 1, interruptible), None);
        }
    }

    #[test]
    fn oversized_durations_do_not_wrap() {
        let calendar = [interval(1, i64::MAX)];
        for interruptible in [false, true] {
            assert_eq!(
                project_forward(&calendar, SchedTime(1), u64::MAX, interruptible),
                None
            );
            assert_eq!(
                project_backward(&calendar, SchedTime(i64::MAX), u64::MAX, interruptible),
                None
            );
        }
    }

    #[test]
    fn open_seconds_excludes_gaps_and_clips_both_edges() {
        let calendar = [interval(1, 3), interval(3, 5), interval(8, 12)];
        assert_eq!(open_seconds(&calendar, interval(2, 10)), 5);
        assert_eq!(open_seconds(&calendar, interval(5, 8)), 0);
        assert_eq!(open_seconds(&calendar, interval(0, 13)), 8);
        assert_eq!(open_seconds(&[], interval(0, 13)), 0);
    }

    #[test]
    fn overlap_counts_each_booking_on_its_side_of_the_bucket_edge() {
        let bookings = [interval(5, 7), interval(3, 6), interval(1, 5)];
        let left = interval(2, 5);
        let right = interval(5, 8);
        assert_eq!(overlap_seconds(&bookings, left).ok(), Some(5));
        assert_eq!(overlap_seconds(&bookings, right).ok(), Some(3));
        assert_eq!(overlap_seconds(&bookings, interval(7, 8)).ok(), Some(0));
        assert_eq!(overlap_seconds(&[], left).ok(), Some(0));
    }

    #[test]
    fn overlap_reports_invalid_duration_on_sum_overflow() {
        let bucket = interval(0, i64::MAX);
        assert!(overlap_seconds(&[bucket; 3], bucket).is_err_and(|e| e.is_invalid_duration()));
    }

    proptest! {
        #[test]
        fn projections_preserve_open_seconds_and_round_trip(
            mut endpoints in vec(0_i64..=32, 0..=24),
            t in 0_i64..=32,
            seconds in 0_u64..=12,
        ) {
            endpoints.sort_unstable();
            let (pairs, _) = endpoints.as_chunks::<2>();
            let calendar: Vec<_> = pairs.iter()
                .filter(|[start, end]| start < end)
                .map(|&[start, end]| interval(start, end))
                .collect();
            let open = |s| calendar.iter().any(|w| w.start_s.0 <= s && s < w.end_s.0);
            let bound = SchedTime(t);
            for interruptible in [false, true] {
                let forward = project_forward(&calendar, bound, seconds, interruptible);
                let backward = project_backward(&calendar, bound, seconds, interruptible);
                if interruptible {
                    let needed = usize::try_from(seconds)?;
                    prop_assert_eq!(forward.is_some(), (t..32).filter(|&s| open(s)).count() >= needed);
                    prop_assert_eq!(backward.is_some(), (0..t).filter(|&s| open(s)).count() >= needed);
                }
                for segments in [&forward, &backward].into_iter().flatten() {
                    prop_assert!(interruptible || segments.len() <= 1);
                    prop_assert!(segments.windows(2).all(|pair| pair[0].end_s < pair[1].start_s));
                    prop_assert!(segments.iter().all(|s| s.start_s < s.end_s));
                    let booked = segments.iter().flat_map(|s| s.start_s.0..s.end_s.0);
                    prop_assert!(booked.clone().all(open));
                    prop_assert_eq!(u64::try_from(booked.count()), Ok(seconds));
                }
                if interruptible && open(t)
                    && let Some(last) = forward.as_ref().and_then(|v| v.last())
                {
                    let reverse = project_backward(&calendar, last.end_s, seconds, true);
                    prop_assert_eq!(reverse, forward);
                }
            }
        }
    }
}
