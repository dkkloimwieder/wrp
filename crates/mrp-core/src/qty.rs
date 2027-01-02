//! Checked base-unit arithmetic for component requirements and lot sizing.
//!
//! Component products must be exact unless they reach Decimal's 28-place limit
//! with magnitude at least 1e-10. If a product loses nonzero digits, a quotient
//! within the error bound of a six-place midpoint reports arithmetic overflow.
//! The final requirement rounds half-up once. A positive result cannot vanish.
//! The requirement of an item with whole units rounds up to a whole number instead.

use rust_decimal::{Decimal, RoundingStrategy};

use crate::{PlanError, error};

const REQUIREMENT_SCALE: u32 = 6;

/// Units in work after actual losses.
pub fn in_work(start: Decimal, posted: Decimal) -> Decimal {
    (start - posted).max(Decimal::ZERO)
}

/// Returns the order total and the units still available for claims.
/// Only posted losses and receipts count here.
pub fn after_loss(
    ordered: Decimal,
    started: Decimal,
    lost: Decimal,
    received: Decimal,
) -> (Decimal, Decimal) {
    let total = ordered.min(in_work(started, lost));
    (total, in_work(total, received))
}

/// Input at an operation before any of its own loss.
pub fn at_operation(start: Decimal, prefix: Decimal) -> Decimal {
    start * (prefix / Decimal::ONE_HUNDRED)
}

/// Units left after partial builds, in the unit of the order.
///
/// # Errors
///
/// Returns an error if the proportion is out of range.
pub fn remaining_work(
    input: Decimal,
    remaining: Decimal,
    good: Decimal,
) -> Result<Decimal, PlanError> {
    if input == good {
        Ok(remaining)
    } else if remaining == good {
        Ok(input)
    } else if remaining.is_zero() {
        Ok(Decimal::ZERO)
    } else {
        ceil_ratio(remaining, input, good)
    }
}

/// Input at a waiting step. Units already exclude posted losses.
/// Restore them before applying the greater of planned and posted loss at each step.
pub fn expected_units(
    units: Decimal,
    steps: impl Iterator<Item = (Decimal, Decimal)> + Clone,
) -> Decimal {
    let basis = units + steps.clone().map(|(_, loss)| loss).sum::<Decimal>();
    operation_units(basis, steps.map(|(pct, lost)| (pct, lost, Decimal::ZERO)))
        .last()
        .unwrap_or(units)
}

/// Gross input at each operation followed by the final output.
pub(crate) fn operation_units(
    units: Decimal,
    steps: impl Iterator<Item = (Decimal, Decimal, Decimal)>,
) -> impl Iterator<Item = Decimal> {
    let mut basis = units;
    let mut pct = Decimal::ONE_HUNDRED;
    let mut left = basis;
    std::iter::once(units).chain(steps.map(move |(step, posted, completed)| {
        pct = combined_yield(pct, step);
        let expected = at_operation(basis, pct);
        // Completed work includes posted scrap. Only unfinished units can
        // contribute another loss. Restart the yield product at either bound.
        let actual = in_work(left, posted);
        let good = in_work(completed, posted).min(actual);
        if expected < good || expected > actual {
            basis = expected.clamp(good, actual);
            pct = Decimal::ONE_HUNDRED;
            left = basis;
        } else {
            left = expected;
        }
        left
    }))
}

/// Round only at receipt, after conversion to base units.
///
/// # Errors
///
/// Returns an error if the ratio is invalid or the result is out of range.
pub fn good_output(
    units: Decimal,
    numerator: Decimal,
    denominator: Decimal,
    whole: bool,
) -> Result<Decimal, PlanError> {
    let round = if whole { floor_ratio } else { ceil_ratio };
    round(units, numerator, denominator)
}

/// Gross part need from the exact factors of a job line.
///
/// # Errors
///
/// Returns an error when precision cannot be preserved.
pub fn part_need(
    units: Decimal,
    numerator: Decimal,
    denominator: Decimal,
    yield_factor: Decimal,
    whole: bool,
) -> Result<Decimal, PlanError> {
    if units.is_zero() {
        return Ok(Decimal::ZERO);
    }
    component_basis(
        units.into(),
        numerator,
        Decimal::ONE,
        checked_mul(denominator, yield_factor)?,
        Decimal::ONE_HUNDRED,
    )?
    .required_or_smallest(whole)
}

/// Combine two percentages in route order.
pub fn combined_yield(before: Decimal, step: Decimal) -> Decimal {
    if !valid_yield(before) || !valid_yield(step) {
        return Decimal::ZERO;
    }
    (before * step / Decimal::ONE_HUNDRED)
        .round_dp_with_strategy(6, RoundingStrategy::MidpointAwayFromZero)
}

/// A yield is a positive percentage with at most six decimal places.
pub fn valid_yield(value: Decimal) -> bool {
    value > Decimal::ZERO && value <= Decimal::ONE_HUNDRED && value.scale() <= 6
}

