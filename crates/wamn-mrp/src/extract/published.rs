//! Open work in the published schedule.

use super::{ExtractOptions, key};
use crate::Error;
use chrono::{DateTime, NaiveDate, Utc};

use mrp_core::ExtKey;
use sqlx::PgConnection;
use std::collections::BTreeMap;
use uuid::Uuid;

/// A published operation of an open job.
#[derive(Debug)]
pub struct PublishedOperation {
    /// Local date of the published start.
    pub start_date: NaiveDate,
    /// Start of the slot.
    pub start: DateTime<Utc>,
    /// End of the slot.
    pub end: DateTime<Utc>,
    /// Remaining seconds by local date.
    pub days: BTreeMap<NaiveDate, i64>,
}

/// Operations by order and line number.
pub type PublishedWork = BTreeMap<ExtKey, BTreeMap<i32, PublishedOperation>>;

pub(super) type Schedule = BTreeMap<ExtKey, Place>;

pub(super) struct Place {
    pub start: NaiveDate,
    pub finish: NaiveDate,
    pub operations: BTreeMap<Uuid, BTreeMap<NaiveDate, i64>>,
}

pub(super) async fn load(
    db: &mut PgConnection,
    options: &ExtractOptions,
    timezone: &str,
    snapshot_date: NaiveDate,
    progress: &crate::progress::Progress,
    mut work: Option<&mut PublishedWork>,
) -> Result<Schedule, Error> {
    let mut schedule = Schedule::new();
    if options.rows.sales.is_some() {
        return Ok(schedule);
    }
    // Uploaded orders use a temporary work_order table.
    let run: Option<Uuid> = sqlx::query_scalar(
        "SELECT authoritative_run_id FROM sched_planning_control
        WHERE singleton_key AND to_regclass('pg_temp.work_order') IS NULL",
    )
    .fetch_optional(&mut *db)
    .await?
    .flatten();
    let Some(run) = run else { return Ok(schedule) };
    let (ids, inputs, open, bad) = progress.columns();
    let rows = sqlx::query_as::<
        _,
        (
            Uuid,
            Uuid,
            NaiveDate,
            NaiveDate,
            Option<NaiveDate>,
            Option<i64>,
            i32,
            DateTime<Utc>,
            DateTime<Utc>,
        ),
    >(concat!(
        include_str!("capacity_steps.sql"),
        ", progress AS (SELECT * FROM unnest($5::uuid[],$6::numeric[],$7::numeric[],$8::bool[]) AS p(work_operation_id,target_base,remaining,bad_unit))",
        include_str!("published_slots.sql"),
        include_str!("capacity_stations.sql"),
        include_str!("shift_dates.sql"),
        include_str!("day_starts.sql"),
        include_str!("shift_intervals.sql"),
        include_str!("booking_dates.sql"),
        include_str!("day_starts.sql"),
        include_str!("published.sql")
    ))
    .bind(timezone)
    .bind(options.snapshot_at)
    .bind(run)
    .bind(snapshot_date).bind(ids).bind(inputs).bind(open).bind(bad)
    .fetch_all(db)
    .await?;
    for (id, operation, start, finish, day, seconds, line, from, to) in rows {
        if let Some(work) = work.as_deref_mut() {
            let slot = work
                .entry(key(id))
                .or_default()
                .entry(line)
                .or_insert_with(|| PublishedOperation {
                    start_date: start,
                    start: from,
                    end: to,
                    days: BTreeMap::new(),
                });
            if let Some((day, seconds)) = day.zip(seconds)
                && seconds > 0
            {
                slot.days.insert(day, seconds);
            }
        }
        let place = schedule.entry(key(id)).or_insert_with(|| Place {
            start,
            finish,
            operations: BTreeMap::new(),
        });
        place.start = place.start.min(start);
        place.finish = place.finish.max(finish);
        let days = place.operations.entry(operation).or_default();
        if let Some((day, seconds)) = day.zip(seconds)
            && seconds > 0
        {
            days.insert(day, seconds);
        }
    }
    Ok(schedule)
}
