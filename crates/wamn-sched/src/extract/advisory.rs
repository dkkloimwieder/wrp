//! Firmed work and the selected run's unclaimed planned orders.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use sched_core::{OrderRef, SchedOrder};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{Clock, Extracted, Faults, InvalidDataMessage, Orders, operations::Routes};
use crate::{Error, convert::key};

#[derive(sqlx::FromRow)]
struct Advisory {
    order_type: String,
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    item_number: String,
    site_number: String,
    pool_number: String,
    release_date: Option<NaiveDate>,
    receipt_date: Option<NaiveDate>,
    earliest_start_at: Option<DateTime<Utc>>,
    due_at: Option<DateTime<Utc>>,
    quantity: Option<Decimal>,
    raw_release_date: String,
    raw_receipt_date: String,
    raw_quantity: String,
    occurrence: i64,
    bom_revision_id: Uuid,
}

pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    mrp_run_id: Uuid,
    routes: &Routes,
    orders: &mut Orders,
    data: &mut Extracted,
) -> Result<(), Error> {
    // Rank splits separately so fail_fast still decodes headers in the original order.
    let rows = sqlx::query_as::<_, Advisory>(
        "WITH advisory AS (
             SELECT 'firm_planned_order' AS order_type, id, item_id, site_location_id, demand_pool_id,
                    release_date, receipt_date, quantity, bom_revision_id,
                    (SELECT p.split_index FROM mrp_planned_order p
                     WHERE p.mrp_run_id = f.origin_run_id AND p.id = f.origin_planned_order_id) AS split_index
             FROM mrp_firm_planned_order f WHERE status = 'firmed' AND order_type = 'work'
             UNION ALL
             SELECT 'planned', id, item_id, site_location_id, demand_pool_id,
                    release_date, receipt_date, quantity, bom_revision_id, split_index
             FROM mrp_planned_order p
             WHERE mrp_run_id = $1 AND order_type = 'work'
               AND NOT EXISTS (SELECT 1 FROM mrp_firm_planned_order c
                               WHERE c.origin_run_id = p.mrp_run_id AND c.origin_planned_order_id = p.id)
         ), headers AS (
             SELECT order_type, id, item_id, site_location_id, demand_pool_id, bom_revision_id, split_index,
                    CASE WHEN $3 OR isfinite(release_date) THEN release_date END AS release_date,
                    CASE WHEN $3 OR isfinite(receipt_date) THEN receipt_date END AS receipt_date,
                    CASE WHEN $3 OR abs(quantity) < 'Infinity' THEN quantity END AS quantity,
                    release_date::text AS raw_release_date, receipt_date::text AS raw_receipt_date,
                    quantity::text AS raw_quantity
             FROM advisory
         )
         SELECT a.*, i.number AS item_number, l.number AS site_number, p.number AS pool_number,
                row_number() OVER (
                    PARTITION BY a.order_type, i.number || '/' || l.number || '/' || p.number,
                                 a.raw_release_date, a.raw_receipt_date, a.raw_quantity
                    ORDER BY a.split_index, a.id
                ) AS occurrence,
                a.release_date::timestamp AT TIME ZONE $2::text AS earliest_start_at,
                a.receipt_date::timestamp AT TIME ZONE $2::text AS due_at
         FROM headers a JOIN item i ON i.id = a.item_id
         JOIN location l ON l.id = a.site_location_id
         JOIN demand_pool p ON p.id = a.demand_pool_id ORDER BY a.order_type, a.id",
    )
    .bind(mrp_run_id)
    .bind(&data.planning_timezone)
    .bind(orders.fail_fast)
    .fetch_all(&mut *db)
    .await?;

    let revisions: Vec<_> = rows.iter().map(|r| r.bom_revision_id).collect();
    let steps = sqlx::query(
        "SELECT o.bom_revision_id, NULL::uuid AS work_operation_id, o.id AS bom_operation_id,
                o.number AS operation_number, o.line_number, o.work_center_id,
                c.number AS center_number, o.setup_time::text AS raw_setup, o.run_rate::text AS raw_rate,
                CASE WHEN o.setup_time < 0 THEN -1 ELSE ceil(o.setup_time) END AS setup_s,
                trunc(o.run_rate, 6) AS run_rate
         FROM bom_operation o JOIN bom_operation_status s ON s.id = o.status_id
         JOIN work_center c ON c.id = o.work_center_id
         WHERE s.code = 'active' AND o.bom_revision_id = ANY($1)
         ORDER BY o.bom_revision_id, o.line_number",
    )
    .bind(&revisions)
    .fetch_all(db)
    .await?;
    let mut by_revision = BTreeMap::new();
    for step in steps {
        let revision: Uuid = step.try_get("bom_revision_id")?;
        by_revision
            .entry(revision)
            .or_insert_with(Vec::new)
            .push(step);
    }
    for row in rows {
        let (order_ref, table) = if row.order_type == "firm_planned_order" {
            (
                OrderRef::FirmPlannedOrder(key(row.id)),
                "mrp_firm_planned_order",
            )
        } else {
            (OrderRef::PlannedOrder(key(row.id)), "mrp_planned_order")
        };
        let mut messages = Vec::new();
        let mut invalid = |column: &str, raw: String, value_type: &str| {
            messages.push(InvalidDataMessage {
                reason: format!("{table}.{column} is {raw}. It must be a finite {value_type}."),
                resource_id: None,
            });
            raw
        };
        let release_date = row
            .release_date
            .map(|d| d.to_string())
            .unwrap_or_else(|| invalid("release_date", row.raw_release_date, "date"));
        let receipt_date = row
            .receipt_date
            .map(|d| d.to_string())
            .unwrap_or_else(|| invalid("receipt_date", row.raw_receipt_date, "date"));
        let quantity_text = row
            .quantity
            .map(|q| q.normalize().to_string())
            .unwrap_or_else(|| invalid("quantity", row.raw_quantity, "quantity"));
        let mut durable_key = format!(
            "{}:{}/{}/{}/{release_date}/{receipt_date}/{quantity_text}",
            row.order_type, row.item_number, row.site_number, row.pool_number
        );
        if row.occurrence > 1 {
            durable_key = format!("{durable_key}#{}", row.occurrence);
        }
        let mut faults = Faults {
            fail_fast: orders.fail_fast,
            ..Faults::default()
        };
        let steps = by_revision
            .get(&row.bom_revision_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if !messages.is_empty() {
            if let Some(first) = steps.first() {
                faults.line_number = first.try_get("line_number")?;
            } else {
                for message in &messages {
                    data.warnings
                        .push(format!("{durable_key}: {}", message.reason));
                }
            }
            faults.messages.insert(faults.line_number, messages);
        }
        let quantity = row.quantity.unwrap_or_default();
        let mut operations = Vec::new();
        for step in steps {
            faults.line_number = step.try_get("line_number")?;
            operations.push(routes.operation(step, &durable_key, quantity, None, &mut faults)?);
        }
        let order = SchedOrder {
            order_ref,
            durable_key,
            site_location_id: key(row.site_location_id),
            item_id: key(row.item_id),
            quantity,
            priority: 0,
            earliest_start_at: row
                .earliest_start_at
                .map(|at| clock.to_sched(at))
                .transpose()?,
            due_at: row
                .due_at
                .map(|at| clock.to_sched(at))
                .transpose()?
                .unwrap_or(data.snapshot.config.horizon_end_at),
            operations,
        };
        orders.push(order, faults, data)?;
    }
    Ok(())
}
