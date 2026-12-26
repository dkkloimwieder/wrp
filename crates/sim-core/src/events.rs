//! Random events of a simulation run.
//!
//! Each function returns the value of one event for one business key. It has no state, so the
//! caller can ask at any time, in any order and more than one time. A second attempt of the
//! same operation gets the same value. Two policies get the same value too.
//!
//! The functions take validated numbers. If an event is off, do not call its function. A
//! change of 0 percent is not the same as "off", because "off" uses the planned quantity with
//! its allowance.
//!
//! The [Distribution] of a range decides which of its values are common. Two ranges with the
//! same distribution give the same place inside the range for the same key.
//!
//! Settings have at most six decimal places. All calculations use whole millionths, so the
//! result is exact and the same on every machine. No floating point is used.

#![deny(clippy::float_arithmetic)]

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

use rust_decimal::Decimal;

use crate::random::{Distribution, EventType, Generator, Trial, draw, rounded_days};
use crate::vendors::Reliability;

/// Millionths in one unit.
const MICROS: u64 = 1_000_000;
/// Decimal places of a setting, a factor and a stock quantity.
const PLACES: u32 = 6;
/// Decimal places of a percent change. Its factor is then exact in millionths.
const CHANGE_PLACES: u32 = 4;
/// The highest percent change.
const MAX_CHANGE: u32 = 1_000;
/// The largest value of a range. It stays below `random::MAX_VALUE` in millionths.
const MAX_SETTING: u32 = 100_000;
/// Millionths in 100 percent.
const ALL_MICROS: u64 = 100 * MICROS;
/// Divisor of a scrap percentage that leaves a thousandth of the scrapped units.
const SCRAP_DIVISOR: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);

/// A setting that the random events cannot use.
#[derive(Debug)]
pub struct EventError {
    error_type: ErrorType,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum ErrorType {
    #[error("{value} is outside the limits. Use a value from {low} to {high}.")]
    OutOfBounds {
        value: Decimal,
        low: Decimal,
        high: Decimal,
    },
    #[error("{0} has more than {1} decimal places")]
    TooPrecise(Decimal, u32),
    #[error("{low} is above {high}")]
    OutOfOrder { low: Decimal, high: Decimal },
}

impl EventError {
    /// Returns true if a value is below or above its limits.
    #[must_use]
    pub fn is_out_of_bounds(&self) -> bool {
        matches!(self.error_type, ErrorType::OutOfBounds { .. })
    }

    /// Returns true if a value has too many decimal places.
    #[must_use]
    pub fn is_too_precise(&self) -> bool {
        matches!(self.error_type, ErrorType::TooPrecise(..))
    }

    /// Returns true if the values of a range are not in ascending order.
    #[must_use]
    pub fn is_out_of_order(&self) -> bool {
        matches!(self.error_type, ErrorType::OutOfOrder { .. })
    }
}

impl From<ErrorType> for EventError {
    fn from(error_type: ErrorType) -> Self {
        Self {
            error_type,
            backtrace: Backtrace::capture(),
        }
    }
}

impl fmt::Display for EventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.error_type)?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl std::error::Error for EventError {}

/// Converts a setting to millionths after a check of its limits.
fn micros(value: Decimal, low: Decimal, high: Decimal) -> Result<u64, EventError> {
    let out_of_bounds = ErrorType::OutOfBounds { value, low, high };
    if value < low || value > high {
        return Err(out_of_bounds.into());
    }
    let exact = value.normalize();
    if exact.scale() > PLACES {
        return Err(ErrorType::TooPrecise(value, PLACES).into());
    }
    let mantissa = u64::try_from(exact.mantissa()).map_err(|_| out_of_bounds)?;
    Ok(mantissa * 10_u64.pow(PLACES - exact.scale()))
}

/// A range with a distribution. Its values are from 0 to 100,000.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    low: u64,
    high: u64,
    distribution: Distribution,
}

