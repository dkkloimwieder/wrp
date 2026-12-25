mod common;

use chrono::TimeDelta;
use common::{Fixture, SchedFixture, at, snapshot_at};
use sched_core::{SchedTime, TimeInterval};
use sqlx::PgPool;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn interval(start: i64, end: i64) -> TimeInterval {
    TimeInterval {
        start_at: SchedTime(start),
        end_at: SchedTime(end),
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn night_shifts_follow_wall_time_or_elapsed_s(pool: PgPool) -> TestResult {
    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    let base = Fixture::new(pool).await?;
    let f = SchedFixture { base: &base };
    let wall = f.calendar("wall").await?;
    let fixed = f.calendar("fixed").await?;
    f.window(wall, 5, "22:00".parse()?, Some("06:00".parse()?), None)
        .await?;
    f.window(fixed, 5, "22:00".parse()?, None, Some(28_800))
        .await?;

    // Both horizons start at 22:00 on Saturday in Chicago.
    for (start, hours) in [("2026-03-08T04:00:00Z", 7), ("2026-11-01T03:00:00Z", 9)] {
        let start = start.parse()?;
        let calendars = f
            .snapshot(start, start + TimeDelta::hours(10))
            .await?
            .calendars;
        assert_eq!(calendars.len(), 2);
        assert_eq!(calendars[0].calendar_id.0, wall.to_string());
        assert_eq!(calendars[0].intervals, [interval(0, hours * 3600)]);
        assert_eq!(calendars[1].calendar_id.0, fixed.to_string());
        assert_eq!(calendars[1].intervals, [interval(0, 8 * 3600)]);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn gap_and_repeated_hour_use_postgres_local_times(pool: PgPool) -> TestResult {
    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    let base = Fixture::new(pool).await?;
    let f = SchedFixture { base: &base };
    let id = f.calendar("sunday").await?;
    f.window(id, 6, "02:45".parse()?, Some("03:15".parse()?), None)
        .await?;
    f.window(id, 6, "01:30".parse()?, Some("02:30".parse()?), None)
        .await?;

    // In spring 02:45 resolves to 03:45, after the wall-clock end.
    let spring = f
        .snapshot(
            "2026-03-08T06:00:00Z".parse()?,
            "2026-03-08T10:00:00Z".parse()?,
        )
        .await?;
    assert_eq!(spring.calendars.len(), 1);
    assert_eq!(spring.calendars[0].intervals, [interval(5400, 9000)]);
    // In fall 01:30 resolves to the second occurrence, 2.5 hours after midnight.
    let fall = f
        .snapshot(
            "2026-11-01T05:00:00Z".parse()?,
            "2026-11-01T09:00:00Z".parse()?,
        )
        .await?;
    assert_eq!(
        fall.calendars[0].intervals,
        [interval(9000, 12600), interval(13500, 14400)]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn prior_shifts_are_cut_at_both_horizon_edges(pool: PgPool) -> TestResult {
    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    let base = Fixture::new(pool).await?;
    let f = SchedFixture { base: &base };
    let id = f.calendar("late").await?;
    // Saturday's 24 elapsed hours reach Monday 00:30 after the short Sunday.
    f.window(id, 5, "23:30".parse()?, None, Some(86_400))
        .await?;
    f.window(id, 6, "23:45".parse()?, Some("00:15".parse()?), None)
        .await?;
    f.window(id, 0, "01:00".parse()?, Some("01:00".parse()?), None)
        .await?;
    let data = f
        .snapshot(
            "2026-03-09T05:00:00Z".parse()?,
            "2026-03-09T07:00:00Z".parse()?,
        )
        .await?;
    assert_eq!(data.calendars.len(), 1);
    assert_eq!(
        data.calendars[0].intervals,
        [interval(0, 1800), interval(3600, 7200)]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn downtime_wins_and_fractional_gaps_coalesce(pool: PgPool) -> TestResult {
    let base = Fixture::new(pool).await?;
    let f = SchedFixture { base: &base };
    let id = f.calendar("day").await?;
    let empty = f.calendar("closed").await?;
    let inactive = f.calendar("inactive").await?;
    sqlx::query("UPDATE shift_calendar SET active = false WHERE id = $1")
        .bind(inactive)
        .execute(&base.pool)
        .await?;
    f.window(id, 0, "08:00".parse()?, Some("16:00".parse()?), None)
        .await?;
    let hour = |h| snapshot_at() + TimeDelta::hours(h);
    let fraction = |h, ms| hour(h) + TimeDelta::milliseconds(ms);
    f.exception(id, hour(14), hour(18), true).await?;
    f.exception(id, fraction(15, 900), fraction(17, 100), false)
        .await?;
    f.exception(id, fraction(10, 100), fraction(10, 800), false)
        .await?;
    f.exception(id, fraction(19, 100), fraction(19, 900), true)
        .await?;
    let calendars = f.snapshot(snapshot_at(), at(1)).await?.calendars;
    assert_eq!(calendars.len(), 2);
    assert_eq!(calendars[0].calendar_id.0, id.to_string());
    // The 10:00 gap and the 19:00 opening both vanish at whole seconds.
    assert_eq!(
        calendars[0].intervals,
        [
            interval(8 * 3600, 15 * 3600),
            interval(17 * 3600, 18 * 3600)
        ]
    );
    assert_eq!(calendars[1].calendar_id.0, empty.to_string());
    assert!(calendars[1].intervals.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_normal_week_has_no_exceptions_and_no_clock_change(pool: PgPool) -> TestResult {
    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    let base = Fixture::new(pool).await?;
    let f = SchedFixture { base: &base };
    let two_shifts = f.calendar("two shifts").await?;
    let overlap = f.calendar("overlap").await?;
    let night = f.calendar("night").await?;
    let always = f.calendar("always").await?;
    let fraction = f.calendar("fraction").await?;
    f.calendar("closed").await?;
    let shifts = [
        (two_shifts, 0..5, "06:00", "14:00"),
        (two_shifts, 0..5, "14:00", "22:00"),
        (overlap, 0..1, "06:00", "14:00"),
        (overlap, 0..1, "10:00", "18:00"),
        (night, 6..7, "22:00", "06:00"),
        (always, 0..7, "03:00", "03:00"),
        (fraction, 2..3, "08:00:00.5", "16:00"),
    ];
    for (calendar, weekdays, start, end) in shifts {
        for weekday in weekdays {
            f.window(calendar, weekday, start.parse()?, Some(end.parse()?), None)
                .await?;
        }
    }
    let expected = [288_000, 43_200, 28_800, 604_800, 28_799, 0];
    // A usual week, 30 days later, and both clock changes.
    let days = [
        "2026-02-02T06:00:00Z",
        "2026-03-04T06:00:00Z",
        "2026-03-07T06:00:00Z",
        "2026-10-31T05:00:00Z",
    ];
    for (exceptions, start) in [false, true].into_iter().flat_map(|e| days.map(|d| (e, d))) {
        let start = start.parse()?;
        if exceptions {
            f.exception(two_shifts, start, start + TimeDelta::days(1), false)
                .await?;
            f.exception(night, start, start + TimeDelta::days(1), true)
                .await?;
        }
        let calendars = f
            .snapshot(start, start + TimeDelta::days(3))
            .await?
            .calendars;
        // Calendar IDs follow the order of their creation.
        let weeks: Vec<_> = calendars.iter().map(|c| c.weekly_open_s).collect();
        assert_eq!(
            weeks, expected,
            "from {start} with exceptions: {exceptions}"
        );
    }
    Ok(())
}
