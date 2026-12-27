//! The classes of a distribution: the rule for their limits, their texts and the search.

use rust_decimal::Decimal;
use serde::Serialize;

use super::super::LateClass;
use super::super::read::Cell;

/// Least number of closed classes that a request can ask for.
pub const MIN_CLASSES: u32 = 4;
/// Most closed classes that a request can ask for.
pub const MAX_CLASSES: u32 = 100;
/// Most entries of a list of limits, with the open ends.
const MAX_LIMITS: usize = 105;

/// The limits of all classes of a distribution.
///
/// A class contains its lower limit and not its upper limit. A number that is
/// there two times is a class of its own, and the next class starts above it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClassLimits {
    numbers: Vec<Decimal>,
    open_start: bool,
    open_end: bool,
}

impl ClassLimits {
    /// Checks a list of limits.
    ///
    /// The list needs from 1 to 105 entries and a number. The numbers must rise, and
    /// each can be there at most two times. Otherwise the result is absent.
    #[must_use]
    pub fn new(numbers: Vec<Decimal>, open_start: bool, open_end: bool) -> Option<Self> {
        let size = numbers.len() + usize::from(open_start) + usize::from(open_end);
        let rises = numbers.is_sorted() && numbers.windows(3).all(|three| three[0] < three[2]);
        (!numbers.is_empty() && size <= MAX_LIMITS && rises).then_some(Self {
            numbers,
            open_start,
            open_end,
        })
    }

    /// Returns the list for an answer.
    pub(super) fn texts(&self) -> Vec<String> {
        let open = |open: bool| open.then(|| "open".to_owned());
        let numbers = self.numbers.iter().map(|row| row.normalize().to_string());
        open(self.open_start)
            .into_iter()
            .chain(numbers)
            .chain(open(self.open_end))
            .collect()
    }

    pub(super) fn is_whole(&self) -> bool {
        self.numbers.iter().all(|number| number.fract().is_zero())
    }

    /// Returns the number of places for values, with both ends.
    pub(super) fn places(&self) -> usize {
        self.numbers.len() + 1
    }

    /// Returns the place of a value. Place 0 is below all limits, and the last one above them.
    pub(super) fn place(&self, value: Decimal) -> usize {
        let below = self.numbers.partition_point(|limit| *limit < value);
        let until = self.numbers.partition_point(|limit| *limit <= value);
        if until - below == 2 { below + 1 } else { until }
    }

    /// Opens the ends that have a value.
    pub(super) fn open(&mut self, start: bool, end: bool) {
        self.open_start |= start;
        self.open_end |= end;
    }

    /// Chooses the limits from the values of all policies and conditions.
    pub(super) fn choose(mut values: Vec<Decimal>, rule: Rule) -> Self {
        let ends = |values: &[Decimal]| {
            let low = values.iter().min().copied();
            low.zip(values.iter().max().copied())
        };
        let Some((lowest, highest)) = ends(&values) else {
            return Self::default();
        };
        let own_zero = rule.differences || lowest.is_zero();
        if own_zero {
            values.retain(|value| !value.is_zero());
        }
        let mut limits = Self::default();
        if let Some(ends) = ends(&values) {
            let (low, high) = if rule.all_values {
                ends
            } else {
                (rank(&mut values, 1), rank(&mut values, 99))
            };
            limits.numbers = if low == high {
                vec![low, low]
            } else {
                steps(low, high, rule)
            };
        }
        if own_zero {
            limits.numbers.retain(|limit| !limit.is_zero());
            let place = limits
                .numbers
                .partition_point(|limit| *limit < Decimal::ZERO);
            limits.numbers.splice(place..place, [Decimal::ZERO; 2]);
        }
        let last = limits.places() - 1;
        limits.open(limits.place(lowest) == 0, limits.place(highest) == last);
        limits
    }

    /// Describes each class with its place.
    pub(super) fn classes(&self, whole: bool) -> Vec<(usize, DistributionClass)> {
        let mut found = Vec::new();
        for place in 0..self.places() {
            let from = place.checked_sub(1).map(|index| self.numbers[index]);
            let to = self.numbers.get(place).copied();
            let is_open = match (from, to) {
                (None, None) => false,
                (None, _) => self.open_start,
                (_, None) => self.open_end,
                _ => true,
            };
            // The class before an own class of the same number ends below it.
            let after_own = place >= 2 && self.numbers[place - 2] == self.numbers[place - 1];
            let label = if whole {
                whole_label(from, to, after_own)
            } else {
                Some(label(from, to, after_own))
            };
            if let Some(label) = label.filter(|_| is_open) {
                let class = DistributionClass {
                    key: (found.len() + 1).to_string(),
                    from: Cell::Value(from),
                    to: Cell::Value(to),
                    label,
                };
                found.push((place, class));
            }
        }
        found
    }
}

/// How [ClassLimits::choose] finds the limits.
#[derive(Debug, Clone, Copy)]
pub(super) struct Rule {
    /// Most closed classes, without the class of 0 and the one next to it.
    pub(super) classes: u32,
    /// Whether every value is a whole number.
    pub(super) whole: bool,
    /// Whether the values are differences. Then 0 always has its own class.
    pub(super) differences: bool,
    /// Whether the limits cover all values and not only those from 1 to 99 percent.
    pub(super) all_values: bool,
}

