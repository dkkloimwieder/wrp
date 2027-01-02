//! The generator gives the same independent values for the same keys on every machine.

use sim_core::random::{Distribution, EventType, Generator, MAX_VALUE, Trial, draw};

const TRIAL: Trial = Trial {
    seed: 702,
    number: 0,
};
const DRAWS: u32 = 100_000;
/// About three standard deviations of the correlation of 100,000 independent pairs.
const MAX_CORRELATION: f64 = 0.01;

/// The first fraction of a key as a number from 0 to 1.
fn first(trial: Trial, event: EventType, texts: &[&str], count: u32, part: i32) -> f64 {
    draw(trial, event, texts, count, part).fraction() as f64 / 2_f64.powi(53)
}

/// Gives the values of two neighboring keys for a number.
type PairOf<'a> = dyn Fn(u32) -> (f64, f64) + 'a;

fn correlation(pairs: &[(f64, f64)]) -> f64 {
    let n = pairs.len() as f64;
    let (sum_x, sum_y) = pairs.iter().fold((0.0, 0.0), |s, p| (s.0 + p.0, s.1 + p.1));
    let (mean_x, mean_y) = (sum_x / n, sum_y / n);
    let (mut xy, mut xx, mut yy) = (0.0, 0.0, 0.0);
    for (x, y) in pairs {
        xy += (x - mean_x) * (y - mean_y);
        xx += (x - mean_x).powi(2);
        yy += (y - mean_y).powi(2);
    }
    xy / (xx * yy).sqrt()
}

#[test]
fn generator_matches_the_published_splitmix64_values() {
    let mut generator = Generator::new(1_234_567);
    for expected in [
        6_457_827_717_110_365_317,
        3_203_168_211_198_807_973,
        9_817_491_932_198_370_423,
        4_593_380_528_125_082_431,
        16_408_922_859_458_223_821,
    ] {
        assert_eq!(generator.next_u64(), expected);
    }
}

// A separate Python program calculated these numbers from the description in random.rs.
// If this test fails, stored simulations can no longer be repeated.
#[test]
fn stored_keys_keep_their_values() {
    let mut stop = draw(TRIAL, EventType::StationStop, &["EAST/M1"], 1, 0);
    assert_eq!(
        [stop.next_u64(), stop.next_u64()],
        [12_593_480_818_062_930_632, 13_816_120_762_365_667_815]
    );
    let other = Trial {
        seed: u64::MAX,
        number: 19,
    };
    let mut part = draw(
        other,
        EventType::Reserved6,
        &["PUMP", "EAST", "line 7"],
        3,
        -1,
    );
    assert_eq!(part.next_u64(), 179_802_109_525_253_123);

    let next = || draw(TRIAL, EventType::RunTime, &["PUMP", "EAST"], 2, 10);
    assert_eq!(next().fraction(), 5_537_688_804_908_349);
    assert_eq!(next().triangular(900_000, 1_000_000, 1_250_000), 1_066_412);
    for (distribution, expected) in [
        (Distribution::Normal, 1_091_978),
        (Distribution::Even, 1_115_182),
        (Distribution::LongTail, 966_032),
    ] {
        let found = next().ranged(distribution, 900_000, 1_250_000);
        assert_eq!(found, expected, "{distribution:?}");
    }
    assert_eq!(next().exponential(200_000_000), 190_802_134);
}

#[test]
fn every_event_type_keeps_its_own_value() {
    let values = [
        EventType::StationStop,
        EventType::SetupTime,
        EventType::RunTime,
        EventType::PurchaseDelay,
        EventType::TransferDelay,
        EventType::Reserved6,
        EventType::Reserved7,
        EventType::SalesQuantity,
        EventType::Generated,
    ]
    .map(|event| draw(TRIAL, event, &["PUMP", "EAST"], 1, 0).next_u64());
    assert_eq!(
        values,
        [
            3_658_548_867_570_668_360,
            14_536_609_891_431_710_780,
            10_112_325_008_597_893_373,
            9_013_356_118_681_185_305,
            12_862_660_241_221_172_951,
            7_488_367_726_861_554_633,
            14_069_082_758_041_621_768,
            6_603_953_996_587_760_207,
            12_010_857_979_347_660_933
        ]
    );
    // Two types with one number would repeat the values of each other.
    let different: std::collections::BTreeSet<_> = values.iter().collect();
    assert_eq!(different.len(), values.len());
}

