//! Site working days and daily load buckets in the planning timezone.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use sched_core::{ExtKey, LoadBucketDef, LocalDay, SchedTime, SiteDayTable, SiteWorkingDay};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::Clock;
use crate::{Error, convert::key};

macro_rules! site_days {
    () => {
        concat!(
            include_str!("site_dates.sql"),
            include_str!("../../../wamn-mrp/src/extract/day_starts.sql"),
            include_str!("site_bounds.sql")
        )
    };
}

/// Expand site working days and local receiving cutoffs (S1–S3, S25, S27).
///
/// The first day starts as in [local_days].
/// Also return the cutoff of every date for each site, open or closed.
pub(super) async fn day_tables(
    db: &mut PgConnection,
    clock: Clock,
    timezone: &str,
    end: DateTime<Utc>,
) -> Result<(Vec<SiteDayTable>, BTreeMap<ExtKey, Vec<SchedTime>>), Error> {
    let rows = sqlx::query(concat!(
        site_days!(),
        "SELECT l.site_location_id,
                horizon.s AS day_start_at, horizon.e AS day_end_at,
                CASE WHEN coalesce(p.receiving_cutoff_time, time '00:00') = time '00:00' THEN s
                     WHEN p.receiving_cutoff_time = time '24:00' THEN e
                     ELSE (d + p.receiving_cutoff_time) AT TIME ZONE $3 END AS cutoff_at,
                coalesce(e.working_day,
                         c.workday_mask & (1 << (extract(isodow FROM d)::int - 1)) <> 0) AS working
         FROM location_calendar l
         JOIN calendar c ON c.id = l.calendar_id AND c.active
         LEFT JOIN sched_site_policy p ON p.site_location_id = l.site_location_id
         CROSS JOIN horizon
         LEFT JOIN calendar_exception e ON e.calendar_id = c.id AND e.exception_date = d::date
         ORDER BY l.site_location_id, d"
    ))
    .bind(clock.snapshot_at)
    .bind(end)
    .bind(timezone)
    .fetch_all(db)
    .await?;
    let mut tables = BTreeMap::new();
    let mut cutoffs = BTreeMap::<_, Vec<_>>::new();
    for row in rows {
        let site: Uuid = row.try_get("site_location_id")?;
        let table = tables.entry(site).or_insert_with(|| SiteDayTable {
            id: key(site),
            working_days: Vec::new(),
        });
        let cutoff = clock.to_sched(row.try_get("cutoff_at")?)?;
        cutoffs.entry(key(site)).or_default().push(cutoff);
        if row.try_get("working")?
            && let Some(day) =
                clock.interval(row.try_get("day_start_at")?, row.try_get("day_end_at")?)?
        {
            table.working_days.push(SiteWorkingDay {
                day_start_at: day.start_at,
                day_end_at: day.end_at,
                cutoff_at: cutoff.clamp(day.start_at, day.end_at),
            });
        }
    }
    Ok((tables.into_values().collect(), cutoffs))
}

/// Expand every date of the planning time zone with its clock change, if any.
pub(super) async fn local_days(
    db: &mut PgConnection,
    clock: Clock,
    timezone: &str,
    end: DateTime<Utc>,
) -> Result<Vec<LocalDay>, Error> {
    type Day = (DateTime<Utc>, DateTime<Utc>, Option<DateTime<Utc>>);
    // On a day without 24 hours, find the first instant with the new clock.
    // Search in steps of 15 minutes first, because each second costs time.
    let rows = sqlx::query_as::<_, Day>(
        concat!(site_days!(), "SELECT s, e, CASE WHEN s=e THEN s WHEN e - s <> interval '24 hours' THEN (
                    SELECT min(t) FROM (
                        SELECT coalesce(min(q), e) AS q FROM generate_series(s, e, interval '15 minutes') q
                        WHERE (q AT TIME ZONE $3) - (q AT TIME ZONE 'UTC') <> old.shift
                    ) step, generate_series(q - interval '15 minutes', q, interval '1 second') t
                    WHERE (t AT TIME ZONE $3) - (t AT TIME ZONE 'UTC') <> old.shift
                ) END
         FROM horizon
         CROSS JOIN LATERAL (
             SELECT ((s - interval '1 second') AT TIME ZONE $3) - ((s - interval '1 second') AT TIME ZONE 'UTC')
         ) old(shift)
         ORDER BY d"),
    )
    .bind(clock.snapshot_at)
    .bind(end)
    .bind(timezone)
    .fetch_all(db)
    .await?;
    let mut days = Vec::with_capacity(rows.len());
    for (start, end, change) in rows {
        days.push(LocalDay {
            start_at: clock.to_sched(start)?,
            end_at: clock.to_sched(end)?,
            clock_change_at: change.map(|at| clock.to_sched(at)).transpose()?,
        });
    }
    Ok(days)
}

/// Clip local calendar days to the horizon and label them by date (S1–S4).
///
/// Split load at the first midnight as in MRP. Clip the first day to time zero.
pub(super) async fn load_buckets(
    db: &mut PgConnection,
    clock: Clock,
    timezone: &str,
    end: DateTime<Utc>,
) -> Result<Vec<LoadBucketDef>, Error> {
    let rows = sqlx::query_as::<_, (NaiveDate, DateTime<Utc>, DateTime<Utc>)>(concat!(
        site_days!(),
        "SELECT d, greatest($1,s), least($2,e) FROM horizon ORDER BY d"
    ))
    .bind(clock.snapshot_at)
    .bind(end)
    .bind(timezone)
    .fetch_all(db)
    .await?;
    let mut buckets = Vec::new();
    for (date, start, end) in rows {
        if let Some(span) = clock.interval(start, end)? {
            buckets.push(LoadBucketDef {
                bucket_id: ExtKey(date.to_string()),
                start_at: span.start_at,
                end_at: span.end_at,
            });
        }
    }
    Ok(buckets)
}
