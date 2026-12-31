//! Shift availability in the planning timezone.

use std::collections::BTreeMap;

use chrono::{DateTime, Days, Utc};
use sched_core::{ExtKey, PreExpandedCalendar, StoredShifts};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::Clock;
use crate::{Error, convert::key};

/// Reads the open seconds of the normal week of each active calendar.
///
/// The intervals of the schedule cannot give this value. They have exceptions, and they
/// change with the start of the schedule.
async fn normal_weeks(db: &mut PgConnection) -> Result<BTreeMap<Uuid, u32>, Error> {
    let rows = sqlx::query_as::<_, (Uuid, i64)>(concat!(
        "WITH bindings AS (
            SELECT id AS station, id AS shift_calendar_id FROM shift_calendar WHERE active
         )",
        include_str!("../../../wamn-mrp/src/extract/week_seconds.sql"),
        "SELECT station, floor(seconds)::bigint FROM week_seconds"
    ))
    .fetch_all(db)
    .await?;
    let weeks = rows.into_iter().map(|(id, seconds)| {
        let Ok(seconds) = u32::try_from(seconds) else {
            unreachable!("the query cuts a week to 604800 seconds, but gave {seconds}");
        };
        (id, seconds)
    });
    Ok(weeks.collect())
}

/// Reads the single shifts and the closed times of each active calendar.
///
/// The intervals of a schedule join shifts that touch, and they start with the schedule. Time
/// zero is `snapshot_at`, as in [static_on](super::static_on). A shift from the days before
/// has a time below zero.
///
/// # Errors
///
/// Returns an error for a database failure or a time out of range.
pub async fn stored_shifts(
    db: &mut PgConnection,
    snapshot_at: DateTime<Utc>,
    end: DateTime<Utc>,
    timezone: &str,
) -> Result<BTreeMap<ExtKey, StoredShifts>, Error> {
    let clock = Clock::new(snapshot_at);
    let from = snapshot_at.checked_sub_days(Days::new(2));
    let rows: Vec<(Uuid, DateTime<Utc>, DateTime<Utc>, bool)> = sqlx::query_as(concat!(
        "WITH bindings AS (
            SELECT id AS station, id AS shift_calendar_id FROM shift_calendar WHERE active
         )",
        include_str!("../../../wamn-mrp/src/extract/shift_bounds.sql"),
        include_str!("../../../wamn-mrp/src/extract/shift_dates.sql"),
        include_str!("../../../wamn-mrp/src/extract/day_starts.sql"),
        include_str!("../../../wamn-mrp/src/extract/shift_intervals.sql"),
        "SELECT shift_calendar_id, lower(span), upper(span), available
         FROM windows JOIN bindings USING (shift_calendar_id) ORDER BY 1, 2, 3, 4"
    ))
    .bind(from.unwrap_or(snapshot_at))
    .bind(end)
    .bind(timezone)
    .bind(true)
    .fetch_all(db)
    .await?;
    let mut calendars = BTreeMap::<_, StoredShifts>::new();
    for (id, start, end, available) in rows {
        if let Some(span) = clock.interval(start, end)? {
            let calendar = calendars.entry(key(id)).or_default();
            if available {
                calendar.shifts.push(span);
            } else {
                calendar.closed.push(span);
            }
        }
    }
    Ok(calendars)
}

/// Expand shifts and exceptions over the scheduling horizon.
pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    timezone: &str,
    end: DateTime<Utc>,
) -> Result<Vec<PreExpandedCalendar>, Error> {
    let rows = sqlx::query(concat!(
        "WITH bindings AS (
            SELECT id AS station, id AS shift_calendar_id FROM shift_calendar WHERE active
         )",
        include_str!("../../../wamn-mrp/src/extract/shift_bounds.sql"),
        include_str!("../../../wamn-mrp/src/extract/shift_dates.sql"),
        include_str!("../../../wamn-mrp/src/extract/day_starts.sql"),
        include_str!("../../../wamn-mrp/src/extract/shift_intervals.sql"),
        "SELECT c.id, lower(i.span) AS start_at, upper(i.span) AS end_at
         FROM shift_calendar c LEFT JOIN intervals i ON i.station = c.id
         WHERE c.active ORDER BY c.id, lower(i.span), upper(i.span)"
    ))
    .bind(clock.snapshot_at)
    .bind(end)
    .bind(timezone)
    .bind(true)
    .fetch_all(&mut *db)
    .await?;
    let mut weeks = normal_weeks(db).await?;
    let mut calendars = BTreeMap::new();
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        let calendar = calendars.entry(id).or_insert_with(|| PreExpandedCalendar {
            calendar_id: key(id),
            intervals: Vec::new(),
            weekly_open_s: weeks.remove(&id).unwrap_or(0),
        });
        if let Some(start) = row.try_get("start_at")?
            && let Some(span) = clock.interval(start, row.try_get("end_at")?)?
        {
            // A fractional gap can disappear when both ends floor to one second.
            if let Some(last) = calendar.intervals.last_mut()
                && last.end_at == span.start_at
            {
                last.end_at = span.end_at;
            } else {
                calendar.intervals.push(span);
            }
        }
    }
    Ok(calendars.into_values().collect())
}
