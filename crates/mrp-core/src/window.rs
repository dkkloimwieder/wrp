//! Sales and forecast buckets that belong to one calculation horizon.
//!
//! A sale consumes forecast buckets some days before and after its need date.
//! So a snapshot also needs some rows that lie after its horizon.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;

use crate::{DemandOccurrence, ExtKey, ItemPlanningPolicy, PoolNodeKey};

type Policies<'a> = BTreeMap<(&'a ExtKey, &'a ExtKey), &'a ItemPlanningPolicy>;

fn index(policies: &[ItemPlanningPolicy]) -> Policies<'_> {
    policies
        .iter()
        .map(|p| ((&p.item_id, &p.site_location_id), p))
        .collect()
}

fn policy<'a>(policies: &Policies<'a>, node: &PoolNodeKey) -> Option<&'a ItemPlanningPolicy> {
    policies
        .get(&(&node.item_id, &node.site_location_id))
        .copied()
}

/// Selects the sales and forecast buckets of a run with this horizon.
///
/// Pass sales with their open and shipped quantities, and all known buckets of
/// one scenario. The sales can be owned or borrowed. Four rules apply.
///
/// - A sale through the horizon stays. A later sale stays only within the
///   consumption days back of an item that has a bucket through the horizon.
/// - Shipped units count only while a positive bucket lies in the consumption
///   window of the sale. A sale with nothing open and nothing shipped is dropped.
/// - A bucket stays through the horizon and the consumption days back.
/// - A bucket without a quantity is dropped.
///
/// A row does not show that the date of its sales line is missing. When such a
/// line ships in full, the caller must remove its row. The need date of the row
/// is only the start date, and extraction ignores the units of that closed line.
///
/// Returns the sales through the horizon, then the buckets, then the later
/// sales. Each group keeps the input order.
pub fn demands<S: Borrow<DemandOccurrence>>(
    sales: &[S],
    forecasts: &[DemandOccurrence],
    policies: &[ItemPlanningPolicy],
    horizon: NaiveDate,
) -> Vec<DemandOccurrence> {
    let index = index(policies);
    let sales = || sales.iter().map(Borrow::borrow);
    // Only items with a shipped sale need their bucket dates.
    let mut buckets: BTreeMap<_, _> = sales()
        .filter(|sale| !sale.fulfilled_qty.is_zero())
        .map(|sale| (&sale.node, Vec::new()))
        .collect();
    for bucket in forecasts.iter().filter(|b| !b.quantity.is_zero()) {
        if let Some(dates) = buckets.get_mut(&bucket.node) {
            dates.push(bucket.need_date);
        }
    }
    let consumes = |sale: &DemandOccurrence| {
        policy(&index, &sale.node).is_some_and(|p| {
            let back = i64::from(p.forecast_consume_back_days);
            let forward = i64::from(p.forecast_consume_fwd_days);
            buckets[&sale.node]
                .iter()
                .any(|&date| (-back..=forward).contains(&(date - sale.need_date).num_days()))
        })
    };
    let expired: BTreeSet<_> = sales()
        .filter(|sale| !sale.fulfilled_qty.is_zero() && !consumes(sale))
        .map(|sale| &sale.demand)
        .collect();
    let kept = sales().filter(|sale| {
        !sale.quantity.is_zero() || !sale.fulfilled_qty.is_zero() && !expired.contains(&sale.demand)
    });
    within(kept, forecasts, policies, horizon)
        .into_iter()
        .map(|row| {
            let mut row = row.clone();
            if expired.contains(&row.demand) {
                row.fulfilled_qty = Decimal::ZERO;
            }
            row
        })
        .collect()
}

/// Applies the date rules of [demands] without a check of the shipped units.
///
/// Extraction uses it, because its query has already checked them. The rows
/// can be owned or borrowed.
pub fn within<T: Borrow<DemandOccurrence>>(
    sales: impl IntoIterator<Item = T>,
    forecasts: impl IntoIterator<Item = T>,
    policies: &[ItemPlanningPolicy],
    horizon: NaiveDate,
) -> Vec<T> {
    let policies = index(policies);
    // A missing policy has no days back. Validation reports it.
    let near = |row: &DemandOccurrence| {
        let back = policy(&policies, &row.node).map_or(0, |p| p.forecast_consume_back_days);
        (row.need_date - horizon).num_days() <= i64::from(back)
    };
    let (mut rows, later): (Vec<T>, Vec<T>) = sales
        .into_iter()
        .partition(|sale| sale.borrow().need_date <= horizon);
    let mut nodes: BTreeSet<_> = later.iter().map(|sale| &sale.borrow().node).collect();
    let mut forecasted = BTreeSet::new();
    let mut buckets = Vec::new();
    for bucket in forecasts {
        let row = bucket.borrow();
        if row.quantity.is_zero() || !near(row) {
            continue;
        }
        if row.need_date <= horizon
            && let Some(node) = nodes.take(&row.node)
        {
            forecasted.insert(node.clone());
        }
        buckets.push(bucket);
    }
    drop(nodes);
    rows.extend(buckets);
    rows.extend(later.into_iter().filter(|sale| {
        let sale = sale.borrow();
        forecasted.contains(&sale.node) && near(sale)
    }));
    rows
}
