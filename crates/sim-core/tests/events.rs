//! Events have the distribution of the settings and depend only on their key.

#![expect(
    clippy::unwrap_used,
    reason = "The helpers take literal values. A bad literal must fail the test."
)]

use std::collections::BTreeSet;

use mrp_core::qty::component_requirement;
use rust_decimal::Decimal;
use sim_core::events::{
    ChangeRange, Factor, LateOrders, MeanHours, OrderKey, Percent, Range, StationStops,
    TransferKey, consumption_factor, material, operation_loss, purchase_days_late, run_factor,
    setup_factor, station_stop, transfer_days_late,
};
use sim_core::random::{Distribution, Trial};

const TRIAL: Trial = Trial {
    seed: 702,
    number: 0,
};
const DRAWS: u32 = 100_000;

fn number(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn range(low: &str, high: &str) -> Range {
    typed(Distribution::Normal, low, high)
}

fn typed(distribution: Distribution, low: &str, high: &str) -> Range {
    Range::new(number(low), number(high), distribution).unwrap()
}

/// The percent changes that multiply the planned value by these factors.
fn factors(low: &str, high: &str) -> ChangeRange {
    let change = |factor| (number(factor) - Decimal::ONE) * Decimal::ONE_HUNDRED;
    ChangeRange::new(change(low), change(high), Distribution::Normal).unwrap()
}

fn used_units(
    trial: Trial,
    job: OrderKey<'_>,
    path: &[&str],
    range: ChangeRange,
    numerator: Decimal,
    denominator: Decimal,
    whole: bool,
) -> Option<Decimal> {
    let line = sim_core::engine::PartUse {
        numerator,
        denominator,
        variable: true,
        yield_factor: Decimal::ONE,
    };
    material(
        trial,
        job,
        path,
        line,
        Decimal::ONE,
        (Some(range), None),
        whole,
    )
}

fn loss(n: u32, input: Decimal, pct: &str, range: ChangeRange) -> Option<Decimal> {
    operation_loss(
        TRIAL,
        pump(n),
        0,
        range,
        input,
        number(pct),
        input.is_integer(),
    )
}

fn late(percent: &str, days: Range) -> LateOrders {
    LateOrders {
        percent: Percent::new(number(percent)).unwrap(),
        days,
    }
}

fn stops() -> StationStops {
    StationStops {
        mean_open: MeanHours::new(number("200")).unwrap(),
        repair: range("1", "24"),
    }
}

fn pump(number: u32) -> OrderKey<'static> {
    OrderKey {
        item: "PUMP",
        site: "EAST",
        number,
    }
}

fn mean(values: impl Iterator<Item = Decimal>) -> Decimal {
    let (sum, count) = values.fold((Decimal::ZERO, 0_u32), |(sum, n), v| (sum + v, n + 1));
    sum / Decimal::from(count)
}

/// Checks a mean against its expected value with a relative tolerance.
fn assert_near(found: Decimal, expected: Decimal, tolerance: &str) {
    let error = (found - expected).abs();
    assert!(
        error <= expected * number(tolerance),
        "{found} instead of {expected}"
    );
}

// The numbers come from the same Python program as in random.rs.
#[test]
fn stored_keys_keep_their_events() {
    let stop = station_stop(TRIAL, "EAST/M1", 1, stops());
    assert_eq!((stop.open_s, stop.repair_s), (826_480, 54_234));
    let days = purchase_days_late(TRIAL, pump(3), late("100", range("1", "15")));
    assert_eq!(days, 10);
    let factor = run_factor(TRIAL, pump(2), 10, factors("0.9", "1.25"));
    assert_eq!(factor.to_decimal(), number("1.091978"));
    let factor = setup_factor(TRIAL, pump(2), 10, factors("0.8", "1.5"));
    assert_eq!(factor.to_decimal(), number("1.048414"));
    let factor = consumption_factor(TRIAL, pump(2), &["7", "8"], factors("1", "1.05"));
    assert_eq!(factor.to_decimal(), number("1.029608"));
    let transfer = TransferKey {
        item: "PUMP",
        source_site: "EAST",
        destination_site: "WEST",
        number: 2,
    };
    let days = transfer_days_late(TRIAL, transfer, late("100", range("1", "90")));
    assert_eq!(days, 39);
    let scrap = loss(1, number("12.5"), "93.5", factors("0", "2"));
    assert_eq!(scrap, Some(number("0.689830")));
}

