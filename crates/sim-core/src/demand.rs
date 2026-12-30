//! The need that sales give each item and its parts, and the average demand of a day.

use std::collections::{BTreeMap, BTreeSet};

use std::sync::Arc;

use mrp_core::{ExtKey, NodeKey, PlanningSnapshot};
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
    places: Arc<BTreeMap<NodeKey, Need>>,
    /// Items that somebody sells or uses in parts of a unit. An item with whole units is not one.
    fractional: Arc<BTreeSet<ExtKey>>,
}

/// Units that one item and site needs in some days.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Need {
    /// Units of the common pool. Safety stock and reorder points belong to it.
    pub common: Decimal,
    /// Units of all other pools. Only the parts of the item count them.
    pub other: Decimal,
    /// Whether another pool has a sale on any date.
    pub other_pool: bool,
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
    /// Adds units of the common pool and of all other pools.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    pub fn add(&mut self, common: Decimal, other: Decimal) -> Result<(), SimError> {
        self.common = in_range(self.common.checked_add(common))?;
        self.other = in_range(self.other.checked_add(other))?;
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.common.is_zero() && self.other.is_zero() && !self.other_pool
    }
}

/// How an item passes its need on.
#[derive(Debug, Clone)]
enum Passes {
    /// To nobody, because a vendor sends the item or nobody does.
    Nothing,
    /// To the sending site.
    Origin(usize),
    /// To the parts of the started units.
    Parts {
        /// Good units of 100 started units.
        yield_pct: Decimal,
        parts: Vec<PartNeed>,
    },
}

#[derive(Debug, Clone)]
struct PartNeed {
    position: usize,
    /// Units for one started unit, with the allowance.
    quantity: Decimal,
    /// Whether the part keeps the pool of its parent.
    isolated: bool,
}

/// How the need of each item reaches its parts.
///
/// The preferred source of each item passes its need on, with the stored yield and allowance.
/// A phantom gets no need, because its parts belong to its parent.
#[derive(Debug, Clone, Default)]
pub struct NeedPaths {
    /// Every item comes before its parts.
    nodes: Vec<NodeKey>,
    positions: BTreeMap<NodeKey, usize>,
    passes: Vec<Passes>,
}

impl NeedPaths {
    /// Builds the paths of the stored data.
    #[must_use]
    pub fn new(snapshot: &PlanningSnapshot, context: &ItemContext) -> Self {
        let isolated = snapshot.policies.iter().filter(|row| row.pool_isolated);
        let isolated: BTreeSet<_> = isolated
            .map(|row| (&row.item_id, &row.site_location_id))
            .collect();
        let mut paths = Self::default();
        for (node, _) in context.supplies() {
            paths.position_of(node);
        }
        for (position, (_, supply)) in context.supplies().iter().enumerate() {
            let passes = match supply {
                Supply::Buy => Passes::Nothing,
                Supply::Transfer { origin } => Passes::Origin(paths.position_of(origin)),
                Supply::Make { yield_pct, parts } => {
                    let parts = parts.iter().map(|(part, quantity)| PartNeed {
                        position: paths.position_of(part),
                        quantity: *quantity,
                        isolated: isolated.contains(&(&part.item_id, &part.site_location_id)),
                    });
                    Passes::Parts {
                        yield_pct: *yield_pct,
                        parts: parts.collect(),
                    }
                }
            };
            paths.passes[position] = passes;
        }
        paths
    }

    // An item without a source comes after all others, so it is never before its parents.
    fn position_of(&mut self, node: &NodeKey) -> usize {
        if let Some(position) = self.positions.get(node) {
            return *position;
        }
        let position = self.nodes.len();
        self.nodes.push(node.clone());
        self.positions.insert(node.clone(), position);
        self.passes.push(Passes::Nothing);
        position
    }

    /// Returns the items at their sites. Every item comes before its parts.
    #[must_use]
    pub fn nodes(&self) -> &[NodeKey] {
        &self.nodes
    }

    /// Returns the position of an item in [Self::nodes].
    ///
    /// Absent means that it has no source and that no BOM uses it.
    #[must_use]
    pub fn position(&self, node: &NodeKey) -> Option<usize> {
        self.positions.get(node).copied()
    }

    /// Returns the positions that get a need from the item at this position.
    ///
    /// # Panics
    ///
    /// Panics if the position is not in [Self::nodes].
    pub fn uses(&self, position: usize) -> impl Iterator<Item = usize> {
        let (origin, parts) = match &self.passes[position] {
            Passes::Nothing => (None, &[][..]),
            Passes::Origin(origin) => (Some(*origin), &[][..]),
            Passes::Parts { parts, .. } => (None, parts.as_slice()),
        };
        origin
            .into_iter()
            .chain(parts.iter().map(|part| part.position))
    }

