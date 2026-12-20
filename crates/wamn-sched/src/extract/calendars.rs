//! Shift availability in the planning timezone.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sched_core::{PreExpandedCalendar, SchedTime};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::Clock;
use crate::{Error, convert::key};

/// Expand shifts and exceptions back to the earliest running start (S1–S3, S23).
pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    timezone: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<PreExpandedCalendar>, Error> {
    // A 24-hour shift can cross two midnights when the next day is short.
    // Resolve both wall times before rejecting windows reversed by a DST gap.
    let rows = sqlx::query(
        "WITH dates AS (
             SELECT d::date AS day
             FROM generate_series(
                 date_trunc('day', $1::timestamptz AT TIME ZONE $3::text) - interval '2 days',
                 date_trunc('day', $2::timestamptz AT TIME ZONE $3::text) + interval '1 day',
                 interval '1 day') d
         ), shifts AS (
             SELECT w.shift_calendar_id,
                    (day + w.start_time) AT TIME ZONE $3 AS start_at,
                    CASE WHEN w.end_time IS NULL THEN
                        ((day + w.start_time) AT TIME ZONE $3)
                            + make_interval(secs => w.duration_s)
                    ELSE (day + (w.end_time <= w.start_time)::int + w.end_time)
                            AT TIME ZONE $3 END AS end_at
             FROM dates JOIN shift_calendar_window w ON w.weekday = extract(isodow FROM day) - 1
         ), windows AS (
             SELECT shift_calendar_id, tstzrange(start_at, end_at) AS span, true AS available
             FROM shifts WHERE start_at < end_at
             UNION ALL
             SELECT shift_calendar_id, tstzrange(start_at, end_at), available
             FROM shift_calendar_exception WHERE start_at < $2 AND end_at > $1
         ), hours AS (
             SELECT shift_calendar_id,
                    range_agg(span) FILTER (WHERE available)
                    - coalesce(range_agg(span) FILTER (WHERE NOT available), '{}') AS open_intervals
             FROM windows GROUP BY shift_calendar_id
         )
         SELECT c.id, lower(r) AS start_at, upper(r) AS end_at
         FROM shift_calendar c
         LEFT JOIN hours h ON h.shift_calendar_id = c.id
         LEFT JOIN LATERAL unnest(h.open_intervals * tstzmultirange(tstzrange($1, $2))) r ON true
         WHERE c.active ORDER BY c.id, lower(r), upper(r)",
    )
    .bind(start)
    .bind(end)
    .bind(timezone)
    .fetch_all(db)
    .await?;
    let mut calendars = BTreeMap::new();
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        let calendar = calendars.entry(id).or_insert_with(|| PreExpandedCalendar {
            calendar_id: key(id),
            intervals: Vec::new(),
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

/// Discard history once running operations have counted their open seconds.
pub(super) fn clip(calendars: &mut [PreExpandedCalendar], horizon_end_at: SchedTime) {
    for calendar in calendars {
        calendar.intervals.retain_mut(|span| {
            span.start_at = span.start_at.max(SchedTime(0));
            span.end_at = span.end_at.min(horizon_end_at);
            span.start_at < span.end_at
        });
    }
}
