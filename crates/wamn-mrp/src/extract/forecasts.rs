//! Common-pool forecast buckets for one scenario (sections 3.1 and 4.3).
//!
//! Competing sales can link arbitrarily old buckets, so keep the full history.
//! A sale through the cutoff plus its lookback can reach the last bucket.
//! Include buckets through that sale date too, since it prefers nearer dates.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use mrp_core::{DemandOccurrence, DemandRef, ExtKey, PlanningSnapshot};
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
    back_days: i32,
}

pub(super) async fn load(
    db: &mut PgConnection,
    options: &ExtractOptions,
    common_pool: Uuid,
    future_demands: Vec<DemandOccurrence>,
    snapshot: &mut PlanningSnapshot,
    estimates: &BTreeMap<ExtKey, u32>,
    candidates: &mut Vec<DemandOccurrence>,
) -> Result<(), Error> {
    // Only estimated make sources need buckets outside the consumption window.
    let source_ids: Vec<_> = estimates.keys().map(|id| id.0.as_str()).collect();
    // Leave a missing policy visible to core validation. Compare day differences
    // so even a very large lookback cannot overflow a calendar date.
    let rows = sqlx::query_as::<_, Bucket>(
        "SELECT f.id, f.item_id, f.site_location_id, i.number AS item_number,
                l.number AS site_number, f.bucket_date, f.quantity, u.conversion_rate,
                coalesce(p.forecast_consume_back_days, 0) AS back_days
         FROM demand_forecast f
         JOIN item i ON i.id = f.item_id
         JOIN location l ON l.id = f.site_location_id
         LEFT JOIN unit_of_measure u ON u.id = f.uom_id AND u.uom_type_id = i.uom_type_id
         LEFT JOIN item_planning_policy p
           ON p.item_id = f.item_id AND p.site_location_id = f.site_location_id
         WHERE f.scenario = $1 AND f.demand_pool_id = $2 AND f.quantity > 0
           AND ($3::uuid IS NULL OR l.subsidiary_id = $3)
           AND (f.bucket_date - $4::date <= coalesce(p.forecast_consume_back_days, 0)
                OR (f.item_id, f.site_location_id) IN (
                    SELECT item_id, site_location_id FROM item_source WHERE id = ANY($5::text[]::uuid[])
                ))
         ORDER BY i.number, l.number, f.bucket_date",
    )
    .bind(&options.forecast_scenario)
    .bind(common_pool)
    .bind(options.scope_subsidiary_id)
    .bind(snapshot.calc_horizon_date)
    .bind(&source_ids)
    .fetch_all(db)
    .await?;
    let mut lookback = BTreeMap::new();
    for row in rows {
        let node = node(row.item_id, row.site_location_id, common_pool);
        if row.bucket_date <= snapshot.calc_horizon_date {
            lookback.insert(node.clone(), row.back_days);
        }
        let outside =
            (row.bucket_date - snapshot.calc_horizon_date).num_days() > i64::from(row.back_days);
        let demand = DemandOccurrence {
            durable_key: format!(
                "forecast:{}\0{}\0{}\0{}",
                options.forecast_scenario, row.item_number, row.site_number, row.bucket_date
            ),
            demand: DemandRef::Forecast(key(row.id)),
            node,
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
        };
        if row.bucket_date > snapshot.calc_horizon_date && !source_ids.is_empty() {
            candidates.push(demand.clone());
        }
        if !outside {
            snapshot.demands.push(demand);
        }
    }
    // Reservations have already been withheld for these later sales.
    snapshot
        .demands
        .extend(future_demands.into_iter().filter(|d| {
            matches!(
                d.demand,
                DemandRef::SalesOrderLine(_) | DemandRef::SalesOrderLineRelease(_)
            ) && lookback.get(&d.node).is_some_and(|&back| {
                (d.need_date - snapshot.calc_horizon_date).num_days() <= i64::from(back)
            })
        }));
    Ok(())
}
