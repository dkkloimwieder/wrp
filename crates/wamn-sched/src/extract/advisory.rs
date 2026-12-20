//! Firmed work and the selected run's unclaimed planned orders.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use sched_core::{OrderRef, SchedOrder};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{Clock, Extracted, Faults, Orders, operations::Routes};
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
    release_date: NaiveDate,
    receipt_date: NaiveDate,
    earliest_start_at: DateTime<Utc>,
    due_at: DateTime<Utc>,
    quantity: Decimal,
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
    let rows = sqlx::query_as::<_, Advisory>(
        "WITH advisory AS (
             SELECT 'firm_planned_order' AS order_type, id, item_id, site_location_id, demand_pool_id,
                    release_date, receipt_date, quantity, bom_revision_id
             FROM mrp_firm_planned_order WHERE status = 'firmed' AND order_type = 'work'
             UNION ALL
             SELECT 'planned', id, item_id, site_location_id, demand_pool_id,
                    release_date, receipt_date, quantity, bom_revision_id
             FROM mrp_planned_order p
             WHERE mrp_run_id = $1 AND order_type = 'work'
               AND NOT EXISTS (SELECT 1 FROM mrp_firm_planned_order c
                               WHERE c.origin_run_id = p.mrp_run_id AND c.origin_planned_order_id = p.id)
         )
         SELECT a.*, i.number AS item_number, l.number AS site_number, p.number AS pool_number,
                a.release_date::timestamp AT TIME ZONE $2::text AS earliest_start_at,
                a.receipt_date::timestamp AT TIME ZONE $2::text AS due_at
         FROM advisory a JOIN item i ON i.id = a.item_id
         JOIN location l ON l.id = a.site_location_id
         JOIN demand_pool p ON p.id = a.demand_pool_id ORDER BY a.order_type, a.id",
    )
    .bind(mrp_run_id)
    .bind(&data.planning_timezone)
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
    let mut counts = BTreeMap::new();
    for row in rows {
        let mut durable_key = format!(
            "{}:{}/{}/{}/{}/{}/{}",
            row.order_type,
            row.item_number,
            row.site_number,
            row.pool_number,
            row.release_date,
            row.receipt_date,
            row.quantity.normalize()
        );
        let count = counts.entry(durable_key.clone()).or_insert(0_u64);
        *count = count
            .checked_add(1)
            .ok_or_else(|| crate::error::quantity(&durable_key))?;
        if *count > 1 {
            durable_key = format!("{durable_key}#{count}");
        }
        let mut faults = Faults {
            fail_fast: orders.fail_fast,
            ..Faults::default()
        };
        let mut operations = Vec::new();
        if let Some(steps) = by_revision.get(&row.bom_revision_id) {
            for step in steps {
                faults.line_number = step.try_get("line_number")?;
                operations.push(routes.operation(
                    step,
                    &durable_key,
                    row.quantity,
                    None,
                    &mut faults,
                )?);
            }
        }
        let order = SchedOrder {
            order_ref: if row.order_type == "firm_planned_order" {
                OrderRef::FirmPlannedOrder(key(row.id))
            } else {
                OrderRef::PlannedOrder(key(row.id))
            },
            durable_key,
            site_location_id: key(row.site_location_id),
            item_id: key(row.item_id),
            quantity: row.quantity,
            priority: 0,
            earliest_start_at: Some(clock.to_sched(row.earliest_start_at)?),
            due_at: clock.to_sched(row.due_at)?,
            operations,
        };
        orders.push(order, faults, data)?;
    }
    Ok(())
}
