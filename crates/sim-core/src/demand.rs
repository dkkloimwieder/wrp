//! Average daily demand of each item, for the item settings in days.

use std::collections::{BTreeMap, BTreeSet};

use mrp_core::{ExtKey, NodeKey};
use rust_decimal::{Decimal, RoundingStrategy};

use crate::input::PlanningInputs;
use crate::item_settings::{ItemContext, Supply};
use crate::settings::RunSettings;
use crate::{SimError, error};

/// Decimal places of a quantity.
const QUANTITY_SCALE: u32 = 6;
/// A division can leave a rest in the last digits, which must not round up to one more unit.
const EXACT_SCALE: u32 = 9;

/// The average daily demand of each item and site in one condition.
///
/// Every policy uses the same values.
#[derive(Debug, Clone, Default)]
pub struct AverageDemand {
    /// Simulated days, warm-up included.
    days: u64,
    places: BTreeMap<NodeKey, Need>,
    /// Items that somebody sells or uses in parts of a unit. An item with whole units is not one.
    fractional: BTreeSet<ExtKey>,
}

/// Units that one item and site needs in all simulated days.
#[derive(Debug, Clone, Default)]
struct Need {
    /// Units of the common pool. Safety stock and reorder points belong to it.
    common: Decimal,
    /// Units of all other pools. Only the parts of the item count them.
    other: Decimal,
    /// Whether another pool has a sale on any date.
    other_pool: bool,
}

pub(crate) fn in_range(value: Option<Decimal>) -> Result<Decimal, SimError> {
    value.ok_or_else(|| error::arithmetic_overflow("quantity"))
}

/// Rounds a quantity half-up to the places of a stored quantity.
pub(crate) fn round_quantity(value: Decimal) -> Decimal {
    value.round_dp_with_strategy(QUANTITY_SCALE, RoundingStrategy::MidpointAwayFromZero)
}

/// Rounds a calculated quantity up to a whole one.
pub(crate) fn round_up(value: Decimal) -> Decimal {
    let exact = value.round_dp_with_strategy(EXACT_SCALE, RoundingStrategy::MidpointAwayFromZero);
    exact.ceil().normalize()
}

impl Need {
    fn add(&mut self, common: Decimal, other: Decimal) -> Result<(), SimError> {
        self.common = in_range(self.common.checked_add(common))?;
        self.other = in_range(self.other.checked_add(other))?;
        Ok(())
    }
}

impl AverageDemand {
    /// Returns the average units of one day in the common pool, rounded to six places.
    #[must_use]
    pub fn daily(&self, node: &NodeKey) -> Decimal {
        let days = Decimal::from(self.days.max(1));
        let need = self.places.get(node).map(|need| need.common / days);
        round_quantity(need.unwrap_or_default()).normalize()
    }

    /// Whether the item has whole units, or everybody sells and uses it in whole units.
    #[must_use]
    pub fn is_whole(&self, item: &ExtKey) -> bool {
        !self.fractional.contains(item)
    }

    /// Whether somebody needs the item in the simulated days.
    pub(crate) fn is_needed(&self, node: &NodeKey) -> bool {
        let need = self.places.get(node);
        need.is_some_and(|need| need.common > Decimal::ZERO || need.other > Decimal::ZERO)
    }

    /// Whether only the common pool needs the item, and it needs some units.
    pub(crate) fn is_only_common(&self, node: &NodeKey) -> bool {
        let need = self.places.get(node);
        need.is_some_and(|need| need.common > Decimal::ZERO && !need.other_pool)
    }

    /// Returns the average units of these days. A whole demand is rounded up to whole units.
    pub(crate) fn units(&self, node: &NodeKey, days: u64) -> Result<Decimal, SimError> {
        let Some(need) = self.places.get(node) else {
            return Ok(Decimal::ZERO);
        };
        let units = in_range(need.common.checked_mul(days.into()))?;
        let units = in_range(units.checked_div(self.days.into()))?;
        Ok(if self.is_whole(&node.item_id) {
            round_up(units)
        } else {
            round_quantity(units)
        })
    }
}

/// Calculates the average demand over all simulated days.
///
/// The inputs have the changes of the condition and the stored item settings. The open
/// sales with a need date in the simulated days count, warm-up included. A forecast does
/// not count. The preferred source of each item passes its need on to the parts, with the
/// stored yield and allowance.
///
/// The demand of an item is whole if its unit type has whole units. It is also whole if all
/// its sales are whole, and each BOM uses whole units of it without the allowance.
///
/// # Errors
///
/// Returns an error if a quantity is too large.
pub fn average_demand(
    inputs: &PlanningInputs,
    context: &ItemContext,
    settings: &RunSettings,
) -> Result<AverageDemand, SimError> {
    let snapshot = &inputs.snapshot;
    let place = |item: &ExtKey, site: &ExtKey| NodeKey {
        item_id: item.clone(),
        site_location_id: site.clone(),
    };
    let isolated = snapshot.policies.iter().filter(|row| row.pool_isolated);
    let isolated: BTreeSet<_> = isolated
        .map(|row| (&row.item_id, &row.site_location_id))
        .collect();
    let end = settings.end_date();
    let mut fractional = context.fractional().clone();
    let mut places = BTreeMap::<_, Need>::new();
    for sale in &inputs.opening.sales {
        let node = &sale.node;
        if !sale.quantity.fract().is_zero() {
            fractional.insert(node.item_id.clone());
        }
        let need = places
            .entry(place(&node.item_id, &node.site_location_id))
            .or_default();
        let common = node.demand_pool_id == snapshot.common_pool_id;
        need.other_pool |= !common;
        if sale.need_date < settings.start_date || end.is_some_and(|end| sale.need_date >= end) {
            continue;
        }
        if common {
            need.add(sale.quantity, Decimal::ZERO)?;
        } else {
            need.add(Decimal::ZERO, sale.quantity)?;
        }
    }
    for (node, supply) in context.supplies() {
        let Some(need) = places.get(node).cloned() else {
            continue;
        };
        match supply {
            Supply::Buy => {}
            // A transfer keeps the pool.
            Supply::Transfer { origin } => {
                let from = places.entry(origin.clone()).or_default();
                from.add(need.common, need.other)?;
                from.other_pool |= need.other_pool;
            }
            Supply::Make { yield_pct, parts } => {
                for (part, quantity) in parts {
                    let units = |need: Decimal| {
                        let started = need.checked_mul(Decimal::ONE_HUNDRED);
                        let started = started.and_then(|units| units.checked_div(*yield_pct));
                        in_range(started.and_then(|units| units.checked_mul(*quantity)))
                    };
                    let (common, other) = (units(need.common)?, units(need.other)?);
                    let used = places.entry(part.clone()).or_default();
                    // Only an isolated part keeps the pool of its parent.
                    if isolated.contains(&(&part.item_id, &part.site_location_id)) {
                        used.add(common, other)?;
                        used.other_pool |= need.other_pool;
                    } else {
                        used.add(in_range(common.checked_add(other))?, Decimal::ZERO)?;
                    }
                }
            }
        }
    }
    for item in snapshot.whole_items() {
        fractional.remove(item);
    }
    Ok(AverageDemand {
        days: settings.simulated_days().max(1),
        places,
        fractional,
    })
}
