//! Checked work durations and precedence lags (sections 3.1–3.2).
//!
//! The caller resolves the table named by a working-day lag and passes
//! its sorted, disjoint working days. Missing references are caller errors.
//! Wall lags ignore the slice, so callers may pass an empty slice.

use rust_decimal::Decimal;

use crate::{EdgeLag, RunDuration, SchedError, SchedOperation, SchedTime, SiteWorkingDay, error};

/// Returns a resource's efficiency after checking its sign and precision (C17).
pub(crate) fn efficiency(resource_key: &str, factor: Decimal) -> Result<Decimal, SchedError> {
    if factor <= Decimal::ZERO {
        return Err(error::invalid_duration(format!(
            "{resource_key}: efficiency must be positive"
        )));
    }
    if factor.normalize().scale() > 4 {
        return Err(error::invalid_duration(format!(
            "{resource_key}: efficiency exceeds 4 decimal places"
        )));
    }
    Ok(factor)
}

fn invalid_run(order_key: &str, op: &SchedOperation, reason: &str) -> SchedError {
    error::invalid_duration(format!("{order_key}/{}: {reason}", op.durable_key))
}

/// Checks remaining quantity and rate, including precision at zero quantity (C17).
pub(crate) fn check_run(order_key: &str, op: &SchedOperation) -> Result<(), SchedError> {
    if op.remaining_qty < Decimal::ZERO {
        return Err(invalid_run(order_key, op, "remaining quantity is negative"));
    }
    if let RunDuration::ConvertedRate {
        base_units,
        conversion,
        ..
    } = op.run_duration
        && (base_units <= Decimal::ZERO
            || conversion <= Decimal::ZERO
            || op.remaining_qty.is_zero())
    {
        return Err(invalid_run(
            order_key,
            op,
            "converted work and unit rate must be positive",
        ));
    }
    if let RunDuration::RatePerHour(rate) | RunDuration::ConvertedRate { rate, .. } =
        op.run_duration
    {
        if rate.normalize().scale() > 6 {
            return Err(invalid_run(
                order_key,
                op,
                "run rate exceeds 6 decimal places",
            ));
        }
        if op.remaining_qty > Decimal::ZERO && rate <= Decimal::ZERO {
            return Err(invalid_run(order_key, op, "run rate must be positive"));
        }
    }
    Ok(())
}

/// Computes run work in whole seconds even for unscheduled operations (C1, C5).
///
/// Fixed seconds pass through. For a rate and positive quantity, take a
/// single checked ceiling of (quantity × 3600) / (rate × efficiency).
/// Zero quantity at a rate takes zero seconds. The caller supplies the
/// order's durable key and a positive efficiency factor with at most four
/// decimal places, or the nominal factor one.
///
/// # Errors
///
/// Return invalid duration with both durable keys for an invalid quantity,
/// invalid rate or unrepresentable arithmetic.
pub fn run_s(
    order_key: &str,
    op: &SchedOperation,
    efficiency_factor: Decimal,
) -> Result<u64, SchedError> {
    check_run(order_key, op)?;
    let (units, rate, conversion) = match op.run_duration {
        RunDuration::FixedSeconds(seconds) => return Ok(seconds),
        RunDuration::RatePerHour(_) if op.remaining_qty.is_zero() => return Ok(0),
        RunDuration::RatePerHour(rate) => (op.remaining_qty, rate, Decimal::ONE),
        RunDuration::ConvertedRate {
            rate,
            conversion,
            base_units,
        } => (base_units, rate, conversion),
    };

    let overflow = || {
        invalid_run(
            order_key,
            op,
            "run duration product exceeds Decimal precision",
        )
    };
    let numerator = exact_product(units, Decimal::from(3600)).ok_or_else(overflow)?;
    let denominator = exact_product(rate, conversion)
        .and_then(|r| exact_product(r, efficiency_factor))
        .ok_or_else(overflow)?;
    ceil_ratio(numerator, denominator)
        .ok_or_else(|| invalid_run(order_key, op, "run seconds exceed u64"))
}