#[test]
fn row_36_same_key_gives_same_value_in_any_call_order() {
    let value = |count| draw(TRIAL, EventType::Reserved7, &["PUMP", "EAST"], count, 0).next_u64();
    let forward: Vec<_> = (1..=1000).map(value).collect();
    let mut backward: Vec<_> = (1..=1000).rev().map(value).collect();
    backward.reverse();
    assert_eq!(forward, backward);
}

#[test]
fn row_36_each_part_of_the_key_changes_the_value() {
    let base = (TRIAL, EventType::Reserved7, ["PUMP", "EAST"], 1, 0);
    let value = |(trial, event, texts, count, part): (Trial, EventType, [&str; 2], u32, i32)| {
        draw(trial, event, &texts, count, part).next_u64()
    };
    let seed = Trial { seed: 703, ..TRIAL };
    let number = Trial { number: 1, ..TRIAL };
    let others = [
        (seed, base.1, base.2, 1, 0),
        (number, base.1, base.2, 1, 0),
        (TRIAL, EventType::Reserved6, base.2, 1, 0),
        (TRIAL, base.1, ["VALVE", "EAST"], 1, 0),
        (TRIAL, base.1, ["PUMP", "WEST"], 1, 0),
        (TRIAL, base.1, ["EAST", "PUMP"], 1, 0),
        // The same letters with another split into item and site.
        (TRIAL, base.1, ["PUMPE", "AST"], 1, 0),
        (TRIAL, base.1, base.2, 2, 0),
        (TRIAL, base.1, base.2, 1, 1),
        // Swapped numbers are another key.
        (TRIAL, base.1, base.2, 0, 1),
    ];
    for other in others {
        assert_ne!(value(base), value(other), "{other:?}");
    }
}

#[test]
fn neighboring_keys_are_independent() {
    let texts = ["PUMP", "EAST"];
    let scrap = |trial, count, part| first(trial, EventType::Reserved7, &texts, count, part);
    let checks: [(&str, &PairOf); 7] = [
        ("count", &|n| (scrap(TRIAL, n, 0), scrap(TRIAL, n + 1, 0))),
        ("part", &|n| (scrap(TRIAL, n, 0), scrap(TRIAL, n, 1))),
        ("trial", &|n| {
            let trial = |number| Trial { number, ..TRIAL };
            (scrap(trial(n), 1, 0), scrap(trial(n + 1), 1, 0))
        }),
        ("seed", &|n| {
            let trial = |seed| Trial { seed, ..TRIAL };
            let seed = u64::from(n);
            (scrap(trial(seed), 1, 0), scrap(trial(seed + 1), 1, 0))
        }),
        ("event type", &|n| {
            let run = first(TRIAL, EventType::RunTime, &texts, n, 0);
            (first(TRIAL, EventType::SetupTime, &texts, n, 0), run)
        }),
        ("item", &|n| {
            let item = |number: u32| {
                let name = format!("D10-S{number:06}");
                first(TRIAL, EventType::Reserved7, &[&name, "EAST"], 1, 0)
            };
            (item(n), item(n + 1))
        }),
        ("site", &|n| {
            let site = |name| first(TRIAL, EventType::Reserved7, &["PUMP", name], n, 0);
            (site("S1"), site("S2"))
        }),
    ];
    for (name, pair) in checks {
        let pairs: Vec<_> = (0..DRAWS).map(pair).collect();
        let found = correlation(&pairs);
        assert!(found.abs() < MAX_CORRELATION, "{name}: {found}");
    }
}

