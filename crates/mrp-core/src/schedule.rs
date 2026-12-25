//! Section 4.1 order timing and forward steps for dependency propagation.

use std::collections::BTreeMap;

use chrono::{Days, NaiveDate};
use rust_decimal::{Decimal, RoundingStrategy};

use crate::{
    Calendar, CalendarDef, ExtKey, ItemPlanningPolicy, ItemSource, PlanError, PlanningSnapshot,
    SourceType, TriggerType, error,
};

/// Nominal order dates before input delays are propagated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Schedule {
    /// Latest feasible release, or the estimate if no prior common day was found.
    pub required_release_date: NaiveDate,
    /// Attainable production start, procurement release or dispatch.
    pub release_date: NaiveDate,
    /// Physical receipt at the destination.
    pub receipt_date: NaiveDate,
    /// First usable date after goods processing.
    pub available_date: NaiveDate,
    /// Whether the required release precedes the snapshot date.
    pub past_due: bool,
}

/// Calendar lookups shared by all orders in a snapshot.
#[derive(Debug)]
pub struct CalendarIndex<'a> {
    snapshot_date: NaiveDate,
    sites: BTreeMap<&'a ExtKey, &'a ExtKey>,
    calendars: BTreeMap<&'a ExtKey, &'a CalendarDef>,
}

fn unique_index<'a, V>(
    entity: &'static str,
    rows: impl Iterator<Item = (&'a ExtKey, &'a V)>,
) -> Result<BTreeMap<&'a ExtKey, &'a V>, PlanError> {
    let mut index = BTreeMap::new();
    // Report the smallest duplicate even when several keys are repeated.
    let duplicate = rows
        .filter_map(|(id, value)| index.insert(id, value).map(|_| id))
        .min();
    if let Some(id) = duplicate {
        return Err(error::duplicate_key(entity, id));
    }
    Ok(index)
}

impl<'a> CalendarIndex<'a> {
    /// Indexes the snapshot without copying calendar exceptions.
    ///
    /// Returns a [duplicate key error](PlanError::is_duplicate_key) for repeated
    /// site or calendar IDs.
    pub fn new(snapshot: &'a PlanningSnapshot) -> Result<Self, PlanError> {
        Ok(Self {
            snapshot_date: snapshot.snapshot_date,
            sites: unique_index(
                "site",
                snapshot
                    .sites
                    .iter()
                    .map(|site| (&site.site_location_id, &site.calendar_id)),
            )?,
            calendars: unique_index(
                "calendar",
                snapshot.calendars.iter().map(|def| (&def.id, def)),
            )?,
        })
    }

    pub(crate) fn validate(&self) -> Result<(), PlanError> {
        for def in self.calendars.values() {
            if !(1..=127).contains(&def.workday_mask) {
                return Err(error::invalid_snapshot("workday_mask", &def.id));
            }
        }
        for id in self.sites.values() {
            self.calendar(id)?;
        }
        Ok(())
    }

