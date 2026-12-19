//! Common-pool forecast buckets for one scenario (sections 3.1 and 4.3).
//!
//! Only sales due on or before the calculation horizon consume forecast.
//! This can overstate demand in the final `forecast_consume_back_days` days
//! because a sale due just beyond the horizon cannot consume those buckets.

use chrono::NaiveDate;
use mrp_core::{DemandOccurrence, DemandRef, PlanningSnapshot};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{ExtractOptions, key, node};
use crate::{Error, base_quantity, error};

#[derive(sqlx::FromRow)]
struct Bucket {
    id: Uuid,
    item_id: Uuid,
    site_location_id: Uuid,
    item_number: String,
    site_number: String,
    bucket_date: NaiveDate,
    quantity: Decimal,
    conversion_rate: Option<Decimal>,
}

pub(super) async fn load(
    db: &mut PgConnection,
    options: &ExtractOptions,
    common_pool: Uuid,
    snapshot: &mut PlanningSnapshot,
) -> Result<(), Error> {
    // Leave a missing policy visible to core validation. Compare day differences
    // so even a very large lookback cannot underflow a calendar date.
    let rows = sqlx::query_as::<_, Bucket>(
        "SELECT f.id, f.item_id, f.site_location_id, i.number AS item_number,
                l.number AS site_number, f.bucket_date, f.quantity, u.conversion_rate
         FROM demand_forecast f
         JOIN item i ON i.id = f.item_id
         JOIN location l ON l.id = f.site_location_id
         LEFT JOIN unit_of_measure u ON u.id = f.uom_id AND u.uom_type_id = i.uom_type_id
         LEFT JOIN item_planning_policy p
           ON p.item_id = f.item_id AND p.site_location_id = f.site_location_id
         WHERE f.scenario = $1 AND f.demand_pool_id = $2 AND f.quantity > 0
           AND ($3::uuid IS NULL OR l.subsidiary_id = $3)
           AND (p.item_id IS NULL OR $4::date - f.bucket_date <= p.forecast_consume_back_days)
           AND f.bucket_date <= $5
         ORDER BY i.number, l.number, f.bucket_date",
    )
    .bind(&options.forecast_scenario)
    .bind(common_pool)
    .bind(options.scope_subsidiary_id)
    .bind(snapshot.as_of_date)
    .bind(snapshot.calc_horizon_date)
    .fetch_all(db)
    .await?;
    for row in rows {
        snapshot.demands.push(DemandOccurrence {
            durable_key: format!(
                "forecast:{}\0{}\0{}\0{}",
                options.forecast_scenario, row.item_number, row.site_number, row.bucket_date
            ),
            demand: DemandRef::Forecast(key(row.id)),
            node: node(row.item_id, row.site_location_id, common_pool),
            need_date: row.bucket_date,
            quantity: base_quantity(
                row.quantity,
                row.conversion_rate.ok_or_else(error::wrong_uom)?,
            )?,
            fulfilled_qty: Decimal::ZERO,
            priority: 0,
            enables_supply: None,
            parent: None,
            bom_operation_line_id: None,
        });
    }
    Ok(())
}