impl Range {
    /// Checks both ends of a range. They can be equal.
    ///
    /// # Errors
    ///
    /// Returns [EventError] if `low` is above `high`, or if a value is outside 0 to
    /// 100,000 or has more than six decimal places.
    pub fn new(
        low: Decimal,
        high: Decimal,
        distribution: Distribution,
    ) -> Result<Self, EventError> {
        Self::up_to(MAX_SETTING.into(), low, high, distribution)
    }

    fn up_to(
        limit: Decimal,
        low: Decimal,
        high: Decimal,
        distribution: Distribution,
    ) -> Result<Self, EventError> {
        let limited = |value| micros(value, Decimal::ZERO, limit);
        let range = Self {
            low: limited(low)?,
            high: limited(high)?,
            distribution,
        };
        in_order(low, high)?;
        Ok(range)
    }

    fn draw(self, generator: &mut Generator) -> u64 {
        generator.ranged(self.distribution, self.low, self.high)
    }
}

fn in_order(low: Decimal, high: Decimal) -> Result<(), EventError> {
    if low > high {
        return Err(ErrorType::OutOfOrder { low, high }.into());
    }
    Ok(())
}

/// A range of percent changes from -100 to 1,000. The change 0 keeps the planned value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeRange(Range);

impl ChangeRange {
    /// Checks both ends of a range. They can be equal.
    ///
    /// # Errors
    ///
    /// Returns [EventError] if `low` is above `high`, or if a value is outside -100 to
    /// 1,000 or has more than four decimal places.
    pub fn new(
        low: Decimal,
        high: Decimal,
        distribution: Distribution,
    ) -> Result<Self, EventError> {
        let range = Range {
            low: factor_micros(low)?,
            high: factor_micros(high)?,
            distribution,
        };
        in_order(low, high)?;
        Ok(Self(range))
    }
}

/// Converts a percent change to its factor in millionths.
fn factor_micros(change: Decimal) -> Result<u64, EventError> {
    let (low, high) = (-Decimal::ONE_HUNDRED, Decimal::from(MAX_CHANGE));
    if change < low || change > high {
        let value = change;
        return Err(ErrorType::OutOfBounds { value, low, high }.into());
    }
    if change.normalize().scale() > CHANGE_PLACES {
        return Err(ErrorType::TooPrecise(change, CHANGE_PLACES).into());
    }
    // Four places of a percent are six places of the factor, so this is exact.
    let percent = micros(change - low, Decimal::ZERO, high - low)?;
    Ok(percent / 100)
}

/// A range of percentages from 0 to 100.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PercentRange(Range);

impl PercentRange {
    /// Checks both ends of a range. They can be equal.
    ///
    /// # Errors
    ///
    /// Returns [EventError] if `low` is above `high`, or if a value is outside 0 to 100 or
    /// has more than six decimal places.
    pub fn new(
        low: Decimal,
        high: Decimal,
        distribution: Distribution,
    ) -> Result<Self, EventError> {
        Range::up_to(Decimal::ONE_HUNDRED, low, high, distribution).map(Self)
    }
}

/// A percentage from 0 to 100.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Percent(u64);

impl Percent {
    /// Checks a percentage.
    ///
    /// # Errors
    ///
    /// Returns [EventError] if the value is outside 0 to 100 or has more than six decimal
    /// places.
    pub fn new(value: Decimal) -> Result<Self, EventError> {
        micros(value, Decimal::ZERO, Decimal::ONE_HUNDRED).map(Self)
    }
}

/// The mean of open hours between two stops of a station, above 0 and at most 100,000.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeanHours(u64);

impl MeanHours {
    /// Checks a mean number of hours.
    ///
    /// # Errors
    ///
    /// Returns [EventError] if the value is not from 0.000001 to 100,000 or has more than six
    /// decimal places.
    pub fn new(value: Decimal) -> Result<Self, EventError> {
        micros(value, Decimal::new(1, PLACES), MAX_SETTING.into()).map(Self)
    }
}

/// The mean of days between two outages of a vendor, above 0 and at most 100,000.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeanDays(u64);

impl TryFrom<Decimal> for MeanDays {
    type Error = EventError;