/// Computes a component's gross base-unit requirement under MRP section 4.1.
///
/// The parent quantity, line quantity and both conversion rates must be positive.
/// Component yield is a percentage. The final requirement rounds
/// half-up to six places. A positive requirement cannot vanish.
pub fn component_requirement(
    parent_qty: Decimal,
    quantity_per_unit: Decimal,
    comp_rate: Decimal,
    parent_stock_rate: Decimal,
    component_yield_pct: Decimal,
) -> Result<Decimal, PlanError> {
    component_basis(
        parent_qty.into(),
        quantity_per_unit,
        comp_rate,
        parent_stock_rate,
        component_yield_pct,
    )?
    .rounded()
}

/// A BOM path's products before division, independent of the displayed phantom quantities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequirementBasis {
    numerator: Decimal,
    denominator: Decimal,
    inexact_levels: u32,
}

impl From<Decimal> for RequirementBasis {
    fn from(quantity: Decimal) -> Self {
        Self {
            numerator: quantity,
            denominator: Decimal::ONE,
            inexact_levels: 0,
        }
    }
}

/// Extend a requirement through one component line without dividing at a phantom.
///
/// # Errors
///
/// Rejects an invalid component yield and any other value that is not positive.
/// Also fails if a product leaves the supported precision.
pub fn component_basis(
    parent: RequirementBasis,
    quantity_per_unit: Decimal,
    comp_rate: Decimal,
    parent_stock_rate: Decimal,
    component_yield_pct: Decimal,
) -> Result<RequirementBasis, PlanError> {
    if parent_stock_rate.is_zero() {
        return Err(error::division_by_zero("parent_stock_rate"));
    }
    for (field, value) in [
        ("parent_qty", parent.numerator),
        ("quantity_per_unit", quantity_per_unit),
        ("comp_rate", comp_rate),
        ("parent_stock_rate", parent_stock_rate),
    ] {
        if value <= Decimal::ZERO {
            return Err(error::invalid_quantity(field, value));
        }
    }
    if !valid_yield(component_yield_pct) {
        return Err(error::invalid_quantity(
            "component_yield_pct",
            component_yield_pct,
        ));
    }

    let (line_qty, line_inexact) = product_with_loss(parent.numerator, quantity_per_unit)?;
    let (numerator, base_inexact) = product_with_loss(line_qty, comp_rate)?;
    let (stock, scrap_inexact) = product_with_loss(
        parent_stock_rate,
        component_yield_pct / Decimal::ONE_HUNDRED,
    )?;
    let (denominator, stock_inexact) = product_with_loss(parent.denominator, stock)?;
    let inexact = line_inexact || base_inexact || scrap_inexact || stock_inexact;
    let inexact_levels = parent
        .inexact_levels
        .checked_add(u32::from(inexact))
        .ok_or_else(|| error::arithmetic_overflow("component precision"))?;
    Ok(RequirementBasis {
        numerator,
        denominator,
        inexact_levels,
    })
}

impl RequirementBasis {
    /// Scale by the share reaching this operation.
    pub fn at_step(mut self, pct: Decimal) -> Result<Self, PlanError> {
        if pct != Decimal::ONE_HUNDRED {
            let (value, lost) = product_with_loss(self.numerator, pct / Decimal::ONE_HUNDRED)?;
            self.numerator = value;
            self.inexact_levels += u32::from(lost);
        }
        Ok(self)
    }

    /// Divide the products without the rounding of a requirement.
    ///
    /// # Errors
    ///
    /// Returns an arithmetic error if the quotient cannot be represented.
    pub fn ratio(self) -> Result<Decimal, PlanError> {
        self.numerator
            .checked_div(self.denominator)
            .map(|ratio| ratio.normalize())
            .ok_or_else(|| error::arithmetic_overflow("component conversion"))
    }

    /// Rounds the requirement of one order and one line, up to a whole number or half-up
    /// to six places.
    ///
    /// The basis does not change, so the parts below a phantom round only once.
    ///
    /// # Errors
    ///
    /// Returns an error if the result is out of range or if lost digits could change it.
    /// Without whole units, a positive requirement that rounds to zero is also an error.
    pub fn required(self, whole: bool) -> Result<Decimal, PlanError> {
        if whole {
            self.rounded_up()
        } else {
            self.rounded()
        }
    }

    /// Like [Self::required], but a need that rounds to zero is the smallest quantity.
    ///
    /// A simulation uses this rule, because scrap can leave very small orders.
    ///
    /// # Errors
    ///
    /// Returns an error if the result is out of range or if lost digits could change it.
    pub fn required_or_smallest(self, whole: bool) -> Result<Decimal, PlanError> {
        match self.required(whole) {
            Err(error) if error.is_requirement_rounded_to_zero() => {
                Ok(Decimal::new(1, REQUIREMENT_SCALE))
            }
            required => required,
        }
    }

