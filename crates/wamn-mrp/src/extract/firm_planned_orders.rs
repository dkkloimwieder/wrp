//! Firmed receipts and their frozen requirements, independent of the current sourcing route.

use chrono::NaiveDate;
use mrp_core::{
    DemandOccurrence, DemandRef, EnabledSupply, OrderType, SupplyOccurrence, SupplyType,
};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Occurrences, elapsed_days, key, node, working_days};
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
    mrp_start: NaiveDate,
    mrp_due: NaiveDate,
    release_date: NaiveDate,
    receipt_date: NaiveDate,
    available_date: NaiveDate,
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
        "SELECT id, item_id, site_location_id, demand_pool_id, item_source_id, order_type, src_site_location_id,
                quantity, start_qty, release_date, receipt_date, available_date,
                coalesce(mrp_start_date, release_date) AS mrp_start,
                coalesce(mrp_due_date, available_date) AS mrp_due
         FROM mrp_firm_planned_order WHERE status = 'firmed' ORDER BY id",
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
        let place = out.schedule.get(&key(row.id));
        let gr_processing_days = if place.is_some() {
            out.processing_days(&node)
        } else {
            working_days(&calendar, row.receipt_date, row.available_date)?
        };
        out.supplies.push(SupplyOccurrence {
            mrp_dates: Some(mrp_core::MrpDates {
                start: row.mrp_start,
                due: row.mrp_due,
            }),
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
            wanted_date: None,
            refill_date: None,
            revised_eta_date: place.map(|p| p.finish),
            available_date: Some(row.available_date),
            start_date: Some(place.map_or(row.release_date, |p| p.start)),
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
                l.site_location_id, l.demand_pool_id, l.quantity, coalesce(c.mrp_start_date,c.release_date) AS need_date,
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
