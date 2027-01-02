//! Reproducible random values from business keys.
//!
//! [draw] turns a key into a [Generator]. A key has a run seed, a trial number, an event type,
//! texts, a count and a part number. The same key always gives the same values. The order of
//! the calls and the thread do not matter, because no generator is shared.
//!
//! # Algorithm
//!
//! Stored results depend on every step below. Do not change them.
//!
//! 1. Write the key as bytes, each number with the lowest byte first: seed (8), trial (4),
//!    event code (1), number of texts (8), each text as its length (8) and its UTF-8 bytes,
//!    count (4), part (4).
//! 2. Hash the bytes with 64-bit FNV-1a, then apply the last step of SplitMix64.
//! 3. Use the result as the state of a SplitMix64 generator.
//!
//! `std::hash` is not used, because its result can change between Rust versions.
//!
//! # Same result on every machine
//!
//! This module uses only integers. Floating point is not safe here: the result of a logarithm
//! depends on the mathematics library of the platform.

#![deny(clippy::float_arithmetic)]

use serde::{Deserialize, Serialize};

use crate::quantile;

/// The largest value that the distributions of a [Generator] accept.
///
/// With this limit, every product fits into 128 bits.
pub const MAX_VALUE: u64 = 1 << 37;
/// Millionths in one day.
const DAY: u64 = 1_000_000;

/// One trial of a run. All policies of a run use the same trials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trial {
    /// The seed from the settings of the run.
    pub seed: u64,
    /// The number of the trial in the run.
    pub number: u32,
}

/// Which values of a range are common. Every type takes the same random position.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Distribution {
    /// The middle is the most common value, and the ends are rare.
    #[default]
    Normal,
    /// Every value is equally likely.
    Even,
    /// Most values are near the low end, and a few are near the high one.
    LongTail,
}

/// The event that uses a random value. Each type has its own values for the same key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventType {
    /// Open time until a station stops, and the repair time.
    StationStop,
    /// Change of the setup time of an operation.
    SetupTime,
    /// Change of the run time of an operation.
    RunTime,
    /// Late days of a purchase.
    PurchaseDelay,
    /// Late days of a transfer.
    TransferDelay,
    /// Reserved stream for the seed regression tests.
    Reserved6,
    /// Reserved stream for the seed regression tests.
    Reserved7,
    /// One more unit of a sales line, if a condition changes the sales.
    SalesQuantity,
    /// Generated orders and stock. The first text of the key is the name of the generator.
    Generated,
    /// Time in which nothing of a vendor arrives.
    VendorOutage,
    /// Change in the loss at an operation.
    OperationLoss,
    /// Change in the extra material on a line.
    ComponentLoss,
    /// Change in the base quantity on a line.
    Consumption,
    /// Final rounding of a line quantity.
    ConsumptionRound,
}

impl EventType {
    /// The stored number of the event type. A new type needs a new number.
    fn code(self) -> u8 {
        match self {
            Self::StationStop => 1,
            Self::SetupTime => 2,
            Self::RunTime => 3,
            Self::PurchaseDelay => 4,
            Self::TransferDelay => 5,
            Self::Reserved6 => 6,
            Self::Reserved7 => 7,
            Self::SalesQuantity => 8,
            Self::Generated => 9,
            Self::VendorOutage => 10,
            Self::OperationLoss => 11,
            Self::ComponentLoss => 12,
            Self::Consumption => 13,
            Self::ConsumptionRound => 14,
        }
    }
}

/// Returns the generator of one key.
///
/// Use business keys as `texts`. Never use an ID or a number that depends on the plan, or two
/// policies see different events. The split of the texts is part of the key: `["AB", "C"]`
/// and `["A", "BC"]` have different values.
#[must_use]
pub fn draw(trial: Trial, event: EventType, texts: &[&str], count: u32, part: i32) -> Generator {
    let mut hash = Fnv(0xcbf2_9ce4_8422_2325);
    hash.write(&trial.seed.to_le_bytes());
    hash.write(&trial.number.to_le_bytes());
    hash.write(&[event.code()]);
    hash.write_length(texts.len());
    for text in texts {
        hash.write_length(text.len());
        hash.write(text.as_bytes());
    }
    hash.write(&count.to_le_bytes());
    hash.write(&part.to_le_bytes());
    Generator::new(mix(hash.0))
}

/// The 64-bit FNV-1a hash.
struct Fnv(u64);

impl Fnv {
    fn write(&mut self, bytes: &[u8]) {
        const PRIME: u64 = 0x100_0000_01b3;
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(PRIME);
        }
    }

    // The width does not depend on the machine.
    fn write_length(&mut self, length: usize) {
        self.write(&narrow(length).to_le_bytes());
    }
}

/// The last step of SplitMix64. It spreads each bit of the input over the whole output.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Converts a number that is known to fit into 64 bits.
fn narrow<T: TryInto<u64>>(value: T) -> u64 {
    let Ok(value) = value.try_into() else {
        unreachable!("the limits of the inputs keep this value below 2^64");
    };
    value
}

/// A SplitMix64 generator.
#[derive(Debug, Clone)]
pub struct Generator {
    state: u64,
}

impl Generator {
    pub(crate) const FRACTION_BITS: u32 = 53;

    /// Starts the generator at a state.
    #[must_use]
    pub fn new(state: u64) -> Self {
        Self { state }
    }

