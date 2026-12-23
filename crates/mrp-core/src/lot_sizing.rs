//! Positive lot feasibility and deterministic order splitting under MRP section 4.1.

use rust_decimal::Decimal;

use crate::qty::{ceil_to_multiple, checked_add, checked_mul, checked_sub, floor_to_multiple};
use crate::{ItemSource, PlanError, error};

/// Bounds the memory used by the output of one split.
const MAX_LOTS_PER_SPLIT: usize = 10_000;

/// Validated order quantities for one source, in base units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LotBounds {
    lower: Decimal,
    upper: Option<Decimal>,
    multiple: Option<Decimal>,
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
/// An [infeasible lot error](PlanError::is_infeasible_lot) identifies the source.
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

    Ok(LotBounds {
        lower,
        upper,
        multiple,
    })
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
    Ok(())
}

impl LotBounds {
    /// Returns the effective minimum, possibly zero without an order multiple.
    pub fn lower(&self) -> Decimal {
        self.lower
    }

    /// Returns the largest allowed lot, or `None` for an uncapped source.
    pub fn upper(&self) -> Option<Decimal> {
        self.upper
    }

    /// Check the split limit without building the lots.
    pub(crate) fn fits_split(&self, quantity: Decimal) -> bool {
        self.upper
            .and_then(|cap| cap.checked_mul(Decimal::from(MAX_LOTS_PER_SPLIT)))
            .is_none_or(|limit| quantity <= limit)
    }

    /// Splits a positive shortage into the fewest feasible lots.
    ///
    /// Section 4.1 specifies only the total for a maximum without a multiple.
    /// Both capped cases reserve the minimum for each lot, then fill earlier
    /// lots first so the order is deterministic.
    ///
    /// # Errors
    /// Returns a [lot limit error](PlanError::is_lot_limit_exceeded) before
    /// allocating the output if the shortage requires more than 10,000 lots.
    /// Returns an [invariant error](PlanError::is_internal_invariant) for a
    /// zero or negative shortage or if lot capacity cannot cover the total.
    pub fn split(&self, shortage: Decimal) -> Result<Vec<Decimal>, PlanError> {
        self.split_fixed(shortage, shortage)
    }