    fn rounded_up(self) -> Result<Decimal, PlanError> {
        let overflow = || error::arithmetic_overflow("component conversion");
        if self.inexact_levels > 0 {
            let gross = self
                .numerator
                .checked_div(self.denominator)
                .ok_or_else(overflow)?;
            if near_whole(gross, self.inexact_levels) {
                return Err(error::arithmetic_overflow("component rounding"));
            }
        }
        ceil_quotient(self.numerator, self.denominator).ok_or_else(overflow)
    }

    /// Round this row without changing the basis used by its children.
    fn rounded(self) -> Result<Decimal, PlanError> {
        let required = round_requirement(self.numerator, self.denominator, self.inexact_levels)?;
        if required.is_zero() {
            return Err(error::requirement_rounds_to_zero());
        }
        Ok(required)
    }
}

fn round_requirement(
    numerator: Decimal,
    denominator: Decimal,
    inexact_levels: u32,
) -> Result<Decimal, PlanError> {
    // Above this magnitude Decimal cannot retain the seventh decimal place.
    const MAX_WITH_GUARD_DIGIT: Decimal =
        Decimal::from_parts(u32::MAX, u32::MAX, u32::MAX, false, REQUIREMENT_SCALE + 1);

    let gross = numerator
        .checked_div(denominator)
        .ok_or_else(|| error::arithmetic_overflow("component conversion"))?
        .normalize();
    if inexact_levels > 0 && near_midpoint(gross, inexact_levels) {
        return Err(error::arithmetic_overflow("component rounding"));
    }
    if gross > MAX_WITH_GUARD_DIGIT && checked_mul(gross, denominator)? != numerator {
        return Err(error::arithmetic_overflow("component conversion"));
    }

    // Division can round a value just below a midpoint onto the midpoint.
    // Check the apparent tie against the original numerator before rounding.
    let at_midpoint = gross.scale() == REQUIREMENT_SCALE + 1 && gross.mantissa() % 10 == 5;
    let strategy = if at_midpoint && below_midpoint(numerator, denominator, gross) {
        RoundingStrategy::ToZero
    } else {
        RoundingStrategy::MidpointAwayFromZero
    };
    Ok(gross.round_dp_with_strategy(REQUIREMENT_SCALE, strategy))
}

fn near_midpoint(gross: Decimal, inexact_levels: u32) -> bool {
    // Each accepted inexact product loses at most 1e-28 on a stored value
    // >= 1e-10. At most four products per level (three numerator, one
    // denominator) give a relative error <= (1 - 1e-18)^(-4n) - 1
    // <= 4n * 1e-18 / (1 - 4n * 1e-18) for n inexact levels.
    // For any positive u32 n, 5n * 1e-18 also covers division rounding:
    // near a midpoint the quotient is >= 1e-7, so a unit at scale 28 is
    // at most 1e-21 relative, or the mantissa retains at least 28 digits.
    //
    // Split the scaled mantissa before multiplying so both terms fit in u128.
    let scale = gross.scale().max(REQUIREMENT_SCALE + 1);
    let units = gross.mantissa().unsigned_abs() * 10_u128.pow(scale - gross.scale());
    let step = 10_u128.pow(scale - REQUIREMENT_SCALE);
    let distance = (units % step).abs_diff(step / 2);
    distance <= known_error(units, inexact_levels)
}

fn known_error(units: u128, inexact_levels: u32) -> u128 {
    let factor = 5 * u128::from(inexact_levels);
    let divisor = 10_u128.pow(18);
    (units / divisor) * factor + (units % divisor) * factor / divisor
}

// The error bound of [near_midpoint] also holds here, because the quotient is close to one
// or more. A smaller quotient has no whole number below it that it could pass.
fn near_whole(gross: Decimal, inexact_levels: u32) -> bool {
    let units = gross.mantissa().unsigned_abs();
    let step = 10_u128.pow(gross.scale());
    let above = units % step;
    let below = step - above;
    let distance = if units < step {
        below
    } else {
        above.min(below)
    };
    distance <= known_error(units, inexact_levels)
}

// Divides nonnegative numbers and rounds up to a whole number. A division of whole numbers
// with a remainder keeps each digit. None means that the result is out of range.
fn ceil_quotient(numerator: Decimal, denominator: Decimal) -> Option<Decimal> {
    let divisor = denominator.mantissa().unsigned_abs();
    let dividend = numerator.mantissa().unsigned_abs();
    // Cut the places that only the numerator has, and remember whether they were zero.
    let cut = 10_u128.pow(numerator.scale().saturating_sub(denominator.scale()));
    let mut exact = dividend.is_multiple_of(cut);
    let dividend = dividend / cut;
    let mut quotient = dividend.checked_div(divisor)?;
    let mut remainder = dividend % divisor;
    // Append the places that only the denominator has. The remainder stays below 96 bits.
    for _ in numerator.scale()..denominator.scale() {
        remainder *= 10;
        quotient = quotient.checked_mul(10)?.checked_add(remainder / divisor)?;
        remainder %= divisor;
    }
    exact &= remainder == 0;
    let whole = quotient.checked_add(u128::from(!exact))?;
    Decimal::try_from_i128_with_scale(i128::try_from(whole).ok()?, 0).ok()
}