    pub(crate) fn calendar(&self, id: &ExtKey) -> Result<Calendar<'a>, PlanError> {
        self.calendars
            .get(id)
            .map(|def| Calendar::new(def))
            .ok_or_else(|| error::missing_calendar("calendar", id))
    }

    /// Resolves the working calendar for a producing, dispatch or receiving site.
    pub fn site(&self, site: &ExtKey) -> Result<Calendar<'a>, PlanError> {
        let id = self
            .sites
            .get(site)
            .ok_or_else(|| error::missing_calendar("site", site))?;
        self.calendar(id)
    }

    /// Resolves the calendars with the source's fixed lead for horizon calculations.
    pub fn for_source(&self, source: &ItemSource) -> Result<Route<'a>, PlanError> {
        let site = &source.site_location_id;
        let destination = self.site(site)?;
        let release = match source.source_type {
            SourceType::Buy => {
                if let Some(id) = &source.vendor_calendar_id {
                    return self.purchase(id, destination, source.lead_time_days);
                }
                self.site(site)?
            }
            SourceType::Make => self.site(site)?,
            SourceType::Transfer => {
                let origin = source
                    .src_site_location_id
                    .as_ref()
                    .ok_or_else(|| error::missing_calendar("dispatch site", &source.id))?;
                return self.transfer(origin, destination, source.lead_time_days);
            }
        };
        Ok(Route {
            snapshot_date: self.snapshot_date,
            source_type: source.source_type,
            lead: source.lead_time_days,
            release,
            destination,
        })
    }

    /// Resolve the lead time for the units started in a lot or needed by a demand.
    ///
    /// # Errors
    ///
    /// Returns a planning error for missing calendars or an out-of-range estimate.
    pub fn for_quantity(
        &self,
        source: &ItemSource,
        start_qty: Decimal,
    ) -> Result<Route<'a>, PlanError> {
        let mut route = self.for_source(source)?;
        if let (Some(fixed), Some(per_unit)) =
            (source.lead_time_fixed_days, source.lead_time_per_unit_days)
        {
            route.lead = per_unit
                .checked_mul(start_qty)
                .and_then(|run| fixed.checked_add(run))
                .map(|days| days.round_dp_with_strategy(9, RoundingStrategy::MidpointAwayFromZero))
                .and_then(|days| u32::try_from(days.ceil()).ok())
                .ok_or_else(|| error::invalid_snapshot("lead time estimate", &source.id))?;
        }
        Ok(route)
    }

    /// Schedules a new lot by its lead time.
    ///
    /// A reorder or refill never asks for a release before the earliest one. With
    /// `keep_day`, a refill that can still arrive on its day keeps its later release.
    pub(crate) fn lot(
        &self,
        source: &ItemSource,
        policy: &ItemPlanningPolicy,
        trigger: TriggerType,
        day: NaiveDate,
        start_qty: Decimal,
        keep_day: bool,
    ) -> Result<Schedule, PlanError> {
        let route = self.for_quantity(source, start_qty)?;
        let gr = policy.gr_processing_days;
        let fence = policy.planning_time_fence_days;
        if trigger != TriggerType::MrpShortage {
            let earliest = route.earliest(gr)?;
            let on_day = keep_day
                && trigger == TriggerType::SafetyStockRefill
                && route.backward(day, gr)? >= self.snapshot_date;
            if day <= earliest.available_date && !on_day {
                if fence == 0 {
                    return Ok(earliest);
                }
                return route.schedule_release(earliest.required_release_date, gr, fence);
            }
        }
        route.schedule_release(route.backward(day, gr)?, gr, fence)
    }

    /// Moves a purchase to the early days of its policy before the day of its need.
    ///
    /// Give the schedule of [Self::lot] for the same lot. The choice of the source, the
    /// sizes of the lots and the required release stay those without the early days. So a
    /// lot is late only if it is late without them, and it never arrives later.
    pub(crate) fn order_early(
        &self,
        source: &ItemSource,
        policy: &ItemPlanningPolicy,
        trigger: TriggerType,
        day: NaiveDate,
        start_qty: Decimal,
        schedule: Schedule,
    ) -> Result<Schedule, PlanError> {
        let bought = source.source_type == SourceType::Buy;
        if policy.order_early_days == 0 || !bought || trigger == TriggerType::RopTrigger {
            return Ok(schedule);
        }
        let gr = policy.gr_processing_days;
        let route = self.for_quantity(source, start_qty)?;
        let release = route.backward(day, gr.saturating_add(policy.order_early_days))?;
        if release >= schedule.release_date {
            return Ok(schedule);
        }
        Ok(Schedule {
            required_release_date: schedule.required_release_date,
            past_due: schedule.past_due,
            ..route.schedule_release(release, gr, policy.planning_time_fence_days)?
        })
    }

    /// Use the vendor and receiving calendars for a new or existing purchase.
    pub(crate) fn purchase(
        &self,
        vendor_calendar_id: &ExtKey,
        destination: Calendar<'a>,
        lead: u32,
    ) -> Result<Route<'a>, PlanError> {
        Ok(Route {
            snapshot_date: self.snapshot_date,
            source_type: SourceType::Buy,
            lead,
            release: self.calendar(vendor_calendar_id)?,
            destination,
        })
    }

    /// Use the dispatch and receiving calendars for a new or existing transfer.
    pub(crate) fn transfer(
        &self,
        origin: &ExtKey,
        destination: Calendar<'a>,
        transit: u32,
    ) -> Result<Route<'a>, PlanError> {
        Ok(Route {
            snapshot_date: self.snapshot_date,
            source_type: SourceType::Transfer,
            lead: transit,
            release: self.site(origin)?,
            destination,
        })
    }
}

