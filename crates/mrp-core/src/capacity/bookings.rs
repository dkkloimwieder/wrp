//! Sparse daily balances and runs of saturated days. A trial stores only
//! its own seconds and joins adjacent full runs across both calendars.

use super::{CapacityInput, CapacityLoad, WorkCenterCapacity, closures::Closures};
use crate::{ExtKey, PlanError, error};
use chrono::NaiveDate;
use std::collections::BTreeMap;

/// Hours that are taken when MRP places the next lot.
#[derive(Default, Debug)]
pub(crate) struct Loads {
    /// Existing orders and the new lots that reserve hours.
    pub(crate) all: Bookings,
    /// Existing orders alone.
    pub(super) existing: Bookings,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Bookings(BTreeMap<ExtKey, Center>);

#[derive(Default, Debug, Clone)]
struct Center {
    closed: Closures,
    station_closed: Closures,
    days: BTreeMap<NaiveDate, Balance>,
    full: BTreeMap<NaiveDate, NaiveDate>,
}
#[derive(Default, Debug, Clone)]
struct Balance {
    existing: i64,
    load: i64,
}

impl Center {
    fn span(&self, date: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
        let (&start, &end) = self.full.range(..=date).next_back()?;
        (end >= date).then_some((start, end))
    }

    // Include the closed days up to the next opening, so weekends don't
    // split a long backlog into one lookup per week.
    fn saturate(&mut self, date: NaiveDate, wc: &WorkCenterCapacity, base: Option<&Self>) {
        let mut start = date;
        let mut end = date;
        if let Some(prev) = date.pred_opt()
            && let Some((left, _)) = self.span(prev).or_else(|| base?.span(prev))
        {
            self.full.remove(&left);
            start = left;
        }
        while let Some(next) = end.succ_opt() {
            if let Some((right, last)) = self.span(next).or_else(|| base?.span(next)) {
                self.full.remove(&right);
                end = last;
                break;
            }
            if let Some((_, last)) = base.unwrap_or(self).closed.span(next) {
                end = last;
                continue;
            }
            let hours = wc.on(next);
            if hours.station_s > 0 && hours.bucket_s > 0
                || !wc.weekly.iter().any(|h| h.bucket_s > 0 && h.station_s > 0)
            {
                break;
            }
            end = next;
        }
        self.full.insert(start, end);
    }
}

impl Bookings {
    pub(super) fn closure(
        &self,
        id: &ExtKey,
        date: NaiveDate,
        station_only: bool,
    ) -> Option<(NaiveDate, NaiveDate)> {
        let center = self.0.get(id)?;
        if station_only {
            center.station_closed.span(date)
        } else {
            center.closed.span(date)
        }
    }

    pub(super) fn span(&self, id: &ExtKey, date: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
        self.0.get(id)?.span(date)
    }

    pub(super) fn load(&self, id: &ExtKey, date: NaiveDate) -> i64 {
        self.0
            .get(id)
            .and_then(|c| c.days.get(&date))
            .map_or(0, |d| d.load)
    }

    pub(super) fn book(
        &mut self,
        input: &CapacityInput,
        id: &ExtKey,
        date: NaiveDate,
        seconds: i64,
        base: Option<&Self>,
        existing: bool,
    ) -> Result<(), PlanError> {
        if seconds == 0 {
            return Ok(());
        }
        let wc = input.center(id)?;
        if wc.unlimited {
            return Ok(());
        }
        let center = self.0.entry(id.clone()).or_default();
        let balance = center.days.entry(date).or_default();
        let before = base.map_or(0, |b| b.load(id, date));
        let limit = wc.on(date).bucket_s.saturating_sub(before);
        let was_free = balance.load < limit;
        balance.load = balance
            .load
            .checked_add(seconds)
            .ok_or_else(|| error::arithmetic_overflow("work center load"))?;
        if existing {
            balance.existing = balance.load;
        }
        if was_free && balance.load >= limit {
            center.saturate(date, wc, base.and_then(|b| b.0.get(id)));
        }
        Ok(())
    }

    fn totals(self, input: &CapacityInput) -> Vec<CapacityLoad> {
        let mut rows = Vec::new();
        for (id, center) in self.0 {
            let wc = &input.work_centers[&id];
            for (load_date, balance) in center.days {
                rows.push(CapacityLoad {
                    work_center_id: id.clone(),
                    load_date,
                    capacity_s: wc.on(load_date).bucket_s,
                    existing_s: balance.existing,
                    load_s: balance.load,
                });
            }
        }
        rows
    }
}

impl Loads {
    /// Books the hours of existing orders.
    pub(crate) fn preload(snapshot: &crate::PlanningSnapshot) -> Result<Self, PlanError> {
        let existing = Bookings::preload(snapshot)?;
        Ok(Self {
            all: existing.clone(),
            existing,
        })
    }

    pub(crate) fn totals(self, input: &CapacityInput) -> Vec<CapacityLoad> {
        self.all.totals(input)
    }
}

impl Bookings {
    fn preload(snapshot: &crate::PlanningSnapshot) -> Result<Self, PlanError> {
        use super::place::{Direction, Shop};
        let mut booked = Self::default();
        let Some(input) = &snapshot.capacity else {
            return Ok(booked);
        };
        for (id, wc) in &input.work_centers {
            let center = booked.0.entry(id.clone()).or_default();
            center.station_closed = Closures::new(wc, true);
            if !wc.unlimited {
                center.closed = Closures::new(wc, false);
            }
        }
        let today = snapshot.snapshot_date;
        for stored in &input.stored_operations {
            for (&day, &seconds) in &stored.days {
                booked.book(
                    input,
                    &stored.work_center_id,
                    day.max(today),
                    seconds,
                    None,
                    true,
                )?;
            }
        }
        let mut jobs: Vec<_> = input.existing_orders.iter().collect();
        jobs.sort_unstable_by_key(|o| (std::cmp::Reverse(o.receipt_date), &o.id, &o.operations));
        for job in jobs {
            let steps = &job.operations;
            let shop = Shop {
                input,
                booked: &booked,
                unloaded: false,
                trial: &Self::default(),
                first: today,
                horizon: snapshot.calc_horizon_date,
            };
            let direction = if job.receipt_date <= today {
                Direction::Forward
            } else {
                Direction::Backward
            };
            let mut blocked = vec![false; steps.len()];
            let slices = match shop.walk(steps, direction, job.receipt_date, &mut blocked, false)? {
                Some(rows) => rows,
                None => shop
                    .walk(steps, direction, job.receipt_date, &mut blocked, true)?
                    .ok_or_else(|| {
                        error::internal_invariant(
                            "overbooking carries every remaining second to today",
                        )
                    })?,
            };
            for row in slices {
                booked.book(
                    input,
                    &steps[row.index].work_center_id,
                    row.date,
                    row.seconds,
                    None,
                    true,
                )?;
            }
        }
        Ok(booked)
    }
}
