//! Positive lot feasibility and deterministic order splitting under MRP section 4.1.
//!
//! Lot limits apply to units started. Needs and supplies are in good units.
//! Only this module converts between the two with the product of the operation yields.
//!
//! For an item with whole units, the units started round up and the good units of each
//! order round down to a whole number. So a split of such an item begins with the good
//! units. Splitting the units started would cover too little.

use rust_decimal::Decimal;

use crate::qty::{
    ceil_ratio, ceil_to_multiple, checked_add, checked_mul, checked_sub, floor_to_multiple,
    good_output,
};
use crate::{ItemSource, PlanError, error};

/// Maximum number of lots due for one item at one site on one day across all pools.
pub const MAX_LOTS_PER_DAY: usize = 100_000;

/// Units to start, a separate type from good units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct StartQty(Decimal);

impl StartQty {
    /// Marks a base unit quantity as units started.
    pub fn new(units: Decimal) -> Self {
        Self(units)
    }

    /// Returns the units started in base units.
    pub fn units(self) -> Decimal {
        self.0
    }
}

/// One order size in both units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lot {
    /// Units started.
    pub start: Decimal,
    /// Good units expected from the start quantity.
    pub good: Decimal,
}

/// Unsplit quantity of a reorder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReorderTarget {
    /// One batch of the fixed order quantity.
    Starts(StartQty),
    /// Good units up to the maximum stock.
    Good(Decimal),
}

impl ReorderTarget {
    /// Returns the units to start at a source.
    ///
    /// # Errors
    ///
    /// Returns an overflow error if the converted quantity is out of range.
    pub fn starts(self, bounds: &LotBounds) -> Result<StartQty, PlanError> {
        match self {
            Self::Starts(units) => Ok(units),
            Self::Good(units) => bounds.starts_for(units),
        }
    }
}

/// Validated order quantities for one source, in base units started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LotBounds {
    lower: Decimal,
    upper: Option<Decimal>,
    multiple: Option<Decimal>,
    yield_pct: Decimal,
    whole_units: bool,
    // Only for an item with whole units and a yield below 100. All others split the starts.
    whole_good: Option<WholeGood>,
    due_days: usize,
}

/// Whole good units of the smallest and of the largest order of a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WholeGood {
    least: Decimal,
    most: Option<Decimal>,
}

// The whole quantity keeps its scale, which is part of the serialized result.
fn good_units(start: Decimal, yield_pct: Decimal, whole_units: bool) -> Result<Decimal, PlanError> {
    if yield_pct == Decimal::ONE_HUNDRED {
        return Ok(start);
    }
    good_output(start, yield_pct, Decimal::ONE_HUNDRED, whole_units)
}

fn starts_for(good: Decimal, yield_pct: Decimal, whole_units: bool) -> Result<StartQty, PlanError> {
    if yield_pct == Decimal::ONE_HUNDRED {
        return Ok(StartQty(good));
    }
    let start = ceil_ratio(good, Decimal::ONE_HUNDRED, yield_pct)?;
    // Whole numbers have at most six places, so the second rounding stays exact.
    Ok(StartQty(if whole_units { start.ceil() } else { start }))
}

impl ItemSource {
    /// Returns the units to start for a need in good units, rounded up to six places.
    ///
    /// For an item with whole units, they round up to a whole number.
    ///
    /// # Errors
    ///
    /// Returns an overflow error if the result is out of range.
    pub fn starts_for(&self, good: Decimal) -> Result<StartQty, PlanError> {
        starts_for(good, self.item_yield(), self.whole_units)
    }

    /// Returns the good units expected from a start quantity, rounded up to six places.
    ///
    /// For an item with whole units, they round down to a whole number.
    ///
    /// # Errors
    ///
    /// Returns an overflow error if the result is out of range.
    pub fn good_units(&self, start: Decimal) -> Result<Decimal, PlanError> {
        good_units(start, self.item_yield(), self.whole_units)
    }
}

/// Size of a split before allocating quantities or placing any lots.
pub(crate) struct SplitSize {
    minimum: Decimal,
    total: Decimal,
    batch_len: usize,
    batches: usize,
}

impl SplitSize {
    pub(crate) fn count(&self) -> usize {
        self.batch_len.saturating_mul(self.batches)
    }
}

/// Validates one source before netting, even if it will have no shortage.
///
/// An [infeasible lot error](PlanError::is_infeasible_lot) identifies the source. For an
/// item with whole units, the largest order must give at least one good unit.
pub fn validate(source: &ItemSource) -> Result<LotBounds, PlanError> {
    validate_constraints(source)?;
    let min = source.min_order_qty;
    let max = source.max_order_qty;
    let multiple = source.order_multiple;
    let infeasible = || error::infeasible_lot(source.id.clone());

    let (lower, upper) = if let Some(m) = multiple {
        let upper = max.map(|cap| floor_to_multiple(cap, m)).transpose()?;
        // U is a multiple, so U >= min and U > 0 imply U >= L+.
        // Check first in case rounding an infeasible minimum up would overflow.
        if upper.is_some_and(|u| u.is_zero() || u < min) {
            return Err(infeasible());
        }
        (m.max(ceil_to_multiple(min, m)?), upper)
    } else {
        (min, max)
    };

    let whole_good = if source.whole_units && source.item_yield() != Decimal::ONE_HUNDRED {
        let most = upper.map(|units| source.good_units(units)).transpose()?;
        if let Some(units) = upper.filter(|_| most.is_some_and(|good| good.is_zero())) {
            return Err(error::no_good_unit(source, units, None));
        }
        let least = source.good_units(lower)?;
        Some(WholeGood { least, most })
    } else {
        None
    };
    Ok(LotBounds {
        lower,
        upper,
        multiple,
        yield_pct: source.item_yield(),
        whole_units: source.whole_units,
        whole_good,
        due_days: 1,
    })
}