/// Timing of one source using the snapshot's planning date.
#[derive(Debug)]
pub struct Route<'a> {
    snapshot_date: NaiveDate,
    source_type: SourceType,
    lead: u32,
    release: Calendar<'a>,
    destination: Calendar<'a>,
}

impl Route<'_> {
    /// Existing purchases must be received on a day both parties work.
    pub(crate) fn purchase_advice(
        &self,
        need_date: NaiveDate,
        gr_days: u32,
    ) -> Result<NaiveDate, PlanError> {
        let receipt = self.schedule(need_date, gr_days)?.receipt_date;
        if self.release.is_working_day(receipt) {
            return Ok(receipt);
        }
        // A planned purchase can wait for receiving to open after the vendor
        // finishes. For advice, move back to a shared day or recover from Day 0.
        if let Some(day) = self
            .release
            .prev_common_working_day(&self.destination, receipt)
            && day >= self.snapshot_date
        {
            return Ok(day);
        }
        self.release
            .common_working_day(&self.destination, self.snapshot_date)
    }

    /// Schedules as late as possible, recovering forward from day zero if needed.
    pub fn schedule(&self, need_date: NaiveDate, gr_days: u32) -> Result<Schedule, PlanError> {
        self.schedule_release(self.backward(need_date, gr_days)?, gr_days, 0)
    }

    /// Apply the release fence only to the forward leg of a new order.
    ///
    /// # Errors
    ///
    /// Returns a planning error if the fence or the delivery exceeds the
    /// supported date range or the route calendars cannot be reconciled.
    pub fn schedule_release(
        &self,
        required_release_date: NaiveDate,
        gr_days: u32,
        fence_days: u32,
    ) -> Result<Schedule, PlanError> {
        let boundary = self
            .snapshot_date
            .checked_add_days(Days::new(fence_days.into()))
            .ok_or_else(|| error::invalid_snapshot("planning_time_fence_days", fence_days))?;
        Ok(Schedule {
            required_release_date,
            past_due: required_release_date < self.snapshot_date,
            ..self.forward(required_release_date.max(boundary), gr_days)?
        })
    }

    /// Ideal release date before recovering from a past due date or time fence.
    pub(crate) fn backward(
        &self,
        need_date: NaiveDate,
        gr_days: u32,
    ) -> Result<NaiveDate, PlanError> {
        let receipt = receipt_by(&self.destination, need_date, gr_days)?;
        let estimate = match self.source_type {
            // With zero transit the receipt deadline is the uncorrected
            // estimate. Only the forward search can rule out dispatch.
            SourceType::Transfer if self.lead == 0 => self
                .release
                .prev_common_working_day(&self.destination, receipt)
                .unwrap_or(receipt),
            SourceType::Transfer => {
                let dispatch = receipt
                    .checked_sub_days(Days::new(self.lead.into()))
                    .ok_or_else(error::transit_out_of_range)?;
                self.release.prev_working_day(dispatch)?
            }
            SourceType::Buy | SourceType::Make => {
                self.release.sub_working_days(receipt, self.lead)?
            }
        };

        // A positive offset from a closed vendor date counts the preceding
        // working day as day one. The estimate can then be one release too late,
        // even beyond the representable date range when scheduled forward.
        if self.source_type == SourceType::Buy
            && self.lead > 0
            && !self.release.is_working_day(receipt)
            && !self
                .forward(estimate, gr_days)
                .is_ok_and(|o| o.available_date <= need_date)
        {
            return self.release.sub_working_days(estimate, 1);
        }
        Ok(estimate)
    }

    /// Schedules from day zero before applying a release fence.
    pub(crate) fn earliest(&self, gr_days: u32) -> Result<Schedule, PlanError> {
        self.forward(self.snapshot_date, gr_days)
    }

    /// Returns the earliest availability of an order released from day zero.
    pub fn attainable_day(&self, gr_days: u32) -> Result<NaiveDate, PlanError> {
        Ok(self.earliest(gr_days)?.available_date)
    }

    /// Returns an exclusive cutoff for demand that can require release before `start`.
    ///
    /// Returns `None` if the calendar cannot establish a finite cutoff.
    pub fn demand_limit(&self, start: NaiveDate, gr_days: u32) -> Option<NaiveDate> {
        match self.forward(start, gr_days) {
            Ok(order) => Some(order.available_date),
            Err(e) if e.conflicting_calendars().is_some() => {
                // No common dispatch day in the forward window. Once the
                // backward window lies entirely on or after start, it cannot
                // select an earlier dispatch, even if no common day exists.
                let days = crate::calendar::CLOSED_DAY_LIMIT - 1;
                let deadline = start.checked_add_days(Days::new(days.into()))?;
                let receipt = self.destination.next_working_day(deadline).ok()?;
                add_gr_days(&self.destination, receipt, gr_days).ok()
            }
            Err(_) => None,
        }
    }

    /// Schedules from the earliest possible start, including any input delay.
    ///
    /// Advances through release, receipt and goods processing in route order.
    /// Returns a scheduling conflict if a required date cannot be reached.
    pub fn forward(&self, start: NaiveDate, gr_days: u32) -> Result<Schedule, PlanError> {
        let (release_date, receipt_date) = run(
            self.source_type,
            &self.release,
            &self.destination,
            start,
            self.lead,
        )?;
        Ok(Schedule {
            required_release_date: release_date,
            release_date,
            receipt_date,
            available_date: add_gr_days(&self.destination, receipt_date, gr_days)?,
            past_due: release_date < self.snapshot_date,
        })
    }
}

