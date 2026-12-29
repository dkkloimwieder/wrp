//! Changes of a condition in the planning inputs and in the factory.
//!
//! They are real, and the planner knows them.

use std::collections::BTreeMap;
use std::sync::Arc;

use mrp_core::SourceType;
use rust_decimal::{Decimal, RoundingStrategy};

use crate::input::{CaseStart, FactoryData, PlanningInputs};
use crate::item_settings::{ItemContext, planned_forecast};
use crate::random::{EventType, Trial, draw};
use crate::settings::{Change, Condition, OrdersFrom, Policy, RunSettings};
use crate::world::OpenSale;
use crate::{SimError, error};

/// Applies the lead times, the setup times and the sales of a condition.
///
/// The seed decides which sales lines get one more unit.
///
/// # Errors
///
/// Returns an error if a changed value is too large.
pub fn apply(
    inputs: &mut PlanningInputs,
    condition: &Condition,
    seed: u64,
) -> Result<(), SimError> {
    let snapshot = &mut inputs.snapshot;
    for source in &mut snapshot.sources {
        if let Some(change) = lead_time(condition, source.source_type) {
            source.lead_time_days = change.days(source.lead_time_days);
        }
    }
    if let Some(factor) = factor(condition.setup_time) {
        // MRP uses the setup in days for a lot and the seconds for the hours of a day.
        let days = snapshot.sources.iter_mut();
        let days = days.filter_map(|source| source.lead_time_fixed_days.as_mut());
        let routes = snapshot.capacity.iter_mut();
        let steps = routes.flat_map(|capacity| capacity.routes.values_mut().flatten());
        for setup in days.chain(steps.map(|step| &mut step.setup_s)) {
            *setup = times(*setup, factor, "setup time")? / Decimal::ONE_HUNDRED;
        }
    }
    if let Some(factor) = factor(condition.sales_qty) {
        let whole = inputs.snapshot.whole_items();
        // Both lists have the same lines, so a line gets the same quantity in both.
        let opening = inputs.opening.sales.iter_mut();
        let opening = opening.map(|row| (&row.durable_key, &row.node, &mut row.quantity));
        let sales = inputs.sales.iter_mut();
        let sales = sales.map(|row| (&row.durable_key, &row.node, &mut row.quantity));
        for (key, node, quantity) in opening.chain(sales) {
            let whole = whole.contains(&node.item_id);
            *quantity = sales_quantity(key, *quantity, whole, factor, seed)?;
        }
    }
    Ok(())
}

/// Only sales quantities can change the rows used by the charts.
pub(crate) fn chart_sales<'a>(
    sales: &'a [OpenSale],
    condition: &Condition,
    whole: &std::collections::BTreeSet<&mrp_core::ExtKey>,
    seed: u64,
) -> Result<std::borrow::Cow<'a, [OpenSale]>, SimError> {
    let Some(factor) = factor(condition.sales_qty) else {
        return Ok(std::borrow::Cow::Borrowed(sales));
    };
    let mut changed = sales.to_vec();
    for sale in &mut changed {
        sale.quantity = sales_quantity(
            &sale.durable_key,
            sale.quantity,
            whole.contains(&sale.node.item_id),
            factor,
            seed,
        )?;
    }
    Ok(std::borrow::Cow::Owned(changed))
}

/// Returns the factory of a condition. Without a change, it is the stored one.
///
/// # Errors
///
/// Returns an error if a changed setup time is too long.
pub fn factory(
    stored: &Arc<FactoryData>,
    condition: &Condition,
) -> Result<Arc<FactoryData>, SimError> {
    let Some(factor) = factor(condition.setup_time) else {
        return Ok(Arc::clone(stored));
    };
    let mut factory = FactoryData::clone(stored);
    let schedule = &mut factory.schedule;
    let steps = schedule.operations.values_mut().flatten();
    let steps = steps.map(|step| &mut step.base_setup_s);
    let changes = schedule.setup_matrix.iter_mut().map(|row| &mut row.setup_s);
    for seconds in steps.chain(changes) {
        *seconds = whole_seconds(*seconds, factor)?;
    }
    Ok(Arc::new(factory))
}