    fn try_from(value: Decimal) -> Result<Self, EventError> {
        micros(value, Decimal::new(1, PLACES), MAX_SETTING.into()).map(Self)
    }
}

/// The settings for the outages of vendors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VendorOutages {
    /// Mean calendar days from the end of an outage to the next one.
    pub mean_days: MeanDays,
    /// Calendar days of an outage.
    pub days: Range,
}

/// The chance and the days of a late order of one vendor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VendorDelay {
    late: u64,
    low: u64,
    likely: u64,
    high: u64,
}

impl VendorDelay {
    /// Checks the reliability of a vendor.
    ///
    /// # Errors
    ///
    /// Returns [EventError] if a value is outside its limits or has more than six decimal
    /// places, or if the days do not ascend.
    pub fn new(reliability: &Reliability) -> Result<Self, EventError> {
        let Reliability {
            on_time_pct,
            days_late_low: low,
            days_late_likely: likely,
            days_late_high: high,
        } = *reliability;
        in_order(low, likely)?;
        in_order(likely, high)?;
        let days = |value| micros(value, Decimal::ZERO, MAX_SETTING.into());
        Ok(Self {
            late: ALL_MICROS - micros(on_time_pct, Decimal::ZERO, Decimal::ONE_HUNDRED)?,
            low: days(low)?,
            likely: days(likely)?,
            high: days(high)?,
        })
    }
}

/// The settings for the stops of stations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StationStops {
    /// Mean open hours from the end of a repair to the next stop.
    pub mean_open: MeanHours,
    /// Repair time in elapsed hours.
    pub repair: Range,
}

/// The settings for late purchases or late transfers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LateOrders {
    /// The share of orders that are late.
    pub percent: Percent,
    /// The days that a late order is late.
    pub days: Range,
}

/// The business key of a purchase or a job.
///
/// Count purchases and jobs separately. Count only orders that became real.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderKey<'a> {
    /// The durable key of the item.
    pub item: &'a str,
    /// The durable key of the site.
    pub site: &'a str,
    /// The number of the order among the real orders of this item and site.
    pub number: u32,
}

/// The business key of a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferKey<'a> {
    /// The durable key of the item.
    pub item: &'a str,
    /// The durable key of the site that sends the goods.
    pub source_site: &'a str,
    /// The durable key of the site that receives the goods.
    pub destination_site: &'a str,
    /// The number of the transfer among the real transfers of this item between these sites.
    pub number: u32,
}

/// One stop of a station.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StationStop {
    /// Open seconds of the calendar from the end of the last repair to this stop.
    pub open_s: u64,
    /// Elapsed seconds of the repair.
    pub repair_s: u64,
}

/// Returns one stop of a station.
///
/// `station` is the durable key of the resource. It contains the site, because two sites can
/// use the same station code. Both times are at least one second, so that a list of stops
/// always moves forward.
#[must_use]
pub fn station_stop(trial: Trial, station: &str, number: u32, stops: StationStops) -> StationStop {
    let mut generator = draw(trial, EventType::StationStop, &[station], number, 0);
    // Always draw in this order. The open time must not change with the repair setting.
    let open = generator.exponential(stops.mean_open.0);
    let repair = stops.repair.draw(&mut generator);
    let seconds = |hours: u64| round_micros(hours * 3600).max(1);
    StationStop {
        open_s: seconds(open),
        repair_s: seconds(repair),
    }
}

/// Rounds millionths half up to a whole unit.
fn round_micros(micros: u64) -> u64 {
    (micros + MICROS / 2) / MICROS
}

/// Returns the whole days that a purchase is late. The value 0 means on time.
#[must_use]
pub fn purchase_days_late(trial: Trial, key: OrderKey<'_>, late: LateOrders) -> u32 {
    let texts = [key.item, key.site];
    days_late(trial, EventType::PurchaseDelay, &texts, key.number, late)
}

