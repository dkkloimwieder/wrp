//! Reads the numbers, the prices and the reliability of the vendors.

use std::collections::BTreeMap;

use cost_core::CostInput;
use mrp_core::{ExtKey, PlanningSnapshot, SourceType};
use rust_decimal::Decimal;
use sim_core::settings::{RunSettings, VendorChoice};
use sim_core::vendors::{Reliability, VendorData};
use sqlx::PgConnection;
use uuid::Uuid;

type Row = (Uuid, Decimal, Decimal, Decimal, Decimal);

fn reliability(rows: Vec<Row>) -> BTreeMap<ExtKey, Reliability> {
    let rows = rows
        .into_iter()
        .map(|(id, on_time_pct, low, likely, high)| {
            let values = Reliability {
                on_time_pct,
                days_late_low: low,
                days_late_likely: likely,
                days_late_high: high,
            };
            (ExtKey(id.to_string()), values)
        });
    rows.collect()
}

/// Reads the data of the vendors. The costs give the prices.
pub(crate) async fn read(
    db: &mut PgConnection,
    snapshot: &PlanningSnapshot,
    costs: &CostInput,
) -> sqlx::Result<VendorData> {
    let numbers: Vec<(Uuid, String)> = sqlx::query_as("SELECT id, number FROM vendor")
        .fetch_all(&mut *db)
        .await?;
    let numbers = numbers.into_iter();
    let sources = sqlx::query_as(
        "SELECT id, on_time_pct, days_late_low, days_late_likely, days_late_high
         FROM item_source WHERE on_time_pct IS NOT NULL",
    )
    .fetch_all(&mut *db)
    .await?;
    let vendors = sqlx::query_as(
        "SELECT vendor_id, on_time_pct, days_late_low, days_late_likely, days_late_high
         FROM vendor_performance",
    )
    .fetch_all(db)
    .await?;
    let bought = snapshot.sources.iter();
    let bought = bought.filter(|source| source.source_type == SourceType::Buy);
    Ok(VendorData {
        numbers: numbers
            .map(|(id, number)| (ExtKey(id.to_string()), number))
            .collect(),
        prices: bought
            .filter_map(|source| Some((source.id.clone(), costs.price(source)?)))
            .collect(),
        sources: reliability(sources),
        vendors: reliability(vendors),
    })
}

/// Warns about a choice that has nothing to compare.
pub(crate) fn warning(settings: &RunSettings, vendors: &VendorData) -> Option<String> {
    let mut policies = settings.policies.iter();
    let asks = policies.any(|policy| policy.vendor_choice == VendorChoice::MostReliable);
    let empty = vendors.sources.is_empty() && vendors.vendors.is_empty();
    (asks && empty).then(|| {
        "No vendor has values for its reliability, so Most reliable keeps the stored order."
            .to_owned()
    })
}
