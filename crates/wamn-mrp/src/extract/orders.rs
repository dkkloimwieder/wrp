//! Purchase receipts and sales needs share one release reconciliation rule.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::{DemandOccurrence, DemandRef, SupplyKind};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Occurrences, key, node};
use crate::{Error, base_quantity, error};

#[derive(sqlx::FromRow)]
struct ScheduleRow {
    purchase: bool,
    order_number: String,
    line_number: i32,
    release_number: Option<i32>,
    line_id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    conversion_rate: Option<Decimal>,
    line_open: Option<Decimal>,
    cumulative: Decimal,
    line_date: Option<NaiveDate>,
    start_date: Option<NaiveDate>,
    release_id: Option<Uuid>,
    release_date: Option<NaiveDate>,
    release_qty: Decimal,
    named_base: Decimal,
    invalid_receipt: bool,
    mismatched_receipt_lines: Vec<Uuid>,
    open: bool,
    closed: bool,
}

// Preserve the SQL schedule order for parent-line locks. The snapshot's
// planning dates alone cannot distinguish two times on the same day.
#[derive(Default)]
pub(super) struct Releases {
    pub purchases: BTreeMap<Uuid, Vec<Uuid>>,
    pub sales: BTreeMap<Uuid, Vec<Uuid>>,
}

pub(super) async fn load(
    db: &mut PgConnection,
    timezone: &str,
    out: &mut Occurrences<'_>,
    warnings: &mut Vec<String>,
) -> Result<Releases, Error> {
    // Keep the full timestamp for FIFO ordering, even within one planning day.
    let rows = sqlx::query_as::<_, ScheduleRow>(
        "WITH lines AS (
             SELECT true AS purchase, l.purchase_order_id, h.number AS order_number,
                    l.line_number, l.id AS line_id, l.item_id, h.site_location_id,
                    l.demand_pool_id, l.uom_id, l.ordered_quantity, l.received_quantity AS cumulative,
                    coalesce(l.promised_at, l.requested_at) AS due_at,
                    CASE WHEN EXISTS (
                        SELECT 1 FROM mrp_commitment c
                        WHERE c.converted_order_id = h.id AND c.order_type = 'purchase'
                    ) THEN h.issued_at END AS start_at
             FROM purchase_order_line l
             JOIN purchase_order h ON h.id = l.purchase_order_id
             JOIN purchase_order_status hs ON hs.id = h.status_id
             JOIN purchase_order_line_status ls ON ls.id = l.status_id
             WHERE hs.open AND ls.open
             UNION ALL
             SELECT false, NULL, h.number, l.line_number, l.id, l.item_id, h.site_location_id, l.demand_pool_id, l.uom_id,
                    l.ordered_quantity, l.fulfilled_quantity, coalesce(l.promised_at, l.requested_at),
                    NULL
             FROM sales_order_line l
             JOIN sales_order h ON h.id = l.sales_order_id
             JOIN sales_order_status hs ON hs.id = h.status_id
             JOIN sales_order_line_status ls ON ls.id = l.status_id
             WHERE hs.open AND ls.open
         ), named AS (
             SELECT rl.purchase_order_line_release_id AS release_id,
                    sum(rl.received_quantity * u.conversion_rate)
                        FILTER (WHERE h.purchase_order_id = p.purchase_order_id) AS named_base,
                    bool_or(u.id IS NULL) AS invalid_receipt,
                    array_agg(rl.id ORDER BY rl.number)
                        FILTER (WHERE h.purchase_order_id IS DISTINCT FROM p.purchase_order_id)
                        AS mismatched_receipt_lines
             FROM receipt_line rl
             JOIN receipt h ON h.id = rl.receipt_id
             JOIN receipt_status hs ON hs.id = h.status_id AND hs.code = 'posted'
             JOIN receipt_line_status ls ON ls.id = rl.status_id AND ls.code = 'posted'
             JOIN lines p ON p.purchase AND p.line_id = rl.purchase_order_line_id
             JOIN item i ON i.id = p.item_id
             LEFT JOIN unit_of_measure u ON u.id = rl.uom_id AND u.uom_type_id = i.uom_type_id
             WHERE rl.purchase_order_line_release_id IS NOT NULL
             GROUP BY rl.purchase_order_line_release_id
         ), releases AS (
             SELECT true AS purchase, r.purchase_order_line_id AS line_id, r.id, r.release_number,
                    r.scheduled_at, r.quantity, s.open, s.closed, n.named_base, n.invalid_receipt,
                    n.mismatched_receipt_lines
             FROM purchase_order_line_release r
             JOIN purchase_order_line_release_status s ON s.id = r.status_id
             LEFT JOIN named n ON n.release_id = r.id
             WHERE s.open OR s.closed OR n.release_id IS NOT NULL
             UNION ALL
             SELECT false, r.sales_order_line_id, r.id, r.release_number,
                    r.scheduled_at, r.quantity, s.open, s.closed, 0, false, NULL
             FROM sales_order_line_release r
             JOIN sales_order_line_release_status s ON s.id = r.status_id
             WHERE s.open OR s.closed
         )
         SELECT l.purchase, l.order_number, l.line_number, r.release_number, l.line_id, l.item_id, l.site_location_id, l.demand_pool_id,
                u.conversion_rate, l.cumulative,
                CASE WHEN l.ordered_quantity IS NOT NULL
                     THEN greatest(0, l.ordered_quantity - l.cumulative) END AS line_open,
                (l.due_at AT TIME ZONE $1::text)::date AS line_date,
                (l.start_at AT TIME ZONE $1::text)::date AS start_date,
                r.id AS release_id, (r.scheduled_at AT TIME ZONE $1::text)::date AS release_date,
                coalesce(r.quantity, 0) AS release_qty, coalesce(r.named_base, 0) AS named_base,
                coalesce(r.invalid_receipt, false) AS invalid_receipt,
                coalesce(r.mismatched_receipt_lines, '{}') AS mismatched_receipt_lines,
                coalesce(r.open, false) AS open, coalesce(r.closed, false) AS closed
         FROM lines l
         JOIN item i ON i.id = l.item_id
         LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
         LEFT JOIN releases r ON r.purchase = l.purchase AND r.line_id = l.line_id
         ORDER BY l.purchase, l.line_id, r.scheduled_at, r.release_number, r.id",
    )
    .bind(timezone)
    .fetch_all(db)
    .await?;

    let mut releases = Releases::default();
    for schedule in rows.chunk_by(|a, b| a.purchase == b.purchase && a.line_id == b.line_id) {
        reconcile(schedule, out, &mut releases, warnings)?;
    }
    Ok(releases)
}

