//! Transfers of an MRP run that await dispatch.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sched_core::{
    ExtKey, MaterialStatus, SchedTime, SchedTransfer, TransferRef,
    keys::{PlannedKey, number_duplicates, planned_key},
};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Clock, EjectedTransfer, Extracted};
use crate::{Error, convert::key, error};

/// One transfer with its raw values for messages about faults.
#[derive(sqlx::FromRow)]
struct Row {
    transfer_type: String,
    id: Uuid,
    item_id: Uuid,
    src_site_location_id: Uuid,
    dst_site_location_id: Uuid,
    item_number: String,
    src_number: String,
    dst_number: String,
    pool_number: String,
    line: Option<String>,
    dispatch_at: Option<DateTime<Utc>>,
    delivery_at: Option<DateTime<Utc>>,
    raw_dispatch: Option<String>,
    raw_delivery: Option<String>,
    transit_days: Option<i32>,
    quantity: Option<Decimal>,
    raw_quantity: Option<String>,
    bad_unit: Option<String>,
    /// Order of splits with equal keys, unused for a transfer order line.
    rank: i64,
}

/// Selects the transfers of the run and the balance to dispatch of each open line.
///
/// Match the transit days of MRP, which come from two dates of an order or from
/// the only transfer source of the route on the date of the MRP run. In a scoped
/// run, goods from a site of another subsidiary are external supply.
async fn rows(
    db: &mut PgConnection,
    mrp_run_id: Uuid,
    timezone: &str,
) -> Result<Vec<Row>, sqlx::Error> {
    sqlx::query_as(concat!(
        "WITH run AS (
             SELECT subsidiary_id, ", wamn_mrp::planning_date_sql!("snapshot_at", "$2::text"), " AS today
             FROM mrp_run WHERE id = $1
         ), advisory AS (
             SELECT 'firm_planned_transfer' AS transfer_type, id, item_id, src_site_location_id,
                    site_location_id AS dst_site_location_id, demand_pool_id, release_date, receipt_date,
                    quantity, origin_run_id, origin_planned_order_id,
                    (SELECT p.split_index FROM mrp_planned_order p
                     WHERE p.mrp_run_id = f.origin_run_id AND p.id = f.origin_planned_order_id) AS split_index
             FROM mrp_firm_planned_order f WHERE status = 'firmed' AND order_type = 'transfer'
             UNION ALL
             SELECT 'planned_transfer', id, item_id, src_site_location_id, site_location_id, demand_pool_id,
                    release_date, receipt_date, quantity, mrp_run_id, id, split_index
             FROM mrp_planned_order p
             WHERE mrp_run_id = $1 AND order_type = 'transfer'
               AND NOT EXISTS (SELECT 1 FROM mrp_firm_planned_order c
                               WHERE c.origin_run_id = p.mrp_run_id AND c.origin_planned_order_id = p.id)
         ), transfers AS (
             SELECT a.transfer_type, a.id, a.item_id, a.src_site_location_id, a.dst_site_location_id,
                    a.demand_pool_id, NULL::text AS line,
                    CASE WHEN isfinite(a.release_date) THEN ", wamn_mrp::day_start_sql!("a.release_date", "$2"), " END AS dispatch_at,
                    CASE WHEN isfinite(a.receipt_date) THEN ", wamn_mrp::day_start_sql!("a.receipt_date", "$2"), " END AS delivery_at,
                    a.release_date::text AS raw_dispatch, a.receipt_date::text AS raw_delivery,
                    CASE WHEN isfinite(a.release_date) AND isfinite(a.receipt_date)
                         THEN a.receipt_date - a.release_date END AS transit_days,
                    a.quantity, NULL::text AS bad_unit,
                    row_number() OVER (
                        ORDER BY a.split_index, origin.admission_seq, a.origin_run_id, a.origin_planned_order_id
                    ) AS rank
             FROM advisory a LEFT JOIN mrp_run origin ON origin.id = a.origin_run_id
             UNION ALL
             SELECT 'transfer', l.id, l.item_id, h.src_site_location_id, h.dst_site_location_id,
                    l.demand_pool_id, l.number, d.dispatch_at, d.delivery_at,
                    coalesce(d.dispatch_date::text, h.dispatch_at::text),
                    coalesce(d.delivery_date::text, h.delivery_at::text),
                    CASE WHEN h.dispatch_at IS NULL OR h.delivery_at IS NULL THEN route.days
                         ELSE d.delivery_date - d.dispatch_date END,
                    CASE WHEN u.uom_type_id = i.uom_type_id
                         THEN round((l.quantity - l.fulfilled_quantity) * u.conversion_rate, 6) END,
                    CASE WHEN u.uom_type_id <> i.uom_type_id THEN u.code END, 1
             FROM transfer_order_line l
             JOIN transfer_order h ON h.id = l.transfer_order_id
             JOIN transfer_order_status hs ON hs.id = h.status_id
             JOIN transfer_order_line_status ls ON ls.id = l.status_id
             JOIN item i ON i.id = l.item_id
             JOIN unit_of_measure u ON u.id = l.uom_id
             -- chrono cannot represent every PostgreSQL timestamp.
             CROSS JOIN LATERAL (
                 SELECT CASE WHEN h.dispatch_at BETWEEN '4700-01-01 BC' AND '262000-01-01' THEN h.dispatch_at END,
                        CASE WHEN h.delivery_at BETWEEN '4700-01-01 BC' AND '262000-01-01' THEN h.delivery_at END
             ) valid(dispatch_at, delivery_at)
             CROSS JOIN LATERAL (
                 SELECT valid.dispatch_at, valid.delivery_at,
                        (valid.dispatch_at AT TIME ZONE $2)::date AS dispatch_date,
                        (valid.delivery_at AT TIME ZONE $2)::date AS delivery_date
             ) d
             CROSS JOIN run
             LEFT JOIN LATERAL (
                 SELECT min(s.lead_time_days) AS days FROM item_source s
                 WHERE s.item_id = l.item_id AND s.site_location_id = h.dst_site_location_id
                   AND s.src_site_location_id = h.src_site_location_id
                   AND s.source_type = 'transfer' AND s.active
                   AND (s.effective_at IS NULL OR (s.effective_at AT TIME ZONE $2)::date <= run.today)
                   AND (s.expiration_at IS NULL OR (s.expiration_at AT TIME ZONE $2)::date >= run.today)
                 HAVING count(*) = 1
             ) route ON true
             WHERE hs.open AND ls.open AND l.quantity > l.fulfilled_quantity
         )
         SELECT t.transfer_type, t.id, t.item_id, t.src_site_location_id, t.dst_site_location_id,
                i.number::text AS item_number, src.number::text AS src_number, dst.number::text AS dst_number,
                p.number::text AS pool_number, t.line, t.dispatch_at, t.delivery_at, t.raw_dispatch, t.raw_delivery,
                t.transit_days, CASE WHEN abs(t.quantity) < 1e12 THEN t.quantity END AS quantity,
                trim_scale(t.quantity)::text AS raw_quantity, t.bad_unit, t.rank
         FROM transfers t CROSS JOIN run
         JOIN item i ON i.id = t.item_id
         JOIN location src ON src.id = t.src_site_location_id
         JOIN location dst ON dst.id = t.dst_site_location_id
         JOIN demand_pool p ON p.id = t.demand_pool_id
         WHERE t.quantity IS DISTINCT FROM 0
           AND (run.subsidiary_id IS NULL OR src.subsidiary_id = run.subsidiary_id)
         ORDER BY t.transfer_type, t.id"),
    )
    .bind(mrp_run_id)
    .bind(timezone)
    .fetch_all(db)
    .await
}

