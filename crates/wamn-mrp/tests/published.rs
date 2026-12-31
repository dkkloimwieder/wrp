//! Daily hours of a published operation with no progress.
use chrono::{DateTime, NaiveDate, Utc};
use sqlx::PgPool;
use uuid::Uuid;

async fn check(
    pool: PgPool,
    zone: &str,
    from: &str,
    to: &str,
    expected: &[(&str, i64)],
) -> anyhow::Result<()> {
    let start: DateTime<Utc> = from.parse()?;
    let end: DateTime<Utc> = to.parse()?;
    // Supply one placed slot and its booking to the production query.
    let rows: Vec<(Uuid, Uuid, NaiveDate, NaiveDate, NaiveDate, i64)> = sqlx::query_as(concat!(
        "WITH placed AS (
            SELECT $3::uuid AS slot, $3 AS id, $3 AS operation, $3 AS work_center_id,
                   1 AS line_number, true AS complete, NULL::timestamptz AS real_start,
                   1::numeric AS share, $4::timestamptz AS scheduled_start_at, $5::timestamptz AS scheduled_end_at
         ), spans AS (
            SELECT slot, tstzrange(scheduled_start_at, scheduled_end_at) AS span FROM placed
         ), stations AS (
            SELECT $3 AS resource_id, $3 AS work_center_id, 1 AS station, true AS available WHERE false
         ), intervals AS (
            SELECT 1 AS station, span FROM spans WHERE false
         )",
        include_str!("../src/extract/published.sql"),
        " ORDER BY day"
    ))
    .bind(zone).bind(start).bind(Uuid::nil()).bind(start).bind(end)
    .fetch_all(&pool).await?;
    let days: Vec<_> = rows.iter().map(|r| (r.4.to_string(), r.5)).collect();
    assert_eq!(
        days.iter().map(|r| r.1).sum::<i64>(),
        (end - start).num_seconds()
    );
    assert_eq!(
        days,
        expected
            .iter()
            .map(|&(date, hours)| (date.to_owned(), hours * 3600))
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn first_midnight(pool: PgPool) -> anyhow::Result<()> {
    // Havana repeats 00:00. Both midnight hours plus 01:00 to 02:00 give 3 hours.
    check(
        pool,
        "America/Havana",
        "2024-11-03T00:00:00-04:00",
        "2024-11-03T02:00:00-05:00",
        &[("2024-11-03", 3)],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn across_repeated_midnight(pool: PgPool) -> anyhow::Result<()> {
    // 23:00 to the first midnight gives Saturday 1 hour. Sunday has 2 + 1 = 3 hours.
    check(
        pool,
        "America/Havana",
        "2024-11-02T23:00:00-04:00",
        "2024-11-03T02:00:00-05:00",
        &[("2024-11-02", 1), ("2024-11-03", 3)],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn skipped_midnight(pool: PgPool) -> anyhow::Result<()> {
    // Santiago jumps from 23:59 to 01:00. One hour before the jump and 01:00 to 03:00 give 1 + 2 hours.
    check(
        pool,
        "America/Santiago",
        "2024-09-07T23:00:00-04:00",
        "2024-09-08T03:00:00-03:00",
        &[("2024-09-07", 1), ("2024-09-08", 2)],
    )
    .await
}
