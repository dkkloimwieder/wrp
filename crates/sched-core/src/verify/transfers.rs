//! Independent checks of dispatch, transit and arrival.
//!
//! A waiting claim can delay a shared dispatch even on an open route.

use std::collections::BTreeMap;

use crate::{
    Direction, ExceptionType, LocalDay, MaterialConstraintMode, MaterialStatus,
    OperationScheduleStatus, SchedError, SchedTime, SchedTransfer, ScheduledTransfer,
    SchedulingResult, SchedulingSnapshot, SiteWorkingDay, TransferRef, error,
};

const DAY_S: i64 = 86_400;

pub(super) type Transfers<'a> = BTreeMap<&'a TransferRef, Transfer<'a>>;

/// One transfer with its reported row and the calendars of both sites.
pub(super) struct Transfer<'a> {
    input: &'a SchedTransfer,
    pub(super) row: &'a ScheduledTransfer,
    src: &'a [SiteWorkingDay],
    dst: &'a [SiteWorkingDay],
    /// Latest limit found so far, absent if a supply has no bound.
    ready_at: Option<SchedTime>,
}

/// Instants with one constant offset to a continuous local time line.
///
/// Local midnight of day N is at N times 86,400 seconds on that line.
struct Stretch {
    from: i64,
    offset: i64,
}

/// Pairs every transfer of the snapshot with its only result row.
pub(super) fn index<'a>(
    snapshot: &'a SchedulingSnapshot,
    result: &'a SchedulingResult,
) -> Result<Transfers<'a>, SchedError> {
    let tables = super::index(&snapshot.site_day_tables, |t| &t.id, "site day table")?;
    let mut rows = super::index(&result.transfers, |r| &r.transfer_ref, "transfer result")?;
    let mut transfers = BTreeMap::new();
    for (id, input) in super::index(&snapshot.transfers, |t| &t.transfer_ref, "transfer")? {
        let days = |site| {
            tables
                .get(site)
                .map(|table| table.working_days.as_slice())
                .ok_or_else(|| error::missing_reference("site day table of a transfer"))
        };
        let row = rows
            .remove(id)
            .ok_or_else(|| error::invalid_result(format!("no result for {id:?}")))?;
        let transfer = Transfer {
            input,
            row,
            src: days(&input.src_site_location_id)?,
            dst: days(&input.dst_site_location_id)?,
            ready_at: input.planned_dispatch_at.max(Some(SchedTime(0))),
        };
        transfers.insert(id, transfer);
    }
    if !rows.is_empty() {
        return Err(error::invalid_result("result for unknown transfer"));
    }
    Ok(transfers)
}

/// Checks every row except its edges and its external parts.
pub(super) fn check_trips(
    snapshot: &SchedulingSnapshot,
    transfers: &Transfers<'_>,
) -> Result<(), SchedError> {
    if transfers.is_empty() {
        return Ok(());
    }
    let clock = local_clock(&snapshot.local_days)?;
    for transfer in transfers.values() {
        transfer.check_trip(&clock, snapshot.config.horizon_end_at)?;
    }
    Ok(())
}

/// Checks that each trip is the first one after all limits of the transfer.
///
/// Call this after the checks of edges and external parts.
pub(super) fn check_first_trips(
    snapshot: &SchedulingSnapshot,
    transfers: &Transfers<'_>,
    replay: &crate::shared::Replay,
) -> Result<(), SchedError> {
    if transfers.is_empty() {
        return Ok(());
    }
    let clock = local_clock(&snapshot.local_days)?;
    // A backward run can move a supply later after the forward trip did not
    // fit. A later dispatch can then arrive earlier by the size of a clock change.
    let margin = if snapshot.config.direction == Direction::Backward {
        let steps = snapshot
            .local_days
            .iter()
            .map(|day| (day.end_at.0 - day.start_at.0).abs_diff(DAY_S));
        steps.max().unwrap_or(0)
    } else {
        0
    };
    let horizon = snapshot.config.horizon_end_at;
    for transfer in transfers.values() {
        if replay
            .consumers
            .contains(&crate::NodeKey::Transfer(transfer.row.transfer_ref.clone()))
        {
            continue;
        }
        transfer.check_first_trip(&clock, horizon, snapshot.config.material_mode, margin)?;
    }
    Ok(())
}

fn local_clock(days: &[LocalDay]) -> Result<Vec<Stretch>, SchedError> {
    let invalid = || error::invalid_snapshot("local days have a gap or a wrong length");
    let mut clock = Vec::new();
    let mut previous = None;
    for (midnight, day) in (0_i64..).step_by(86_400).zip(days) {
        let (start, end) = (day.start_at.0, day.end_at.0);
        let length = end.checked_sub(start).ok_or_else(invalid)?;
        // A skipped date has equal bounds and one clock change.
        if !(0..=2 * DAY_S).contains(&length) || previous.is_some_and(|t| t != start) {
            return Err(invalid());
        }
        previous = Some(end);
        // Until the change the day counts from its start. After it, the day
        // counts back from its end.
        clock.push(Stretch {
            from: start,
            offset: midnight.checked_sub(start).ok_or_else(invalid)?,
        });
        let after = (midnight + DAY_S).checked_sub(end).ok_or_else(invalid)?;
        match day.clock_change_at {
            Some(SchedTime(change)) if (start..=end).contains(&change) => clock.push(Stretch {
                from: change,
                offset: after,
            }),
            None if length == DAY_S => {}
            _ => return Err(invalid()),
        }
    }
    if days.first().is_none_or(|day| day.start_at.0 > 0) {
        return Err(invalid());
    }
    Ok(clock)
}

