mod common;

use anyhow::{Context, Result};
use common::{Fixture, SchedFixture, at};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use wamn_sched::{RunOptions, RunStatus, RunType, extract, run};

fn options(f: &Fixture) -> RunOptions {
    RunOptions {
        extract: SchedFixture { base: f }.options(),
        run_type: RunType::Authoritative,
    }
}

async fn machine(f: &Fixture) -> Result<Uuid> {
    let s = SchedFixture { base: f };
    let calendar = s.calendar("shift").await?;
    s.exception(calendar, at(0), at(4), true).await?;
    Ok(
        s.resource("lathe", calendar, "work_center", Some(f.site.work_center))
            .await?,
    )
}

async fn pair(pool: &PgPool) -> Result<Fixture> {
    let f = Fixture::new(pool.clone()).await?;
    machine(&f).await?;
    let item = f.item("part").await?;
    f.work_order("good", item, 1, 0, 0, 2).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(pool)
        .await?;
    f.work_order("bad", item, 3, 1, 0, 2).await?;
    Ok(f)
}

#[sqlx::test(migrations = "../../migrations")]
async fn fail_fast_preserves_the_original_error_and_writes_no_results(pool: PgPool) -> Result<()> {
    let f = pair(&pool).await?;
    let mut opts = options(&f);
    opts.extract.fail_fast = true;
    let err = run(&pool, &opts).await.err().context("expected failure")?;
    assert!(err.is_invalid_duration());
    assert_eq!(
        err.to_string(),
        "invalid duration for order work:test-bad, operation test-bad-10: missing run rate"
    );
    let message: String = sqlx::query_scalar(
        "SELECT error_message FROM sched_run WHERE status = 'failed' AND fail_fast
         AND NOT EXISTS (SELECT FROM sched_order)
         AND NOT EXISTS (SELECT FROM sched_operation_schedule)
         AND NOT EXISTS (SELECT FROM sched_resource_booking)
         AND NOT EXISTS (SELECT FROM sched_capacity_load)
         AND NOT EXISTS (SELECT FROM sched_exception_message)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(message, err.to_string());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn publishes_valid_work_without_booking_or_loading_ejected_work(pool: PgPool) -> Result<()> {
    let f = pair(&pool).await?;
    let opts = options(&f);
    let data = extract(&pool, &opts.extract).await?;
    assert_eq!(data.snapshot.orders.len(), 1);
    assert_eq!(data.snapshot.orders[0].durable_key, "work:test-good");
    let outcome = run(&pool, &opts).await?;
    assert_eq!(outcome.status, RunStatus::Published);
    assert_eq!(
        outcome.counts,
        wamn_sched::PersistSummary {
            orders: 2,
            operations: 2,
            bookings: 1,
            load_rows: 1,
            exceptions: 1,
            transfers: 0,
            late_transfers: 0,
        }
    );
    let load: i64 = sqlx::query_scalar("SELECT load_s FROM sched_capacity_load")
        .fetch_one(&pool)
        .await?;
    assert_eq!(load, 3600);
    let booked: String = sqlx::query_scalar(
        "SELECT o.durable_key FROM sched_order o
         JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id) = (o.sched_run_id, o.id)
         JOIN sched_resource_booking b ON (b.sched_run_id, b.operation_schedule_id) = (s.sched_run_id, s.id)
         WHERE s.status = 'scheduled'",
    ).fetch_one(&pool).await?;
    assert_eq!(booked, "work:test-good");
    let reason: String = sqlx::query_scalar(
        "SELECT m.reason FROM sched_order o JOIN work_order w ON w.id = o.work_order_id
         JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id) = (o.sched_run_id, o.id)
         JOIN work_order_operation op ON op.id = s.work_order_operation_id
         JOIN sched_exception_message m ON (m.sched_run_id, m.operation_schedule_id) = (s.sched_run_id, s.id)
         WHERE o.durable_key = 'work:test-bad' AND o.qty = 3 AND o.due_at = w.required_completion_at
           AND o.earliest_start_at IS NULL
           AND op.work_order_id = w.id AND s.line_number = 10 AND s.status = 'unscheduled'
           AND s.status_reason = 'invalid_data' AND s.scheduled_start_at IS NULL
           AND s.scheduled_end_at IS NULL AND s.setup_s = 0 AND s.run_s = 0 AND s.late_s = 0
           AND m.exception_type = 'invalid_data' AND m.occur_at IS NULL AND m.resource_id IS NULL",
    ).fetch_one(&pool).await?;
    assert_eq!(
        reason,
        "work_order_operation.run_rate is missing. The operation has no fixed_run_s."
    );
    Ok(())
}