    pub(crate) fn size(&self, shortage: Decimal, fixed: Decimal) -> Result<SplitSize, PlanError> {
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

    /// Checks one batch against the split limit and returns its rounded total without allocating lots.
    pub fn split_total(&self, quantity: Decimal) -> Result<Decimal, PlanError> {
        Ok(self.checked_size(quantity, quantity)?.total)
    }

    fn checked_size(&self, shortage: Decimal, fixed: Decimal) -> Result<SplitSize, PlanError> {
        let size = self.size(shortage, fixed)?;
        let lot_count = size.count();
        if lot_count > MAX_LOTS_PER_SPLIT {
            return Err(error::lot_limit_exceeded(MAX_LOTS_PER_SPLIT, lot_count));
        }
        Ok(size)
    }

    /// Repeat whole batches of the fixed quantity, including any surplus.
    pub(crate) fn split_fixed(
        &self,
        shortage: Decimal,
        fixed: Decimal,
    ) -> Result<Vec<Decimal>, PlanError> {
        let size = self.checked_size(shortage, fixed)?;
        let lot_count = size.count();
        let SplitSize {
            minimum,
            total,
            batch_len,
            batches,
        } = size;
        let Some(upper) = self.upper else {
            return Ok(vec![total; lot_count]);
        };
        let mut remaining = checked_sub(total, minimum)?;
        let capacity = checked_sub(upper, self.lower)?;
        let mut lots = Vec::new();
        lots.try_reserve_exact(lot_count)
            .map_err(|_| error::arithmetic_overflow("lot count"))?;
        for _ in 0..batch_len {
            let extra = remaining.min(capacity);
            lots.push(checked_add(self.lower, extra)?);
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

// Divide only an exact multiple. Rounding the quotient directly can lose
// the fraction that requires another lot. Unrepresentable counts exceed both guards.
fn count_needed(quantity: Decimal, capacity: Decimal) -> Result<Decimal, PlanError> {
    let full = floor_to_multiple(quantity, capacity)?;
    let count = full
        .checked_div(capacity)
        .ok_or_else(|| error::lot_limit_exceeded(MAX_LOTS_PER_SPLIT, usize::MAX))?;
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

    #[test]
    fn row_05_split_and_reject_zero_capacity_before_netting() -> Result<(), PlanError> {
        let bounds = validate(&source(6, Some(10), Some(2)))?;
        assert_eq!(bounds.split(12.into())?, [6, 6].map(Decimal::from));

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
        assert_eq!(bounds.split(12.into())?, [10, 2].map(Decimal::from));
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
        assert_eq!(plain.split(3.into())?, [Decimal::from(5)]);
        assert_eq!(plain.split(8.into())?, [Decimal::from(8)]);
        let stepped = validate(&source(5, None, Some(3)))?;
        assert_eq!(stepped.split(3.into())?, [Decimal::from(6)]);
        assert_eq!(stepped.split(8.into())?, [Decimal::from(9)]);
        Ok(())
    }

    #[test]
    fn capped_orders_fill_earlier_lots_first() -> Result<(), PlanError> {
        let plain = validate(&source(3, Some(10), None))?;
        assert_eq!(plain.split(21.into())?, [10, 8, 3].map(Decimal::from));
        let stepped = validate(&source(3, Some(11), Some(2)))?;
        assert_eq!(stepped.lower(), Decimal::from(4));
        assert_eq!(stepped.upper(), Some(Decimal::TEN));
        assert_eq!(stepped.split(21.into())?, [10, 8, 4].map(Decimal::from));
        Ok(())
    }

    #[test]
    fn tiny_remainder_needs_another_positive_lot() -> Result<(), PlanError> {
        let bounds = validate(&source(0, Some(40), None))?;
        let cap = Decimal::from(40);
        let tiny = Decimal::new(1, 27);
        // The shortage fits, but dividing it by 40 rounds the quotient to 1.
        let shortage = checked_add(cap, tiny)?;
        assert_eq!(bounds.split(shortage)?, [cap, tiny]);
        Ok(())
    }

    #[test]
    fn fixed_lots_share_one_split_limit() -> Result<(), PlanError> {
        let bounds = validate(&source(5, Some(9), Some(2)))?;
        // Each fixed quantity produces two six-unit orders.
        let lots = bounds.split_fixed(60_000.into(), Decimal::TEN)?;
        assert_eq!(lots.len(), 10_000);
        assert!(
            bounds
                .split_fixed(60_001.into(), Decimal::TEN)
                .is_err_and(|error| error.is_lot_limit_exceeded())
        );
        Ok(())
    }

    #[test]
    fn split_total_checks_the_limit_and_uncapped_rounding() -> Result<(), PlanError> {
        let capped = validate(&source(0, Some(1), None))?;
        assert_eq!(capped.split_total(10_000.into())?, Decimal::from(10_000));
        assert!(
            capped
                .split_total(10_001.into())
                .is_err_and(|e| e.is_lot_limit_exceeded())
        );
        let uncapped = validate(&source(0, None, Some(6)))?;
        assert_eq!(uncapped.split_total(Decimal::TEN)?, Decimal::from(12));
        Ok(())
    }

    #[test]
    fn split_accepts_ten_thousand_lots_and_rejects_larger_counts() -> Result<(), PlanError> {
        let mut input = source(0, None, None);
        input.max_order_qty = Some(Decimal::new(1, 6));
        let bounds = validate(&input)?;
        assert_eq!(bounds.split(Decimal::new(10_000, 6))?.len(), 10_000);
        for shortage in [Decimal::new(10_001, 6), Decimal::from(10_000), Decimal::MAX] {
            assert!(bounds.split(shortage).unwrap_err().is_lot_limit_exceeded());
        }
        Ok(())
    }

    #[test]
    fn oversized_total_returns_arithmetic_overflow() -> Result<(), PlanError> {
        let mut fixed = source(0, None, None);
        fixed.min_order_qty = Decimal::MAX - Decimal::ONE;
        fixed.max_order_qty = Some(fixed.min_order_qty);
        assert!(
            validate(&fixed)?
                .split(Decimal::MAX)
                .unwrap_err()
                .is_arithmetic_overflow()
        );
        Ok(())
    }

    #[test]
    fn zero_shortage_is_a_caller_bug() {
        let error = validate(&source(0, None, None))
            .unwrap()
            .split(Decimal::ZERO)
            .unwrap_err();
        assert!(error.is_internal_invariant());
        assert!(
            error
                .to_string()
                .contains("lot splitting requires a positive shortage")
        );
    }

    #[test]
    fn negative_shortage_is_a_caller_bug() {
        let error = validate(&source(0, None, None))
            .unwrap()
            .split(-Decimal::ONE)
            .unwrap_err();
        assert!(error.is_internal_invariant());
        assert!(
            error
                .to_string()
                .contains("lot splitting requires a positive shortage")
        );
    }

    proptest! {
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
            let lots = bounds.split(qty(shortage))?;
            prop_assert_eq!(lots.len(), usize::try_from(count).unwrap());
            prop_assert_eq!(&lots, &validate(&input)?.split(qty(shortage))?);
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
