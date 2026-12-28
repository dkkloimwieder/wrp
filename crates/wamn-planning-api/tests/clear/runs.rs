use std::future::pending;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sim_core::result::SimulationResult;
use sqlx::PgPool;
use tokio::time::sleep;
use uuid::Uuid;
use wamn_mrp::test_util as mrp;
use wamn_sched::test_util as sched;
use wamn_sim::{Progress, RunHandle, execute};

use super::{
    CLEAR, MRP, NO_WORK, SCHEDULE, SNAPSHOT, admit_simulation, changed, demo, filled, plan, post,
    schedule, state,
};

const TEXT_ONE: &str =
    "1 run is in progress. Wait for its end, or send stop_runs. Nothing was deleted.";

fn request(clear: &str, stop_runs: bool) -> Value {
    json!({"clear": clear, "stop_runs": stop_runs, "confirm": true})
}

fn mrp_options(run_type: wamn_mrp::RunType) -> Result<wamn_mrp::RunOptions> {
    Ok(wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(SNAPSHOT.parse()?),
        run_type,
        snapshot_uri: None,
    })
}

fn schedule_options(run_type: wamn_sched::RunType) -> Result<wamn_sched::RunOptions> {
    Ok(wamn_sched::RunOptions {
        run_type,
        extract: wamn_sched::ExtractOptions {
            snapshot_at: SNAPSHOT.parse()?,
            horizon_end_at: "2026-03-05T00:00:00Z".parse()?,
            capacity_mode: sched_core::CapacityMode::Finite,
            direction: sched_core::Direction::Forward,
            material_mode: sched_core::MaterialConstraintMode::On,
            supply_links: None,
            material_scope: wamn_sched::MaterialScope::Operation,
            max_days_early: 0,
            priority_policy: sched_core::PriorityPolicy::DueDate,
            fail_fast: false,
            mrp_run_id: None,
        },
    })
}

/// Checks a refusal that names one run, and that the clear changed nothing.
pub async fn refused(
    pool: &PgPool,
    body: Value,
    run_type: &str,
    id: Uuid,
    message: &str,
) -> Result<()> {
    let before = state(pool).await?;
    let mut answer = post(pool, CLEAR, body, 409).await?;
    let started = answer["runs"][0]["started_at"].take();
    assert!(
        started.as_str().is_some_and(|at| at.ends_with('Z')),
        "{answer}"
    );
    assert_eq!(
        answer,
        json!({"code": "conflict", "message": message, "runs": [
            {"type": run_type, "run_id": id.to_string(), "started_at": null}
        ]})
    );
    assert_eq!(changed(&before, &state(pool).await?), [""; 0]);
    Ok(())
}

// Test 20 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_plan_in_progress_refuses_a_clear_in_each_step(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let options = mrp_options(wamn_mrp::RunType::Authoritative)?;
    let mut run = mrp::admit(&pool, &options).await?;
    let id = run.run_id();
    let body = request("everything", false);
    refused(&pool, body.clone(), "mrp", id, TEXT_ONE).await?;
    let preview = post(&pool, CLEAR, json!({"clear": "everything"}), 200).await?;
    assert_eq!(preview["runs"][0]["run_id"], id.to_string());
    assert_eq!(preview["goes"]["mrp_runs"], 1);
    let extracted = mrp::extract_for_run(&pool, &run).await?;
    refused(&pool, body.clone(), "mrp", id, TEXT_ONE).await?;
    let result = mrp_core::plan(&extracted.snapshot)?;
    mrp::persist(&pool, &run, &result).await?;
    refused(&pool, body.clone(), "mrp", id, TEXT_ONE).await?;
    mrp::publish(&pool, &mut run).await?;

    for run_type in [
        wamn_sched::RunType::Authoritative,
        wamn_sched::RunType::Simulation,
    ] {
        let mut run = sched::admit(&pool, &schedule_options(run_type)?).await?;
        refused(&pool, body.clone(), "schedule", run.run_id(), TEXT_ONE).await?;
        sched::fail(&pool, &mut run, "the test ends").await?;
    }
    post(&pool, CLEAR, body, 200).await?;
    Ok(())
}

// Test 21 of the design, for a run that stores its result.
#[sqlx::test(migrations = "../../migrations")]
async fn a_clear_does_not_stop_a_run_that_stores_its_result(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let options = mrp_options(wamn_mrp::RunType::Simulation)?;
    let run = mrp::admit(&pool, &options).await?;
    let mut save = pool.begin().await?;
    sqlx::query("SELECT id FROM mrp_run FOR UPDATE")
        .execute(&mut *save)
        .await?;
    let message = "A run still uses the data. Try again in a moment. Nothing was deleted.";
    let body = request("everything", true);
    refused(&pool, body.clone(), "mrp", run.run_id(), message).await?;
    save.rollback().await?;
    post(&pool, CLEAR, body, 200).await?;
    Ok(())
}