/// Rejects a fixed batch if one of its orders gives no whole good unit.
///
/// A batch that is too large to split is no fault here, because no plan may need it.
pub(crate) fn validate_batch(source: &ItemSource, fixed: Decimal) -> Result<(), PlanError> {
    let Ok(bounds) = validate(source) else {
        // The check of the source has its own message.
        return Ok(());
    };
    if bounds.whole_good.is_some()
        && let Ok(lots) = bounds.batch(StartQty(fixed))
        && let Some(lot) = lots.iter().find(|lot| lot.good.is_zero())
    {
        return Err(error::no_good_unit(source, lot.start, Some(fixed)));
    }
    Ok(())
}

// Section 3.1 also constrains inactive sources, even when no lot will be split.
pub(crate) fn validate_constraints(source: &ItemSource) -> Result<(), PlanError> {
    if source.min_order_qty < Decimal::ZERO
        || source
            .max_order_qty
            .is_some_and(|cap| cap <= Decimal::ZERO || cap < source.min_order_qty)
        || source.order_multiple.is_some_and(|m| m <= Decimal::ZERO)
    {
        return Err(error::infeasible_lot(source.id.clone()));
    }
    if source.whole_units {
        for (field, value) in [
            ("min_order_qty", Some(source.min_order_qty)),
            ("max_order_qty", source.max_order_qty),
            ("order_multiple", source.order_multiple),
        ] {
            if let Some(value) = value.filter(|value| !value.is_integer()) {
                let record = format_args!("source {}", source.id.0);
                return Err(error::fraction(field, value, &source.item_id, record));
            }
        }
    }
    Ok(())
}

impl LotBounds {
    // Bound the allocation for a trial before assigning its lots to dates.
    // The exact count across all pools is checked after dating the orders.
    pub(crate) fn for_days(self, days: usize) -> Self {
        Self {
            due_days: days.max(1),
            ..self
        }
    }

    fn check_count(&self, count: usize) -> Result<usize, PlanError> {
        if count.div_ceil(self.due_days) > MAX_LOTS_PER_DAY {
            return Err(error::lot_limit_exceeded(MAX_LOTS_PER_DAY, count));
        }
        Ok(count)
    }

    /// Returns the effective minimum, possibly zero without an order multiple.
    pub fn lower(&self) -> Decimal {
        self.lower
    }

    /// Returns the largest allowed lot, or `None` for an uncapped source.
    pub fn upper(&self) -> Option<Decimal> {
        self.upper
    }

    /// Returns the units to start for a need in good units, rounded up to six places.
    ///
    /// For an item with whole units, they round up to a whole number.
    ///
    /// # Errors
    ///
    /// Returns an overflow error if the result is out of range.
    pub fn starts_for(&self, good: Decimal) -> Result<StartQty, PlanError> {
        starts_for(good, self.yield_pct, self.whole_units)
    }

    fn lot(&self, start: Decimal) -> Result<Lot, PlanError> {
        Ok(Lot {
            start,
            good: good_units(start, self.yield_pct, self.whole_units)?,
        })
    }

    /// Splits a need in good units into the fewest feasible lots.
    pub(crate) fn lots_for(&self, good: Decimal) -> Result<Vec<Lot>, PlanError> {
        let Some(whole) = &self.whole_good else {
            return self.split(self.starts_for(good)?);
        };
        let count = self.check_count(whole.count(good)?)?;
        let Some(most) = whole.most else {
            return Ok(vec![self.whole_lot(good)?]);
        };
        // As in split_fixed, reserve the minimum of each order and fill the first ones first.
        let minimum = checked_mul(count.into(), whole.least)?;
        let mut remaining = checked_sub(good.max(minimum), minimum)?;
        let capacity = checked_sub(most, whole.least)?;
        let mut lots = Vec::with_capacity(count);
        for _ in 0..count {
            let extra = remaining.min(capacity);
            lots.push(self.whole_lot(checked_add(whole.least, extra)?)?);
            remaining = checked_sub(remaining, extra)?;
        }
        if !remaining.is_zero() {
            return Err(error::internal_invariant(
                "whole lots must cover the order total",
            ));
        }
        Ok(lots)
    }

    // The smallest order with at least these whole good units.
    fn whole_lot(&self, good: Decimal) -> Result<Lot, PlanError> {
        let start = self.starts_for(good)?.0;
        let start = match self.multiple {
            None => start,
            Some(m) => ceil_to_multiple(start, m)?,
        };
        self.lot(start.max(self.lower))
    }

    /// Splits one fixed batch.
    pub(crate) fn batch(&self, batch: StartQty) -> Result<Vec<Lot>, PlanError> {
        self.split_fixed(batch, batch)
    }