#[test]
fn row_35_station_stops_depend_only_on_trial_and_station() {
    let list = |trial, station: &str| -> Vec<_> {
        (1..=50)
            .map(|n| station_stop(trial, station, n, stops()))
            .collect()
    };
    let before = list(TRIAL, "EAST/M1");
    // Work of another policy between two calls changes nothing.
    let _ = run_factor(TRIAL, pump(1), 10, factors("0.9", "1.25"));
    assert_eq!(before, list(TRIAL, "EAST/M1"));
    // Both sites use the same station code.
    assert_ne!(before, list(TRIAL, "WEST/M1"));
    assert_ne!(before, list(Trial { number: 1, ..TRIAL }, "EAST/M1"));
    assert_ne!(before, list(Trial { seed: 703, ..TRIAL }, "EAST/M1"));
}

#[test]
fn station_stops_have_the_means_of_their_settings() {
    let stops: Vec<_> = (0..DRAWS)
        .map(|n| station_stop(TRIAL, "EAST/M1", n, stops()))
        .collect();
    let open = mean(stops.iter().map(|s| Decimal::from(s.open_s)));
    assert_near(open, number("720000"), "0.01");
    let repair = mean(stops.iter().map(|s| Decimal::from(s.repair_s)));
    assert_near(repair, number("45000"), "0.01");
    assert!(stops.iter().all(|s| (3600..=86_400).contains(&s.repair_s)));
}

#[test]
fn another_mean_does_not_change_the_repairs() {
    let mut other = stops();
    other.mean_open = MeanHours::new(number("50")).unwrap();
    for n in 1..100 {
        let base = station_stop(TRIAL, "EAST/M1", n, stops());
        let short = station_stop(TRIAL, "EAST/M1", n, other);
        assert_eq!(base.repair_s, short.repair_s);
        assert!(base.open_s.abs_diff(4 * short.open_s) <= 4);
    }
}

#[test]
fn a_stop_takes_at_least_one_second() {
    let tiny = StationStops {
        mean_open: MeanHours::new(number("0.000001")).unwrap(),
        repair: range("0", "0"),
    };
    for n in 0..1000 {
        let stop = station_stop(TRIAL, "EAST/M1", n, tiny);
        assert_eq!((stop.open_s, stop.repair_s), (1, 1));
    }
}

#[test]
fn row_43_mean_of_each_factor_range() {
    for (low, high, expected) in [
        ("0.90", "1.25", "1.075"),
        ("0.80", "1.50", "1.15"),
        ("1.00", "1.05", "1.025"),
        ("2", "2", "2"),
    ] {
        let range = factors(low, high);
        let draws = || (0..DRAWS).map(pump);
        let found = [
            mean(draws().map(|k| setup_factor(TRIAL, k, 10, range).to_decimal())),
            mean(draws().map(|k| run_factor(TRIAL, k, 10, range).to_decimal())),
            mean(draws().map(|k| consumption_factor(TRIAL, k, &["7"], range).to_decimal())),
        ];
        for found in found {
            assert_near(found, number(expected), "0.01");
        }
    }
}

#[test]
fn factors_depend_on_operation_and_component_path() {
    let range = factors("0.9", "1.25");
    let run = |operation| run_factor(TRIAL, pump(1), operation, range);
    assert_eq!(run(10), run(10));
    assert_ne!(run(10), run(20));
    assert_ne!(run(10), setup_factor(TRIAL, pump(1), 10, range));
    let part = |path: &[&str]| consumption_factor(TRIAL, pump(1), path, range);
    assert_ne!(part(&["7"]), part(&["8"]));
    assert_ne!(part(&["7"]), part(&["7", "8"]));
    assert_ne!(part(&["7", "8"]), part(&["78"]));
}

