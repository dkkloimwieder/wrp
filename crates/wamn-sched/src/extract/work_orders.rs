//! Open work and the baselines checked by apply_schedule.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use sched_core::{OrderRef, SchedOrder, SchedTime};
use sqlx::{PgConnection, Row, postgres::PgRow};
use uuid::Uuid;

use super::{Clock, Extracted, Faults, Orders, WorkOrderInput, operations::Routes};
use crate::{Error, convert::key, error};

fn timestamp(
    row: &PgRow,
    clock: Clock,
    column: &str,
    faults: &mut Faults,
) -> Result<Option<SchedTime>, Error> {
    match row.try_get::<Option<_>, _>(column) {
        Ok(value) => value.map(|at| clock.to_sched(at)).transpose(),
        Err(e @ sqlx::Error::ColumnDecode { .. }) => {
            let (source, raw) = if column == "due_at" {
                ("work_order.required_completion_at", "raw_due")
            } else {
                ("work_order_operation.planned_start_at", "raw_start")
            };
            let value: &str = row.try_get(raw)?;
            faults.report(
                e.into(),
                format!("{source} is {value}. It must be a timestamp in the supported range."),
            )?;
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

pub(crate) async fn open_steps(
    db: &mut PgConnection,
    operations: Option<&[Uuid]>,
) -> sqlx::Result<Vec<PgRow>> {
    // Convert targets, builds and completions alike. Divide in millionths
    // with an exact remainder so a tiny fraction always rounds up.
    sqlx::query(
        "WITH steps AS (
             SELECT w.id AS work_order_id, w.number, w.item_id, w.site_location_id, w.quantity,
                    w.required_completion_at AS due_at, w.required_completion_at::text AS raw_due,
                    CASE WHEN wu.uom_type_id <> i.uom_type_id THEN wu.code END AS bad_order_unit,
                    CASE WHEN ou.uom_type_id <> i.uom_type_id THEN ou.code END AS bad_op_unit,
                    w.built_quantity, w.uom_id AS order_unit, i.uom_type_id,
                    o.id AS work_operation_id, o.number AS operation_number, o.line_number,
                    o.work_center_id, c.number AS center_number, o.bom_operation_id,
                    o.setup_time::text AS raw_setup, o.run_rate::text AS raw_rate,
                    o.planned_start_at::text AS raw_start,
                    CASE WHEN o.setup_time < 0 THEN -1 ELSE ceil(o.setup_time) END AS setup_s,
                    trunc(o.run_rate, 6) AS run_rate, o.planned_start_at,
                    o.quantity AS target, coalesce(o.uom_id, w.uom_id) AS unit
             FROM work_order w
             JOIN work_order_status ws ON ws.id = w.status_id
             JOIN item i ON i.id = w.item_id
             JOIN work_order_operation o ON o.work_order_id = w.id
             JOIN work_order_operation_status os ON os.id = o.status_id
             JOIN unit_of_measure wu ON wu.id = w.uom_id
             LEFT JOIN unit_of_measure ou ON ou.id = o.uom_id
             JOIN work_center c ON c.id = o.work_center_id
             WHERE ws.open AND os.open AND ($1::uuid[] IS NULL OR o.id = ANY($1))
         ), amounts AS (
             SELECT s.work_operation_id, a.quantity_type, a.qty, a.source
             FROM steps s CROSS JOIN LATERAL (VALUES
                 ('target', coalesce(s.target, s.quantity),
                  CASE WHEN s.target IS NULL THEN s.order_unit ELSE s.unit END),
                 ('built', s.built_quantity, s.order_unit)
             ) AS a(quantity_type, qty, source)
             UNION ALL
             SELECT s.work_operation_id, 'completed', e.completed_quantity, e.uom_id
             FROM steps s JOIN production_execution_operation e
               ON e.work_order_operation_id = s.work_operation_id
         ), converted AS (
             SELECT a.work_operation_id, a.quantity_type,
                    a.quantity_type <> 'completed' OR a.source IS NULL
                        OR u.uom_type_id = s.uom_type_id AS valid_execution,
                    CASE WHEN a.source IS NULL OR a.source = s.unit THEN a.qty
                         ELSE (div(n, t.conversion_rate) + sign(mod(n, t.conversion_rate)))
                              * 0.000001 END AS qty
             FROM amounts a JOIN steps s USING (work_operation_id)
             JOIN unit_of_measure u ON u.id = coalesce(a.source, s.unit)
             JOIN unit_of_measure t ON t.id = s.unit
             CROSS JOIN LATERAL (SELECT a.qty * u.conversion_rate * 1000000 AS n) scaled
         ), progress AS (
             SELECT work_operation_id, bool_and(valid_execution) AS valid_execution,
                    greatest(0, max(qty) FILTER (WHERE quantity_type = 'target')
                        - greatest(max(qty) FILTER (WHERE quantity_type = 'built'),
                                   sum(qty) FILTER (WHERE quantity_type = 'completed'))) AS remaining
             FROM converted GROUP BY work_operation_id
         )
         SELECT s.*, p.valid_execution, p.remaining FROM steps s JOIN progress p USING (work_operation_id)
         ORDER BY s.work_order_id, s.line_number",
    )
    .bind(operations)
    .fetch_all(db)
    .await
}

pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    routes: &Routes,
    orders: &mut Orders,
    data: &mut Extracted,
) -> Result<(), Error> {
    let rows = open_steps(db, None).await?;
    let mut jobs = BTreeMap::new();
    for row in rows {
        let id: Uuid = row.try_get("work_order_id")?;
        let step: Uuid = row.try_get("work_operation_id")?;
        let number: &str = row.try_get("number")?;
        let op: &str = row.try_get("operation_number")?;
        if !row.try_get::<bool, _>("valid_execution")? {
            return Err(error::wrong_uom(number, op));
        }
        let running = orders.running.contains_key(&step);
        let bad_order_unit: Option<&str> = row.try_get("bad_order_unit")?;
        let bad_op_unit: Option<&str> = row.try_get("bad_op_unit")?;
        let remaining = if bad_order_unit.is_some() || bad_op_unit.is_some() {
            Decimal::ZERO
        } else {
            let remaining: Decimal = row.try_get("remaining").map_err(|_| error::quantity(op))?;
            if remaining.is_zero() && !running {
                continue;
            }
            remaining
        };
        let line_number = row.try_get("line_number")?;
        let (order, faults) = jobs.entry(id).or_insert_with(|| {
            (
                None,
                Faults {
                    fail_fast: orders.fail_fast,
                    ..Faults::default()
                },
            )
        });
        faults.line_number = line_number;
        if order.is_none()
            && let Some(code) = bad_order_unit
        {
            faults.report(
                error::wrong_uom(number, op),
                format!(
                    "work_order.uom_id is {code}. It must belong to the item's quantity family."
                ),
            )?;
        }
        if let Some(code) = bad_op_unit {
            faults.report(
                error::wrong_uom(number, op),
                format!("work_order_operation.uom_id is {code}. It must belong to the item's quantity family."),
            )?;
        }
        let order = match order {
            Some(order) => order,
            None => {
                let due_at = timestamp(&row, clock, "due_at", faults)?;
                order.insert(SchedOrder {
                    order_ref: OrderRef::WorkOrder(key(id)),
                    durable_key: format!("work:{number}"),
                    site_location_id: key(row.try_get("site_location_id")?),
                    item_id: key(row.try_get("item_id")?),
                    quantity: row.try_get("quantity")?,
                    priority: 0,
                    earliest_start_at: None,
                    due_at: due_at.unwrap_or(data.snapshot.config.horizon_end_at),
                    operations: Vec::new(),
                })
            }
        };
        let start = timestamp(&row, clock, "planned_start_at", faults)?;
        let operation = routes.operation(&row, &order.durable_key, remaining, start, faults)?;
        if running && !operation.requirements.iter().any(|r| r.is_primary) {
            let table = routes.requirement_table(step);
            let lines = operation
                .requirements
                .iter()
                .map(|r| format!("line {}", r.line_number))
                .collect::<Vec<_>>()
                .join(", ");
            faults.report(
                error::unknown("primary requirement for operation", op),
                format!("{table}.is_primary is false. A running operation needs a primary requirement among {lines}."),
            )?;
        }
        order.operations.push(operation);
    }
    let ids: Vec<_> = jobs.keys().copied().collect();
    data.work_order_inputs = inputs(db, &ids).await?;
    for (order, faults) in jobs.into_values() {
        if let Some(order) = order {
            orders.push(order, faults, data)?;
        }
    }
    Ok(())
}

/// Read all operation inputs for the selected orders, including closed steps.
/// Planned dates are outputs of apply_schedule and do not count as drift.
pub(crate) async fn inputs(
    db: &mut PgConnection,
    ids: &[Uuid],
) -> Result<Vec<WorkOrderInput>, Error> {
    let rows = sqlx::query(
        "WITH operations AS (
             SELECT work_order_id,
                    md5(jsonb_agg(jsonb_build_array(id, line_number, status_id, work_center_id,
                        quantity, uom_id, setup_time, run_rate, bom_operation_id)
                        ORDER BY line_number, id)::text) AS ops_hash
             FROM work_order_operation WHERE work_order_id = ANY($1) GROUP BY work_order_id
         ), executions AS (
             SELECT o.work_order_id, count(*) AS exec_count
             FROM work_order_operation o JOIN production_execution_operation e
               ON e.work_order_operation_id = o.id
             WHERE o.work_order_id = ANY($1) GROUP BY o.work_order_id
         )
         SELECT w.id, w.number, w.status_id, w.quantity, w.built_quantity,
                coalesce(o.ops_hash, md5('[]')) AS ops_hash, coalesce(e.exec_count, 0) AS exec_count
         FROM work_order w
         LEFT JOIN operations o ON o.work_order_id = w.id
         LEFT JOIN executions e ON e.work_order_id = w.id
         WHERE w.id = ANY($1) ORDER BY w.id",
    )
    .bind(ids)
    .fetch_all(db)
    .await?;
    let mut inputs = Vec::with_capacity(rows.len());
    for row in rows {
        let count: i64 = row.try_get("exec_count")?;
        let number: &str = row.try_get("number")?;
        inputs.push(WorkOrderInput {
            work_order_id: row.try_get("id")?,
            status_id: row.try_get("status_id")?,
            quantity: row.try_get("quantity")?,
            built_quantity: row.try_get("built_quantity")?,
            ops_hash: row.try_get("ops_hash")?,
            exec_count: i32::try_from(count).map_err(|_| error::quantity(number))?,
        });
    }
    Ok(inputs)
}
