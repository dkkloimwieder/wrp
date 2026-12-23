//! Shift availability in the planning timezone.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sched_core::PreExpandedCalendar;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::Clock;
use crate::{Error, convert::key};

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
        include_str!("../../../wamn-mrp/src/extract/shift_intervals.sql"),
        "SELECT c.id, lower(i.span) AS start_at, upper(i.span) AS end_at
         FROM shift_calendar c LEFT JOIN intervals i ON i.station = c.id
         WHERE c.active ORDER BY c.id, lower(i.span), upper(i.span)"
    ))
    .bind(clock.snapshot_at)
    .bind(end)
    .bind(timezone)
    .bind(true)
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
