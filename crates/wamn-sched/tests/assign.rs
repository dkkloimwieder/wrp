mod common;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use common::{Fixture, SchedFixture, at};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;
use wamn_sched::{
    AssignScope, AssignSummary, RunOptions, RunType, apply_schedule, assign_schedule, run,
};

fn counts(summary: &AssignSummary) -> (u64, u64, u64) {
    (
        summary.assignments,
        summary.operations,
        summary.skipped_operations,
    )
}

async fn fixture(pool: &PgPool) -> Result<(Fixture, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let calendar = s.calendar("shift").await?;
    s.exception(calendar, at(0), at(4), true).await?;
    s.resource("R", calendar, "work_center", Some(f.site.work_center))
        .await?;
    Ok((f, calendar))
}

async fn order(f: &Fixture, label: &str) -> Result<Uuid> {
    let order = f
        .work_order(label, f.item(label).await?, 1, 0, 2, 3)
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1 WHERE id = $1")
        .bind(order.operation)
        .execute(&f.pool)
        .await?;
    Ok(order.id)
}

async fn publish(f: &Fixture, mrp_run_id: Option<Uuid>) -> Result<Uuid> {
    let mut extract = SchedFixture { base: f }.options();
    extract.mrp_run_id = mrp_run_id;
    Ok(run(
        &f.pool,
        &RunOptions {
            extract,
            run_type: RunType::Authoritative,
        },
    )
    .await?
    .run_id)
}

async fn apply(f: &Fixture) -> Result<Uuid> {
    let id = publish(f, None).await?;
    apply_schedule(&f.pool, id, true).await?;
    Ok(id)
}

