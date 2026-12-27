//! Convert a make lot to operation seconds and map its bookings to site dates.

use super::{
    Bookings, CapacityInput, CapacityOperation, RemainingOperation,
    place::{Direction, Shop, Slice},
};
use crate::{
    Calendar, ExtKey, ItemPlanningPolicy, PlanError, PlanningSnapshot, TriggerType, error,
    schedule::{self, Schedule},
};
use chrono::{Days, NaiveDate};
use rust_decimal::Decimal;

pub(crate) struct Production<'a> {
    pub input: &'a CapacityInput,
    pub route: &'a [CapacityOperation],
    pub snapshot: &'a PlanningSnapshot,
    pub policy: &'a ItemPlanningPolicy,
    pub site: Calendar<'a>,
    pub day: NaiveDate,
    pub trigger: TriggerType,
    pub need: NaiveDate,
    pub buffer_days: u32,
}

/// Result of the search for hours before the need of a lot.
pub(super) enum Place {
    /// Dates and hours of the lot. The caller books them.
    Booked(Schedule, Vec<Slice>),
    /// The lot does not fit. The operations that found too few free hours are true.
    Late(Vec<bool>),
}

impl Production<'_> {
    fn dates(
        &self,
        rows: &[Slice],
        buffer: u32,
    ) -> Result<(NaiveDate, NaiveDate, NaiveDate), PlanError> {
        let first = rows
            .first()
            .ok_or_else(|| error::internal_invariant("positive make lot must book work"))?
            .date;
        let last = rows
            .last()
            .ok_or_else(|| error::internal_invariant("positive make lot must book work"))?
            .date;
        let release = self.site.prev_working_day(first)?;
        let receipt_days = buffer
            .checked_add(1)
            .ok_or_else(|| error::arithmetic_overflow("capacity buffer"))?;
        let receipt = self.site.add_working_days(last, receipt_days)?;
        let available = schedule::add_gr_days(&self.site, receipt, self.policy.gr_processing_days)?;
        Ok((release, receipt, available))
    }

    // A closed site date before this would move release behind the fence.
    fn first_release(&self) -> Result<NaiveDate, PlanError> {
        let fence = self.policy.planning_time_fence_days;
        let boundary = self
            .snapshot
            .snapshot_date
            .checked_add_days(Days::new(fence.into()))
            .ok_or_else(|| error::invalid_snapshot("planning_time_fence_days", fence))?;
        self.site.next_working_day(boundary)
    }

    fn shop<'b>(
        &'b self,
        booked: &'b Bookings,
        trial: &'b Bookings,
    ) -> Result<Shop<'b>, PlanError> {
        Ok(Shop {
            input: self.input,
            booked,
            unloaded: false,
            trial,
            today: self.snapshot.snapshot_date,
            first: self.first_release()?,
            horizon: self.snapshot.calc_horizon_date,
        })
    }

    fn steps(&self, start_qty: Decimal) -> Result<Vec<RemainingOperation>, PlanError> {
        self.route
            .iter()
            .map(|op| {
                Ok(RemainingOperation {
                    work_center_id: op.work_center_id.clone(),
                    remaining_s: op.required_s(start_qty)?,
                })
            })
            .collect()
    }

    fn deadline(&self) -> Result<Option<NaiveDate>, PlanError> {
        if self.trigger == TriggerType::RopTrigger {
            return Ok(None);
        }
        schedule::receipt_by(&self.site, self.day, self.policy.gr_processing_days).map(Some)
    }

    /// Returns the dates of the lot without other work, and whether it fits before its need.
    ///
    /// A lot that does not fit starts on the first allowed day.
    pub fn alone(&self, start_qty: Decimal) -> Result<(Schedule, bool), PlanError> {
        let steps = self.steps(start_qty)?;
        let mut blocked = vec![false; steps.len()];
        let none = Bookings::default();
        let shop = Shop {
            unloaded: true,
            ..self.shop(&none, &none)?
        };
        let found = self.backward(&shop, &steps, self.deadline()?, &mut blocked)?;
        let fits = found.is_some();
        let rows = match found {
            Some((rows, _)) => rows,
            None => forward(&shop, &steps, &mut blocked)?,
        };
        let (mut release_date, receipt_date, available_date) = self.dates(&rows, 0)?;
        if !fits && self.trigger != TriggerType::RopTrigger {
            release_date = shop.first;
        }
        let dates = Schedule {
            required_release_date: release_date,
            release_date,
            receipt_date,
            available_date,
            past_due: false,
        };
        Ok((dates, fits))
    }

    /// Returns the latest release from this day on that still meets the need, without other work.
    pub fn latest_release(
        &self,
        start_qty: Decimal,
        from: NaiveDate,
    ) -> Result<Option<NaiveDate>, PlanError> {
        let steps = self.steps(start_qty)?;
        let mut blocked = vec![false; steps.len()];
        let none = Bookings::default();
        let shop = Shop {
            unloaded: true,
            first: from,
            ..self.shop(&none, &none)?
        };
        let found = self.backward(&shop, &steps, self.deadline()?, &mut blocked)?;
        found
            .map(|(rows, _)| Ok(self.dates(&rows, 0)?.0))
            .transpose()
    }

    /// Places the lot as late as possible in the free hours before its need.
    pub(super) fn place(&self, start_qty: Decimal, booked: &Bookings) -> Result<Place, PlanError> {
        let none = Bookings::default();
        let shop = self.shop(booked, &none)?;
        let steps = self.steps(start_qty)?;
        let mut blocked = vec![false; steps.len()];
        let deadline = self.deadline()?;
        let (rows, buffer) = match self.backward(&shop, &steps, deadline, &mut blocked)? {
            Some(found) => found,
            // A reorder lot has no need date and takes the first free hours.
            None if deadline.is_none() => (forward(&shop, &steps, &mut blocked)?, 0),
            None => return Ok(Place::Late(blocked)),
        };
        let (release_date, receipt_date, available_date) = self.dates(&rows, buffer)?;
        let dates = Schedule {
            required_release_date: release_date,
            release_date,
            receipt_date,
            available_date,
            past_due: false,
        };
        Ok(Place::Booked(dates, rows))
    }

    /// Returns the expected receipt of a late lot in the free hours from its release on.
    ///
    /// The trial holds the other late lots of its group. The lot itself books nothing
    /// that another group can see.
    pub fn finish(
        &self,
        start_qty: Decimal,
        release: NaiveDate,
        booked: &Bookings,
        trial: &mut Bookings,
        blocked: &mut [bool],
    ) -> Result<(NaiveDate, NaiveDate), PlanError> {
        let steps = self.steps(start_qty)?;
        let shop = Shop {
            first: release,
            ..self.shop(booked, trial)?
        };
        let rows = forward(&shop, &steps, blocked)?;
        for row in &rows {
            trial.book(
                self.input,
                &self.route[row.index].work_center_id,
                row.date,
                row.seconds,
                Some(booked),
                false,
            )?;
        }
        let (_, receipt, available) = self.dates(&rows, 0)?;
        Ok((receipt, available))
    }

    /// Returns the date of a new lot in the hours that existing orders leave.
    pub fn available_beside(
        &self,
        start_qty: Decimal,
        existing: &Bookings,
    ) -> Result<NaiveDate, PlanError> {
        match self.place(start_qty, existing)? {
            Place::Booked(dates, _) => Ok(dates.available_date),
            Place::Late(mut blocked) => {
                let release = self.first_release()?;
                let mut trial = Bookings::default();
                let dates = self.finish(start_qty, release, existing, &mut trial, &mut blocked)?;
                Ok(dates.1)
            }
        }
    }

    /// Returns the first work center of the route whose other work delays a late lot.
    pub fn first_blocked(&self, blocked: &[bool]) -> Option<&ExtKey> {
        let place = blocked.iter().position(|short| *short)?;
        Some(&self.route.get(place)?.work_center_id)
    }

    /// Names the work centers whose other work delays a late lot.
    pub fn delay_reason(&self, blocked: &[bool]) -> String {
        let mut names = Vec::new();
        for (op, short) in self.route.iter().zip(blocked) {
            let name = self.input.work_centers[&op.work_center_id].number.as_str();
            if *short && !names.contains(&name) {
                names.push(name);
            }
        }
        format!("Insufficient capacity at {}.", names.join(", "))
    }

    fn backward(
        &self,
        shop: &Shop<'_>,
        steps: &[RemainingOperation],
        deadline: Option<NaiveDate>,
        blocked: &mut [bool],
    ) -> Result<Option<(Vec<Slice>, u32)>, PlanError> {
        let Some(mut date) = deadline else {
            return Ok(None);
        };
        // Stop at the fence even if the configured buffer exceeds the whole window.
        let mut buffer = 0;
        while buffer < self.buffer_days && date > shop.first {
            date = self.site.sub_working_days(date, 1)?;
            buffer += 1;
        }
        loop {
            if let Some(rows) = shop.walk(steps, Direction::Backward, date, blocked, false)? {
                // A source gap can move the scheduling day beyond the original need. A lot
                // without any buffer is right there, also if it is late.
                if buffer == 0 || self.day <= self.need || self.dates(&rows, buffer)?.2 <= self.need
                {
                    return Ok(Some((rows, buffer)));
                }
            }
            if buffer == 0 {
                return Ok(None);
            }
            blocked.fill(false);
            buffer -= 1;
            date = self.site.add_working_days(date, 1)?;
        }
    }
}

fn forward(
    shop: &Shop<'_>,
    steps: &[RemainingOperation],
    blocked: &mut [bool],
) -> Result<Vec<Slice>, PlanError> {
    shop.walk(steps, Direction::Forward, shop.first, blocked, false)?
        .ok_or_else(|| error::internal_invariant("forward search returns a schedule or an error"))
}
