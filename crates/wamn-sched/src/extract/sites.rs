use chrono::{DateTime, Utc};
use sched_core::{LoadBucketDef, SiteDayTable};
use sqlx::PgConnection;

use super::Clock;
use crate::Error;

/// Expand site working days and local receiving cutoffs (S1–S3, S25, S27).
pub(super) async fn day_tables(
    _db: &mut PgConnection,
    _clock: Clock,
    _timezone: &str,
    _end: DateTime<Utc>,
) -> Result<Vec<SiteDayTable>, Error> {
    Ok(Vec::new())
}

/// Clip local calendar days to the horizon and label them by date (S1–S4).
pub(super) async fn load_buckets(
    _db: &mut PgConnection,
    _clock: Clock,
    _timezone: &str,
    _end: DateTime<Utc>,
) -> Result<Vec<LoadBucketDef>, Error> {
    Ok(Vec::new())
}
