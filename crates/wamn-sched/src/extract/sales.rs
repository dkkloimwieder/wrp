//! Sales lines with the production and transfers that supply them directly.

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, Utc};
use sched_core::{TransferRef, explain::Sale, explain::SaleSupply, material::Supply};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{
    Clock,
    material::{firm_supply, supply, supply_id, supply_type},
};
use crate::Error;

/// One sales line that waits for work of a schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SaleLine {
    pub(crate) line_id: Uuid,
    pub(crate) order_id: Uuid,
    pub(crate) customer_id: Uuid,
    pub(crate) item_id: Uuid,
    pub(crate) site_location_id: Uuid,
    /// Need date of each supply. The releases of a line have their own dates.
    pub(crate) need_dates: Vec<NaiveDate>,
    /// Production and transfers in the order of the need dates.
    pub(crate) sale: Sale,
}

#[derive(sqlx::FromRow)]
struct Row {
    line_id: Uuid,
    sales_order_id: Uuid,
    customer_id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    need_date: NaiveDate,
    need_end_at: DateTime<Utc>,
    supply_type: Option<String>,
    supply_id: Option<Uuid>,
    made: bool,
}

/// Reads the direct supplies of all sales lines of the MRP run.
///
/// The rules are those of the summary of a schedule. Production always counts, also
/// without a place in the schedule. A transfer counts only if the schedule has it.
/// Purchases, stock and goods in transit do not count, and a line with only such
/// supplies gives no row.
pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    mrp_run_id: Uuid,
    timezone: &str,
    transfers: &BTreeSet<TransferRef>,
) -> Result<Vec<SaleLine>, Error> {
    let rows: Vec<Row> = sqlx::query_as(concat!(
        "WITH needs AS (
             SELECT r.id, r.need_date, r.site_location_id,
                    coalesce(r.demand_sales_order_line_id, release.sales_order_line_id) AS line_id
             FROM mrp_requirement r
             LEFT JOIN sales_order_line_release release ON release.id = r.demand_sales_order_line_release_id
             -- Phantom components inherit the sale, but their supply is indirect.
             WHERE r.mrp_run_id = $1 AND r.parent_requirement_id IS NULL
               AND (r.demand_sales_order_line_id IS NOT NULL OR r.demand_sales_order_line_release_id IS NOT NULL)
         ), midnights AS (
             -- If midnight occurs twice, use the first one as in the summary.
             SELECT need_date,
                    least((need_date + 1)::timestamp AT TIME ZONE $2::text,
                          ((need_date + 1 - interval '1 microsecond') AT TIME ZONE $2) + interval '1 microsecond')
                        AS need_end_at
             FROM needs GROUP BY need_date
         ), supplies AS (
             SELECT DISTINCT n.line_id, n.need_date, n.site_location_id, ",
        supply_type!(),
        " AS supply_type, ",
        supply_id!(),
        " AS supply_id,
                    (u.work_order_id IS NOT NULL OR coalesce(c.order_type, plan.order_type) = 'work') IS TRUE AS made
             FROM needs n
             JOIN mrp_pegging p ON p.mrp_run_id = $1 AND p.requirement_id = n.id
             JOIN mrp_supply u ON u.mrp_run_id = $1 AND u.id = p.supply_id
             LEFT JOIN mrp_planned_order plan ON plan.mrp_run_id = $1 AND plan.id = u.planned_order_id
             ",
        firm_supply!(),
        "
             WHERE u.supply_type <> 'inventory' AND u.supply_type <> 'transfer_in_transit'
         )
         SELECT s.*, l.sales_order_id, l.item_id, h.customer_id, m.need_end_at
         FROM supplies s
         JOIN midnights m USING (need_date)
         JOIN sales_order_line l ON l.id = s.line_id
         JOIN sales_order h ON h.id = l.sales_order_id
         ORDER BY h.number COLLATE \"C\", l.line_number, l.id, s.need_date, s.supply_id"
    ))
    .bind(mrp_run_id)
    .bind(timezone)
    .fetch_all(db)
    .await?;
    let mut lines = Vec::<SaleLine>::new();
    for row in rows {
        let supply = supply(row.supply_type.as_deref(), row.supply_id, transfers);
        let counts = match &supply {
            Supply::Transfer(id) => transfers.contains(id),
            Supply::Order(_) => row.made,
            Supply::Inventory | Supply::External => false,
        };
        if !counts {
            continue;
        }
        if lines.last().is_none_or(|line| line.line_id != row.line_id) {
            lines.push(SaleLine {
                line_id: row.line_id,
                order_id: row.sales_order_id,
                customer_id: row.customer_id,
                item_id: row.item_id,
                site_location_id: row.site_location_id,
                need_dates: Vec::new(),
                sale: Sale::default(),
            });
        }
        if let Some(line) = lines.last_mut() {
            line.need_dates.push(row.need_date);
            line.sale.supplies.push(SaleSupply {
                supply,
                need_end_at: clock.to_sched(row.need_end_at)?,
            });
        }
    }
    Ok(lines)
}

/// Indexes live sales and their releases by demand for the shared balance.
pub(super) async fn live(
    db: &mut PgConnection,
) -> Result<std::collections::BTreeMap<mrp_core::DemandRef, (Uuid, Uuid, Uuid)>, Error> {
    let mut lines = std::collections::BTreeMap::new();
    let rows: Vec<(Uuid, Uuid, Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT l.id,l.sales_order_id,h.customer_id,r.id FROM sales_order_line l
 JOIN sales_order h ON h.id=l.sales_order_id
 LEFT JOIN sales_order_line_release r ON r.sales_order_line_id=l.id",
    )
    .fetch_all(db)
    .await?;
    for (id, order, customer, release) in rows {
        let row = (id, order, customer);
        lines.insert(
            mrp_core::DemandRef::SalesOrderLine(mrp_core::ExtKey(id.to_string())),
            row,
        );
        if let Some(r) = release {
            lines.insert(
                mrp_core::DemandRef::SalesOrderLineRelease(mrp_core::ExtKey(r.to_string())),
                row,
            );
        }
    }
    Ok(lines)
}
