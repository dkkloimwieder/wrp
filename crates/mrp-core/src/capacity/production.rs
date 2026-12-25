//! Convert a make lot to operation seconds and map its bookings to site dates.

use super::{
    Bookings, CapacityInput, CapacityOperation, Loads, PlannedOrderLoad, RemainingOperation,
    place::{Direction, Shop, Slice},
};
use crate::{
    ActionMessage, ActionTarget, ActionType, Calendar, ItemPlanningPolicy, PlanError, PlannedOrder,
    PlanningSnapshot, TriggerType, error,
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

pub(crate) struct Placement {
    slices: Vec<Slice>,
    /// Whether the lot takes its hours away from other lots.
    reserves: bool,
    delay: Option<(NaiveDate, String)>,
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

    // None asks the caller to retry the entire split with a smaller buffer.
    pub fn place(
        &self,
        start_qty: Decimal,
        booked: &Bookings,
        trial: &mut Bookings,
        fallback: impl FnOnce() -> Result<NaiveDate, PlanError>,
    ) -> Result<Option<(Schedule, Placement, u32)>, PlanError> {
        let today = self.snapshot.snapshot_date;
        let shop = self.shop(booked, trial)?;
        let steps = self.steps(start_qty)?;
        let mut blocked = vec![false; steps.len()];
        let deadline = self.deadline()?;
        let (slices, buffer, backward) =
            match self.backward(&shop, &steps, deadline, &mut blocked)? {
                Some((rows, days)) => (rows, days, true),
                None if self.buffer_days > 0 => return Ok(None),
                None => (forward(&shop, &steps, &mut blocked)?, 0, false),
            };
        let (release_date, receipt_date, available_date) = self.dates(&slices, buffer)?;
        let required_release_date = if backward { release_date } else { fallback()? };
        let schedule = Schedule {
            required_release_date,
            release_date,
            receipt_date,
            available_date,
            past_due: required_release_date < today,
        };
        let delay = if backward {
            None
        } else {
            self.delay(&shop, &steps, &blocked, available_date)?
        };
        self.book_trial(&slices, booked, trial)?;
        let placement = Placement {
            slices,
            reserves: true,
            delay,
        };
        Ok(Some((schedule, placement, buffer)))
    }

    /// Releases a past due lot at once, without a reservation of hours.
    ///
    /// MRP plans a lot before its parts, so it does not know when a past due lot
    /// gets them. If the lot reserves hours of today, they stay unused, and the
    /// parts get later hours. Such a lot therefore sees only existing orders and
    /// its own split. The finite schedule decides who gets the station.
    ///
    /// Call this only for the final lots of a split. The choice of the source and
    /// the receipt cutoffs must still count all hours. The trial must contain the
    /// lots of the split that keep their hours, see [Self::keep_hours].
    pub fn release_past_due(
        &self,
        start_qty: Decimal,
        planned: Schedule,
        booked: &Loads,
        trial: &mut Bookings,
    ) -> Result<(Schedule, Placement), PlanError> {
        let existing = &booked.existing;
        let shop = self.shop(existing, trial)?;
        let steps = self.steps(start_qty)?;
        let mut blocked = vec![false; steps.len()];
        let slices = forward(&shop, &steps, &mut blocked)?;
        let (_, receipt_date, available_date) = self.dates(&slices, 0)?;
        let schedule = Schedule {
            // The hours of an open job without parts can fill today again and
            // again. The parts of this lot must still be due today, not later.
            release_date: shop.first,
            receipt_date,
            available_date,
            ..planned
        };
        let delay = self.delay(&shop, &steps, &blocked, available_date)?;
        self.book_trial(&slices, existing, trial)?;
        let placement = Placement {
            slices,
            reserves: false,
            delay,
        };
        Ok((schedule, placement))
    }

    /// Books a lot that can still start in time for the past due lots of its split.
    pub fn keep_hours(
        &self,
        placement: &Placement,
        booked: &Loads,
        trial: &mut Bookings,
    ) -> Result<(), PlanError> {
        self.book_trial(&placement.slices, &booked.existing, trial)
    }

    fn book_trial(
        &self,
        slices: &[Slice],
        booked: &Bookings,
        trial: &mut Bookings,
    ) -> Result<(), PlanError> {
        for row in slices {
            trial.book(
                self.input,
                &self.route[row.index].work_center_id,
                row.date,
                row.seconds,
                Some(booked),
                false,
            )?;
        }
        Ok(())
    }

    // Date without other work and the reason, if other work delays a late lot.
    fn delay(
        &self,
        shop: &Shop<'_>,
        steps: &[RemainingOperation],
        blocked: &[bool],
        available_date: NaiveDate,
    ) -> Result<Option<(NaiveDate, String)>, PlanError> {
        let deadline = self.deadline()?;
        if deadline.is_none() || !blocked.contains(&true) {
            return Ok(None);
        }
        let solo = Shop {
            unloaded: true,
            ..*shop
        };
        let mut ignored = vec![false; steps.len()];
        let rows = match self.backward(&solo, steps, deadline, &mut ignored)? {
            Some((rows, _)) => rows,
            None => forward(&solo, steps, &mut ignored)?,
        };
        let (_, _, alone) = self.dates(&rows, 0)?;
        if available_date <= alone {
            return Ok(None);
        }
        let mut names = Vec::new();
        for (op, short) in self.route.iter().zip(blocked) {
            let name = self.input.work_centers[&op.work_center_id].number.as_str();
            if *short && !names.contains(&name) {
                names.push(name);
            }
        }
        let reason = format!("Insufficient capacity at {}.", names.join(", "));
        Ok(Some((alone, reason)))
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
                // A source gap can move the scheduling day beyond the original need.
                // A late zero-day placement can also be due to a buffered sibling.
                if self.buffer_days == 0
                    || self.day <= self.need
                    || self.dates(&rows, buffer)?.2 <= self.need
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

impl Placement {
    pub fn commit(
        self,
        input: &CapacityInput,
        order: &PlannedOrder,
        need: NaiveDate,
        booked: &mut Loads,
        loads: &mut Vec<PlannedOrderLoad>,
    ) -> Result<Option<ActionMessage>, PlanError> {
        let revision = order
            .bom_revision_id
            .as_ref()
            .ok_or_else(|| error::internal_invariant("placed lot has a rated revision"))?;
        for row in self.slices {
            let op = &input.routes[revision][row.index];
            if self.reserves {
                booked.all.book(
                    input,
                    &op.work_center_id,
                    row.date,
                    row.seconds,
                    None,
                    false,
                )?;
            }
            loads.push(PlannedOrderLoad {
                planned_order_id: order.id,
                bom_operation_id: op.bom_operation_id.clone(),
                work_center_id: op.work_center_id.clone(),
                load_date: row.date,
                load_s: row.seconds,
            });
        }
        Ok(self
            .delay
            .filter(|_| order.available_date > need)
            .map(|(alone, reason)| ActionMessage {
                node: order.node.clone(),
                target: ActionTarget::PlannedOrder(order.id),
                action_type: ActionType::CapacityDelay,
                scheduled_date: Some(order.available_date),
                suggested_date: Some(alone),
                scheduled_qty: Some(order.quantity),
                suggested_qty: None,
                reason,
            }))
    }
}