fn reconcile(
    rows: &[ScheduleRow],
    out: &mut Occurrences<'_>,
    releases: &mut Releases,
    warnings: &mut Vec<String>,
) -> Result<(), Error> {
    let line = &rows[0];
    let rate = line.conversion_rate.ok_or_else(error::wrong_uom)?;
    let mut residual = line.line_open.map(|q| base_quantity(q, rate)).transpose()?;
    let cumulative = base_quantity(line.cumulative, rate)?;
    // Even a subsequently cancelled release retains its posted receipts.
    let mut named = Decimal::ZERO;
    for row in rows {
        for receipt_line in &row.mismatched_receipt_lines {
            warnings.push(format!(
                "Ignored release assignment for receipt line {receipt_line} because its header names a different purchase order than purchase line {}",
                line.line_id
            ));
        }
        if row.invalid_receipt
            && let Some(id) = row.release_id
        {
            warnings.push(format!(
                "Ignored receipts with incompatible units on purchase line {}, release {id}",
                line.line_id
            ));
        }
        named = named
            .checked_add(row.named_base)
            .ok_or_else(error::quantity)?;
    }
    if named > cumulative {
        warnings.push(format!(
            "Purchase line {} named receipts ({}) exceed cumulative receipts ({}) in base units",
            line.line_id,
            named.normalize(),
            cumulative.normalize()
        ));
    }
    let mut unassigned = cumulative
        .checked_sub(named)
        .ok_or_else(error::quantity)?
        .max(Decimal::ZERO);

    // Closed releases absorb first, then open releases in the same schedule order.
    let closed = rows.iter().filter(|r| r.closed);
    let open = rows.iter().filter(|r| r.open);
    for row in closed.chain(open) {
        let Some(id) = row.release_id else { continue };
        let qty = base_quantity(row.release_qty, rate)?
            .checked_sub(row.named_base)
            .ok_or_else(error::quantity)?
            .max(Decimal::ZERO);
        let absorbed = unassigned.min(qty);
        unassigned = unassigned
            .checked_sub(absorbed)
            .ok_or_else(error::quantity)?;
        if row.closed {
            continue;
        }
        let mut remaining = qty.checked_sub(absorbed).ok_or_else(error::quantity)?;
        // Cap in FIFO order to trim the latest releases first. A blanket
        // line has neither a cap nor a residual.
        if let Some(balance) = &mut residual {
            remaining = remaining.min(*balance);
            *balance = balance.checked_sub(remaining).ok_or_else(error::quantity)?;
        }
        if remaining > Decimal::ZERO {
            emit(out, row, Some(id), row.release_date, remaining)?;
            let index = if line.purchase {
                &mut releases.purchases
            } else {
                &mut releases.sales
            };
            index.entry(line.line_id).or_default().push(id);
        }
    }
    if let Some(qty) = residual.filter(|q| *q > Decimal::ZERO) {
        emit(out, line, None, line.line_date, qty)?;
    }
    Ok(())
}

fn emit(
    out: &mut Occurrences<'_>,
    line: &ScheduleRow,
    release: Option<Uuid>,
    date: Option<NaiveDate>,
    quantity: Decimal,
) -> Result<(), Error> {
    let node = node(line.item_id, line.site_location_id, line.demand_pool_id);
    let kind = if line.purchase { "purchase" } else { "sale" };
    let mut durable_key = format!("{kind}:{}/{:010}", line.order_number, line.line_number);
    if let Some(number) = release.and(line.release_number) {
        durable_key.push_str(&format!("/{number:010}"));
    }
    if line.purchase {
        let kind = if release.is_some() {
            SupplyKind::PurchaseOrderLineRelease
        } else {
            SupplyKind::PurchaseOrderLine
        };
        let mut supply = out.receipt(
            kind,
            release.unwrap_or(line.line_id),
            durable_key,
            node,
            quantity,
            date,
        )?;
        // Only conversion defines the PO issue date as the frozen release date.
        supply.start_date = line.start_date;
        out.supplies.push(supply);
    } else {
        out.push_demand(DemandOccurrence {
            durable_key,
            demand: match release {
                Some(id) => DemandRef::SalesOrderLineRelease(key(id)),
                None => DemandRef::SalesOrderLine(key(line.line_id)),
            },
            node,
            need_date: date.unwrap_or(out.snapshot.as_of_date),
            quantity,
            fulfilled_qty: Decimal::ZERO,
            priority: 0,
            enables_supply: None,
            parent: None,
            bom_operation_line_id: None,
        });
    }
    Ok(())
}