    /// Adds the need of each item to its parts, down through all levels.
    ///
    /// Give one need for each entry of [Self::nodes], with the sales only.
    ///
    /// # Errors
    ///
    /// Returns an error if a quantity is too large.
    ///
    /// # Panics
    ///
    /// Panics if the number of needs is wrong.
    pub fn pass_on(&self, needs: &mut [Need]) -> Result<(), SimError> {
        assert_eq!(
            needs.len(),
            self.nodes.len(),
            "each item must have one entry for its need"
        );
        for (position, passes) in self.passes.iter().enumerate() {
            let need = &needs[position];
            if need.is_empty() {
                continue;
            }
            match passes {
                Passes::Nothing => {}
                // A transfer keeps the pool.
                Passes::Origin(origin) => {
                    let need = need.clone();
                    let from = &mut needs[*origin];
                    from.add(need.common, need.other)?;
                    from.other_pool |= need.other_pool;
                }
                Passes::Parts { yield_pct, parts } => {
                    let common = started(need.common, *yield_pct)?;
                    let other = started(need.other, *yield_pct)?;
                    let other_pool = need.other_pool;
                    for part in parts {
                        let common = in_range(common.checked_mul(part.quantity))?;
                        let other = in_range(other.checked_mul(part.quantity))?;
                        let used = &mut needs[part.position];
                        // Only an isolated part keeps the pool of its parent.
                        if part.isolated {
                            used.add(common, other)?;
                            used.other_pool |= other_pool;
                        } else {
                            used.add(in_range(common.checked_add(other))?, Decimal::ZERO)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Returns the units that start for good units of the item at this position.
    ///
    /// A purchase and a transfer start as many units as they give.
    ///
    /// # Errors
    ///
    /// Returns an error if the quantity is too large.
    ///
    /// # Panics
    ///
    /// Panics if the position is not in [Self::nodes].
    pub fn started(&self, position: usize, good: Decimal) -> Result<Decimal, SimError> {
        match &self.passes[position] {
            Passes::Parts { yield_pct, .. } => started(good, *yield_pct),
            Passes::Nothing | Passes::Origin(_) => Ok(good),
        }
    }
}

fn started(good: Decimal, yield_pct: Decimal) -> Result<Decimal, SimError> {
    let started = good.checked_mul(Decimal::ONE_HUNDRED);
    in_range(started.and_then(|units| units.checked_div(yield_pct)))
}

impl AverageDemand {
    /// Returns total input demand from all pools, including dependent demand and warm-up.
    /// A missing sum means the optional recording would overflow.
    pub fn totals(&self) -> impl Iterator<Item = (&NodeKey, Option<Decimal>)> {
        self.places
            .iter()
            .filter(|(_, n)| n.common > Decimal::ZERO || n.other > Decimal::ZERO)
            .map(|(k, n)| (k, n.common.checked_add(n.other)))
    }

    /// Returns the average units of one day in the common pool, not rounded.
    pub(crate) fn of_day(&self, node: &NodeKey) -> Decimal {
        let days = Decimal::from(self.days.max(1));
        let need = self.places.get(node).map(|need| need.common / days);
        need.unwrap_or_default()
    }

    /// Returns the average units of one day in the common pool, rounded to six places.
    #[must_use]
    pub fn daily(&self, node: &NodeKey) -> Decimal {
        round_quantity(self.of_day(node)).normalize()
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
    let paths = NeedPaths::new(snapshot, context);
    let mut needs = vec![Need::default(); paths.nodes().len()];
    // An item without a source keeps only the need of its sales.
    places.retain(|node, need| match paths.position(node) {
        Some(position) => {
            needs[position] = std::mem::take(need);
            false
        }
        None => true,
    });
    paths.pass_on(&mut needs)?;
    let needs = paths.nodes().iter().cloned().zip(needs);
    places.extend(needs.filter(|(_, need)| !need.is_empty()));
    for item in snapshot.whole_items() {
        fractional.remove(item);
    }
    Ok(AverageDemand {
        days: settings.simulated_days().max(1),
        places: places.into(),
        fractional: fractional.into(),
    })
}

#[test]
fn repeated_demand_shares_the_item_data() {
    let item = ExtKey("part".into());
    let node = NodeKey {
        item_id: item.clone(),
        site_location_id: ExtKey("site".into()),
    };
    let demand = AverageDemand {
        days: 1,
        places: BTreeMap::from([(node.clone(), Need::default())]).into(),
        fractional: BTreeSet::from([item.clone()]).into(),
    };
    let copy = demand.clone();
    assert!(std::ptr::eq(&demand.places[&node], &copy.places[&node]));
    assert!(std::ptr::eq(
        demand.fractional.get(&item).unwrap(),
        copy.fractional.get(&item).unwrap()
    ));
}