#[test]
fn successive_values_of_one_key_are_independent() {
    let pairs: Vec<_> = (0..DRAWS)
        .map(|n| {
            let mut generator = draw(TRIAL, EventType::StationStop, &["EAST/M1"], n, 0);
            (generator.fraction() as f64, generator.fraction() as f64)
        })
        .collect();
    assert!(correlation(&pairs).abs() < MAX_CORRELATION);
}

#[test]
fn fractions_fill_the_unit_interval_evenly() {
    let mut buckets = [0_u32; 20];
    for n in 0..DRAWS {
        let fraction = draw(TRIAL, EventType::Reserved7, &["PUMP", "EAST"], n, 0).fraction();
        assert!(fraction < 1 << 53);
        buckets[usize::try_from((fraction * 20) >> 53).unwrap()] += 1;
    }
    // The expected number is 5000 with a standard deviation of 69.
    for count in buckets {
        assert!(count.abs_diff(5000) < 300, "{buckets:?}");
    }
}

#[test]
fn chance_agrees_with_its_probability() {
    let mut generator = Generator::new(1);
    assert!((0..1000).all(|_| !generator.chance(0, 7)));
    assert!((0..1000).all(|_| generator.chance(7, 7)));
    let hits = (0..DRAWS).filter(|_| generator.chance(1, 5)).count();
    // The standard deviation is 126.
    assert!(hits.abs_diff(20_000) < 500, "{hits}");
}

#[test]
fn row_43_mean_of_each_triangular_range() {
    // Millionths, as events.rs uses them. The ranges are the examples of the order.
    for (low, likely, high) in [
        (1_000_000, 4_000_000, 24_000_000),
        (900_000, 1_000_000, 1_250_000),
        (800_000, 1_000_000, 1_500_000),
        (1_000_000, 3_000_000, 15_000_000),
        (1_000_000, 1_000_000, 5_000_000),
        (1_000_000, 5_000_000, 5_000_000),
        (1_000_000, 1_010_000, 1_050_000),
        (0, 2_000_000, 13_000_000),
        (0, 0, 1),
        (7, 7, 7),
    ] {
        let mut below = 0;
        let mut sum = 0;
        for n in 0..DRAWS {
            let value = draw(TRIAL, EventType::Reserved7, &["PUMP", "EAST"], n, 0)
                .triangular(low, likely, high);
            assert!((low..=high).contains(&value));
            sum += value;
            below += u32::from(value < likely);
        }
        let expected = (low + likely + high) as f64 / 3.0;
        // The narrow range takes only the values 0 and 1, so allow rounding of its mean.
        if high > 1 {
            let mean = sum as f64 / f64::from(DRAWS);
            assert!(
                (mean / expected - 1.0).abs() < 0.01,
                "{low} {likely} {high}: {mean}"
            );
        }
        if high > low {
            let share = f64::from(below) / f64::from(DRAWS);
            let wanted = (likely - low) as f64 / (high - low) as f64;
            assert!(
                (share - wanted).abs() < 0.01,
                "{low} {likely} {high}: {share}"
            );
        }
    }
}

#[test]
fn exponential_values_have_the_right_mean_and_shape() {
    let mean = 200_000_000_u64;
    let mut values: Vec<_> = (0..DRAWS)
        .map(|n| draw(TRIAL, EventType::StationStop, &["EAST/M1"], n, 0).exponential(mean))
        .collect();
    let found = values.iter().sum::<u64>() as f64 / f64::from(DRAWS);
    assert!((found / mean as f64 - 1.0).abs() < 0.01, "{found}");

    // The share below x is 1 - exp(-x / mean).
    values.sort_unstable();
    for multiple in [0.1, 0.5, 1.0, 2.0, 4.0] {
        let share = values.partition_point(|&v| (v as f64) < multiple * mean as f64) as f64
            / f64::from(DRAWS);
        let wanted = 1.0 - (-multiple).exp();
        assert!((share - wanted).abs() < 0.006, "{multiple}: {share}");
    }
}