    /// Returns the next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        mix(self.state)
    }

    /// Returns a uniform value from 0 to 1, without 1, in units of 2^-53.
    pub fn fraction(&mut self) -> u64 {
        self.next_u64() >> (u64::BITS - Self::FRACTION_BITS)
    }

    /// Returns true with the probability `numerator / denominator`.
    pub fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        u128::from(self.fraction()) * u128::from(denominator)
            < u128::from(numerator) << Self::FRACTION_BITS
    }

    /// Returns a value between `low` and `high`, rounded half up to a whole unit.
    ///
    /// The call takes one random position, as [Self::triangular] does. A larger
    /// position never gives a smaller value. The values can be equal.
    ///
    /// # Panics
    ///
    /// Panics if the values are out of order or above [MAX_VALUE].
    pub fn ranged(&mut self, distribution: Distribution, low: u64, high: u64) -> u64 {
        let position = self.fraction();
        value_at(position, distribution, low, high)
    }

    /// Returns whole days from a range in millionths of a day, at least 1.
    ///
    /// The even distribution takes one of the whole days in the range, each with
    /// the same chance. The other types, and a range without a whole day, round the
    /// value of [Self::ranged] half up. The call takes one random position.
    ///
    /// # Panics
    ///
    /// Panics if the values are out of order or above [MAX_VALUE].
    pub fn whole_days(&mut self, distribution: Distribution, low: u64, high: u64) -> u32 {
        let position = self.fraction();
        let value = value_at(position, distribution, low, high);
        let (first, last) = (low.div_ceil(DAY).max(1), high / DAY);
        if distribution == Distribution::Even && first <= last {
            let count = u128::from(last - first + 1);
            let day = first + narrow((u128::from(position) * count) >> Self::FRACTION_BITS);
            rounded_days(day * DAY)
        } else {
            rounded_days(value)
        }
    }

    /// Returns a value with a triangular distribution, rounded half up to a whole unit.
    ///
    /// The values `low`, `likely` and `high` can be equal.
    ///
    /// # Panics
    ///
    /// Panics if the values are out of order or above [MAX_VALUE].
    pub fn triangular(&mut self, low: u64, likely: u64, high: u64) -> u64 {
        assert!(
            low <= likely && likely <= high && high <= MAX_VALUE,
            "triangular range {low} / {likely} / {high} is not in order or above the limit"
        );
        let u = u128::from(self.fraction());
        let one = 1_u128 << Self::FRACTION_BITS;
        let (width, left, right) = (high - low, likely - low, high - likely);
        // Inverse of the distribution function: a square root on each side of `likely`.
        if u * u128::from(width) < u128::from(left) << Self::FRACTION_BITS {
            low + root(u * u128::from(width) * u128::from(left))
        } else {
            high - root((one - u) * u128::from(width) * u128::from(right))
        }
    }

    /// Returns a value with an exponential distribution, rounded half up to a whole unit.
    ///
    /// # Panics
    ///
    /// Panics if the mean is above [MAX_VALUE].
    pub fn exponential(&mut self, mean: u64) -> u64 {
        assert!(mean <= MAX_VALUE, "mean {mean} is above the limit");
        // The fraction is below 1, so the logarithm never sees 0.
        let u = (1 << Self::FRACTION_BITS) - self.fraction();
        let product = u128::from(mean) * negative_ln(u);
        narrow((product + (1 << (LOG_BITS - 1))) >> LOG_BITS)
    }
}

/// Rounds millionths of a day half up to whole days, at least 1.
pub(crate) fn rounded_days(value: u64) -> u32 {
    let days = ((value + DAY / 2) / DAY).max(1);
    let Ok(days) = u32::try_from(days) else {
        unreachable!("the largest value has fewer days than 2^32");
    };
    days
}

fn value_at(position: u64, distribution: Distribution, low: u64, high: u64) -> u64 {
    assert!(
        low <= high && high <= MAX_VALUE,
        "range {low} / {high} is not in order or above the limit"
    );
    low + quantile::distance(distribution, high - low, position)
}

/// Square root of `square * 2^-53`, rounded half up to a whole number.
fn root(square: u128) -> u64 {
    // The root of four times the value has one more bit, which decides the rounding.
    let doubled = (square >> (Generator::FRACTION_BITS - 2)).isqrt();
    narrow(doubled.div_ceil(2))
}

/// Binary places of a calculated logarithm.
const LOG_BITS: u32 = 48;

/// Returns `-ln(u * 2^-53)` in units of 2^-48, for `u` from 1 to 2^53.
///
/// The error is a few units. It cannot move a value below [MAX_VALUE] by more than one unit
/// after rounding.
fn negative_ln(u: u64) -> u128 {
    /// ln(2) in units of 2^-64.
    const LN_2: u128 = 0xb172_17f7_d1cf_79ab;
    let whole = u.ilog2();
    // Now 1 <= x < 2 in units of 2^-63. Each squaring gives one more binary place of log2(x).
    let mut x = u128::from(u) << (63 - whole);
    let mut log2 = u128::from(whole);
    for _ in 0..LOG_BITS {
        x = (x * x) >> 63;
        let bit = x >> 64;
        x >>= bit;
        log2 = (log2 << 1) | bit;
    }
    let negative = (u128::from(Generator::FRACTION_BITS) << LOG_BITS) - log2;
    (negative * LN_2) >> 64
}
