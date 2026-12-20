mod common;

use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use common::{Fixture, SchedFixture, at};
use sched_core::CapacityMode;
use sqlx::PgPool;
use tokio::time::timeout;
use uuid::Uuid;
use wamn_sched::{RunOptions, RunType, SkipReason, apply_schedule, run};

async fn fixture(pool: &PgPool) -> Result<Fixture> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let calendar = s.calendar("shift").await?;
    s.exception(calendar, at(0), at(4), true).await?;
    s.resource("R", calendar, "work_center", Some(f.site.work_center))
        .await?;
    Ok(f)
}

fn options(f: &Fixture) -> RunOptions {
    RunOptions {
        extract: SchedFixture { base: f }.options(),
        run_type: RunType::Authoritative,
    }
}

async fn publish(f: &Fixture) -> Result<Uuid> {
    Ok(run(&f.pool, &options(f)).await?.run_id)
}

async fn route(f: &Fixture, second_qty: i32) -> Result<Uuid> {
    let order = f
        .work_order("route", f.item("part").await?, 1, 0, 2, 3)
        .await?;
    sqlx::query(
        "INSERT INTO work_order_operation
             (work_order_id, line_number, number, work_center_id, quantity, type_id, status_id,
              planned_start_at, planned_end_at)
         SELECT work_order_id, line, number || '-' || line, work_center_id, $1, type_id,
                CASE WHEN line = 20 THEN status_id ELSE
                    (SELECT id FROM work_order_operation_status WHERE code = 'closed') END,
                planned_start_at, planned_end_at
         FROM work_order_operation CROSS JOIN (VALUES (20), (30)) lines(line)
         WHERE id = $2",
    )
    .bind(second_qty)
    .bind(order.operation)
    .execute(&f.pool)
    .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&f.pool)
        .await?;
    Ok(order.id)
}

type Dates = (DateTime<Utc>, DateTime<Utc>);

async fn dates(pool: &PgPool, id: Uuid) -> sqlx::Result<Vec<Dates>> {
    sqlx::query_as(
        "SELECT planned_start_at, planned_end_at FROM (
            SELECT 0 AS line_number, planned_start_at, planned_end_at FROM work_order WHERE id = $1
            UNION ALL
            SELECT line_number, planned_start_at, planned_end_at FROM work_order_operation
            WHERE work_order_id = $1
         ) steps ORDER BY line_number",
    )
    .bind(id)
    .fetch_all(pool)
    .await
}

async fn control(pool: &PgPool) -> sqlx::Result<(Uuid, Option<Uuid>)> {
    sqlx::query_as("SELECT authoritative_run_id, applied_run_id FROM sched_planning_control")
        .fetch_one(pool)
        .await
}