/// Returns physical receipt from an earliest start and the remaining run duration.
///
/// Pass the original order's calendars and duration for existing supply.
/// A closed start moves to the next feasible release before the run begins.
pub fn add_run_days(
    source_type: SourceType,
    release: &Calendar<'_>,
    destination: &Calendar<'_>,
    start: NaiveDate,
    run_days: u32,
) -> Result<NaiveDate, PlanError> {
    Ok(run(source_type, release, destination, start, run_days)?.1)
}

fn run(
    source_type: SourceType,
    release: &Calendar<'_>,
    destination: &Calendar<'_>,
    start: NaiveDate,
    run_days: u32,
) -> Result<(NaiveDate, NaiveDate), PlanError> {
    if source_type == SourceType::Transfer && run_days == 0 {
        let common = release.common_working_day(destination, start)?;
        return Ok((common, common));
    }
    let release_date = release.next_working_day(start)?;
    let arrival = match source_type {
        SourceType::Buy | SourceType::Make => release.add_working_days(release_date, run_days)?,
        SourceType::Transfer => release_date
            .checked_add_days(Days::new(run_days.into()))
            .ok_or_else(error::transit_out_of_range)?,
    };
    Ok((release_date, destination.next_working_day(arrival)?))
}

/// Latest working receipt day that leaves enough processing time for the need.
pub(crate) fn receipt_by(
    destination: &Calendar<'_>,
    need: NaiveDate,
    gr_days: u32,
) -> Result<NaiveDate, PlanError> {
    let deadline = destination.prev_working_day(need)?;
    destination.sub_working_days(deadline, gr_days)
}

/// Returns the due date of an order from its planned receipt and its first need.
///
/// This is the earlier of the planned receipt and the last receipt that is in time
/// for the first need. An order that fits keeps its planned receipt. A late order
/// gets the date of its need, so it keeps its place before newer work. Without a
/// need, the planned receipt counts.
///
/// Take the first need from
/// [first_needs](crate::CompactPlanningResult::first_needs) or from the stored pegs of
/// the run that planned the order. Set the due date at the release or at the
/// conversion, and do not change it later.
///
/// # Errors
///
/// Returns a scheduling conflict if the calendar has too many closed days before the need.
pub fn due_date(
    site: &Calendar<'_>,
    receipt_date: NaiveDate,
    first_need: Option<NaiveDate>,
    gr_days: u32,
) -> Result<NaiveDate, PlanError> {
    match first_need {
        Some(need) => Ok(receipt_date.min(receipt_by(site, need, gr_days)?)),
        None => Ok(receipt_date),
    }
}

