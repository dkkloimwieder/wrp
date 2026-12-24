//! Long closures from calendar exceptions, independent of any bookings.

use super::{CapacityDay, WorkCenterCapacity};
use chrono::NaiveDate;
use std::collections::BTreeMap;

#[derive(Debug, Default, Clone)]
pub(super) struct Closures(BTreeMap<NaiveDate, NaiveDate>);

impl Closures {
    // Weekly gaps alone cost at most six steps. Index only runs containing
    // exceptions, joining them across weekends. With no regular opening,
    // the gaps are the complement of the dated openings.
    pub fn new(wc: &WorkCenterCapacity, station_only: bool) -> Self {
        let closed = |h: &CapacityDay| h.station_s == 0 || (!station_only && h.bucket_s == 0);
        let mut spans = BTreeMap::new();
        if wc.weekly.iter().all(closed) {
            let mut start = Some(NaiveDate::MIN);
            for (&day, _) in wc.dates.iter().filter(|(_, h)| !closed(h)) {
                if let Some(first) = start
                    && first < day
                    && let Some(last) = day.pred_opt()
                {
                    spans.insert(first, last);
                }
                start = day.succ_opt();
            }
            if let Some(first) = start {
                spans.insert(first, NaiveDate::MAX);
            }
        } else {
            for (&day, hours) in &wc.dates {
                if !closed(hours) || spans.last_key_value().is_some_and(|(_, end)| day <= *end) {
                    continue;
                }
                let mut first = day;
                let mut last = day;
                while let Some(prev) = first.pred_opt()
                    && closed(&wc.on(prev))
                {
                    first = prev;
                }
                while let Some(next) = last.succ_opt()
                    && closed(&wc.on(next))
                {
                    last = next;
                }
                spans.insert(first, last);
            }
        }
        Self(spans)
    }

    pub fn span(&self, day: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
        let (&first, &last) = self.0.range(..=day).next_back()?;
        (day <= last).then_some((first, last))
    }
}