fn after_days(clock: &[Stretch], at: SchedTime, days: u32) -> Option<i64> {
    let here = clock.iter().rev().find(|s| s.from <= at.0)?;
    let local =
        at.0.checked_add(here.offset)?
            .checked_add(i64::from(days) * DAY_S)?;
    // The first stretch of each date starts at its first instant.
    if local % DAY_S == 0 {
        return clock
            .iter()
            .find(|s| s.from.checked_add(s.offset) == Some(local))
            .map(|s| s.from);
    }
    // The last stretch that begins by this local time has the later of two
    // equal times and also the old clock of a skipped time.
    let there = clock
        .iter()
        .rev()
        .find(|s| s.from.checked_add(s.offset).is_some_and(|t| t <= local))?;
    local.checked_sub(there.offset)
}

fn is_open(days: &[SiteWorkingDay], at: SchedTime) -> bool {
    days.iter()
        .any(|day| day.day_start_at <= at && at < day.day_end_at)
}

fn next_open(days: &[SiteWorkingDay], at: SchedTime) -> Option<SchedTime> {
    days.iter()
        .find(|day| day.day_end_at > at)
        .map(|day| day.day_start_at.max(at))
}

impl Transfer<'_> {
    fn check_trip(&self, clock: &[Stretch], horizon: SchedTime) -> Result<(), SchedError> {
        let row = self.row;
        let id = &row.transfer_ref;
        let (dispatch, arrival) = match (row.status, row.dispatch_at, row.arrival_at) {
            (OperationScheduleStatus::Scheduled, Some(from), Some(to))
                if SchedTime(0) <= from && from <= to && to <= horizon =>
            {
                (from, to)
            }
            (OperationScheduleStatus::Unscheduled, None, None)
                if row.late_s == 0
                    && matches!(
                        row.status_reason,
                        Some(
                            ExceptionType::PredecessorUnscheduled
                                | ExceptionType::MaterialUnavailable
                                | ExceptionType::NoFitInHorizon
                        )
                    ) =>
            {
                return Ok(());
            }
            _ => {
                return Err(error::invalid_result(format!("status or times of {id:?}")));
            }
        };
        if self
            .input
            .planned_dispatch_at
            .is_some_and(|planned| dispatch < planned)
        {
            return Err(error::precedence_violation(format!(
                "dispatch before the planned time for {id:?}"
            )));
        }
        if !is_open(self.src, dispatch) || !is_open(self.dst, arrival) {
            return Err(error::calendar_violation(format!(
                "dispatch or arrival on a closed day for {id:?}"
            )));
        }
        let expected = if self.input.transit_days == 0 {
            Some(dispatch)
        } else {
            after_days(clock, dispatch, self.input.transit_days)
                .and_then(|at| next_open(self.dst, SchedTime(at)))
        };
        if expected != Some(arrival) {
            return Err(error::precedence_violation(format!(
                "transit time of {id:?}"
            )));
        }
        self.check_lateness(dispatch, arrival)
    }

    fn check_lateness(&self, dispatch: SchedTime, arrival: SchedTime) -> Result<(), SchedError> {
        let row = self.row;
        let late = arrival > self.input.due_at;
        let late_s = if late {
            arrival.0.abs_diff(self.input.due_at.0)
        } else {
            0
        };
        let valid = match row.status_reason {
            None => !late && !self.misses_plan(dispatch),
            Some(ExceptionType::InsufficientLeadTime) => late,
            Some(ExceptionType::MaterialDelayed | ExceptionType::PredecessorDelayed) => {
                late || self.misses_plan(dispatch)
            }
            Some(_) => false,
        };
        if !valid || row.late_s != late_s {
            return Err(error::invalid_result(format!(
                "late_s or status reason for {:?}",
                row.transfer_ref
            )));
        }
        Ok(())
    }

    // Closed days at the sites move the plan itself and need no reason.
    fn misses_plan(&self, dispatch: SchedTime) -> bool {
        self.input.planned_dispatch_at.is_some_and(|planned| {
            self.first_dispatch(planned.max(SchedTime(0)))
                .is_some_and(|plan| dispatch > plan)
        })
    }

    // Try each working day of the origin after the limits.
    fn first_dispatch(&self, ready: SchedTime) -> Option<SchedTime> {
        self.src
            .iter()
            .filter(|day| day.day_end_at > ready)
            .map(|day| day.day_start_at.max(ready))
            .find(|&at| self.input.transit_days > 0 || is_open(self.dst, at))
    }

    /// Adds the bound of one edge, which is absent beyond the horizon or calendar.
    pub(super) fn wait_for(&mut self, bound: Option<SchedTime>) {
        self.ready_at = self.ready_at.zip(bound).map(|(a, b)| a.max(b));
    }

    fn check_first_trip(
        &self,
        clock: &[Stretch],
        horizon: SchedTime,
        mode: MaterialConstraintMode,
        margin: u64,
    ) -> Result<(), SchedError> {
        let parts = match self.input.material_status {
            MaterialStatus::ReadyAt(ready) if mode == MaterialConstraintMode::On => ready,
            _ => SchedTime(0),
        };
        let first = self
            .ready_at
            .and_then(|ready| self.first_dispatch(ready.max(parts)));
        let id = &self.row.transfer_ref;
        if let Some(dispatch) = self.row.dispatch_at {
            if first != Some(dispatch) {
                return Err(error::idle_time_violation(format!(
                    "dispatch after the first open instant for {id:?}"
                )));
            }
        } else if self.blocked_by(ExceptionType::NoFitInHorizon) {
            let arrival = first.and_then(|dispatch| {
                if self.input.transit_days == 0 {
                    return Some(dispatch);
                }
                let nominal = after_days(clock, dispatch, self.input.transit_days)?;
                next_open(self.dst, SchedTime(nominal.checked_add_unsigned(margin)?))
            });
            if arrival.is_some_and(|at| at <= horizon) {
                return Err(error::invalid_result(format!(
                    "{id:?} fits within the horizon"
                )));
            }
        }
        Ok(())
    }

    pub(super) fn blocked_by(&self, reason: ExceptionType) -> bool {
        self.row.status == OperationScheduleStatus::Unscheduled
            && self.row.status_reason == Some(reason)
    }

    /// Checks external parts after the edges.
    pub(super) fn check_material(&self, mode: MaterialConstraintMode) -> Result<(), SchedError> {
        let id = &self.row.transfer_ref;
        let reported = self.blocked_by(ExceptionType::MaterialUnavailable);
        if mode == MaterialConstraintMode::Off {
            if reported {
                return Err(error::invalid_result(format!(
                    "material unavailable with material constraints off for {id:?}"
                )));
            }
            return Ok(());
        }
        if self.blocked_by(ExceptionType::PredecessorUnscheduled) {
            return Ok(());
        }
        let valid = match self.input.material_status {
            MaterialStatus::NotRequired => !reported,
            MaterialStatus::UnknownBlocked => reported,
            MaterialStatus::ReadyAt(ready) => {
                !reported && self.row.dispatch_at.is_none_or(|at| at >= ready)
            }
        };
        if !valid {
            return Err(error::material_violation(format!(
                "material readiness for {id:?}"
            )));
        }
        Ok(())
    }

    /// Lists the exceptions that the row and its input require.
    pub(super) fn exceptions(
        &self,
        local_days: &[LocalDay],
    ) -> Vec<(ExceptionType, Option<SchedTime>)> {
        let mut expected = Vec::new();
        if self.row.late_s > 0 {
            expected.push((ExceptionType::LateFinish, self.row.arrival_at));
        }
        if let Some(planned) = self.input.planned_dispatch_at
            && local_days
                .iter()
                .any(|day| planned < day.start_at && day.start_at.0 <= 0)
        {
            expected.push((ExceptionType::PastDueStart, Some(planned)));
        }
        if let Some(reason) = self.row.status_reason {
            expected.push((reason, self.row.arrival_at));
        }
        expected
    }
}

