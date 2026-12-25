//! Hours of each work center on each day.

use std::collections::BTreeMap;

use super::shop::Shop;
use super::sums::Forest;
use super::{CenterDay, Gap, GapSeconds, Reason, StartReason};
use crate::BookingPhase;

#[derive(Debug, Clone, Copy, Default)]
struct StationDay {
    open: u64,
    setup: u64,
    run: u64,
    // All open time of its operations, with held time.
    work: u64,
    wait: u64,
    gaps: GapSeconds,
}

/// Returns one entry for each work center and load bucket.
pub(super) fn all(
    shop: &Shop<'_>,
    reasons: &[StartReason],
    gaps: &[Gap],
    forest: &Forest,
) -> Vec<CenterDay> {
    let stations = station_days(shop, reasons, gaps);
    let mut first_days = BTreeMap::<(usize, usize), Vec<usize>>::new();
    for (index, operation) in shop.operations.iter().enumerate() {
        let reason = &reasons[index];
        if let (Reason::Station, Some((station, _)), Some(first)) =
            (reason.reason, operation.place, reason.first_start_at)
            && reason.late_sale
            && let Some(day) = shop.day(first)
        {
            for &center in &shop.stations[station].centers {
                first_days.entry((center, day)).or_default().push(index);
            }
        }
    }
    let mut rows = Vec::with_capacity(shop.centers.len() * shop.buckets.len());
    for (center, group) in shop.centers.iter().enumerate() {
        for (day, bucket) in shop.buckets.iter().enumerate() {
            let mut row = CenterDay {
                center,
                bucket_id: bucket.bucket_id.clone(),
                open_s: 0,
                setup_s: 0,
                run_s: 0,
                held_s: 0,
                wait_s: 0,
                gaps: GapSeconds::default(),
                late_sales: 0,
                late_days: 0,
            };
            for &station in &group.stations {
                let day = &stations[station * shop.buckets.len() + day];
                row.open_s += day.open;
                row.setup_s += day.setup;
                row.run_s += day.run;
                row.held_s += day.work - day.setup - day.run;
                row.wait_s += day.wait;
                row.gaps.part += day.gaps.part;
                row.gaps.transfer += day.gaps.transfer;
                row.gaps.supplying_order += day.gaps.supplying_order;
                row.gaps.previous_operation += day.gaps.previous_operation;
                row.gaps.release_date += day.gaps.release_date;
                row.gaps.does_not_fit += day.gaps.does_not_fit;
                row.gaps.no_more_work += day.gaps.no_more_work;
            }
            if let Some(waits) = first_days.remove(&(center, day)) {
                let sums = forest.sum(waits);
                row.late_sales = sums.late_sales;
                row.late_days = sums.late_days;
            }
            rows.push(row);
        }
    }
    rows
}

/// Adds up each station and day. The days of one station follow each other.
fn station_days(shop: &Shop<'_>, reasons: &[StartReason], gaps: &[Gap]) -> Vec<StationDay> {
    let days = shop.buckets.len();
    let mut rows = vec![StationDay::default(); shop.stations.len() * days];
    let mut add = |station: usize, start_at, end_at, value: &dyn Fn(&mut StationDay, u64)| {
        for (day, span) in shop.split(start_at, end_at) {
            let seconds = shop.open_s(station, span.start_at, span.end_at);
            value(&mut rows[station * days + day], seconds);
        }
    };
    for index in 0..shop.stations.len() {
        for bucket in &shop.buckets {
            add(index, bucket.start_at, bucket.end_at, &|day, s| {
                day.open += s
            });
        }
    }
    for (index, operation) in shop.operations.iter().enumerate() {
        let Some((station, _)) = operation.place else {
            continue;
        };
        for booking in operation.bookings {
            let (start_at, end_at) = (booking.start_at, booking.end_at);
            match booking.phase {
                BookingPhase::Setup => add(station, start_at, end_at, &|day, s| day.setup += s),
                BookingPhase::Run => add(station, start_at, end_at, &|day, s| day.run += s),
            }
        }
        let Ok((start_at, end_at)) = shop.windows[index] else {
            unreachable!("only placed work has a station");
        };
        add(station, start_at, end_at, &|day, s| day.work += s);
        if let Some(first) = reasons[index].first_start_at {
            add(station, first, start_at, &|day, s| day.wait += s);
        }
    }
    for gap in gaps {
        add(gap.station, gap.start_at, gap.end_at, &|day, s| {
            *match gap.reason {
                Reason::Part => &mut day.gaps.part,
                Reason::Transfer => &mut day.gaps.transfer,
                Reason::SupplyingOrder => &mut day.gaps.supplying_order,
                Reason::PreviousOperation => &mut day.gaps.previous_operation,
                Reason::ReleaseDate => &mut day.gaps.release_date,
                Reason::DoesNotFit => &mut day.gaps.does_not_fit,
                Reason::NoMoreWork => &mut day.gaps.no_more_work,
                Reason::ScheduleStart | Reason::Station | Reason::Unplaced(_) => {
                    unreachable!("a gap cannot have the reason {:?}", gap.reason)
                }
            } += s;
        });
    }
    rows
}
