//! The lock, lost runs, failures and the calculation around a fake engine.

mod common;

use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::{TestResult, keys, new_run, result, result_rows};
use serde_json::json;
use sim_core::result::SimulationResult;
use sqlx::PgPool;
use tokio::time::{sleep, timeout};
use wamn_sim::test_util::execute_every;
use wamn_sim::{
    Counters, NewRun, Progress, RunHandle, RunStatus, admit, execute, fail_lost_runs, read_run,
};

const TICK: Duration = Duration::from_millis(20);
const NONE: Counters = Counters {
    trials: 0,
    replans: 0,
};

async fn started() -> Result<((), Vec<String>), String> {
    Ok(((), Vec::new()))
}

/// Starts a run after PostgreSQL has processed the end of the last session.
async fn admit_when_free(pool: &PgPool) -> anyhow::Result<RunHandle> {
    let run = timeout(Duration::from_secs(10), async {
        loop {
            match admit(pool, &new_run()).await {
                Err(error) if error.is_run_in_progress() => sleep(Duration::from_millis(20)).await,
                run => break run,
            }
        }
    })
    .await?;
    Ok(run?)
}

/// Ends the database session that holds the simulation lock of this database.
async fn end_lock_session(pool: &PgPool) -> sqlx::Result<()> {
    let ended: Vec<bool> = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid) FROM pg_locks
         WHERE locktype = 'advisory' AND objsubid = 1 AND granted
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND (classid::bigint << 32 | objid::bigint) = $1",
    )
    .bind(i64::from_be_bytes(*b"WAMN-SIM"))
    .fetch_all(pool)
    .await?;
    assert_eq!(ended, [true]);
    Ok(())
}

// Test 45 of the order, database part.
#[sqlx::test(migrations = "../../migrations")]
async fn only_one_of_two_starts_at_the_same_time_runs(pool: PgPool) -> TestResult {
    let new = new_run();
    let (one, two) = tokio::join!(admit(&pool, &new), admit(&pool, &new));
    let (winner, loser) = if one.is_ok() { (one, two) } else { (two, one) };
    let mut winner = winner?;
    assert!(loser.is_err_and(|error| error.is_run_in_progress()));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM sim_run")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    // A later start names the run that prevents it.
    let error = admit(&pool, &new).await.expect_err("second run");
    assert_eq!(error.running_run(), Some(winner.run_id()));
    assert!(error.to_string().contains(&winner.run_id().to_string()));
    // The end of a run frees the lock at once, also while the handle lives.
    winner.fail("done", NONE).await?;
    let next = admit(&pool, &new).await?;
    assert_ne!(next.run_id(), winner.run_id());
    Ok(())
}