async fn two_steps(pool: &PgPool) -> Result<Fixture> {
    let f = Fixture::new(pool.clone()).await?;
    machine(&f).await?;
    f.work_order("job", f.item("part").await?, 1, 0, 0, 2)
        .await?;
    sqlx::query(
        "INSERT INTO work_order_operation
            (work_order_id, line_number, number, type_id, status_id, work_center_id, quantity)
         SELECT work_order_id, n, 'step-' || n, type_id, status_id, work_center_id, qty
         FROM work_order_operation CROSS JOIN (VALUES (5,0), (20,1)) v(n,qty)",
    )
    .execute(pool)
    .await?;
    Ok(f)
}

async fn messages(
    pool: &PgPool,
    run_id: Uuid,
) -> sqlx::Result<Vec<(Option<i32>, String, Option<Uuid>)>> {
    sqlx::query_as(
        "SELECT s.line_number, m.reason, m.resource_id FROM sched_exception_message m
         JOIN sched_order o ON (o.sched_run_id, o.id) = (m.sched_run_id, m.sched_order_id)
         LEFT JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id, s.id)
             = (m.sched_run_id, m.sched_order_id, m.operation_schedule_id)
         WHERE m.sched_run_id = $1 AND m.exception_type = 'invalid_data'
           AND (m.operation_schedule_id IS NULL OR s.status_reason = 'invalid_data')
         ORDER BY m.id",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn reports_both_faulty_operations_and_skips_finished_steps(pool: PgPool) -> Result<()> {
    let f = two_steps(&pool).await?;
    let outcome = run(&pool, &options(&f)).await?;
    assert_eq!(outcome.counts.operations, 2);
    let rows = messages(&pool, outcome.run_id).await?;
    assert_eq!(
        rows.iter().map(|r| r.0).collect::<Vec<_>>(),
        [Some(10), Some(20)]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn header_fault_is_reported_once_on_the_order(pool: PgPool) -> Result<()> {
    let f = two_steps(&pool).await?;
    sqlx::raw_sql(
        "UPDATE work_order SET required_completion_at = 'infinity';
                   UPDATE work_order_operation SET run_rate = 1;",
    )
    .execute(&pool)
    .await?;
    let outcome = run(&pool, &options(&f)).await?;
    assert_eq!(outcome.counts.operations, 2);
    let rows = messages(&pool, outcome.run_id).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(outcome.counts.exceptions, 1);
    assert_eq!(rows[0].0, None);
    assert!(
        rows[0]
            .1
            .starts_with("work_order.required_completion_at is infinity.")
    );
    let due: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT due_at FROM sched_order")
        .fetch_one(&pool)
        .await?;
    assert_eq!(due, at(4));

    let op = sqlx::query_scalar("SELECT id FROM work_order_operation WHERE line_number = 10")
        .fetch_one(&pool)
        .await?;
    SchedFixture { base: &f }
        .execution(op, "started", at(0))
        .await?;
    let outcome = run(&pool, &options(&f)).await?;
    let remaining = messages(&pool, outcome.run_id).await?;
    assert_eq!(outcome.counts.operations, 1);
    assert_eq!(remaining, rows);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn configuration_errors_still_fail_the_run_even_with_a_bad_rate(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    f.work_order("job", f.item("part").await?, 1, 0, 0, 2)
        .await?;
    let opts = options(&f);
    assert!(
        run(&pool, &opts)
            .await
            .is_err_and(|e| e.is_missing_resource())
    );
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    assert!(
        run(&pool, &opts)
            .await
            .is_err_and(|e| e.is_missing_resource())
    );
    machine(&f).await?;
    sqlx::query("UPDATE shift_calendar SET active = false")
        .execute(&pool)
        .await?;
    assert!(
        run(&pool, &opts)
            .await
            .is_err_and(|e| e.is_missing_calendar())
    );
    let failed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sched_run WHERE status = 'failed' AND NOT fail_fast",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(failed, 3);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ejected_advisory_orders_reference_the_bom_operation(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let mut opts = options(&f);
    opts.extract.mrp_run_id = Some(SchedFixture { base: &f }.advisory_run().await?);
    machine(&f).await?;
    sqlx::query("UPDATE bom_operation SET run_rate = 0.0000001")
        .execute(&pool)
        .await?;
    let outcome = run(&pool, &opts).await?;
    assert_eq!(outcome.counts.exceptions, 2);
    let rows: Vec<(bool, bool)> = sqlx::query_as(
        "SELECT o.firm_planned_order_id IS NOT NULL, o.planned_order_id IS NOT NULL
         FROM sched_order o
         JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id) = (o.sched_run_id, o.id)
         JOIN bom_operation b ON b.id = s.bom_operation_id
         JOIN sched_exception_message m ON (m.sched_run_id, m.operation_schedule_id) = (s.sched_run_id, s.id)
         WHERE s.status_reason = 'invalid_data' AND o.earliest_start_at IS NOT NULL
           AND m.reason = 'bom_operation.run_rate is 0.0000001. It must be positive after it is cut to 6 decimal places.'
         ORDER BY o.durable_key",
    ).fetch_all(&pool).await?;
    assert_eq!(rows, [(true, false), (false, true)]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn wrong_operation_unit_ejects_even_when_built_covers_target(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    machine(&f).await?;
    f.work_order("job", f.item("part").await?, 1, 1, 0, 2)
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1, uom_id = $1")
        .bind(f.units("weight").await?.0)
        .execute(&pool)
        .await?;

    let outcome = run(&pool, &options(&f)).await?;
    assert_eq!(outcome.counts.operations, 1);
    let rows = messages(&pool, outcome.run_id).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, Some(10));
    assert!(
        rows[0]
            .1
            .starts_with("work_order_operation.uom_id is test-weight-each.")
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn wrong_execution_unit_is_reported_before_conversion_overflows(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    machine(&f).await?;
    let job = f
        .work_order("job", f.item("part").await?, 1, 0, 0, 2)
        .await?;
    SchedFixture { base: &f }
        .execution(job.operation, "E", at(0))
        .await?;
    f.units("weight").await?;
    sqlx::raw_sql(
        "UPDATE work_order_operation SET run_rate = 1;
         UPDATE unit_of_measure SET conversion_rate = 1e131071 WHERE code = 'test-weight-case';
         UPDATE production_execution_operation SET ended_at = started_at, completed_quantity = 10,
             uom_id = (SELECT id FROM unit_of_measure WHERE code = 'test-weight-case');",
    )
    .execute(&pool)
    .await?;

    let mut opts = options(&f);
    opts.extract.fail_fast = true;
    let err = run(&pool, &opts).await.err().context("expected failure")?;
    assert!(err.is_wrong_uom(), "{err}");

    opts.extract.fail_fast = false;
    let id = run_twice(&pool, &opts).await?;
    assert_eq!(
        messages(&pool, id).await?,
        [(
            Some(10),
            "production_execution_operation.uom_id is test-weight-case. It must belong to the item's quantity family.".into(),
            None
        )]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn undecodable_remaining_quantity_fails_the_run_with_fail_fast_off(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    machine(&f).await?;
    f.work_order("job", f.item("part").await?, 1, 0, 0, 2)
        .await?;
    sqlx::raw_sql(
        "UPDATE unit_of_measure SET conversion_rate = 1e40 WHERE code = 'test-units-case';
         UPDATE work_order SET uom_id = (SELECT id FROM unit_of_measure WHERE code = 'test-units-case');
         UPDATE work_order_operation SET run_rate = 1, quantity = NULL;",
    )
    .execute(&pool)
    .await?;

    let err = run(&pool, &options(&f))
        .await
        .err()
        .context("expected quantity error")?;
    assert!(err.is_invalid_quantity());
    let message: String = sqlx::query_scalar(
        "SELECT error_message FROM sched_run WHERE status = 'failed' AND NOT fail_fast",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(message, "invalid quantity for test-job-10");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_order_fault_ejects_the_order(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    f.work_order("job", f.item("part").await?, 1, 0, 0, 2)
        .await?;
    machine(&f).await?;
    f.units("weight").await?;
    sqlx::raw_sql(
        "ALTER TABLE sched_work_order_operation_policy
             DROP CONSTRAINT sched_work_order_operation_policy_fixed_run_s_check,
             DROP CONSTRAINT sched_work_order_operation_policy_queue_s_check,
             DROP CONSTRAINT sched_work_order_operation_policy_move_s_check,
             DROP CONSTRAINT sched_work_order_operation_policy_wait_s_check;
         ALTER TABLE sched_work_order_operation_resource_req
             DROP CONSTRAINT sched_work_order_operation_resource_req_quantity_check,
             DROP CONSTRAINT sched_work_order_operation_resource_req_phase_check,
             DROP CONSTRAINT sched_work_order_operation_resource_req_assignment_policy_check;
         UPDATE unit_of_measure SET conversion_rate = 1e40 WHERE code = 'test-weight-case';
         INSERT INTO sched_capability VALUES (uuidv7(), 'saw', 'Saw'), (uuidv7(), 'cut', 'Cut');
         INSERT INTO sched_work_order_operation_policy (work_order_operation_id)
             SELECT id FROM work_order_operation;
         INSERT INTO sched_work_order_operation_resource_req
             (id, work_order_operation_id, line_number, resource_id, is_primary)
             SELECT uuidv7(), o.id, 7, r.id, true FROM work_order_operation o CROSS JOIN sched_resource r;",
    ).execute(&pool).await?;
    let opts = options(&f);
    let step = "work_order_operation";
    let policy = "sched_work_order_operation_policy";
    let req = "sched_work_order_operation_resource_req";
    let negative_quantity = "is_primary = false, quantity = -1";
    let cases = [
        (step, "run_rate = NULL", "run_rate is missing"),
        (step, "run_rate = 0.0000001", "run_rate is 0.0000001"),
        (step, "run_rate = 'NaN'", "run_rate is NaN"),
        (step, "run_rate = 'Infinity'", "run_rate is Infinity"),
        (step, "setup_time = -0.1", "setup_time is -0.1"),
        (step, "setup_time = 'NaN'", "setup_time is NaN"),
        (
            step,
            "setup_time = 18446744073709551616",
            "setup_time is 18446744073709551616",
        ),
        (policy, "fixed_run_s = -1", "fixed_run_s is -1"),
        (policy, "queue_s = -2", "queue_s is -2"),
        (policy, "move_s = -3", "move_s is -3"),
        (policy, "wait_s = -4", "wait_s is -4"),
        (req, negative_quantity, "quantity is -1"),
        (req, "phase = 'bad'", "phase is bad"),
        (req, "assignment_policy = 'bad'", "assignment_policy is bad"),
        (
            "work_order",
            "required_completion_at = 'infinity'",
            "required_completion_at is infinity",
        ),
        (
            step,
            "planned_start_at = '-infinity'",
            "planned_start_at is -infinity",
        ),
        (
            "work_order",
            "uom_id = (SELECT id FROM unit_of_measure WHERE code = 'test-weight-case')",
            "uom_id is test-weight-case",
        ),
        (
            step,
            "uom_id = (SELECT id FROM unit_of_measure WHERE code = 'test-weight-case')",
            "uom_id is test-weight-case",
        ),
        (
            "sched_work_order_operation_req_capability",
            "filter",
            "capability_id is cut, saw",
        ),
    ];
    for (table, change, fault) in cases {
        sqlx::raw_sql(
            "DELETE FROM sched_work_order_operation_req_capability;
             UPDATE sched_work_order_operation_resource_req SET is_primary = true, quantity = 1,
                 phase = 'setup_and_run', assignment_policy = 'same_resource';
             UPDATE sched_work_order_operation_policy SET fixed_run_s = NULL, queue_s = 0, move_s = 0, wait_s = 0;
             UPDATE work_order SET required_completion_at = NULL,
                 uom_id = (SELECT id FROM unit_of_measure WHERE code = 'test-units-each');
             UPDATE work_order_operation SET run_rate = 1, setup_time = NULL,
                 uom_id = (SELECT id FROM unit_of_measure WHERE code = 'test-units-each'),
                 planned_start_at = NULL, quantity = NULL;",
        ).execute(&pool).await?;
        if change == "filter" {
            sqlx::query("INSERT INTO sched_work_order_operation_req_capability
                         SELECT r.id, c.id FROM sched_work_order_operation_resource_req r CROSS JOIN sched_capability c")
                .execute(&pool).await?;
        } else {
            sqlx::query(AssertSqlSafe(format!("UPDATE {table} SET {change}")))
                .execute(&pool)
                .await?;
        }
        let outcome = run(&pool, &opts)
            .await
            .with_context(|| format!("{table}: {change}"))?;
        let rows = messages(&pool, outcome.run_id).await?;
        if change == negative_quantity {
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1].0, Some(10));
            assert!(rows[1].1.contains("0 primary lines"));
        } else {
            assert_eq!(rows.len(), 1, "{change}: {rows:?}");
        }
        assert_eq!(rows[0].0, (table != "work_order").then_some(10), "{change}");
        let reason = &rows[0].1;
        assert!(
            reason.starts_with(&format!("{table}.{fault}.")),
            "{change}: {reason}"
        );
        if table.contains("_req") {
            assert!(reason.contains("line 7"), "{reason}");
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn independent_faults_and_ejected_rows_repeat_in_durable_order(pool: PgPool) -> Result<()> {
    let f = two_steps(&pool).await?;
    f.work_order("A", f.item("other").await?, 1, 0, 0, 1)
        .await?;
    sqlx::raw_sql(
        "UPDATE work_order SET required_completion_at = 'infinity' WHERE number = 'test-job';
         UPDATE work_order_operation SET setup_time = -1 WHERE number = 'test-job-10';
         INSERT INTO sched_work_order_operation_resource_req
             (id, work_order_operation_id, line_number, resource_id)
         SELECT uuidv7(), o.id, n, r.id FROM work_order_operation o CROSS JOIN sched_resource r
         CROSS JOIN (VALUES (9), (3)) v(n) WHERE o.number = 'test-job-10';
         INSERT INTO sched_capability VALUES (uuidv7(), 'cut', 'Cut');
         INSERT INTO sched_work_order_operation_req_capability
             SELECT r.id, c.id FROM sched_work_order_operation_resource_req r CROSS JOIN sched_capability c;",
    ).execute(&pool).await?;
    let mut results = Vec::new();
    for _ in 0..2 {
        let outcome = run(&pool, &options(&f)).await?;
        let rows: Vec<(String, Option<i32>, String, String)> = sqlx::query_as(
            "SELECT o.durable_key, s.line_number, m.reason,
                    jsonb_build_array(to_jsonb(o) - 'id' - 'sched_run_id',
                                      to_jsonb(s) - 'id' - 'sched_run_id' - 'sched_order_id',
                                      to_jsonb(m) - 'id' - 'sched_run_id' - 'sched_order_id' - 'operation_schedule_id')::text
             FROM sched_order o
             JOIN sched_exception_message m ON (m.sched_run_id, m.sched_order_id) = (o.sched_run_id, o.id)
             LEFT JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id, s.id)
                 = (m.sched_run_id, m.sched_order_id, m.operation_schedule_id)
             WHERE o.sched_run_id = $1 ORDER BY m.id",
        ).bind(outcome.run_id).fetch_all(&pool).await?;
        assert_eq!(rows.len(), 8);
        assert_eq!(rows[0].0, "work:test-A");
        assert_eq!(rows[1].0, "work:test-job");
        assert_eq!(rows[1].1, None);
        assert!(rows[1].2.contains("required_completion_at"));
        assert!(rows[2].2.contains("setup_time"));
        assert!(rows[3].2.contains("run_rate"));
        assert!(rows[4].2.contains("line 3"));
        assert!(rows[5].2.contains("line 9"));
        assert_eq!(rows[6].1, Some(10));
        assert!(rows[6].2.contains("0 primary lines"));
        assert_eq!(rows[7].1, Some(20));
        results.push(rows);
    }
    assert_eq!(results[0], results[1]);
    Ok(())
}

async fn order_rows(pool: &PgPool) -> sqlx::Result<(String, String)> {
    sqlx::query_as(
        "SELECT (SELECT jsonb_agg(w ORDER BY w.id)::text FROM work_order w),
                (SELECT jsonb_agg(o ORDER BY o.id)::text FROM work_order_operation o)",
    )
    .fetch_one(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn publication_preserves_all_work_orders_and_operations(pool: PgPool) -> Result<()> {
    let f = pair(&pool).await?;
    let before = order_rows(&pool).await?;
    let outcome = run(&pool, &options(&f)).await?;
    assert_eq!(outcome.status, RunStatus::Published);
    assert_eq!(outcome.counts.orders, 2);
    assert_eq!(order_rows(&pool).await?, before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ejected_order_reports_only_the_unstarted_step(pool: PgPool) -> Result<()> {
    let f = two_steps(&pool).await?;
    let op = sqlx::query_scalar("SELECT id FROM work_order_operation WHERE line_number = 10")
        .fetch_one(&pool)
        .await?;
    SchedFixture { base: &f }
        .execution(op, "started", at(0))
        .await?;
    let outcome = run(&pool, &options(&f)).await?;
    assert!(outcome.warnings.is_empty());
    assert_eq!(outcome.counts.bookings, 0);
    assert_eq!(outcome.counts.load_rows, 0);
    let lines: Vec<i32> =
        sqlx::query_scalar("SELECT line_number FROM sched_operation_schedule ORDER BY line_number")
            .fetch_all(&pool)
            .await?;
    assert_eq!(lines, [20]);
    assert_eq!(outcome.counts.exceptions, 1);
    assert_eq!(
        messages(&pool, outcome.run_id).await?,
        [(
            Some(20),
            "work_order_operation.run_rate is missing. The operation has no fixed_run_s.".into(),
            None
        )]
    );
    Ok(())
}

async fn run_twice(pool: &PgPool, opts: &RunOptions) -> Result<Uuid> {
    let first = run(pool, opts).await?;
    let second = run(pool, opts).await?;
    assert_eq!(first.status, RunStatus::Published);
    assert_eq!(second.status, RunStatus::Published);
    assert_eq!(first.counts, second.counts);
    let rows = |id: Uuid| {
        sqlx::query_scalar::<_, String>(
            "SELECT jsonb_build_array(
                to_jsonb(o) - 'id' - 'sched_run_id',
                to_jsonb(s) - 'id' - 'sched_run_id' - 'sched_order_id',
                to_jsonb(b) - 'id' - 'sched_run_id' - 'operation_schedule_id')::text
             FROM sched_order o
             LEFT JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id) = (o.sched_run_id, o.id)
             LEFT JOIN sched_resource_booking b ON (b.sched_run_id, b.operation_schedule_id) = (s.sched_run_id, s.id)
             WHERE o.sched_run_id = $1
             UNION ALL
             SELECT jsonb_build_array(o.durable_key, s.line_number,
                to_jsonb(m) - 'id' - 'sched_run_id' - 'sched_order_id' - 'operation_schedule_id')::text
             FROM sched_exception_message m
             LEFT JOIN sched_order o ON (o.sched_run_id, o.id) = (m.sched_run_id, m.sched_order_id)
             LEFT JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id, s.id)
                 = (m.sched_run_id, m.sched_order_id, m.operation_schedule_id)
             WHERE m.sched_run_id = $1
             UNION ALL
             SELECT (to_jsonb(l) - 'id' - 'sched_run_id')::text FROM sched_capacity_load l
             WHERE l.sched_run_id = $1 ORDER BY 1",
        ).bind(id).fetch_all(pool)
    };
    assert_eq!(rows(first.run_id).await?, rows(second.run_id).await?);
    Ok(first.run_id)
}

async fn check_primary_count(f: &Fixture, table: &str, count: usize) -> Result<()> {
    let mut opts = options(f);
    let reason = format!("{table} has {count} primary lines. Exactly one is required.");
    opts.extract.fail_fast = true;
    let err = run(&f.pool, &opts)
        .await
        .err()
        .context("expected failure")?;
    assert!(err.is_invalid_requirements());
    assert_eq!(
        err.to_string(),
        format!("invalid requirements for order work:test-bad, operation test-bad-10: {reason}")
    );
    opts.extract.fail_fast = false;
    let id = run_twice(&f.pool, &opts).await?;
    assert_eq!(messages(&f.pool, id).await?, [(Some(10), reason, None)]);
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT o.durable_key, s.status FROM sched_order o
         JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id) = (o.sched_run_id, o.id)
         WHERE o.sched_run_id = $1 ORDER BY o.durable_key",
    )
    .bind(id)
    .fetch_all(&f.pool)
    .await?;
    assert_eq!(
        rows,
        [
            ("work:test-bad".into(), "unscheduled".into()),
            ("work:test-good".into(), "scheduled".into()),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_requirements_without_a_primary_eject_the_order(pool: PgPool) -> Result<()> {
    let f = pair(&pool).await?;
    sqlx::raw_sql(
        "UPDATE work_order_operation SET run_rate = 1;
         INSERT INTO sched_work_order_operation_resource_req
             (id, work_order_operation_id, line_number, resource_id, is_primary)
         SELECT uuidv7(), o.id, 1, r.id, false FROM work_order_operation o
         CROSS JOIN sched_resource r WHERE o.number = 'test-bad-10';",
    )
    .execute(&pool)
    .await?;
    check_primary_count(&f, "sched_work_order_operation_resource_req", 0).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_primary_lines_inherited_from_the_bom_eject_the_order(pool: PgPool) -> Result<()> {
    let f = pair(&pool).await?;
    let item = sqlx::query_scalar("SELECT item_id FROM work_order WHERE number = 'test-bad'")
        .fetch_one(&pool)
        .await?;
    let bom = f.bom("route", item).await?;
    sqlx::query(
        "UPDATE work_order_operation SET run_rate = 1, bom_operation_id = $1
         WHERE number = 'test-bad-10'",
    )
    .bind(bom.operation)
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        "DROP INDEX sched_bom_op_primary_uq;
         INSERT INTO sched_bom_operation_resource_req
             (id, bom_operation_id, line_number, resource_id, is_primary)
         SELECT uuidv7(), o.id, n, r.id, true FROM bom_operation o CROSS JOIN sched_resource r
         CROSS JOIN (VALUES (1), (2)) v(n);",
    )
    .execute(&pool)
    .await?;
    check_primary_count(&f, "sched_bom_operation_resource_req", 2).await
}

async fn check_run_seconds_fault(pool: &PgPool, id: Uuid) -> Result<()> {
    let faults = messages(pool, id).await?;
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0].0, Some(10));
    assert!(faults[0].1.contains("run_s") && faults[0].1.contains(&i32::MAX.to_string()));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn run_seconds_accept_the_limit_and_eject_one_second_more(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    machine(&f).await?;
    let item = f.item("part").await?;
    f.work_order("good", item, 1, 0, 0, 2).await?;
    f.work_order("limit", item, i32::MAX, 0, 0, 2).await?;
    f.work_order("bad", item, i64::from(i32::MAX) + 1, 0, 0, 2)
        .await?;
    // The specific resource runs at one unit per second after efficiency.
    sqlx::raw_sql(
        "UPDATE work_order_operation SET run_rate = 7200;
         UPDATE sched_resource SET efficiency_factor = 0.5;",
    )
    .execute(&pool)
    .await?;
    let mut opts = options(&f);
    let id = run_twice(&pool, &opts).await?;
    let rows: Vec<(String, String, i32)> = sqlx::query_as(
        "SELECT o.durable_key, s.status, s.run_s FROM sched_order o
         JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id) = (o.sched_run_id, o.id)
         WHERE o.sched_run_id = $1 ORDER BY o.durable_key",
    ).bind(id).fetch_all(&pool).await?;
    assert_eq!(
        rows,
        [
            ("work:test-bad".into(), "unscheduled".into(), 0),
            ("work:test-good".into(), "scheduled".into(), 1),
            ("work:test-limit".into(), "unscheduled".into(), i32::MAX),
        ]
    );
    check_run_seconds_fault(&pool, id).await?;
    opts.extract.fail_fast = true;
    let err = run(&pool, &opts).await.err().context("expected failure")?;
    assert!(err.is_invalid_duration() && err.to_string().contains("test-bad-10"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn run_seconds_check_every_active_group_member(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let group = s.group("turn", Some(f.site.work_center)).await?;
    s.member(group, machine(&f).await?).await?;
    let slow = s
        .resource("slow", s.calendar("closed").await?, "other", None)
        .await?;
    s.member(group, slow).await?;
    f.work_order("job", f.item("part").await?, i32::MAX, 0, 0, 2)
        .await?;
    sqlx::raw_sql(
        "UPDATE work_order_operation SET run_rate = 3600;
         UPDATE sched_resource SET active = false, efficiency_factor = 0.5 WHERE code = 'slow';",
    )
    .execute(&pool)
    .await?;
    let opts = options(&f);
    let id = run_twice(&pool, &opts).await?;
    assert!(messages(&pool, id).await?.is_empty());
    sqlx::query("UPDATE sched_resource SET active = true WHERE code = 'slow'")
        .execute(&pool)
        .await?;
    let id = run_twice(&pool, &opts).await?;
    check_run_seconds_fault(&pool, id).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn setup_seconds_above_the_limit_eject_both_mrp_orders(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let mut opts = options(&f);
    opts.extract.mrp_run_id = Some(SchedFixture { base: &f }.advisory_run().await?);
    machine(&f).await?;
    sqlx::query("UPDATE bom_operation SET run_rate = 1, setup_time = $1::integer + 0.01")
        .bind(i32::MAX)
        .execute(&pool)
        .await?;
    let id = run_twice(&pool, &opts).await?;
    let faults = messages(&pool, id).await?;
    assert_eq!(faults.len(), 2);
    for (line, reason, _) in faults {
        assert_eq!(line, Some(10));
        assert!(
            reason.contains("bom_operation.setup_time")
                && reason.contains(&format!("{} seconds", i32::MAX))
        );
    }
    opts.extract.fail_fast = true;
    assert!(
        run(&pool, &opts)
            .await
            .is_err_and(|e| e.is_invalid_duration())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn run_seconds_use_efficiency_one_for_an_empty_group(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    SchedFixture { base: &f }
        .group("empty", Some(f.site.work_center))
        .await?;
    let item = f.item("part").await?;
    let limit = f.work_order("limit", item, i32::MAX, 0, 0, 2).await?;
    f.work_order("bad", item, i64::from(i32::MAX) + 1, 0, 0, 2)
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 3600")
        .execute(&pool)
        .await?;
    let id = run_twice(&pool, &options(&f)).await?;
    let seconds: i32 = sqlx::query_scalar(
        "SELECT run_s FROM sched_operation_schedule
         WHERE sched_run_id = $1 AND work_order_operation_id = $2",
    )
    .bind(id)
    .bind(limit.operation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(seconds, i32::MAX);
    check_run_seconds_fault(&pool, id).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn unrepresentable_run_seconds_with_no_group_member_eject_the_order(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    SchedFixture { base: &f }
        .group("empty", Some(f.site.work_center))
        .await?;
    f.work_order("job", f.item("part").await?, 10_000_000_000_i64, 0, 0, 2)
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 0.000001")
        .execute(&pool)
        .await?;
    let id = run_twice(&pool, &options(&f)).await?;
    check_run_seconds_fault(&pool, id).await
}