    /// Repeats a fixed batch until its good units cover the need.
    pub(crate) fn batches_for(
        &self,
        good: Decimal,
        batch: StartQty,
    ) -> Result<Vec<Lot>, PlanError> {
        if self.whole_good.is_none() {
            return self.split_fixed(self.starts_for(good)?, batch);
        }
        let mut lots = self.batch(batch)?;
        let batches = whole_batches(&lots, good)?;
        let length = lots.len();
        lots.reserve_exact(within_limit(length.saturating_mul(batches))? - length);
        for _ in 1..batches {
            lots.extend_from_within(..length);
        }
        Ok(lots)
    }

    /// Returns the largest lot after reserving the minimum for all other lots.
    pub(crate) fn one_lot_for(&self, good: Decimal) -> Result<Vec<Lot>, PlanError> {
        if let Some(whole) = &self.whole_good {
            let count = whole.count(good)?;
            let reserved = checked_mul((count - 1).into(), whole.least)?;
            let first = checked_sub(good, reserved)?.max(whole.least);
            return Ok(vec![
                self.whole_lot(whole.most.map_or(first, |max| first.min(max)))?,
            ]);
        }
        let need = self.starts_for(good)?;
        let size = self.size(need, need)?;
        let extra = checked_sub(size.total, size.minimum)?;
        let first = checked_add(self.lower, extra)?;
        Ok(vec![
            self.lot(self.upper.map_or(first, |max| first.min(max)))?,
        ])
    }

    /// Returns the number of orders for a target, without a check of the limit.
    pub(crate) fn count_for(
        &self,
        target: ReorderTarget,
        batch: Option<StartQty>,
    ) -> Result<usize, PlanError> {
        if let (Some(whole), ReorderTarget::Good(good)) = (&self.whole_good, target) {
            return match batch {
                None => whole.count(good),
                Some(batch) => {
                    let lots = self.batch(batch)?;
                    Ok(lots.len().saturating_mul(whole_batches(&lots, good)?))
                }
            };
        }
        let need = target.starts(self)?;
        Ok(self.size(need, batch.unwrap_or(need))?.count())
    }

    /// Splits the units to start into the fewest feasible lots.
    ///
    /// The good units of all lots cover the need given to [Self::starts_for],
    /// because the good units of each lot round up. The last lots start a few
    /// millionths less, so that many lots do not add up these surpluses.
    ///
    /// Section 4.1 specifies only the total for a maximum without a multiple.
    /// Both capped cases reserve the minimum for each lot, then fill earlier
    /// lots first so the order is deterministic.
    ///
    /// # Errors
    /// Returns a [lot limit error](PlanError::is_lot_limit_exceeded) before
    /// allocating the output if the shortage requires more than 100,000 lots.
    /// Returns an [invariant error](PlanError::is_internal_invariant) for a
    /// zero or negative shortage or if lot capacity cannot cover the total.
    pub fn split(&self, need: StartQty) -> Result<Vec<Lot>, PlanError> {
        let mut lots = self.split_fixed(need, need)?;
        if self.yield_pct != Decimal::ONE_HUNDRED && self.multiple.is_none() {
            self.trim_rounding(&mut lots)?;
        }
        Ok(lots)
    }

    // Leave the good units that one lot with all units started would supply.
    fn trim_rounding(&self, lots: &mut Vec<Lot>) -> Result<(), PlanError> {
        let (mut start, mut good) = (Decimal::ZERO, Decimal::ZERO);
        for lot in &*lots {
            start = checked_add(start, lot.start)?;
            good = checked_add(good, lot.good)?;
        }
        let mut surplus = checked_sub(good, self.lot(start)?.good)?;
        let lower = self.lot(self.lower)?.good;
        for index in (0..lots.len()).rev() {
            if surplus <= Decimal::ZERO {
                break;
            }
            let good = lots[index].good;
            let target = checked_sub(good, surplus)?.max(lower);
            surplus = checked_sub(surplus, checked_sub(good, target)?)?;
            if target.is_zero() {
                // Only the smallest lot can be this small, and it is the last one.
                lots.truncate(index);
            } else if target < good {
                // The rounded start can give one millionth too much. One less never gives too little.
                let mut lot = self.lot(self.starts_for(target)?.0)?;
                if lot.good > target {
                    lot = self.lot(checked_sub(lot.start, Decimal::new(1, 6))?)?;
                }
                lots[index] = if lot.start < self.lower {
                    self.lot(self.lower)?
                } else {
                    lot
                };
            }
        }
        Ok(())
    }

    pub(crate) fn size(&self, need: StartQty, fixed: StartQty) -> Result<SplitSize, PlanError> {
        let (shortage, fixed) = (need.0, fixed.0);
        if fixed <= Decimal::ZERO {
            return Err(error::internal_invariant(
                "lot splitting requires a positive shortage",
            ));
        }
        let required = match self.multiple {
            None => fixed,
            Some(m) => ceil_to_multiple(fixed, m)?,
        };
        let count = match self.upper {
            Some(upper) => count_needed(fixed, upper)?,
            None => Decimal::ONE,
        };
        // The quotient's scale is part of the serialized lot quantities.
        let batch_len = usize::try_from(count).unwrap_or(usize::MAX);
        let minimum = checked_mul(count, self.lower)?;
        let total = required.max(minimum);
        let batches = if shortage <= total {
            1
        } else {
            usize::try_from(count_needed(shortage, total)?).unwrap_or(usize::MAX)
        };
        Ok(SplitSize {
            minimum,
            total,
            batch_len,
            batches,
        })
    }

