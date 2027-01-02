//! Firmed work and the selected run's unclaimed planned orders.

use chrono::{DateTime, NaiveDate, Utc};
use mrp_core::{Calendar, CalendarDef, schedule};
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
    inputs: Vec<Decimal>,
    ids: Vec<Uuid>,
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

#[derive(sqlx::FromRow)]
struct Late {
    id: Uuid,
    receipt_date: NaiveDate,
    available_date: NaiveDate,
    first_need: NaiveDate,
    workday_mask: i16,
    exceptions: Vec<(NaiveDate, bool)>,
}

impl Late {
    fn due_date(self) -> Option<NaiveDate> {
        let calendar = CalendarDef {
            id: mrp_core::ExtKey(String::new()),
            workday_mask: u8::try_from(self.workday_mask).ok()?,
            exceptions: self.exceptions.into_iter().collect(),
        };
        schedule::stored_due_date(
            &Calendar::new(&calendar),
            self.receipt_date,
            self.available_date,
            Some(self.first_need),
        )
        .ok()
    }
}

/// Returns the orders that come too late for their first need, and their
/// [due dates](schedule::stored_due_date).
///
/// The query has the condition of that function, so it reads no order in time.
/// The receipt date is the due date of every other order. A deleted run left
/// the first need in its firm orders. The receipt date also stays if the site has no usable calendar.
async fn late_orders(
    db: &mut PgConnection,
    mrp_run_id: Uuid,
) -> sqlx::Result<(Vec<Uuid>, Vec<NaiveDate>)> {
    let rows = sqlx::query_as::<_, Late>(
        "WITH work AS (
             SELECT id, mrp_run_id, id AS origin, site_location_id, receipt_date, available_date,
                    NULL::date AS stored_need
             FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type = 'work'
             UNION ALL
             SELECT id, NULL::uuid, NULL::uuid, site_location_id,
                    receipt_date, available_date, coalesce(first_need_date,mrp_due_date)
             FROM mrp_firm_planned_order WHERE status = 'firmed' AND order_type = 'work'
         ), needs AS (
             SELECT w.id, min(r.need_date) AS first_need FROM work w
             JOIN mrp_supply s ON s.mrp_run_id = w.mrp_run_id AND s.planned_order_id = w.origin
             JOIN mrp_pegging g ON g.mrp_run_id = s.mrp_run_id AND g.supply_id = s.id
             JOIN mrp_requirement r ON r.mrp_run_id = g.mrp_run_id AND r.id = g.requirement_id
             GROUP BY w.id
         )
         SELECT w.id, w.receipt_date, w.available_date,
                coalesce(n.first_need, w.stored_need) AS first_need, cal.workday_mask,
                ARRAY(SELECT (e.exception_date, e.working_day) FROM calendar_exception e
                      WHERE e.calendar_id = cal.id) AS exceptions
         FROM work w LEFT JOIN needs n ON n.id = w.id
         JOIN location_calendar lc ON lc.site_location_id = w.site_location_id
         JOIN calendar cal ON cal.id = lc.calendar_id AND cal.active
         -- The header check reports other dates.
         WHERE isfinite(w.receipt_date) AND isfinite(w.available_date)
           AND coalesce(n.first_need, w.stored_need) < w.available_date",
    )
    .bind(mrp_run_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| Some((row.id, row.due_date()?)))
        .unzip())
}

pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    mrp_run_id: Uuid,
    routes: &Routes,
    options: &ExtractOptions,
    data: &mut Extracted,
) -> Result<(), Error> {
    let (late, due_dates) = late_orders(db, mrp_run_id).await?;
    // Rank splits separately so fail_fast still decodes headers in the original order.
    // MRP assigns planned UUIDv7s in run-local order. Firming preserves both
    // origin IDs even when the original run is later removed.
    let rows = sqlx::query_as::<_, Advisory>(concat!(
        "WITH advisory AS (
             SELECT 'firm_planned_order' AS order_type, f.id, f.item_id, f.site_location_id, f.demand_pool_id,
                    f.release_date, f.receipt_date, f.quantity, f.start_qty, f.bom_revision_id,
                    f.origin_run_id, f.origin_planned_order_id, f.origin_split_index AS split_index,f.origin_admission_seq AS admission_seq
             FROM mrp_firm_planned_order f
             WHERE f.status = 'firmed' AND f.order_type = 'work'
             UNION ALL
             SELECT 'planned', id, item_id, site_location_id, demand_pool_id,
                    release_date, receipt_date, quantity, start_qty, bom_revision_id, mrp_run_id, id, split_index,(SELECT admission_seq FROM mrp_run WHERE id=$1)
             FROM mrp_planned_order p
             WHERE mrp_run_id = $1 AND order_type = 'work'
               AND NOT EXISTS (SELECT 1 FROM mrp_firm_planned_order c
                               WHERE c.origin_run_id = p.mrp_run_id AND c.origin_planned_order_id = p.id)
         ), headers AS (
             SELECT coalesce(y.ids,'{}') AS ids,coalesce(y.inputs,'{}') AS inputs, order_type, id, item_id, site_location_id, demand_pool_id, bom_revision_id, split_index,
                    origin_run_id, origin_planned_order_id,admission_seq,
                    CASE WHEN $3 OR isfinite(release_date) THEN release_date END AS release_date,
                    CASE WHEN $3 OR isfinite(receipt_date) THEN receipt_date END AS receipt_date,
                    CASE WHEN $3 OR abs(quantity) < 'Infinity' THEN quantity END AS quantity,
                    CASE WHEN $3 OR abs(start_qty) < 'Infinity' THEN start_qty END AS start_qty,
                    release_date::text AS raw_release_date, receipt_date::text AS raw_receipt_date,
                    quantity::text AS raw_quantity, start_qty::text AS raw_start_qty
             FROM advisory a LEFT JOIN LATERAL (
                 SELECT array_agg(bom_operation_id ORDER BY position) AS ids,
                        array_agg(input_pct ORDER BY position) AS inputs
                 FROM (
                     SELECT position,bom_operation_id,input_pct FROM mrp_firm_operation
                     WHERE a.order_type='firm_planned_order' AND firm_planned_order_id=a.id
                     UNION ALL
                     SELECT position,bom_operation_id,input_pct FROM mrp_run_operation
                     WHERE a.order_type='planned' AND mrp_run_id=$1 AND bom_revision_id=a.bom_revision_id
                 ) steps
             ) y ON true
         )
         SELECT a.*, i.number AS item_number, l.number AS site_number, p.number AS pool_number,
                b.number AS bom_number,
                row_number() OVER (
                    ORDER BY a.split_index, a.admission_seq, a.origin_run_id, a.origin_planned_order_id
                ) AS rank,
                ", wamn_mrp::day_start_sql!("a.release_date - nullif($4::integer, -1)", "$2"), " AS earliest_start_at,
                ", wamn_mrp::day_start_sql!("coalesce(due.due_date, a.receipt_date)", "$2"), " AS due_at
         FROM headers a JOIN item i ON i.id = a.item_id
         LEFT JOIN unnest($5::uuid[], $6::date[]) due(id, due_date) ON due.id = a.id
         JOIN bom_revision r ON r.id = a.bom_revision_id
         JOIN bom b ON b.id = r.bom_id
         JOIN location l ON l.id = a.site_location_id
         JOIN demand_pool p ON p.id = a.demand_pool_id ORDER BY a.order_type, a.id"),
    )
    .bind(mrp_run_id)
    .bind(&data.planning_timezone)
    .bind(options.fail_fast)
    .bind(options.max_days_early)
    .bind(late)
    .bind(due_dates)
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
        for (index, step) in steps.iter().enumerate() {
            let id: Uuid = step.try_get("bom_operation_id")?;
            if !row.ids.is_empty()
                && (row.ids.len() != steps.len() || row.ids.get(index) != Some(&id))
            {
                let reason = format!("BOM {} route changed after planning.", row.bom_number);
                faults
                    .report_header(error::missing_bom_operation(&durable_key, &reason), reason)?;
                break;
            }
            let start_qty = mrp_core::qty::at_operation(
                start_qty,
                row.inputs
                    .get(index)
                    .copied()
                    .unwrap_or(Decimal::ONE_HUNDRED),
            );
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
            // An order without a date never reaches the engine.
            without_due_time: false,
            operations,
        };
        data.push(order, faults)?;
    }
    Ok(())
}