// Decimal can reduce the scale even on a successful checked multiplication.
// Every discarded place must be a trailing zero in the exact product.
fn exact_product(lhs: Decimal, rhs: Decimal) -> Option<Decimal> {
    let product = lhs.checked_mul(rhs)?;
    let mut left = lhs.mantissa();
    let mut right = rhs.mantissa();
    for _ in product.scale()..lhs.scale() + rhs.scale() {
        for factor in [2, 5] {
            if left % factor == 0 {
                left /= factor;
            } else if right % factor == 0 {
                right /= factor;
            } else {
                return None;
            }
        }
    }
    Some(product)
}

// Long division keeps the remainder even when Decimal division would round
// a positive fraction away at an integer boundary. Both inputs are positive.
fn ceil_ratio(numerator: Decimal, denominator: Decimal) -> Option<u64> {
    let n = numerator.mantissa().unsigned_abs();
    let d = denominator.mantissa().unsigned_abs();
    let mut whole = n.checked_div(d)?;
    let mut remainder = n % d;
    for _ in numerator.scale()..denominator.scale() {
        remainder = remainder.checked_mul(10)?;
        whole = whole.checked_mul(10)?.checked_add(remainder / d)?;
        remainder %= d;
    }
    // Shifting right can discard whole digits even for an exact division.
    let mut has_fraction = remainder != 0;
    for _ in denominator.scale()..numerator.scale() {
        has_fraction |= !whole.is_multiple_of(10);
        whole /= 10;
    }
    u64::try_from(whole)
        .ok()?
        .checked_add(u64::from(has_fraction))
}

/// Returns the earliest successor start for a predecessor finish (C5–C6).
///
/// Add wall seconds, returning `None` past the inclusive horizon, including
/// overflow. For zero working days select the first day ending strictly
/// after the finish. For N positive days take the Nth day starting strictly
/// after it. Return the later of finish and selected cutoff, or `None` if
/// the table runs out. Absence blocks placement without failing the run.
pub fn apply_lag(
    pred_end_at: SchedTime,
    lag: &EdgeLag,
    days: &[SiteWorkingDay],
    horizon_end_at: SchedTime,
) -> Option<SchedTime> {
    let target = match *lag {
        EdgeLag::WallSeconds(seconds) => {
            let start = SchedTime(pred_end_at.0.checked_add_unsigned(seconds)?);
            return (start <= horizon_end_at).then_some(start);
        }
        EdgeLag::WorkingDays { days: 0, .. } => {
            days.partition_point(|day| day.day_end_at <= pred_end_at)
        }
        EdgeLag::WorkingDays { days: count, .. } => {
            let first = days.partition_point(|day| day.day_start_at <= pred_end_at);
            first.checked_add(usize::try_from(count - 1).ok()?)?
        }
    };
    Some(pred_end_at.max(days.get(target)?.cutoff_at))
}

/// Returns when goods are usable after the finish of their production or transfer.
///
/// Give the goods processing as the lag, with the working days of the site that
/// receives the goods. The result is the same instant from which [crate::schedule]
/// lets the next operation start, see [apply_lag].
pub fn ready_after(
    finish_at: SchedTime,
    lag: &EdgeLag,
    days: &[SiteWorkingDay],
    horizon_end_at: SchedTime,
) -> Option<SchedTime> {
    apply_lag(finish_at, lag, days, horizon_end_at)
}