#[test]
fn exponential_agrees_with_the_logarithm_of_its_fraction() {
    let mean = 100_000_000_000_u64;
    for n in 0..10_000 {
        let next = || draw(TRIAL, EventType::StationStop, &["EAST/M1"], n, 0);
        let u = ((1_u64 << 53) - next().fraction()) as f64 / 2_f64.powi(53);
        let wanted = -u.ln() * mean as f64;
        let found = next().exponential(mean) as f64;
        assert!((found - wanted).abs() < 1.0, "{n}: {found} {wanted}");
    }
}

const TYPES: [Distribution; 3] = [
    Distribution::Normal,
    Distribution::Even,
    Distribution::LongTail,
];

#[test]
fn row_43_each_distribution_has_its_mean_and_its_spread() {
    // Mean and standard deviation as a part of the width. A sixth is 0.1667.
    for (distribution, mean, spread) in [
        (Distribution::Normal, 0.5, 0.9867 / 6.0),
        (Distribution::Even, 0.5, 1.0 / 12_f64.sqrt()),
        (Distribution::LongTail, 0.1932, 0.1821),
    ] {
        let (low, high) = (1_000_000, 24_000_000);
        let values: Vec<_> = (0..DRAWS)
            .map(|n| {
                draw(TRIAL, EventType::Reserved7, &["PUMP", "EAST"], n, 0).ranged(
                    distribution,
                    low,
                    high,
                )
            })
            .collect();
        assert!(values.iter().all(|value| (low..=high).contains(value)));
        let places = values
            .iter()
            .map(|value| (value - low) as f64 / (high - low) as f64);
        let found = places.clone().sum::<f64>() / f64::from(DRAWS);
        assert!((found - mean).abs() < 0.003, "{distribution:?}: {found}");
        let squares: f64 = places.map(|place| (place - found).powi(2)).sum();
        let found = (squares / f64::from(DRAWS)).sqrt();
        assert!((found - spread).abs() < 0.003, "{distribution:?}: {found}");
    }
}

#[test]
fn a_larger_position_never_gives_a_smaller_value() {
    let mut positions: Vec<_> = (0..20_000).map(Generator::new).collect();
    positions.sort_by_key(|generator| generator.clone().fraction());
    for distribution in TYPES {
        for (low, high) in [(0, 40), (900_000, 1_250_000), (0, MAX_VALUE)] {
            let value = |generator: &Generator| generator.clone().ranged(distribution, low, high);
            assert!(positions.iter().map(value).is_sorted(), "{distribution:?}");
        }
        // Whole days with and without a whole day in the range.
        for (low, high) in [
            (0, 5_000_000),
            (1_500_000, 4_200_000),
            (1_200_000, 1_800_000),
        ] {
            let days =
                |generator: &Generator| generator.clone().whole_days(distribution, low, high);
            assert!(positions.iter().map(days).is_sorted(), "{distribution:?}");
        }
    }
}

#[test]
fn a_fixed_range_and_every_type_take_one_position() {
    for distribution in TYPES {
        let mut generator = Generator::new(5);
        assert_eq!(generator.ranged(distribution, 7, 7), 7);
        let mut other = Generator::new(5);
        other.fraction();
        assert_eq!(generator.next_u64(), other.next_u64());
        assert_eq!(generator.whole_days(distribution, 7_000_000, 7_000_000), 7);
        other.fraction();
        assert_eq!(generator.next_u64(), other.next_u64());
    }
}

#[test]
fn the_same_position_has_the_same_place_in_two_ranges() {
    for distribution in TYPES {
        for state in 0..1000 {
            let place = |low, width| {
                let value = Generator::new(state).ranged(distribution, low, low + width);
                value - low
            };
            let (narrow, wide) = (place(5_000_000, 1_000_000), place(0, 100_000_000));
            assert!(wide.abs_diff(narrow * 100) <= 50, "{narrow} {wide}");
        }
    }
}
