//! Cancel and delete of runs from another process than the one of the run.

mod common;
#[path = "common/session.rs"]
mod session;

use std::future::pending;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use common::{Keys, TestResult, keys, new_run, result, result_rows};
use session::{TICK, admit_when_free, end_lock_session, wait_for_blocked_sessions};
use sim_core::result::SimulationResult;
use sqlx::PgPool;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_sim::test_util::execute_every;
use wamn_sim::{
    Counters, Error, ListOptions, MAX_DELETED_RUNS, Progress, RunHandle, RunRecord, RunSort,
    RunStatus, admit, cancel_run, delete_runs, fail_lost_runs, format_run, list_runs, read_record,
    read_run,
};

const DONE: Counters = Counters {
    trials: 1,
    replans: 11,
    skipped_replans: 0,
    only_schedules: 0,
    open_replans: None,
};

async fn started() -> Result<((), Vec<String>), String> {
    Ok(((), vec!["The source ends".to_owned()]))
}

/// Works until somebody stops the run, but not for ever.
fn work_until_stopped((): (), progress: &Progress) -> Result<SimulationResult, String> {
    progress.add_replan();
    let start = Instant::now();
    while !progress.is_stopped() {
        if start.elapsed() > Duration::from_secs(20) {
            return Err("nobody stopped the calculation".into());
        }
        std::thread::sleep(TICK);
    }
    // The plan that was in work when the stop came.
    progress.add_replan();
    Err("the run was stopped".into())
}

async fn wait_for_progress(pool: &PgPool, id: Uuid) -> anyhow::Result<()> {
    timeout(Duration::from_secs(10), async {
        while read_record(pool, id).await?.replans_done == 0 {
            sleep(TICK).await;
        }
        Ok(())
    })
    .await?
}

fn assert_canceled(record: &RunRecord) {
    assert_eq!(record.status, RunStatus::Canceled);
    assert!(record.completed_at.is_some());
    assert!(record.cancel_requested_at.is_some());
    assert_eq!(record.error_message, None);
}

/// Stores one run with results and returns its ID.
async fn completed(pool: &PgPool, keys: Keys) -> anyhow::Result<Uuid> {
    let mut run = admit_when_free(pool).await?;
    run.finish(&result(keys), DONE).await?;
    Ok(run.run_id())
}