/// Returns the value at a percent by nearest rank without a complete sort.
fn rank(values: &mut [Decimal], percent: usize) -> Decimal {
    let place = (percent * values.len()).div_ceil(100) - 1;
    *values.select_nth_unstable(place).1
}

fn steps(low: Decimal, high: Decimal, rule: Rule) -> Vec<Decimal> {
    // Values have six decimal places. Every step is 1, 2 or 5 times a power of ten.
    let small = (0..6).rev().map(|places| Decimal::new(1, places + 1));
    let large = (0..28).map(|power| Decimal::from(10_u128.pow(power)));
    let powers = small.filter(|_| !rule.whole).chain(large);
    let steps = powers.flat_map(|power| [1, 2, 5].map(|n| power.checked_mul(Decimal::from(n))));
    for step in steps.flatten() {
        let ends = low.checked_div(step).zip(high.checked_div(step));
        let Some((first, last)) = ends.map(|(low, high)| (low.floor(), high.floor())) else {
            continue;
        };
        if last - first < rule.classes.into() {
            let mut limits = Vec::new();
            let mut number = first;
            while number <= last + Decimal::ONE {
                limits.extend(number.checked_mul(step));
                number += Decimal::ONE;
            }
            return limits;
        }
    }
    vec![low, high]
}

fn text(number: Decimal) -> String {
    number.normalize().to_string()
}

fn label(from: Option<Decimal>, to: Option<Decimal>, after_own: bool) -> String {
    match (from.map(text), to.map(text)) {
        (Some(from), Some(to)) if from == to => from,
        (Some(from), Some(to)) if after_own => format!("above {from} to {to}"),
        (Some(from), Some(to)) => format!("{from} to {to}"),
        (Some(from), None) if after_own => format!("above {from}"),
        (Some(from), None) => format!("{from} or more"),
        (None, Some(to)) => format!("below {to}"),
        (None, None) => String::new(),
    }
}

/// Names the whole numbers of a class. A class without one has no text.
fn whole_label(from: Option<Decimal>, to: Option<Decimal>, after_own: bool) -> Option<String> {
    if from.is_some() && from == to {
        return from.map(text);
    }
    // Next to the largest decimal number there is no other one.
    let low = match from {
        Some(from) if after_own => Some(from.floor().checked_add(Decimal::ONE)?),
        from => from.map(|from| from.ceil()),
    };
    let high = match to {
        Some(to) => Some(to.ceil().checked_sub(Decimal::ONE)?),
        None => None,
    };
    match (low, high) {
        (Some(low), Some(high)) if low > high => None,
        (Some(low), Some(high)) if low == high => Some(text(low)),
        (Some(low), Some(high)) => Some(format!("{} to {}", text(low), text(high))),
        (Some(low), None) => Some(format!("{} or more", text(low))),
        (None, Some(high)) => Some(format!("{} or less", text(high))),
        (None, None) => None,
    }
}

/// One class of an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DistributionClass {
    /// The key of the class in the rows.
    pub key: String,
    /// The lower limit, or null if the class is open or has no limits.
    pub from: Cell,
    /// The upper limit, or null. It is equal to the lower one for a class of one number.
    pub to: Cell,
    /// The text for a user.
    pub label: String,
}

/// The classes of the days late of a line. The place of a class is its position.
pub(super) fn late_classes() -> Vec<(usize, DistributionClass)> {
    fixed(LateClass::ALL.map(|class| (class.key(), class.label())))
}

/// The classes of the difference of the days late of a line on both sides.
pub(super) const LATE_CHANGES: [(&str, &str); 12] = [
    ("earlier_8", "8 or more days earlier"),
    ("earlier_4-7", "4 to 7 days earlier"),
    ("earlier_2-3", "2 to 3 days earlier"),
    ("earlier_1", "1 day earlier"),
    ("same", "No change"),
    ("later_1", "1 day later"),
    ("later_2-3", "2 to 3 days later"),
    ("later_4-7", "4 to 7 days later"),
    ("later_8", "8 or more days later"),
    ("only_here", "Shipped only here"),
    ("only_base", "Shipped only in the base"),
    ("neither", "Shipped by neither"),
];

/// Returns the place of a difference of two shipped lines in [LATE_CHANGES].
pub(super) fn late_change(days: Decimal) -> usize {
    let size = days.abs();
    let steps = [1, 2, 4, 8].map(Decimal::from);
    let distance = steps.iter().filter(|step| size >= **step).count();
    if days.is_sign_negative() {
        4 - distance
    } else {
        4 + distance
    }
}

