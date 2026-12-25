//! The priority rule latest_start with work orders of the database.
mod common;

use anyhow::{Context, Result};
use chrono::TimeDelta;
use common::{Fixture, SchedFixture, at};
use sched_core::{PriorityPolicy, schedule};
use sqlx::PgPool;

/// A station with two shifts of eight hours from Monday to Friday. A unit takes one hour.
async fn station(f: &Fixture) -> Result<()> {
    let s = SchedFixture { base: f };
    let calendar = s.calendar("two shifts").await?;
    for weekday in 0..5 {
        for (start, end) in [("06:00", "14:00"), ("14:00", "22:00")] {
            s.window(calendar, weekday, start.parse()?, Some(end.parse()?), None)
                .await?;
        }
    }
    s.resource("station", calendar, "work_center", Some(f.site.work_center))
        .await?;
    Ok(())
}

/// Adds work with one hour for each unit.
async fn job(f: &Fixture, label: &str, hours: i32, due_day: i32) -> Result<()> {
    let item = f.item(label).await?;
    let job = f.work_order(label, item, hours, 0, 0, due_day).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1 WHERE id = $1")
        .bind(job.operation)
        .execute(&f.pool)
        .await?;
    Ok(())
}

/// Keys of the orders in the sequence of their start, in a schedule of this day.
async fn sequence(f: &Fixture, day: i32, policy: PriorityPolicy) -> Result<Vec<String>> {
    let mut options = SchedFixture { base: f }.options();
    options.snapshot_at = at(day);
    options.horizon_end_at = at(day) + TimeDelta::days(180);
    options.priority_policy = policy;
    let snapshot = wamn_sched::extract(&f.pool, &options).await?.snapshot;
    let result = schedule(&snapshot)?;
    let mut starts = Vec::new();
    for op in &result.operations {
        let mut orders = snapshot.orders.iter();
        let order = orders.find(|o| o.order_ref == op.op_key.order_ref);
        let start = op.scheduled_start_at.context("each job has a place")?;
        starts.push((start, order.context("each operation has an order")?));
    }
    starts.sort_by_key(|(start, _)| *start);
    Ok(starts
        .into_iter()
        .map(|(_, order)| order.durable_key.clone())
        .collect())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_11_the_first_job_stays_first_29_days_later(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool).await?;
    station(&f).await?;
    job(&f, "A", 200, 40).await?;
    job(&f, "B", 20, 30).await?;
    let (a, b) = ("work:test-A".to_owned(), "work:test-B".to_owned());
    let long_first = [a.clone(), b.clone()];
    let short_first = [b, a];
    for (policy, first, last) in [
        (PriorityPolicy::LatestStart, &long_first, &long_first),
        (PriorityPolicy::CriticalRatio, &long_first, &short_first),
        (PriorityPolicy::DueDate, &short_first, &short_first),
    ] {
        assert_eq!(&sequence(&f, 0, policy).await?, first, "{policy:?}");
        assert_eq!(&sequence(&f, 29, policy).await?, last, "{policy:?}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_job_without_a_due_time_goes_after_a_dated_one(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool).await?;
    station(&f).await?;
    // With the end of the horizon as a due time, the latest start of U is day 40.
    job(&f, "U", 1600, 1).await?;
    job(&f, "B", 20, 45).await?;
    sqlx::query("UPDATE work_order SET required_completion_at = NULL WHERE number = 'test-U'")
        .execute(&f.pool)
        .await?;
    let mut options = SchedFixture { base: &f }.options();
    options.horizon_end_at = at(180);
    let snapshot = wamn_sched::extract(&f.pool, &options).await?.snapshot;
    let orders = snapshot.orders.iter();
    let mut flags: Vec<_> = orders
        .map(|o| (o.durable_key.as_str(), o.without_due_time))
        .collect();
    flags.sort_unstable();
    assert_eq!(flags, [("work:test-B", false), ("work:test-U", true)]);
    for day in [0, 4] {
        let picks = sequence(&f, day, PriorityPolicy::LatestStart).await?;
        assert_eq!(picks, ["work:test-B", "work:test-U"], "day {day}");
    }
    Ok(())
}