async fn assignments(pool: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar("SELECT id FROM production_assignment ORDER BY id")
        .fetch_all(pool)
        .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn writes_the_envelope_and_participants_of_each_booked_resource(pool: PgPool) -> Result<()> {
    let (f, calendar) = fixture(&pool).await?;
    order(&f, "route").await?;
    let s = SchedFixture { base: &f };
    let center = sqlx::query_scalar(
        "INSERT INTO work_center (site_location_id, number, name, type_id, status_id)
         SELECT site_location_id, 'W', 'W', type_id, status_id FROM work_center WHERE id = $1
         RETURNING id",
    )
    .bind(f.site.work_center)
    .fetch_one(&pool)
    .await?;
    let equipment = sqlx::query_scalar(
        "INSERT INTO equipment (number, name, site_location_id, work_center_id)
         VALUES ('E', 'E', $1, $2) RETURNING id",
    )
    .bind(f.site.id)
    .bind(center)
    .fetch_one(&pool)
    .await?;
    let employee = sqlx::query_scalar("INSERT INTO employee (number) VALUES ('P') RETURNING id")
        .fetch_one(&pool)
        .await?;
    let work = s
        .resource("W", calendar, "work_center", Some(center))
        .await?;
    let machine = s
        .resource("E", calendar, "equipment", Some(equipment))
        .await?;
    let person = s
        .resource("P", calendar, "operator", Some(employee))
        .await?;
    sqlx::query(
        "INSERT INTO work_order_operation
             (work_order_id, line_number, number, work_center_id, quantity, type_id, status_id, run_rate)
         SELECT work_order_id, line, number || '-' || line, work_center_id, 1, type_id, status_id, 1
         FROM work_order_operation CROSS JOIN (VALUES (20), (30)) lines(line)",
    )
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE work_order_operation SET setup_time = 60")
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO sched_work_order_operation_resource_req
            (id, work_order_operation_id, line_number, resource_id, is_primary)
         SELECT uuidv7(), id, 7, CASE line_number WHEN 10 THEN $1::uuid WHEN 20 THEN $2 ELSE $3 END, true
         FROM work_order_operation",
    )
    .bind(work)
    .bind(machine)
    .bind(person)
    .execute(&pool)
    .await?;

    let run_id = apply(&f).await?;
    let summary = assign_schedule(&pool, run_id, &AssignScope::All).await?;
    assert_eq!(counts(&summary), (1, 3, 0));
    let (id, number, site, start_at, end_at): (Uuid, String, Uuid, DateTime<Utc>, DateTime<Utc>) =
        sqlx::query_as("SELECT id, number, site_location_id, planned_start_at, planned_end_at FROM production_assignment")
        .fetch_one(&pool).await?;
    assert_eq!(number, format!("PA-{id}"));
    assert_eq!(site, f.site.id);
    let step = TimeDelta::minutes(61);
    assert_eq!((start_at, end_at), (at(0), at(0) + step * 3));
    let rows = sqlx::query(
        "SELECT a.*, p.employee_id, e.equipment_id
         FROM production_assignment_operation a
         JOIN sched_assignment_record r ON r.production_assignment_operation_id = a.id
           AND r.production_assignment_id = a.production_assignment_id
           AND r.work_order_operation_id = a.work_order_operation_id
         JOIN work_order_operation o ON o.id = a.work_order_operation_id AND o.line_number = a.line_number
         LEFT JOIN production_assignment_operation_employee p ON p.production_assignment_operation_id = a.id
         LEFT JOIN production_assignment_operation_equipment e ON e.production_assignment_operation_id = a.id
         WHERE r.sched_run_id = $1 AND a.production_assignment_id = $2 ORDER BY a.line_number",
    )
    .bind(run_id)
    .bind(id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(rows.len(), 3);
    for (i, row) in (0..3).zip(rows) {
        let line = (i + 1) * 10;
        assert_eq!(row.get::<i32, _>("line_number"), line);
        assert_eq!(row.get::<String, _>("number"), format!("{number}-{line}"));
        assert_eq!(
            row.get::<Uuid, _>("work_center_id"),
            if i == 2 { f.site.work_center } else { center }
        );
        assert_eq!(
            row.get::<Option<Uuid>, _>("employee_id"),
            (i == 2).then_some(employee)
        );
        assert_eq!(
            row.get::<Option<Uuid>, _>("equipment_id"),
            (i == 1).then_some(equipment)
        );
        assert_eq!(row.get::<Uuid, _>("uom_id"), f.uom);
        assert_eq!(row.get::<Decimal, _>("quantity"), Decimal::ONE);
        assert_eq!(
            row.get::<DateTime<Utc>, _>("planned_start_at"),
            at(0) + step * i
        );
        assert_eq!(
            row.get::<DateTime<Utc>, _>("planned_end_at"),
            at(0) + step * (i + 1)
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn repeat_changes_nothing_and_next_run_keeps_the_old_assignment(pool: PgPool) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    order(&f, "A").await?;
    let first = apply(&f).await?;
    let summary = assign_schedule(&pool, first, &AssignScope::All).await?;
    assert_eq!(summary.operations, 1);
    let before = assignments(&pool).await?;
    assert_eq!(
        assign_schedule(&pool, first, &AssignScope::All).await?,
        AssignSummary::default()
    );
    assert_eq!(assignments(&pool).await?, before);
    let second = apply(&f).await?;
    assert_eq!(
        assign_schedule(&pool, second, &AssignScope::All).await?,
        summary
    );
    let after = assignments(&pool).await?;
    assert_eq!(after.len(), 2);
    assert!(after.contains(&before[0]));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn concurrent_calls_create_one_assignment(pool: PgPool) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    order(&f, "A").await?;
    let id = apply(&f).await?;
    let (a, b) = tokio::try_join!(
        assign_schedule(&pool, id, &AssignScope::All),
        assign_schedule(&pool, id, &AssignScope::All)
    )?;
    assert_eq!(a.assignments + b.assignments, 1);
    assert_eq!(a.operations + b.operations, 1);
    assert_eq!(a.skipped_operations + b.skipped_operations, 0);
    assert_eq!(assignments(&pool).await?.len(), 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_order_then_all_assigns_only_the_rest(pool: PgPool) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    let a = order(&f, "A").await?;
    order(&f, "B").await?;
    let id = apply(&f).await?;
    let first = assign_schedule(&pool, id, &AssignScope::WorkOrders(vec![a])).await?;
    assert_eq!((first.assignments, first.operations), (1, 1));
    let orders: Vec<Uuid> = sqlx::query_scalar(
        "SELECT o.work_order_id FROM production_assignment_operation a
         JOIN work_order_operation o ON o.id = a.work_order_operation_id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(orders, [a]);
    assert_eq!(assign_schedule(&pool, id, &AssignScope::All).await?, first);
    assert_eq!(assignments(&pool).await?.len(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn moved_operation_is_skipped_for_its_original_order(pool: PgPool) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    let a = order(&f, "A").await?;
    let id = apply(&f).await?;
    let b = order(&f, "B").await?;
    sqlx::query("UPDATE work_order_operation SET work_order_id = $1, line_number = 20 WHERE work_order_id = $2")
        .bind(b).bind(a).execute(&pool).await?;
    let summary = assign_schedule(&pool, id, &AssignScope::WorkOrders(vec![a])).await?;
    assert_eq!(counts(&summary), (0, 0, 1));
    assert!(assignments(&pool).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn moved_operation_does_not_transfer_its_assignment(pool: PgPool) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    let a = order(&f, "A").await?;
    let b = order(&f, "B").await?;
    sqlx::query("UPDATE work_order_operation SET line_number = 20 WHERE work_order_id = $1")
        .bind(b)
        .execute(&pool)
        .await?;
    let id = apply(&f).await?;
    let first = assign_schedule(&pool, id, &AssignScope::WorkOrders(vec![a])).await?;
    assert_eq!(counts(&first), (1, 1, 0));
    sqlx::query("UPDATE work_order_operation SET work_order_id = $1 WHERE work_order_id = $2")
        .bind(b)
        .bind(a)
        .execute(&pool)
        .await?;
    let second = assign_schedule(&pool, id, &AssignScope::WorkOrders(vec![b])).await?;
    assert_eq!(counts(&second), (1, 1, 0));
    assert_eq!(assignments(&pool).await?.len(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejects_orders_outside_the_run_before_writing(pool: PgPool) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    let a = order(&f, "A").await?;
    let id = apply(&f).await?;
    let b = order(&f, "B").await?;
    let err = assign_schedule(&pool, id, &AssignScope::WorkOrders(vec![a, b]))
        .await
        .err()
        .context("accepted a work order outside the run")?;
    assert!(
        err.is_unknown_value() && err.to_string().contains(&b.to_string()),
        "{err}"
    );
    assert!(assignments(&pool).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejects_a_published_run_without_apply(pool: PgPool) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    order(&f, "A").await?;
    let id = publish(&f, None).await?;
    let err = assign_schedule(&pool, id, &AssignScope::All)
        .await
        .err()
        .context("accepted a run before apply")?;
    assert!(err.is_wrong_run_status(), "{err}");
    assert!(assignments(&pool).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn skipped_orders_with_old_dates_and_manually_moved_operations_get_nothing(
    pool: PgPool,
) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    let changed = order(&f, "changed").await?;
    let moved = order(&f, "moved").await?;
    let id = publish(&f, None).await?;
    sqlx::query("UPDATE work_order SET quantity = 2 WHERE id = $1")
        .bind(changed)
        .execute(&pool)
        .await?;
    let summary = apply_schedule(&pool, id, false).await?;
    assert_eq!(summary.skipped[0].work_order_id, changed);
    sqlx::query("UPDATE work_order_operation SET planned_end_at = planned_end_at + interval '1 second' WHERE work_order_id = $1")
        .bind(moved).execute(&pool).await?;
    let summary = assign_schedule(&pool, id, &AssignScope::All).await?;
    assert_eq!(counts(&summary), (0, 0, 2));
    assert!(assignments(&pool).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn later_operations_widen_the_same_assignment(pool: PgPool) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    order(&f, "route").await?;
    sqlx::query(
        "INSERT INTO work_order_operation
             (work_order_id, line_number, number, work_center_id, quantity, type_id, status_id, run_rate)
         SELECT work_order_id, 20, 'extra', work_center_id, 1, type_id, status_id, 1
         FROM work_order_operation",
    )
    .execute(&pool)
    .await?;
    let id = apply(&f).await?;
    sqlx::query("UPDATE work_order_operation SET planned_start_at = NULL WHERE line_number = 10")
        .execute(&pool)
        .await?;
    let first = assign_schedule(&pool, id, &AssignScope::All).await?;
    assert_eq!(counts(&first), (1, 1, 1));
    let before = assignments(&pool).await?;
    sqlx::query("UPDATE work_order_operation SET planned_start_at = $1 WHERE line_number = 10")
        .bind(at(0))
        .execute(&pool)
        .await?;
    let second = assign_schedule(&pool, id, &AssignScope::All).await?;
    assert_eq!(counts(&second), (0, 1, 0));
    assert_eq!(assignments(&pool).await?, before);
    let dates: (DateTime<Utc>, DateTime<Utc>) =
        sqlx::query_as("SELECT planned_start_at, planned_end_at FROM production_assignment")
            .fetch_one(&pool)
            .await?;
    assert_eq!(dates, (at(0), at(0) + TimeDelta::hours(2)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn locked_operation_gets_current_remaining_cases(pool: PgPool) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    let o = f
        .work_order("partial", f.item("part").await?, 36, 5, 2, 3)
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1, quantity = NULL, uom_id = $1")
        .bind(f.case)
        .execute(&pool)
        .await?;
    SchedFixture { base: &f }
        .execution(o.operation, "started", at(0))
        .await?;
    let id = apply(&f).await?;
    sqlx::query("UPDATE production_execution_operation SET completed_quantity = 18, uom_id = $1")
        .bind(f.uom)
        .execute(&pool)
        .await?;
    assign_schedule(&pool, id, &AssignScope::All).await?;
    let amount: (Decimal, Uuid) =
        sqlx::query_as("SELECT quantity, uom_id FROM production_assignment_operation")
            .fetch_one(&pool)
            .await?;
    assert_eq!(amount, (Decimal::new(15, 1), f.case));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn zero_remaining_quantity_skips_open_and_running_operations(pool: PgPool) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    let unstarted = order(&f, "unstarted").await?;
    let running = f
        .work_order("running", f.item("part").await?, 1, 0, 2, 3)
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1 WHERE id = $1")
        .bind(running.operation)
        .execute(&pool)
        .await?;
    SchedFixture { base: &f }
        .execution(running.operation, "started", at(0))
        .await?;
    let id = apply(&f).await?;
    sqlx::query("UPDATE work_order SET built_quantity = quantity WHERE id = $1")
        .bind(unstarted)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE production_execution_operation SET completed_quantity = 1")
        .execute(&pool)
        .await?;

    let summary = assign_schedule(&pool, id, &AssignScope::All).await?;
    assert_eq!(counts(&summary), (0, 0, 2));
    assert!(assignments(&pool).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn advisory_orders_get_no_assignment(pool: PgPool) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    let mrp = SchedFixture { base: &f }.advisory_run().await?;
    sqlx::query("UPDATE bom_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    let id = publish(&f, Some(mrp)).await?;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sched_operation_schedule WHERE status = 'scheduled'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(count, 2);
    apply_schedule(&pool, id, true).await?;
    assert_eq!(
        assign_schedule(&pool, id, &AssignScope::All).await?,
        AssignSummary::default()
    );
    assert!(assignments(&pool).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn closed_orders_and_operations_and_unscheduled_steps_get_nothing(
    pool: PgPool,
) -> Result<()> {
    let (f, _) = fixture(&pool).await?;
    let a = order(&f, "A").await?;
    let b = order(&f, "B").await?;
    f.work_order("ejected", f.item("bad").await?, 1, 0, 2, 3)
        .await?;
    let id = apply(&f).await?;
    sqlx::query("UPDATE work_order SET status_id = (SELECT id FROM work_order_status WHERE code = 'closed') WHERE id = $1")
        .bind(a).execute(&pool).await?;
    sqlx::query("UPDATE work_order_operation SET status_id = (SELECT id FROM work_order_operation_status WHERE code = 'closed') WHERE work_order_id = $1")
        .bind(b).execute(&pool).await?;
    let summary = assign_schedule(&pool, id, &AssignScope::All).await?;
    assert_eq!(summary.operations, 0);
    assert!(assignments(&pool).await?.is_empty());
    Ok(())
}
