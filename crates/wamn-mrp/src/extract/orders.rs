//! Purchase receipts and sales needs share one release reconciliation rule.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::{DemandOccurrence, DemandRef, SupplyType};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{ExtractOptions, GivenSale, Occurrences, before, key, node};
use crate::{Error, base_quantity, error};

#[derive(sqlx::FromRow)]
struct ScheduleRow {
    mrp_start: Option<NaiveDate>,
    mrp_due: Option<NaiveDate>,
    purchase: bool,
    vendor_id: Option<Uuid>,
    vendor_calendar_id: Option<Uuid>,
    order_key: String,
    item_number: String,
    line_number: i32,
    release_number: Option<i32>,
    line_id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    conversion_rate: Option<Decimal>,
    line_open: Option<Decimal>,
    cumulative: Decimal,
    line_firm: bool,
    release_firm: bool,
    line_eligible: bool,
    release_eligible: bool,
    line_date: Option<NaiveDate>,
    wanted_date: Option<NaiveDate>,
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
    sales_date: &str,
    options: &ExtractOptions,
    out: &mut Occurrences<'_>,
    warnings: &mut Vec<String>,
) -> Result<Releases, Error> {
    // Keep the full timestamp for FIFO ordering, even within one planning day.
    // Only open lines without releases can use the snapshot date for undated fulfillment.
    // Mark dates separately so the full schedule absorbs fulfillment first.
    let rows = sqlx::query_as::<_, ScheduleRow>(
        "WITH actuals AS (
             SELECT l.id AS line_id, d.release_id
             FROM sales_order_line l
             JOIN sales_order h ON h.id = l.sales_order_id
             JOIN sales_order_status hs ON hs.id = h.status_id
             JOIN sales_order_line_status ls ON ls.id = l.status_id
             JOIN item_planning_policy p ON p.item_id = l.item_id AND p.site_location_id = h.site_location_id
             CROSS JOIN LATERAL (
                 SELECT NULL::uuid AS release_id,
                        coalesce(
                            (sales_line_date($6, l.promised_at, l.requested_at, l.firmed_at) AT TIME ZONE $1::text)::date,
                            CASE WHEN hs.open AND ls.open AND NOT EXISTS (
                                SELECT 1 FROM sales_order_line_release r
                                WHERE r.sales_order_line_id = l.id
                            ) THEN $5::date END
                        ) AS due_date
                 UNION ALL
                 SELECT r.id, (r.scheduled_at AT TIME ZONE $1::text)::date
                 FROM sales_order_line_release r
                 WHERE r.sales_order_line_id = l.id
             ) d
             WHERE l.fulfilled_quantity > 0 AND l.demand_pool_id = default_demand_pool_id()
               AND ($4::uuid IS NULL OR h.subsidiary_id = $4)
               AND d.due_date - $3::date <= p.forecast_consume_back_days
               AND EXISTS (
                   SELECT 1 FROM demand_forecast f
                   WHERE f.item_id = l.item_id AND f.site_location_id = h.site_location_id
                     AND f.demand_pool_id = l.demand_pool_id AND f.scenario = $2 AND f.quantity > 0
                     AND f.bucket_date - d.due_date
                         BETWEEN -p.forecast_consume_back_days AND p.forecast_consume_fwd_days
               )
         ), lines AS (
             SELECT true AS purchase, l.purchase_order_id, h.id::text AS order_key,
                    l.line_number, l.id AS line_id, l.item_id, h.site_location_id,
                    l.demand_pool_id, l.uom_id, l.ordered_quantity, l.received_quantity AS cumulative,
                    coalesce(l.promised_at, l.requested_at) AS due_at, l.requested_at AS wanted_at,
                    CASE WHEN EXISTS (
                        SELECT 1 FROM mrp_firm_planned_order c
                        WHERE c.converted_purchase_order_id = h.id
                    ) THEN h.issued_at END AS start_at,
                    h.vendor_id, cal.id AS vendor_calendar_id, false AS firm
             FROM purchase_order_line l
             JOIN purchase_order h ON h.id = l.purchase_order_id
             JOIN purchase_order_status hs ON hs.id = h.status_id
             JOIN purchase_order_line_status ls ON ls.id = l.status_id
             LEFT JOIN vendor_calendar vc ON vc.vendor_id = h.vendor_id
             LEFT JOIN calendar cal ON cal.id = vc.calendar_id AND cal.active
             WHERE hs.open AND ls.open
             UNION ALL
             SELECT false, NULL, h.number, l.line_number, l.id, l.item_id, h.site_location_id, l.demand_pool_id, l.uom_id,
                    CASE WHEN hs.open AND ls.open THEN l.ordered_quantity ELSE 0 END,
                    l.fulfilled_quantity, sales_line_date($6, l.promised_at, l.requested_at, l.firmed_at), NULL,
                    NULL, NULL, NULL, l.firmed_at IS NOT NULL
             FROM sales_order_line l
             JOIN sales_order h ON h.id = l.sales_order_id
             JOIN sales_order_status hs ON hs.id = h.status_id
             JOIN sales_order_line_status ls ON ls.id = l.status_id
             WHERE (hs.open AND ls.open)
                OR l.id IN (SELECT line_id FROM actuals)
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
                    n.mismatched_receipt_lines, false AS firm
             FROM purchase_order_line_release r
             JOIN purchase_order_line_release_status s ON s.id = r.status_id
             LEFT JOIN named n ON n.release_id = r.id
             WHERE s.open OR s.closed OR n.release_id IS NOT NULL
             UNION ALL
             SELECT false, r.sales_order_line_id, r.id, r.release_number,
                    r.scheduled_at, r.quantity, s.open, s.closed, 0, false, NULL, r.firmed_at IS NOT NULL
             FROM sales_order_line_release r
             JOIN sales_order_line_release_status s ON s.id = r.status_id
             WHERE s.open OR s.closed
         )
         SELECT coalesce(f.mrp_start_date, f.release_date) AS mrp_start,
                coalesce(f.mrp_due_date, f.available_date) AS mrp_due,
                i.number AS item_number, l.purchase, l.order_key, l.line_number, r.release_number, l.line_id, l.item_id, l.site_location_id, l.demand_pool_id,
                l.vendor_id, l.vendor_calendar_id, u.conversion_rate, l.cumulative,
                l.firm AS line_firm, coalesce(r.firm, false) AS release_firm,
                a.line_id IS NOT NULL AS line_eligible, b.release_id IS NOT NULL AS release_eligible,
                CASE WHEN l.ordered_quantity IS NOT NULL
                     THEN greatest(0, l.ordered_quantity - l.cumulative) END AS line_open,
                (l.due_at AT TIME ZONE $1::text)::date AS line_date,
                (l.wanted_at AT TIME ZONE $1::text)::date AS wanted_date,
                (l.start_at AT TIME ZONE $1::text)::date AS start_date,
                r.id AS release_id, (r.scheduled_at AT TIME ZONE $1::text)::date AS release_date,
                coalesce(r.quantity, 0) AS release_qty, coalesce(r.named_base, 0) AS named_base,
                coalesce(r.invalid_receipt, false) AS invalid_receipt,
                coalesce(r.mismatched_receipt_lines, '{}') AS mismatched_receipt_lines,
                coalesce(r.open, false) AS open, coalesce(r.closed, false) AS closed
         FROM lines l
         LEFT JOIN mrp_firm_planned_order f ON l.purchase AND f.converted_purchase_order_id=l.purchase_order_id AND l.line_number=1 AND l.item_id=f.item_id
         JOIN item i ON i.id = l.item_id
         LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
         LEFT JOIN releases r ON r.purchase = l.purchase AND r.line_id = l.line_id
         LEFT JOIN actuals a ON NOT l.purchase AND a.line_id = l.line_id AND a.release_id IS NULL
         LEFT JOIN actuals b ON NOT l.purchase AND b.release_id = r.id
         ORDER BY l.purchase, l.line_id, r.scheduled_at, r.release_number, r.id",
    )
    .bind(timezone)
    .bind(&options.forecast_scenario)
    .bind(out.snapshot.calc_horizon_date)
    .bind(options.scope_subsidiary_id)
    .bind(out.snapshot.snapshot_date)
    .bind(sales_date)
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
        let (remaining, absorbed) =
            crate::reconcile_release(qty, row.closed, &mut unassigned, &mut residual)?;
        let fulfilled = if line.purchase {
            row.named_base
                .checked_add(absorbed)
                .ok_or_else(error::quantity)?
        } else if row.release_eligible {
            absorbed
        } else {
            Decimal::ZERO
        };
        emit(out, row, Some(id), row.release_date, remaining, fulfilled)?;
        if remaining > Decimal::ZERO {
            let index = if line.purchase {
                &mut releases.purchases
            } else {
                &mut releases.sales
            };
            index.entry(line.line_id).or_default().push(id);
        }
    }
    if !line.purchase && line.line_date.is_none() && residual.is_some_and(|qty| qty > Decimal::ZERO)
    {
        warnings.push(format!(
            "Sales order {}, line {} for item {} has no date. MRP plans it for today.",
            line.order_key, line.line_number, line.item_number
        ));
    }
    // The residual line owns only receipts that no release absorbed.
    let fulfilled = if line.purchase || line.line_eligible {
        unassigned
    } else {
        Decimal::ZERO
    };
    emit(
        out,
        line,
        None,
        line.line_date,
        residual.unwrap_or_default(),
        fulfilled,
    )
}