#[test]
fn skipped_date_in_transfer_clock() -> Result<(), SchedError> {
    // Apia skipped December 30. Two calendar days from December 29 take 24 hours.
    let days = [
        (0, DAY_S, None),
        (DAY_S, DAY_S, Some(SchedTime(DAY_S))),
        (DAY_S, 2 * DAY_S, None),
    ]
    .map(|(start, end, clock_change_at)| LocalDay {
        start_at: SchedTime(start),
        end_at: SchedTime(end),
        clock_change_at,
    });
    let clock = local_clock(&days)?;
    assert_eq!(after_days(&clock, SchedTime(0), 2), Some(DAY_S));
    Ok(())
}

#[test]
fn verify_repeated_midnight_arrival() -> Result<(), SchedError> {
    // The second day repeats its first hour. The trip takes 24 hours.
    let days = [
        LocalDay {
            start_at: SchedTime(0),
            end_at: SchedTime(DAY_S),
            clock_change_at: None,
        },
        LocalDay {
            start_at: SchedTime(DAY_S),
            end_at: SchedTime(2 * DAY_S + 3600),
            clock_change_at: Some(SchedTime(DAY_S + 3600)),
        },
    ];
    assert_eq!(
        after_days(&local_clock(&days)?, SchedTime(0), 1),
        Some(DAY_S)
    );
    Ok(())
}
