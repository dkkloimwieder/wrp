//! Calculate and store the standard cost of every item and site.

use chrono::{DateTime, NaiveDate, Utc};
use cost_core::standard_costs;
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    Error,
    extract::{cost_input, cost_snapshot},
    persist::uuid,
};

/// Result of one stored calculation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandardCostSummary {
    /// Date that selected the sources and BOM revisions.
    pub cost_date: NaiveDate,
    /// Number of items and sites with a standard cost.
    pub items: usize,
    /// Time stored on every row.
    pub calculated_at: DateTime<Utc>,
}

/// Replaces all rows of `item_standard_cost` with the costs on one date.
///
/// Without a date, uses today in the planning time zone. Reads and writes in
/// one transaction. A second calculation waits for the first one, and so does
/// every transaction that changes or references an item source. Items without
/// an active source on the date get no row and lose an earlier one.
///
/// # Errors
///
/// Returns [invalid cost data](Error::is_invalid_cost_data) with all
/// [problems](Error::cost_faults) and keeps the stored costs. Database failures
/// propagate.
pub async fn calculate_standard_costs(
    pool: &PgPool,
    date: Option<NaiveDate>,
) -> Result<StandardCostSummary, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .await?;
    // LOCK takes no snapshot. The reads below see everything that commits before we get the locks.
    // Deleting a source locks it before its cost, so use the same order. EXCLUSIVE also waits
    // for a transaction that has locked a source row and changes it later.
    for lock in [
        "LOCK TABLE item_source IN EXCLUSIVE MODE",
        "LOCK TABLE item_standard_cost IN SHARE ROW EXCLUSIVE MODE",
    ] {
        sqlx::query(lock).execute(&mut *tx).await?;
    }
    let (timezone, today, calculated_at) = sqlx::query_as::<_, (String, NaiveDate, DateTime<Utc>)>(
        "SELECT timezone, (t.at AT TIME ZONE timezone)::date, t.at
         FROM system_setting CROSS JOIN (SELECT clock_timestamp() AS at) t WHERE singleton_key",
    )
    .fetch_one(&mut *tx)
    .await?;
    let cost_date = date.unwrap_or(today);
    let snapshot = cost_snapshot(&mut tx, &timezone, cost_date, cost_date).await?;
    let input = cost_input(&mut tx, &snapshot).await?;
    let costs = standard_costs(&snapshot, &input)?;

    let mut keys: [Vec<Uuid>; 3] = Default::default();
    let mut values: [Vec<Decimal>; 3] = Default::default();
    for (node, source) in &costs.preferred {
        let cost = costs.by_source[source].cost.rounded();
        for (column, id) in keys
            .iter_mut()
            .zip([&node.item_id, &node.site_location_id, source])
        {
            column.push(uuid(id)?);
        }
        for (column, value) in values
            .iter_mut()
            .zip([cost.material, cost.labor, cost.overhead])
        {
            column.push(value);
        }
    }
    sqlx::query("DELETE FROM item_standard_cost")
        .execute(&mut *tx)
        .await?;
    let ([items, sites, sources], [material, labor, overhead]) = (keys, values);
    sqlx::query(
        "INSERT INTO item_standard_cost (item_id, site_location_id, item_source_id, cost_date,
                                         material_cost, labor_cost, overhead_cost, calculated_at)
         SELECT item_id, site_location_id, item_source_id, $7, material_cost, labor_cost,
                overhead_cost, $8
         FROM unnest($1::uuid[], $2::uuid[], $3::uuid[], $4::numeric[], $5::numeric[], $6::numeric[])
              r(item_id, site_location_id, item_source_id, material_cost, labor_cost, overhead_cost)",
    )
    .bind(items)
    .bind(sites)
    .bind(sources)
    .bind(material)
    .bind(labor)
    .bind(overhead)
    .bind(cost_date)
    .bind(calculated_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(StandardCostSummary {
        cost_date,
        items: costs.preferred.len(),
        calculated_at,
    })
}