impl Row {
    /// Business key without a number for splits. An invalid value keeps its raw text.
    fn durable_key(&self) -> String {
        if let Some(number) = &self.line {
            return format!("transfer:{number}");
        }
        planned_key(&PlannedKey {
            firm: self.transfer_type == "firm_planned_transfer",
            item: &self.item_number,
            origin: Some(&self.src_number),
            site: &self.dst_number,
            pool: &self.pool_number,
            release_date: self.raw_dispatch.as_deref().unwrap_or_default(),
            receipt_date: self.raw_delivery.as_deref().unwrap_or_default(),
            quantity: self.raw_quantity.as_deref().unwrap_or_default(),
        })
    }
}

/// Builds the transfer and lists the faults that keep it out of the schedule.
fn transfer(
    row: Row,
    durable_key: String,
    clock: Clock,
    horizon_end_at: SchedTime,
) -> Result<(SchedTransfer, Vec<String>), Error> {
    let id = key(row.id);
    let line = row.transfer_type == "transfer";
    let (transfer_ref, table) = match row.transfer_type.as_str() {
        "planned_transfer" => (TransferRef::PlannedOrder(id), "mrp_planned_order"),
        "firm_planned_transfer" => (TransferRef::FirmPlannedOrder(id), "mrp_firm_planned_order"),
        "transfer" => (TransferRef::TransferOrderLine(id), "transfer_order_line"),
        other => return Err(error::unknown("transfer type", other)),
    };
    let (dispatch, delivery, rule) = if line {
        (
            "transfer_order.dispatch_at".to_owned(),
            "transfer_order.delivery_at".to_owned(),
            "a timestamp in the supported range",
        )
    } else {
        (
            format!("{table}.release_date"),
            format!("{table}.receipt_date"),
            "a finite date",
        )
    };
    let raw_dispatch = row.raw_dispatch.unwrap_or_default();
    let raw_delivery = row.raw_delivery.unwrap_or_default();
    let raw_quantity = row.raw_quantity.unwrap_or_default();

    let mut faults = Vec::new();
    for (column, raw, value) in [
        (&dispatch, &raw_dispatch, row.dispatch_at),
        (&delivery, &raw_delivery, row.delivery_at),
    ] {
        if value.is_none() && !raw.is_empty() {
            faults.push(format!("{column} is {raw}. It must be {rule}."));
        }
    }
    let transit_days = row.transit_days.and_then(|days| u32::try_from(days).ok());
    if faults.is_empty() && transit_days.is_none() {
        faults.push(if row.transit_days.is_some() {
            format!("{delivery} is {raw_delivery}. It precedes dispatch_at {raw_dispatch}.")
        } else {
            let missing = if raw_delivery.is_empty() {
                &delivery
            } else {
                &dispatch
            };
            format!(
                "{missing} is missing. The transit time is unknown, because there is no single active transfer source."
            )
        });
    }
    if let Some(code) = row.bad_unit {
        faults.push(format!(
            "{table}.uom_id is {code}. It must belong to the item's quantity family."
        ));
    } else if row.quantity.is_none() {
        faults.push(format!(
            "{table}.quantity gives {raw_quantity} base units. It must be a finite quantity below 1000000000000."
        ));
    }

    let transfer = SchedTransfer {
        transfer_ref,
        durable_key,
        item_id: key(row.item_id),
        quantity: row.quantity.unwrap_or_default(),
        src_site_location_id: key(row.src_site_location_id),
        dst_site_location_id: key(row.dst_site_location_id),
        planned_dispatch_at: row.dispatch_at.map(|at| clock.to_sched(at)).transpose()?,
        transit_days: transit_days.unwrap_or_default(),
        due_at: row
            .delivery_at
            .map(|at| clock.to_sched(at))
            .transpose()?
            .unwrap_or(horizon_end_at),
        material_status: MaterialStatus::NotRequired,
    };
    Ok((transfer, faults))
}

