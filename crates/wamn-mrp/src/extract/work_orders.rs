//! Open work orders and their remaining material inputs (section 4.2, item 3).
//!
//! Use the job's own lines, including manual edits. An input is needed at
//! operation start, falling back to job start and finally the planning date.

use std::collections::BTreeSet;

use chrono::NaiveDate;
use mrp_core::{DemandOccurrence, DemandRef, EnabledSupply, SupplyKind};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Occurrences, key, node, working_days};
use crate::{Error, base_quantity, error};

#[derive(sqlx::FromRow)]
struct Input {
    order_number: String,
    operation_number: i32,
    line_number: i32,
    id: Uuid,
    work_order_id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    bom_operation_line_id: Option<Uuid>,
    uom_id: Option<Uuid>,
    need_date: NaiveDate,
    quantity: Option<Decimal>,
}

#[derive(sqlx::FromRow)]
struct Output {
    number: String,
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    remaining: Decimal,
    uom_id: Uuid,
    conversion_rate: Option<Decimal>,
    unstarted_conversion: bool,
    planned_start: Option<NaiveDate>,
    planned_end: Option<NaiveDate>,
    required_completion: Option<NaiveDate>,
}

pub(super) async fn load(
    db: &mut PgConnection,
    timezone: &str,
    out: &mut Occurrences<'_>,
) -> Result<(), Error> {
    let jobs_with_inputs = load_inputs(db, timezone, out).await?;
    let rows = sqlx::query_as::<_, Output>(
        "SELECT w.id, w.number, w.item_id, w.site_location_id, w.demand_pool_id, w.uom_id,
                greatest(0, w.quantity - w.built_quantity) AS remaining, u.conversion_rate,
                w.built_quantity = 0 AND EXISTS (
                    SELECT 1 FROM mrp_commitment c
                    WHERE c.converted_order_id = w.id AND c.order_type = 'work'
                ) AND NOT EXISTS (
                    SELECT 1 FROM work_order_operation o
                    JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
                    JOIN work_order_operation_line_type t ON t.id = l.type_id
                    WHERE o.work_order_id = w.id AND t.code = 'input' AND l.consumed_quantity > 0
                ) AS unstarted_conversion,
                (w.planned_start_at AT TIME ZONE $1::text)::date AS planned_start,
                (w.planned_end_at AT TIME ZONE $1::text)::date AS planned_end,
                (w.required_completion_at AT TIME ZONE $1::text)::date AS required_completion
         FROM work_order w
         JOIN work_order_status s ON s.id = w.status_id
         JOIN item i ON i.id = w.item_id
         LEFT JOIN unit_of_measure u ON u.id = w.uom_id AND u.uom_type_id = i.uom_type_id
         WHERE s.open ORDER BY w.id",
    )
    .bind(timezone)
    .fetch_all(db)
    .await?;

    for row in rows {
        // Core requires each input to name an existing supply. A job with
        // no output left can still have material to consume.
        if row.remaining.is_zero() && !jobs_with_inputs.contains(&row.id) {
            continue;
        }
        let rate = row
            .conversion_rate
            .ok_or_else(|| error::wrong_work_order_uom(&row.number, None, Some(row.uom_id)))?;
        let mut supply = out.receipt(
            SupplyKind::WorkOrder,
            row.id,
            format!("work:{}", row.number),
            node(row.item_id, row.site_location_id, row.demand_pool_id),
            base_quantity(row.remaining, rate)?,
            row.planned_end.or(row.required_completion),
        )?;
        supply.start_date = row.planned_start;
        if let Some((start, end)) = row.planned_start.zip(row.planned_end) {
            let calendar = out
                .calendars
                .site(&supply.node.site_location_id)
                .map_err(error::receipt_schedule)?;
            // Conversion alone earns no production time. Propagation already
            // moves the earliest attainable start to the snapshot day.
            let run_start = if row.unstarted_conversion {
                start
            } else {
                start.max(out.snapshot.as_of_date)
            };
            supply.remaining_run_days = Some(working_days(&calendar, run_start, end)?);
        }
        out.supplies.push(supply);
    }
    Ok(())
}

async fn load_inputs(
    db: &mut PgConnection,
    timezone: &str,
    out: &mut Occurrences<'_>,
) -> Result<BTreeSet<Uuid>, Error> {
    // Physical issues already include scrap. Subtract them from gross demand
    // in the line unit, then round only the final base-unit requirement.
    let rows = sqlx::query_as::<_, Input>(
        "WITH inputs AS (
             SELECT w.number AS order_number, o.line_number AS operation_number, l.line_number,
                    l.id, o.work_order_id, l.item_id, w.site_location_id,
                    l.demand_pool_id, l.bom_operation_line_id, l.uom_id,
                    coalesce((coalesce(o.planned_start_at, w.planned_start_at)
                              AT TIME ZONE $1::text)::date, $2::date) AS need_date,
                    greatest(0, l.expected_quantity * (1 + l.scrap_allowance_rate)
                                - l.consumed_quantity) AS remaining,
                    u.conversion_rate
             FROM work_order w
             JOIN work_order_status ws ON ws.id = w.status_id
             JOIN work_order_operation o ON o.work_order_id = w.id
             JOIN work_order_operation_status os ON os.id = o.status_id
             JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
             JOIN work_order_operation_line_status ls ON ls.id = l.status_id
             JOIN work_order_operation_line_type t ON t.id = l.type_id
             JOIN item i ON i.id = l.item_id
             LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
             WHERE ws.open AND os.open AND ls.open AND t.code = 'input'
         )
         SELECT i.*, round(i.remaining * i.conversion_rate, 6) AS quantity FROM inputs i
         WHERE i.remaining > 0
           AND (i.need_date <= $3 OR EXISTS (
               SELECT 1 FROM allocation_line l WHERE l.demand_work_order_operation_line_id = i.id
           ))
         ORDER BY i.id",
    )
    .bind(timezone)
    .bind(out.snapshot.as_of_date)
    .bind(out.snapshot.calc_horizon_date)
    .fetch_all(db)
    .await?;

    let mut jobs_with_inputs = BTreeSet::new();
    for row in rows {
        // Skipping an incompatible future input would free its reserved supply.
        let quantity = row.quantity.ok_or_else(|| {
            error::wrong_work_order_uom(
                &row.order_number,
                Some((row.operation_number, row.line_number)),
                row.uom_id,
            )
        })?;
        let in_horizon = row.need_date <= out.snapshot.calc_horizon_date;
        if !in_horizon && quantity <= Decimal::ZERO {
            continue;
        }
        if quantity.is_zero() {
            return Err(error::quantity());
        }
        if in_horizon {
            jobs_with_inputs.insert(row.work_order_id);
        }
        out.push_demand(DemandOccurrence {
            durable_key: format!(
                "work:{}/{:010}/{:010}",
                row.order_number, row.operation_number, row.line_number
            ),
            demand: DemandRef::WorkOrderOperationLine(key(row.id)),
            node: node(row.item_id, row.site_location_id, row.demand_pool_id),
            need_date: row.need_date,
            quantity,
            fulfilled_qty: Decimal::ZERO,
            priority: 0,
            enables_supply: Some(EnabledSupply::WorkOrder(key(row.work_order_id))),
            parent: None,
            bom_operation_line_id: row.bom_operation_line_id.map(key),
        });
    }
    Ok(jobs_with_inputs)
}
