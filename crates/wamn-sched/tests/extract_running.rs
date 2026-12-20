mod common;

use chrono::TimeDelta;
use common::{Fixture, SchedFixture, at};
use rust_decimal::Decimal;
use sched_core::{
    ExtKey, LockedAssignment, LockedState, MaterialStatus, ResourceSelector, SchedTime, schedule,
};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{Extracted, RunOptions, RunType, extract, run};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn job(pool: &PgPool) -> sqlx::Result<(Fixture, Uuid, Uuid, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let wo = f
        .work_order("WO", f.item("part").await?, 1, 0, -1, 1)
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1, setup_time = 7200")
        .execute(pool)
        .await?;
    let cal = s.calendar("shift").await?;
    s.exception(cal, at(-1), at(4), true).await?;
    let exec = s
        .execution(wo.operation, "E", at(0) - TimeDelta::hours(12))
        .await?;
    Ok((f, wo.operation, cal, exec))
}

async fn center(f: &Fixture, cal: Uuid) -> sqlx::Result<Uuid> {
    SchedFixture { base: f }
        .resource("center", cal, "work_center", Some(f.site.work_center))
        .await
}

async fn read(f: &Fixture) -> Result<Extracted, wamn_sched::Error> {
    extract(&f.pool, &SchedFixture { base: f }.options()).await
}