    /// Checks one batch against the daily lot limit and returns its rounded total without allocating lots.
    pub fn split_total(&self, quantity: StartQty) -> Result<Lot, PlanError> {
        self.lot(self.checked_size(quantity, quantity)?.total)
    }

    fn checked_size(&self, need: StartQty, fixed: StartQty) -> Result<SplitSize, PlanError> {
        let size = self.size(need, fixed)?;
        self.check_count(size.count())?;
        Ok(size)
    }

    /// Repeat whole batches of the fixed quantity, including any surplus.
    pub(crate) fn split_fixed(
        &self,
        need: StartQty,
        fixed: StartQty,
    ) -> Result<Vec<Lot>, PlanError> {
        let size = self.checked_size(need, fixed)?;
        let lot_count = size.count();
        let SplitSize {
            minimum,
            total,
            batch_len,
            batches,
        } = size;
        let Some(upper) = self.upper else {
            return Ok(vec![self.lot(total)?; lot_count]);
        };
        let mut remaining = checked_sub(total, minimum)?;
        let capacity = checked_sub(upper, self.lower)?;
        let mut lots = Vec::new();
        lots.try_reserve_exact(lot_count)
            .map_err(|_| error::arithmetic_overflow("lot count"))?;
        for _ in 0..batch_len {
            let extra = remaining.min(capacity);
            lots.push(self.lot(checked_add(self.lower, extra)?)?);
            remaining = checked_sub(remaining, extra)?;
        }
        if !remaining.is_zero() {
            return Err(error::internal_invariant(
                "lot capacity must cover the order total",
            ));
        }
        for _ in 1..batches {
            lots.extend_from_within(..batch_len);
        }
        Ok(lots)
    }
}

impl WholeGood {
    // The fewest orders whose good units can cover the need.
    fn count(&self, good: Decimal) -> Result<usize, PlanError> {
        if good <= Decimal::ZERO {
            return Err(error::internal_invariant(
                "lot splitting requires a positive shortage",
            ));
        }
        let count = self.most.map(|most| count_needed(good, most)).transpose()?;
        Ok(count.map_or(1, |count| usize::try_from(count).unwrap_or(usize::MAX)))
    }
}

fn whole_batches(lots: &[Lot], good: Decimal) -> Result<usize, PlanError> {
    let batch = lots
        .iter()
        .try_fold(Decimal::ZERO, |sum, lot| checked_add(sum, lot.good))?;
    if batch.is_zero() {
        return Err(error::internal_invariant(
            "a validated batch must have good units",
        ));
    }
    if good <= batch {
        return Ok(1);
    }
    Ok(usize::try_from(count_needed(good, batch)?).unwrap_or(usize::MAX))
}

pub(crate) fn within_limit(count: usize) -> Result<usize, PlanError> {
    if count > MAX_LOTS_PER_DAY {
        return Err(error::lot_limit_exceeded(MAX_LOTS_PER_DAY, count));
    }
    Ok(count)
}