/// Returns the due date of a stored order from its receipt, availability and first need.
///
/// The scheduler and the conversion call it, so a planned order, a firm order and its work
/// order have one due date. The need counts only if the order is late in its plan. A later
/// change of the calendar does not make another order late. The processing days are those
/// between the two stored dates, so a later change of the policy does not count either.
///
/// # Errors
///
/// Returns a scheduling conflict if the calendar has too many closed days before the need.
pub fn stored_due_date(
    site: &Calendar<'_>,
    receipt_date: NaiveDate,
    available_date: NaiveDate,
    first_need: Option<NaiveDate>,
) -> Result<NaiveDate, PlanError> {
    let Some(need) = first_need.filter(|need| *need < available_date) else {
        return Ok(receipt_date);
    };
    let days = working_days(site, receipt_date, available_date)?;
    due_date(site, receipt_date, Some(need), days)
}

/// Counts the working days of a run that ends on the given date.
///
/// Propagation starts on the first working day and adds the run duration
/// strictly after that day. This count uses the same starting point. An end
/// before it gives zero.
///
/// # Errors
///
/// Returns a scheduling conflict if the calendar has no working day after the start.
pub fn working_days(
    calendar: &Calendar<'_>,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<u32, PlanError> {
    let start = calendar.next_working_day(start)?;
    let days = std::iter::successors(start.succ_opt(), NaiveDate::succ_opt)
        .take_while(|date| *date <= end)
        .filter(|date| calendar.is_working_day(*date))
        .count();
    u32::try_from(days).map_err(|_| error::horizon_out_of_range())
}