#[test]
fn late_orders_match_percent_and_days() {
    let purchase = late("20", range("1", "15"));
    let days: Vec<_> = (0..DRAWS)
        .map(|n| purchase_days_late(TRIAL, pump(n), purchase))
        .collect();
    let late_days: Vec<_> = days.iter().copied().filter(|&d| d > 0).collect();
    // The standard deviation is 126.
    assert!(
        late_days.len().abs_diff(20_000) < 500,
        "{}",
        late_days.len()
    );
    assert!(late_days.iter().all(|d| (1..=15).contains(d)));
    let found = mean(late_days.iter().map(|&d| Decimal::from(d)));
    assert_near(found, number("8"), "0.01");
}

#[test]
fn late_days_are_whole_and_at_least_one() {
    let short = late("100", range("0", "0.4"));
    let exact = late("100", range("2.5", "2.5"));
    let never = late("0", range("1", "15"));
    let key = |number| TransferKey {
        item: "PUMP",
        source_site: "EAST",
        destination_site: "WEST",
        number,
    };
    for n in 0..1000 {
        assert_eq!(purchase_days_late(TRIAL, pump(n), short), 1);
        assert_eq!(transfer_days_late(TRIAL, key(n), exact), 3);
        assert_eq!(transfer_days_late(TRIAL, key(n), never), 0);
    }
}

#[test]
fn a_higher_late_percent_keeps_every_late_order() {
    let days = range("1", "15");
    for n in 0..1000 {
        let few = purchase_days_late(TRIAL, pump(n), late("20", days));
        let many = purchase_days_late(TRIAL, pump(n), late("60", days));
        assert!(few == 0 || few == many);
    }
}

#[test]
fn transfer_delay_depends_on_the_direction() {
    let days = |source_site, destination_site| -> Vec<_> {
        (0..20)
            .map(|number| TransferKey {
                item: "PUMP",
                source_site,
                destination_site,
                number,
            })
            .map(|key| transfer_days_late(TRIAL, key, late("50", range("1", "30"))))
            .collect()
    };
    assert_ne!(days("EAST", "WEST"), days("WEST", "EAST"));
}

#[test]
fn row_41_mean_scrap_is_the_same_for_every_lot_size() {
    let percent = factors("0", "2");
    // One unit has a standard deviation of 4.4 times its mean, so it needs more lots.
    for (size, lots) in [(1, 1_000_000), (3, 100_000), (100, 100_000)] {
        let start = Decimal::from(size);
        let found = mean((0..lots).map(|n| {
            let scrapped = loss(n, start, "95", percent).unwrap();
            assert!(scrapped.is_integer());
            assert!((Decimal::ZERO..=start).contains(&scrapped));
            scrapped
        }));
        assert_near(found, start * number("0.05"), "0.02");
    }
}

#[test]
fn whole_lots_scrap_the_whole_part_and_sometimes_one_more() {
    let five = factors("1", "1");
    let scrapped = |n, start: &str| loss(n, number(start), "95", five).unwrap();
    // 5 % of 110 units is 5.5 units.
    let more = (0..DRAWS).filter(|&n| {
        let units = scrapped(n, "110");
        assert!([5, 6].map(Decimal::from).contains(&units), "{units}");
        units == Decimal::from(6)
    });
    assert!(more.count().abs_diff(50_000) < 700);
    for n in 0..1000 {
        assert_eq!(scrapped(n, "100"), number("5"));
        // Trailing zeros do not make a lot fractional.
        assert_eq!(scrapped(n, "110.000000"), scrapped(n, "110"));
        assert_eq!(scrapped(n, "0"), Decimal::ZERO);
        // Other lots have no rule for whole units. They round half up at six places.
        assert_eq!(scrapped(n, "10.5"), number("0.525"));
        assert_eq!(scrapped(n, "10.51"), number("0.5255"));
        assert_eq!(scrapped(n, "0.01"), number("0.0005"));
        assert_eq!(scrapped(n, "0.009999"), number("0.0005"));
    }
}