/// Returns the whole days that a purchase from a vendor with own values is late.
///
/// The random position is the one of [purchase_days_late], so the same order from another
/// vendor has the same luck.
#[must_use]
pub fn vendor_days_late(trial: Trial, key: OrderKey<'_>, delay: VendorDelay) -> u32 {
    let texts = [key.item, key.site];
    let mut generator = draw(trial, EventType::PurchaseDelay, &texts, key.number, 0);
    if !generator.chance(delay.late, ALL_MICROS) {
        return 0;
    }
    rounded_days(generator.triangular(delay.low, delay.likely, delay.high))
}

/// One time in which nothing of a vendor arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VendorOutage {
    /// Days between the last outage, or the start of the run, and this one.
    pub gap_days: u32,
    /// Days of the outage.
    pub days: u32,
}

/// Returns one outage of a vendor.
///
/// Both numbers are at least one day, so a list of outages always moves forward and two
/// outages never touch.
#[must_use]
pub fn vendor_outage(
    trial: Trial,
    vendor: &str,
    number: u32,
    outages: VendorOutages,
) -> VendorOutage {
    let mut generator = draw(trial, EventType::VendorOutage, &[vendor], number, 0);
    // Always draw in this order. The gap must not change with the length.
    let gap = generator.exponential(outages.mean_days.0);
    let Range {
        low,
        high,
        distribution,
    } = outages.days;
    VendorOutage {
        gap_days: rounded_days(gap),
        days: generator.whole_days(distribution, low, high),
    }
}

/// Returns the whole days that a transfer is late. The value 0 means on time.
#[must_use]
pub fn transfer_days_late(trial: Trial, key: TransferKey<'_>, late: LateOrders) -> u32 {
    let texts = [key.item, key.source_site, key.destination_site];
    days_late(trial, EventType::TransferDelay, &texts, key.number, late)
}

fn days_late(trial: Trial, event: EventType, texts: &[&str], number: u32, late: LateOrders) -> u32 {
    let mut generator = draw(trial, event, texts, number, 0);
    if !generator.chance(late.percent.0, ALL_MICROS) {
        return 0;
    }
    let Range {
        low,
        high,
        distribution,
    } = late.days;
    generator.whole_days(distribution, low, high)
}

/// A random factor with six decimal places.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Factor(u64);

impl Factor {
    /// Returns the factor as a decimal number.
    #[must_use]
    pub fn to_decimal(self) -> Decimal {
        Decimal::from_i128_with_scale(i128::from(self.0), PLACES)
    }

    /// Multiplies a duration by the factor and rounds up to a whole second.
    ///
    /// Returns `None` if the result does not fit into 64 bits.
    #[must_use]
    pub fn seconds(self, seconds: u64) -> Option<u64> {
        let product = u128::from(seconds) * u128::from(self.0);
        u64::try_from(product.div_ceil(u128::from(MICROS))).ok()
    }

    /// Returns `numerator * factor / denominator`, rounded half up to six decimal places.
    ///
    /// For the use of a part, `numerator` is the started units multiplied by the BOM quantity
    /// without allowance and by the rate of the component unit. `denominator` is the stock rate
    /// of the parent, or 1 without a conversion. Below a phantom, multiply both along the path.
    /// Do not divide or round before, or the result can differ from the quantity that MRP plans.
    ///
    /// Returns `None` if the numerator is negative, the denominator is not positive or the
    /// result is too large.
    #[must_use]
    pub fn quantity(self, numerator: Decimal, denominator: Decimal) -> Option<Decimal> {
        // Millionths of the factor are millionths of the result.
        rounded_product(numerator, self.0, denominator)
    }
}

/// Returns `quantity * factor / divisor` in millionths, rounded half up to a whole number.
fn rounded_product(quantity: Decimal, factor: u64, divisor: Decimal) -> Option<Decimal> {
    // Twice the value, rounded down, has all that the rounding needs.
    let product = u128::try_from(quantity.mantissa())
        .ok()?
        .checked_mul(2 * u128::from(factor))?;
    let units = u128::try_from(divisor.mantissa()).ok()?;
    let mut doubled = product.checked_div(units)?;
    let mut remainder = product % units;
    // Long division adds the places of the divisor. The remainder stays below 96 bits.
    for _ in quantity.scale()..divisor.scale() {
        remainder *= 10;
        doubled = doubled.checked_mul(10)?.checked_add(remainder / units)?;
        remainder %= units;
    }
    doubled /= 10_u128.pow(quantity.scale().saturating_sub(divisor.scale()));
    Decimal::try_from_i128_with_scale(i128::try_from(doubled.div_ceil(2)).ok()?, PLACES).ok()
}

