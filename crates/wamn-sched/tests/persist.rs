mod common;

use std::time::Duration;

use chrono::TimeDelta;
use common::{Fixture, SchedFixture, at, snapshot_at};
use rust_decimal::Decimal;
use sched_core::{
    BookingPhase, CapacityMode, Direction, ExceptionType, ExtKey, LoadTarget,
    MaterialConstraintMode, OpKey, OperationScheduleStatus, OrderRef, PriorityPolicy,
    ResourceBooking, ResourceLoadBucket, SchedExceptionMessage, SchedTime, ScheduledOperation,
    SchedulingResult, schedule,
};
use sqlx::PgPool;
use tokio::time::timeout;
use uuid::Uuid;
use wamn_sched::test_util::{admit, complete};
use wamn_sched::{
    ExtractOptions, Extracted, PersistSummary, RunOptions, RunStatus, RunType, WorkOrderInput,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn options() -> RunOptions {
    RunOptions {
        run_type: RunType::Simulation,
        extract: ExtractOptions {
            snapshot_at: snapshot_at() + TimeDelta::milliseconds(500),
            horizon_end_at: at(7),
            capacity_mode: CapacityMode::Infinite,
            direction: Direction::Forward,
            material_mode: MaterialConstraintMode::Off,
            priority_policy: PriorityPolicy::DueDate,
            fail_fast: false,
            respect_frozen_time_fence: true,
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
    let resource = f
        .resource("R", calendar, "work_center", Some(base.site.work_center))
        .await?;
    let group = f.group("G", None).await?;
    f.member(group, resource).await?;
    let capability = sqlx::query_scalar(
        "INSERT INTO sched_capability VALUES (uuidv7(), 'C', 'Cut') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(pool)
        .await?;
    let mut extracted = wamn_sched::extract(pool, &options().extract).await?;
    extracted.planning_timezone = "America/Chicago".into();
    extracted.warnings.push("check WO-A".into());
    let input = extracted
        .work_order_inputs
        .iter_mut()
        .find(|i| i.work_order_id == work.id)
        .ok_or("missing A")?;
    *input = WorkOrderInput {
        work_order_id: work.id,
        status_id: 2,
        quantity: Decimal::from(12),
        built_quantity: Decimal::from(3),
        ops_hash: "ops-A".into(),
        exec_count: 4,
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
    let grouped = LoadTarget::Group {
        group_id: key(group),
        required_capabilities: vec![key(capability)],
    };
    let result = SchedulingResult {
        operations: vec![
            ScheduledOperation {
                op_key: op.clone(),
                scheduled_start_at: Some(SchedTime(-2)),
                scheduled_end_at: Some(SchedTime(60)),
                setup_s: 12,
                run_s: 50,
                late_s: 7,
                status: OperationScheduleStatus::Locked,
                status_reason: None,
            },
            ScheduledOperation {
                op_key: blocked.clone(),
                scheduled_start_at: None,
                scheduled_end_at: None,
                setup_s: 0,
                run_s: 25,
                late_s: 0,
                status: OperationScheduleStatus::Unscheduled,
                status_reason: Some(ExceptionType::MaterialUnavailable),
            },
        ],
        bookings: vec![
            ResourceBooking {
                op_key: op.clone(),
                req_line_number: 1,
                target: specific.clone(),
                phase: BookingPhase::Setup,
                quantity: 1,
                start_at: SchedTime(-2),
                end_at: SchedTime(10),
            },
            ResourceBooking {
                op_key: op.clone(),
                req_line_number: 2,
                target: grouped.clone(),
                phase: BookingPhase::Run,
                quantity: 2,
                start_at: SchedTime(10),
                end_at: SchedTime(60),
            },
        ],
        // The bucket includes ten setup seconds and two units for fifty run seconds.
        load_buckets: vec![
            ResourceLoadBucket {
                target: specific.clone(),
                bucket_id: ExtKey("2026-01-05".into()),
                bucket_start_at: SchedTime(0),
                bucket_end_at: SchedTime(3600),
                capacity_s: 3600,
                load_s: 10,
            },
            ResourceLoadBucket {
                target: grouped.clone(),
                bucket_id: ExtKey("2026-01-05".into()),
                bucket_start_at: SchedTime(0),
                bucket_end_at: SchedTime(3600),
                capacity_s: 90,
                load_s: 100,
            },
        ],
        exceptions: vec![
            SchedExceptionMessage {
                exception_type: ExceptionType::LockedLate,
                order_ref: None,
                op_key: Some(op),
                target: Some(specific),
                occur_at: Some(SchedTime(60)),
                reason: "late".into(),
            },
            SchedExceptionMessage {
                exception_type: ExceptionType::MaterialUnavailable,
                order_ref: Some(blocked.order_ref.clone()),
                op_key: Some(blocked),
                target: None,
                occur_at: None,
                reason: "missing".into(),
            },
            SchedExceptionMessage {
                exception_type: ExceptionType::CapacityOverload,
                order_ref: None,
                op_key: None,
                target: Some(grouped),
                occur_at: Some(SchedTime(0)),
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
async fn simulation_locks_work_orders_in_apply_order(pool: PgPool) -> TestResult {
    let mut c = fixture(&pool).await?;
    c.extracted
        .snapshot
        .orders
        .sort_by(|a, b| b.order_ref.cmp(&a.order_ref));
    check_lock_order(
        &pool,
        &c,
        "SELECT id FROM work_order ORDER BY id LIMIT $1 FOR UPDATE",
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulation_locks_operations_in_apply_order(pool: PgPool) -> TestResult {
    let mut c = fixture(&pool).await?;
    c.result
        .operations
        .sort_by(|a, b| b.op_key.op_id.cmp(&a.op_key.op_id));
    check_lock_order(
        &pool,
        &c,
        "SELECT id FROM work_order_operation ORDER BY id LIMIT $1 FOR UPDATE",
    )
    .await
}

async fn check_lock_order(pool: &PgPool, c: &Case, sql: &'static str) -> TestResult {
    let mut handle = admit(pool, &options()).await?;
    let mut tx = pool.begin().await?;
    sqlx::query(sql).bind(1_i64).fetch_one(&mut *tx).await?;
    // Follow apply's lock order once the simulation is waiting on the lower UUID.
    let writer = async move {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
             AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
        )
        .fetch_one(&mut *tx)
        .await?
        {}
        sqlx::query(sql).bind(2_i64).execute(&mut *tx).await?;
        tx.commit().await
    };
    let (locked, completed) = timeout(Duration::from_secs(5), async {
        tokio::join!(writer, complete(pool, &mut handle, &c.extracted, &c.result))
    })
    .await?;
    locked?;
    completed?;
    Ok(())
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
            orders: 2,
        }
    );

    let baseline: bool = sqlx::query_scalar(
        "SELECT r.planning_timezone = 'America/Chicago' AND r.status = 'completed'
            AND captured_updated_at IS NULL AND captured_status_id = 2
            AND captured_quantity = 12 AND captured_built_quantity = 3
            AND captured_ops_hash = 'ops-A' AND captured_exec_count = 4
         FROM sched_run r JOIN sched_order w ON w.sched_run_id = r.id
         WHERE r.id = $1 AND w.work_order_id = $2 ORDER BY w.work_order_id",
    )
    .bind(id)
    .bind(c.work)
    .fetch_one(&pool)
    .await?;
    assert!(baseline);
    let operations: Vec<bool> = sqlx::query_scalar(
        "SELECT w.work_order_id IS NOT NULL AND CASE status
           WHEN 'locked' THEN w.work_order_id = $2 AND work_order_operation_id = $3 AND status_reason IS NULL
             AND scheduled_start_at = '2026-01-04 23:59:58Z' AND scheduled_end_at = '2026-01-05 00:01Z'
             AND setup_s = 12 AND run_s = 50 AND late_s = 7
           WHEN 'unscheduled' THEN w.work_order_id = $4 AND work_order_operation_id = $5
             AND status_reason = 'material_unavailable'
             AND scheduled_start_at IS NULL AND scheduled_end_at IS NULL
             AND setup_s = 0 AND run_s = 25 AND late_s = 0 END
         FROM sched_operation_schedule s JOIN sched_order w ON w.id = s.sched_order_id
         WHERE s.sched_run_id = $1 ORDER BY status, s.id",
    ).bind(id).bind(c.work).bind(c.operation).bind(c.other_work).bind(c.other_operation).fetch_all(&pool).await?;
    assert_eq!(operations, [true, true]);
    let bookings: Vec<(i32, String, i32, bool)> = sqlx::query_as(
        "SELECT req_line_number, phase, quantity, s.work_order_operation_id = $2 AND CASE phase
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
        "SELECT capacity_s, load_s, bucket_start_at = '2026-01-05 00:00Z'
            AND bucket_end_at = '2026-01-05 01:00Z' AND CASE WHEN group_id IS NULL
              THEN resource_id = $2 AND capability_id IS NULL
              ELSE group_id = $3 AND resource_id IS NULL AND capability_id = $4 END
         FROM sched_capacity_load l LEFT JOIN sched_capacity_load_capability c
           ON c.capacity_load_id = l.id
         WHERE l.sched_run_id = $1 ORDER BY load_s, l.id, capability_id",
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
           WHEN 'late' THEN exception_type = 'locked_late'
             AND w.work_order_id = $2 AND work_order_operation_id = $3 AND resource_id = $4 AND group_id IS NULL
             AND occur_at = '2026-01-05 00:01Z'
           WHEN 'missing' THEN exception_type = 'material_unavailable'
             AND w.work_order_id = $5 AND work_order_operation_id = $7 AND resource_id IS NULL AND group_id IS NULL
             AND occur_at IS NULL
           WHEN 'overload' THEN exception_type = 'capacity_overload'
             AND e.operation_schedule_id IS NULL AND resource_id IS NULL AND group_id = $6
             AND occur_at = '2026-01-05 00:00Z' END
         FROM sched_exception_message e
         LEFT JOIN sched_operation_schedule s ON s.id = e.operation_schedule_id
         LEFT JOIN sched_order w ON w.id = s.sched_order_id
         WHERE e.sched_run_id = $1 ORDER BY reason, e.id",
    )
    .bind(id)
    .bind(c.work)
    .bind(c.operation)
    .bind(c.resource)
    .bind(c.other_work)
    .bind(c.group)
    .bind(c.other_operation)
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
        (
            "UPDATE sched_exception_message SET reason = 'changed'",
            "SC001",
        ),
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
        "ALTER TABLE sched_exception_message ADD CONSTRAINT reject_overload CHECK (reason <> 'overload')",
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
            AND NOT EXISTS (SELECT FROM sched_order)
            AND NOT EXISTS (SELECT FROM sched_operation_schedule)
            AND NOT EXISTS (SELECT FROM sched_resource_booking)
            AND NOT EXISTS (SELECT FROM sched_capacity_load)
            AND NOT EXISTS (SELECT FROM sched_capacity_load_capability)
            AND NOT EXISTS (SELECT FROM sched_exception_message)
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
        "setup_s",
        "run_s",
        "late_s",
        "quantity",
        "capacity_s",
        "load_s",
        "qty",
        "captured_quantity",
        "captured_built_quantity",
    ] {
        let mut result = c.result.clone();
        let mut data = c.extracted.clone();
        match column {
            "setup_s" => result.operations[0].setup_s = 2_147_483_648,
            "run_s" => result.operations[0].run_s = u64::MAX,
            "late_s" => result.operations[0].late_s = u64::MAX,
            "quantity" => result.bookings[0].quantity = u32::MAX,
            "capacity_s" => result.load_buckets[0].capacity_s = u64::MAX,
            "load_s" => result.load_buckets[0].load_s = u64::MAX,
            "qty" => data.snapshot.orders[0].quantity = Decimal::new(1, 7),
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

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_links_reject_completion(pool: PgPool) -> TestResult {
    let c = fixture(&pool).await?;
    for case in [
        "missing capture",
        "orphan capture",
        "duplicate capture",
        "missing operation",
        "duplicate snapshot operation",
        "duplicate operation",
        "unknown booking",
        "unknown message",
        "order without operation",
    ] {
        let mut data = c.extracted.clone();
        let mut result = c.result.clone();
        match case {
            "missing capture" => data.work_order_inputs.clear(),
            "orphan capture" => {
                let mut extra = data.work_order_inputs[0].clone();
                extra.work_order_id = Uuid::now_v7();
                data.work_order_inputs.push(extra);
            }
            "duplicate capture" => data
                .work_order_inputs
                .push(data.work_order_inputs[0].clone()),
            "duplicate snapshot operation" => {
                let steps = &mut data.snapshot.orders[0].operations;
                steps.push(steps[0].clone());
            }
            "missing operation" => result.operations[0].op_key.op_id = key(c.other_operation),
            "duplicate operation" => result.operations.push(result.operations[0].clone()),
            "unknown booking" => result.bookings[0].op_key.op_id = key(c.other_operation),
            "unknown message" => {
                result.operations.pop();
            }
            "order without operation" => result.exceptions[1].op_key = None,
            _ => unreachable!(),
        }
        let mut handle = admit(&pool, &options()).await?;
        let outcome = complete(&pool, &mut handle, &data, &result).await;
        assert!(
            outcome.as_ref().is_err_and(|e| e.is_invalid_result()),
            "{case}: {outcome:?}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn orders_without_operations_still_keep_their_inputs(pool: PgPool) -> TestResult {
    let mut c = fixture(&pool).await?;
    for order in &mut c.extracted.snapshot.orders {
        order.operations.clear();
    }
    c.extracted.work_order_inputs.reverse();
    let mut handle = admit(&pool, &options()).await?;
    let result = schedule(&c.extracted.snapshot)?;
    let outcome = complete(&pool, &mut handle, &c.extracted, &result).await?;
    assert_eq!(outcome.counts.orders, 2);
    assert_eq!(outcome.counts.operations, 0);
    let hash: String =
        sqlx::query_scalar("SELECT captured_ops_hash FROM sched_order WHERE work_order_id = $1")
            .bind(c.work)
            .fetch_one(&pool)
            .await?;
    assert_eq!(hash, "ops-A");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stored_schedule_matches_snapshot_and_result_for_all_sources(pool: PgPool) -> TestResult {
    let base = Fixture::new(pool.clone()).await?;
    let f = SchedFixture { base: &base };
    let mut opts = options();
    opts.extract.mrp_run_id = Some(f.advisory_run().await?);
    base.work_order("A", base.item("part").await?, 1, 0, 0, 1)
        .await?;
    let cal = f.calendar("day").await?;
    f.exception(cal, at(0), at(7), true).await?;
    let machine = f
        .resource("R", cal, "work_center", Some(base.site.work_center))
        .await?;
    sqlx::raw_sql(
        "UPDATE work_order_operation SET run_rate = 1; UPDATE bom_operation SET run_rate = 1;",
    )
    .execute(&pool)
    .await?;
    let mut handle = admit(&pool, &opts).await?;
    let mut data = wamn_sched::extract(&pool, &opts.extract).await?;
    // Distinguish scheduler inputs from live catalog values and captured work quantities.
    for (n, order) in data.snapshot.orders.iter_mut().enumerate() {
        order.priority = i32::try_from(n)? + 1;
        order.quantity += Decimal::new(123456, 6);
        order.operations[0].line_number = 42;
        order.earliest_start_at = Some(SchedTime(60));
        order.due_at = SchedTime(30);
    }
    let result = schedule(&data.snapshot)?;
    let outcome = complete(&pool, &mut handle, &data, &result).await?;
    let run = outcome.run_id;
    let utc = |time: SchedTime| snapshot_at() + TimeDelta::seconds(time.0);
    assert_eq!(data.snapshot.orders.len(), 3);
    assert_eq!(result.operations.len(), 3);
    assert_eq!(result.bookings.len(), 3);
    assert_eq!(result.exceptions.len(), 6);
    assert_eq!(data.work_order_inputs.len(), 1);
    assert!(
        data.snapshot
            .orders
            .iter()
            .any(|o| matches!(o.order_ref, OrderRef::FirmPlannedOrder(_)))
    );
    assert!(
        data.snapshot
            .orders
            .iter()
            .any(|o| matches!(o.order_ref, OrderRef::PlannedOrder(_)))
    );
    assert!(!result.load_buckets.is_empty());
    let counts: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM sched_order), (SELECT count(*) FROM sched_operation_schedule),
                (SELECT count(*) FROM sched_resource_booking), (SELECT count(*) FROM sched_capacity_load),
                (SELECT count(*) FROM sched_exception_message)"
    ).fetch_one(&pool).await?;
    assert_eq!(
        counts,
        (3, 3, 3, i64::try_from(result.load_buckets.len())?, 6)
    );
    for order in &data.snapshot.orders {
        let (work, firm, planned) = match &order.order_ref {
            OrderRef::WorkOrder(id) => (Some(&id.0), None, None),
            OrderRef::FirmPlannedOrder(id) => (None, Some(&id.0), None),
            OrderRef::PlannedOrder(id) => (None, None, Some(&id.0)),
        };
        let stored: Uuid = sqlx::query_scalar(
            "SELECT id FROM sched_order WHERE sched_run_id = $1 AND durable_key = $2
             AND item_id::text = $3 AND site_location_id::text = $4 AND qty = $5 AND priority = $6
             AND due_at = $7 AND earliest_start_at = $8 AND captured_updated_at IS NULL
             AND work_order_id::text IS NOT DISTINCT FROM $9 AND firm_planned_order_id::text IS NOT DISTINCT FROM $10
             AND planned_order_id::text IS NOT DISTINCT FROM $11"
        ).bind(run).bind(&order.durable_key).bind(&order.item_id.0).bind(&order.site_location_id.0)
        .bind(order.quantity).bind(order.priority).bind(utc(order.due_at)).bind(order.earliest_start_at.map(utc))
        .bind(work).bind(firm).bind(planned).fetch_one(&pool).await?;
        let capture = work.map(|_| &data.work_order_inputs[0]);
        type Captured = (
            Option<i32>,
            Option<Decimal>,
            Option<Decimal>,
            Option<String>,
            Option<i32>,
        );
        let fields: Captured = sqlx::query_as(
            "SELECT captured_status_id, captured_quantity, captured_built_quantity, captured_ops_hash,
                    captured_exec_count FROM sched_order WHERE id = $1"
        ).bind(stored).fetch_one(&pool).await?;
        assert_eq!(
            fields,
            (
                capture.map(|i| i.status_id),
                capture.map(|i| i.quantity),
                capture.map(|i| i.built_quantity),
                capture.map(|i| i.ops_hash.clone()),
                capture.map(|i| i.exec_count)
            )
        );
        let step = &order.operations[0];
        let op = result
            .operations
            .iter()
            .find(|o| o.op_key.order_ref == order.order_ref)
            .ok_or("operation")?;
        assert_eq!(op.op_key.op_id, step.op_id);
        assert_eq!(op.status, OperationScheduleStatus::Scheduled);
        assert_eq!(op.status_reason, Some(ExceptionType::InsufficientLeadTime));
        let scheduled: Uuid = sqlx::query_scalar(
            "SELECT id FROM sched_operation_schedule WHERE sched_run_id = $1 AND sched_order_id = $2
             AND line_number = $3 AND work_order_operation_id::text IS NOT DISTINCT FROM $4
             AND bom_operation_id::text IS NOT DISTINCT FROM $5 AND scheduled_start_at = $6
             AND scheduled_end_at = $7 AND setup_s = $8 AND run_s = $9 AND late_s = $10
             AND status = 'scheduled' AND status_reason = 'insufficient_lead_time'"
        ).bind(run).bind(stored).bind(step.line_number).bind(work.map(|_| &step.op_id.0))
        .bind(work.is_none().then_some(&step.op_id.0)).bind(op.scheduled_start_at.map(utc))
        .bind(op.scheduled_end_at.map(utc)).bind(i32::try_from(op.setup_s)?).bind(i32::try_from(op.run_s)?)
        .bind(i64::try_from(op.late_s)?).fetch_one(&pool).await?;
        let b = result
            .bookings
            .iter()
            .find(|b| b.op_key == op.op_key)
            .ok_or("booking")?;
        assert_eq!(b.target, LoadTarget::Resource(key(machine)));
        assert_eq!(b.phase, BookingPhase::Run);
        sqlx::query("SELECT id FROM sched_resource_booking WHERE sched_run_id = $1 AND operation_schedule_id = $2
                     AND resource_id = $3 AND group_id IS NULL AND phase = 'run' AND req_line_number = $4
                     AND quantity = $5 AND segment_start_at = $6 AND segment_end_at = $7")
            .bind(run).bind(scheduled).bind(machine).bind(b.req_line_number).bind(i32::try_from(b.quantity)?)
            .bind(utc(b.start_at)).bind(utc(b.end_at)).fetch_one(&pool).await?;
        let messages = result
            .exceptions
            .iter()
            .filter(|e| e.op_key.as_ref() == Some(&op.op_key));
        assert_eq!(messages.clone().count(), 2);
        for e in messages {
            assert_eq!(e.order_ref.as_ref(), Some(&order.order_ref));
            assert_eq!(e.target, None);
            let code = match e.exception_type {
                ExceptionType::InsufficientLeadTime => "insufficient_lead_time",
                ExceptionType::LateFinish => "late_finish",
                _ => return Err("unexpected exception".into()),
            };
            sqlx::query("SELECT id FROM sched_exception_message WHERE sched_run_id = $1 AND operation_schedule_id = $2
                         AND resource_id IS NULL AND group_id IS NULL AND exception_type = $3 AND reason = $4 AND occur_at = $5")
                .bind(run).bind(scheduled).bind(code).bind(&e.reason).bind(e.occur_at.map(utc)).fetch_one(&pool).await?;
        }
    }
    for l in &result.load_buckets {
        assert_eq!(l.target, LoadTarget::Resource(key(machine)));
        sqlx::query("SELECT id FROM sched_capacity_load WHERE sched_run_id = $1 AND resource_id = $2 AND group_id IS NULL
                     AND bucket_start_at = $3 AND bucket_end_at = $4 AND capacity_s = $5 AND load_s = $6")
            .bind(run).bind(machine).bind(utc(l.bucket_start_at)).bind(utc(l.bucket_end_at))
            .bind(i64::try_from(l.capacity_s)?).bind(i64::try_from(l.load_s)?).fetch_one(&pool).await?;
    }
    Ok(())
}
