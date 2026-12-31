mod common;

use common::{Fixture, SchedFixture, at, snapshot_at};
use mrp_core::{Calendar, CalendarDef, fixture::day};
use sched_core::{
    Direction, EdgeLag, MaterialConstraintMode, ResourceSelector, RunDuration, SchedTime,
    SiteDayTable,
    fixture::{SnapshotBuilder, op_key, operation},
    schedule,
};
use sqlx::PgPool;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn lagged_start(table: &SiteDayTable, finish: i64, days: u32) -> TestResult<Option<SchedTime>> {
    let mut b = SnapshotBuilder::default();
    let end = 16 * 86_400;
    b.config(Direction::Forward, MaterialConstraintMode::Off, end);
    let cal = b.calendar("always", &[(0, end)]);
    let machine = ResourceSelector::Specific(b.resource("machine", &cal));
    let op = |seconds| operation("op", 1, machine.clone(), RunDuration::FixedSeconds(seconds));
    let supply = b.order("supply", end, [op(u64::try_from(finish)?)]);
    let demand = b.order("demand", end, [op(1)]);
    let successor = op_key(&demand, "op");
    b.edge(
        op_key(&supply, "op"),
        successor.clone(),
        EdgeLag::WorkingDays {
            site_day_table_id: table.id.clone(),
            days,
        },
    );
    let mut snapshot = b.build();
    snapshot.site_day_tables.push(table.clone());
    let result = schedule(&snapshot)?;
    let row = result
        .operations
        .iter()
        .find(|r| r.op_key == successor)
        .ok_or("missing demand operation")?;
    Ok(row.scheduled_start_at)
}