/// Returns the factor for the setup time of one operation of a job.
///
/// `operation` is the operation number from the BOM.
#[must_use]
pub fn setup_factor(trial: Trial, job: OrderKey<'_>, operation: i32, range: ChangeRange) -> Factor {
    let texts = [job.item, job.site];
    factor(
        trial,
        EventType::SetupTime,
        &texts,
        job.number,
        operation,
        range,
    )
}

/// Returns the factor for the run time of one operation of a job.
///
/// `operation` is the operation number from the BOM.
#[must_use]
pub fn run_factor(trial: Trial, job: OrderKey<'_>, operation: i32, range: ChangeRange) -> Factor {
    let texts = [job.item, job.site];
    factor(
        trial,
        EventType::RunTime,
        &texts,
        job.number,
        operation,
        range,
    )
}

/// Returns the factor for the used quantity of one part of a job.
///
/// `path` has the durable key of each BOM line from the job to the part. It has more than one
/// key if the part is below a phantom. If a durable key is empty, use the ID of the BOM line.
#[must_use]
pub fn part_use_factor(
    trial: Trial,
    job: OrderKey<'_>,
    path: &[&str],
    range: ChangeRange,
) -> Factor {
    draw_part_use(trial, job, path, range).0
}

/// Returns the factor of a part and the generator after its draw.
fn draw_part_use(
    trial: Trial,
    job: OrderKey<'_>,
    path: &[&str],
    range: ChangeRange,
) -> (Factor, Generator) {
    let texts = [&[job.item, job.site], path].concat();
    let mut generator = draw(trial, EventType::PartUse, &texts, job.number, 0);
    let factor = Factor(range.0.draw(&mut generator));
    (factor, generator)
}

/// Returns the units of one part that a job really uses.
///
/// The value is the one of [Factor::quantity] with the factor of [part_use_factor]. If the
/// part is `whole`, the use is a whole number: the whole part of the value, and one more unit
/// with a probability equal to the fraction. More units of the job never use fewer parts.
///
/// Returns `None` in the same cases as [Factor::quantity].
#[must_use]
pub fn used_units(
    trial: Trial,
    job: OrderKey<'_>,
    path: &[&str],
    range: ChangeRange,
    numerator: Decimal,
    denominator: Decimal,
    whole: bool,
) -> Option<Decimal> {
    let (factor, mut generator) = draw_part_use(trial, job, path, range);
    let exact = factor.quantity(numerator, denominator)?;
    if !whole {
        return Some(exact);
    }
    let rest = u64::try_from(exact.fract() * Decimal::from(MICROS)).ok()?;
    let more = u8::from(generator.chance(rest, MICROS));
    exact.trunc().checked_add(more.into())
}

fn factor(
    trial: Trial,
    event: EventType,
    texts: &[&str],
    number: u32,
    part: i32,
    range: ChangeRange,
) -> Factor {
    let mut generator = draw(trial, event, texts, number, part);
    Factor(range.0.draw(&mut generator))
}

/// Returns the scrapped units of a lot.
///
/// The percentage is drawn one time for the lot. If the started units are whole, the scrapped
/// units are whole too: the whole part, and one more unit with a probability equal to the
/// fraction. Other lots round half up to three decimal places, so a small rest loses nothing
/// and the chain of new orders for lost units ends. A loss of 100 percent, or a rounded loss
/// above the started units, is the started units with all their places.
///
/// Returns `None` if the started quantity is negative or too large.
#[must_use]
pub fn scrapped_units(
    trial: Trial,
    job: OrderKey<'_>,
    started: Decimal,
    percent: PercentRange,
) -> Option<Decimal> {
    draw_scrap(trial, job, started, percent).map(|(units, _)| units)
}