// Test 45 of the order: a stopped service.
#[sqlx::test(migrations = "../../migrations")]
async fn the_next_start_marks_a_stopped_run_as_failed(pool: PgPool) -> TestResult {
    let mut first = admit(&pool, &new_run()).await?;
    let counters = Counters {
        trials: 1,
        replans: 12,
    };
    first.save_progress(counters).await?;
    let id = first.run_id();
    drop(first);
    assert_eq!(read_run(&pool, id).await?.record.status, RunStatus::Running);
    let second = admit_when_free(&pool).await?;
    let record = read_run(&pool, id).await?.record;
    assert_eq!(record.status, RunStatus::Failed);
    assert_eq!((record.trials_done, record.replans_done), (1, 12));
    assert!(record.completed_at.is_some());
    let message = record.error_message.ok_or("no message")?;
    assert!(message.contains("lost its database session"), "{message}");
    let running = read_run(&pool, second.run_id()).await?.record;
    assert_eq!(running.status, RunStatus::Running);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_service_start_marks_only_runs_without_a_lock(pool: PgPool) -> TestResult {
    assert!(fail_lost_runs(&pool).await?.is_empty());
    let mut run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    // The lock is held, as by the command in another process.
    assert!(fail_lost_runs(&pool).await?.is_empty());
    run.save_progress(NONE).await?;
    end_lock_session(&pool).await?;
    let lost = timeout(Duration::from_secs(10), async {
        loop {
            let lost = fail_lost_runs(&pool).await?;
            if !lost.is_empty() {
                return Ok::<_, wamn_sim::Error>(lost);
            }
            sleep(TICK).await;
        }
    })
    .await??;
    assert_eq!(lost, [id]);
    assert_eq!(read_run(&pool, id).await?.record.status, RunStatus::Failed);
    // The check leaves no lock behind.
    let _next = admit(&pool, &new_run()).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_progress_update_is_the_sign_of_life(pool: PgPool) -> TestResult {
    let mut run = admit(&pool, &new_run()).await?;
    let before = read_run(&pool, run.run_id()).await?.record;
    assert_eq!(before.heartbeat_at, before.started_at);
    run.save_progress(NONE).await?;
    let after = read_run(&pool, run.run_id()).await?.record;
    assert!(after.heartbeat_at > before.heartbeat_at);
    assert_eq!(after.started_at, before.started_at);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_without_its_session_cannot_store_anything(pool: PgPool) -> TestResult {
    let result = result(keys(&pool).await?);
    let mut first = admit(&pool, &new_run()).await?;
    end_lock_session(&pool).await?;
    let mut second = admit_when_free(&pool).await?;
    let error = first.finish(&result, NONE).await.expect_err("first run");
    assert!(error.is_run_lost(), "{error}");
    let error = first.fail("late", NONE).await.expect_err("first run");
    assert!(error.is_run_lost(), "{error}");
    let lost = read_run(&pool, first.run_id()).await?;
    assert_eq!(lost.record.status, RunStatus::Failed);
    assert_eq!(lost.policies, None);
    assert_eq!(result_rows(&pool).await?, (0, 0));
    second.finish(&result, NONE).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_that_another_session_ended_stores_no_results(pool: PgPool) -> TestResult {
    let result = result(keys(&pool).await?);
    let mut run = admit(&pool, &new_run()).await?;
    sqlx::query("UPDATE sim_run SET status = 'failed', completed_at = now(), error_message = 'x'")
        .execute(&pool)
        .await?;
    let error = run.save_progress(NONE).await.expect_err("ended run");
    assert!(error.is_run_lost(), "{error}");
    let error = run.save_warnings(&[]).await.expect_err("ended run");
    assert!(error.is_run_lost(), "{error}");
    let error = run.finish(&result, NONE).await.expect_err("ended run");
    assert!(error.is_run_lost(), "{error}");
    assert_eq!(result_rows(&pool).await?, (0, 0));
    let record = read_run(&pool, run.run_id()).await?.record;
    assert_eq!(record.error_message.as_deref(), Some("x"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_that_is_deleted_before_the_write_stores_nothing(pool: PgPool) -> TestResult {
    let result = result(keys(&pool).await?);
    let mut run = admit(&pool, &new_run()).await?;
    let mut deletion = pool.begin().await?;
    sqlx::query("DELETE FROM sim_run")
        .execute(&mut *deletion)
        .await?;
    let write = tokio::spawn(async move { run.finish(&result, NONE).await });
    wait_for_blocked_sessions(&pool, 1).await?;
    deletion.commit().await?;
    let error = write.await?.expect_err("deleted run");
    assert!(error.is_run_lost(), "{error}");
    assert_eq!(result_rows(&pool).await?, (0, 0));
    // The lock is free again.
    let _next = admit_when_free(&pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_session_that_ends_during_the_write_is_a_lost_run(pool: PgPool) -> TestResult {
    let result = result(keys(&pool).await?);
    let mut run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    // Stop the write after sim_result, before the first item cost.
    let mut barrier = pool.begin().await?;
    sqlx::query("LOCK TABLE sim_item_cost IN SHARE MODE")
        .execute(&mut *barrier)
        .await?;
    let write = tokio::spawn(async move { run.finish(&result, NONE).await });
    wait_for_blocked_sessions(&pool, 1).await?;
    end_lock_session(&pool).await?;
    let error = write.await?.expect_err("lost session");
    assert!(error.is_run_lost(), "{error}");
    assert!(!error.is_database(), "{error}");
    barrier.commit().await?;
    assert_eq!(result_rows(&pool).await?, (0, 0));
    let _next = admit_when_free(&pool).await?;
    assert_eq!(read_run(&pool, id).await?.record.status, RunStatus::Failed);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_delete_during_the_write_removes_all_rows(pool: PgPool) -> TestResult {
    let result = result(keys(&pool).await?);
    let mut run = admit(&pool, &new_run()).await?;
    // Stop the write after sim_result, before the first item cost.
    let mut barrier = pool.begin().await?;
    sqlx::query("LOCK TABLE sim_item_cost IN SHARE MODE")
        .execute(&mut *barrier)
        .await?;
    let write = tokio::spawn(async move { run.finish(&result, NONE).await });
    wait_for_blocked_sessions(&pool, 1).await?;
    let other = pool.clone();
    let deletion =
        tokio::spawn(async move { sqlx::query("DELETE FROM sim_run").execute(&other).await });
    wait_for_blocked_sessions(&pool, 2).await?;
    barrier.commit().await?;
    write.await??;
    assert_eq!(deletion.await??.rows_affected(), 1);
    assert_eq!(result_rows(&pool).await?, (0, 0));
    Ok(())
}

async fn wait_for_blocked_sessions(pool: &PgPool, expected: i64) -> anyhow::Result<()> {
    timeout(Duration::from_secs(10), async {
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0",
            )
            .fetch_one(pool)
            .await?;
            if blocked >= expected {
                return Ok(());
            }
            sleep(TICK).await;
        }
    })
    .await?
}

#[sqlx::test(migrations = "../../migrations")]
async fn settings_and_totals_are_checked_before_the_start(pool: PgPool) -> TestResult {
    for (settings, trials_total, replans_total, fields) in [
        (json!([]), 0, 1, &["settings", "trials_total"][..]),
        (json!({"note": "a\0b"}), 1, 1, &["settings"]),
        (json!({}), 1, u32::MAX, &["replans_total"]),
    ] {
        let bad = NewRun {
            settings,
            trials_total,
            replans_total,
        };
        let error = admit(&pool, &bad).await.expect_err("bad settings");
        assert!(error.is_invalid_settings(), "{error}");
        let faults = error.setting_faults().iter();
        assert!(
            faults
                .map(|fault| fault.field.as_str())
                .eq(fields.iter().copied()),
            "{error}"
        );
    }
    // The refused starts hold no lock and left no row.
    let run = admit_when_free(&pool).await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM sim_run WHERE id <> $1")
        .bind(run.run_id())
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn execute_stores_the_progress_and_the_results(pool: PgPool) -> TestResult {
    let expected = result(keys(&pool).await?);
    let run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    let (go, wait) = mpsc::channel::<()>();
    let answer = expected.clone();
    // The API runs the work as a task, so the future must be Send.
    let work = tokio::spawn(execute_every(
        TICK,
        run,
        async { Ok::<_, String>((answer, vec!["The source ends".to_owned()])) },
        move |answer: SimulationResult, progress: &Progress| {
            for _ in 0..7 {
                progress.add_replan();
            }
            progress.add_trial();
            wait.recv().map_err(|error| error.to_string())?;
            // More replans than announced must not end a good run.
            for _ in 0..100 {
                progress.add_replan();
            }
            sleep_until_two_updates();
            Ok(answer)
        },
    ));
    let seen = timeout(Duration::from_secs(10), async {
        loop {
            let record = read_run(&pool, id).await?.record;
            if record.replans_done > 0 {
                return Ok::<_, wamn_sim::Error>(record);
            }
            sleep(TICK).await;
        }
    })
    .await??;
    assert_eq!((seen.replans_done, seen.trials_done), (7, 1));
    // The warnings of the start data are known before the end of the calculation.
    let warnings = Some(vec!["The source ends".to_owned()]);
    assert_eq!(seen.warnings, warnings);
    assert_eq!(seen.status, RunStatus::Running);
    go.send(())?;
    work.await??;
    let stored = read_run(&pool, id).await?;
    assert_eq!(stored.record.replans_done, 40);
    assert_eq!(stored.record.warnings, warnings);
    assert_eq!(stored.policies, Some(expected.policies));
    Ok(())
}

// Longer than the test waits, but not for ever if the stop does not come.
fn wait_for_stop(progress: &Progress) {
    let start = Instant::now();
    while !progress.is_stopped() && start.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(TICK);
    }
}

fn sleep_until_two_updates() {
    std::thread::sleep(TICK * 3);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_failure_of_each_stage_is_stored_without_results(pool: PgPool) -> TestResult {
    let good = result(keys(&pool).await?);
    let mut wrong_sum = good.clone();
    wrong_sum.policies[0].trials[1].lines_due += 1;
    let mut unknown_item = good.clone();
    unknown_item.item_costs[1].item_id.0 = uuid::Uuid::nil().to_string();
    let mut no_id = good.clone();
    no_id.item_costs[0].item_id.0 = "gear".into();
    // These results are valid, but the settings of the run name other policies or trials.
    let mut other_name = good.clone();
    other_name.policies[1].name = "something else".into();
    let mut other_order = good.clone();
    other_order.policies.reverse();
    let mut one_policy = good.clone();
    one_policy.policies.truncate(1);
    one_policy.item_costs.truncate(1);
    let mut one_trial = good.clone();
    for policy in &mut one_trial.policies {
        policy.trials.truncate(1);
    }

    type Calculated = Result<SimulationResult, String>;
    type Check = fn(&wamn_sim::Error) -> bool;
    let cases: [(Result<Calculated, String>, &str, Check); 9] = [
        (
            Err("3 open work orders".into()),
            "3 open work orders",
            wamn_sim::Error::is_run_failed,
        ),
        (
            Ok(Err("policy base, trial 2: no lot".into())),
            "policy base, trial 2: no lot",
            wamn_sim::Error::is_run_failed,
        ),
        (
            Ok(Ok(wrong_sum)),
            "do not add up to 101",
            wamn_sim::Error::is_invalid_result,
        ),
        (
            Ok(Ok(no_id)),
            "\"gear\" is not a UUID",
            wamn_sim::Error::is_invalid_result,
        ),
        (
            Ok(Ok(unknown_item)),
            "sim_item_cost_item_id_fkey",
            wamn_sim::Error::is_database,
        ),
        (
            Ok(Ok(other_name)),
            r#"policies ["base", "something else"], but the run has ["base", "combine 30"]"#,
            wamn_sim::Error::is_invalid_result,
        ),
        (
            Ok(Ok(other_order)),
            r#"policies ["combine 30", "base"], but the run has ["base", "combine 30"]"#,
            wamn_sim::Error::is_invalid_result,
        ),
        (
            Ok(Ok(one_policy)),
            r#"policies ["base"], but the run has ["base", "combine 30"]"#,
            wamn_sim::Error::is_invalid_result,
        ),
        (
            Ok(Ok(one_trial)),
            "2 trials of all policies, but the run has 4",
            wamn_sim::Error::is_invalid_result,
        ),
    ];
    for (start, expected, check) in cases {
        let run = admit(&pool, &new_run()).await?;
        let id = run.run_id();
        let start = async { Ok((start?, Vec::new())) };
        let error = execute(run, start, |calculated, progress| {
            progress.add_replan();
            calculated
        })
        .await
        .expect_err(expected);
        assert!(check(&error), "{error}");
        let stored = read_run(&pool, id).await?;
        assert_eq!(stored.record.status, RunStatus::Failed);
        let message = stored.record.error_message.ok_or("no message")?;
        assert!(message.contains(expected), "{message}");
        // Only a run that has read its start data knows that there are no warnings.
        let read = !expected.contains("open work orders");
        assert_eq!(stored.record.warnings, read.then(Vec::new));
        assert_eq!(result_rows(&pool).await?, (0, 0));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_program_error_in_the_calculation_ends_the_run(pool: PgPool) -> TestResult {
    let run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    let error = execute(run, started(), move |(), _: &Progress| {
        assert!(id.is_nil(), "stock below zero");
        Err("not reached".into())
    })
    .await
    .expect_err("program error");
    assert!(error.is_run_failed(), "{error}");
    let message = read_run(&pool, id).await?.record.error_message;
    let message = message.ok_or("no message")?;
    assert!(message.contains("stock below zero"), "{message}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_program_error_in_the_start_data_ends_the_run(pool: PgPool) -> TestResult {
    let run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    let start = async move {
        assert!(id.is_nil(), "no route\nfor the pump");
        started().await
    };
    // As in the API, a task runs it.
    let work = tokio::spawn(execute(run, start, |(), _: &Progress| {
        Err("not reached".into())
    }));
    let error = work.await?.expect_err("program error");
    assert!(error.is_run_failed(), "{error}");
    let record = read_run(&pool, id).await?.record;
    assert_eq!(record.status, RunStatus::Failed);
    assert_eq!(record.warnings, None);
    assert_eq!(
        record.error_message.as_deref(),
        Some("the calculation stopped with a program error: no route for the pump")
    );
    // The lock is free at once.
    let _next = admit(&pool, &new_run()).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_lost_lock_stops_the_calculation(pool: PgPool) -> TestResult {
    let answer = result(keys(&pool).await?);
    let run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    let (stopped, saw_stop) = mpsc::channel();
    let (begin, begun) = tokio::sync::oneshot::channel();
    let work = tokio::spawn(execute_every(
        TICK,
        run,
        started(),
        move |(), progress: &Progress| {
            let _ = begin.send(());
            wait_for_stop(progress);
            stopped.send(()).map_err(|error| error.to_string())?;
            Ok(answer)
        },
    ));
    begun.await?;
    end_lock_session(&pool).await?;
    let error = work.await?.expect_err("lost run");
    assert!(error.is_run_lost(), "{error}");
    tokio::task::spawn_blocking(move || saw_stop.recv_timeout(Duration::from_secs(10))).await??;
    assert_eq!(result_rows(&pool).await?, (0, 0));
    // The next start gives the run its end.
    assert_eq!(read_run(&pool, id).await?.record.status, RunStatus::Running);
    let _next = admit_when_free(&pool).await?;
    assert_eq!(read_run(&pool, id).await?.record.status, RunStatus::Failed);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_stopped_task_stops_its_calculation(pool: PgPool) -> TestResult {
    let run = admit(&pool, &new_run()).await?;
    let (sender, receiver) = mpsc::channel();
    let work = tokio::spawn(execute(run, started(), move |(), progress: &Progress| {
        let _ = sender.send("started");
        wait_for_stop(progress);
        let _ = sender.send("stopped");
        Err(String::from("stopped"))
    }));
    let wait = |receiver: mpsc::Receiver<&'static str>| {
        tokio::task::spawn_blocking(move || {
            let message = receiver.recv_timeout(Duration::from_secs(10));
            (receiver, message)
        })
    };
    let (receiver, message) = wait(receiver).await?;
    assert_eq!(message?, "started");
    work.abort();
    let (_, message) = wait(receiver).await?;
    assert_eq!(message?, "stopped");
    Ok(())
}
