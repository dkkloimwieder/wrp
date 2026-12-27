//! One destination receipt per outstanding leg. Only undispatched stock needs an origin demand.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::{DemandOccurrence, DemandRef, EnabledSupply, SourceType, SupplyType};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Occurrences, elapsed_days, key, node};
use crate::{Error, base_quantity, error};

#[derive(sqlx::FromRow)]
struct Transfer {
    mrp_start: Option<NaiveDate>,
    mrp_due: Option<NaiveDate>,
    transfer_order_id: Uuid,
    line_number: i32,
    id: Uuid,
    item_id: Uuid,
    src_site_location_id: Uuid,
    dst_site_location_id: Uuid,
    demand_pool_id: Uuid,
    in_transit: Decimal,
    fulfilled_quantity: Decimal,
    awaiting: Decimal,
    conversion_rate: Option<Decimal>,
    dispatch_date: Option<NaiveDate>,
    delivery_date: Option<NaiveDate>,
}

pub(super) async fn load(
    db: &mut PgConnection,
    timezone: &str,
    out: &mut Occurrences<'_>,
    warnings: &mut Vec<String>,
) -> Result<(), Error> {
    let rows = sqlx::query_as::<_, Transfer>(
        "SELECT coalesce(f.mrp_start_date, f.release_date) AS mrp_start,
                coalesce(f.mrp_due_date, f.available_date) AS mrp_due,
                l.transfer_order_id, l.line_number, l.id, l.item_id, h.src_site_location_id, h.dst_site_location_id, l.demand_pool_id,
                l.fulfilled_quantity - l.received_quantity AS in_transit, l.fulfilled_quantity,
                greatest(0, l.quantity - l.fulfilled_quantity) AS awaiting, u.conversion_rate,
                (h.dispatch_at AT TIME ZONE $1::text)::date AS dispatch_date,
                (h.delivery_at AT TIME ZONE $1::text)::date AS delivery_date
         FROM transfer_order_line l
         LEFT JOIN mrp_firm_planned_order f ON f.converted_transfer_order_id=l.transfer_order_id AND l.line_number=1 AND l.item_id=f.item_id
         JOIN transfer_order h ON h.id = l.transfer_order_id
         JOIN transfer_order_status hs ON hs.id = h.status_id
         JOIN transfer_order_line_status ls ON ls.id = l.status_id
         JOIN item i ON i.id = l.item_id
         LEFT JOIN unit_of_measure u ON u.id = l.uom_id AND u.uom_type_id = i.uom_type_id
         WHERE hs.open AND ls.open
           AND (l.fulfilled_quantity > l.received_quantity OR l.quantity > l.fulfilled_quantity)
         ORDER BY l.id",
    )
    .bind(timezone)
    .fetch_all(db)
    .await?;

    // A fallback duration requires one current route matching both ends.
    let today = out.snapshot.snapshot_date;
    let mut lead_times = BTreeMap::new();
    for source in &out.snapshot.sources {
        if source.active
            && source.source_type == SourceType::Transfer
            && source.effective_date.is_none_or(|d| d <= today)
            && source.expiration_date.is_none_or(|d| d >= today)
            && let Some(origin) = &source.src_site_location_id
        {
            lead_times
                .entry((&source.item_id, &source.site_location_id, origin))
                .and_modify(|days| *days = None)
                .or_insert(Some(source.lead_time_days));
        }
    }

    for row in rows {
        let rate = row.conversion_rate.ok_or_else(error::wrong_uom)?;
        let destination = node(row.item_id, row.dst_site_location_id, row.demand_pool_id);
        let origin = key(row.src_site_location_id);
        let durable_key = format!("order:{}/{:010}", row.transfer_order_id, row.line_number);
        if row.in_transit > Decimal::ZERO {
            let mut leg = out.receipt(
                SupplyType::TransferInTransit,
                row.id,
                durable_key.clone(),
                destination.clone(),
                base_quantity(row.in_transit, rate)?,
                row.delivery_date,
            )?;
            leg.mrp_dates = row
                .mrp_start
                .zip(row.mrp_due)
                .map(|(start, due)| mrp_core::MrpDates { start, due });
            leg.src_site_location_id = Some(origin.clone());
            out.supplies.push(leg);
        }
        if row.awaiting > Decimal::ZERO {
            let quantity = base_quantity(row.awaiting, rate)?;
            let days = match (row.dispatch_date, row.delivery_date) {
                (Some(start), Some(end)) if end < start => {
                    warnings.push(format!(
                        "Transfer line {} has unknown duration because delivery {end} precedes dispatch {start}",
                        row.id
                    ));
                    None
                }
                (Some(start), Some(end)) => elapsed_days(start, end),
                _ => lead_times
                    .get(&(&destination.item_id, &destination.site_location_id, &origin))
                    .copied()
                    .flatten(),
            };
            let mut leg = out.receipt(
                SupplyType::TransferAwaitingDispatch,
                row.id,
                durable_key.clone(),
                destination,
                quantity,
                row.delivery_date,
            )?;
            leg.received_qty = base_quantity(row.fulfilled_quantity, rate)?;
            leg.mrp_dates = row
                .mrp_start
                .zip(row.mrp_due)
                .map(|(start, due)| mrp_core::MrpDates { start, due });
            leg.src_site_location_id = Some(origin);
            leg.start_date = row.dispatch_date;
            leg.remaining_run_days = days;
            out.supplies.push(leg);
            out.push_demand(DemandOccurrence {
                durable_key,
                demand: DemandRef::TransferOrderLine(key(row.id)),
                node: node(row.item_id, row.src_site_location_id, row.demand_pool_id),
                need_date: row.mrp_start.or(row.dispatch_date).unwrap_or(today),
                quantity,
                fulfilled_qty: Decimal::ZERO,
                priority: 0,
                enables_supply: Some(EnabledSupply::TransferAwaitingDispatch(key(row.id))),
                parent: None,
                bom_operation_line_id: None,
            });
        }
    }
    Ok(())
}
