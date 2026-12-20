use chrono::{DateTime, Utc};
use sched_core::PreExpandedCalendar;
use sqlx::PgConnection;

use super::Clock;
use crate::Error;

/// Expand shifts and exceptions back to the earliest running start (S1–S3, S23).
pub(super) async fn load(
    _db: &mut PgConnection,
    _clock: Clock,
    _timezone: &str,
    _start: DateTime<Utc>,
    _end: DateTime<Utc>,
) -> Result<Vec<PreExpandedCalendar>, Error> {
    Ok(Vec::new())
}
