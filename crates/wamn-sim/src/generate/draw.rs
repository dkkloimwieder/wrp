//! Random values of the generators from business keys.
//!
//! All of them have the event type for generated data. Its keys begin with the name of the
//! generator.

use sim_core::random::{self, EventType, Generator, Trial};

/// Binary places of [Generator::fraction].
const FRACTION_BITS: u32 = 53;

/// Returns the random values of one key of a generator.
///
/// The first text of the key is the name of the generator, so no generator changes the
/// values of another one.
pub(super) fn draw(
    seed: u64,
    generator: &str,
    texts: [&str; 2],
    count: u32,
    part: i32,
) -> Generator {
    let trial = Trial { seed, number: 0 };
    let texts = [generator, texts[0], texts[1]];
    random::draw(trial, EventType::Generated, &texts, count, part)
}

/// Returns a whole number from `low` through `high`, each one equally likely.
pub(super) fn whole(random: &mut Generator, low: u32, high: u32) -> u32 {
    assert!(low <= high, "the range {low} to {high} must be in order");
    let count = u64::from(high - low) + 1;
    let offset = (u128::from(random.fraction()) * u128::from(count)) >> FRACTION_BITS;
    let Ok(offset) = u32::try_from(offset) else {
        unreachable!("a fraction below one gives an offset below the number of values");
    };
    low + offset
}

#[cfg(test)]
mod tests {
    use super::{draw, whole};

    #[test]
    fn each_whole_number_is_equally_likely() {
        let mut counts = [0_u32; 5];
        for count in 0..50_000 {
            let mut random = draw(7, "stock", ["PUMP", "WEST"], count, 0);
            let value = whole(&mut random, 2, 6);
            counts[usize::try_from(value - 2).expect("the value is in the range")] += 1;
        }
        for count in counts {
            assert!((9_700..10_300).contains(&count), "{counts:?}");
        }
        let mut random = draw(7, "stock", ["PUMP", "WEST"], 0, 0);
        assert_eq!(whole(&mut random, 4, 4), 4);
    }

    #[test]
    fn each_generator_has_its_own_values() {
        let first = |name| draw(1, name, ["PUMP", "WEST"], 0, 0).next_u64();
        assert_ne!(first("orders"), first("stock"));
    }
}