/// Returns the latest nonnegative finish allowed by a successor start (C7).
///
/// Subtract wall seconds. For working days find the last cutoff at or
/// before the start. For zero days bound the start by that day's end
/// minus one second. For N positive days step back N−1 entries and bound
/// the start by that day's start minus one second. Return `None` for a
/// missing cutoff or entry, or a negative answer, including underflow.
/// The caller clamps absence to zero for both reverse passes.
///
/// For nondecreasing cutoffs, or wall lags with a successor inside the
/// horizon, this is the greatest finish whose forward lag is defined and
/// at most the successor start. Wall subtraction itself has no horizon.
pub(crate) fn invert_lag(
    succ_start_at: SchedTime,
    lag: &EdgeLag,
    days: &[SiteWorkingDay],
) -> Option<SchedTime> {
    let finish = match *lag {
        EdgeLag::WallSeconds(seconds) => succ_start_at.0.checked_sub_unsigned(seconds)?,
        EdgeLag::WorkingDays { days: count, .. } => {
            let last = days
                .iter()
                .rposition(|day| day.cutoff_at <= succ_start_at)?;
            let boundary = if count == 0 {
                days[last].day_end_at
            } else {
                let next = last.checked_sub(usize::try_from(count - 1).ok()?)?;
                days[next].day_start_at
            };
            succ_start_at.0.min(boundary.0.checked_sub(1)?)
        }
    };
    (finish >= 0).then_some(SchedTime(finish))
}

#[cfg(test)]
mod tests {
    use proptest::{collection, prop_assert, proptest};
    use rust_decimal::Decimal;

    use super::{apply_lag, invert_lag};
    use crate::fixture::operation;
    use crate::{
        EdgeLag, ExtKey, ResourceSelector, RunDuration, SchedError, SchedTime, SiteWorkingDay,
    };

    const ONE: Decimal = Decimal::ONE;
    const ZERO: Decimal = Decimal::ZERO;

    fn run_s(qty: Decimal, run: &RunDuration, factor: Decimal) -> Result<u64, SchedError> {
        let saw = ResourceSelector::Specific(ExtKey("saw".into()));
        let mut op = operation("cut", 1, saw, run.clone());
        op.remaining_qty = qty;
        super::run_s("parts", &op, super::efficiency("saw", factor)?)
    }

    #[test]
    fn m4_each_step_uses_its_own_input() -> Result<(), SchedError> {
        let rate = RunDuration::RatePerHour(Decimal::TEN);
        assert_eq!(run_s(Decimal::from(200), &rate, ONE)?, 72_000);
        assert_eq!(run_s(Decimal::from(190), &rate, ONE)?, 68_400);
        Ok(())
    }

    #[test]
    fn rate_rounds_once_after_efficiency() -> Result<(), SchedError> {
        let rate = RunDuration::RatePerHour(Decimal::from(7));
        assert_eq!(run_s(Decimal::from(7), &rate, ONE)?, 3600);
        assert_eq!(run_s(ONE, &rate, ONE)?, 515);
        // Rounding 3600 / 7 first would give 1030 at half speed.
        assert_eq!(run_s(ONE, &rate, Decimal::new(5, 1))?, 1029);
        assert_eq!(run_s(ONE, &rate, Decimal::new(15, 1))?, 343);
        assert_eq!(run_s(Decimal::new(1, 3), &rate, ONE)?, 1);
        Ok(())
    }

    #[test]
    fn tiny_remainders_still_cost_a_second() -> Result<(), SchedError> {
        // Scale both sides of 3600 / (3600 - 10^-25) by 10^25 so the
        // rate is integral. Decimal division still rounds the ratio to 1.
        let qty = Decimal::from(10_u128.pow(25));
        let almost = Decimal::from(36 * 10_u128.pow(27) - 1);
        assert_eq!(run_s(qty, &RunDuration::RatePerHour(almost), ONE)?, 2);
        let fast = RunDuration::RatePerHour(Decimal::MAX);
        assert_eq!(run_s(Decimal::new(1, 28), &fast, ONE)?, 1);
        Ok(())
    }

    #[test]
    fn zero_quantity_skips_rate_but_preserves_fixed_work() -> Result<(), SchedError> {
        assert_eq!(run_s(ZERO, &RunDuration::RatePerHour(ZERO), ONE)?, 0);
        let fixed = RunDuration::FixedSeconds(17);
        assert_eq!(run_s(ZERO, &fixed, Decimal::from(2))?, 17);
        assert_eq!(run_s(ONE, &fixed, Decimal::new(5, 1))?, 17);
        Ok(())
    }