async fn runs(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM sim_run")
        .fetch_one(pool)
        .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_cancel_stops_the_calculation_of_another_session(pool: PgPool) -> TestResult {
    let run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    let work = tokio::spawn(execute_every(TICK, run, |_| started(), work_until_stopped));
    wait_for_progress(&pool, id).await?;
    // The answer does not wait for the end, so its status can be either one.
    cancel_run(&pool, id).await?;
    let error = work.await?.expect_err("canceled run");
    assert!(error.is_run_canceled(), "{error}");
    let stored = read_run(&pool, id).await?;
    assert_canceled(&stored.record);
    // The progress stays, with the work until the stop.
    assert_eq!(stored.record.replans_done, 2);
    assert_eq!(
        stored.record.warnings,
        Some(vec!["The source ends".to_owned()])
    );
    assert_eq!(stored.results, None);
    assert_eq!(result_rows(&pool).await?, (0, 0));
    let text = format_run(&stored);
    assert!(text.contains("status canceled  trials 0 of 4  schedules 2 of 40"));
    // The lock is free.
    let _next = admit_when_free(&pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_cancel_does_not_wait_for_the_start_data(pool: PgPool) -> TestResult {
    let run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    let start = pending::<Result<((), Vec<String>), String>>();
    let work = tokio::spawn(execute_every(TICK, run, |_| start, work_until_stopped));
    cancel_run(&pool, id).await?;
    let end = timeout(Duration::from_secs(10), work).await??;
    assert!(end.is_err_and(|error| error.is_run_canceled()));
    let record = read_record(&pool, id).await?;
    assert_canceled(&record);
    assert_eq!(record.warnings, None);
    Ok(())
}

/// The last step of a thread. It sees the stop and then works until the test lets it end.
struct LastStep {
    stopped: oneshot::Sender<()>,
    end: mpsc::Receiver<()>,
}

impl LastStep {
    fn work(self, progress: &Progress) {
        let _ = work_until_stopped((), progress);
        let _ = self.stopped.send(());
        let _ = self.end.recv_timeout(Duration::from_secs(20));
    }
}

/// Cancels a run and checks that it lives and keeps the lock until its last step ends.
async fn assert_waits_for_the_last_step<F>(
    pool: PgPool,
    execute: impl FnOnce(RunHandle, LastStep) -> F,
) -> TestResult
where
    F: Future<Output = Result<(), Error>> + Send + 'static,
{
    let run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    let (stopped, saw_stop) = oneshot::channel();
    let (end, wait) = mpsc::channel();
    let step = LastStep { stopped, end: wait };
    let work = tokio::spawn(execute(run, step));
    wait_for_progress(&pool, id).await?;
    cancel_run(&pool, id).await?;
    timeout(Duration::from_secs(10), saw_stop).await??;
    // This request comes after the stop.
    let first = read_record(&pool, id).await?;
    assert_eq!(first.status, RunStatus::Running);
    timeout(Duration::from_secs(10), async {
        while read_record(&pool, id).await?.heartbeat_at == first.heartbeat_at {
            sleep(TICK).await;
        }
        Ok::<_, Error>(())
    })
    .await??;
    let next = admit(&pool, &new_run()).await;
    assert!(next.is_err_and(|error| error.running_run() == Some(id)));
    assert_eq!(read_record(&pool, id).await?.status, RunStatus::Running);
    end.send(())?;
    let end = work.await?;
    assert!(end.is_err_and(|error| error.is_run_canceled()));
    assert_canceled(&read_record(&pool, id).await?);
    let _next = admit_when_free(&pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_canceled_run_lives_until_its_calculation_ends(pool: PgPool) -> TestResult {
    assert_waits_for_the_last_step(pool, |run, step| {
        let start = async { Ok((step, Vec::new())) };
        execute_every(
            TICK,
            run,
            |_| start,
            |step: LastStep, progress| {
                step.work(progress);
                Err("the run was stopped".to_owned())
            },
        )
    })
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_canceled_run_lives_until_the_threads_of_its_start_data_end(pool: PgPool) -> TestResult {
    assert_waits_for_the_last_step(pool, |run, step| {
        let start = async |progress: Arc<Progress>| {
            let step = progress.blocking(|progress| step.work(progress)).await;
            step.map_err(|error| error.to_string())?;
            started().await
        };
        execute_every(TICK, run, start, work_until_stopped)
    })
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_that_still_stops_accepts_a_second_cancel(pool: PgPool) -> TestResult {
    let mut run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    assert_eq!(read_record(&pool, id).await?.cancel_requested_at, None);
    assert_eq!(cancel_run(&pool, id).await?, RunStatus::Running);
    let first = read_record(&pool, id).await?;
    assert_eq!(first.status, RunStatus::Running);
    assert!(first.cancel_requested_at.is_some());
    assert_eq!(cancel_run(&pool, id).await?, RunStatus::Running);
    let second = read_record(&pool, id).await?;
    assert_eq!(second.cancel_requested_at, first.cancel_requested_at);
    // The run learns it with its next sign of life.
    assert!(run.save_progress(DONE).await?);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_cancel_ends_a_run_without_a_process_at_once(pool: PgPool) -> TestResult {
    let mut run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    assert!(!run.save_progress(DONE).await?);
    end_lock_session(&pool).await?;
    let status = cancel_run(&pool, id).await?;
    assert_eq!(status, RunStatus::Canceled);
    let record = read_record(&pool, id).await?;
    assert_canceled(&record);
    assert_eq!((record.trials_done, record.replans_done), (1, 11));
    let _next = admit_when_free(&pool).await?;
    Ok(())
}

// The process can end between the request and its next sign of life.
#[sqlx::test(migrations = "../../migrations")]
async fn a_lost_run_with_a_request_becomes_canceled_and_not_failed(pool: PgPool) -> TestResult {
    let run = admit(&pool, &new_run()).await?;
    let first = run.run_id();
    cancel_run(&pool, first).await?;
    drop(run);
    let run = admit_when_free(&pool).await?;
    assert_canceled(&read_record(&pool, first).await?);

    let second = run.run_id();
    cancel_run(&pool, second).await?;
    drop(run);
    timeout(Duration::from_secs(10), async {
        while fail_lost_runs(&pool).await?.is_empty() {
            sleep(TICK).await;
        }
        Ok::<_, Error>(())
    })
    .await??;
    assert_canceled(&read_record(&pool, second).await?);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_stored_request_wins_against_the_results_and_a_failure(pool: PgPool) -> TestResult {
    let result = result(keys(&pool).await?);
    for fails in [false, true] {
        let mut run = admit_when_free(&pool).await?;
        let id = run.run_id();
        assert_eq!(cancel_run(&pool, id).await?, RunStatus::Running);
        let end = if fails {
            run.fail("no stock", DONE).await
        } else {
            run.finish(&result, DONE).await
        };
        let error = end.expect_err("canceled run");
        assert!(error.is_run_canceled(), "{error}");
        let record = read_record(&pool, id).await?;
        assert_canceled(&record);
        assert_eq!((record.trials_done, record.replans_done), (1, 11));
        assert_eq!(result_rows(&pool).await?, (0, 0));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_cancel_during_the_write_of_the_results_comes_too_late(pool: PgPool) -> TestResult {
    let result = result(keys(&pool).await?);
    let mut run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    // Stop the write after sim_result, before the first item cost.
    let mut barrier = pool.begin().await?;
    sqlx::query("LOCK TABLE sim_item_cost IN SHARE MODE")
        .execute(&mut *barrier)
        .await?;
    let write = tokio::spawn(async move { run.finish(&result, DONE).await });
    wait_for_blocked_sessions(&pool, 1).await?;
    let other = pool.clone();
    let cancel = tokio::spawn(async move { cancel_run(&other, id).await });
    wait_for_blocked_sessions(&pool, 2).await?;
    barrier.commit().await?;
    write.await??;
    let error = cancel.await?.expect_err("completed run");
    assert_eq!(error.ended_run(), Some((id, RunStatus::Completed)));
    let record = read_record(&pool, id).await?;
    assert_eq!(record.status, RunStatus::Completed);
    assert_eq!(record.cancel_requested_at, None);
    assert_eq!(result_rows(&pool).await?, (4, 2));
    Ok(())
}

// Both sides start at the same time. Every order must give one end that both know.
#[sqlx::test(migrations = "../../migrations")]
async fn a_cancel_and_the_end_of_the_run_agree_on_one_winner(pool: PgPool) -> TestResult {
    let result = result(keys(&pool).await?);
    for round in 0..12_u64 {
        let mut run = admit_when_free(&pool).await?;
        let id = run.run_id();
        let fails = round % 2 == 1;
        let end = async {
            sleep(Duration::from_millis(round / 2)).await;
            if fails {
                run.fail("no stock", DONE).await
            } else {
                run.finish(&result, DONE).await
            }
        };
        let (end, cancel) = tokio::join!(end, cancel_run(&pool, id));
        let status = read_record(&pool, id).await?.status;
        match (end, cancel) {
            (Ok(()), Err(error)) => {
                let ended = if fails {
                    RunStatus::Failed
                } else {
                    RunStatus::Completed
                };
                assert_eq!(status, ended);
                assert_eq!(error.ended_run(), Some((id, ended)));
            }
            (Err(error), Ok(_)) => {
                assert!(error.is_run_canceled(), "{error}");
                assert_eq!(status, RunStatus::Canceled);
            }
            other => return Err(format!("two winners or none: {other:?}").into()),
        }
        let rows = if status == RunStatus::Completed {
            (4, 2)
        } else {
            (0, 0)
        };
        assert_eq!(result_rows(&pool).await?, rows);
        delete_runs(&pool, &[id]).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_cancel_after_the_end_names_the_status(pool: PgPool) -> TestResult {
    let mut ended = vec![(
        completed(&pool, keys(&pool).await?).await?,
        RunStatus::Completed,
    )];
    let mut run = admit_when_free(&pool).await?;
    run.fail("no stock", DONE).await?;
    ended.push((run.run_id(), RunStatus::Failed));
    let mut run = admit_when_free(&pool).await?;
    cancel_run(&pool, run.run_id()).await?;
    assert!(run.fail("no stock", DONE).await.is_err());
    ended.push((run.run_id(), RunStatus::Canceled));
    for (id, status) in &ended {
        let error = cancel_run(&pool, *id).await.expect_err("ended run");
        assert_eq!(error.ended_run(), Some((*id, *status)));
        assert_eq!(read_record(&pool, *id).await?.status, *status);
        assert!(error.to_string().contains(status.name()), "{error}");
    }
    let error = cancel_run(&pool, Uuid::now_v7()).await;
    assert!(error.is_err_and(|error| error.is_unknown_run()));

    let list = list_runs(
        &pool,
        &ListOptions {
            status: Some(RunStatus::Canceled),
            sort: RunSort::StartedAt,
            descending: true,
            limit: 10,
            offset: 0,
        },
    )
    .await?;
    assert_eq!(list.total, 1);
    assert_eq!(list.runs[0].id, ended[2].0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_delete_removes_its_runs_with_all_results_and_no_others(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let kept = completed(&pool, keys).await?;
    let done = completed(&pool, keys).await?;
    let mut run = admit_when_free(&pool).await?;
    run.fail("no stock", DONE).await?;
    let failed = run.run_id();
    let mut run = admit_when_free(&pool).await?;
    cancel_run(&pool, run.run_id()).await?;
    assert!(run.fail("no stock", DONE).await.is_err());
    let canceled = run.run_id();
    // A repeated ID counts once.
    let deleted = delete_runs(&pool, &[done, failed, canceled, done]).await?;
    assert_eq!(deleted, 3);
    assert_eq!(runs(&pool).await?, 1);
    assert_eq!(result_rows(&pool).await?, (4, 2));
    assert!(read_run(&pool, kept).await?.results.is_some());
    assert_eq!(delete_runs(&pool, &[]).await?, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_refused_delete_removes_nothing_and_names_the_runs(pool: PgPool) -> TestResult {
    let done = completed(&pool, keys(&pool).await?).await?;
    let mut run = admit_when_free(&pool).await?;
    let running = run.run_id();
    let unknown = [Uuid::now_v7(), Uuid::now_v7()];
    let error = delete_runs(&pool, &[unknown[1], done, unknown[0], running])
        .await
        .expect_err("unknown runs");
    assert!(error.is_unknown_run(), "{error}");
    assert_eq!(error.refused_runs(), unknown);

    let refused = async || {
        let error = delete_runs(&pool, &[done, running])
            .await
            .expect_err("running run");
        assert!(error.is_run_still_running(), "{error}");
        assert_eq!(error.refused_runs(), [running]);
        assert!(error.to_string().contains(&running.to_string()));
        runs(&pool).await
    };
    assert_eq!(refused().await?, 2);
    // A run that still stops and a run without a process are also running.
    cancel_run(&pool, running).await?;
    assert_eq!(refused().await?, 2);
    assert!(run.fail("no stock", DONE).await.is_err());
    assert_eq!(delete_runs(&pool, &[running]).await?, 1);
    let run = admit_when_free(&pool).await?;
    let lost = run.run_id();
    drop(run);
    let error = delete_runs(&pool, &[lost]).await.expect_err("lost run");
    assert_eq!(error.refused_runs(), [lost]);
    assert_eq!(result_rows(&pool).await?, (4, 2));

    let many: Vec<_> = (0..=MAX_DELETED_RUNS).map(|_| Uuid::now_v7()).collect();
    let error = delete_runs(&pool, &many).await.expect_err("too many runs");
    assert!(error.is_too_many_runs(), "{error}");
    let error = delete_runs(&pool, &many[1..]).await.expect_err("unknown");
    assert!(error.is_unknown_run(), "{error}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_of_two_deletes_of_the_same_runs_gets_unknown_runs(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let one = completed(&pool, keys).await?;
    let two = completed(&pool, keys).await?;
    let (first, second) = ([one, two], [two, one]);
    let (first, second) = tokio::join!(delete_runs(&pool, &first), delete_runs(&pool, &second));
    let (winner, loser) = if first.is_ok() {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(winner?, 2);
    let error = loser.expect_err("deleted runs");
    assert!(error.is_unknown_run(), "{error}");
    assert_eq!(runs(&pool).await?, 0);
    Ok(())
}

// A delete finds the rows of its run without reading the rows of all other runs.
#[sqlx::test(migrations = "../../migrations")]
async fn every_table_of_a_run_has_an_index_for_the_delete(pool: PgPool) -> TestResult {
    let tables: Vec<(String, bool, bool)> = sqlx::query_as(
        "SELECT c.conrelid::regclass::text, c.confdeltype = 'c',
                EXISTS (SELECT FROM pg_index i
                        WHERE i.indrelid = c.conrelid AND i.indkey[0] = c.conkey[1]
                          AND i.indpred IS NULL AND i.indisvalid)
         FROM pg_constraint c
         WHERE c.contype = 'f' AND c.confrelid = 'sim_run'::regclass ORDER BY 1",
    )
    .fetch_all(&pool)
    .await?;
    assert!(tables.len() >= 2, "{tables:?}");
    for (table, cascades, indexed) in tables {
        assert!(cascades && indexed, "{table}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_schema_refuses_a_request_that_contradicts_the_status(pool: PgPool) -> TestResult {
    completed(&pool, keys(&pool).await?).await?;
    // The guard of a finished run answers before the checks.
    sqlx::raw_sql("ALTER TABLE sim_run DISABLE TRIGGER sim_run_update_guard")
        .execute(&pool)
        .await?;
    for change in [
        "status = 'canceled'",
        "cancel_requested_at = now()",
        "status = 'failed', error_message = 'x', cancel_requested_at = now()",
        "status = 'canceled', error_message = 'x', cancel_requested_at = now()",
        "status = 'canceled', completed_at = NULL, cancel_requested_at = now()",
    ] {
        let sql = sqlx::AssertSqlSafe(format!("UPDATE sim_run SET {change}"));
        let error = sqlx::query(sql).execute(&pool).await.expect_err(change);
        let code = error.as_database_error().and_then(|db| db.code());
        assert_eq!(code.as_deref(), Some("23514"), "{change}");
    }
    Ok(())
}
