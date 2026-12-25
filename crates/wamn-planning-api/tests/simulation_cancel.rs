//! Cancel and delete of simulations over HTTP.

#[path = "simulation/client.rs"]
#[expect(dead_code, reason = "these tests need no program of the service")]
mod client;
mod common;
#[path = "../../wamn-sim/tests/common/mod.rs"]
mod fake;

use std::time::Duration;

use anyhow::Result;
use axum::Router;
use client::{call, get};
use fake::{Keys, TestResult, keys, new_run, result, result_rows};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::timeout;
use uuid::Uuid;
use wamn_sim::{Counters, RunHandle, RunStatus, admit, read_record};

const DELETE: &str = "/api/simulation/delete";
const DONE: Counters = Counters {
    trials: 1,
    replans: 11,
    skipped_replans: 0,
    only_schedules: 0,
    open_replans: None,
};

fn cancel_path(id: Uuid) -> String {
    format!("/api/simulation/{id}/cancel")
}

/// Starts a run after PostgreSQL has freed the lock of an earlier one.
async fn admit_next(pool: &PgPool) -> Result<RunHandle> {
    loop {
        match admit(pool, &new_run()).await {
            Err(error) if error.is_run_in_progress() => {}
            run => return Ok(run?),
        }
    }
}

/// Stores a run with results and returns its ID.
async fn completed(pool: &PgPool, keys: Keys) -> Result<Uuid> {
    let mut run = admit_next(pool).await?;
    run.finish(&result(keys), DONE).await?;
    Ok(run.run_id())
}

async fn runs(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM sim_run")
        .fetch_one(pool)
        .await
}

/// Reads a path of the same service, so the service keeps its cache.
async fn status(router: &Router, path: &str) -> Result<u16> {
    let reply = common::request_with_router(router.clone(), "GET", path, "", b"").await?;
    Ok(reply.status)
}

fn texts(ids: &[Uuid]) -> Vec<String> {
    ids.iter().map(Uuid::to_string).collect()
}

async fn delete(router: &Router, ids: &[Uuid]) -> Result<(u16, Value)> {
    let body = json!({"ids": texts(ids)}).to_string();
    let media = "application/json";
    let reply =
        common::request_with_router(router.clone(), "POST", DELETE, media, body.as_bytes()).await?;
    Ok((reply.status, serde_json::from_str(&reply.body)?))
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_cancel_answers_with_the_state_of_the_run(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    let detail = format!("/api/simulation/{id}");
    assert_eq!(
        get(&pool, &detail).await?["cancel_requested_at"],
        Value::Null
    );
    let mut times = Vec::new();
    for _ in 0..2 {
        assert_eq!(
            call(&pool, "POST", &cancel_path(id), &Value::Null, 202).await?,
            json!({"run_id": id.to_string(), "status": "running"})
        );
        let run = get(&pool, &detail).await?;
        assert_eq!(run["status"], "running");
        times.push(run["cancel_requested_at"].clone());
    }
    assert!(times[0].is_string());
    assert_eq!(times[0], times[1]);
    assert!(run.finish(&result(keys), DONE).await.is_err());
    assert_eq!(result_rows(&pool).await?, (0, 0));

    let completed = completed(&pool, keys).await?;
    for (id, status) in [(id, "canceled"), (completed, "completed")] {
        assert_eq!(
            call(&pool, "POST", &cancel_path(id), &Value::Null, 409).await?,
            json!({"code": "conflict", "run_id": id.to_string(), "status": status,
                   "message": format!("The simulation has already ended. Its status is {status}.")})
        );
    }
    let unknown = call(
        &pool,
        "POST",
        &cancel_path(Uuid::now_v7()),
        &Value::Null,
        404,
    )
    .await?;
    assert_eq!(
        unknown,
        json!({"code": "not_found", "message": "Unknown run."})
    );
    let path = "/api/simulation/first/cancel";
    call(&pool, "POST", path, &Value::Null, 400).await?;
    call(&pool, "GET", &cancel_path(id), &Value::Null, 405).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_cancel_of_a_run_without_a_process_ends_it_at_once(pool: PgPool) -> TestResult {
    let run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    drop(run);
    // PostgreSQL frees the lock of a dropped session a moment later. Until then the
    // process looks alive.
    timeout(Duration::from_secs(30), async {
        loop {
            let answer = call(&pool, "POST", &cancel_path(id), &Value::Null, 202).await?;
            if answer["status"] == "canceled" {
                return anyhow::Ok(());
            }
        }
    })
    .await??;
    assert_eq!(read_record(&pool, id).await?.status, RunStatus::Canceled);
    let _next = admit_next(&pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_delete_removes_all_runs_or_none(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let router = wamn_planning_api::router(pool.clone());
    let (one, two) = (completed(&pool, keys).await?, completed(&pool, keys).await?);
    let unknown = [Uuid::now_v7(), Uuid::now_v7()];
    let running = admit_next(&pool).await?;
    let (status, answer) =
        delete(&router, &[one, unknown[0], running.run_id(), unknown[1]]).await?;
    assert_eq!(status, 404);
    assert_eq!(
        answer,
        json!({"code": "not_found", "run_ids": texts(&unknown),
               "message": "2 of the simulations do not exist. Nothing was deleted."})
    );
    let (status, answer) = delete(&router, &[one, running.run_id()]).await?;
    assert_eq!(status, 409);
    assert_eq!(answer["run_ids"], json!([running.run_id().to_string()]));
    let many: Vec<_> = (0..101).map(|_| Uuid::now_v7()).collect();
    let (status, answer) = delete(&router, &many).await?;
    assert_eq!(status, 422);
    assert_eq!(answer["message"], "Send at most 100 different run IDs.");
    for body in [
        json!({"ids": []}),
        json!({"ids": ["first"]}),
        json!({"ids": [one.to_string()], "status": "failed"}),
        json!({}),
        json!([one.to_string()]),
    ] {
        call(&pool, "POST", DELETE, &body, 400).await?;
    }
    assert_eq!(runs(&pool).await?, 3);
    assert_eq!(result_rows(&pool).await?, (8, 4));

    // A repeated ID counts once.
    assert_eq!(
        delete(&router, &[one, two, one]).await?,
        (200, json!({"deleted": 2}))
    );
    assert_eq!(runs(&pool).await?, 1);
    assert_eq!(result_rows(&pool).await?, (0, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_deleted_run_is_unknown_also_with_a_full_cache(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let router = wamn_planning_api::router(pool.clone());
    // The service keeps the reports of eight runs.
    let mut ids = Vec::new();
    for _ in 0..9 {
        ids.push(completed(&pool, keys).await?);
    }
    let detail = |id: Uuid| format!("/api/simulation/{id}");
    for id in &ids {
        assert_eq!(status(&router, &detail(*id)).await?, 200);
    }
    // The first one is no longer in the cache, and the last one is.
    let (first, last) = (ids[0], ids[8]);
    assert_eq!(delete(&router, &[first, last]).await?.0, 200);
    // Another process deletes the second run.
    assert_eq!(wamn_sim::delete_runs(&pool, &[ids[1]]).await?, 1);
    for id in [first, ids[1], last] {
        assert_eq!(status(&router, &detail(id)).await?, 404);
        for table in ["sim_result", "sim_item_cost"] {
            let path = format!("/api/simulation/table/{table}?run={id}");
            assert_eq!(status(&router, &path).await?, 404);
        }
    }
    for id in &ids[2..8] {
        assert_eq!(status(&router, &detail(*id)).await?, 200);
    }
    Ok(())
}
