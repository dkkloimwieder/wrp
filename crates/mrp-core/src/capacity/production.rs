//! Convert a make lot to operation seconds and map its bookings to site dates.

use super::{
    Bookings, CapacityInput, CapacityOperation, PlannedOrderLoad, RemainingOperation,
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

    // None asks the caller to retry the entire split with a smaller buffer.
    pub fn place(
        &self,
        start_qty: Decimal,
        booked: &Bookings,
        trial: &mut Bookings,
        fallback: impl FnOnce() -> Result<NaiveDate, PlanError>,
    ) -> Result<Option<(Schedule, Placement, u32)>, PlanError> {
        let today = self.snapshot.snapshot_date;
        let fence = self.policy.planning_time_fence_days;
        let boundary = today
            .checked_add_days(Days::new(fence.into()))
            .ok_or_else(|| error::invalid_snapshot("planning_time_fence_days", fence))?;
        // A closed site date before this would move release behind the fence.
        let first = self.site.next_working_day(boundary)?;
        let shop = Shop {
            input: self.input,
            booked,
            unloaded: false,
            trial,
            first,
            horizon: self.snapshot.calc_horizon_date,
        };
        let steps = self
            .route
            .iter()
            .map(|op| {
                Ok(RemainingOperation {
                    work_center_id: op.work_center_id.clone(),
                    remaining_s: op.required_s(start_qty)?,
                })
            })
            .collect::<Result<Vec<_>, PlanError>>()?;
        let mut blocked = vec![false; steps.len()];
        let deadline = if self.trigger == TriggerType::RopTrigger {
            None
        } else {
            Some(schedule::receipt_by(
                &self.site,
                self.day,
                self.policy.gr_processing_days,
            )?)
        };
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
        let mut delay = None;
        if deadline.is_some() && !backward && blocked.contains(&true) {
            let solo = Shop {
                unloaded: true,
                ..shop
            };
            let mut ignored = vec![false; steps.len()];
            let rows = match self.backward(&solo, &steps, deadline, &mut ignored)? {
                Some((rows, _)) => rows,
                None => forward(&solo, &steps, &mut ignored)?,
            };
            let (_, _, alone) = self.dates(&rows, 0)?;
            if available_date > alone {
                let mut names = Vec::new();
                for (op, short) in self.route.iter().zip(blocked) {
                    let name = self.input.work_centers[&op.work_center_id].number.as_str();
                    if short && !names.contains(&name) {
                        names.push(name);
                    }
                }
                delay = Some((
                    alone,
                    format!("Insufficient capacity at {}.", names.join(", ")),
                ));
            }
        }
        for row in &slices {
            trial.book(
                self.input,
                &steps[row.index].work_center_id,
                row.date,
                row.seconds,
                Some(booked),
                false,
            )?;
        }
        Ok(Some((schedule, Placement { slices, delay }, buffer)))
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
        booked: &mut Bookings,
        loads: &mut Vec<PlannedOrderLoad>,
    ) -> Result<Option<ActionMessage>, PlanError> {
        let revision = order
            .bom_revision_id
            .as_ref()
            .ok_or_else(|| error::internal_invariant("placed lot has a rated revision"))?;
        for row in self.slices {
            let op = &input.routes[revision][row.index];
            booked.book(
                input,
                &op.work_center_id,
                row.date,
                row.seconds,
                None,
                false,
            )?;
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