async fn status(pool: &PgPool, id: Uuid) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT status FROM sched_run WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn applies_each_step_and_order_span_excluding_closed_steps(pool: PgPool) -> Result<()> {
    let f = fixture(&pool).await?;
    let id = route(&f, 2).await?;
    let run_id = publish(&f).await?;
    let summary = apply_schedule(&pool, run_id, true).await?;
    assert_eq!((summary.applied_orders, summary.applied_operations), (1, 2));
    assert!(summary.skipped.is_empty());
    let first_end_at = at(0) + TimeDelta::hours(1);
    let end_at = at(0) + TimeDelta::hours(3);
    assert_eq!(
        dates(&pool, id).await?,
        [
            (at(0), end_at),
            (at(0), first_end_at),
            (first_end_at, end_at),
            (at(2), at(3)),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn strict_rejects_all_changes_and_default_skips_only_changed_orders(
    pool: PgPool,
) -> Result<()> {
    let f = fixture(&pool).await?;
    let digest = route(&f, 1).await?;
    let item = f.item("extra").await?;
    let good = f.work_order("good", item, 1, 0, 2, 3).await?;
    let status_change = f.work_order("status", item, 1, 0, 2, 3).await?;
    let quantity = f.work_order("quantity", item, 1, 0, 2, 3).await?;
    let execution = f.work_order("execution", item, 1, 0, 2, 3).await?;
    let built = f.work_order("built", item, 1, 0, 2, 3).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    let ejected = f.work_order("ejected", item, 1, 0, 2, 3).await?;
    let run_id = publish(&f).await?;
    sqlx::raw_sql(
        "UPDATE work_order SET status_id = (SELECT id FROM work_order_status WHERE code = 'closed')
             WHERE number = 'test-status';
         UPDATE work_order SET quantity = 2 WHERE number IN ('test-quantity', 'test-ejected');
         UPDATE work_order SET built_quantity = 1 WHERE number = 'test-built';
         UPDATE work_order_operation SET setup_time = 1 WHERE line_number = 30;",
    )
    .execute(&pool)
    .await?;
    SchedFixture { base: &f }
        .execution(execution.operation, "started", at(0))
        .await?;
    let changed = [
        ("work:test-built", built.id),
        ("work:test-ejected", ejected.id),
        ("work:test-execution", execution.id),
        ("work:test-quantity", quantity.id),
        ("work:test-route", digest),
        ("work:test-status", status_change.id),
    ];
    let err = apply_schedule(&pool, run_id, true)
        .await
        .err()
        .context("strict accepted changes")?;
    assert!(err.is_changed_orders());
    for (key, _) in changed {
        assert!(err.to_string().contains(key), "{err}");
    }
    assert_eq!(status(&pool, run_id).await?, "published");
    assert_eq!(control(&pool).await?, (run_id, None));
    assert_eq!(dates(&pool, good.id).await?, [(at(2), at(3)); 2]);

    let summary = apply_schedule(&pool, run_id, false).await?;
    assert_eq!((summary.applied_orders, summary.applied_operations), (1, 1));
    assert_eq!(summary.skipped.len(), changed.len());
    for (skip, (key, id)) in summary.skipped.iter().zip(changed) {
        assert_eq!(
            (skip.durable_key.as_str(), skip.work_order_id, skip.reason),
            (key, id, SkipReason::Changed)
        );
        assert_eq!(
            dates(&pool, id).await?,
            vec![(at(2), at(3)); if id == digest { 4 } else { 2 }]
        );
    }
    assert_ne!(dates(&pool, good.id).await?, [(at(2), at(3)); 2]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_unscheduled_step_skips_the_entire_order_even_with_strict(pool: PgPool) -> Result<()> {
    let f = fixture(&pool).await?;
    let id = route(&f, 100).await?;
    for strict in [false, true] {
        let run_id = publish(&f).await?;
        let states: Vec<String> = sqlx::query_scalar(
            "SELECT status FROM sched_operation_schedule
             WHERE sched_run_id = $1 ORDER BY line_number",
        )
        .bind(run_id)
        .fetch_all(&pool)
        .await?;
        assert_eq!(states, ["scheduled", "unscheduled"]);
        let summary = apply_schedule(&pool, run_id, strict).await?;
        assert_eq!((summary.applied_orders, summary.applied_operations), (0, 0));
        assert_eq!(summary.skipped.len(), 1);
        assert_eq!(summary.skipped[0].reason, SkipReason::Unscheduled);
        assert_eq!(dates(&pool, id).await?, [(at(2), at(3)); 4]);
        assert_eq!(control(&pool).await?, (run_id, Some(run_id)));
        assert_eq!(status(&pool, run_id).await?, "applied");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ejected_order_and_operation_keep_their_planned_dates(pool: PgPool) -> Result<()> {
    let f = fixture(&pool).await?;
    let bad = f
        .work_order("bad", f.item("part").await?, 1, 0, 2, 3)
        .await?;
    let run_id = publish(&f).await?;
    let summary = apply_schedule(&pool, run_id, true).await?;
    assert_eq!(summary.skipped.len(), 1);
    assert_eq!(summary.skipped[0].work_order_id, bad.id);
    assert_eq!(summary.skipped[0].reason, SkipReason::Unscheduled);
    assert_eq!(dates(&pool, bad.id).await?, [(at(2), at(3)); 2]);
    Ok(())
}

async fn rejected(pool: &PgPool, id: Uuid) -> Result<wamn_sched::Error> {
    apply_schedule(pool, id, false)
        .await
        .err()
        .with_context(|| format!("unexpectedly applied run {id}"))
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_apply_replaces_the_previous_applied_run(pool: PgPool) -> Result<()> {
    let f = fixture(&pool).await?;
    let first = publish(&f).await?;
    apply_schedule(&pool, first, false).await?;
    let second = publish(&f).await?;
    let third = publish(&f).await?;
    assert_eq!(control(&pool).await?, (third, Some(first)));
    assert_eq!(status(&pool, first).await?, "applied");
    assert_eq!(status(&pool, second).await?, "superseded");
    let err = rejected(&pool, second).await?;
    assert!(err.is_wrong_run_status());
    assert!(err.to_string().contains("superseded"));

    apply_schedule(&pool, third, false).await?;
    assert_eq!(control(&pool).await?, (third, Some(third)));
    assert_eq!(status(&pool, first).await?, "superseded");
    assert_eq!(status(&pool, third).await?, "applied");
    let err = rejected(&pool, third).await?;
    assert!(err.is_wrong_run_status());
    assert!(err.to_string().contains("applied"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejects_unknown_simulation_infinite_and_non_authoritative_runs(
    pool: PgPool,
) -> Result<()> {
    let f = fixture(&pool).await?;
    assert!(rejected(&pool, Uuid::nil()).await?.is_unknown_run());
    let mut opts = options(&f);
    opts.run_type = RunType::Simulation;
    let simulation = run(&pool, &opts).await?.run_id;
    assert!(rejected(&pool, simulation).await?.is_wrong_run_type());
    opts.extract.capacity_mode = CapacityMode::Infinite;
    let infinite = run(&pool, &opts).await?.run_id;
    assert!(rejected(&pool, infinite).await?.is_invalid_run_mode());
    let published = publish(&f).await?;
    sqlx::query("UPDATE sched_planning_control SET authoritative_run_id = NULL")
        .execute(&pool)
        .await?;
    assert!(rejected(&pool, published).await?.is_wrong_run_type());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn concurrent_applies_have_one_winner(pool: PgPool) -> Result<()> {
    let f = fixture(&pool).await?;
    route(&f, 1).await?;
    let run_id = publish(&f).await?;
    let (a, b) = tokio::join!(
        apply_schedule(&pool, run_id, false),
        apply_schedule(&pool, run_id, false)
    );
    let ((Ok(summary), Err(err)) | (Err(err), Ok(summary))) = (a, b) else {
        anyhow::bail!("expected exactly one successful apply");
    };
    assert_eq!(summary.applied_operations, 2);
    assert!(err.is_wrong_run_status());
    assert_eq!(control(&pool).await?, (run_id, Some(run_id)));
    Ok(())
}

async fn advisory_orders(pool: &PgPool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT to_jsonb(p)::text FROM mrp_planned_order p
         UNION ALL SELECT to_jsonb(f)::text FROM mrp_firm_planned_order f ORDER BY 1",
    )
    .fetch_all(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn leaves_advisory_orders_unchanged_without_locking_mrp_control(pool: PgPool) -> Result<()> {
    let f = fixture(&pool).await?;
    let mut opts = options(&f);
    opts.extract.mrp_run_id = Some(SchedFixture { base: &f }.advisory_run().await?);
    sqlx::query("UPDATE bom_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    route(&f, 1).await?;
    let outcome = run(&pool, &opts).await?;
    assert_eq!(outcome.counts.orders, 3);
    let before = advisory_orders(&pool).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT singleton_key FROM mrp_planning_control FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    let summary = timeout(
        Duration::from_secs(3),
        apply_schedule(&pool, outcome.run_id, true),
    )
    .await??;
    tx.rollback().await?;
    assert_eq!((summary.applied_orders, summary.applied_operations), (1, 2));
    assert!(summary.skipped.is_empty());
    assert_eq!(advisory_orders(&pool).await?, before);
    Ok(())
}