pub(super) fn fixed<const N: usize>(classes: [(&str, &str); N]) -> Vec<(usize, DistributionClass)> {
    let classes = classes.into_iter().enumerate();
    let classes = classes.map(|(place, (key, label))| {
        let class = DistributionClass {
            key: key.to_owned(),
            from: Cell::Value(None),
            to: Cell::Value(None),
            label: label.to_owned(),
        };
        (place, class)
    });
    classes.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap_or_default()
    }

    /// Reads a list as in a request.
    fn limits(text: &str) -> Option<ClassLimits> {
        let words: Vec<_> = text.split(',').collect();
        let numbers = words.iter().filter(|word| **word != "open");
        let numbers = numbers.map(|word| d(word)).collect();
        let open = |word: Option<&&str>| word == Some(&"open");
        ClassLimits::new(numbers, open(words.first()), open(words.last()))
    }

    fn labels(limits: &ClassLimits, whole: bool) -> Vec<String> {
        let classes = limits.classes(whole).into_iter();
        classes.map(|(_, class)| class.label).collect()
    }

    fn choose(values: &[&str], classes: u32, whole: bool, differences: bool) -> String {
        let rule = Rule {
            classes,
            whole,
            differences,
            all_values: false,
        };
        let values = values.iter().map(|value| d(value)).collect();
        ClassLimits::choose(values, rule).texts().join(",")
    }

    #[test]
    fn a_list_of_limits_describes_all_classes() {
        for (text, expected) in [
            ("0,10,20", vec!["0 to 10", "10 to 20"]),
            ("open,5,open", vec!["below 5", "5 or more"]),
            ("5,5", vec!["5"]),
            ("open,5,5,open", vec!["below 5", "5", "above 5"]),
            (
                "open,-10,0,0,10,open",
                vec!["below -10", "-10 to 0", "0", "above 0 to 10", "10 or more"],
            ),
        ] {
            let limits = limits(text).unwrap_or_default();
            assert_eq!(labels(&limits, false), expected, "{text}");
            assert_eq!(limits.texts().join(","), text);
        }
        for text in ["open", "2,1", "1,1,1", "open,open"] {
            assert_eq!(limits(text), None, "{text}");
        }
        // The class between 0 and 1 has no whole number.
        let whole = limits("open,0,0,1,5,open").unwrap_or_default();
        assert_eq!(
            labels(&whole, true),
            ["-1 or less", "0", "1 to 4", "5 or more"]
        );
        let places = ["-1", "0", "1", "4", "5"].map(|value| whole.place(d(value)));
        assert_eq!(places, [0, 1, 3, 3, 4]);
    }

    #[test]
    fn the_largest_numbers_are_possible_limits() {
        let ends = vec![Decimal::MIN, Decimal::MIN, Decimal::MAX, Decimal::MAX];
        let limits = ClassLimits::new(ends, true, true).unwrap_or_default();
        let (low, high) = (Decimal::MIN.to_string(), Decimal::MAX.to_string());
        // No number is below the first class or above the last one.
        let whole = labels(&limits, true);
        assert_eq!((whole.len(), &whole[0], &whole[2]), (3, &low, &high));
        assert_eq!(labels(&limits, false).len(), 5);
    }

    #[test]
    fn the_limits_are_round_numbers_around_the_values() {
        assert_eq!(
            choose(&["412000", "588000"], 12, false, false),
            "400000,420000,440000,460000,480000,500000,520000,540000,560000,580000,600000"
        );
        // Lines shipped late by week. The weeks without one have their own class.
        let weeks = choose(&["0", "0", "1", "7", "23"], 5, true, false);
        assert_eq!(weeks, "0,0,5,10,15,20,25");
        let weeks = limits(&weeks).unwrap_or_default();
        assert_eq!(
            labels(&weeks, true),
            ["0", "1 to 4", "5 to 9", "10 to 14", "15 to 19", "20 to 24"]
        );
        assert_eq!(choose(&["7.5", "7.5"], 12, false, false), "7.5,7.5");
        assert_eq!(choose(&["0", "0"], 12, false, false), "0,0");
        assert_eq!(choose(&[], 12, false, false), "");
        // With values below 0, it is a normal limit. A difference of 0 is always a class.
        assert_eq!(choose(&["-10", "0", "10"], 4, false, false), "-10,0,10,20");
        assert_eq!(choose(&["-10", "10"], 4, false, true), "-10,0,0,10,20");
        assert_eq!(
            choose(&["0.01", "0.05"], 4, false, false),
            "0,0.02,0.04,0.06"
        );
        // Two values of 300 lie outside of 1 to 99 percent.
        let mut many = vec!["10"; 149];
        many.extend(vec!["20"; 149]);
        many.extend(["-500", "900"]);
        assert_eq!(choose(&many, 4, false, false), "open,10,15,20,25,open");
    }

    #[test]
    fn a_change_of_the_days_late_has_one_of_nine_classes() {
        let days = ["-9", "-8", "-7", "-3", "-1", "0", "1", "2", "4", "8"];
        let places = days.map(|days| LATE_CHANGES[late_change(d(days))].0);
        assert_eq!(
            places,
            [
                "earlier_8",
                "earlier_8",
                "earlier_4-7",
                "earlier_2-3",
                "earlier_1",
                "same",
                "later_1",
                "later_2-3",
                "later_4-7",
                "later_8"
            ]
        );
    }
}
