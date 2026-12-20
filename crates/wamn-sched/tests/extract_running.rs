mod common;

use chrono::{DateTime, Utc};
use common::{Fixture, SchedFixture, at};
use sched_core::SchedTime;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{RunOptions, RunType, extract, run};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn job(pool: &PgPool) -> sqlx::Result<(Fixture, Uuid, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let wo = f
        .work_order("WO", f.item("part").await?, 1, 0, -1, 1)
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(pool)
        .await?;
    let cal = s.calendar("shift").await?;
    s.exception(cal, at(-1), at(4), true).await?;
    s.execution(wo.operation, "E", at(-1)).await?;
    let resource = s
        .resource("center", cal, "work_center", Some(f.site.work_center))
        .await?;
    Ok((f, wo.operation, resource))
}

fn options(f: &Fixture) -> RunOptions {
    RunOptions {
        run_type: RunType::Authoritative,
        extract: SchedFixture { base: f }.options(),
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn fail_fast_checks_only_unstarted_steps(pool: PgPool) -> TestResult {
    let (f, op, _) = job(&pool).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = NULL")
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO work_order_operation
             (work_order_id, line_number, number, type_id, status_id, work_center_id)
         SELECT work_order_id, 20, 'later', type_id, status_id, work_center_id
         FROM work_order_operation WHERE id = $1",
    )
    .bind(op)
    .execute(&pool)
    .await?;
    let mut options = SchedFixture { base: &f }.options();
    options.fail_fast = true;
    let err = extract(&pool, &options)
        .await
        .err()
        .ok_or("expected extraction to fail")?;
    assert!(
        err.is_invalid_duration() && err.to_string().contains("later"),
        "{err}"
    );
    sqlx::query("UPDATE work_order_operation SET run_rate = 1 WHERE number = 'later'")
        .execute(&pool)
        .await?;
    let data = extract(&pool, &options).await?;
    assert!(data.warnings.is_empty());
    assert_eq!(data.snapshot.orders[0].operations.len(), 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_open_executions_started_by_the_snapshot_exclude_work(pool: PgPool) -> TestResult {
    let (f, op, _) = job(&pool).await?;
    let s = SchedFixture { base: &f };
    s.execution(op, "A", at(0)).await?;
    s.execution(op, "future", at(1)).await?;
    sqlx::query("UPDATE production_execution SET ended_at = $1 WHERE number = 'E'")
        .bind(at(0))
        .execute(&pool)
        .await?;
    assert!(
        extract(&pool, &s.options())
            .await?
            .snapshot
            .orders
            .is_empty()
    );
    sqlx::query("UPDATE production_execution_operation SET ended_at = $1 WHERE number = 'A'")
        .bind(at(0))
        .execute(&pool)
        .await?;
    let data = extract(&pool, &s.options()).await?;
    assert_eq!(data.snapshot.orders[0].operations.len(), 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn wrong_execution_unit_ejects_the_order_only_after_the_execution_ends(
    pool: PgPool,
) -> TestResult {
    let (f, op, _) = job(&pool).await?;
    sqlx::query("UPDATE production_execution_operation SET uom_id = $1, completed_quantity = 1")
        .bind(f.units("weight").await?.0)
        .execute(&pool)
        .await?;
    let mut opts = options(&f);
    opts.extract.fail_fast = true;
    let open = extract(&pool, &opts.extract).await?;
    assert!(open.snapshot.orders.is_empty() && open.ejected_orders.is_empty());

    // The reported completion would otherwise leave no work.
    sqlx::query("UPDATE production_execution_operation SET ended_at = $1")
        .bind(at(0))
        .execute(&pool)
        .await?;
    let err = run(&pool, &opts).await.err().ok_or("expected failure")?;
    assert!(err.is_wrong_uom());
    assert_eq!(
        err.to_string(),
        "order test-WO, operation test-WO-10 uses a unit outside the item's quantity family"
    );

    opts.extract.fail_fast = false;
    let outcome = run(&pool, &opts).await?;
    assert_eq!(outcome.counts.orders, 1);
    assert_eq!(outcome.counts.operations, 1);
    assert_eq!(outcome.counts.exceptions, 1);
    assert_eq!(outcome.counts.bookings, 0);
    assert_eq!(outcome.counts.load_rows, 0);
    let reason: String = sqlx::query_scalar(
        "SELECT m.reason FROM sched_exception_message m
         JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id, s.id)
             = (m.sched_run_id, m.sched_order_id, m.operation_schedule_id)
         WHERE m.sched_run_id = $1 AND s.work_order_operation_id = $2
           AND s.status = 'unscheduled' AND s.status_reason = 'invalid_data'
           AND m.exception_type = 'invalid_data'",
    )
    .bind(outcome.run_id)
    .bind(op)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        reason,
        "production_execution_operation.uom_id is test-weight-each. It must belong to the item's quantity family."
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn wrong_execution_unit_writes_the_same_rows_on_both_runs(pool: PgPool) -> TestResult {
    let (f, op, _) = job(&pool).await?;
    SchedFixture { base: &f }.execution(op, "F", at(0)).await?;
    let (each, case) = f.units("weight").await?;
    sqlx::query(
        "UPDATE production_execution_operation SET ended_at = started_at,
             uom_id = CASE WHEN number = 'E' THEN $1::uuid ELSE $2 END",
    )
    .bind(each)
    .bind(case)
    .execute(&pool)
    .await?;
    let opts = options(&f);
    let mut results = Vec::new();
    for _ in 0..2 {
        let outcome = run(&pool, &opts).await?;
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT jsonb_build_array(
                 to_jsonb(o) - 'id' - 'sched_run_id',
                 to_jsonb(s) - 'id' - 'sched_run_id' - 'sched_order_id',
                 to_jsonb(m) - 'id' - 'sched_run_id' - 'sched_order_id' - 'operation_schedule_id')::text
             FROM sched_order o
             JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id) = (o.sched_run_id, o.id)
             JOIN sched_exception_message m ON (m.sched_run_id, m.sched_order_id, m.operation_schedule_id)
                 = (s.sched_run_id, s.sched_order_id, s.id)
             WHERE o.sched_run_id = $1 ORDER BY m.id",
        )
        .bind(outcome.run_id)
        .fetch_all(&pool)
        .await?;
        assert_eq!(rows.len(), 2);
        results.push(rows);
    }
    assert_eq!(results[0], results[1]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn running_first_step_leaves_the_same_resource_free_at_snapshot(pool: PgPool) -> TestResult {
    let (f, op, resource) = job(&pool).await?;
    let second: Uuid = sqlx::query_scalar(
        "INSERT INTO work_order_operation
             (work_order_id, line_number, number, type_id, status_id, work_center_id, run_rate)
         SELECT work_order_id, 20, 'later', type_id, status_id, work_center_id, 1
         FROM work_order_operation WHERE id = $1 RETURNING id",
    )
    .bind(op)
    .fetch_one(&pool)
    .await?;
    let opts = options(&f);
    let data = extract(&pool, &opts.extract).await?;
    let outcome = run(&pool, &opts).await?;
    assert_eq!(
        data.snapshot.calendars[0].intervals[0].start_at,
        SchedTime(0)
    );
    let steps = &data.snapshot.orders[0].operations;
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].line_number, 20);
    let rows: Vec<(Uuid, String, DateTime<Utc>, Uuid)> = sqlx::query_as(
        "SELECT s.work_order_operation_id, s.status, s.scheduled_start_at, b.resource_id
         FROM sched_operation_schedule s LEFT JOIN sched_resource_booking b
           ON (b.sched_run_id, b.operation_schedule_id) = (s.sched_run_id, s.id)
         WHERE s.sched_run_id = $1",
    )
    .bind(outcome.run_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        rows,
        [(
            second,
            "scheduled".into(),
            opts.extract.snapshot_at,
            resource
        )]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn running_only_order_is_absent_from_snapshot_and_results(pool: PgPool) -> TestResult {
    let (f, _, _) = job(&pool).await?;
    let opts = options(&f);
    let outcome = run(&pool, &opts).await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM sched_order WHERE sched_run_id = $1")
        .bind(outcome.run_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
    assert!(
        extract(&pool, &opts.extract)
            .await?
            .snapshot
            .orders
            .is_empty()
    );
    Ok(())
}
