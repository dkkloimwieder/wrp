//! Create production assignments from an applied schedule.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::{Error, error, extract::work_orders};

/// Work orders to assign from the applied run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignScope {
    /// All work orders in the run.
    All,
    /// Only the listed work orders.
    WorkOrders(Vec<Uuid>),
}

/// Rows created and operations skipped by one assignment call.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AssignSummary {
    /// New production assignments.
    pub assignments: u64,
    /// Operations added to new or existing assignments.
    pub operations: u64,
    /// Unassigned scheduled or locked operations skipped after closure, reassignment, date changes, or zero remaining quantity.
    pub skipped_operations: u64,
}

/// Assigns eligible operations from the currently applied schedule.
///
/// # Errors
///
/// Rejects other runs and work orders outside the run, and propagates database errors.
pub async fn assign_schedule(
    pool: &PgPool,
    sched_run_id: Uuid,
    scope: &AssignScope,
) -> Result<AssignSummary, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let orders = lock_orders(&mut tx, sched_run_id, scope).await?;
    let candidates: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT op.id, (op.work_order_id = o.work_order_id
                    AND op.planned_start_at = s.scheduled_start_at
                    AND op.planned_end_at = s.scheduled_end_at) IS TRUE
         FROM sched_operation_schedule s
         JOIN sched_order o ON o.sched_run_id = s.sched_run_id AND o.id = s.sched_order_id
         JOIN work_order_operation op ON op.id = s.work_order_operation_id
         WHERE s.sched_run_id = $1 AND o.work_order_id = ANY($2)
           AND s.status IN ('scheduled', 'locked')
           AND NOT EXISTS (SELECT FROM sched_assignment_record r
                           WHERE r.sched_run_id = s.sched_run_id AND r.work_order_operation_id = op.id)
         ORDER BY op.id FOR UPDATE OF op",
    )
    .bind(sched_run_id)
    .bind(&orders)
    .fetch_all(&mut *tx)
    .await?;
    let mut summary = AssignSummary::default();
    let mut matching = Vec::new();
    for (id, matches) in candidates {
        summary.skipped_operations += 1;
        if matches {
            matching.push(id);
        }
    }
    let steps = work_orders::open_steps(&mut tx, Some(&matching)).await?;
    if steps.is_empty() {
        tx.commit().await?;
        return Ok(summary);
    }

    let mut headers = lock_assignments(&mut tx, sched_run_id, &orders).await?;
    let mut operations = Vec::new();
    let mut assignments = Vec::new();
    let mut quantities = Vec::new();
    let mut units = Vec::new();
    for step in steps {
        if !step.try_get::<bool, _>("valid_execution")?
            || step.try_get::<Option<&str>, _>("bad_order_unit")?.is_some()
            || step.try_get::<Option<&str>, _>("bad_op_unit")?.is_some()
        {
            return Err(error::wrong_uom(
                step.try_get("number")?,
                step.try_get("operation_number")?,
            ));
        }
        let remaining: Decimal = step.try_get("remaining")?;
        if remaining.is_zero() {
            continue;
        }
        let order = step.try_get("work_order_id")?;
        let header = headers.entry(order).or_insert_with(|| {
            summary.assignments += 1;
            Uuid::now_v7()
        });
        operations.push(step.try_get::<Uuid, _>("work_operation_id")?);
        assignments.push(*header);
        quantities.push(remaining);
        units.push(step.try_get::<Uuid, _>("unit")?);
    }
    summary.operations = write_assignments(
        &mut tx,
        sched_run_id,
        &operations,
        &assignments,
        &quantities,
        &units,
    )
    .await?;
    summary.skipped_operations -= summary.operations;
    tx.commit().await?;
    Ok(summary)
}

async fn lock_orders(
    db: &mut PgConnection,
    run: Uuid,
    scope: &AssignScope,
) -> Result<Vec<Uuid>, Error> {
    let applied: Option<Uuid> = sqlx::query_scalar(
        "SELECT applied_run_id FROM sched_planning_control WHERE singleton_key FOR UPDATE",
    )
    .fetch_one(&mut *db)
    .await?;
    if applied != Some(run) {
        let status = sqlx::query_scalar("SELECT status FROM sched_run WHERE id = $1")
            .bind(run)
            .fetch_optional(&mut *db)
            .await?
            .ok_or_else(|| error::unknown_run(run))?;
        return Err(error::wrong_run_status(run, status, "applied"));
    }
    let requested = match scope {
        AssignScope::All => None,
        AssignScope::WorkOrders(ids) => Some(ids),
    };
    let orders: Vec<Uuid> = sqlx::query_scalar(
        "SELECT w.id FROM work_order w JOIN sched_order o ON o.work_order_id = w.id
         WHERE o.sched_run_id = $1 AND ($2::uuid[] IS NULL OR w.id = ANY($2))
         ORDER BY w.id FOR UPDATE OF w",
    )
    .bind(run)
    .bind(requested)
    .fetch_all(db)
    .await?;
    if let Some(ids) = requested {
        for id in ids {
            if orders.binary_search(id).is_err() {
                return Err(error::unknown("work order in scheduling run", id));
            }
        }
    }
    Ok(orders)
}

