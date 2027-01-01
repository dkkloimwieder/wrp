mod common;

use std::fs::File;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use common::{Fixture, snapshot_at};
use mrp_core::fixture::day;
use sqlx::PgPool;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_mrp::test_util::{RunHandle, admit, extract_for_run, fail, update_after_extract};
use wamn_mrp::{Error, ExtractOptions, RunOptions, RunType, extract, snapshot_file};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn options(run_type: RunType) -> RunOptions {
    RunOptions {
        extract: ExtractOptions::new(snapshot_at()),
        run_type,
        snapshot_uri: None,
    }
}

async fn counter(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT next_admission_seq FROM mrp_planning_control")
        .fetch_one(pool)
        .await
}

async fn admissions(pool: &PgPool) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar("SELECT admission_seq FROM mrp_run ORDER BY admission_seq")
        .fetch_all(pool)
        .await
}

// PostgreSQL may still be processing the disconnect after a handle is dropped.
async fn admit_after_abandonment(pool: &PgPool, opts: &RunOptions) -> Result<RunHandle, Error> {
    for _ in 0..50 {
        match admit(pool, opts).await {
            Err(e) if e.is_run_in_progress() => sleep(Duration::from_millis(20)).await,
            result => return result,
        }
    }
    admit(pool, opts).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_successful_authoritative_admissions_advance_the_counter(pool: PgPool) -> TestResult {
    let opts = options(RunType::Authoritative);
    let mut first = admit(&pool, &opts).await?;
    assert_eq!(first.admission_seq(), 1);
    assert!(
        admit(&pool, &opts)
            .await
            .is_err_and(|e| e.is_run_in_progress())
    );
    assert_eq!(counter(&pool).await?, 1);
    fail(&pool, &mut first, "finished first test run").await?;
    let second = admit(&pool, &opts).await?;
    assert_eq!(second.admission_seq(), 2);
    assert_eq!(counter(&pool).await?, 2);
    assert_eq!(admissions(&pool).await?, [1, 2]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn abandoned_run_is_recovered_without_failing_simulations(pool: PgPool) -> TestResult {
    let opts = options(RunType::Authoritative);
    let abandoned = admit(&pool, &opts).await?;
    let simulation = admit(&pool, &options(RunType::Simulation)).await?;
    let id = abandoned.run_id();
    drop(abandoned);

    let replacement = admit_after_abandonment(&pool, &opts).await?;
    assert_eq!(replacement.admission_seq(), 2);
    let failed: bool = sqlx::query_scalar(
        "SELECT status = 'failed' AND completed_at IS NOT NULL AND length(error_message) > 0
         FROM mrp_run WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert!(failed);
    let active: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM mrp_run WHERE status = 'running' ORDER BY admission_seq",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(active, [simulation.run_id(), replacement.run_id()]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn insert_error_rolls_back_recovery_and_counter(pool: PgPool) -> TestResult {
    let opts = options(RunType::Authoritative);
    let abandoned = admit(&pool, &opts).await?;
    let id = abandoned.run_id();
    drop(abandoned);

    sqlx::query("UPDATE system_setting SET timezone = 'No/Such_Zone'")
        .execute(&pool)
        .await?;
    assert!(
        admit_after_abandonment(&pool, &opts)
            .await
            .is_err_and(|e| e.is_invalid_timezone())
    );
    assert_eq!(counter(&pool).await?, 1);
    let status: String = sqlx::query_scalar("SELECT status FROM mrp_run WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(status, "running");
    wamn_mrp::set_planning_timezone(&pool, "UTC").await?;
    let replacement = admit_after_abandonment(&pool, &opts).await?;
    assert_eq!(replacement.admission_seq(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulations_run_in_parallel_even_with_the_control_row_locked(pool: PgPool) -> TestResult {
    let authoritative = admit(&pool, &options(RunType::Authoritative)).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT * FROM mrp_planning_control FOR UPDATE")
        .execute(&mut *tx)
        .await?;
    let mut calls = JoinSet::new();
    for _ in 0..2 {
        let pool = pool.clone();
        calls.spawn(async move { admit(&pool, &options(RunType::Simulation)).await });
    }
    while let Some(call) = timeout(Duration::from_secs(10), calls.join_next()).await? {
        assert_eq!(call??.admission_seq(), 0);
    }
    tx.rollback().await?;
    let running: Vec<(bool, i64)> = sqlx::query_as(
        "SELECT simulation, admission_seq FROM mrp_run WHERE status = 'running' ORDER BY admission_seq",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(running, [(true, 0), (true, 0), (false, 1)]);
    assert_eq!(counter(&pool).await?, authoritative.admission_seq());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_simulations_can_have_a_subsidiary_scope(pool: PgPool) -> TestResult {
    let fixture = Fixture::new(pool.clone()).await?;
    let mut opts = options(RunType::Authoritative);
    opts.extract.scope_subsidiary_id = Some(fixture.site.subsidiary);
    assert!(
        admit(&pool, &opts)
            .await
            .is_err_and(|e| e.is_invalid_run_scope())
    );
    assert!(admissions(&pool).await?.is_empty());
    assert_eq!(counter(&pool).await?, 0);

    opts.run_type = RunType::Simulation;
    let run = admit(&pool, &opts).await?;
    let scope: Uuid = sqlx::query_scalar("SELECT subsidiary_id FROM mrp_run WHERE id = $1")
        .bind(run.run_id())
        .fetch_one(&pool)
        .await?;
    assert_eq!(scope, fixture.site.subsidiary);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_runs_keep_the_original_error_and_reject_updates(pool: PgPool) -> TestResult {
    let opts = options(RunType::Authoritative);
    let mut run = admit(&pool, &opts).await?;
    let extracted = extract(&pool, &opts.extract).await?;
    fail(&pool, &mut run, "planning failed").await?;
    assert!(
        fail(&pool, &mut run, "second error")
            .await
            .is_err_and(|e| e.is_wrong_run_status())
    );
    assert!(
        update_after_extract(&pool, &run, &extracted)
            .await
            .is_err_and(|e| e.is_wrong_run_status())
    );
    let row: (String, String, bool) = sqlx::query_as(
        "SELECT status, error_message, completed_at >= started_at FROM mrp_run WHERE id = $1",
    )
    .bind(run.run_id())
    .fetch_one(&pool)
    .await?;
    assert_eq!(row, ("failed".into(), "planning failed".into(), true));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failure_replaces_every_nul_and_releases_the_lock(pool: PgPool) -> TestResult {
    let opts = options(RunType::Authoritative);
    let mut run = admit(&pool, &opts).await?;
    fail(&pool, &mut run, "bad\0input\0").await?;
    let row: (String, String) =
        sqlx::query_as("SELECT status, error_message FROM mrp_run WHERE id = $1")
            .bind(run.run_id())
            .fetch_one(&pool)
            .await?;
    assert_eq!(row, ("failed".into(), "bad\u{fffd}input\u{fffd}".into()));
    let next = admit(&pool, &opts).await?;
    assert_eq!(next.admission_seq(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn committed_failure_succeeds_even_if_the_lock_backend_is_gone(pool: PgPool) -> TestResult {
    let opts = options(RunType::Authoritative);
    let mut run = admit(&pool, &opts).await?;
    // Target only this test database's holder of the single-bigint WAMN-MRP lock.
    let pid: i32 = sqlx::query_scalar(
        "SELECT pid FROM pg_locks
         WHERE database = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND locktype = 'advisory' AND granted AND objsubid = 1
           AND ((classid::bigint << 32) | objid::bigint) = $1",
    )
    .bind(i64::from_be_bytes(*b"WAMN-MRP"))
    .fetch_one(&pool)
    .await?;
    let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(pid)
        .fetch_one(&pool)
        .await?;
    assert!(terminated);
    fail(&pool, &mut run, "planning error").await?;
    let status: String = sqlx::query_scalar("SELECT status FROM mrp_run WHERE id = $1")
        .bind(run.run_id())
        .fetch_one(&pool)
        .await?;
    assert_eq!(status, "failed");
    let next = admit(&pool, &opts).await?;
    assert_eq!(next.admission_seq(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_run_is_distinct_from_finished_run(pool: PgPool) -> TestResult {
    let opts = options(RunType::Simulation);
    let mut run = admit(&pool, &opts).await?;
    sqlx::query("DELETE FROM mrp_run WHERE id = $1")
        .bind(run.run_id())
        .execute(&pool)
        .await?;
    let extracted = extract(&pool, &opts.extract).await?;
    assert!(
        update_after_extract(&pool, &run, &extracted)
            .await
            .is_err_and(|e| e.is_unknown_run())
    );
    assert!(
        fail(&pool, &mut run, "missing")
            .await
            .is_err_and(|e| e.is_unknown_run())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn extraction_replaces_both_provisional_values_and_retains_the_snapshot(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    f.buy(f.item("pump").await?, 3).await?;
    sqlx::query("UPDATE mrp_planning_control SET last_firming_seq = 7")
        .execute(&pool)
        .await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("snapshot.json");
    let mut opts = options(RunType::Authoritative);
    opts.snapshot_uri = Some(format!("file://{}", path.display()));
    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    opts.extract.display_horizon_days = 10;
    opts.extract.forecast_scenario = "optimistic".into();
    let run = admit(&pool, &opts).await?;
    let initial: (i64, NaiveDate, DateTime<Utc>, i32, String, String) = sqlx::query_as(
        "SELECT base_firming_seq, calc_horizon_date, snapshot_at, display_horizon_days,
                forecast_scenario, engine_version FROM mrp_run WHERE id = $1",
    )
    .bind(run.run_id())
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        initial,
        (
            7,
            day(9),
            snapshot_at(),
            10,
            "optimistic".into(),
            env!("CARGO_PKG_VERSION").into()
        )
    );

    sqlx::query("UPDATE mrp_planning_control SET last_firming_seq = 4294967301")
        .execute(&pool)
        .await?;
    let data = extract_for_run(&pool, &run).await?;
    assert_eq!(data.base_firming_seq, 4_294_967_301);
    assert_eq!(data.snapshot.calc_horizon_date, day(12));
    assert_eq!(snapshot_file::read(File::open(path)?)?, data);
    let stored: (i64, NaiveDate, Option<String>) = sqlx::query_as(
        "SELECT base_firming_seq, calc_horizon_date, snapshot_uri FROM mrp_run WHERE id = $1",
    )
    .bind(run.run_id())
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored,
        (
            data.base_firming_seq,
            data.snapshot.calc_horizon_date,
            opts.snapshot_uri
        )
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn first_snapshot_is_final_even_when_it_matches_the_provisional_values(
    pool: PgPool,
) -> TestResult {
    let opts = options(RunType::Authoritative);
    let run = admit(&pool, &opts).await?;
    let first = extract(&pool, &opts.extract).await?;
    update_after_extract(&pool, &run, &first).await?;

    sqlx::query("UPDATE mrp_planning_control SET last_firming_seq = 1")
        .execute(&pool)
        .await?;
    let f = Fixture::new(pool.clone()).await?;
    f.buy(f.item("pump").await?, 3).await?;
    let later = extract(&pool, &opts.extract).await?;
    assert_ne!(first.base_firming_seq, later.base_firming_seq);
    assert_ne!(
        first.snapshot.calc_horizon_date,
        later.snapshot.calc_horizon_date
    );
    assert!(
        update_after_extract(&pool, &run, &later)
            .await
            .is_err_and(|e| e.is_snapshot_already_recorded())
    );
    let stored: (i64, NaiveDate, Option<String>) = sqlx::query_as(
        "SELECT base_firming_seq, calc_horizon_date, snapshot_uri FROM mrp_run WHERE id = $1",
    )
    .bind(run.run_id())
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored,
        (
            first.base_firming_seq,
            first.snapshot.calc_horizon_date,
            None
        )
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn finished_run_rejects_snapshot_before_opening_the_destination(pool: PgPool) -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("snapshot.json");
    let mut opts = options(RunType::Simulation);
    opts.snapshot_uri = Some(path.display().to_string());
    let mut run = admit(&pool, &opts).await?;
    fail(&pool, &mut run, "aborted").await?;
    assert!(
        extract_for_run(&pool, &run)
            .await
            .is_err_and(|e| e.is_wrong_run_status())
    );
    assert!(!path.try_exists()?);

    // A pre-existing file would cause an I/O error if the open came first.
    std::fs::write(&path, "original")?;
    assert!(
        extract_for_run(&pool, &run)
            .await
            .is_err_and(|e| e.is_wrong_run_status())
    );
    assert_eq!(std::fs::read_to_string(&path)?, "original");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejected_metadata_removes_only_the_new_snapshot(pool: PgPool) -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("snapshot.json");
    let mut opts = options(RunType::Simulation);
    opts.snapshot_uri = Some(path.display().to_string());
    let run = admit(&pool, &opts).await?;
    sqlx::query("ALTER TABLE mrp_run ADD CONSTRAINT reject_uri CHECK (snapshot_uri IS NULL)")
        .execute(&pool)
        .await?;
    assert!(
        extract_for_run(&pool, &run)
            .await
            .is_err_and(|e| e.is_database())
    );
    assert!(!path.try_exists()?);

    std::fs::write(&path, "original")?;
    assert!(
        extract_for_run(&pool, &run)
            .await
            .is_err_and(|e| e.is_snapshot_io())
    );
    assert_eq!(std::fs::read_to_string(&path)?, "original");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn uncertain_metadata_commit_keeps_the_new_snapshot(pool: PgPool) -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("snapshot.json");
    let mut opts = options(RunType::Simulation);
    opts.snapshot_uri = Some(path.display().to_string());
    let run = admit(&pool, &opts).await?;
    let expected = extract(&pool, &opts.extract).await?;

    // Disconnect only this transaction's backend during COMMIT, after the
    // metadata UPDATE has succeeded and before the client gets confirmation.
    sqlx::raw_sql(
        "CREATE FUNCTION disconnect_at_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_terminate_backend(pg_backend_pid());
             RETURN NEW;
         END;
         $$;
         CREATE CONSTRAINT TRIGGER disconnect_snapshot
         AFTER UPDATE OF snapshot_uri ON mrp_run DEFERRABLE INITIALLY DEFERRED
         FOR EACH ROW EXECUTE FUNCTION disconnect_at_commit();",
    )
    .execute(&pool)
    .await?;
    assert!(
        extract_for_run(&pool, &run)
            .await
            .is_err_and(|e| e.is_database())
    );
    assert!(
        extract_for_run(&pool, &run)
            .await
            .is_err_and(|e| e.is_snapshot_already_recorded())
    );
    assert!(path.try_exists()?, "uncertain commit lost the snapshot");
    assert_eq!(snapshot_file::read(File::open(path)?)?, expected);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn absent_or_unwritable_snapshot_leaves_uri_null(pool: PgPool) -> TestResult {
    let mut opts = options(RunType::Simulation);
    let run = admit(&pool, &opts).await?;
    extract_for_run(&pool, &run).await?;

    let dir = tempfile::tempdir()?;
    opts.snapshot_uri = Some(dir.path().display().to_string());
    let mut failed = admit(&pool, &opts).await?;
    assert!(
        extract_for_run(&pool, &failed)
            .await
            .is_err_and(|e| e.is_snapshot_io())
    );
    fail(&pool, &mut failed, "snapshot write failed").await?;
    let uris: Vec<Option<String>> = sqlx::query_scalar("SELECT snapshot_uri FROM mrp_run")
        .fetch_all(&pool)
        .await?;
    assert_eq!(uris, [None, None]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ten_contenders_have_one_winner_and_gapless_retries(pool: PgPool) -> TestResult {
    let mut calls = JoinSet::new();
    for _ in 0..10 {
        let pool = pool.clone();
        calls.spawn(async move { admit(&pool, &options(RunType::Authoritative)).await });
    }
    let mut winners = Vec::new();
    while let Some(call) = timeout(Duration::from_secs(10), calls.join_next()).await? {
        match call? {
            Ok(run) => winners.push(run),
            Err(e) => assert!(e.is_run_in_progress(), "{e}"),
        }
    }
    assert_eq!(winners.len(), 1);
    assert_eq!(admissions(&pool).await?, [1]);
    fail(&pool, &mut winners[0], "finished winner").await?;
    for seq in 2..=10 {
        let mut run = admit(&pool, &options(RunType::Authoritative)).await?;
        assert_eq!(run.admission_seq(), seq);
        fail(&pool, &mut run, "finished retry").await?;
    }
    assert_eq!(admissions(&pool).await?, (1..=10).collect::<Vec<_>>());
    assert_eq!(counter(&pool).await?, 10);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failure_before_extraction_keeps_the_admitted_sales_date(pool: PgPool) -> TestResult {
    sqlx::query("UPDATE system_setting SET sales_date='requested'")
        .execute(&pool)
        .await?;
    let mut run = admit(&pool, &options(RunType::Authoritative)).await?;
    sqlx::query("UPDATE system_setting SET sales_date='promised'")
        .execute(&pool)
        .await?;
    fail(&pool, &mut run, "before extraction").await?;
    let saved: String = sqlx::query_scalar("SELECT sales_date FROM mrp_run WHERE id=$1")
        .bind(run.run_id())
        .fetch_one(&pool)
        .await?;
    assert_eq!(saved, "requested");
    Ok(())
}