fn lock(resource: Uuid, complete: bool, setup: u64, run: u64) -> LockedState {
    LockedState::InProgress {
        actual_started_at: SchedTime(-43_200),
        setup_complete: complete,
        elapsed_setup_s: setup,
        elapsed_run_s: run,
        assignments: vec![LockedAssignment {
            req_line_number: 1,
            resource_id: ExtKey(resource.to_string()),
        }],
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn fail_fast_checks_later_operations_before_locking_running_work(pool: PgPool) -> TestResult {
    let (f, op, cal, _) = job(&pool).await?;
    let resource = center(&f, cal).await?;
    sqlx::query(
        "INSERT INTO sched_work_order_operation_resource_req
             (id, work_order_operation_id, line_number, resource_id, is_primary)
         VALUES (uuidv7(), $1, 1, $2, false)",
    )
    .bind(op)
    .bind(resource)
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
    let err = extract(&pool, &options)
        .await
        .err()
        .ok_or("expected extraction to fail")?;
    assert_eq!(
        err.to_string(),
        "unknown primary requirement for operation test-WO-10"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn first_setup_event_in_the_execution_splits_elapsed_work(pool: PgPool) -> TestResult {
    let (f, _, cal, exec) = job(&pool).await?;
    let resource = center(&f, cal).await?;
    for (hour, expected) in [
        (13, lock(resource, false, 43_200, 0)),
        (-1, lock(resource, false, 43_200, 0)),
        (10, lock(resource, true, 7_200, 36_000)),
        (11, lock(resource, true, 3_600, 39_600)),
    ] {
        sqlx::query(
            "INSERT INTO production_execution_event
                 (production_execution_id, production_execution_operation_id, type_id, occurred_at)
             SELECT e.production_execution_id, e.id, t.id, $2
             FROM production_execution_operation e CROSS JOIN production_execution_event_type t
             WHERE e.id = $1 AND t.code = 'setup_completed' ORDER BY e.id, t.id",
        )
        .bind(exec)
        .bind(at(0) - TimeDelta::hours(hour))
        .execute(&pool)
        .await?;
        let data = read(&f).await?;
        assert!(data.warnings.is_empty());
        let op = &data.snapshot.orders[0].operations[0];
        assert_eq!(op.lock, Some(expected));
        assert_eq!(op.material_status, MaterialStatus::NotRequired);
        schedule(&data.snapshot)?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_interruptible_phases_skip_the_closed_night(pool: PgPool) -> TestResult {
    let (f, op, cal, _) = job(&pool).await?;
    let s = SchedFixture { base: &f };
    let resource = center(&f, cal).await?;
    s.exception(
        cal,
        at(0) - TimeDelta::hours(10),
        at(0) - TimeDelta::hours(2),
        false,
    )
    .await?;
    sqlx::query(
        "INSERT INTO sched_work_order_operation_policy
        (work_order_operation_id, setup_interruptible, run_interruptible) VALUES ($1, true, false)",
    )
    .bind(op)
    .execute(&pool)
    .await?;
    // The shift is open for two hours on each side of the closure.
    let data = read(&f).await?;
    assert_eq!(
        data.snapshot.orders[0].operations[0].lock,
        Some(lock(resource, false, 14_400, 0))
    );
    assert_eq!(
        data.snapshot.calendars[0].intervals[0].start_at,
        SchedTime(0)
    );
    sqlx::query("UPDATE work_order_operation SET setup_time = 0")
        .execute(&pool)
        .await?;
    assert_eq!(
        read(&f).await?.snapshot.orders[0].operations[0].lock,
        Some(lock(resource, true, 0, 43_200))
    );
    sqlx::query("UPDATE sched_work_order_operation_policy SET run_interruptible = true")
        .execute(&pool)
        .await?;
    assert_eq!(
        read(&f).await?.snapshot.orders[0].operations[0].lock,
        Some(lock(resource, true, 0, 14_400))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn earliest_open_execution_keeps_a_zero_balance_operation(pool: PgPool) -> TestResult {
    let (f, op, cal, _) = job(&pool).await?;
    let resource = center(&f, cal).await?;
    let s = SchedFixture { base: &f };
    s.execution(op, "A", at(0)).await?;
    s.execution(op, "future", at(1)).await?;
    sqlx::query("UPDATE work_order SET built_quantity = 1")
        .execute(&pool)
        .await?;
    let data = read(&f).await?;
    assert_eq!(data.snapshot.orders.len(), 1);
    let step = &data.snapshot.orders[0].operations[0];
    assert_eq!(step.remaining_qty, Decimal::ZERO);
    assert_eq!(step.lock, Some(lock(resource, false, 43_200, 0)));
    sqlx::query("UPDATE production_execution SET ended_at = $1 WHERE number = 'E'")
        .bind(at(0))
        .execute(&pool)
        .await?;
    let data = read(&f).await?;
    assert!(matches!(
        data.snapshot.orders[0].operations[0].lock,
        Some(LockedState::InProgress {
            actual_started_at: SchedTime(0),
            ..
        })
    ));
    sqlx::query("UPDATE production_execution_operation SET ended_at = $1 WHERE number = 'A'")
        .bind(at(0))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE work_order SET built_quantity = 0")
        .execute(&pool)
        .await?;
    assert_eq!(read(&f).await?.snapshot.orders[0].operations[0].lock, None);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn selector_wins_then_actual_equipment_replaces_the_group(pool: PgPool) -> TestResult {
    let (f, _, cal, exec) = job(&pool).await?;
    let s = SchedFixture { base: &f };
    let wc = center(&f, cal).await?;
    let employee =
        sqlx::query_scalar("INSERT INTO employee (number) VALUES ('worker') RETURNING id")
            .fetch_one(&pool)
            .await?;
    let operator = s.resource("A", cal, "operator", Some(employee)).await?;
    let equipment = sqlx::query_scalar(
        "INSERT INTO equipment (number, name, site_location_id)
        VALUES ('mill', 'Mill', $1) RETURNING id",
    )
    .bind(f.site.id)
    .fetch_one(&pool)
    .await?;
    let mill = s.resource("Z", cal, "equipment", Some(equipment)).await?;
    sqlx::query("INSERT INTO production_execution_operation_employee VALUES ($1, $2)")
        .bind(exec)
        .bind(employee)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO production_execution_operation_equipment VALUES ($1, $2)")
        .bind(exec)
        .bind(equipment)
        .execute(&pool)
        .await?;
    assert_eq!(
        read(&f).await?.snapshot.orders[0].operations[0].lock,
        Some(lock(wc, false, 43_200, 0))
    );
    let group = s.group("crew", Some(f.site.work_center)).await?;
    let data = read(&f).await?;
    let op = &data.snapshot.orders[0].operations[0];
    assert_eq!(op.lock, Some(lock(mill, false, 43_200, 0)));
    assert_eq!(
        op.requirements[0].selector,
        ResourceSelector::Specific(ExtKey(mill.to_string()))
    );
    schedule(&data.snapshot)?;
    s.member(group, operator).await?;
    let data = read(&f).await?;
    let op = &data.snapshot.orders[0].operations[0];
    assert_eq!(op.lock, Some(lock(operator, false, 43_200, 0)));
    assert!(matches!(
        op.requirements[0].selector,
        ResourceSelector::Group { .. }
    ));
    schedule(&data.snapshot)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn no_actual_candidate_warns_and_uses_first_group_member_by_code(pool: PgPool) -> TestResult {
    let (f, _, cal, _) = job(&pool).await?;
    let s = SchedFixture { base: &f };
    let group = s.group("crew", Some(f.site.work_center)).await?;
    s.member(group, s.resource("Z", cal, "other", None).await?)
        .await?;
    let first = s.resource("A", cal, "other", None).await?;
    s.member(group, first).await?;
    let data = read(&f).await?;
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains("test-WO-10"));
    assert_eq!(
        data.snapshot.orders[0].operations[0].lock,
        Some(lock(first, false, 43_200, 0))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn short_horizon_fails_without_rows_and_one_more_second_fits(pool: PgPool) -> TestResult {
    let (f, _, cal, _) = job(&pool).await?;
    center(&f, cal).await?;
    // Setup is exhausted. One remaining unit at one per hour needs 3600 seconds.
    let mut opts = RunOptions {
        run_type: RunType::Simulation,
        extract: SchedFixture { base: &f }.options(),
    };
    opts.extract.horizon_end_at = at(0) + TimeDelta::seconds(3599);
    let err = run(&pool, &opts)
        .await
        .err()
        .ok_or("accepted short horizon")?;
    assert!(err.is_scheduling_error());
    let message: String = sqlx::query_scalar(
        "SELECT error_message FROM sched_run WHERE status = 'failed' ORDER BY id",
    )
    .fetch_one(&pool)
    .await?;
    assert!(
        message.contains(
            "invalid snapshot: work:test-WO/test-WO-10: lock exceeds horizon by 1 second of work"
        ),
        "{message}"
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT
        (SELECT count(*) FROM sched_order) +
        (SELECT count(*) FROM sched_operation_schedule) +
        (SELECT count(*) FROM sched_resource_booking) +
        (SELECT count(*) FROM sched_capacity_load) +
        (SELECT count(*) FROM sched_capacity_load_capability) +
        (SELECT count(*) FROM sched_exception_message)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(count, 0);
    opts.extract.horizon_end_at = at(0) + TimeDelta::hours(1);
    assert_eq!(run(&pool, &opts).await?.counts.operations, 1);
    Ok(())
}