/// Returns usable stock availability after destination working days of processing.
pub fn add_gr_days(
    destination: &Calendar<'_>,
    receipt: NaiveDate,
    gr_days: u32,
) -> Result<NaiveDate, PlanError> {
    destination.add_working_days(receipt, gr_days)
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use proptest::prelude::*;

    use super::{CalendarIndex, Route, Schedule, add_gr_days, add_run_days, due_date};
    use crate::{
        ExtKey, PlanError, PlanningSnapshot, SourceType,
        fixture::{SnapshotBuilder, day},
    };

    const WEEKDAYS: u8 = 0b001_1111;
    const DAILY: u8 = 0b111_1111;

    fn snapshot(
        source_type: SourceType,
        origin: u8,
        destination: u8,
        lead: u32,
    ) -> PlanningSnapshot {
        let mut fixture = SnapshotBuilder::default();
        let item = fixture.item("pump");
        let calendar = fixture.calendar(origin);
        match source_type {
            SourceType::Buy => {
                fixture.buy(&item, lead);
            }
            SourceType::Make => {
                let revision = fixture.bom(&item);
                fixture.make(&item, &revision, lead);
            }
            SourceType::Transfer => {
                let site = fixture.site(&calendar);
                fixture.transfer(&item, &site, lead);
            }
        }
        let mut snapshot = fixture.build();
        snapshot.calendars[0].workday_mask = destination;
        if source_type == SourceType::Buy {
            snapshot.sources[0].vendor_calendar_id = Some(calendar);
        }
        snapshot
    }

    fn route(snapshot: &PlanningSnapshot) -> Result<Route<'_>, PlanError> {
        CalendarIndex::new(snapshot)?.for_source(&snapshot.sources[0])
    }

    #[test]
    fn only_a_late_order_gets_the_due_date_of_its_need() -> Result<(), PlanError> {
        // Day 11 is a Friday, and the site is closed on weekends.
        let data = snapshot(SourceType::Buy, DAILY, WEEKDAYS, 1);
        let route = route(&data)?;
        let site = &route.destination;
        for (receipt, need, gr, due) in [
            (8, Some(11), 0, 8),
            (11, Some(11), 0, 11),
            // Other work took the hours, and the receipt is late.
            (18, Some(11), 0, 11),
            // Goods processing needs Thursday and Friday for a need on Sunday.
            (18, Some(13), 2, 9),
            // A refill can serve a sale far away. It keeps its day.
            (8, Some(60), 0, 8),
            (8, None, 2, 8),
        ] {
            assert_eq!(due_date(site, day(receipt), need.map(day), gr)?, day(due));
        }
        Ok(())
    }

    #[test]
    fn row_06_past_due_work_order_recovers_from_day_zero() -> Result<(), PlanError> {
        let mut fixture = SnapshotBuilder::default();
        let item = fixture.item("pump");
        let revision = fixture.bom(&item);
        fixture.make(&item, &revision, 5);
        fixture.sale(&item, 1, 2);
        let snapshot = fixture.build();
        let route = route(&snapshot)?;
        let gr = snapshot.policies[0].gr_processing_days;
        let order = route.schedule(snapshot.demands[0].need_date, gr)?;
        assert_eq!(
            order,
            Schedule {
                required_release_date: day(-3),
                release_date: day(0),
                receipt_date: day(5),
                available_date: day(5),
                past_due: true,
            }
        );
        assert_eq!(route.attainable_day(gr)?, day(5));
        let site = &route.destination;
        let delayed = add_run_days(SourceType::Make, site, site, day(3), 5)?;
        assert_eq!(add_gr_days(site, delayed, gr)?, day(8));
        Ok(())
    }

    #[test]
    fn forward_marks_a_release_before_day_zero_as_past_due() -> Result<(), PlanError> {
        let data = snapshot(SourceType::Buy, DAILY, DAILY, 0);
        let order = route(&data)?.forward(day(-1), 0)?;
        assert_eq!(order.required_release_date, day(-1));
        assert!(order.past_due);
        Ok(())
    }

    #[test]
    fn forward_vendor_walk_includes_receiving_and_the_vendor_holiday() -> Result<(), PlanError> {
        let mut data = snapshot(SourceType::Buy, 0b001_0001, 0b000_0011, 1);
        data.calendars[1].exceptions.insert(day(14), false);
        let route = route(&data)?;
        assert_eq!(route.forward(day(7), 0)?.receipt_date, day(14));
        assert_eq!(route.forward(day(8), 0)?.receipt_date, day(21));
        assert_eq!(route.schedule(day(20), 0)?.release_date, day(7));
        assert_eq!(route.schedule(day(21), 0)?.release_date, day(18));
        Ok(())
    }

    #[test]
    fn forward_transfer_walk_includes_processing_after_a_common_day() -> Result<(), PlanError> {
        let data = snapshot(SourceType::Transfer, 0b001_0001, 0b001_0010, 0);
        let route = route(&data)?;
        // Monday is closed for receiving. Friday is shared and processing finishes Tuesday.
        let order = route.forward(day(7), 1)?;
        assert_eq!(order.release_date, day(11));
        assert_eq!(order.receipt_date, day(11));
        assert_eq!(order.available_date, day(15));
        Ok(())
    }

    #[test]
    fn make_counts_site_days_for_production_and_processing() -> Result<(), PlanError> {
        let mut data = snapshot(SourceType::Make, DAILY, WEEKDAYS, 3);
        data.calendars[0].exceptions.insert(day(8), false);
        let order = route(&data)?.schedule(day(13), 2)?;
        // Production runs across the weekend and Tuesday's shutdown.
        // Processing must finish by Friday for a Sunday need.
        assert_eq!(order.release_date, day(3));
        assert_eq!(order.receipt_date, day(9));
        assert_eq!(order.available_date, day(11));
        assert!(!order.past_due);
        Ok(())
    }

    #[test]
    fn buy_finishes_on_sunday_and_waits_for_monday_receipt() -> Result<(), PlanError> {
        // The vendor works Fridays and Sundays. Releasing on Sunday would
        // miss Tuesday's need even though Monday is open for receipt.
        let snapshot = snapshot(SourceType::Buy, 0b101_0000, WEEKDAYS, 1);
        let route = route(&snapshot)?;
        let order = route.schedule(day(8), 1)?;
        assert_eq!(order.required_release_date, day(4));
        assert_eq!(order.receipt_date, day(7));
        assert_eq!(order.available_date, day(8));
        assert_eq!(route.attainable_day(1)?, day(8));
        Ok(())
    }

    #[test]
    fn closed_vendor_deadline_at_date_limit_still_allows_an_earlier_order() -> Result<(), PlanError>
    {
        let mut data = snapshot(SourceType::Buy, DAILY, DAILY, 1);
        data.calendars[1].exceptions.insert(NaiveDate::MAX, false);
        let order = route(&data)?.schedule(NaiveDate::MAX, 0)?;
        assert_eq!(order.release_date, NaiveDate::MAX - chrono::Days::new(2));
        assert_eq!(order.available_date, NaiveDate::MAX - chrono::Days::new(1));
        Ok(())
    }

    #[test]
    fn buy_without_vendor_calendar_uses_site_even_for_release() -> Result<(), PlanError> {
        let mut snapshot = snapshot(SourceType::Buy, DAILY, WEEKDAYS, 1);
        snapshot.sources[0].vendor_calendar_id = None;
        snapshot.snapshot_date = day(5);
        let route = route(&snapshot)?;
        let order = route.schedule(day(8), 1)?;
        assert_eq!(order.required_release_date, day(4));
        assert!(order.past_due);
        assert_eq!(order.release_date, day(7));
        assert_eq!(order.receipt_date, day(8));
        assert_eq!(order.available_date, day(9));
        Ok(())
    }

    #[test]
    fn transfer_counts_weekend_transit_and_waits_for_open_receiving_site() -> Result<(), PlanError>
    {
        let mut snapshot = snapshot(SourceType::Transfer, 0b001_0000, WEEKDAYS, 2);
        snapshot.calendars[0].exceptions.insert(day(7), false);
        let route = route(&snapshot)?;
        let order = route.schedule(day(12), 1)?;
        assert_eq!(order.release_date, day(4));
        assert_eq!(order.receipt_date, day(8));
        assert_eq!(order.available_date, day(9));
        assert_eq!(route.attainable_day(1)?, day(9));
        Ok(())
    }

    #[test]
    fn transfer_demand_limit_includes_the_last_prior_dispatch_and_processing()
    -> Result<(), PlanError> {
        let mut data = snapshot(SourceType::Transfer, 1, 2, 0);
        data.calendars[0]
            .exceptions
            .extend([(day(7), true), (day(385), true)]);
        let route = route(&data)?;
        assert!(
            route
                .forward(day(8), 1)
                .is_err_and(|e| e.is_scheduling_conflict())
        );
        // The Day 372 receipt deadline can still look back to Day 7.
        // The next deadline (Day 379) cannot. Processing takes one open day.
        assert_eq!(route.demand_limit(day(8), 1), Some(day(385)));
        assert_eq!(route.schedule(day(384), 1)?.release_date, day(7));
        assert_eq!(route.schedule(day(385), 1)?.release_date, day(385));
        Ok(())
    }

    #[test]
    fn zero_day_dispatch_and_receipt_share_the_same_friday() -> Result<(), PlanError> {
        let snapshot = snapshot(SourceType::Transfer, 0b001_0001, 0b001_0100, 0);
        let route = route(&snapshot)?;
        let order = route.schedule(day(2), 0)?;
        assert_eq!(order.required_release_date, day(-3));
        assert_eq!(order.release_date, day(4));
        assert_eq!(order.receipt_date, day(4));
        assert_eq!(route.attainable_day(0)?, day(4));
        assert_eq!(route.schedule(day(9), 1)?.required_release_date, day(4));
        Ok(())
    }

    #[test]
    fn zero_day_transfer_recovers_on_day_zero_without_a_previous_common_day()
    -> Result<(), PlanError> {
        let mut data = snapshot(SourceType::Transfer, WEEKDAYS, 0b110_0000, 0);
        data.calendars[0].exceptions.insert(day(0), true);
        let order = route(&data)?.schedule(day(-1), 0)?;
        assert_eq!(
            order,
            Schedule {
                required_release_date: day(-1),
                release_date: day(0),
                receipt_date: day(0),
                available_date: day(0),
                past_due: true,
            }
        );
        Ok(())
    }

    #[test]
    fn zero_day_transfer_keeps_the_estimate_when_the_first_common_day_is_later()
    -> Result<(), PlanError> {
        let mut data = snapshot(SourceType::Transfer, WEEKDAYS, 0b110_0000, 0);
        data.calendars[0].exceptions.insert(day(7), true);
        let order = route(&data)?.schedule(day(6), 0)?;
        assert_eq!(order.required_release_date, day(6));
        assert_eq!(order.release_date, day(7));
        assert!(!order.past_due);
        Ok(())
    }

    #[test]
    fn disjoint_weeks_conflict_only_for_zero_day_transfers() -> Result<(), PlanError> {
        let mut data = snapshot(SourceType::Transfer, WEEKDAYS, 0b110_0000, 0);
        let zero = route(&data)?;
        assert!(
            zero.schedule(day(6), 0)
                .is_err_and(|e| e.is_scheduling_conflict())
        );
        assert!(
            zero.attainable_day(0)
                .is_err_and(|e| e.is_scheduling_conflict())
        );
        data.sources[0].lead_time_days = 1;
        assert_eq!(route(&data)?.schedule(day(5), 0)?.release_date, day(4));
        Ok(())
    }

    #[test]
    fn duplicate_site_keys_fail_in_both_row_orders() {
        let mut data = snapshot(SourceType::Transfer, WEEKDAYS, DAILY, 1);
        let id = data.sites[0].site_location_id.clone();
        data.sites[1].site_location_id = id.clone();
        for _ in 0..2 {
            assert!(
                CalendarIndex::new(&data).is_err_and(|error| error.is_duplicate_key()
                    && error.duplicate_key() == Some(("site", &id)))
            );
            data.sites.reverse();
        }
    }

    #[test]
    fn duplicate_calendar_keys_fail_in_both_row_orders() {
        let mut data = snapshot(SourceType::Buy, WEEKDAYS, DAILY, 1);
        let id = data.calendars[0].id.clone();
        data.calendars[1].id = id.clone();
        for _ in 0..2 {
            assert!(
                CalendarIndex::new(&data).is_err_and(|error| error.is_duplicate_key()
                    && error.duplicate_key() == Some(("calendar", &id)))
            );
            data.calendars.reverse();
        }
    }

    #[test]
    fn missing_calendar_references_fail_without_falling_back() {
        let mut data = snapshot(SourceType::Buy, DAILY, DAILY, 1);
        data.sources[0].vendor_calendar_id = Some(ExtKey("missing".into()));
        assert!(route(&data).is_err_and(|e| e.is_missing_calendar()));
        data.sources[0].vendor_calendar_id = None;
        data.calendars.clear();
        assert!(route(&data).is_err_and(|e| e.is_missing_calendar()));

        let mut data = snapshot(SourceType::Transfer, DAILY, DAILY, 1);
        data.sources[0].src_site_location_id = None;
        assert!(route(&data).is_err_and(|e| e.is_missing_calendar()));
        data.sources[0].src_site_location_id = Some(ExtKey("unknown".into()));
        assert!(route(&data).is_err_and(|e| e.is_missing_calendar()));
    }

    #[test]
    fn transit_outside_the_date_range_is_a_conflict() -> Result<(), PlanError> {
        let mut data = snapshot(SourceType::Transfer, DAILY, DAILY, 1);
        data.snapshot_date = NaiveDate::MAX;
        let route = route(&data)?;
        assert!(
            route
                .schedule(NaiveDate::MIN, 0)
                .is_err_and(|e| e.is_scheduling_conflict())
        );
        assert!(
            route
                .attainable_day(0)
                .is_err_and(|e| e.is_scheduling_conflict())
        );
        Ok(())
    }

    proptest! {
        #[test]
        fn release_is_latest_feasible_or_recovers_at_first_opportunity(
            source_type in prop_oneof![Just(SourceType::Buy), Just(SourceType::Make), Just(SourceType::Transfer)],
            origin in 1u8..=DAILY,
            destination in 1u8..=DAILY,
            lead in 0u32..=10,
            gr in 0u32..=5,
            need in -7i32..=60,
        ) {
            let data = snapshot(source_type, origin, destination, lead);
            let route = route(&data)?;
            let need = day(need);
            if source_type == SourceType::Transfer && lead == 0 && origin & destination == 0 {
                prop_assert!(route.schedule(need, gr).is_err_and(|e| e.is_scheduling_conflict()));
                return Ok(());
            }
            let order = route.schedule(need, gr)?;
            prop_assert!(order.release_date >= data.snapshot_date);
            prop_assert!(order.release_date <= order.receipt_date);
            prop_assert!(order.receipt_date <= order.available_date);
            prop_assert!(route.release.is_working_day(order.release_date));
            prop_assert!(route.destination.is_working_day(order.receipt_date));
            prop_assert!(route.destination.is_working_day(order.available_date));
            let required = order.required_release_date;
            prop_assert_eq!(order.past_due, required < data.snapshot_date);
            if order.past_due {
                prop_assert_eq!(order.available_date, route.attainable_day(gr)?);
            } else {
                prop_assert_eq!(order.release_date, required);
                prop_assert!(order.available_date <= need);
            }
            let ideal = route.forward(required, gr)?;
            prop_assert_eq!(ideal.release_date, required);
            prop_assert!(ideal.available_date <= need);
            let later = route.forward(required + chrono::Days::new(1), gr)?;
            prop_assert!(later.available_date > need);
        }
    }
}
