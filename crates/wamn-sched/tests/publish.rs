mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{Fixture, SchedFixture, at, snapshot_at};
use sched_core::{CapacityMode, Direction, MaterialConstraintMode, PriorityPolicy};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tokio::sync::Barrier;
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
            supply_links: None,
            material_scope: wamn_sched::MaterialScope::Operation,
            max_days_early: 0,
            priority_policy: PriorityPolicy::PriorityDueDate,
            fail_fast: false,
            mrp_run_id: None,
        },
    }
}

async fn control(pool: &PgPool) -> sqlx::Result<(Option<Uuid>, i64, i64)> {
    sqlx::query_as(
        "SELECT authoritative_run_id, published_admission_seq, next_admission_seq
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

async fn advisory_source(pool: &PgPool) -> anyhow::Result<Uuid> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let source = s.advisory_run().await?;
    s.group("crew", Some(f.site.work_center)).await?;
    sqlx::query(
        "INSERT INTO sched_bom_operation_policy (bom_operation_id, fixed_run_s)
         SELECT id, 60 FROM bom_operation ORDER BY id",
    )
    .execute(pool)
    .await?;
    Ok(source)
}

async fn publish_and_firm_replacement(pool: &PgPool) -> TestResult {
    let replacement = wamn_mrp::run(
        pool,
        &wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new(snapshot_at()),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?;
    let work = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type = 'work' ORDER BY id",
    )
    .bind(replacement.run_id)
    .fetch_one(pool)
    .await?;
    wamn_mrp::firm_planned_order(pool, work).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn authoritative_extraction_rejects_mrp_superseded_after_admission(
    pool: PgPool,
) -> TestResult {
    let source = advisory_source(&pool).await?;
    let mut opts = options(RunType::Authoritative);
    opts.extract.mrp_run_id = Some(source);
    let previous = run(&pool, &opts).await?;

    // Admission detaches its session. Hold the next connection before extraction begins.
    let barrier = Arc::new(Barrier::new(2));
    let gate = barrier.clone();
    let connections = AtomicUsize::new(0);
    let scheduler = PgPoolOptions::new()
        .after_connect(move |_, _| {
            let extract = connections.fetch_add(1, Ordering::Relaxed) == 1;
            let gate = gate.clone();
            Box::pin(async move {
                if extract {
                    gate.wait().await;
                    gate.wait().await;
                }
                Ok(())
            })
        })
        .connect_lazy_with(pool.connect_options().as_ref().clone());
    let (outcome, replacement) = timeout(Duration::from_secs(15), async {
        tokio::join!(run(&scheduler, &opts), async {
            barrier.wait().await;
            let result = publish_and_firm_replacement(&pool).await;
            barrier.wait().await;
            result
        })
    })
    .await?;
    scheduler.close().await;
    replacement?;
    let error = outcome.err().ok_or("published from a superseded MRP run")?;
    assert!(error.is_unusable_mrp_run(), "{error}");
    assert!(error.to_string().contains(&source.to_string()));
    let message: String = sqlx::query_scalar(
        "SELECT error_message FROM sched_run WHERE admission_seq = 2 AND mrp_run_id = $1
         AND status = 'failed' AND completed_at IS NOT NULL ORDER BY id",
    )
    .bind(source)
    .fetch_one(&pool)
    .await?;
    assert_eq!(message, error.to_string());
    assert_eq!(control(&pool).await?, (Some(previous.run_id), 1, 2));
    assert_eq!(status(&pool, previous.run_id).await?, "published");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulation_extracts_from_a_superseded_mrp_run(pool: PgPool) -> TestResult {
    let source = advisory_source(&pool).await?;
    publish_and_firm_replacement(&pool).await?;
    let mut opts = options(RunType::Simulation);
    opts.extract.mrp_run_id = Some(source);
    let outcome = run(&pool, &opts).await?;
    assert_eq!(outcome.status, RunStatus::Completed);
    let origin: Uuid = sqlx::query_scalar(
        "SELECT p.mrp_run_id FROM sched_order o
         JOIN mrp_planned_order p ON p.id = o.planned_order_id
         JOIN mrp_run r ON r.id = p.mrp_run_id
         WHERE o.sched_run_id = $1 AND r.status = 'superseded' ORDER BY o.id",
    )
    .bind(outcome.run_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(origin, source);
    Ok(())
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
    assert_eq!(control(&pool).await?, (None, 0, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn publishing_supersedes_the_previous_run(pool: PgPool) -> TestResult {
    let opts = options(RunType::Authoritative);
    let first = run(&pool, &opts).await?;
    assert_eq!(first.status, RunStatus::Published);
    assert_eq!(first.admission_seq, 1);
    assert_eq!(status(&pool, first.run_id).await?, "published");
    assert_eq!(control(&pool).await?, (Some(first.run_id), 1, 1));

    let second = run(&pool, &opts).await?;
    assert_eq!(control(&pool).await?, (Some(second.run_id), 2, 2));
    assert_eq!(status(&pool, first.run_id).await?, "superseded");
    assert_eq!(status(&pool, second.run_id).await?, "published");

    let third = run(&pool, &opts).await?;
    assert_eq!(control(&pool).await?, (Some(third.run_id), 3, 3));
    assert_eq!(status(&pool, first.run_id).await?, "superseded");
    assert_eq!(status(&pool, second.run_id).await?, "superseded");
    assert_eq!(status(&pool, third.run_id).await?, "published");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn publication_waits_for_mrp_control(pool: PgPool) -> TestResult {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT singleton_key FROM mrp_planning_control ORDER BY singleton_key FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    let opts = options(RunType::Authoritative);
    let mut publication = std::pin::pin!(run(&pool, &opts));
    assert!(
        timeout(Duration::from_secs(1), &mut publication)
            .await
            .is_err()
    );
    tx.rollback().await?;
    let outcome = timeout(Duration::from_secs(3), publication).await??;
    assert_eq!(outcome.status, RunStatus::Published);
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
    assert_eq!(control(&pool).await?, (None, 0, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn extraction_failure_records_the_bad_timezone(pool: PgPool) -> TestResult {
    sqlx::query("UPDATE system_setting SET timezone = 'Bad/Zone'")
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