// Compare the truncated quotient with the apparent midpoint. Long division
// avoids rounding or overflowing a product of the midpoint and the rate.
fn below_midpoint(numerator: Decimal, rate: Decimal, midpoint: Decimal) -> bool {
    let Some(divisor) = std::num::NonZeroU128::new(rate.mantissa().unsigned_abs()) else {
        return false;
    };
    let target = midpoint.mantissa().unsigned_abs();
    let scale = rate.scale() + midpoint.scale();
    let mut dividend = numerator.mantissa().unsigned_abs();
    for _ in scale..numerator.scale() {
        dividend /= 10;
    }
    let mut quotient = dividend / divisor;
    for _ in numerator.scale()..scale {
        if quotient >= target {
            return false;
        }
        // The remainder and quotient are both bounded by 96-bit mantissas.
        dividend = (dividend % divisor) * 10;
        quotient = quotient * 10 + dividend / divisor;
    }
    quotient < target
}

pub(crate) fn checked_mul(lhs: Decimal, rhs: Decimal) -> Result<Decimal, PlanError> {
    product_with_loss(lhs, rhs).map(|(product, _)| product)
}

// Return the product and whether reducing its scale discarded nonzero digits.
fn product_with_loss(lhs: Decimal, rhs: Decimal) -> Result<(Decimal, bool), PlanError> {
    let overflow = || error::arithmetic_overflow("quantity multiplication");
    let product = lhs.checked_mul(rhs).ok_or_else(overflow)?;

    // Check for a factor of ten per lost place without forming the full integer product.
    let mut left = lhs.mantissa();
    let mut right = rhs.mantissa();
    for _ in product.scale()..lhs.scale() + rhs.scale() {
        for factor in [2, 5] {
            if left % factor == 0 {
                left /= factor;
            } else if right % factor == 0 {
                right /= factor;
            } else if product.scale() == Decimal::MAX_SCALE && product.abs() >= Decimal::new(1, 10)
            {
                return Ok((product, true));
            } else {
                return Err(overflow());
            }
        }
    }
    Ok((product, false))
}

/// Adds signed quantities without rounding the result.
pub fn checked_add(lhs: Decimal, rhs: Decimal) -> Result<Decimal, PlanError> {
    lhs.checked_add(rhs)
        // A reduced scale can hide overflow, e.g. MAX + 0.1 returns MAX.
        .filter(|sum| {
            sum.scale() >= lhs.scale().max(rhs.scale())
                || (sum.checked_sub(lhs) == Some(rhs) && sum.checked_sub(rhs) == Some(lhs))
        })
        .ok_or_else(|| error::arithmetic_overflow("addition"))
}

/// Subtracts signed quantities, allowing a negative balance.
pub fn checked_sub(lhs: Decimal, rhs: Decimal) -> Result<Decimal, PlanError> {
    lhs.checked_sub(rhs)
        .filter(|diff| {
            diff.scale() >= lhs.scale().max(rhs.scale())
                || (diff.checked_add(rhs) == Some(lhs) && lhs.checked_sub(*diff) == Some(rhs))
        })
        .ok_or_else(|| error::arithmetic_overflow("subtraction"))
}

/// Rounds a nonnegative quantity up to a positive lot multiple.
pub fn ceil_to_multiple(qty: Decimal, multiple: Decimal) -> Result<Decimal, PlanError> {
    let remainder = lot_remainder(qty, multiple)?;
    if remainder.is_zero() {
        return Ok(qty);
    }
    if qty < multiple {
        return Ok(multiple);
    }
    checked_add(qty, checked_sub(multiple, remainder)?)
}

/// Returns `qty * numerator / denominator`, rounded up once to six places.
///
/// Uses whole numbers, so the product of two long quantities stays exact.
///
/// # Errors
///
/// Returns an error for a negative number, a zero denominator or a result out of range.
pub fn ceil_ratio(
    qty: Decimal,
    numerator: Decimal,
    denominator: Decimal,
) -> Result<Decimal, PlanError> {
    let (dividend, divisor) = ratio(qty, numerator, denominator, REQUIREMENT_SCALE)?;
    decimal(dividend.div_ceil(divisor), REQUIREMENT_SCALE)
}

/// Returns `qty * numerator / denominator`, rounded down once to a whole number.
///
/// Like [ceil_ratio], this rounds the exact quotient.
///
/// # Errors
///
/// Returns an error for a negative number, a zero denominator or a result out of range.
pub fn floor_ratio(
    qty: Decimal,
    numerator: Decimal,
    denominator: Decimal,
) -> Result<Decimal, PlanError> {
    let (dividend, divisor) = ratio(qty, numerator, denominator, 0)?;
    decimal(dividend / divisor, 0)
}

