//! Open work and the baselines checked by apply_schedule.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use sched_core::{OrderRef, SchedOrder};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{Clock, Extracted, Orders, WorkOrderInput, operations::Routes};
use crate::{Error, convert::key, error};

pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    routes: &Routes,
    orders: &mut Orders,
    data: &mut Extracted,
) -> Result<(), Error> {
    // Convert targets, builds and completions alike. Divide in millionths
    // with an exact remainder so a tiny fraction always rounds up.
    let rows = sqlx::query(
        "WITH steps AS (
             SELECT w.id AS work_order_id, w.number, w.item_id, w.site_location_id, w.quantity,
                    coalesce(w.required_completion_at, w.planned_end_at) AS due_at,
                    w.built_quantity, w.uom_id AS order_unit, i.uom_type_id,
                    o.id AS work_operation_id, o.number AS operation_number, o.line_number,
                    o.work_center_id, c.number AS center_number, o.bom_operation_id,
                    CASE WHEN o.setup_time < 0 THEN -1 ELSE ceil(o.setup_time) END AS setup_s,
                    trunc(o.run_rate, 6) AS run_rate, o.planned_start_at,
                    o.quantity AS target, coalesce(o.uom_id, w.uom_id) AS unit
             FROM work_order w
             JOIN work_order_status ws ON ws.id = w.status_id
             JOIN item i ON i.id = w.item_id
             JOIN work_order_operation o ON o.work_order_id = w.id
             JOIN work_order_operation_status os ON os.id = o.status_id
             JOIN work_center c ON c.id = o.work_center_id
             WHERE ws.open AND os.open
         ), amounts AS (
             SELECT s.work_operation_id, a.quantity_type, a.qty, a.source
             FROM steps s CROSS JOIN LATERAL (VALUES
                 ('target', coalesce(s.target, s.quantity),
                  CASE WHEN s.target IS NULL THEN s.order_unit ELSE s.unit END),
                 ('built', s.built_quantity, s.order_unit)
             ) AS a(quantity_type, qty, source)
             UNION ALL
             SELECT s.work_operation_id, 'completed', e.completed_quantity, coalesce(e.uom_id, s.unit)
             FROM steps s JOIN production_execution_operation e
               ON e.work_order_operation_id = s.work_operation_id
         ), converted AS (
             SELECT a.work_operation_id, a.quantity_type,
                    u.uom_type_id = s.uom_type_id AND t.uom_type_id = s.uom_type_id AS valid,
                    CASE WHEN a.source = s.unit THEN a.qty
                         ELSE (div(n, t.conversion_rate) + sign(mod(n, t.conversion_rate)))
                              * 0.000001 END AS qty
             FROM amounts a JOIN steps s USING (work_operation_id)
             JOIN unit_of_measure u ON u.id = a.source
             JOIN unit_of_measure t ON t.id = s.unit
             CROSS JOIN LATERAL (SELECT a.qty * u.conversion_rate * 1000000 AS n) scaled
         ), progress AS (
             SELECT work_operation_id, bool_and(valid) AS valid,
                    greatest(0, max(qty) FILTER (WHERE quantity_type = 'target')
                        - greatest(max(qty) FILTER (WHERE quantity_type = 'built'),
                                   sum(qty) FILTER (WHERE quantity_type = 'completed'))) AS remaining
             FROM converted GROUP BY work_operation_id
         )
         SELECT s.*, p.valid, p.remaining FROM steps s JOIN progress p USING (work_operation_id)
         ORDER BY s.work_order_id, s.line_number",
    ).fetch_all(&mut *db).await?;

    let mut jobs = BTreeMap::new();
    for row in rows {
        let id: Uuid = row.try_get("work_order_id")?;
        let step: Uuid = row.try_get("work_operation_id")?;
        let number: &str = row.try_get("number")?;
        let op: &str = row.try_get("operation_number")?;
        if !row.try_get::<bool, _>("valid")? {
            return Err(error::wrong_uom(number, op));
        }
        let remaining: Decimal = row.try_get("remaining").map_err(|_| error::quantity(op))?;
        if remaining.is_zero() && !orders.running.contains_key(&step) {
            continue;
        }
        let order = match jobs.entry(id) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let due_at: Option<_> = row.try_get("due_at")?;
                entry.insert(SchedOrder {
                    order_ref: OrderRef::WorkOrder(key(id)),
                    durable_key: format!("work:{number}"),
                    site_location_id: key(row.try_get("site_location_id")?),
                    item_id: key(row.try_get("item_id")?),
                    quantity: row.try_get("quantity")?,
                    priority: 0,
                    earliest_start_at: None,
                    due_at: due_at
                        .map(|at| clock.to_sched(at))
                        .transpose()?
                        .unwrap_or(data.snapshot.config.horizon_end_at),
                    operations: Vec::new(),
                })
            }
        };
        let start: Option<_> = row.try_get("planned_start_at")?;
        order.operations.push(routes.operation(
            &row,
            &order.durable_key,
            remaining,
            start.map(|at| clock.to_sched(at)).transpose()?,
        )?);
    }
    let ids: Vec<_> = jobs.keys().copied().collect();
    data.work_order_inputs = inputs(db, &ids).await?;
    orders.rows.extend(jobs.into_values());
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
