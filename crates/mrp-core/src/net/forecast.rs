//! Forecast consumption before creating requirements for a pool (section 4.3).

use std::collections::BTreeMap;

use chrono::{Days, NaiveDate};

use super::state::PendingDemand;
use crate::{DemandRef, ItemPlanningPolicy, PlanError, qty};

/// Reduce common-pool forecasts using the sale-anchored window of approved rows 20 and 21.
///
/// For the same item and site, process actual sales lines and releases in need date,
/// priority and durable business key order. A sale due on s consumes buckets in
/// `[s - back, s + fwd]`, nearest first on or before s, then earliest first after s.
/// Both the open and fulfilled quantities consume forecast, even for early shipments.
/// Only open sales and residual forecasts become requirements on their original dates.
/// Pool grouping excludes project forecasts and keeps project sales separate.
pub(super) fn consume(
    demands: &mut [PendingDemand<'_>],
    policy: &ItemPlanningPolicy,
) -> Result<(), PlanError> {
    // Phantom children inherit their parent's reference, but are component needs.
    let mut buckets: BTreeMap<_, _> = demands
        .iter()
        .enumerate()
        .filter_map(|(index, pending)| {
            (matches!(pending.snapshot()?.demand, DemandRef::Forecast(_))
                && !pending.quantity.is_zero())
            .then_some((pending.need_date, index))
        })
        .collect();

    for index in 0..demands.len() {
        if buckets.is_empty() {
            break;
        }
        let pending = &demands[index];
        let Some(sale) = pending.snapshot() else {
            continue;
        };
        if !matches!(
            sale.demand,
            DemandRef::SalesOrderLine(_) | DemandRef::SalesOrderLineRelease(_)
        ) {
            continue;
        }
        let date = pending.need_date;
        let start = date
            .checked_sub_days(Days::new(policy.forecast_consume_back_days.into()))
            .unwrap_or(NaiveDate::MIN);
        let end = date
            .checked_add_days(Days::new(policy.forecast_consume_fwd_days.into()))
            .unwrap_or(NaiveDate::MAX);
        let mut remaining = qty::checked_add(pending.quantity, sale.fulfilled_qty)?;
        while !remaining.is_zero() {
            let Some((&day, &bucket)) = buckets
                .range(start..=date)
                .next_back()
                .or_else(|| buckets.range(date..=end).next())
            else {
                break;
            };
            let forecast = &mut demands[bucket];
            let available = forecast.quantity;
            let used = remaining.min(available);
            remaining = qty::checked_sub(remaining, used)?;
            forecast.quantity = qty::checked_sub(available, used)?;
            if forecast.quantity.is_zero() {
                buckets.remove(&day);
            }
        }
    }
    Ok(())
}