// Test 21 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_stopped_plan_never_comes_back(pool: PgPool) -> Result<()> {
    filled(&pool).await?;
    let options = mrp_options(wamn_mrp::RunType::Authoritative)?;
    let run = mrp::admit(&pool, &options).await?;
    let extracted = mrp::extract_for_run(&pool, &run).await?;
    let schedule_run = schedule_options(wamn_sched::RunType::Authoritative)?;
    let mut schedule_run = sched::admit(&pool, &schedule_run).await?;
    let done = post(&pool, CLEAR, request("everything", true), 200).await?;
    let runs = done["runs"].as_array().context("runs")?;
    let runs: Vec<_> = runs
        .iter()
        .map(|run| (&run["type"], &run["run_id"]))
        .collect();
    assert_eq!(
        runs,
        [
            (&json!("mrp"), &json!(run.run_id().to_string())),
            (
                &json!("schedule"),
                &json!(schedule_run.run_id().to_string())
            ),
        ]
    );
    let result = mrp_core::plan(&extracted.snapshot)?;
    let late = mrp::persist(&pool, &run, &result).await;
    assert!(late.is_err_and(|error| error.is_unknown_run()));
    let late = sched::fail(&pool, &mut schedule_run, "too late").await;
    assert!(late.is_err_and(|error| error.is_unknown_run()));

    // The old calculations still work, so a new one of the same type must wait.
    demo(&pool).await?;
    let snapshot = json!({"snapshot_at": SNAPSHOT});
    post(&pool, MRP, snapshot.clone(), 409).await?;
    drop(run);
    let published = loop {
        let body = snapshot.to_string();
        let answer =
            super::common::request(&pool, "POST", MRP, "application/json", body.as_bytes()).await?;
        if answer.status != 409 {
            break serde_json::from_str::<Value>(&answer.body)?;
        }
        sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(published["status"], "published");
    post(&pool, SCHEDULE, snapshot, 409).await?;
    drop(schedule_run);
    sleep(Duration::from_secs(1)).await;
    assert_eq!(schedule(&pool).await?["status"], "published");
    Ok(())
}

/// Works until somebody stops the run, but not for ever.
pub fn work_until_stopped((): (), progress: &Progress) -> Result<SimulationResult, String> {
    let start = Instant::now();
    while !progress.is_stopped() && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(20));
    }
    Err("the run was stopped".into())
}

/// Starts a simulation that reads or calculates until somebody stops it.
pub fn simulate(
    run: RunHandle,
    reads: bool,
) -> tokio::task::JoinHandle<Result<(), wamn_sim::Error>> {
    let start = async move |_| {
        if reads {
            pending::<()>().await;
        }
        Ok::<_, String>(((), Vec::<String>::new()))
    };
    tokio::spawn(execute(run, start, work_until_stopped))
}

/// Waits until the calculation of a simulation has begun.
pub async fn calculates(pool: &PgPool, id: Uuid) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        let begun: bool = sqlx::query_scalar(
            "SELECT calculation_started_at IS NOT NULL FROM sim_run WHERE id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        if begun {
            return Ok(());
        }
        sleep(Duration::from_millis(20)).await;
    }
    anyhow::bail!("the calculation did not begin")
}

async fn row(pool: &PgPool, sql: &'static str) -> Result<bool> {
    Ok(sqlx::query_scalar(sql).fetch_one(pool).await?)
}

/// The user agreed to stop the runs of the list and no other one.
#[sqlx::test(migrations = "../../migrations")]
async fn a_clear_stops_only_the_runs_of_its_list(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let ended = Uuid::nil().to_string();
    let simulation = admit_simulation(&pool).await?;
    let id = simulation.run_id();
    let work = simulate(simulation, false);
    calculates(&pool, id).await?;
    let mut body = request("everything", true);
    // An empty list permits no run, and the ID of another run does not help.
    for ids in [json!([]), json!([ended])] {
        body["stop_run_ids"] = ids;
        let answer = post(&pool, CLEAR, body.clone(), 409).await?;
        assert_eq!(answer["message"], TEXT_ONE);
        assert_eq!(answer["runs"][0]["run_id"], id.to_string());
        let untouched = "SELECT cancel_requested_at IS NULL AND status = 'running' FROM sim_run";
        assert!(row(&pool, untouched).await?);
    }
    let options = mrp_options(wamn_mrp::RunType::Simulation)?;
    let plan = mrp::admit(&pool, &options).await?.run_id();
    body["stop_run_ids"] = json!([id.to_string(), ended]);
    let answer = post(&pool, CLEAR, body.clone(), 409).await?;
    assert_eq!(answer["runs"].as_array().map(Vec::len), Some(2));
    assert!(row(&pool, "SELECT cancel_requested_at IS NULL FROM sim_run").await?);

    // All runs in progress are in the list. An ended run in it is no error.
    body["stop_run_ids"] = json!([id.to_string(), plan.to_string(), ended]);
    let done = post(&pool, CLEAR, body, 200).await?;
    assert_eq!(done["runs"].as_array().map(Vec::len), Some(2));
    assert!(work.await?.is_err_and(|error| error.is_run_canceled()));
    Ok(())
}

