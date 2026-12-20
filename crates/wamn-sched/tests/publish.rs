mod common;

use std::time::Duration;

use common::{at, snapshot_at};
use sched_core::{CapacityMode, Direction, MaterialConstraintMode, PriorityPolicy};
use sqlx::PgPool;
use tokio::time::timeout;
use uuid::Uuid;
use wamn_sched::{ExtractOptions, PersistSummary, RunOptions, RunStatus, RunType, run};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn options(run_type: RunType) -> RunOptions {
    RunOptions {
        run_type,
        extract: ExtractOptions {
            snapshot_at: snapshot_at(),
            horizon_end_at: at(1),
            capacity_mode: CapacityMode::Finite,
            direction: Direction::Forward,
            material_mode: MaterialConstraintMode::Off,
            priority_policy: PriorityPolicy::PriorityDueDate,
            fail_fast: false,
            respect_frozen_time_fence: true,
            mrp_run_id: None,
        },
    }
}

async fn control(pool: &PgPool) -> sqlx::Result<(Option<Uuid>, Option<Uuid>, i64, i64)> {
    sqlx::query_as(
        "SELECT authoritative_run_id, applied_run_id, published_admission_seq, next_admission_seq
         FROM sched_planning_control ORDER BY singleton_key",
    )
    .fetch_one(pool)
    .await
}

async fn status(pool: &PgPool, id: Uuid) -> sqlx::Result<String> {
    sqlx::query_scalar(
        "SELECT status FROM sched_run WHERE id = $1 AND completed_at IS NOT NULL
         AND error_message IS NULL AND lookahead_s IS NULL ORDER BY id",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulation_completes_without_publishing(pool: PgPool) -> TestResult {
    let mut opts = options(RunType::Simulation);
    opts.extract.capacity_mode = CapacityMode::Infinite;
    let outcome = run(&pool, &opts).await?;
    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(outcome.admission_seq, 0);
    assert_eq!(outcome.counts, PersistSummary::default());
    assert!(outcome.warnings.is_empty());
    assert_eq!(status(&pool, outcome.run_id).await?, "completed");
    assert_eq!(control(&pool).await?, (None, None, 0, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn publishing_preserves_applied_and_supersedes_only_published(pool: PgPool) -> TestResult {
    let opts = options(RunType::Authoritative);
    let first = run(&pool, &opts).await?;
    assert_eq!(first.status, RunStatus::Published);
    assert_eq!(first.admission_seq, 1);
    assert_eq!(status(&pool, first.run_id).await?, "published");
    assert_eq!(control(&pool).await?, (Some(first.run_id), None, 1, 1));

    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE sched_planning_control SET applied_run_id = $1")
        .bind(first.run_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE sched_run SET status = 'applied' WHERE id = $1")
        .bind(first.run_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let second = run(&pool, &opts).await?;
    assert_eq!(
        control(&pool).await?,
        (Some(second.run_id), Some(first.run_id), 2, 2)
    );
    assert_eq!(status(&pool, first.run_id).await?, "applied");
    assert_eq!(status(&pool, second.run_id).await?, "published");

    let third = run(&pool, &opts).await?;
    assert_eq!(
        control(&pool).await?,
        (Some(third.run_id), Some(first.run_id), 3, 3)
    );
    assert_eq!(status(&pool, first.run_id).await?, "applied");
    assert_eq!(status(&pool, second.run_id).await?, "superseded");
    assert_eq!(status(&pool, third.run_id).await?, "published");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn authoritative_run_never_locks_mrp_control(pool: PgPool) -> TestResult {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT singleton_key FROM mrp_planning_control ORDER BY singleton_key FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    let outcome = timeout(
        Duration::from_secs(3),
        run(&pool, &options(RunType::Authoritative)),
    )
    .await??;
    assert_eq!(outcome.status, RunStatus::Published);
    tx.rollback().await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn core_failure_is_returned_and_recorded_without_publication(pool: PgPool) -> TestResult {
    let mut opts = options(RunType::Authoritative);
    opts.extract.priority_policy = PriorityPolicy::SetupAwareDueDate { lookahead_s: 30 };
    let error = run(&pool, &opts)
        .await
        .err()
        .ok_or("accepted unsupported policy")?;
    assert!(error.is_scheduling_error());
    let message: String = sqlx::query_scalar(
        "SELECT error_message FROM sched_run
         WHERE status = 'failed' AND completed_at IS NOT NULL ORDER BY id",
    )
    .fetch_one(&pool)
    .await?;
    assert!(message.contains("unsupported feature: setup-aware selection"));
    assert_eq!(message, error.to_string());
    assert_eq!(control(&pool).await?, (None, None, 0, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn extraction_failure_records_the_bad_timezone(pool: PgPool) -> TestResult {
    sqlx::query("UPDATE mrp_planning_control SET planning_timezone = 'Bad/Zone'")
        .execute(&pool)
        .await?;
    let error = run(&pool, &options(RunType::Simulation))
        .await
        .err()
        .ok_or("accepted invalid timezone")?;
    assert!(error.is_invalid_timezone());
    let message: String = sqlx::query_scalar(
        "SELECT error_message FROM sched_run
         WHERE status = 'failed' AND completed_at IS NOT NULL ORDER BY id",
    )
    .fetch_one(&pool)
    .await?;
    assert!(message.contains("Bad/Zone"));
    assert_eq!(message, error.to_string());
    Ok(())
}
