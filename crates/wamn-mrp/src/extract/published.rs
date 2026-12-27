//! Open work in the published schedule.

use super::{ExtractOptions, key};
use crate::Error;
use chrono::NaiveDate;
use mrp_core::ExtKey;
use sqlx::PgConnection;
use std::collections::BTreeMap;
use uuid::Uuid;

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
    let rows = sqlx::query_as::<
        _,
        (
            Uuid,
            Uuid,
            NaiveDate,
            NaiveDate,
            Option<NaiveDate>,
            Option<i64>,
        ),
    >(concat!(
        include_str!("capacity_steps.sql"),
        include_str!("operation_progress.sql"),
        include_str!("published.sql")
    ))
    .bind(timezone)
    .bind(options.snapshot_at)
    .bind(run)
    .fetch_all(db)
    .await?;
    for (id, operation, start, finish, day, seconds) in rows {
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