#[sqlx::test(migrations = "../../migrations")]
async fn working_day_lags_match_mrp_over_weekend_and_holiday(pool: PgPool) -> TestResult {
    let base = Fixture::new(pool).await?;
    let f = SchedFixture { base: &base };
    sqlx::query("UPDATE calendar SET workday_mask = 31 WHERE id = $1")
        .bind(base.site.calendar)
        .execute(&base.pool)
        .await?;
    sqlx::query("INSERT INTO calendar_exception (calendar_id, exception_date, working_day) VALUES ($1, $2, false)")
        .bind(base.site.calendar).bind(day(7)).execute(&base.pool).await?;
    let def = CalendarDef {
        id: mrp_core::ExtKey(base.site.calendar.to_string()),
        workday_mask: 31,
        exceptions: [(day(7), false)].into(),
    };
    let mrp = Calendar::new(&def);
    for cutoff in [0, 13 * 3600] {
        if cutoff != 0 {
            f.site_policy("13:00".parse()?).await?;
        }
        let tables = f.snapshot(snapshot_at(), at(16)).await?.site_day_tables;
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].id.0, base.site.id.to_string());
        // Day 4 is Friday. Monday is closed, so Tuesday is the next working day.
        for (start, targets) in [
            (4, [4, 8, 9, 14]),
            (5, [8, 8, 9, 14]),
            (7, [8, 8, 9, 14]),
            (8, [8, 9, 10, 15]),
        ] {
            let noon = i64::from(start) * 86_400 + 12 * 3600;
            for (days, target) in [0, 1, 2, 5].into_iter().zip(targets) {
                assert_eq!(mrp.add_working_days(day(start), days)?, day(target));
                let expected = (i64::from(target) * 86_400 + cutoff).max(noon);
                assert_eq!(
                    lagged_start(&tables[0], noon, days)?,
                    Some(SchedTime(expected)),
                    "start {start}, days {days}, cutoff {cutoff}"
                );
            }
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn dst_days_keep_local_midnights_and_buckets_clip_both_ends(pool: PgPool) -> TestResult {
    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    let base = Fixture::new(pool).await?;
    let f = SchedFixture { base: &base };
    f.site_policy("02:30".parse()?).await?;
    // Each horizon runs from Saturday 23:00 to Monday 02:00.
    for (start, end, labels, hours, cutoff) in [
        (
            "2026-03-08T05:00:00Z",
            "2026-03-09T07:00:00Z",
            ["2026-03-07", "2026-03-08", "2026-03-09"],
            23,
            9000,
        ),
        (
            "2026-11-01T04:00:00Z",
            "2026-11-02T08:00:00Z",
            ["2026-10-31", "2026-11-01", "2026-11-02"],
            25,
            12600,
        ),
    ] {
        let data = f.snapshot(start.parse()?, end.parse()?).await?;
        let buckets = data.load_buckets;
        assert_eq!(buckets.len(), 3);
        let monday = (1 + hours) * 3600;
        for (i, (a, b)) in [(0, 3600), (3600, monday), (monday, monday + 7200)]
            .into_iter()
            .enumerate()
        {
            assert_eq!(buckets[i].bucket_id.0, labels[i]);
            assert_eq!(
                (buckets[i].start_at, buckets[i].end_at),
                (SchedTime(a), SchedTime(b))
            );
        }
        let days = &data.site_day_tables[0].working_days;
        assert_eq!(days.len(), 3);
        assert_eq!(days[0].day_start_at, SchedTime(-23 * 3600));
        assert_eq!(days[1].day_start_at, SchedTime(3600));
        assert_eq!(days[1].day_end_at, SchedTime(monday));
        // Spring 02:30 resolves to 03:30, 2.5 elapsed hours after midnight.
        assert_eq!(days[1].cutoff_at, SchedTime(3600 + cutoff));
        assert_eq!(days[2].day_end_at, SchedTime(monday + 86_400));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn active_sites_keep_empty_tables_and_the_horizon_date(pool: PgPool) -> TestResult {
    let base = Fixture::new(pool).await?;
    let f = SchedFixture { base: &base };
    let closed = base.site("sundays", base.site.subsidiary, 64).await?;
    let inactive = base.site("inactive", base.site.subsidiary, 127).await?;
    sqlx::query("UPDATE calendar SET active = false WHERE id = $1")
        .bind(inactive.calendar)
        .execute(&base.pool)
        .await?;
    sqlx::query("INSERT INTO sched_site_policy (site_location_id, receiving_cutoff_time) VALUES ($1, '24:00')")
        .bind(base.site.id).execute(&base.pool).await?;
    let data = f.snapshot(snapshot_at(), at(1)).await?;
    let tables = data.site_day_tables;
    assert_eq!(tables.len(), 2);
    assert_eq!(tables[0].id.0, base.site.id.to_string());
    assert_eq!(tables[1].id.0, closed.id.to_string());
    assert!(tables[1].working_days.is_empty());
    // Tuesday midnight belongs to the table but adds no load bucket.
    assert_eq!(tables[0].working_days.len(), 2);
    assert_eq!(tables[0].working_days[1].cutoff_at, SchedTime(172_800));
    assert_eq!(data.load_buckets.len(), 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn buckets_across_a_date_change(pool: PgPool) -> TestResult {
    let base = Fixture::new(pool.clone()).await?;
    let f = SchedFixture { base: &base };
    for (zone, start, end, seconds) in [
        (
            "Antarctica/Casey",
            "2010-03-04T12:00:00Z",
            "2010-03-04T17:00:00Z",
            vec![3600, 14400],
        ),
        (
            "Antarctica/Casey",
            "2010-03-04T14:30:00Z",
            "2010-03-04T15:30:00Z",
            vec![3600],
        ),
        (
            "America/Toronto",
            "1919-03-31T04:00:00Z",
            "1919-03-31T06:00:00Z",
            vec![1800, 5400],
        ),
    ] {
        wamn_mrp::set_planning_timezone(&pool, zone).await?;
        let data = f.snapshot(start.parse()?, end.parse()?).await?;
        assert_eq!(
            data.load_buckets
                .iter()
                .map(|b| b.end_at.0 - b.start_at.0)
                .collect::<Vec<_>>(),
            seconds
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cutoff_at_24_is_the_first_midnight(pool: PgPool) -> TestResult {
    let base = Fixture::new(pool.clone()).await?;
    wamn_mrp::set_planning_timezone(&pool, "Atlantic/Azores").await?;
    sqlx::query("INSERT INTO sched_site_policy (site_location_id, receiving_cutoff_time) VALUES ($1, '24:00')")
        .bind(base.site.id).execute(&pool).await?;
    let schedule = wamn_sched::static_on(
        &mut *pool.acquire().await?,
        "2026-10-24T00:00:00Z".parse()?,
        "2026-10-26T02:00:00Z".parse()?,
        &[],
    )
    .await?;
    // Saturday ends after 24 hours, before Sunday repeats midnight.
    assert_eq!(
        schedule
            .receiving_cutoffs
            .values()
            .next()
            .ok_or("missing cutoff")?[0],
        SchedTime(86400)
    );
    Ok(())
}
