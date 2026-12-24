//! Firmed work and the selected run's unclaimed planned orders.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use sched_core::{
    OrderRef, SchedOrder,
    keys::{PlannedKey, number_duplicates, planned_key, quantity_text},
};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{
    Clock, ExtractOptions, Extracted, Faults,
    operations::{Routes, bom_steps},
};
use crate::{Error, convert::key, error};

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
    // Fail fast reports the first bad column, so keep this field after quantity.
    start_qty: Option<Decimal>,
    raw_release_date: String,
    raw_receipt_date: String,
    raw_quantity: String,
    raw_start_qty: String,
    /// Order of splits with equal keys.
    rank: i64,
    bom_revision_id: Uuid,
    bom_number: String,
}

impl Advisory {
    /// Business key without a number for splits. An invalid value keeps its raw text.
    fn durable_key(&self) -> String {
        let date = |date: Option<NaiveDate>, raw: &str| {
            date.map_or_else(|| raw.to_owned(), |date| date.to_string())
        };
        planned_key(&PlannedKey {
            firm: self.order_type == "firm_planned_order",
            item: &self.item_number,
            origin: None,
            site: &self.site_number,
            pool: &self.pool_number,
            release_date: &date(self.release_date, &self.raw_release_date),
            receipt_date: &date(self.receipt_date, &self.raw_receipt_date),
            quantity: &self
                .quantity
                .map_or_else(|| self.raw_quantity.clone(), quantity_text),
        })
    }
}

pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    mrp_run_id: Uuid,
    routes: &Routes,
    options: &ExtractOptions,
    data: &mut Extracted,
) -> Result<(), Error> {
    // Rank splits separately so fail_fast still decodes headers in the original order.
    // MRP assigns planned UUIDv7s in run-local order. Firming preserves both
    // origin IDs even when the original run is later removed.
    let rows = sqlx::query_as::<_, Advisory>(
        "WITH advisory AS (
             SELECT 'firm_planned_order' AS order_type, f.id, f.item_id, f.site_location_id, f.demand_pool_id,
                    f.release_date, f.receipt_date, f.quantity, f.start_qty, f.bom_revision_id,
                    f.origin_run_id, f.origin_planned_order_id, p.split_index,
                    p.past_due, p.release_date AS moved_to, p.required_release_date
             FROM mrp_firm_planned_order f
             LEFT JOIN mrp_planned_order p ON p.mrp_run_id = f.origin_run_id AND p.id = f.origin_planned_order_id
             WHERE f.status = 'firmed' AND f.order_type = 'work'
             UNION ALL
             SELECT 'planned', id, item_id, site_location_id, demand_pool_id,
                    release_date, receipt_date, quantity, start_qty, bom_revision_id, mrp_run_id, id, split_index,
                    past_due, release_date, required_release_date
             FROM mrp_planned_order p
             WHERE mrp_run_id = $1 AND order_type = 'work'
               AND NOT EXISTS (SELECT 1 FROM mrp_firm_planned_order c
                               WHERE c.origin_run_id = p.mrp_run_id AND c.origin_planned_order_id = p.id)
         ), headers AS (
             SELECT order_type, id, item_id, site_location_id, demand_pool_id, bom_revision_id, split_index,
                    origin_run_id, origin_planned_order_id,
                    -- MRP moves a past due order to a later date in each run. Its due
                    -- time stays, or an order that waits would lose its place each day.
                    CASE WHEN past_due AND isfinite(moved_to) AND isfinite(required_release_date)
                         THEN moved_to - required_release_date ELSE 0 END AS moved_days,
                    CASE WHEN $3 OR isfinite(release_date) THEN release_date END AS release_date,
                    CASE WHEN $3 OR isfinite(receipt_date) THEN receipt_date END AS receipt_date,
                    CASE WHEN $3 OR abs(quantity) < 'Infinity' THEN quantity END AS quantity,
                    CASE WHEN $3 OR abs(start_qty) < 'Infinity' THEN start_qty END AS start_qty,
                    release_date::text AS raw_release_date, receipt_date::text AS raw_receipt_date,
                    quantity::text AS raw_quantity, start_qty::text AS raw_start_qty
             FROM advisory
         )
         SELECT a.*, i.number AS item_number, l.number AS site_number, p.number AS pool_number,
                b.number AS bom_number,
                row_number() OVER (
                    ORDER BY a.split_index, origin.admission_seq, a.origin_run_id, a.origin_planned_order_id
                ) AS rank,
                (a.release_date - nullif($4::integer, -1))::timestamp AT TIME ZONE $2::text AS earliest_start_at,
                (a.receipt_date - a.moved_days)::timestamp AT TIME ZONE $2::text AS due_at
         FROM headers a JOIN item i ON i.id = a.item_id
         LEFT JOIN mrp_run origin ON origin.id = a.origin_run_id
         JOIN bom_revision r ON r.id = a.bom_revision_id
         JOIN bom b ON b.id = r.bom_id
         JOIN location l ON l.id = a.site_location_id
         JOIN demand_pool p ON p.id = a.demand_pool_id ORDER BY a.order_type, a.id",
    )
    .bind(mrp_run_id)
    .bind(&data.planning_timezone)
    .bind(options.fail_fast)
    .bind(options.max_days_early)
    .fetch_all(&mut *db)
    .await
    .map_err(|e| {
        if options.max_days_early > 0
            && e.as_database_error().and_then(|db| db.code()).as_deref() == Some("22008")
        {
            error::invalid_max_days_early("puts the start date outside the supported range.")
        } else {
            Error::from(e)
        }
    })?;

    let revisions: Vec<_> = rows.iter().map(|r| r.bom_revision_id).collect();
    let by_revision = bom_steps(db, &revisions).await?;
    let durable_keys = number_duplicates(rows.iter().map(|r| (r.rank, r.durable_key())));
    for (row, durable_key) in rows.into_iter().zip(durable_keys) {
        let (order_ref, table) = if row.order_type == "firm_planned_order" {
            (
                OrderRef::FirmPlannedOrder(key(row.id)),
                "mrp_firm_planned_order",
            )
        } else {
            (OrderRef::PlannedOrder(key(row.id)), "mrp_planned_order")
        };
        let mut messages = Vec::new();
        let mut invalid = |column: &str, raw: &str, value_type: &str| {
            messages.push(format!(
                "{table}.{column} is {raw}. It must be a finite {value_type}."
            ));
        };
        if row.release_date.is_none() {
            invalid("release_date", &row.raw_release_date, "date");
        }
        if row.receipt_date.is_none() {
            invalid("receipt_date", &row.raw_receipt_date, "date");
        }
        if row.quantity.is_none() {
            invalid("quantity", &row.raw_quantity, "quantity");
        }
        // A bad quantity already reports this order.
        if row.quantity.is_some() && row.start_qty.is_none() {
            invalid("start_qty", &row.raw_start_qty, "quantity");
        }
        let mut faults = Faults {
            fail_fast: options.fail_fast,
            header: messages,
            ..Faults::default()
        };
        let steps = by_revision
            .get(&row.bom_revision_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if steps.is_empty() {
            let reason = format!("BOM {} has no active operation.", row.bom_number);
            faults.report_header(error::missing_bom_operation(&durable_key, &reason), reason)?;
        }
        let quantity = row.quantity.unwrap_or_default();
        // Operations process every unit started, including the later scrap.
        let start_qty = row.start_qty.unwrap_or_default();
        let mut operations = Vec::new();
        for step in steps {
            faults.line_number = step.try_get("line_number")?;
            operations.push(routes.operation(step, &durable_key, start_qty, None, &mut faults)?);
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
        data.push(order, faults)?;
    }
    Ok(())
}