fn decimal(units: u128, scale: u32) -> Result<Decimal, PlanError> {
    i128::try_from(units)
        .ok()
        .and_then(|units| Decimal::try_from_i128_with_scale(units, scale).ok())
        .map(|rounded| rounded.normalize())
        .ok_or_else(|| error::arithmetic_overflow("quantity ratio"))
}

// Returns whole numbers whose quotient is the ratio in units of the given scale.
fn ratio(
    qty: Decimal,
    numerator: Decimal,
    denominator: Decimal,
    scale: u32,
) -> Result<(u128, u128), PlanError> {
    if qty < Decimal::ZERO {
        return Err(error::invalid_quantity("quantity to convert", qty));
    }
    if denominator.is_zero() {
        return Err(error::division_by_zero("quantity ratio"));
    }
    if numerator < Decimal::ZERO || denominator < Decimal::ZERO {
        return Err(error::invalid_quantity(
            "quantity ratio",
            numerator.min(denominator),
        ));
    }
    let overflow = || error::arithmetic_overflow("quantity ratio");
    let (qty, numerator) = (qty.normalize(), numerator.normalize());
    let denominator = denominator.normalize();
    let up = scale + denominator.scale();
    let down = qty.scale() + numerator.scale();
    let power = |places: u32| 10_u128.checked_pow(places).ok_or_else(overflow);
    let product = qty
        .mantissa()
        .unsigned_abs()
        .checked_mul(numerator.mantissa().unsigned_abs())
        .and_then(|n| n.checked_mul(power(up.saturating_sub(down)).ok()?))
        .ok_or_else(overflow)?;
    let divisor = denominator
        .mantissa()
        .unsigned_abs()
        .checked_mul(power(down.saturating_sub(up))?)
        .ok_or_else(overflow)?;
    Ok((product, divisor))
}

/// Rounds a nonnegative quantity down to a positive lot multiple.
pub fn floor_to_multiple(qty: Decimal, multiple: Decimal) -> Result<Decimal, PlanError> {
    checked_sub(qty, lot_remainder(qty, multiple)?)
}

// Dividing first could round a near-integer quotient across a lot boundary.
fn lot_remainder(qty: Decimal, multiple: Decimal) -> Result<Decimal, PlanError> {
    if qty < Decimal::ZERO {
        return Err(error::invalid_quantity("lot quantity", qty));
    }
    if multiple.is_zero() {
        return Err(error::division_by_zero("order_multiple"));
    }
    if multiple < Decimal::ZERO {
        return Err(error::invalid_quantity("order_multiple", multiple));
    }
    qty.checked_rem(multiple)
        .ok_or_else(|| error::arithmetic_overflow("lot remainder"))
}

/// Returns the smaller quantity.
pub fn min(lhs: Decimal, rhs: Decimal) -> Decimal {
    lhs.min(rhs)
}

