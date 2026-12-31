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
    check_at(pool, zone, from, to, from, expected).await
}

async fn check_at(
    pool: PgPool,
    zone: &str,
    from: &str,
    to: &str,
    snapshot: &str,
    expected: &[(&str, i64)],
) -> anyhow::Result<()> {
    let start: DateTime<Utc> = from.parse()?;
    let end: DateTime<Utc> = to.parse()?;
    let at = snapshot.parse::<DateTime<Utc>>()?;
    let expected_start: NaiveDate =
        sqlx::query_scalar(concat!("SELECT ", wamn_mrp::planning_date_sql!("$1", "$2")))
            .bind(start)
            .bind(zone)
            .fetch_one(&pool)
            .await?;
    let today: NaiveDate =
        sqlx::query_scalar(concat!("SELECT ", wamn_mrp::planning_date_sql!("$1", "$2")))
            .bind(at)
            .bind(zone)
            .fetch_one(&pool)
            .await?;
    // Supply one placed slot and its booking to the production query.
    let rows: Vec<(Uuid, Uuid, NaiveDate, NaiveDate, NaiveDate, i64)> = sqlx::query_as(concat!(
        "WITH placed AS (
            SELECT $3::uuid AS slot, $3 AS id, $3 AS operation, $3 AS work_center_id,
                   1 AS line_number, true AS complete, NULL::timestamptz AS real_start,
                   1::numeric AS share, $5::timestamptz AS scheduled_start_at, $6::timestamptz AS scheduled_end_at
         ), spans AS (
            SELECT slot, tstzrange(scheduled_start_at, scheduled_end_at) AS span FROM placed
         ), stations AS (
            SELECT $3 AS resource_id, $3 AS work_center_id, 1 AS station, true AS available WHERE false
         ), intervals AS (
            SELECT 1 AS station, span FROM spans WHERE false
         )",
        include_str!("../src/extract/booking_dates.sql"),
        include_str!("../src/extract/day_starts.sql"),
        include_str!("../src/extract/published.sql"),
        " ORDER BY day"
    ))
    .bind(zone).bind(at).bind(Uuid::nil()).bind(today).bind(start).bind(end)
    .fetch_all(&pool).await?;
    for row in &rows {
        assert_eq!(row.2, expected_start);
        assert!(
            row.2 <= row.3 && row.4 <= row.3,
            "start {} finish {} load {}",
            row.2,
            row.3,
            row.4
        );
    }
    let days: Vec<_> = rows.iter().map(|r| (r.4.to_string(), r.5)).collect();
    assert_eq!(
        days.iter().map(|r| r.1).sum::<i64>(),
        (end - start).num_seconds()
    );
    assert_eq!(
        days,
        expected
            .iter()
            .map(|&(date, minutes)| (date.to_owned(), minutes * 60))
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
        &[("2024-11-03", 180)],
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
        &[("2024-11-02", 60), ("2024-11-03", 180)],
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
        &[("2024-09-07", 60), ("2024-09-08", 120)],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn backward_date(pool: PgPool) -> anyhow::Result<()> {
    // Casey first reaches March 5 at 13:00 UTC. All 60 minutes follow that boundary.
    check(
        pool,
        "Antarctica/Casey",
        "2010-03-04T14:30:00Z",
        "2010-03-04T15:30:00Z",
        &[("2010-03-05", 60)],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn repeated_previous_hour(pool: PgPool) -> anyhow::Result<()> {
    // 12:00 to 13:00 gives 60 minutes. 13:00 to 17:00 gives 240 minutes.
    check(
        pool,
        "Antarctica/Casey",
        "2010-03-04T12:00:00Z",
        "2010-03-04T17:00:00Z",
        &[("2010-03-04", 60), ("2010-03-05", 240)],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn gap_across_midnight(pool: PgPool) -> anyhow::Result<()> {
    // Toronto jumps at 04:30 UTC. The two hours split into 30 and 90 minutes.
    check(
        pool,
        "America/Toronto",
        "1919-03-31T04:00:00Z",
        "1919-03-31T06:00:00Z",
        &[("1919-03-30", 30), ("1919-03-31", 90)],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn casey_snapshot_after_rollback(pool: PgPool) -> anyhow::Result<()> {
    // March 5 began at 13:00 UTC. The 60 minutes of open work move to that date.
    check_at(
        pool,
        "Antarctica/Casey",
        "2010-03-04T11:00:00Z",
        "2010-03-04T12:00:00Z",
        "2010-03-04T15:30:00Z",
        &[("2010-03-05", 60)],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn casey_finish(pool: PgPool) -> anyhow::Result<()> {
    // March 5 started at 13:00 UTC. The next 90 booked minutes finish on March 5.
    check_at(
        pool,
        "Antarctica/Casey",
        "2010-03-04T14:00:00Z",
        "2010-03-04T15:30:00Z",
        "2010-03-04T12:00:00Z",
        &[("2010-03-05", 90)],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn casey_start(pool: PgPool) -> anyhow::Result<()> {
    // Both endpoints of these 15 minutes display March 4 after March 5 began.
    check_at(
        pool,
        "Antarctica/Casey",
        "2010-03-04T15:15:00Z",
        "2010-03-04T15:30:00Z",
        "2010-03-04T12:00:00Z",
        &[("2010-03-05", 15)],
    )
    .await
}