// Divide only an exact multiple. Rounding the quotient directly can lose
// the fraction that requires another lot. Unrepresentable counts exceed both guards.
fn count_needed(quantity: Decimal, capacity: Decimal) -> Result<Decimal, PlanError> {
    let full = floor_to_multiple(quantity, capacity)?;
    let count = full
        .checked_div(capacity)
        .ok_or_else(|| error::lot_limit_exceeded(MAX_LOTS_PER_DAY, usize::MAX))?;
    if full < quantity {
        checked_add(count, Decimal::ONE)
    } else {
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::fixture::SnapshotBuilder;

    fn source(min: i32, max: Option<i32>, multiple: Option<i32>) -> ItemSource {
        let mut fixture = SnapshotBuilder::default();
        let item = fixture.item("pump");
        fixture.buy(&item, 0);
        ItemSource {
            min_order_qty: min.into(),
            max_order_qty: max.map(Decimal::from),
            order_multiple: multiple.map(Decimal::from),
            ..fixture.build().sources.remove(0)
        }
    }

    // A whole yield keeps good units and units started equal.
    fn split(bounds: &LotBounds, need: Decimal) -> Result<Vec<Decimal>, PlanError> {
        let lots = bounds.split(bounds.starts_for(need)?)?;
        assert!(lots.iter().all(|lot| lot.start == lot.good));
        Ok(lots.into_iter().map(|lot| lot.start).collect())
    }

    #[test]
    fn row_05_split_and_reject_zero_capacity_before_netting() -> Result<(), PlanError> {
        let bounds = validate(&source(6, Some(10), Some(2)))?;
        assert_eq!(split(&bounds, 12.into())?, [6, 6].map(Decimal::from));

        let impossible = source(0, Some(1), Some(2));
        let err = validate(&impossible).unwrap_err();
        assert!(err.is_infeasible_lot());
        assert_eq!(err.item_source_id(), Some(&impossible.id));
        Ok(())
    }

    #[test]
    fn zero_minimum_still_requires_one_multiple_per_lot() -> Result<(), PlanError> {
        let bounds = validate(&source(0, Some(10), Some(2)))?;
        assert_eq!(bounds.lower(), Decimal::from(2));
        assert_eq!(split(&bounds, 12.into())?, [10, 2].map(Decimal::from));
        Ok(())
    }

    #[test]
    fn rejects_invalid_limits_and_empty_multiple_interval() {
        for invalid in [
            source(-1, None, None),
            source(0, Some(0), None),
            source(4, Some(3), None),
            source(0, None, Some(0)),
            source(0, None, Some(-2)),
            source(7, Some(9), Some(5)),
        ] {
            assert!(validate(&invalid).unwrap_err().is_infeasible_lot());
        }
    }

    #[test]
    fn uncapped_orders_cover_the_minimum_and_shortage_in_one_lot() -> Result<(), PlanError> {
        let plain = validate(&source(5, None, None))?;
        assert_eq!(split(&plain, 3.into())?, [Decimal::from(5)]);
        assert_eq!(split(&plain, 8.into())?, [Decimal::from(8)]);
        let stepped = validate(&source(5, None, Some(3)))?;
        assert_eq!(split(&stepped, 3.into())?, [Decimal::from(6)]);
        assert_eq!(split(&stepped, 8.into())?, [Decimal::from(9)]);
        Ok(())
    }

    #[test]
    fn capped_orders_fill_earlier_lots_first() -> Result<(), PlanError> {
        let plain = validate(&source(3, Some(10), None))?;
        assert_eq!(split(&plain, 21.into())?, [10, 8, 3].map(Decimal::from));
        let stepped = validate(&source(3, Some(11), Some(2)))?;
        assert_eq!(stepped.lower(), Decimal::from(4));
        assert_eq!(stepped.upper(), Some(Decimal::TEN));
        assert_eq!(split(&stepped, 21.into())?, [10, 8, 4].map(Decimal::from));
        Ok(())
    }

    #[test]
    fn tiny_remainder_needs_another_positive_lot() -> Result<(), PlanError> {
        let bounds = validate(&source(0, Some(40), None))?;
        let cap = Decimal::from(40);
        let tiny = Decimal::new(1, 27);
        // The shortage fits, but dividing it by 40 rounds the quotient to 1.
        let shortage = checked_add(cap, tiny)?;
        assert_eq!(split(&bounds, shortage)?, [cap, tiny]);
        Ok(())
    }

    #[test]
    fn fixed_lots_share_one_split_limit() -> Result<(), PlanError> {
        let bounds = validate(&source(5, Some(9), Some(2)))?;
        // Each fixed quantity produces two six-unit orders.
        let lots = bounds.split_fixed(StartQty(600_000.into()), StartQty(Decimal::TEN))?;
        assert_eq!(lots.len(), 100_000);
        assert!(
            bounds
                .split_fixed(StartQty(600_001.into()), StartQty(Decimal::TEN))
                .is_err_and(|error| error.is_lot_limit_exceeded())
        );
        Ok(())
    }

    #[test]
    fn split_total_checks_the_limit_and_uncapped_rounding() -> Result<(), PlanError> {
        let capped = validate(&source(0, Some(1), None))?;
        assert_eq!(
            capped.split_total(StartQty(100_000.into()))?.start,
            Decimal::from(100_000)
        );
        assert!(
            capped
                .split_total(StartQty(100_001.into()))
                .is_err_and(|e| e.is_lot_limit_exceeded())
        );
        let uncapped = validate(&source(0, None, Some(6)))?;
        assert_eq!(
            uncapped.split_total(StartQty(Decimal::TEN))?.start,
            Decimal::from(12)
        );
        Ok(())
    }

    #[test]
    fn split_accepts_one_hundred_thousand_lots_and_rejects_larger_counts() -> Result<(), PlanError>
    {
        let mut input = source(0, None, None);
        input.max_order_qty = Some(Decimal::new(1, 6));
        let bounds = validate(&input)?;
        assert_eq!(split(&bounds, Decimal::new(100_000, 6))?.len(), 100_000);
        for shortage in [
            Decimal::new(100_001, 6),
            Decimal::from(100_000),
            Decimal::MAX,
        ] {
            assert!(
                split(&bounds, shortage)
                    .unwrap_err()
                    .is_lot_limit_exceeded()
            );
        }
        Ok(())
    }

    #[test]
    fn oversized_total_returns_arithmetic_overflow() -> Result<(), PlanError> {
        let mut fixed = source(0, None, None);
        fixed.min_order_qty = Decimal::MAX - Decimal::ONE;
        fixed.max_order_qty = Some(fixed.min_order_qty);
        assert!(
            split(&validate(&fixed)?, Decimal::MAX)
                .unwrap_err()
                .is_arithmetic_overflow()
        );
        Ok(())
    }

    #[test]
    fn zero_shortage_is_a_caller_bug() {
        let bounds = validate(&source(0, None, None)).unwrap();
        let error = split(&bounds, Decimal::ZERO).unwrap_err();
        assert!(error.is_internal_invariant());
        assert!(
            error
                .to_string()
                .contains("lot splitting requires a positive shortage")
        );
    }

    #[test]
    fn negative_shortage_is_a_caller_bug() {
        let bounds = validate(&source(0, None, None)).unwrap();
        let error = split(&bounds, -Decimal::ONE).unwrap_err();
        assert!(error.is_internal_invariant());
        assert!(
            error
                .to_string()
                .contains("lot splitting requires a positive shortage")
        );
    }

    fn yielding(yield_pct: i32, max: Option<Decimal>) -> ItemSource {
        ItemSource {
            operation_ids: Vec::new(),
            operation_yields: vec![yield_pct.into()],
            max_order_qty: max,
            ..source(0, None, None)
        }
    }

    #[test]
    fn good_units_of_all_lots_cover_the_need() -> Result<(), PlanError> {
        // 2 / 0.8 is 2.5 starts. Rounding 1.249999 starts would add a second millionth.
        let bounds = validate(&yielding(80, Some(Decimal::new(1_250_001, 6))))?;
        let lots = bounds.split(bounds.starts_for(Decimal::TWO)?)?;
        let starts: Vec<_> = lots.iter().map(|lot| lot.start).collect();
        assert_eq!(starts, [1_250_001, 1_249_998].map(|n| Decimal::new(n, 6)));
        let good: Vec<_> = lots.iter().map(|lot| lot.good).collect();
        assert_eq!(good, [1_000_001, 999_999].map(|n| Decimal::new(n, 6)));
        Ok(())
    }

    #[test]
    fn maximum_limits_the_units_started() -> Result<(), PlanError> {
        let bounds = validate(&yielding(80, Some(50.into())))?;
        let lots = bounds.split(bounds.starts_for(100.into())?)?;
        let sizes: Vec<_> = lots.iter().map(|lot| (lot.start, lot.good)).collect();
        assert_eq!(
            sizes,
            [(50, 40), (50, 40), (25, 20)].map(|(s, g)| (s.into(), g.into()))
        );
        Ok(())
    }

    #[test]
    fn multiple_rounds_the_units_started() -> Result<(), PlanError> {
        let mut input = yielding(95, None);
        input.order_multiple = Some(Decimal::ONE);
        let bounds = validate(&input)?;
        let lots = bounds.split(bounds.starts_for(100.into())?)?;
        assert_eq!(lots.len(), 1);
        assert_eq!(lots[0].start, 106.into());
        assert_eq!(lots[0].good, Decimal::new(1007, 1));
        assert_eq!(bounds.split_total(StartQty(106.into()))?, lots[0]);
        Ok(())
    }

    #[test]
    fn conversions_round_up_and_keep_the_scale_of_a_whole_yield() -> Result<(), PlanError> {
        let third = yielding(33, None);
        let bounds = validate(&third)?;
        assert_eq!(
            bounds.starts_for(Decimal::ONE)?.units(),
            Decimal::new(3_030_304, 6)
        );
        assert_eq!(third.good_units(Decimal::new(1, 6))?, Decimal::new(1, 6));

        let whole = yielding(100, None);
        let tiny = Decimal::new(100, 27);
        assert_eq!(whole.good_units(tiny)?.scale(), 27);
        assert_eq!(validate(&whole)?.starts_for(tiny)?.units().scale(), 27);
        Ok(())
    }

    /// A source of an item with whole units.
    fn whole(yield_pct: Decimal, min: u32, max: Option<u32>, multiple: Option<u32>) -> ItemSource {
        ItemSource {
            whole_units: true,
            operation_ids: Vec::new(),
            operation_yields: vec![yield_pct],
            min_order_qty: min.into(),
            max_order_qty: max.map(Decimal::from),
            order_multiple: multiple.map(Decimal::from),
            ..source(0, None, None)
        }
    }

    fn sizes(lots: &[Lot]) -> Vec<(Decimal, Decimal)> {
        lots.iter().map(|lot| (lot.start, lot.good)).collect()
    }

    fn pairs(rows: &[(u32, u32)]) -> Vec<(Decimal, Decimal)> {
        rows.iter().map(|&(s, g)| (s.into(), g.into())).collect()
    }

    #[test]
    fn whole_items_start_the_smallest_whole_number() -> Result<(), PlanError> {
        for (need, yield_pct, multiple, lot) in [
            (100_u32, 95, None, (106, 100)),
            (100, 99, None, (102, 100)),
            (9, 99, None, (10, 9)),
            (1, 99, None, (2, 1)),
            (100, 95, Some(5), (110, 104)),
        ] {
            let source = whole(yield_pct.into(), 0, None, multiple);
            let lots = validate(&source)?.lots_for(need.into())?;
            assert_eq!(sizes(&lots), pairs(&[lot]), "{need} at {yield_pct}");
            assert_eq!(source.good_units(lot.0.into())?, lot.1.into());
        }
        // A quotient with six places would round up to one good unit.
        let almost = whole(Decimal::new(99_999_999, 6), 0, None, None);
        assert_eq!(almost.good_units(Decimal::ONE)?, Decimal::ZERO);
        assert_eq!(almost.starts_for(Decimal::ONE)?.units(), Decimal::TWO);
        Ok(())
    }

    #[test]
    fn whole_items_split_the_good_units() -> Result<(), PlanError> {
        let ninety_nine = [vec![(10, 9); 11], vec![(2, 1)]].concat();
        for (need, yield_pct, min, max, multiple, expected) in [
            (100_u32, 95, 0, 50, None, vec![(50, 47), (50, 47), (7, 6)]),
            (100, 95, 30, 60, None, vec![(60, 57), (46, 43)]),
            (50, 95, 0, 20, Some(5), vec![(20, 19), (20, 19), (15, 14)]),
            (100, 99, 0, 10, None, ninety_nine),
        ] {
            let bounds = validate(&whole(yield_pct.into(), min, Some(max), multiple))?;
            let lots = bounds.lots_for(need.into())?;
            assert_eq!(sizes(&lots), pairs(&expected), "{need} at {yield_pct}");
        }
        let none = whole(99.into(), 0, Some(1), None);
        let error = validate(&none).unwrap_err();
        assert!(error.is_infeasible_lot());
        assert_eq!(error.item_source_id(), Some(&none.id));
        Ok(())
    }

    #[test]
    fn whole_batches_repeat_until_their_good_units_cover_the_need() -> Result<(), PlanError> {
        let bounds = validate(&whole(95.into(), 0, None, None))?;
        let ten = StartQty(Decimal::TEN);
        let lots = bounds.batches_for(19.into(), ten)?;
        assert_eq!(sizes(&lots), pairs(&[(10, 9); 3]));
        assert_eq!(bounds.batches_for(18.into(), ten)?.len(), 2);
        assert_eq!(
            bounds.count_for(ReorderTarget::Good(19.into()), Some(ten))?,
            3
        );
        // One batch of 25 has two full orders and a smaller one.
        let capped = validate(&whole(95.into(), 0, Some(10), None))?;
        let batch = StartQty(25.into());
        let one = pairs(&[(10, 9), (10, 9), (5, 4)]);
        assert_eq!(sizes(&capped.batch(batch)?), one);
        assert_eq!(sizes(&capped.batches_for(22.into(), batch)?), one);
        assert_eq!(capped.batches_for(23.into(), batch)?.len(), 6);
        assert_eq!(
            capped.count_for(ReorderTarget::Starts(batch), Some(batch))?,
            3
        );
        Ok(())
    }

    #[test]
    fn whole_items_respect_the_split_limit() -> Result<(), PlanError> {
        let bounds = validate(&whole(95.into(), 0, Some(10), None))?;
        let most = Decimal::from(900_000);
        assert_eq!(
            bounds.count_for(super::ReorderTarget::Good(most), None)?,
            100_000
        );
        assert_eq!(
            bounds.count_for(super::ReorderTarget::Good(most + Decimal::ONE), None)?,
            100_001
        );
        assert_eq!(bounds.lots_for(most)?.len(), 100_000);
        for error in [
            bounds.lots_for(most + Decimal::ONE).unwrap_err(),
            bounds.lots_for(Decimal::MAX).unwrap_err(),
            bounds
                .batches_for(most + Decimal::ONE, StartQty(Decimal::TEN))
                .unwrap_err(),
        ] {
            assert!(error.is_lot_limit_exceeded(), "{error}");
        }
        assert_eq!(sizes(&bounds.one_lot_for(most)?), pairs(&[(10, 9)]));
        let error = bounds.lots_for(Decimal::ZERO).unwrap_err();
        assert!(error.is_internal_invariant());
        Ok(())
    }

    #[test]
    fn limits_of_a_whole_item_have_no_fraction() {
        let half = Decimal::new(75, 1);
        let mut rows = [(); 3].map(|()| whole(Decimal::ONE_HUNDRED, 0, None, None));
        rows[0].min_order_qty = half;
        rows[1].max_order_qty = Some(half);
        rows[2].order_multiple = Some(half);
        let fields = ["min_order_qty", "max_order_qty", "order_multiple"];
        for (mut source, field) in rows.into_iter().zip(fields) {
            let error = validate(&source).unwrap_err();
            let found = error.fraction().map(|(field, value, ..)| (field, value));
            assert_eq!(found, Some((field, half)));
            source.whole_units = false;
            assert!(validate(&source).is_ok());
        }
    }

    proptest! {
        // The feasible sizes come from plain integers, independently of Decimal.
        #[test]
        fn whole_lots_cover_the_need_with_the_fewest_orders(
            need in 1_u64..=400,
            yield_pct in 1_u64..=9_999,
            min in 0_u64..=40,
            max in prop::option::of(1_u64..=120),
            multiple in prop::option::of(1_u64..=12),
            batch in 1_u64..=60,
        ) {
            let small = |n: u64| u32::try_from(n).unwrap();
            let source = whole(
                Decimal::new(i64::try_from(yield_pct).unwrap(), 2),
                small(min),
                max.map(small),
                multiple.map(small),
            );
            let good = |start: u64| start * yield_pct / 10_000;
            let legal = |start: u64| {
                start >= min.max(1)
                    && max.is_none_or(|max| start <= max)
                    && multiple.is_none_or(|m| start.is_multiple_of(m))
            };
            let most = max.map(|max| (1..=max).filter(|n| legal(*n)).map(good).max());
            let Some(most) = most.unwrap_or(Some(u64::MAX)).filter(|most| *most > 0) else {
                prop_assert!(validate(&source).unwrap_err().is_infeasible_lot());
                return Ok(());
            };
            let bounds = validate(&source)?;
            let lots = bounds.lots_for(need.into())?;
            let rows: Vec<(u64, u64)> = lots
                .iter()
                .map(|lot| (lot.start.try_into().unwrap(), lot.good.try_into().unwrap()))
                .collect();
            prop_assert!(rows.iter().all(|&(s, g)| legal(s) && g == good(s) && g > 0));
            prop_assert!(rows.iter().map(|row| row.1).sum::<u64>() >= need);
            prop_assert_eq!(rows.len() as u64, need.div_ceil(most));
            prop_assert_eq!(bounds.count_for(ReorderTarget::Good(need.into()), None)?, rows.len());
            if let [(start, _)] = rows[..] {
                prop_assert!((1..start).all(|n| !legal(n) || good(n) < need));
            }
            // A smaller last order must not cover the need too.
            let (start, last) = rows[rows.len() - 1];
            let others = need.saturating_sub(rows.iter().map(|row| row.1).sum::<u64>() - last);
            prop_assert!((1..start).all(|n| !legal(n) || good(n) < others.max(good(min))));

            let batch = StartQty(batch.into());
            let one = bounds.batch(batch)?;
            let per: Decimal = one.iter().map(|lot| lot.good).sum();
            if one.iter().all(|lot| lot.good > Decimal::ZERO) {
                let lots = bounds.batches_for(need.into(), batch)?;
                let count = (Decimal::from(need) / per).ceil();
                prop_assert_eq!(Decimal::from(lots.len()), count * Decimal::from(one.len()));
                let target = ReorderTarget::Good(need.into());
                prop_assert_eq!(bounds.count_for(target, Some(batch))?, lots.len());
            }
        }

        #[test]
        fn lots_cover_the_need_at_any_yield(
            need in 1_i64..=5_000_000_000,
            yield_pct in 1_i64..=10_000,
            min in 0_i64..=20_000_000,
            max in prop::option::of(1_i64..=2_000_000_000),
            multiple in prop::option::of(1_i64..=50_000_000),
        ) {
            let need = Decimal::new(need, 6);
            let mut input = source(0, None, None);
            input.min_order_qty = Decimal::new(min, 6);
            input.operation_yields = vec![Decimal::new(yield_pct, 2)];
            input.max_order_qty = max.map(|n| Decimal::new(n, 6));
            input.order_multiple = multiple.map(|n| Decimal::new(n, 6));
            let Ok(bounds) = validate(&input) else {
                return Ok(());
            };
            let Ok(lots) = bounds.split(bounds.starts_for(need)?) else {
                return Ok(());
            };
            let good: Decimal = lots.iter().map(|lot| lot.good).sum();
            prop_assert!(good >= need);
            for lot in &lots {
                prop_assert!(lot.good <= lot.start && lot.good > Decimal::ZERO);
                prop_assert!(lot.start >= input.min_order_qty);
                prop_assert!(input.max_order_qty.is_none_or(|max| lot.start <= max));
                prop_assert_eq!(input.good_units(lot.start)?, lot.good);
            }
            // Without a minimum or a multiple only the last millionth is surplus.
            let started: Decimal = lots.iter().map(|lot| lot.start).sum();
            if multiple.is_none() && min == 0 {
                let tick = Decimal::new(1, 6);
                prop_assert!((started - tick) * input.item_yield() < need * Decimal::ONE_HUNDRED);
                prop_assert!(good - need <= tick);
            }
        }

        #[test]
        fn lots_cover_shortage_with_the_fewest_orders(
            shortage in 1u32..=1000,
            min in 0u32..=120,
            max in prop::option::of(1u32..=250),
            multiple in prop::option::of(1u32..=35),
            scale in 0u32..=6,
        ) {
            let qty = |n: u32| Decimal::new(i64::from(n), scale);
            let mut input = source(0, None, None);
            input.min_order_qty = qty(min);
            input.max_order_qty = max.map(qty);
            input.order_multiple = multiple.map(qty);

            // Enumerate allowed quantities in integer ticks independently of
            // Decimal rounding to find the largest feasible lot.
            let step = multiple.unwrap_or(1);
            let count = if let Some(cap) = max {
                let largest = (min.max(1)..=cap).rev().find(|n| n.is_multiple_of(step));
                let Some(largest) = largest else {
                    prop_assert!(validate(&input).unwrap_err().is_infeasible_lot());
                    return Ok(());
                };
                shortage.div_ceil(largest)
            } else {
                1
            };

            let bounds = validate(&input)?;
            let lots = split(&bounds, qty(shortage))?;
            prop_assert_eq!(lots.len(), usize::try_from(count).unwrap());
            prop_assert_eq!(&lots, &split(&validate(&input)?, qty(shortage))?);
            let total: Decimal = lots.iter().sum();
            prop_assert!(total >= qty(shortage));
            // Removing one increment must violate coverage or a lot minimum.
            if total - qty(step) >= qty(shortage) {
                prop_assert!(lots.iter().all(|lot| *lot - qty(step) < qty(min.max(1))));
            }
            for lot in lots {
                prop_assert!(lot > Decimal::ZERO);
                prop_assert!(lot >= qty(min) && lot >= bounds.lower());
                prop_assert!(input.max_order_qty.is_none_or(|max| lot <= max));
                prop_assert!(bounds.upper().is_none_or(|upper| lot <= upper));
                if let Some(m) = input.order_multiple {
                    prop_assert_eq!(lot % m, Decimal::ZERO);
                }
            }
        }
    }
}