#[test]
fn row_10_each_operation_has_its_own_loss() {
    let range = factors("0", "2");
    let mut different = 0;
    for n in 0..10_000 {
        for start in ["100", "3", "10.5", "0.0000006"].map(number) {
            let mut input = start;
            for step in 0..5 {
                let drawn = |i| {
                    operation_loss(
                        TRIAL,
                        pump(n),
                        i,
                        range,
                        input,
                        number("90"),
                        start.is_integer(),
                    )
                    .unwrap()
                };
                let amount = drawn(step);
                assert_eq!(drawn(step), amount);
                assert!(amount >= Decimal::ZERO && amount <= input);
                assert!(!start.is_integer() || amount.is_integer());
                assert!(amount.scale() <= 6 || amount == input);
                different += usize::from(amount != drawn(step + 1));
                input -= amount;
            }
        }
    }
    assert!(different > 10_000);
}

#[test]
fn row_10_each_operation_loses_a_single_unit_equally_often() {
    for step in 0..3 {
        let count = (0..DRAWS)
            .filter(|&n| {
                operation_loss(
                    TRIAL,
                    pump(n),
                    step,
                    factors("1", "1"),
                    Decimal::ONE,
                    number("66.666667"),
                    true,
                ) == Some(Decimal::ONE)
            })
            .count();
        assert!(
            u32::try_from(count).unwrap().abs_diff(DRAWS / 3) < DRAWS / 100,
            "{count}"
        );
    }
}

// Test 23 of the whole units: 4 pumps with one motor each use 2 percent more motors.
#[test]
fn whole_parts_use_the_whole_part_and_sometimes_one_more() {
    let more = factors("1.02", "1.02");
    let used = |n, whole| {
        let four = number("4");
        used_units(TRIAL, pump(n), &["7"], more, four, Decimal::ONE, whole).unwrap()
    };
    let five = (0..DRAWS).filter(|&n| {
        let units = used(n, true);
        assert!([4, 5].map(Decimal::from).contains(&units), "{units}");
        units == Decimal::from(5)
    });
    // 8 percent, with a tolerance of half a point.
    assert!(five.count().abs_diff(8_000) < 500);
    for n in 0..1000 {
        assert_eq!(used(n, true), used(n, true));
        assert_eq!(used(n, false), number("4.08"));
    }
}

#[test]
fn whole_units_keep_the_drawn_factor_and_never_fall_with_more_units() {
    let range = factors("0.9", "1.25");
    let (half, rate) = (number("0.5"), number("3"));
    for n in 0..200 {
        let factor = consumption_factor(TRIAL, pump(n), &["7", "8"], range);
        let mut last = Decimal::ZERO;
        for started in (0..40).map(Decimal::from) {
            let need = started * half;
            let used =
                |whole| used_units(TRIAL, pump(n), &["7", "8"], range, need, rate, whole).unwrap();
            let (exact, units) = (used(false), used(true));
            assert_eq!(Some(exact), factor.quantity(need, rate));
            assert!(
                units == exact.floor() || units == exact.ceil(),
                "{units}, {exact}"
            );
            assert!(units >= last, "{units} after {last}");
            last = units;
        }
    }
    let one = Decimal::ONE;
    let bad = |need, rate| used_units(TRIAL, pump(1), &["7"], range, need, rate, true);
    assert_eq!(bad(-one, one), None);
    assert_eq!(bad(one, Decimal::ZERO), None);
}

#[test]
fn a_lot_can_lose_every_unit() {
    let all = factors("2", "2");
    for start in ["1", "7", "0.333333", "123456789.5"] {
        let start = number(start);
        assert_eq!(loss(1, start, "50", all), Some(start));
    }
}

