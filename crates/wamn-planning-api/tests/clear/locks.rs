use std::time::Duration;

use anyhow::{Context, Result};
use mrp_core::fixture::day;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::time::{sleep, timeout};
use wamn_sim::{check_settings, complete_settings, parse_settings, start_data, start_run};

use super::factory::{DISPLAY, Factory, TestResult};
use super::{MRP, SCHEDULE, SNAPSHOT, demo, post};

/// Longest time of one step that waits for another session.
const PATIENCE: Duration = Duration::from_secs(30);

fn settings() -> Value {
    json!({
        "start_date": day(0), "warm_up_days": 0, "days": 5, "max_extra_days": 0, "threads": 1,
        "policies": [{"name": "base", "display_horizon_days": DISPLAY}]
    })
}

/// Waits until another session wants this lock on a table and does not have it.
pub async fn wanted(pool: &PgPool, table: &str, mode: &str) -> Result<()> {
    let wait = async {
        loop {
            let waits: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted AND mode = $2
                    AND relation = $1::text::regclass
                    AND database = (SELECT oid FROM pg_database
                                    WHERE datname = current_database()))",
            )
            .bind(table)
            .bind(mode)
            .fetch_one(pool)
            .await?;
            if waits {
                return Ok(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(PATIENCE, wait)
        .await
        .with_context(|| format!("nobody waits for {table}"))?
}

/// Waits until another session wants any lock on a table and does not have it.
pub async fn wanted_any(pool: &PgPool, table: &str) -> Result<()> {
    let wait = async {
        loop {
            let waits: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                    AND relation = $1::text::regclass
                    AND database = (SELECT oid FROM pg_database
                                    WHERE datname = current_database()))",
            )
            .bind(table)
            .fetch_one(pool)
            .await?;
            if waits {
                return anyhow::Ok(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(PATIENCE, wait).await?
}

/// Takes the lock that nobody can share.
pub async fn hold(pool: &PgPool, table: &str) -> Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin().await?;
    let sql = format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Runs a read while a deletion holds its first lock. The read must wait for its end.
async fn after_deletion<T, E: Into<anyhow::Error>>(
    pool: &PgPool,
    read: impl Future<Output = Result<T, E>>,
) -> Result<T> {
    let mut deletion = hold(pool, "mrp_run").await?;
    let release = async {
        wanted(pool, "mrp_run", "AccessShareLock").await?;
        sqlx::query("UPDATE mrp_planning_control SET last_firming_seq = last_firming_seq + 1")
            .execute(&mut *deletion)
            .await?;
        deletion.commit().await?;
        anyhow::Ok(())
    };
    let (read, released) = tokio::join!(read, release);
    released?;
    read.map_err(Into::into)
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_read_of_start_data_waits_for_a_deletion(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let document = settings();
    let options = wamn_mrp::ExtractOptions::new(SNAPSHOT.parse()?);
    let extracted = after_deletion(&pool, wamn_mrp::extract(&pool, &options)).await?;
    // The read sees the state after the deletion and not the state of its begin.
    assert_eq!(extracted.base_firming_seq, 1);

    let options = wamn_sched::ExtractOptions {
        snapshot_at: SNAPSHOT.parse()?,
        horizon_end_at: "2026-02-05T00:00:00Z".parse()?,
        capacity_mode: sched_core::CapacityMode::Finite,
        direction: sched_core::Direction::Forward,
        material_mode: sched_core::MaterialConstraintMode::On,
        supply_links: None,
        material_scope: wamn_sched::MaterialScope::Operation,
        max_days_early: 0,
        priority_policy: sched_core::PriorityPolicy::DueDate,
        fail_fast: false,
        mrp_run_id: None,
    };
    after_deletion(&pool, wamn_sched::extract(&pool, &options)).await?;
    let complete = complete_settings(&pool, parse_settings(&document)?).await?;
    after_deletion(&pool, start_data(&pool, &complete)).await?;
    after_deletion(&pool, check_settings(&pool, &document)).await?;
    let run = start_run(&pool, parse_settings(&document)?);
    let run = after_deletion(&pool, run).await?;
    // The calculation reads the data again.
    after_deletion(&pool, run.complete(|_| ())).await?;
    Ok(())
}

// Test 32 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_check_gives_way_to_a_deletion(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    // The check stands in its read, as a check of a large catalog.
    let reads = hold(&pool, "sales_order").await?;
    let check = post(&pool, "/api/simulation/check", settings(), 409);
    let deletion = async {
        wanted(&pool, "sales_order", "AccessShareLock").await?;
        let deletion = hold(&pool, "mrp_run");
        let release = async {
            sleep(Duration::from_secs(3)).await;
            reads.rollback().await?;
            anyhow::Ok(())
        };
        let (deletion, released) = tokio::join!(deletion, release);
        released?;
        deletion?.rollback().await?;
        anyhow::Ok(())
    };
    let (answer, deleted) = timeout(PATIENCE, async { tokio::join!(check, deletion) }).await?;
    deleted?;
    assert_eq!(
        answer?,
        json!({"code": "conflict",
               "message": "The data is being deleted. Check again in a moment."})
    );
    Ok(())
}

// The error is a part of test 21 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_without_its_row_gives_a_clear_answer(pool: PgPool) -> TestResult {
    demo(&pool).await?;
    let plan = json!({"snapshot_at": SNAPSHOT});
    let stopped = json!({"code": "conflict",
        "message": "The run was stopped, because its data was deleted."});
    for (path, table) in [(MRP, "mrp_run"), (SCHEDULE, "sched_run")] {
        post(&pool, MRP, plan.clone(), 200).await?;
        let reads = hold(&pool, "item").await?;
        let run = post(&pool, path, plan.clone(), 409);
        let delete = async {
            wanted(&pool, "item", "AccessShareLock").await?;
            let sql = format!("DELETE FROM {table} WHERE status = 'running'");
            let deleted = sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&pool).await?;
            assert_eq!(deleted.rows_affected(), 1);
            reads.rollback().await?;
            anyhow::Ok(())
        };
        let (answer, deleted) = tokio::join!(run, delete);
        deleted?;
        assert_eq!(answer?, stopped);
    }
    Ok(())
}
