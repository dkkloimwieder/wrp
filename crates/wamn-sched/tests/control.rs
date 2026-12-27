mod common;

use std::time::Duration;

use chrono::TimeDelta;
use common::{at, snapshot_at};
use sched_core::{CapacityMode, Direction, MaterialConstraintMode, PriorityPolicy};
use sqlx::PgPool;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_sched::test_util::{admit, fail};
use wamn_sched::{ExtractOptions, RunOptions, RunType};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn options(run_type: RunType) -> RunOptions {
    RunOptions {
        run_type,
        extract: ExtractOptions {
            snapshot_at: snapshot_at() + TimeDelta::milliseconds(800),
            horizon_end_at: at(1) + TimeDelta::milliseconds(100),
            capacity_mode: CapacityMode::Finite,
            direction: Direction::Forward,
            material_mode: MaterialConstraintMode::On,
            supply_links: None,
            material_scope: wamn_sched::MaterialScope::Operation,
            max_days_early: 0,
            priority_policy: PriorityPolicy::DueDate,
            fail_fast: false,
            mrp_run_id: None,
        },
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn admission_records_options_and_failure_keeps_the_message(pool: PgPool) -> TestResult {
    sqlx::query("UPDATE system_setting SET timezone = 'America/Chicago'")
        .execute(&pool)
        .await?;
    let mut opts = options(RunType::Simulation);
    opts.extract.capacity_mode = CapacityMode::Infinite;
    opts.extract.direction = Direction::Backward;
    opts.extract.priority_policy = PriorityPolicy::SetupAwareDueDate { lookahead_s: 120 };
    let mut handle = admit(&pool, &opts).await?;
    assert_eq!(handle.admission_seq(), 0);
    let matches: bool = sqlx::query_scalar(
        "SELECT simulation AND admission_seq = 0 AND status = 'running'
            AND capacity_mode = 'infinite' AND direction = 'backward' AND material_mode = 'on'
            AND priority_policy = 'setup_aware_due_date' AND lookahead_s = 120
            AND snapshot_uri IS NULL AND mrp_run_id IS NULL
            AND planning_timezone = 'America/Chicago' AND engine_version = $2
            AND snapshot_at = $3 AND horizon_end_at = $4
            AND completed_at IS NULL AND error_message IS NULL
         FROM sched_run WHERE id = $1 ORDER BY id",
    )
    .bind(handle.run_id())
    .bind(env!("CARGO_PKG_VERSION"))
    .bind(snapshot_at())
    .bind(at(1))
    .fetch_one(&pool)
    .await?;
    assert!(matches);
    fail(&pool, &mut handle, "WO-1 exceeds horizon").await?;
    assert!(
        fail(&pool, &mut handle, "replacement")
            .await
            .is_err_and(|e| e.is_wrong_run_status())
    );
    let failed: bool = sqlx::query_scalar(
        "SELECT status = 'failed' AND completed_at IS NOT NULL
            AND error_message = 'WO-1 exceeds horizon'
         FROM sched_run WHERE id = $1 ORDER BY id",
    )
    .bind(handle.run_id())
    .fetch_one(&pool)
    .await?;
    assert!(failed);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_options_leave_no_run_or_admission_number(pool: PgPool) -> TestResult {
    let mut opts = options(RunType::Authoritative);
    opts.extract.capacity_mode = CapacityMode::Infinite;
    assert!(
        admit(&pool, &opts)
            .await
            .is_err_and(|e| e.is_invalid_run_mode())
    );
    opts.extract.capacity_mode = CapacityMode::Finite;
    opts.extract.priority_policy = PriorityPolicy::SetupAwareDueDate {
        lookahead_s: 2_147_483_648,
    };
    assert!(
        admit(&pool, &opts)
            .await
            .is_err_and(|e| e.to_string().contains("lookahead_s"))
    );
    opts.extract.priority_policy = PriorityPolicy::DueDate;
    for end in [at(-1), snapshot_at() + TimeDelta::milliseconds(999)] {
        opts.extract.horizon_end_at = end;
        assert!(
            admit(&pool, &opts)
                .await
                .is_err_and(|e| e.is_invalid_horizon())
        );
    }
    let state: (i64, i64) = sqlx::query_as(
        "SELECT next_admission_seq, (SELECT count(*) FROM sched_run)
         FROM sched_planning_control ORDER BY singleton_key",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(state, (0, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn next_authoritative_admission_recovers_only_the_lost_session(pool: PgPool) -> TestResult {
    let opts = options(RunType::Authoritative);
    let first = admit(&pool, &opts).await?;
    assert_eq!(first.admission_seq(), 1);
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(i64::from_be_bytes(*b"WAMNSCHD"))
        .fetch_one(&pool)
        .await?;
    assert!(!acquired);
    assert!(
        admit(&pool, &opts)
            .await
            .is_err_and(|e| e.is_run_in_progress())
    );
    let mut simulation = admit(&pool, &options(RunType::Simulation)).await?;
    let id = first.run_id();
    drop(first);
    // PostgreSQL may still be processing the disconnect.
    let mut next = timeout(Duration::from_secs(3), async {
        loop {
            match admit(&pool, &opts).await {
                Err(e) if e.is_run_in_progress() => sleep(Duration::from_millis(20)).await,
                result => break result,
            }
        }
    })
    .await??;
    assert_eq!(next.admission_seq(), 2);
    let failed: bool = sqlx::query_scalar(
        "SELECT status = 'failed' AND completed_at IS NOT NULL AND length(error_message) > 0
         FROM sched_run WHERE id = $1 ORDER BY id",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert!(failed);
    fail(&pool, &mut simulation, "simulation still running").await?;
    fail(&pool, &mut next, "done").await?;
    let third = admit(&pool, &opts).await?;
    assert_eq!(third.admission_seq(), 3);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn mrp_source_must_be_usable_for_the_run_type(pool: PgPool) -> TestResult {
    for (status, authoritative, simulation) in [
        ("running", false, false),
        ("failed", false, false),
        ("missing", false, false),
        ("completed", false, true),
        ("stale", false, true),
        ("superseded", false, true),
        ("published", true, true),
    ] {
        let id = Uuid::now_v7();
        if status != "missing" {
            sqlx::query(
                "INSERT INTO mrp_run
                 (id, status, simulation, admission_seq, base_firming_seq,
                  engine_version, snapshot_at, calc_horizon_date)
                 VALUES ($1, $2, $2 = 'completed', 0, 0, 'test', now(), current_date)",
            )
            .bind(id)
            .bind(status)
            .execute(&pool)
            .await?;
        }
        for (run_type, accepted) in [
            (RunType::Authoritative, authoritative),
            (RunType::Simulation, simulation),
        ] {
            let mut opts = options(run_type);
            opts.extract.mrp_run_id = Some(id);
            let result = admit(&pool, &opts).await;
            if accepted {
                let mut handle = result?;
                let source: Uuid = sqlx::query_scalar(
                    "SELECT mrp_run_id FROM sched_run WHERE id = $1 ORDER BY id",
                )
                .bind(handle.run_id())
                .fetch_one(&pool)
                .await?;
                assert_eq!(source, id);
                fail(&pool, &mut handle, "done").await?;
            } else {
                assert!(
                    result.is_err_and(
                        |e| e.is_unusable_mrp_run() && e.to_string().contains(&id.to_string())
                    ),
                    "{status} for {run_type:?}"
                );
            }
        }
    }
    let state: (i64, i64) = sqlx::query_as(
        "SELECT next_admission_seq, (SELECT count(*) FROM sched_run)
         FROM sched_planning_control ORDER BY singleton_key",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(state, (1, 5));
    Ok(())
}
