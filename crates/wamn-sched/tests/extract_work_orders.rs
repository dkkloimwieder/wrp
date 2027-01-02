mod common;

use common::{Fixture, SchedFixture, at};
use rust_decimal::Decimal;
use sched_core::{
    AssignmentPolicy, ExtKey, MaterialStatus, OrderRef, RequirementPhase, ResourceSelector,
    RunDuration, SchedTime, schedule,
};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use wamn_sched::{Extracted, extract};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn job(pool: &PgPool) -> sqlx::Result<(Fixture, Uuid, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    let wo = f.work_order("WO", item, 36, 5, -1, 2).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 12.34567899, setup_time = 2.01")
        .execute(pool)
        .await?;
    Ok((f, item, wo.operation))
}

async fn read(f: &Fixture) -> Result<Extracted, wamn_sched::Error> {
    extract(&f.pool, &SchedFixture { base: f }.options()).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn default_policy_cuts_rate_and_prefers_group_over_resource(pool: PgPool) -> TestResult {
    let (f, _, id) = job(&pool).await?;
    let s = SchedFixture { base: &f };
    let r = s
        .resource(
            "center",
            s.calendar("shift").await?,
            "work_center",
            Some(f.site.work_center),
        )
        .await?;
    sqlx::query("UPDATE sched_resource SET active = false")
        .execute(&pool)
        .await?;
    let data = read(&f).await?;
    assert_eq!(data.snapshot.orders.len(), 1);
    let order = &data.snapshot.orders[0];
    assert_eq!(order.durable_key, "work:test-WO");
    assert_eq!(order.priority, 0);
    assert_eq!(order.earliest_start_at, None);
    let op = &order.operations[0];
    assert_eq!(op.op_id.0, id.to_string());
    assert_eq!(op.durable_key, "test-WO-10");
    assert_eq!(op.base_setup_s, 3);
    assert_eq!(
        op.run_duration,
        RunDuration::RatePerHour(Decimal::new(12_345_678, 6))
    );
    assert!(!op.setup_interruptible && op.run_interruptible);
    assert_eq!((op.queue_s, op.move_s, op.wait_s), (0, 0, 0));
    assert_eq!(op.material_status, MaterialStatus::NotRequired);
    let req = &op.requirements[0];
    assert!(req.is_primary);
    assert_eq!(req.quantity, 1);
    assert_eq!(req.phase, RequirementPhase::SetupAndRun);
    assert_eq!(req.assignment_policy, AssignmentPolicy::SameResource);
    assert_eq!(
        req.selector,
        ResourceSelector::Specific(ExtKey(r.to_string()))
    );
    schedule(&data.snapshot)?;
    // The fraction is smaller than Decimal can hold.
    sqlx::query("UPDATE work_order_operation SET setup_time = 1.00000000000000000000000000001")
        .execute(&pool)
        .await?;
    let g = s.group("group", Some(f.site.work_center)).await?;
    let data = read(&f).await?;
    assert_eq!(data.snapshot.orders[0].operations[0].base_setup_s, 2);
    assert_eq!(
        data.snapshot.orders[0].operations[0].requirements[0].selector,
        ResourceSelector::Group {
            group_id: ExtKey(g.to_string()),
            required_capabilities: vec![]
        }
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_order_replaces_the_whole_bom_policy_and_requirement_set(pool: PgPool) -> TestResult {
    let (f, item, op) = job(&pool).await?;
    let bom = f.bom("route", item).await?;
    let s = SchedFixture { base: &f };
    let group = s.group("crew", None).await?;
    sqlx::query("UPDATE work_order_operation SET bom_operation_id = $1")
        .bind(bom.operation)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO sched_bom_operation_policy
        (bom_operation_id, fixed_run_s, setup_interruptible, run_interruptible, queue_s, move_s, wait_s)
        VALUES ($1, 0, true, false, 3, 4, 5)")
        .bind(bom.operation).execute(&pool).await?;
    sqlx::query(
        "INSERT INTO sched_bom_operation_resource_req
        (id, bom_operation_id, line_number, group_id, is_primary, phase, quantity, assignment_policy)
        VALUES (uuidv7(), $1, 7, $2, true, 'setup_and_run', 1, 'same_resource'),
               (uuidv7(), $1, 9, $2, false, 'setup_only', 2, 'any_qualified_per_segment')",
    )
    .bind(bom.operation)
    .bind(group)
    .execute(&pool)
    .await?;
    let snap = read(&f).await?.snapshot;
    assert_eq!(snap.orders.len(), 1);
    let route = &snap.orders[0].operations[0];
    assert_eq!(route.run_duration, RunDuration::FixedSeconds(0));
    assert!(route.setup_interruptible && !route.run_interruptible);
    assert_eq!((route.queue_s, route.move_s, route.wait_s), (3, 4, 5));
    assert_eq!(route.requirements.len(), 2);
    let secondary = &route.requirements[1];
    assert_eq!((secondary.line_number, secondary.quantity), (9, 2));
    assert_eq!(secondary.phase, RequirementPhase::SetupOnly);
    assert_eq!(
        secondary.assignment_policy,
        AssignmentPolicy::AnyQualifiedPerSegment
    );
    assert!(schedule(&snap).is_err_and(|e| e.is_unsupported_feature()));

    sqlx::query(
        "INSERT INTO sched_work_order_operation_policy (work_order_operation_id, wait_s)
                 VALUES ($1, 8)",
    )
    .bind(op)
    .execute(&pool)
    .await?;
    let req: Uuid = sqlx::query_scalar(
        "INSERT INTO sched_work_order_operation_resource_req
        (id, work_order_operation_id, line_number, group_id, is_primary)
        VALUES (uuidv7(), $1, 1, $2, true) RETURNING id",
    )
    .bind(op)
    .bind(group)
    .fetch_one(&pool)
    .await?;
    let cap: Uuid = sqlx::query_scalar(
        "INSERT INTO sched_capability VALUES (uuidv7(), 'cut', 'Cut') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query("INSERT INTO sched_work_order_operation_req_capability VALUES ($1, $2)")
        .bind(req)
        .bind(cap)
        .execute(&pool)
        .await?;
    let snap = read(&f).await?.snapshot;
    let route = &snap.orders[0].operations[0];
    assert_eq!(
        route.run_duration,
        RunDuration::RatePerHour(Decimal::new(12_345_678, 6))
    );
    assert!(!route.setup_interruptible && route.run_interruptible);
    assert_eq!((route.queue_s, route.move_s, route.wait_s), (0, 0, 8));
    assert_eq!(route.requirements.len(), 1);
    assert_eq!(
        route.requirements[0].selector,
        ResourceSelector::Group {
            group_id: ExtKey(group.to_string()),
            required_capabilities: vec![ExtKey(cap.to_string())]
        }
    );
    assert!(schedule(&snap).is_err_and(|e| e.is_unsupported_feature()));

    // Specific has no place to store a capability filter.
    let tool = s
        .resource("tool", s.calendar("shift").await?, "tooling", None)
        .await?;
    sqlx::query(
        "UPDATE sched_work_order_operation_resource_req
                 SET group_id = NULL, resource_id = $1 WHERE id = $2",
    )
    .bind(tool)
    .bind(req)
    .execute(&pool)
    .await?;
    let mut options = SchedFixture { base: &f }.options();
    options.fail_fast = true;
    let err = extract(&pool, &options)
        .await
        .err()
        .ok_or("lost a capability filter")?;
    assert!(err.to_string().contains("test-WO-10"));
    assert!(err.to_string().contains("capability"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn bad_duration_and_missing_resource_identify_operation(pool: PgPool) -> TestResult {
    let (f, _, _) = job(&pool).await?;
    let err = read(&f).await.err().ok_or("accepted missing resource")?;
    assert!(err.is_missing_resource());
    assert!(err.to_string().contains("test-WO-10"));
    assert!(err.to_string().contains("test-site-center"));
    SchedFixture { base: &f }
        .group("group", Some(f.site.work_center))
        .await?;
    let mut options = SchedFixture { base: &f }.options();
    options.fail_fast = true;
    for change in [
        "run_rate = NULL",
        "run_rate = 0.0000009",
        "run_rate = 1, setup_time = -0.1",
    ] {
        sqlx::query(AssertSqlSafe(format!(
            "UPDATE work_order_operation SET {change}"
        )))
        .execute(&pool)
        .await?;
        let err = extract(&pool, &options)
            .await
            .err()
            .ok_or("accepted invalid duration")?;
        assert!(err.is_invalid_duration());
        assert!(err.to_string().contains("work:test-WO"));
        assert!(err.to_string().contains("test-WO-10"));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fractional_completions_leave_one_millionth_of_a_case(pool: PgPool) -> TestResult {
    let (f, _, op) = job(&pool).await?;
    SchedFixture { base: &f }
        .group("group", Some(f.site.work_center))
        .await?;
    sqlx::query("UPDATE work_order_operation SET uom_id = $1, quantity = 1")
        .bind(f.case)
        .execute(&pool)
        .await?;
    sqlx::query(
        "WITH e AS (INSERT INTO production_execution (number, site_location_id)
                   VALUES ('run', $1) RETURNING id)
         INSERT INTO production_execution_operation
             (production_execution_id, line_number, number, work_order_operation_id,
              work_center_id, completed_quantity, uom_id)
         SELECT e.id, i, 'run-' || i, $2, $3, 0.999999, $4
         FROM e CROSS JOIN generate_series(1, 12) i ORDER BY i",
    )
    .bind(f.site.id)
    .bind(op)
    .bind(f.site.work_center)
    .bind(f.uom)
    .execute(&pool)
    .await?;
    let data = read(&f).await?;
    assert_eq!(data.snapshot.orders.len(), 1);
    assert_eq!(
        data.snapshot.orders[0].operations[0].remaining_qty,
        Decimal::new(1, 6)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn progress_is_measured_in_the_operation_unit(pool: PgPool) -> TestResult {
    let (f, _, op) = job(&pool).await?;
    SchedFixture { base: &f }
        .group("group", Some(f.site.work_center))
        .await?;
    sqlx::query("UPDATE work_order_operation SET uom_id = $1, quantity = NULL")
        .bind(f.case)
        .execute(&pool)
        .await?;
    let data = read(&f).await?;
    // The balance of 31 each rounds up to 2.583334 cases.
    assert_eq!(
        data.snapshot.orders[0].operations[0].remaining_qty,
        Decimal::new(2_583_334, 6)
    );
    sqlx::query(
        "WITH e AS (INSERT INTO production_execution (number, site_location_id)
                 VALUES ('run', $1) RETURNING id)
                 INSERT INTO production_execution_operation
                 (production_execution_id, line_number, number, work_order_operation_id,
                  work_center_id, completed_quantity, uom_id)
                 SELECT e.id, i, 'run-' || i, $2, $3, qty, unit FROM e CROSS JOIN
                 (VALUES (1, 6, $4::uuid), (2, 1, NULL)) AS v(i,qty,unit) ORDER BY i",
    )
    .bind(f.site.id)
    .bind(op)
    .bind(f.site.work_center)
    .bind(f.uom)
    .execute(&pool)
    .await?;
    let data = read(&f).await?;
    let work_order: Uuid =
        sqlx::query_scalar("SELECT work_order_id FROM work_order_operation WHERE id = $1")
            .bind(op)
            .fetch_one(&pool)
            .await?;
    let order = &data.snapshot.orders[0];
    assert_eq!(
        order.order_ref,
        OrderRef::WorkOrder(ExtKey(work_order.to_string()))
    );
    assert_eq!(order.quantity, Decimal::from(36));
    // The 6 each and 1 case completed exceed the 5 each built.
    assert_eq!(order.operations[0].remaining_qty, Decimal::new(15, 1));
    let (wrong, _) = f.units("weight").await?;
    sqlx::query("UPDATE production_execution_operation SET uom_id = $1")
        .bind(wrong)
        .execute(&pool)
        .await?;
    let data = read(&f).await?;
    assert!(data.snapshot.orders.is_empty());
    assert_eq!(data.ejected_orders.len(), 1);
    assert_eq!(data.ejected_orders[0].operations[0].op_id, op);
    let mut options = SchedFixture { base: &f }.options();
    options.fail_fast = true;
    assert!(
        extract(&pool, &options)
            .await
            .is_err_and(|e| e.is_wrong_uom() && e.to_string().contains("test-WO-10"))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_open_unfinished_work_has_dates(pool: PgPool) -> TestResult {
    let (mut f, item, _) = job(&pool).await?;
    SchedFixture { base: &f }
        .group("group", Some(f.site.work_center))
        .await?;
    f.work_order("done", item, 1, 2, 0, 2).await?;
    f.operation_status = "closed";
    f.work_order("closed", item, 1, 0, 0, 2).await?;
    f.operation_status = "open";
    f.order_status = "closed";
    f.work_order("archived", item, 1, 0, 0, 2).await?;
    sqlx::query("UPDATE work_order SET planned_end_at = $1")
        .bind(at(3))
        .execute(&pool)
        .await?;
    let data = read(&f).await?;
    assert_eq!(data.snapshot.orders.len(), 1);
    let order = &data.snapshot.orders[0];
    assert_eq!(order.due_at, SchedTime(172_800));
    assert_eq!(
        order.operations[0].prior_planned_start_at,
        Some(SchedTime(-86_400))
    );
    sqlx::raw_sql(
        "UPDATE work_order SET required_completion_at = NULL;
                   UPDATE work_order_operation SET planned_start_at = NULL;",
    )
    .execute(&pool)
    .await?;
    let data = read(&f).await?;
    assert_eq!(
        data.snapshot.orders[0].due_at,
        data.snapshot.config.horizon_end_at
    );
    assert_eq!(
        data.snapshot.orders[0].operations[0].prior_planned_start_at,
        None
    );
    sqlx::query("UPDATE work_order SET planned_end_at = NULL")
        .execute(&pool)
        .await?;
    assert_eq!(
        read(&f).await?.snapshot.orders[0].due_at,
        SchedTime(345_600)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn closed_steps_are_skipped_on_an_open_order(pool: PgPool) -> TestResult {
    let (f, _, _) = job(&pool).await?;
    SchedFixture { base: &f }
        .group("group", Some(f.site.work_center))
        .await?;
    sqlx::query(
        "INSERT INTO work_order_operation
        (work_order_id, line_number, number, type_id, status_id, work_center_id)
        SELECT work_order_id, 20, 'old', type_id,
        (SELECT id FROM work_order_operation_status WHERE code = 'closed'), work_center_id
        FROM work_order_operation ORDER BY id",
    )
    .execute(&pool)
    .await?;
    let data = read(&f).await?;
    assert_eq!(data.snapshot.orders[0].operations.len(), 1);
    Ok(())
}

// 100 units, 8 lost at the first operation and 46 of the 92 others built.
#[sqlx::test(migrations = "../../migrations")]
async fn lost_units_leave_the_same_work_as_in_mrp(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    let wo = f.work_order("WO", item, 100, 0, -1, 2).await?;
    sqlx::query(
        "INSERT INTO work_order_operation
             (work_order_id, line_number, number, work_center_id, uom_id, type_id, status_id)
         SELECT work_order_id, 20, 'cases', work_center_id, $1, type_id, status_id
         FROM work_order_operation",
    )
    .bind(f.case)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 12")
        .execute(&pool)
        .await?;
    SchedFixture { base: &f }
        .group("group", Some(f.site.work_center))
        .await?;
    let loss = wamn_mrp::ops::PostScrap {
        work_order_id: wo.id,
        operation_id: wo.operation,
        quantity: 8.into(),
        uom_id: f.uom,
        scrapped_at: at(0),
        consumptions: vec![],
    };
    wamn_mrp::ops::post_scrap(&pool, loss).await?;
    let left = async || {
        let order = read(&f).await?.snapshot.orders.remove(0);
        let steps = order.operations.iter().map(|op| op.remaining_qty);
        Ok::<_, wamn_sched::Error>((order.quantity, steps.collect::<Vec<_>>()))
    };
    // 92 each are 7.666667 cases.
    let expected = vec![92.into(), Decimal::new(7_666_667, 6)];
    assert_eq!(left().await?, (92.into(), expected));
    sqlx::query("UPDATE work_order SET built_quantity = 46")
        .execute(&pool)
        .await?;
    let expected = vec![46.into(), Decimal::new(3_833_334, 6)];
    assert_eq!(left().await?, (92.into(), expected));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn exact_bench_seconds(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    f.work_order("WO", f.item("part").await?, 1, 0, 0, 2)
        .await?;
    SchedFixture { base: &f }
        .group("group", Some(f.site.work_center))
        .await?;
    sqlx::raw_sql("UPDATE work_order_operation SET run_rate=1,operation_yield_pct=33.333333;
 INSERT INTO work_order_operation(work_order_id,line_number,number,work_center_id,type_id,status_id,run_rate)
 SELECT work_order_id,20,'bench',work_center_id,type_id,status_id,1 FROM work_order_operation").execute(&pool).await?;
    let s = read(&f).await?;
    assert_eq!(
        sched_core::run_s("WO", &s.snapshot.orders[0].operations[1], Decimal::ONE)?,
        1200
    );
    // A case has twelve units. The displayed balance of 0.027778 cases
    // would take 101 seconds, but the unrounded work takes 100.
    sqlx::query("UPDATE work_order_operation SET uom_id=$1 WHERE line_number=20")
        .bind(f.case)
        .execute(&pool)
        .await?;
    let s = read(&f).await?;
    assert_eq!(
        sched_core::run_s("WO", &s.snapshot.orders[0].operations[1], Decimal::ONE)?,
        100
    );
    Ok(())
}
