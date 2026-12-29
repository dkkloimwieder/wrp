//! Partial results and limits of the simulation API.

mod common;
#[path = "../../wamn-sim/tests/common/factory.rs"]
mod factory;

use factory::{Factory, TestResult, settings};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_sim::{RunStatus, read_run, start_run};

const CHECK: &str = "/api/simulation/check";
const RUN: &str = "/api/simulation/run";

async fn call(pool: &PgPool, path: &str, body: &[u8], status: u16) -> TestResult<Value> {
    let method = if body.is_empty() { "GET" } else { "POST" };
    let reply = common::request(pool, method, path, "application/json", body).await?;
    assert_eq!(reply.status, status, "{path} {}", reply.body);
    assert_eq!(reply.content_type, "application/json");
    Ok(serde_json::from_str(&reply.body)?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn running_cases_are_private_and_cancel_passes_a_write(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    sqlx::raw_sql(
        "CREATE FUNCTION pause_second() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_advisory_xact_lock(9082); RETURN NEW; END $$;
        CREATE TRIGGER pause_second BEFORE INSERT ON sim_result FOR EACH ROW
        WHEN (NEW.policy_number=2) EXECUTE FUNCTION pause_second()",
    )
    .execute(&pool)
    .await?;
    let mut gate = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(9082)")
        .execute(&mut *gate)
        .await?;
    let mut run = settings(12, &["a", "b", "c", "d", "e", "f", "g"]);
    run.threads = Some(1);
    let started = start_run(&pool, run.into()).await?;
    let id = started.run_id();
    let worker = tokio::spawn(started.complete(|_| {}));
    timeout(Duration::from_secs(30),async {
        loop {
            let ready:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_locks WHERE locktype='advisory' AND objid=9082 AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database())) AND EXISTS(SELECT FROM sim_run WHERE trials_done>0 AND status='running')").fetch_one(&pool).await?;
            if ready{return Ok::<_,sqlx::Error>(());}
            sleep(Duration::from_millis(30)).await;
        }
    }).await??;
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM sim_result")
        .fetch_one(&pool)
        .await?;
    assert_eq!(n, 1);
    let record = read_run(&pool, id).await?;
    assert_eq!(record.record.status, RunStatus::Running);
    assert!(record.results.is_none());
    let base = format!("/api/simulation/{id}");
    let answer = call(&pool, &base, &[], 200).await?;
    assert_eq!(answer["policies"][0]["results"], json!([]));
    let list = call(&pool, &format!("/api/simulation/metric?run={id}"), &[], 200).await?;
    assert_eq!(list["metrics"][0]["available"], false);
    for path in [
        "metric?metric=stock_value&by=policy&base_policy=1",
        "metric/distribution?metric=stock_value&count_by=trial&policy=1&limits=0,3,3",
        "item-check",
        "center-check",
    ] {
        call(&pool, &format!("{base}/{path}"), &[], 409).await?;
    }
    call(
        &pool,
        &format!("{base}/test"),
        br#"{"policy":1,"items":[]}"#,
        409,
    )
    .await?;
    for table in [
        "sim_result",
        "sim_item_cost",
        "sim_late_reason",
        "sim_late_line",
    ] {
        let page = call(
            &pool,
            &format!("/api/simulation/table/{table}?run={id}"),
            &[],
            200,
        )
        .await?;
        assert_eq!(page, json!({"rows":[],"total":0}));
    }
    let status = timeout(Duration::from_secs(5), wamn_sim::cancel_run(&pool, id)).await??;
    assert_eq!(status, RunStatus::Running);
    gate.commit().await?;
    let result = timeout(Duration::from_secs(15), worker).await??;
    assert!(result.is_err_and(|error| error.is_run_canceled()));
    assert_eq!(
        read_run(&pool, id).await?.record.status,
        RunStatus::Canceled
    );
    let tables:Vec<String>=sqlx::query_scalar("SELECT DISTINCT conrelid::regclass::text FROM pg_constraint WHERE confrelid='sim_run'::regclass").fetch_all(&pool).await?;
    for name in tables {
        let sql = format!("SELECT count(*) FROM {name}");
        assert_eq!(
            sqlx::query_scalar::<_, i64>(AssertSqlSafe(sql))
                .fetch_one(&pool)
                .await?,
            0,
            "{name}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn request_size_boundary(pool: PgPool) -> TestResult {
    let mut body = b"{}".to_vec();
    body.resize(16 * 1024 * 1024 + 1, b' ');
    let test = format!("/api/simulation/{}/test", Uuid::nil());
    for (path, small) in [(RUN, 422), (CHECK, 200), (&test, 400)] {
        call(&pool, path, &body[..body.len() - 1], small).await?;
        let error = call(&pool, path, &body, 413).await?;
        assert_eq!(error["message"], "The request body is too large.");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn check_one_thousand_cases_and_refuse_excess_work(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let policies: Vec<_> = (1..=1000)
        .map(|n| json!({"name":format!("p{n}"),"display_horizon_days":40}))
        .collect();
    let mut run = json!({"start_date":"2026-01-05","warm_up_days":0,"days":12,"max_extra_days":0,"policies":policies});
    let answer = timeout(
        Duration::from_secs(30),
        call(&pool, CHECK, &serde_json::to_vec(&run)?, 200),
    )
    .await??;
    assert_eq!(answer["can_start"], true, "{}", answer["errors"]);
    assert_eq!(answer["cases"].as_array().map(Vec::len), Some(1000));
    run["policies"][999]["name"] = json!("p1");
    let answer = call(&pool, RUN, &serde_json::to_vec(&run)?, 422).await?;
    assert!(answer.to_string().contains("policies[999].name"));
    run["policies"][999]["name"] = json!("p1000");
    run["days"] = json!(3650);
    run["trials"] = json!(1000);
    for (path, status) in [(RUN, 422), (CHECK, 200)] {
        let error = call(&pool, path, &serde_json::to_vec(&run)?, status).await?;
        assert!(
            error
                .to_string()
                .contains("3650000000. The limit is 200800000."),
            "{error}"
        );
    }
    run["policies"] = json!([{"name":"base"}]);
    run["conditions"] = json!(
        (1..=1001)
            .map(|n| json!({"name":format!("c{n}")}))
            .collect::<Vec<_>>()
    );
    let error = call(&pool, RUN, &serde_json::to_vec(&run)?, 422).await?;
    assert!(
        error.to_string().contains("1001 cases. The limit is 1000."),
        "{error}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn paired_lists_count_distinct_cases_before_expansion(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let values = (0..999).collect::<Vec<_>>();
    let mut run = json!({"start_date":"2026-01-05","warm_up_days":0,"days":1,"max_extra_days":0,
    "policies":[{"name":"base","display_horizon_days":40}],
    "vary_combinations":true,"vary":[
        {"place":"policy","setting":"max_days_early","values":values},
        {"place":"policy","setting":"replan_days","values":(1..=999).collect::<Vec<_>>()}
    ]});
    let error = call(&pool, RUN, &serde_json::to_vec(&run)?, 422).await?;
    assert!(
        error
            .to_string()
            .contains("998001 cases. The limit is 1000."),
        "{error}"
    );
    run["vary"][0]["values"] = json!(vec![0; 999]);
    run["vary"][1]["values"] = json!([1, 2]);
    let checked = call(&pool, CHECK, &serde_json::to_vec(&run)?, 200).await?;
    assert_eq!(checked["can_start"], true, "{}", checked["errors"]);
    assert_eq!(checked["left_out"], 1997);
    assert_eq!(checked["cases"].as_array().map(Vec::len), Some(2));
    Ok(())
}