#[test]
fn rounding_never_scraps_more_than_the_started_units() {
    for start in ["0.0000006", "1.0005", "0.0006"].map(number) {
        assert_eq!(loss(1, start, "50", factors("2", "2")), Some(start));
    }
}

#[test]
fn row_42_part_use_equals_an_allowance_of_the_same_size() {
    let pct = number("80");
    let used = |n, range, need: Decimal, stock_rate: Decimal| {
        let factor = consumption_factor(TRIAL, pump(n), &["7"], range);
        factor.quantity(need, stock_rate).unwrap()
    };
    let fixed = factors("1.02", "1.02");
    // With the rates 6 and 12, many of these needs are exactly between two millionths.
    for stock_rate in ["1", "3", "6", "12", "0.45359237"].map(number) {
        for started in (1..=5000).map(|n| Decimal::new(n * 5, 5)) {
            let planned =
                component_requirement(started, number("0.816"), Decimal::ONE, stock_rate, pct)
                    .unwrap();
            let found = used(1, fixed, started, stock_rate);
            assert_eq!(found, planned, "{started} / {stock_rate}");
        }
    }
    // This range has the mean 1.02.
    let example = factors("1.00", "1.04");
    let need = number("300");
    let planned = number("306");
    let difference = mean((0..DRAWS).map(|n| used(n, example, need, Decimal::ONE) - planned));
    assert!(
        difference.abs() < planned * number("0.0002"),
        "{difference}"
    );
}

#[test]
fn factors_round_seconds_up_and_quantities_half_up() {
    let factor = |text: &str| -> Factor { setup_factor(TRIAL, pump(1), 10, factors(text, text)) };
    assert_eq!(factor("1.5").seconds(3), Some(5));
    assert_eq!(factor("1").seconds(3), Some(3));
    assert_eq!(factor("1.000001").seconds(3), Some(4));
    assert_eq!(factor("0.5").seconds(0), Some(0));
    assert_eq!(factor("2").seconds(u64::MAX), None);

    for (value, numerator, denominator, expected) in [
        ("1.1", "10", "1", "11"),
        ("0.5", "0.000001", "1", "0.000001"),
        ("0.5", "0.00000099", "1", "0"),
        // The exact value is 0.8333325.
        ("0.999999", "5", "6", "0.833333"),
        // The first value is just below 0.0000005 and the second is exactly there.
        ("1", "0.0000014999999999999999999999", "3", "0"),
        ("1", "0.0000015", "3", "0.000001"),
        ("1", "100000", "0.3333333333333333333333333333", "300000"),
        ("1.02", "3", "0.45359237", "6.746145"),
    ] {
        let found = factor(value).quantity(number(numerator), number(denominator));
        assert_eq!(found, Some(number(expected)), "{numerator} / {denominator}");
    }
    let one = Decimal::ONE;
    assert_eq!(factor("11").quantity(Decimal::MAX, one), None);
    assert_eq!(factor("1").quantity(Decimal::MAX, number("0.000001")), None);
    assert_eq!(factor("1").quantity(-one, one), None);
    assert_eq!(factor("1").quantity(one, Decimal::ZERO), None);
    assert_eq!(factor("1").quantity(one, -one), None);
}

#[test]
fn unusable_quantities_have_no_scrap() {
    let two = factors("1", "1");
    assert_eq!(loss(1, number("-1"), "98", two), None);
    // The largest whole Decimal is still exact.
    let max = loss(1, Decimal::MAX, "98", two).unwrap();
    assert!((max - Decimal::MAX / number("50")).abs() <= Decimal::ONE);
}

