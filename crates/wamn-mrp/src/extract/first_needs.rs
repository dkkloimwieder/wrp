//! First needs of orders that an MRP run planned, before and after their conversion.
//!
//! An order can come later than its need, and a new order could come earlier. The
//! first need keeps the order for its need, so MRP plans no second one. A refill of the
//! safety stock can have no need. The message about its late hours has its day.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::{SupplyOccurrence, SupplyType, schedule};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Occurrences, before, key};
use crate::{Error, error};

/// Sets the first date and the refill date of each planned order from its run.
///
/// A deleted run left both dates in the firm order. Without them, an order keeps the dates that
/// it has.
pub(super) async fn load(db: &mut PgConnection, out: &mut Occurrences<'_>) -> Result<(), Error> {
    if !out.supplies.iter().any(can_be_planned) {
        return Ok(());
    }
    // A conversion makes one line. Lines that somebody added have other needs.
    let rows: Vec<(Uuid, Option<NaiveDate>, Option<NaiveDate>)> = sqlx::query_as(
        "WITH planned AS (
             SELECT id, origin_run_id, origin_planned_order_id, first_need_date, refill_date
             FROM mrp_firm_planned_order WHERE status = 'firmed'
             UNION ALL
             SELECT w.id, f.origin_run_id, f.origin_planned_order_id,
                    f.first_need_date, f.refill_date
             FROM mrp_firm_planned_order f
             JOIN work_order w ON w.id = f.converted_work_order_id AND w.item_id = f.item_id
             JOIN work_order_status s ON s.id = w.status_id AND s.open
             UNION ALL
             SELECT l.id, f.origin_run_id, f.origin_planned_order_id,
                    f.first_need_date, f.refill_date
             FROM mrp_firm_planned_order f
             JOIN purchase_order_line l ON l.purchase_order_id = f.converted_purchase_order_id
                                       AND l.line_number = 1 AND l.item_id = f.item_id
             JOIN purchase_order_line_status s ON s.id = l.status_id AND s.open
             UNION ALL
             SELECT l.id, f.origin_run_id, f.origin_planned_order_id,
                    f.first_need_date, f.refill_date
             FROM mrp_firm_planned_order f
             JOIN transfer_order_line l ON l.transfer_order_id = f.converted_transfer_order_id
                                       AND l.line_number = 1 AND l.item_id = f.item_id
             JOIN transfer_order_line_status s ON s.id = l.status_id AND s.open
         )
         SELECT o.id, coalesce(min(r.need_date), o.first_need_date),
                coalesce(min(m.suggested_date) FILTER (WHERE p.trigger_type = 'safety_stock_refill'),
                         o.refill_date)
         FROM planned o
         LEFT JOIN mrp_supply s ON s.mrp_run_id = o.origin_run_id
                          AND s.planned_order_id = o.origin_planned_order_id
         LEFT JOIN mrp_planned_order p ON p.mrp_run_id = s.mrp_run_id AND p.id = s.planned_order_id
         LEFT JOIN mrp_pegging g ON g.mrp_run_id = s.mrp_run_id AND g.supply_id = s.id
         LEFT JOIN mrp_requirement r ON r.mrp_run_id = g.mrp_run_id AND r.id = g.requirement_id
         LEFT JOIN mrp_action_message m ON m.mrp_run_id = s.mrp_run_id AND m.supply_id = s.id
                                       AND m.action_type = 'capacity_delay'
         GROUP BY o.id, o.first_need_date, o.refill_date",
    )
    .fetch_all(db)
    .await?;
    let rows = rows.into_iter();
    let dates: BTreeMap<_, _> = rows
        .map(|(id, need, refill)| (key(id), (need, refill)))
        .collect();
    for supply in out.supplies.iter_mut().filter(|row| can_be_planned(row)) {
        let Some(&(need, refill)) = dates.get(&supply.id) else {
            continue;
        };
        supply.refill_date = refill;
        let (Some(need), Some(receipt)) = (need, supply.fixed_receipt_date) else {
            continue;
        };
        let site = out
            .calendars
            .site(&supply.node.site_location_id)
            .map_err(error::receipt_schedule)?;
        // The present processing days count, because the planner adds them again.
        let days = supply.gr_processing_days;
        let wanted = schedule::due_date(&site, receipt, Some(need), days)
            .map_err(error::receipt_schedule)?;
        let wanted = supply.wanted_date.map_or(wanted, |date| date.min(wanted));
        supply.wanted_date = before(Some(wanted), Some(receipt));
    }
    Ok(())
}

// A scheduled purchase release has a date of its own that no plan made.
fn can_be_planned(supply: &SupplyOccurrence) -> bool {
    supply.supply_type != SupplyType::PurchaseOrderLineRelease
}