async fn lock_assignments(
    db: &mut PgConnection,
    run: Uuid,
    orders: &[Uuid],
) -> Result<BTreeMap<Uuid, Uuid>, Error> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT o.work_order_id, a.id FROM production_assignment a
         JOIN sched_assignment_record r ON r.production_assignment_id = a.id
         JOIN sched_operation_schedule s ON s.sched_run_id = r.sched_run_id
             AND s.work_order_operation_id = r.work_order_operation_id
         JOIN sched_order o ON o.sched_run_id = s.sched_run_id AND o.id = s.sched_order_id
         WHERE r.sched_run_id = $1 AND o.work_order_id = ANY($2)
         ORDER BY a.id FOR UPDATE OF a",
    )
    .bind(run)
    .bind(orders)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

async fn write_assignments(
    db: &mut PgConnection,
    run: Uuid,
    operations: &[Uuid],
    assignments: &[Uuid],
    quantities: &[Decimal],
    units: &[Uuid],
) -> Result<u64, Error> {
    sqlx::query(
        "INSERT INTO production_assignment
             (id, number, site_location_id, planned_start_at, planned_end_at)
         SELECT a.id, 'PA-' || a.id, w.site_location_id, min(op.planned_start_at), max(op.planned_end_at)
         FROM unnest($1::uuid[], $2::uuid[]) a(id, operation_id)
         JOIN work_order_operation op ON op.id = a.operation_id
         JOIN work_order w ON w.id = op.work_order_id
         GROUP BY a.id, w.site_location_id ORDER BY a.id
         ON CONFLICT (id) DO UPDATE SET
             planned_start_at = least(production_assignment.planned_start_at, excluded.planned_start_at),
             planned_end_at = greatest(production_assignment.planned_end_at, excluded.planned_end_at)",
    )
    .bind(assignments)
    .bind(operations)
    .execute(&mut *db)
    .await?;

    // Finite schedules support only the primary requirement, possibly over many segments.
    Ok(sqlx::query(
        "WITH booked AS (
             SELECT DISTINCT s.work_order_operation_id, r.employee_id, r.equipment_id,
                    coalesce(r.work_center_id, e.work_center_id) AS work_center_id
             FROM sched_operation_schedule s
             JOIN sched_resource_booking b ON b.sched_run_id = s.sched_run_id
                 AND b.operation_schedule_id = s.id
             JOIN sched_resource r ON r.id = b.resource_id
             LEFT JOIN equipment e ON e.id = r.equipment_id
             WHERE s.sched_run_id = $1 AND s.work_order_operation_id = ANY($2)
         ), added AS (
             INSERT INTO production_assignment_operation
                 (production_assignment_id, line_number, number, work_order_operation_id,
                  quantity, uom_id, work_center_id, planned_start_at, planned_end_at)
             SELECT a.id, s.line_number, a.number || '-' || s.line_number, op.id,
                    x.qty, x.unit, coalesce(b.work_center_id, op.work_center_id),
                    s.scheduled_start_at, s.scheduled_end_at
             FROM unnest($2::uuid[], $3::uuid[], $4::numeric[], $5::uuid[]) x(operation_id, assignment_id, qty, unit)
             JOIN work_order_operation op ON op.id = x.operation_id
             JOIN production_assignment a ON a.id = x.assignment_id
             JOIN sched_operation_schedule s ON s.sched_run_id = $1 AND s.work_order_operation_id = op.id
             LEFT JOIN booked b ON b.work_order_operation_id = op.id
             ORDER BY a.id, s.line_number
             RETURNING id, production_assignment_id, work_order_operation_id
         ), employees AS (
             INSERT INTO production_assignment_operation_employee
                 (production_assignment_operation_id, employee_id)
             SELECT a.id, b.employee_id FROM added a JOIN booked b USING (work_order_operation_id)
             WHERE b.employee_id IS NOT NULL
         ), machines AS (
             INSERT INTO production_assignment_operation_equipment
                 (production_assignment_operation_id, equipment_id)
             SELECT a.id, b.equipment_id FROM added a JOIN booked b USING (work_order_operation_id)
             WHERE b.equipment_id IS NOT NULL
         )
         INSERT INTO sched_assignment_record
             (sched_run_id, work_order_operation_id, production_assignment_id, production_assignment_operation_id)
         SELECT $1, work_order_operation_id, production_assignment_id, id FROM added",
    )
    .bind(run)
    .bind(operations)
    .bind(assignments)
    .bind(quantities)
    .bind(units)
    .execute(db)
    .await?
    .rows_affected())
}