/// Returns the warnings about conditions without the expected effect.
///
/// The cases name the inputs of each policy, and `stored` is the factory without a change.
#[must_use]
pub fn warnings(
    settings: &RunSettings,
    cases: &[CaseStart],
    bases: &[Arc<PlanningInputs>],
    context: &ItemContext,
    stored: &FactoryData,
) -> Vec<String> {
    // Every extraction has the same sources and the same sales.
    let Some(base) = bases.first() else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    let mut hides_sales = false;
    let mut no_effect = |label: &str, reason: &str| {
        let text = format!("{label} changes nothing in at least one condition, because {reason}.");
        if !warnings.contains(&text) {
            warnings.push(text);
        }
    };
    let moves = |source_type, change: Option<Change<u32>>| {
        let Some(change) = change.filter(|change| !is_zero(change)) else {
            return true;
        };
        let sources = base.snapshot.sources.iter();
        let mut days = sources
            .filter(|source| source.source_type == source_type)
            .map(|source| source.lead_time_days);
        days.any(|days| change.days(days) != days)
    };
    for condition in &settings.conditions {
        if !moves(SourceType::Buy, condition.supplier_lead_time_days) {
            no_effect(
                "Supplier lead time",
                "no purchase source gets another value",
            );
        }
        if !moves(SourceType::Transfer, condition.transfer_days) {
            no_effect("Transfer time", "no transfer source gets another value");
        }
        if condition.setup_time.is_some_and(|change| !is_zero(&change)) {
            let mut steps = stored.schedule.operations.values().flatten();
            let changeovers = !stored.schedule.setup_matrix.is_empty();
            if !changeovers && steps.all(|step| step.base_setup_s == 0) {
                no_effect("Setup time", "no operation gets another value");
            }
        }
        if let Some(factor) = factor(condition.sales_qty)
            && factor != Decimal::ONE_HUNDRED
        {
            let whole = base.snapshot.whole_items();
            let mut sales = base.opening.sales.iter();
            let differs = |row: &OpenSale| {
                let whole = whole.contains(&row.node.item_id);
                let key = &row.durable_key;
                let changed = sales_quantity(key, row.quantity, whole, factor, settings.seed);
                !changed.is_ok_and(|changed| changed == row.quantity)
            };
            if !sales.any(differs) {
                no_effect("Sales quantity", "no open sale gets another value");
            }
        }
        if let Some(days) = condition.known_days() {
            let start = settings.start_date;
            let mut sales = base.opening.sales.iter();
            if sales.any(|row| (row.need_date - start).num_days() > i64::from(days)) {
                hides_sales = true;
            } else {
                let reason = "every open sale is known from the start";
                no_effect("Notice of sales", reason);
            }
        }
    }
    let plans_forecast = |start: &CaseStart| {
        let policy = settings.policies.get(start.case.policy);
        let inputs = policy.zip(bases.get(start.base));
        inputs.is_some_and(|(policy, base)| has_forecast(base, policy, context, settings))
    };
    if hides_sales && !cases.iter().all(plans_forecast) {
        let reason = match settings.orders_from {
            OrdersFrom::Live | OrdersFrom::DataSet => "At least one policy has no forecast.",
            OrdersFrom::Generated => "Generated orders have no forecast.",
        };
        warnings.push(format!(
            "{reason} With Notice of sales, MRP then orders too late for each lead time that is \
             longer than the notice."
        ));
    }
    warnings
}

/// Returns whether a plan of the policy uses a forecast.
///
/// The change of the forecast in the item settings counts. As in MRP, a bucket is too old if it
/// lies before the date of the plan minus the consumption days back of its item.
fn has_forecast(
    base: &PlanningInputs,
    policy: &Policy,
    context: &ItemContext,
    settings: &RunSettings,
) -> bool {
    let rows = base.snapshot.policies.iter();
    let back: BTreeMap<_, _> = rows
        .map(|row| {
            let node = (&row.item_id, &row.site_location_id);
            (node, i64::from(row.forecast_consume_back_days))
        })
        .collect();
    base.forecasts.iter().any(|bucket| {
        let node = (&bucket.node.item_id, &bucket.node.site_location_id);
        let back = back.get(&node).copied().unwrap_or(0);
        (settings.start_date - bucket.need_date).num_days() <= back
            && planned_forecast(bucket, policy, context) > Decimal::ZERO
    })
}

fn is_zero<T>(change: &Change<T>) -> bool {
    matches!(change, Change::Percent(percent) if percent.is_zero())
}

/// Returns the change of the lead time for the sources of one type.
fn lead_time(condition: &Condition, source_type: SourceType) -> Option<Change<u32>> {
    match source_type {
        SourceType::Buy => condition.supplier_lead_time_days,
        SourceType::Transfer => condition.transfer_days,
        SourceType::Make => None,
    }
}

/// Returns the new value in percent of the stored one.
fn factor(change: Option<Change<Decimal>>) -> Option<Decimal> {
    match change {
        Some(Change::Percent(percent)) => Some((Decimal::ONE_HUNDRED + percent).max(Decimal::ZERO)),
        // The rules refuse a value for all rows.
        Some(Change::Set(_)) | None => None,
    }
}

fn times(value: Decimal, factor: Decimal, name: &'static str) -> Result<Decimal, SimError> {
    let product = value.checked_mul(factor);
    product.ok_or_else(|| error::arithmetic_overflow(name))
}

/// Rounds up, as the extraction does with the stored setup time.
fn whole_seconds(seconds: u64, factor: Decimal) -> Result<u64, SimError> {
    let seconds = times(seconds.into(), factor, "setup time")? / Decimal::ONE_HUNDRED;
    let seconds = u64::try_from(seconds.ceil());
    seconds.map_err(|_| error::arithmetic_overflow("setup time"))
}

/// Returns the changed open quantity of a sales line.
///
/// The answer is whole for an item with whole units, and also if the stored quantity is
/// whole. Its fraction is then the probability of one more unit. The position of a line does
/// not depend on the factor, so a higher factor never gives less.
fn sales_quantity(
    key: &str,
    quantity: Decimal,
    whole: bool,
    factor: Decimal,
    seed: u64,
) -> Result<Decimal, SimError> {
    /// A percent has at most four decimal places, so this many parts of a unit are exact.
    const PARTS: u64 = 1_000_000;
    // The line shipped before the start.
    if quantity.is_zero() {
        return Ok(quantity);
    }
    let product = times(quantity, factor, "sales quantity")?;
    if !whole && !quantity.is_integer() {
        let changed = product / Decimal::ONE_HUNDRED;
        let changed = changed.round_dp_with_strategy(6, RoundingStrategy::MidpointAwayFromZero);
        return Ok(changed.max(Decimal::new(1, 6)));
    }
    let rest = product % Decimal::ONE_HUNDRED;
    let whole = (product - rest) / Decimal::ONE_HUNDRED;
    let parts = u64::try_from((rest * Decimal::from(10_000)).trunc())
        .map_err(|_| error::arithmetic_overflow("sales quantity"))?;
    // All trials have the same sales.
    let trial = Trial { seed, number: 0 };
    let more = draw(trial, EventType::SalesQuantity, &[key], 0, 0).chance(parts, PARTS);
    Ok((whole + Decimal::from(u8::from(more))).max(Decimal::ONE))
}
