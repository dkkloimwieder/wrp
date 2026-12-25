//! Firmed receipts and their frozen requirements, independent of the current sourcing route.

use chrono::NaiveDate;
use mrp_core::{
    DemandOccurrence, DemandRef, EnabledSupply, OrderType, SupplyOccurrence, SupplyType,
    schedule::due_date,
};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Occurrences, before, elapsed_days, key, node, working_days};
use crate::{Error, error};

#[derive(sqlx::FromRow)]
struct FirmPlannedOrder {
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    item_source_id: Uuid,
    order_type: String,
    src_site_location_id: Option<Uuid>,
    quantity: Decimal,
    start_qty: Decimal,
    release_date: NaiveDate,
    receipt_date: NaiveDate,
    available_date: NaiveDate,
    first_need: Option<NaiveDate>,
}

#[derive(sqlx::FromRow)]
struct Line {
    id: Uuid,
    firm_planned_order_id: Uuid,
    line_number: i32,
    item_id: Uuid,
    site_location_id: Uuid,
    demand_pool_id: Uuid,
    quantity: Decimal,
    need_date: NaiveDate,
    bom_operation_line_id: Option<Uuid>,
}

pub(super) async fn load(db: &mut PgConnection, out: &mut Occurrences<'_>) -> Result<(), Error> {
    let rows = sqlx::query_as::<_, FirmPlannedOrder>(
        "SELECT f.id, f.item_id, f.site_location_id, f.demand_pool_id, f.item_source_id, f.order_type,
                f.src_site_location_id, f.quantity, f.start_qty, f.release_date, f.receipt_date,
                f.available_date, n.first_need
         FROM mrp_firm_planned_order f
         -- The run that planned the order can be gone. Then the receipt date counts.
         LEFT JOIN (
             SELECT o.id, min(r.need_date) AS first_need
             FROM mrp_firm_planned_order o
             JOIN mrp_supply s ON s.mrp_run_id = o.origin_run_id
                              AND s.planned_order_id = o.origin_planned_order_id
             JOIN mrp_pegging p ON p.mrp_run_id = s.mrp_run_id AND p.supply_id = s.id
             JOIN mrp_requirement r ON r.mrp_run_id = p.mrp_run_id AND r.id = p.requirement_id
             WHERE o.status = 'firmed' GROUP BY o.id
         ) n ON n.id = f.id
         WHERE f.status = 'firmed' ORDER BY f.id",
    )
    .fetch_all(&mut *db)
    .await?;
    for row in rows {
        let node = node(row.item_id, row.site_location_id, row.demand_pool_id);
        let calendar = out
            .calendars
            .site(&node.site_location_id)
            .map_err(error::receipt_schedule)?;
        let (order_type, remaining_run_days) = match row.order_type.as_str() {
            "purchase" => (OrderType::Purchase, None),
            "work" => (
                OrderType::Work,
                Some(working_days(&calendar, row.release_date, row.receipt_date)?),
            ),
            "transfer" => (
                OrderType::Transfer,
                elapsed_days(row.release_date, row.receipt_date),
            ),
            other => return Err(error::unknown("type of firm planned order", other)),
        };
        // The frozen dates also retain the original processing interval if
        // the site's item policy has changed since the order was firmed.
        let gr_processing_days = working_days(&calendar, row.receipt_date, row.available_date)?;
        let wanted = due_date(
            &calendar,
            row.receipt_date,
            row.first_need,
            gr_processing_days,
        )
        .map_err(error::receipt_schedule)?;
        out.supplies.push(SupplyOccurrence {
            durable_key: format!("order:{}", row.id),
            supply_type: SupplyType::FirmPlannedOrder,
            id: key(row.id),
            node,
            remaining_qty: row.quantity,
            received_qty: Decimal::ZERO,
            withheld_qty: Decimal::ZERO,
            start_qty: Some(row.start_qty).filter(|&start| start != row.quantity),
            started: false,
            fixed_receipt_date: Some(row.receipt_date),
            wanted_date: before(Some(wanted), Some(row.receipt_date)),
            revised_eta_date: None,
            available_date: Some(row.available_date),
            start_date: Some(row.release_date),
            remaining_run_days,
            gr_processing_days,
            firm_planned_order_type: Some(order_type),
            src_site_location_id: row.src_site_location_id.map(key),
            item_source_id: Some(key(row.item_source_id)),
            vendor_id: None,
            bom_id: None,
            vendor_calendar_id: None,
        });
    }

    let lines = sqlx::query_as::<_, Line>(
        "SELECT l.id, l.firm_planned_order_id, l.line_number, l.item_id,
                l.site_location_id, l.demand_pool_id, l.quantity, l.need_date,
                l.bom_operation_line_id
         FROM mrp_firm_planned_order_line l
         JOIN mrp_firm_planned_order c ON c.id = l.firm_planned_order_id
         WHERE c.status = 'firmed' ORDER BY l.firm_planned_order_id, l.line_number, l.id",
    )
    .fetch_all(db)
    .await?;
    for line in lines {
        out.push_demand(DemandOccurrence {
            durable_key: format!(
                "order:{}/{:010}",
                line.firm_planned_order_id, line.line_number
            ),
            demand: DemandRef::FirmPlannedOrderLine(key(line.id)),
            node: node(line.item_id, line.site_location_id, line.demand_pool_id),
            need_date: line.need_date,
            quantity: line.quantity,
            fulfilled_qty: Decimal::ZERO,
            priority: 0,
            enables_supply: Some(EnabledSupply::FirmPlannedOrder(key(
                line.firm_planned_order_id
            ))),
            parent: None,
            bom_operation_line_id: line.bom_operation_line_id.map(key),
        });
    }
    Ok(())
}