/// Returns the larger quantity.
pub fn max(lhs: Decimal, rhs: Decimal) -> Decimal {
    lhs.max(rhs)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: Decimal = Decimal::ONE;
    const ZERO: Decimal = Decimal::ZERO;
    const ONE_HUNDRED: Decimal = Decimal::ONE_HUNDRED;

    #[test]
    fn claims_exclude_receipts_after_capping_the_order() {
        let ordered = Decimal::from(8);
        let started = Decimal::TEN;
        let built = Decimal::from(3);
        assert_eq!(
            after_loss(ordered, started, ONE, built),
            (ordered, Decimal::from(5))
        );
        assert_eq!(
            after_loss(ordered, started, Decimal::new(325, 2), built),
            (Decimal::new(675, 2), Decimal::new(375, 2))
        );
        assert_eq!(
            after_loss(ordered, started, Decimal::from(7), built),
            (built, ZERO)
        );
    }

    #[test]
    fn component_rounds_half_up_at_six_places() -> Result<(), PlanError> {
        for (input, expected) in [
            (12_345_664, 1_234_566),
            (12_345_665, 1_234_567),
            (12_345_666, 1_234_567),
            (5, 1),
        ] {
            let qty =
                component_requirement(ONE, Decimal::new(input, 7), ONE, ONE, Decimal::ONE_HUNDRED)?;
            assert_eq!(qty, Decimal::new(expected, 6));
        }
        Ok(())
    }

    #[test]
    fn component_accepts_a_high_precision_product_with_scrap() -> Result<(), PlanError> {
        let qty = component_requirement(
            Decimal::new(1_234_567_891, 6),
            Decimal::new(333_333, 6),
            Decimal::new(22_046_226, 12),
            ONE,
            Decimal::new(98_780_554, 6),
        )?;
        assert_eq!(qty, Decimal::new(9_185, 6));
        Ok(())
    }

    #[test]
    fn inexact_product_cannot_decide_a_near_midpoint() {
        let parent = Decimal::new(1, 6);
        let per_unit = Decimal::new(499_999_999_999, 12);
        let rate = Decimal::new(1_000_000_000_002, 12);
        // The exact numerator is 0.0000005 - 2e-30, but Decimal stores 0.0000005.
        // The second divisor puts the stored quotient just off the midpoint.
        for stock in [ONE, Decimal::new(1_000_000_000_000_000_001, 18)] {
            let err = component_requirement(parent, per_unit, rate, stock, Decimal::ONE_HUNDRED)
                .unwrap_err();
            assert!(err.is_arithmetic_overflow());
        }
    }

    #[test]
    fn inexact_product_far_from_a_midpoint_still_rounds() -> Result<(), PlanError> {
        // The same inexact numerator divided by 0.4 gives just under 0.00000125.
        let qty = component_requirement(
            Decimal::new(1, 6),
            Decimal::new(499_999_999_999, 12),
            Decimal::new(1_000_000_000_002, 12),
            Decimal::new(4, 1),
            Decimal::ONE_HUNDRED,
        )?;
        assert_eq!(qty, Decimal::new(1, 6));
        Ok(())
    }

    #[test]
    fn inexact_phantom_product_cannot_decide_a_leaf_midpoint() -> Result<(), PlanError> {
        let inner = component_basis(
            Decimal::new(1, 6).into(),
            Decimal::new(499_999_999_999, 12),
            Decimal::new(1_000_000_000_002, 12),
            Decimal::new(4, 1),
            Decimal::ONE_HUNDRED,
        )?;
        assert_eq!(inner.rounded()?, Decimal::new(1, 6));
        // Doubling the inner quantity puts the stored result at 0.0000025,
        // but the exact result is smaller by 1e-29.
        let leaf = component_basis(inner, Decimal::from(2), ONE, ONE, Decimal::ONE_HUNDRED)?;
        assert!(leaf.rounded().unwrap_err().is_arithmetic_overflow());
        Ok(())
    }

    #[test]
    fn division_preserves_the_side_of_an_apparent_midpoint() -> Result<(), PlanError> {
        for (rate, expected) in [
            ("1.0000000000000000000000000001", 1),
            ("1", 2),
            ("0.9999999999999999999999999999", 2),
        ] {
            let qty = component_requirement(
                ONE,
                Decimal::new(15, 7),
                ONE,
                rate.parse().unwrap(),
                Decimal::ONE_HUNDRED,
            )?;
            assert_eq!(qty, Decimal::new(expected, 6), "parent stock rate {rate}");
        }
        Ok(())
    }

    #[test]
    fn intermediate_rounding_requires_sufficient_significant_digits() -> Result<(), PlanError> {
        let rate = Decimal::new(1, 10);
        let per_unit = Decimal::new(11, 1);
        // Both products have a nonzero 29th place, on opposite sides of 1e-10.
        let above = "0.0000000001000000000000000001".parse().unwrap();
        let below = "0.0000000000900000000000000001".parse().unwrap();
        assert_eq!(
            component_requirement(above, per_unit, ONE, rate, Decimal::ONE_HUNDRED)?,
            per_unit
        );
        let err =
            component_requirement(below, per_unit, ONE, rate, Decimal::ONE_HUNDRED).unwrap_err();
        assert!(err.is_arithmetic_overflow());
        Ok(())
    }

    #[test]
    fn component_applies_scrap_once_before_rounding() -> Result<(), PlanError> {
        let gross = component_requirement(
            12.into(),
            Decimal::new(125, 2),
            6.into(),
            4.into(),
            Decimal::new(95_238_095, 6),
        )?;
        assert_eq!(gross, Decimal::new(23_625, 3));

        // The net 0.0000004 would vanish if rounded before division by 0.8.
        let tiny = component_requirement(ONE, Decimal::new(4, 6), ONE, 10.into(), 80.into())?;
        assert_eq!(tiny, Decimal::new(1, 6));
        Ok(())
    }

    #[test]
    fn positive_requirement_cannot_round_to_zero() {
        let err = component_requirement(ONE, Decimal::new(49, 8), ONE, ONE, Decimal::ONE_HUNDRED)
            .unwrap_err();
        assert!(err.is_requirement_rounded_to_zero());

        // Dividing by ten exhausts Decimal's scale just below the midpoint.
        let below = "0.0000049999999999999999999999".parse().unwrap();
        let err =
            component_requirement(ONE, below, ONE, Decimal::TEN, Decimal::ONE_HUNDRED).unwrap_err();
        assert!(err.is_requirement_rounded_to_zero());
    }

    #[test]
    fn component_reports_overflow_even_if_dividing_first_would_fit() {
        let err = component_requirement(Decimal::MAX, ONE, ONE, 2.into(), ONE).unwrap_err();
        assert!(err.is_arithmetic_overflow());
        let err = component_requirement(
            Decimal::MAX,
            ONE,
            ONE,
            Decimal::new(1, 1),
            Decimal::ONE_HUNDRED,
        )
        .unwrap_err();
        assert!(err.is_arithmetic_overflow());

        // The half unit in MAX / 2 cannot be represented at this magnitude.
        let err = component_requirement(Decimal::MAX, ONE, ONE, 2.into(), Decimal::ONE_HUNDRED)
            .unwrap_err();
        assert!(err.is_arithmetic_overflow());
    }

    #[test]
    fn balances_and_tiny_products_must_be_exact() -> Result<(), PlanError> {
        let tenth = Decimal::new(1, 1);
        let max = Decimal::MAX;
        assert!(
            checked_add(max, tenth)
                .unwrap_err()
                .is_arithmetic_overflow()
        );
        assert!(
            checked_sub(max, tenth)
                .unwrap_err()
                .is_arithmetic_overflow()
        );

        let smallest = Decimal::new(1, 28);
        // Rounding the first product from 1.1e-28 to 1e-28 would yield 1 instead of 1.1.
        let err = component_requirement(
            smallest,
            Decimal::new(11, 1),
            ONE,
            smallest,
            Decimal::ONE_HUNDRED,
        )
        .unwrap_err();
        assert!(err.is_arithmetic_overflow());
        let exact = component_requirement(
            Decimal::new(2, 28),
            Decimal::new(5, 1),
            ONE,
            smallest,
            Decimal::ONE_HUNDRED,
        )?;
        assert_eq!(exact, ONE);
        Ok(())
    }

    #[test]
    fn component_rejects_invalid_inputs() {
        assert!(
            component_requirement(ONE, ONE, ONE, ZERO, Decimal::ONE_HUNDRED)
                .unwrap_err()
                .is_division_by_zero()
        );
        for args in [
            [ZERO, ONE, ONE, ONE, ZERO],
            [ONE, ZERO, ONE, ONE, ZERO],
            [ONE, ONE, -ONE, ONE, ZERO],
            [ONE, ONE, ONE, -ONE, ZERO],
            [ONE, ONE, ONE, ONE, -ONE],
        ] {
            let [parent, per_unit, rate, stock, scrap] = args;
            let err = component_requirement(parent, per_unit, rate, stock, scrap).unwrap_err();
            assert!(err.is_invalid_quantity());
        }
    }

    #[test]
    fn balances_can_be_signed_and_retain_fractional_digits() -> Result<(), PlanError> {
        let fraction = Decimal::new(1, 8);
        assert_eq!(checked_add(ONE, fraction)?, Decimal::new(100_000_001, 8));
        assert_eq!(checked_sub(ZERO, fraction)?, -fraction);
        assert_eq!(min(fraction, -fraction), -fraction);
        assert_eq!(max(-fraction, fraction), fraction);
        Ok(())
    }

    #[test]
    fn ratios_round_up_without_losing_a_long_product() -> Result<(), PlanError> {
        let big: Decimal = "999999999999.999999".parse().unwrap();
        assert_eq!(ceil_ratio(big, big, big)?, big);
        assert_eq!(
            ceil_ratio(Decimal::TEN, ONE_HUNDRED, 95.into())?,
            Decimal::new(10_526_316, 6)
        );
        assert_eq!(
            ceil_ratio(Decimal::new(1, 9), ONE, ONE)?,
            Decimal::new(1, 6)
        );
        assert_eq!(ceil_ratio(ZERO, ONE, 3.into())?, ZERO);
        assert!(
            ceil_ratio(-ONE, ONE, ONE)
                .unwrap_err()
                .is_invalid_quantity()
        );
        assert!(
            ceil_ratio(ONE, ONE, ZERO)
                .unwrap_err()
                .is_division_by_zero()
        );
        assert!(
            ceil_ratio(Decimal::MAX, Decimal::MAX, ONE)
                .unwrap_err()
                .is_arithmetic_overflow()
        );
        Ok(())
    }

    #[test]
    fn a_whole_quotient_rounds_down_exactly() -> Result<(), PlanError> {
        for (units, percent, good) in [
            ("106", "95", 100),
            ("1", "99.999999", 0),
            ("100", "99", 99),
            ("200", "99.5", 199),
            ("0", "95", 0),
        ] {
            let (units, percent): (Decimal, Decimal) =
                (units.parse().unwrap(), percent.parse().unwrap());
            let whole = floor_ratio(units, percent, ONE_HUNDRED)?;
            assert_eq!(whole, good.into(), "{units} at {percent}");
            assert_eq!(whole.scale(), 0);
        }
        assert!(
            floor_ratio(-ONE, ONE, ONE)
                .unwrap_err()
                .is_invalid_quantity()
        );
        assert!(
            floor_ratio(ONE, ONE, ZERO)
                .unwrap_err()
                .is_division_by_zero()
        );
        assert!(
            floor_ratio(Decimal::MAX, Decimal::MAX, ONE)
                .unwrap_err()
                .is_arithmetic_overflow()
        );
        Ok(())
    }

    fn whole_need(numerator: &str, denominator: &str) -> Result<Decimal, PlanError> {
        let numerator: Decimal = numerator.parse().unwrap();
        component_basis(
            ONE.into(),
            numerator,
            ONE,
            denominator.parse().unwrap(),
            Decimal::ONE_HUNDRED,
        )?
        .required(true)
    }

    #[test]
    fn a_whole_need_rounds_up_without_a_tolerance() -> Result<(), PlanError> {
        for (numerator, denominator, need) in [
            ("4.08", "1", 5),
            ("4", "1", 4),
            ("100.0002", "1", 101),
            ("3", "3", 1),
            ("4", "3", 2),
            ("0.0000000000000000000000000001", "1", 1),
            // The quotients of Decimal are 1 and 3 here.
            ("1", "0.9999999999999999999999999999", 2),
            ("1", "1.0000000000000000000000000001", 1),
            ("3", "0.9999999999999999999999999999", 4),
            ("1", "3333333333333333333333333333", 1),
            ("1000", "0.333333333333333333333333333", 3001),
        ] {
            let need = Decimal::from(need);
            assert_eq!(
                whole_need(numerator, denominator)?,
                need,
                "{numerator} / {denominator}"
            );
        }
        let huge = whole_need("79228162514264337593543950335", "0.5").unwrap_err();
        assert!(huge.is_arithmetic_overflow());
        // Other items keep the rounding to six places.
        let basis = component_basis(
            ONE.into(),
            Decimal::new(408, 2),
            ONE,
            ONE,
            Decimal::ONE_HUNDRED,
        )?;
        assert_eq!(basis.required(false)?, Decimal::new(408, 2));
        Ok(())
    }

    #[test]
    fn an_inexact_product_cannot_decide_a_whole_need() -> Result<(), PlanError> {
        // The exact product is 1 - 1e-30, but Decimal stores 1.
        let per_unit = Decimal::new(999_999_999_999_999, 15);
        let rate = Decimal::new(1_000_000_000_000_001, 15);
        let near = component_basis(ONE.into(), per_unit, rate, ONE, Decimal::ONE_HUNDRED)?;
        assert!(near.required(true).unwrap_err().is_arithmetic_overflow());
        // Far from a whole number the lost digits do not matter.
        let far = component_basis(near, Decimal::new(15, 1), ONE, ONE, Decimal::ONE_HUNDRED)?;
        assert_eq!(far.required(true)?, Decimal::TWO);
        // Nothing lies below a small need, so it is one unit.
        let small = component_basis(near, Decimal::new(1, 9), ONE, ONE, Decimal::ONE_HUNDRED)?;
        assert_eq!(small.required(true)?, ONE);
        Ok(())
    }

    #[test]
    fn overflowing_balances_and_lots_are_errors() {
        assert!(
            checked_add(Decimal::MAX, ONE)
                .unwrap_err()
                .is_arithmetic_overflow()
        );
        assert!(
            checked_sub(Decimal::MIN, ONE)
                .unwrap_err()
                .is_arithmetic_overflow()
        );
        assert!(
            ceil_to_multiple(Decimal::MAX, 2.into())
                .unwrap_err()
                .is_arithmetic_overflow()
        );
    }

    #[test]
    fn tiny_positive_quantity_rounds_up_to_one_lot() -> Result<(), PlanError> {
        assert_eq!(
            ceil_to_multiple(Decimal::new(1, 28), Decimal::TEN)?,
            Decimal::TEN
        );
        Ok(())
    }

    #[test]
    fn lot_rounding_respects_fractional_and_exact_multiples() -> Result<(), PlanError> {
        let step = Decimal::new(25, 2);
        for exact in [ZERO, step, ONE] {
            assert_eq!(ceil_to_multiple(exact, step)?, exact);
            assert_eq!(floor_to_multiple(exact, step)?, exact);
        }
        assert_eq!(
            ceil_to_multiple(Decimal::new(51, 2), step)?,
            Decimal::new(75, 2)
        );
        assert_eq!(
            floor_to_multiple(Decimal::new(51, 2), step)?,
            Decimal::new(5, 1)
        );
        assert_eq!(floor_to_multiple(ONE, 2.into())?, ZERO);
        Ok(())
    }

    #[test]
    fn lot_rounding_rejects_negative_quantities_and_nonpositive_multiples() {
        for round in [ceil_to_multiple, floor_to_multiple] {
            assert!(round(ONE, ZERO).unwrap_err().is_division_by_zero());
            assert!(round(ONE, -ONE).unwrap_err().is_invalid_quantity());
            assert!(round(-ONE, ONE).unwrap_err().is_invalid_quantity());
        }
    }
}
