//! Open steps with remaining work and no open execution.

use rust_decimal::Decimal;
use sched_core::{OrderRef, SchedOrder, SchedTime};
use sqlx::{PgConnection, Row, postgres::PgRow};
use uuid::Uuid;

use super::{Clock, Extracted, Faults, operations::Routes};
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
            let header = column == "due_at";
            let (source, raw) = if header {
                ("work_order.required_completion_at", "raw_due")
            } else {
                ("work_order_operation.planned_start_at", "raw_start")
            };
            let value: &str = row.try_get(raw)?;
            let reason =
                format!("{source} is {value}. It must be a timestamp in the supported range.");
            if header {
                faults.report_header(e.into(), reason)?;
            } else {
                faults.report(e.into(), reason)?;
            }
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

async fn open_steps(db: &mut PgConnection, clock: Clock) -> sqlx::Result<Vec<PgRow>> {
    // Subtract in base units. Divide only the balance in millionths so
    // even a tiny remainder rounds up without rounding each completion.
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
             WHERE ws.open AND os.open AND NOT EXISTS (
                 SELECT FROM production_execution_operation e
                 JOIN production_execution h ON h.id = e.production_execution_id
                 WHERE e.work_order_operation_id = o.id
                   AND h.ended_at IS NULL AND e.ended_at IS NULL AND e.started_at <= $1
             )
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
                    CASE WHEN a.quantity_type = 'completed' AND a.source IS NOT NULL
                              AND u.uom_type_id <> s.uom_type_id THEN u.code END AS bad_execution_unit,
                    CASE WHEN a.quantity_type <> 'completed' OR u.uom_type_id = s.uom_type_id
                         THEN a.qty * u.conversion_rate END AS qty
             FROM amounts a JOIN steps s USING (work_operation_id)
             JOIN unit_of_measure u ON u.id = coalesce(a.source, s.unit)
         ), progress AS (
             SELECT work_operation_id,
                    coalesce(array_agg(bad_execution_unit ORDER BY bad_execution_unit)
                        FILTER (WHERE bad_execution_unit IS NOT NULL), '{}') AS bad_execution_units,
                    greatest(0, max(qty) FILTER (WHERE quantity_type = 'target')
                        - greatest(max(qty) FILTER (WHERE quantity_type = 'built'),
                                   sum(qty) FILTER (WHERE quantity_type = 'completed'))) AS remaining
             FROM converted GROUP BY work_operation_id
         )
         SELECT s.*, p.bad_execution_units,
                ARRAY(
                    SELECT (l.number, l.quantity_per_unit::text) FROM work_order_operation_line l
                    JOIN work_order_operation_line_type t ON t.id = l.type_id
                    JOIN work_order_operation_line_status ls ON ls.id = l.status_id
                    WHERE l.work_order_operation_id = s.work_operation_id
                      AND t.code = 'input' AND ls.open
                      AND l.expected_quantity IS NULL AND l.quantity_per_unit > 0
                    ORDER BY l.line_number
                ) AS ratio_lines,
                (div(n, t.conversion_rate) + sign(mod(n, t.conversion_rate))) * 0.000001 AS remaining
         FROM steps s JOIN progress p USING (work_operation_id)
         JOIN unit_of_measure t ON t.id = s.unit
         CROSS JOIN LATERAL (SELECT p.remaining * 1000000 AS n) scaled
         ORDER BY s.work_order_id, s.line_number",
    )
    .bind(clock.snapshot_at)
    .fetch_all(db)
    .await
}

pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    routes: &Routes,
    fail_fast: bool,
    data: &mut Extracted,
) -> Result<(), Error> {
    let rows = open_steps(db, clock).await?;
    let mut current: Option<SchedOrder> = None;
    let mut faults = Faults::default();
    for row in rows {
        let id: Uuid = row.try_get("work_order_id")?;
        let number: &str = row.try_get("number")?;
        let op: &str = row.try_get("operation_number")?;
        let bad_execution_units: Vec<String> = row.try_get("bad_execution_units")?;
        let bad_order_unit: Option<&str> = row.try_get("bad_order_unit")?;
        let bad_op_unit: Option<&str> = row.try_get("bad_op_unit")?;
        let remaining = if bad_order_unit.is_some()
            || bad_op_unit.is_some()
            || !bad_execution_units.is_empty()
        {
            Decimal::ZERO
        } else {
            let remaining: Decimal = row.try_get("remaining").map_err(|_| error::quantity(op))?;
            if remaining.is_zero() {
                continue;
            }
            remaining
        };
        let order_ref = OrderRef::WorkOrder(key(id));
        if let Some(order) = current.take_if(|order| order.order_ref != order_ref) {
            data.push(order, std::mem::take(&mut faults))?;
        }
        faults.fail_fast = fail_fast;
        faults.line_number = row.try_get("line_number")?;
        for (line, ratio) in row.try_get::<Vec<(String, String)>, _>("ratio_lines")? {
            let reason = format!(
                "work_order_operation_line.expected_quantity is missing. \
                 A positive ratio requires an absolute quantity. \
                 On input {line}, work_order_operation_line.quantity_per_unit is {ratio}."
            );
            faults.report(error::invalid_requirements(number, op, &reason), reason)?;
        }
        for code in bad_execution_units {
            faults.report(
                error::wrong_uom(number, op),
                format!("production_execution_operation.uom_id is {code}. It must belong to the item's quantity family."),
            )?;
        }
        if current.is_none()
            && let Some(code) = bad_order_unit
        {
            faults.report_header(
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
        let order = match &mut current {
            Some(order) => order,
            None => {
                let due_at = timestamp(&row, clock, "due_at", &mut faults)?;
                current.insert(SchedOrder {
                    order_ref,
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
        let start = timestamp(&row, clock, "planned_start_at", &mut faults)?;
        let operation =
            routes.operation(&row, &order.durable_key, remaining, start, &mut faults)?;
        order.operations.push(operation);
    }
    if let Some(order) = current {
        data.push(order, faults)?;
    }
    Ok(())
}