    #[test]
    fn invalid_duration_inputs_are_rejected() {
        for bad in [ZERO, -ONE] {
            assert!(
                run_s(ONE, &RunDuration::RatePerHour(bad), ONE)
                    .is_err_and(|e| e.is_invalid_duration())
            );
            assert!(
                run_s(ONE, &RunDuration::RatePerHour(ONE), bad)
                    .is_err_and(|e| e.is_invalid_duration())
            );
        }
        assert!(
            run_s(-ONE, &RunDuration::FixedSeconds(5), ONE).is_err_and(|e| e.is_invalid_duration())
        );
    }

    #[test]
    fn duration_rejects_product_and_run_s_overflow() -> Result<(), SchedError> {
        let max_s = Decimal::from(u64::MAX);
        let per_second = Decimal::from(3600);
        assert_eq!(
            run_s(max_s, &RunDuration::RatePerHour(per_second), ONE)?,
            u64::MAX
        );
        for (qty, rate, factor) in [
            (Decimal::MAX, ONE, ONE),
            (ONE, Decimal::MAX, Decimal::from(2)),
            (ONE, Decimal::MAX, Decimal::new(5, 1)),
            (ONE, Decimal::new(1, 28), Decimal::new(5, 1)),
            (max_s + Decimal::new(1, 1), per_second, ONE),
        ] {
            assert!(
                run_s(qty, &RunDuration::RatePerHour(rate), factor)
                    .is_err_and(|e| e.is_invalid_duration())
            );
        }
        Ok(())
    }

    fn day(start: i64, end: i64, cutoff: i64) -> SiteWorkingDay {
        SiteWorkingDay {
            day_start_at: SchedTime(start),
            day_end_at: SchedTime(end),
            cutoff_at: SchedTime(cutoff),
        }
    }

    // Origin Friday 00:00, receiving cutoff 08:00 on each working day.
    fn weekdays() -> [SiteWorkingDay; 3] {
        [
            day(0, 86_400, 28_800),
            day(259_200, 345_600, 288_000),
            day(345_600, 432_000, 374_400),
        ]
    }

    const HORIZON: SchedTime = SchedTime(432_000);

    fn working(days: u32) -> EdgeLag {
        EdgeLag::WorkingDays {
            site_day_table_id: ExtKey("site".into()),
            days,
        }
    }

    #[test]
    fn positive_lag_skips_weekend_and_exact_day_start() {
        let table = weekdays();
        let forward = |end, n| apply_lag(SchedTime(end), &working(n), &table, HORIZON);
        assert_eq!(forward(60_000, 1), Some(SchedTime(288_000))); // Friday
        assert_eq!(forward(120_000, 1), Some(SchedTime(288_000))); // Saturday
        assert_eq!(forward(259_200, 1), Some(SchedTime(374_400))); // Monday 00:00
        assert_eq!(forward(60_000, 2), Some(SchedTime(374_400)));
    }

    #[test]
    fn saturday_overtime_counts_only_from_before_saturday() {
        let [fri, mon, tue] = weekdays();
        let table = [fri, day(86_400, 172_800, 115_200), mon, tue];
        let forward = |end| apply_lag(SchedTime(end), &working(1), &table, HORIZON);
        assert_eq!(forward(60_000), Some(SchedTime(115_200)));
        assert_eq!(forward(120_000), Some(SchedTime(288_000)));
        assert_eq!(
            invert_lag(SchedTime(288_000), &working(2), &table),
            Some(SchedTime(86_399))
        );
    }

    #[test]
    fn zero_days_uses_cutoff_until_the_exclusive_end() {
        let forward = |end| apply_lag(SchedTime(end), &working(0), &weekdays(), HORIZON);
        assert_eq!(forward(0), Some(SchedTime(28_800)));
        assert_eq!(forward(60_000), Some(SchedTime(60_000)));
        assert_eq!(forward(86_400), Some(SchedTime(288_000)));
    }