/// Returns the scrapped units of a lot from its start until the end of one operation.
///
/// `operation` counts from one to `operations`. The last operation has the units of
/// [scrapped_units], so the loss of a lot does not depend on the number of its operations.
/// Each operation has the same mean share. If the started units are whole, each share is
/// whole too. The value never falls from one operation to the next.
///
/// Returns `None` in the same cases as [scrapped_units].
#[must_use]
pub fn scrap_until(
    trial: Trial,
    job: OrderKey<'_>,
    started: Decimal,
    percent: PercentRange,
    operation: u32,
    operations: u32,
) -> Option<Decimal> {
    let (total, mut generator) = draw_scrap(trial, job, started, percent)?;
    if operation >= operations {
        return Some(total);
    }
    if started.normalize().scale() > 0 {
        let part = total.checked_mul(operation.into())?;
        return Some(
            part.checked_div(operations.into())?
                .trunc_with_scale(PLACES),
        );
    }
    let total = u128::try_from(total.mantissa()).ok()?;
    let units = share(total, generator.fraction(), operation, operations)?;
    Decimal::try_from_i128_with_scale(i128::try_from(units).ok()?, 0).ok()
}

/// Returns the whole units of a loss until the end of an operation.
///
/// The exact share is `total * operation / operations`. The fraction, in units of 2^-53, moves
/// all shares by the same part of a unit, so each unit goes to each operation equally often.
fn share(total: u128, fraction: u64, operation: u32, operations: u32) -> Option<u128> {
    let operations = u128::from(operations);
    // Rounding down first is exact here, because the other term is whole.
    let part = (u128::from(fraction) * operations) >> Generator::FRACTION_BITS;
    let units = total.checked_mul(operation.into())?.checked_add(part)?;
    Some(units / operations)
}

/// Returns the scrapped units of a lot and the generator after their draws.
fn draw_scrap(
    trial: Trial,
    job: OrderKey<'_>,
    started: Decimal,
    percent: PercentRange,
) -> Option<(Decimal, Generator)> {
    let texts = [job.item, job.site];
    let mut generator = draw(trial, EventType::Scrap, &texts, job.number, 0);
    let percent = percent.0.draw(&mut generator);
    let started = started.normalize();
    if started.scale() > 0 {
        // Thousandths of the result are the millionths of this product.
        let steps = rounded_product(started, percent, SCRAP_DIVISOR)?;
        let scrapped = if percent == ALL_MICROS {
            started
        } else {
            steps.checked_mul(Decimal::ONE_THOUSAND)?.min(started)
        };
        return Some((scrapped.normalize(), generator));
    }
    let all = u128::from(ALL_MICROS);
    let product = u128::try_from(started.mantissa())
        .ok()?
        .checked_mul(u128::from(percent))?;
    let fraction = u64::try_from(product % all).ok()?;
    let units = product / all + u128::from(generator.chance(fraction, ALL_MICROS));
    let units = Decimal::try_from_i128_with_scale(i128::try_from(units).ok()?, 0).ok()?;
    Some((units, generator))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_10_a_loss_spreads_over_the_operations() {
        // Total loss, operations, random fraction in percent, loss of each operation.
        let rows: [(u128, u32, u64, &[u128]); 8] = [
            (8, 2, 25, &[4, 4]),
            (1, 3, 10, &[0, 0, 1]),
            (1, 3, 40, &[0, 1, 0]),
            (1, 3, 70, &[1, 0, 0]),
            (5, 2, 60, &[3, 2]),
            (0, 3, 99, &[0, 0, 0]),
            (7, 1, 50, &[7]),
            (u128::from(u64::MAX), 1, 50, &[u64::MAX.into()]),
        ];
        for (total, operations, percent, losses) in rows {
            let fraction = (1 << Generator::FRACTION_BITS) / 100 * percent;
            let until = |operation| share(total, fraction, operation, operations).unwrap();
            let found = (1..=operations).map(|k| until(k) - until(k - 1));
            assert_eq!(found.collect::<Vec<_>>(), losses, "{total} at {percent}");
        }
    }
}