/// Adds the transfers to the snapshot and ejects those with invalid data.
///
/// # Errors
///
/// Returns the first fault with fail_fast. A site without a calendar always
/// fails the run.
pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    mrp_run_id: Uuid,
    fail_fast: bool,
    data: &mut Extracted,
) -> Result<(), Error> {
    let calendars: BTreeSet<ExtKey> = data
        .snapshot
        .site_day_tables
        .iter()
        .map(|table| table.id.clone())
        .collect();
    let rows = rows(db, mrp_run_id, &data.planning_timezone).await?;
    let durable_keys = number_duplicates(rows.iter().map(|r| (r.rank, r.durable_key())));
    for (row, durable_key) in rows.into_iter().zip(durable_keys) {
        for (site, number) in [
            (row.src_site_location_id, &row.src_number),
            (row.dst_site_location_id, &row.dst_number),
        ] {
            if !calendars.contains(&key(site)) {
                return Err(error::missing_calendar("site", number));
            }
        }
        let (transfer, faults) =
            transfer(row, durable_key, clock, data.snapshot.config.horizon_end_at)?;
        match faults.first() {
            None => data.snapshot.transfers.push(transfer),
            Some(fault) if fail_fast => {
                return Err(error::invalid_transfer(&transfer.durable_key, fault));
            }
            Some(_) => {
                let ejected = EjectedTransfer::new(transfer, &faults);
                data.ejected_transfers.push(ejected);
            }
        }
    }
    Ok(())
}