    #[test]
    fn exhausted_table_blocks_forward_lag() {
        for (end, n) in [(432_000, 0), (345_600, 1), (259_200, 2), (0, u32::MAX)] {
            assert_eq!(
                apply_lag(SchedTime(end), &working(n), &weekdays(), HORIZON),
                None
            );
        }
    }

    #[test]
    fn inverse_bounds_the_last_feasible_second() {
        let inverse = |start, n| invert_lag(SchedTime(start), &working(n), &weekdays());
        assert_eq!(inverse(60_000, 0), Some(SchedTime(60_000)));
        assert_eq!(inverse(287_999, 0), Some(SchedTime(86_399)));
        assert_eq!(inverse(288_000, 1), Some(SchedTime(259_199)));
        assert_eq!(inverse(374_400, 1), Some(SchedTime(345_599)));
        assert_eq!(inverse(374_400, 2), Some(SchedTime(259_199)));
    }

    #[test]
    fn inverse_requires_a_cutoff_enough_days_and_a_nonnegative_finish() {
        assert_eq!(invert_lag(HORIZON, &working(0), &[]), None);
        let inverse = |start, n| invert_lag(SchedTime(start), &working(n), &weekdays());
        assert_eq!(inverse(28_799, 0), None);
        assert_eq!(inverse(28_800, 1), None); // Friday starts at zero.
        assert_eq!(inverse(288_000, 3), None);
        assert_eq!(inverse(374_400, u32::MAX), None);
    }

    #[test]
    fn wall_lag_respects_horizon_origin_and_overflow() {
        let lag = EdgeLag::WallSeconds(5);
        let forward = |end| apply_lag(SchedTime(end), &lag, &[], SchedTime(10));
        assert_eq!(forward(5), Some(SchedTime(10)));
        assert_eq!(forward(6), None);
        // The inverse only bounds by the successor, even beyond the horizon.
        assert_eq!(invert_lag(SchedTime(11), &lag, &[]), Some(SchedTime(6)));
        assert_eq!(forward(i64::MAX), None);
        assert_eq!(invert_lag(SchedTime(10), &lag, &[]), Some(SchedTime(5)));
        assert_eq!(invert_lag(SchedTime(5), &lag, &[]), Some(SchedTime(0)));
        assert_eq!(invert_lag(SchedTime(4), &lag, &[]), None);
        let huge = EdgeLag::WallSeconds(u64::MAX);
        assert_eq!(invert_lag(HORIZON, &huge, &[]), None);
        assert_eq!(apply_lag(SchedTime(0), &huge, &[], HORIZON), None);
    }

    proptest! {
        #[test]
        fn inverse_is_the_greatest_feasible_finish(
            rows in collection::vec((0..5_i64, 0..8_i64, 1..8_i64), 0..12),
            start in 0..150_i64,
            count in 0..6_u32,
        ) {
            // Each row gives the gap, seconds before cutoff and seconds after
            // it. In-day cutoffs ensure forward lag is monotone until exhaustion.
            let mut end = 0;
            let mut table = Vec::new();
            for (gap, before, after) in rows {
                let begin = end + gap;
                let cutoff = begin + before;
                end = cutoff + after;
                table.push(day(begin, end, cutoff));
            }
            let succ = SchedTime(start);
            for lag in [working(count), EdgeLag::WallSeconds(u64::from(count))] {
                let feasible = |t| apply_lag(SchedTime(t), &lag, &table, HORIZON)
                    .is_some_and(|earliest| earliest <= succ);
                if let Some(SchedTime(t)) = invert_lag(succ, &lag, &table) {
                    prop_assert!(t >= 0);
                    prop_assert!(feasible(t));
                    prop_assert!(!feasible(t + 1));
                } else {
                    prop_assert!(!feasible(0));
                }
            }
        }
    }
}