/// Returns the sort key of a sales line.
fn sale_key(order: &str, line_number: impl std::fmt::Display) -> String {
    format!("sale:{order}/{line_number:010}")
}

/// Builds the demand of a sale that is in no table, as [emit] does for a stored line.
pub(super) fn given_sale(sale: &GivenSale, common_pool: Uuid) -> DemandOccurrence {
    DemandOccurrence {
        durable_key: sale_key(&sale.order, sale.line_number),
        demand: DemandRef::SalesOrderLine(key(sale.line_id)),
        node: node(sale.item_id, sale.site_location_id, common_pool),
        need_date: sale.need_date,
        quantity: sale.quantity,
        fulfilled_qty: Decimal::ZERO,
        priority: 0,
        enables_supply: None,
        parent: None,
        bom_operation_line_id: None,
    }
}

fn emit(
    out: &mut Occurrences<'_>,
    line: &ScheduleRow,
    release: Option<Uuid>,
    date: Option<NaiveDate>,
    quantity: Decimal,
    fulfilled_qty: Decimal,
) -> Result<(), Error> {
    if quantity.is_zero() && (line.purchase || fulfilled_qty.is_zero()) {
        return Ok(());
    }
    let node = node(line.item_id, line.site_location_id, line.demand_pool_id);
    let mut durable_key = if line.purchase {
        format!("order:{}/{:010}", line.order_key, line.line_number)
    } else {
        sale_key(&line.order_key, line.line_number)
    };
    if let Some(number) = release.and(line.release_number) {
        durable_key.push_str(&format!("/{number:010}"));
    }
    if line.purchase {
        let supply_type = if release.is_some() {
            SupplyType::PurchaseOrderLineRelease
        } else {
            SupplyType::PurchaseOrderLine
        };
        let mut supply = out.receipt(
            supply_type,
            release.unwrap_or(line.line_id),
            durable_key,
            node,
            quantity,
            date,
        )?;
        if release.is_none() {
            // A release has only one date. The line keeps the date of the request.
            supply.wanted_date = before(line.wanted_date, date);
        }
        supply.mrp_dates = line
            .mrp_start
            .zip(line.mrp_due)
            .map(|(start, due)| mrp_core::MrpDates { start, due });
        supply.received_qty = fulfilled_qty;
        // Only conversion defines the PO issue date as the frozen release date.
        supply.start_date = line.start_date;
        supply.vendor_id = line.vendor_id.map(key);
        supply.vendor_calendar_id = line.vendor_calendar_id.map(key);
        out.supplies.push(supply);
    } else {
        let (demand, firm) = match release {
            Some(id) => (DemandRef::SalesOrderLineRelease(key(id)), line.release_firm),
            None => (DemandRef::SalesOrderLine(key(line.line_id)), line.line_firm),
        };
        if firm && quantity > Decimal::ZERO {
            out.firm_sales.insert(demand.clone());
        }
        out.push_demand(DemandOccurrence {
            durable_key,
            demand,
            node,
            need_date: date.unwrap_or(out.snapshot.snapshot_date),
            quantity,
            fulfilled_qty,
            priority: 0,
            enables_supply: None,
            parent: None,
            bom_operation_line_id: None,
        });
    }
    Ok(())
}
