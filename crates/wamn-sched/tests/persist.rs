mod common;

use chrono::TimeDelta;
use common::{Fixture, SchedFixture, at, snapshot_at};
use rust_decimal::Decimal;
use sched_core::{
    BookingPhase, CapacityMode, Direction, DispatchPolicy, ExceptionType, ExtKey, LoadTarget,
    MaterialConstraintMode, OpKey, OperationScheduleStatus, OrderRef, ResourceBooking,
    ResourceLoadBucket, SchedException, SchedTime, ScheduledOperation, SchedulingResult,
    fixture::SnapshotBuilder,
};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::test_util::{admit, complete};
use wamn_sched::{
    ExtractOptions, Extracted, PersistSummary, RunKind, RunOptions, RunStatus, WorkOrderInput,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn options() -> RunOptions {
    RunOptions {
        kind: RunKind::Simulation,
        extract: ExtractOptions {
            as_of_at: snapshot_at() + TimeDelta::milliseconds(500),
            horizon_end_at: at(7),
            capacity_mode: CapacityMode::Infinite,
            direction: Direction::Forward,
            material_mode: MaterialConstraintMode::Off,
            dispatch_policy: DispatchPolicy::Edd,
            mrp_run_id: None,
        },
    }
}

struct Case {
    extracted: Extracted,
    result: SchedulingResult,
    work: Uuid,
    operation: Uuid,
    other_work: Uuid,
    other_operation: Uuid,
    resource: Uuid,
    group: Uuid,
    capability: Uuid,
}

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

async fn fixture(pool: &PgPool) -> TestResult<Case> {
    let base = Fixture::new(pool.clone()).await?;
    let f = SchedFixture { base: &base };
    let item = base.item("motor").await?;
    let work = base.work_order("A", item, 12, 3, 0, 1).await?;
    let other = base.work_order("B", item, 1, 0, 0, 1).await?;
    let calendar = f.calendar("day").await?;
    let resource = f.resource("R", calendar, "tooling", None).await?;
    let group = f.group("G", None).await?;
    f.member(group, resource).await?;
    let capability = sqlx::query_scalar(
        "INSERT INTO sched_capability VALUES (uuidv7(), 'C', 'Cut') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let extracted = Extracted {
        snapshot: SnapshotBuilder::default().build(),
        planning_timezone: "America/Chicago".into(),
        work_order_inputs: vec![WorkOrderInput {
            work_order_id: work.id,
            status_id: 2,
            quantity: Decimal::from(12),
            built_quantity: Decimal::from(3),
            ops_hash: "ops-A".into(),
            exec_count: 4,
        }],
        warnings: vec!["check WO-A".into()],
    };
    let op = OpKey {
        order_ref: OrderRef::WorkOrder(key(work.id)),
        op_id: key(work.operation),
    };
    let blocked = OpKey {
        order_ref: OrderRef::WorkOrder(key(other.id)),
        op_id: key(other.operation),
    };
    let specific = LoadTarget::Resource(key(resource));
    let pooled = LoadTarget::Pool {
        group_id: key(group),
        required_capabilities: vec![key(capability)],
    };
    let result = SchedulingResult {
        operations: vec![
            ScheduledOperation {
                op_key: op.clone(),
                scheduled_start_s: Some(SchedTime(-2)),
                scheduled_end_s: Some(SchedTime(60)),
                setup_seconds: 12,
                run_seconds: 50,
                tardiness_seconds: 7,
                status: OperationScheduleStatus::Pinned,
                blocking_reason: None,
            },
            ScheduledOperation {
                op_key: blocked.clone(),
                scheduled_start_s: None,
                scheduled_end_s: None,
                setup_seconds: 0,
                run_seconds: 25,
                tardiness_seconds: 0,
                status: OperationScheduleStatus::Unscheduled,
                blocking_reason: Some(ExceptionType::MaterialUnavailable),
            },
        ],
        bookings: vec![
            ResourceBooking {
                op_key: op.clone(),
                req_line_number: 1,
                target: specific.clone(),
                phase: BookingPhase::Setup,
                quantity: 1,
                start_s: SchedTime(-2),
                end_s: SchedTime(10),
            },
            ResourceBooking {
                op_key: op.clone(),
                req_line_number: 2,
                target: pooled.clone(),
                phase: BookingPhase::Run,
                quantity: 2,
                start_s: SchedTime(10),
                end_s: SchedTime(60),
            },
        ],
        // The bucket includes ten setup seconds and two units for fifty run seconds.
        load_buckets: vec![
            ResourceLoadBucket {
                target: specific.clone(),
                bucket_id: ExtKey("2026-01-05".into()),
                bucket_start_s: SchedTime(0),
                bucket_end_s: SchedTime(3600),
                capacity_seconds: 3600,
                load_seconds: 10,
            },
            ResourceLoadBucket {
                target: pooled.clone(),
                bucket_id: ExtKey("2026-01-05".into()),
                bucket_start_s: SchedTime(0),
                bucket_end_s: SchedTime(3600),
                capacity_seconds: 90,
                load_seconds: 100,
            },
        ],
        exceptions: vec![
            SchedException {
                exception_type: ExceptionType::PinnedLate,
                order_ref: None,
                op_key: Some(op),
                target: Some(specific),
                timestamp_s: Some(SchedTime(60)),
                reason: "late".into(),
            },
            SchedException {
                exception_type: ExceptionType::MaterialUnavailable,
                order_ref: Some(blocked.order_ref),
                op_key: None,
                target: None,
                timestamp_s: None,
                reason: "missing".into(),
            },
            SchedException {
                exception_type: ExceptionType::CapacityOverload,
                order_ref: None,
                op_key: None,
                target: Some(pooled),
                timestamp_s: Some(SchedTime(0)),
                reason: "overload".into(),
            },
        ],
    };
    Ok(Case {
        extracted,
        result,
        work: work.id,
        operation: work.operation,
        other_work: other.id,
        other_operation: other.operation,
        resource,
        group,
        capability,
    })
}

#[sqlx::test(migrations = "../../migrations")]
async fn all_ledger_fields_and_links_survive_completion(pool: PgPool) -> TestResult {
    let c = fixture(&pool).await?;
    let mut handle = admit(&pool, &options()).await?;
    let outcome = complete(&pool, &mut handle, &c.extracted, &c.result).await?;
    let id = handle.run_id();
    assert_eq!(outcome.run_id, id);
    assert_eq!(outcome.status, RunStatus::Completed);
    assert_eq!(outcome.warnings, ["check WO-A"]);
    assert_eq!(
        outcome.counts,
        PersistSummary {
            operations: 2,
            bookings: 2,
            load_rows: 2,
            exceptions: 3,
            work_orders: 1,
        }
    );

    let baseline: bool = sqlx::query_scalar(
        "SELECT r.planning_timezone = 'America/Chicago' AND r.status = 'completed'
            AND w.work_order_id = $2 AND captured_updated_at IS NULL AND captured_status_id = 2
            AND captured_quantity = 12 AND captured_built_quantity = 3
            AND captured_ops_hash = 'ops-A' AND captured_exec_count = 4
         FROM sched_run r JOIN sched_run_work_order_input w ON w.sched_run_id = r.id
         WHERE r.id = $1 ORDER BY w.work_order_id",
    )
    .bind(id)
    .bind(c.work)
    .fetch_one(&pool)
    .await?;
    assert!(baseline);
    let operations: Vec<bool> = sqlx::query_scalar(
        "SELECT order_type = 'work_order' AND CASE status
           WHEN 'pinned' THEN order_id = $2 AND operation_id = $3 AND blocking_reason IS NULL
             AND scheduled_start_at = '2026-01-04 23:59:58Z' AND scheduled_end_at = '2026-01-05 00:01Z'
             AND setup_seconds = 12 AND run_seconds = 50 AND tardiness_seconds = 7
           WHEN 'unscheduled' THEN order_id = $4 AND operation_id = $5
             AND blocking_reason = 'material_unavailable'
             AND scheduled_start_at IS NULL AND scheduled_end_at IS NULL
             AND setup_seconds = 0 AND run_seconds = 25 AND tardiness_seconds = 0 END
         FROM sched_operation_schedule WHERE sched_run_id = $1 ORDER BY status, id",
    ).bind(id).bind(c.work).bind(c.operation).bind(c.other_work).bind(c.other_operation).fetch_all(&pool).await?;
    assert_eq!(operations, [true, true]);
    let bookings: Vec<(i32, String, i32, bool)> = sqlx::query_as(
        "SELECT req_line_number, phase, quantity, s.operation_id = $2 AND CASE phase
           WHEN 'setup' THEN resource_id = $3 AND group_id IS NULL
             AND segment_start_at = '2026-01-04 23:59:58Z' AND segment_end_at = '2026-01-05 00:00:10Z'
           WHEN 'run' THEN group_id = $4 AND resource_id IS NULL
             AND segment_start_at = '2026-01-05 00:00:10Z' AND segment_end_at = '2026-01-05 00:01Z' END
         FROM sched_resource_booking b JOIN sched_operation_schedule s ON s.id = b.operation_schedule_id
         WHERE b.sched_run_id = $1 ORDER BY req_line_number, b.id",
    ).bind(id).bind(c.operation).bind(c.resource).bind(c.group).fetch_all(&pool).await?;
    assert_eq!(
        bookings,
        [(1, "setup".into(), 1, true), (2, "run".into(), 2, true)]
    );
    let loads: Vec<(i64, i64, bool)> = sqlx::query_as(
        "SELECT capacity_seconds, load_seconds, bucket_start_at = '2026-01-05 00:00Z'
            AND bucket_end_at = '2026-01-05 01:00Z' AND CASE WHEN group_id IS NULL
              THEN resource_id = $2 AND capability_id IS NULL
              ELSE group_id = $3 AND resource_id IS NULL AND capability_id = $4 END
         FROM sched_capacity_load l LEFT JOIN sched_capacity_load_capability c
           ON c.capacity_load_id = l.id
         WHERE l.sched_run_id = $1 ORDER BY load_seconds, l.id, capability_id",
    )
    .bind(id)
    .bind(c.resource)
    .bind(c.group)
    .bind(c.capability)
    .fetch_all(&pool)
    .await?;
    assert_eq!(loads, [(3600, 10, true), (90, 100, true)]);
    let exceptions: Vec<(String, bool)> = sqlx::query_as(
        "SELECT reason, CASE reason
           WHEN 'late' THEN exception_type = 'pinned_late' AND order_type = 'work_order'
             AND order_id = $2 AND operation_id = $3 AND resource_id = $4 AND group_id IS NULL
             AND timestamp_at = '2026-01-05 00:01Z'
           WHEN 'missing' THEN exception_type = 'material_unavailable' AND order_type = 'work_order'
             AND order_id = $5 AND operation_id IS NULL AND resource_id IS NULL AND group_id IS NULL
             AND timestamp_at IS NULL
           WHEN 'overload' THEN exception_type = 'capacity_overload' AND order_type IS NULL
             AND order_id IS NULL AND operation_id IS NULL AND resource_id IS NULL AND group_id = $6
             AND timestamp_at = '2026-01-05 00:00Z' END
         FROM sched_exception WHERE sched_run_id = $1 ORDER BY reason, id",
    )
    .bind(id)
    .bind(c.work)
    .bind(c.operation)
    .bind(c.resource)
    .bind(c.other_work)
    .bind(c.group)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        exceptions,
        [
            ("late".into(), true),
            ("missing".into(), true),
            ("overload".into(), true)
        ]
    );

    assert!(
        complete(&pool, &mut handle, &c.extracted, &c.result)
            .await
            .is_err_and(|e| e.is_wrong_run_status())
    );
    for (sql, code) in [
        ("UPDATE sched_exception SET reason = 'changed'", "SC001"),
        (
            "UPDATE sched_capacity_load_capability SET capability_id = capability_id",
            "SC001",
        ),
        ("UPDATE sched_run SET status = 'running'", "SC002"),
    ] {
        let error = sqlx::query(sql)
            .execute(&pool)
            .await
            .err()
            .ok_or("guard accepted update")?;
        assert_eq!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some(code)
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn late_insert_failure_rolls_back_every_ledger_and_timezone(pool: PgPool) -> TestResult {
    let c = fixture(&pool).await?;
    sqlx::query(
        "ALTER TABLE sched_exception ADD CONSTRAINT reject_overload CHECK (reason <> 'overload')",
    )
    .execute(&pool)
    .await?;
    let mut handle = admit(&pool, &options()).await?;
    let error = complete(&pool, &mut handle, &c.extracted, &c.result)
        .await
        .err()
        .ok_or("accepted overload")?;
    assert!(error.is_database());
    assert!(error.to_string().contains("reject_overload"));
    let failed: bool = sqlx::query_scalar(
        "SELECT status = 'failed' AND completed_at IS NOT NULL AND error_message = $2
            AND planning_timezone = 'UTC'
            AND NOT EXISTS (SELECT FROM sched_run_work_order_input)
            AND NOT EXISTS (SELECT FROM sched_operation_schedule)
            AND NOT EXISTS (SELECT FROM sched_resource_booking)
            AND NOT EXISTS (SELECT FROM sched_capacity_load)
            AND NOT EXISTS (SELECT FROM sched_capacity_load_capability)
            AND NOT EXISTS (SELECT FROM sched_exception)
         FROM sched_run WHERE id = $1 ORDER BY id",
    )
    .bind(handle.run_id())
    .bind(error.to_string())
    .fetch_one(&pool)
    .await?;
    assert!(failed);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn values_must_fit_their_columns_exactly(pool: PgPool) -> TestResult {
    let c = fixture(&pool).await?;
    for column in [
        "setup_seconds",
        "run_seconds",
        "tardiness_seconds",
        "quantity",
        "capacity_seconds",
        "load_seconds",
        "captured_quantity",
        "captured_built_quantity",
    ] {
        let mut result = c.result.clone();
        let mut data = c.extracted.clone();
        match column {
            "setup_seconds" => result.operations[0].setup_seconds = 2_147_483_648,
            "run_seconds" => result.operations[0].run_seconds = u64::MAX,
            "tardiness_seconds" => result.operations[0].tardiness_seconds = u64::MAX,
            "quantity" => result.bookings[0].quantity = u32::MAX,
            "capacity_seconds" => result.load_buckets[0].capacity_seconds = u64::MAX,
            "load_seconds" => result.load_buckets[0].load_seconds = u64::MAX,
            "captured_quantity" => data.work_order_inputs[0].quantity = Decimal::new(1, 7),
            "captured_built_quantity" => {
                data.work_order_inputs[0].built_quantity = Decimal::from(1_000_000_000_000_i64)
            }
            _ => unreachable!("unknown test column"),
        }
        let mut handle = admit(&pool, &options()).await?;
        let error = complete(&pool, &mut handle, &data, &result)
            .await
            .err()
            .ok_or("accepted overflow")?;
        assert!(
            error.is_invalid_result() && error.to_string().contains(column),
            "{column}: {error}"
        );
    }
    Ok(())
}
