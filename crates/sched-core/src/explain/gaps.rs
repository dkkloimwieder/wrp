//! Open time in which a station has no operation.

use super::shop::Shop;
use super::{Gap, Reason, StartReason};
use crate::SchedTime;

/// Returns the gaps of all stations by station and time.
pub(super) fn all(shop: &Shop<'_>, reasons: &[StartReason]) -> Vec<Gap> {
    let mut gaps = Vec::new();
    for (index, station) in shop.stations.iter().enumerate() {
        let mut add = |from: SchedTime, to: SchedTime, reason, next| {
            let first = station.calendar.partition_point(|w| w.end_at <= from);
            let start_at = from.max(station.calendar.get(first)?.start_at);
            if start_at >= to {
                return None;
            }
            gaps.push(Gap {
                station: index,
                start_at,
                end_at: to,
                open_s: shop.open_s(index, from, to),
                reason,
                next,
                before_late_sale: false,
            });
            Some(start_at)
        };
        let mut free_at = SchedTime(0);
        for &next in &station.queue {
            let Ok((start_at, end_at)) = shop.windows[next] else {
                unreachable!("only placed work has a station");
            };
            let reason = &reasons[next];
            let ready_at = reason.ready_at.unwrap_or(start_at).clamp(free_at, start_at);
            // The scheduler takes the first possible start. So ready work next to a
            // free station does not fit before the closing time.
            let blocked = add(ready_at, start_at, Reason::DoesNotFit, Some(next));
            add(
                free_at,
                blocked.unwrap_or(start_at),
                reason.reason,
                Some(next),
            );
            free_at = end_at;
        }
        add(free_at, shop.horizon, Reason::NoMoreWork, None);
    }
    gaps.sort_unstable_by_key(|gap| (gap.station, gap.start_at));
    gaps
}