#[test]
fn settings_outside_the_limits_are_errors() {
    let normal = Distribution::Normal;
    let new = |low, high| Range::new(number(low), number(high), normal);
    assert!(new("0", "100000").is_ok());
    assert!(new("1.000000000", "3").is_ok());
    assert!(new("3", "2").unwrap_err().is_out_of_order());
    assert!(new("-1", "3").unwrap_err().is_out_of_bounds());
    assert!(new("1", "100000.1").unwrap_err().is_out_of_bounds());
    assert!(new("1", "1.0000001").unwrap_err().is_too_precise());

    let change = |low, high| ChangeRange::new(number(low), number(high), normal);
    assert!(change("-100", "1000").is_ok());
    assert!(change("0.0001", "0.0001").is_ok());
    assert!(change("1", "-1").unwrap_err().is_out_of_order());
    assert!(change("-100.0001", "0").unwrap_err().is_out_of_bounds());
    assert!(change("0", "1000.0001").unwrap_err().is_out_of_bounds());
    // The factor has six decimal places, so the percent has four.
    let error = change("0", "0.00001").unwrap_err();
    assert!(error.is_too_precise());
    assert!(error.to_string().contains("more than 4 decimal places"));

    let percent = |high| Percent::new(number(high));
    assert!(percent("100.5").unwrap_err().is_out_of_bounds());
    assert!(Percent::new(number("101")).unwrap_err().is_out_of_bounds());
    assert!(MeanHours::new(number("0")).unwrap_err().is_out_of_bounds());
    // The error names the limit of a percentage, also for a value above every limit.
    let text = percent("500000").unwrap_err().to_string();
    assert!(text.contains("from 0 to 100."), "{text}");
    let text = MeanHours::new(number("-5")).unwrap_err().to_string();
    assert!(text.contains("-5"), "{text}");
}

#[test]
fn whole_days_have_the_shares_of_their_distribution() {
    // The percent values come from the tables and the rounding of the specification.
    for (distribution, shares, mean_days) in [
        (Distribution::Normal, [1.1, 21.5, 54.8, 21.5, 1.1], "3.00"),
        (Distribution::Even, [20.0; 5], "3.00"),
        (Distribution::LongTail, [46.8, 38.5, 11.0, 3.2, 0.6], "1.72"),
    ] {
        let late = late("100", typed(distribution, "1", "5"));
        let mut counts = [0_u32; 5];
        let days: Vec<_> = (0..DRAWS)
            .map(|n| purchase_days_late(TRIAL, pump(n), late))
            .collect();
        for day in &days {
            counts[usize::try_from(day - 1).unwrap()] += 1;
        }
        for (count, share) in counts.into_iter().zip(shares) {
            let found = f64::from(count) * 100.0 / f64::from(DRAWS);
            // The standard deviation is at most 0.16.
            assert!((found - share).abs() < 0.6, "{distribution:?} {counts:?}");
        }
        let found = mean(days.into_iter().map(Decimal::from));
        assert_near(found, number(mean_days), "0.01");
    }
}

#[test]
fn even_days_are_the_whole_days_of_the_range() {
    let days = |low, high| -> BTreeSet<u32> {
        let late = late("100", typed(Distribution::Even, low, high));
        (0..1000)
            .map(|n| purchase_days_late(TRIAL, pump(n), late))
            .collect()
    };
    assert_eq!(days("1.5", "4.2"), (2..=4).collect());
    // A late order is at least one day late.
    assert_eq!(days("0", "5"), (1..=5).collect());
    // Without a whole day in the range, the value is rounded.
    assert_eq!(days("1.2", "1.8"), [1, 2].into());
    assert_eq!(days("0", "0"), [1].into());
    assert_eq!(days("2.5", "2.5"), [3].into());
}

#[test]
fn a_distribution_changes_only_the_place_in_its_own_range() {
    let types = [
        Distribution::Normal,
        Distribution::Even,
        Distribution::LongTail,
    ];
    for n in 0..1000 {
        let stop = |distribution| {
            let mut stops = stops();
            stops.repair = typed(distribution, "1", "24");
            station_stop(TRIAL, "EAST/M1", n, stops).open_s
        };
        let is_late = |distribution| {
            let late = late("30", typed(distribution, "1", "15"));
            purchase_days_late(TRIAL, pump(n), late) > 0
        };
        let first = (stop(types[0]), is_late(types[0]));
        for other in types {
            assert_eq!((stop(other), is_late(other)), first);
        }
    }
}