/// A run can start after the first look and before the locks.
#[sqlx::test(migrations = "../../migrations")]
async fn a_new_run_under_the_locks_is_not_in_the_list(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let options = mrp_options(wamn_mrp::RunType::Simulation)?;
    let known = mrp::admit(&pool, &options).await?.run_id();
    let mut import = pool.begin().await?;
    wamn_import::lock(&mut import).await?;
    let mut body = request("everything", true);
    body["stop_run_ids"] = json!([known.to_string()]);
    let clear = post(&pool, CLEAR, body, 409);
    let start = async {
        let waits =
            "SELECT EXISTS (SELECT FROM pg_locks WHERE locktype = 'advisory' AND NOT granted
                         AND database = (SELECT oid FROM pg_database
                                         WHERE datname = current_database()))";
        while !row(&pool, waits).await? {
            sleep(Duration::from_millis(20)).await;
        }
        let new = mrp::admit(&pool, &options).await?.run_id();
        import.rollback().await?;
        anyhow::Ok(new)
    };
    let (answer, new) = tokio::join!(clear, start);
    let (answer, new) = (answer?, new?);
    let runs = answer["runs"].as_array().context("runs")?;
    let ids: Vec<_> = runs.iter().map(|run| run["run_id"].clone()).collect();
    assert_eq!(ids, [json!(known.to_string()), json!(new.to_string())]);
    assert!(
        row(
            &pool,
            "SELECT count(*) = 2 FROM mrp_run WHERE status = 'running'"
        )
        .await?
    );
    assert!(row(&pool, "SELECT count(*) > 0 FROM item").await?);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_wrong_list_of_runs_deletes_nothing(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    let before = state(&pool).await?;
    for (stop_runs, ids, status) in [
        (json!(false), json!([]), 422),
        (json!(false), json!([Uuid::nil().to_string()]), 422),
        (json!(true), Value::Null, 400),
        (json!(true), json!("all"), 400),
        (json!(true), json!(["oops"]), 400),
    ] {
        for confirm in [false, true] {
            let body = json!({"clear": "everything", "stop_runs": stop_runs,
                              "stop_run_ids": ids, "confirm": confirm});
            post(&pool, CLEAR, body, status).await?;
        }
    }
    let body = json!({"clear": "everything", "stop_run_ids": [], "confirm": true});
    let answer = post(&pool, CLEAR, body, 422).await?;
    assert_eq!(
        answer["message"],
        "Send stop_run_ids only together with stop_runs."
    );
    assert_eq!(changed(&before, &state(&pool).await?), [""; 0]);
    Ok(())
}

// Tests 22 and 24 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_simulation_refuses_a_clear_of_the_items_or_is_deleted(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    for (clear, reads) in [("all_items", true), ("everything", false)] {
        let run = admit_simulation(&pool).await?;
        let id = run.run_id();
        let work = simulate(run, reads);
        if !reads {
            calculates(&pool, id).await?;
        }
        let body = json!({"clear": clear, "confirm": true});
        let refused = post(&pool, CLEAR, body, 409).await?;
        assert_eq!(refused["message"], TEXT_ONE);
        assert_eq!(refused["runs"][0]["type"], "simulation");
        let done = post(&pool, CLEAR, request(clear, true), 200).await?;
        assert_eq!(done["runs"][0]["run_id"], id.to_string());
        assert_eq!(done["stays"]["simulations"], 0);
        assert!(work.await?.is_err_and(|error| error.is_run_canceled()));
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM sim_run")
            .fetch_one(&pool)
            .await?;
        assert_eq!(left, 0);
        // The canceled run has freed its lock before the clear.
        let mut next = wamn_sim::admit(&pool, &super::new_run()).await?;
        next.fail("the test ends", NO_WORK).await?;
        demo(&pool).await?;
    }
    Ok(())
}

// Test 25 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_without_a_process_blocks_no_clear_for_ever(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    drop(admit_simulation(&pool).await?);
    let done = post(&pool, CLEAR, request("all_items", false), 200).await?;
    assert_eq!(
        (&done["runs"], &done["goes"]["simulations"]),
        (&json!([]), &json!(1))
    );

    demo(&pool).await?;
    let options = mrp_options(wamn_mrp::RunType::Simulation)?;
    let lost = mrp::admit(&pool, &options).await?.run_id();
    refused(&pool, request("all_items", false), "mrp", lost, TEXT_ONE).await?;
    post(&pool, CLEAR, request("all_items", true), 200).await?;
    demo(&pool).await?;
    plan(&pool).await?;
    Ok(())
}
