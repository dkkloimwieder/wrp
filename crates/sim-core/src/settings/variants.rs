//! Variants of the random events.
//!
//! Each event has a list of variants. A run makes every combination of the
//! variants of all events, see [crate::matrix].

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::Faults;
use crate::random::Distribution;
use crate::registry;

/// The message of a range whose ends are in the wrong order. The field is the range.
pub const LOW_ABOVE_HIGH: &str = "low must not be above high";
/// The start of the message of a variant that exists already. Its number follows.
pub const EQUAL_VARIANT: &str = "is equal to variant";

/// Low and high end of a range with its distribution. Equal ends are a fixed value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Range {
    /// Lowest value.
    #[serde(with = "rust_decimal::serde::str")]
    pub low: Decimal,
    /// Highest value.
    #[serde(with = "rust_decimal::serde::str")]
    pub high: Decimal,
    /// Which values of the range are common.
    #[serde(default)]
    pub distribution: Distribution,
}

impl Range {
    /// Returns a range with the normal distribution.
    #[must_use]
    pub fn normal(low: Decimal, high: Decimal) -> Self {
        Self {
            low,
            high,
            distribution: Distribution::Normal,
        }
    }

    /// Returns whether the range is one value, so its distribution has no effect.
    #[must_use]
    pub fn is_fixed(self) -> bool {
        self.low == self.high
    }

    // Equal effects have an equal range.
    fn effective(self) -> Self {
        if self.is_fixed() {
            Self::normal(self.low, self.high)
        } else {
            self
        }
    }
}

/// The JSON of a range whose distribution is next to it in the variant.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ends {
    #[serde(with = "rust_decimal::serde::str")]
    low: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    high: Decimal,
}

impl Ends {
    fn with(self, distribution: Distribution) -> Range {
        Range {
            low: self.low,
            high: self.high,
            distribution,
        }
    }
}

impl From<Range> for Ends {
    fn from(range: Range) -> Self {
        Self {
            low: range.low,
            high: range.high,
        }
    }
}

/// Orders that arrive late.
///
/// In JSON the distribution of the days is next to `percent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "LateJson", into = "LateJson")]
pub struct LateVariant {
    /// Percent of the orders that are late.
    pub percent: Decimal,
    /// Calendar days late, rounded to whole days and at least one.
    pub days: Range,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LateJson {
    #[serde(with = "rust_decimal::serde::str")]
    percent: Decimal,
    days: Ends,
    #[serde(default)]
    distribution: Distribution,
}

impl From<LateJson> for LateVariant {
    fn from(json: LateJson) -> Self {
        Self {
            percent: json.percent,
            days: json.days.with(json.distribution),
        }
    }
}

impl From<LateVariant> for LateJson {
    fn from(variant: LateVariant) -> Self {
        Self {
            percent: variant.percent,
            days: variant.days.into(),
            distribution: variant.days.distribution,
        }
    }
}

/// Stops of every station.
///
/// In JSON the distribution of the repair is next to `mean_open_hours`. The time
/// between two stops is always exponential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "StopJson", into = "StopJson")]
pub struct StopVariant {
    /// Mean open hours from one repair to the next stop.
    pub mean_open_hours: Decimal,
    /// Elapsed hours of a repair.
    pub repair_hours: Range,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StopJson {
    #[serde(with = "rust_decimal::serde::str")]
    mean_open_hours: Decimal,
    repair_hours: Ends,
    #[serde(default)]
    distribution: Distribution,
}

impl From<StopJson> for StopVariant {
    fn from(json: StopJson) -> Self {
        Self {
            mean_open_hours: json.mean_open_hours,
            repair_hours: json.repair_hours.with(json.distribution),
        }
    }
}

impl From<StopVariant> for StopJson {
    fn from(variant: StopVariant) -> Self {
        Self {
            mean_open_hours: variant.mean_open_hours,
            repair_hours: variant.repair_hours.into(),
            distribution: variant.repair_hours.distribution,
        }
    }
}

/// Times in which nothing of a vendor arrives.
///
/// In JSON the distribution of the days is next to `mean_days_between`. The time between two
/// outages is always exponential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "OutageJson", into = "OutageJson")]
pub struct OutageVariant {
    /// Mean calendar days from the end of an outage to the next one.
    pub mean_days_between: Decimal,
    /// Calendar days of an outage, rounded to whole days and at least one.
    pub days: Range,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutageJson {
    #[serde(with = "rust_decimal::serde::str")]
    mean_days_between: Decimal,
    days: Ends,
    #[serde(default)]
    distribution: Distribution,
}

impl From<OutageJson> for OutageVariant {
    fn from(json: OutageJson) -> Self {
        Self {
            mean_days_between: json.mean_days_between,
            days: json.days.with(json.distribution),
        }
    }
}

impl From<OutageVariant> for OutageJson {
    fn from(variant: OutageVariant) -> Self {
        Self {
            mean_days_between: variant.mean_days_between,
            days: variant.days.into(),
            distribution: variant.days.distribution,
        }
    }
}

/// The variants of each random event. An event without a variant never happens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EventVariants {
    /// Percent change of the setup time of each operation.
    pub setup_time_pct: Vec<Range>,
    /// Percent change of the run time of each operation.
    pub run_time_pct: Vec<Range>,
    /// Percent change of the quantity on each enabled BOM line.
    pub variable_consumption_pct: Vec<Range>,
    /// Percent change of the planned loss at each operation and line.
    pub random_scrap_pct: Vec<Range>,
    /// Purchases that arrive after their promised date.
    pub late_purchases: Vec<LateVariant>,
    /// Transfers that arrive after their promised date.
    pub late_transfers: Vec<LateVariant>,
    /// Stations that stop and need a repair.
    pub station_stops: Vec<StopVariant>,
    /// Purchases that are late as often as the values of their vendor say. The only variant
    /// is `true`.
    pub vendor_performance: Vec<bool>,
    /// Vendors that deliver nothing for some days.
    pub vendor_outages: Vec<OutageVariant>,
}

/// A random event. The order is the one of the matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKey {
    /// Setup time of an operation.
    SetupTimePct,
    /// Run time of an operation.
    RunTimePct,
    /// Quantity of a part.
    VariableConsumptionPct,
    /// Percent change of operation and component loss.
    RandomScrapPct,
    /// Late purchases.
    LatePurchases,
    /// Late transfers.
    LateTransfers,
    /// Stops of a station.
    StationStops,
    /// Late purchases by vendor.
    VendorPerformance,
    /// Outages of vendors.
    VendorOutages,
}

impl EventKey {
    /// All events in the order of the matrix.
    pub const ALL: [Self; 9] = [
        Self::SetupTimePct,
        Self::RunTimePct,
        Self::VariableConsumptionPct,
        Self::RandomScrapPct,
        Self::LatePurchases,
        Self::LateTransfers,
        Self::StationStops,
        Self::VendorPerformance,
        Self::VendorOutages,
    ];

    /// Returns the name of the event in JSON.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::SetupTimePct => "setup_time_pct",
            Self::RunTimePct => "run_time_pct",
            Self::VariableConsumptionPct => "variable_consumption_pct",
            Self::RandomScrapPct => "random_scrap_pct",
            Self::LatePurchases => "late_purchases",
            Self::LateTransfers => "late_transfers",
            Self::StationStops => "station_stops",
            Self::VendorPerformance => "vendor_performance",
            Self::VendorOutages => "vendor_outages",
        }
    }
}

/// The number of the variant of each event that is on, from 1.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct EventChoice(pub BTreeMap<EventKey, u32>);

/// The values of one combination. An absent event never happens.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Events {
    /// Percent change of the setup time of each operation.
    pub setup_time_pct: Option<Range>,
    /// Percent change of the run time of each operation.
    pub run_time_pct: Option<Range>,
    /// Percent change of the quantity on each enabled BOM line.
    pub variable_consumption_pct: Option<Range>,
    /// Percent change of the planned loss at each operation and line.
    pub random_scrap_pct: Option<Range>,
    /// Purchases that arrive after their promised date.
    pub late_purchases: Option<LateVariant>,
    /// Transfers that arrive after their promised date.
    pub late_transfers: Option<LateVariant>,
    /// Stations that stop and need a repair.
    pub station_stops: Option<StopVariant>,
    /// Whether the values of each vendor decide its late purchases.
    pub vendor_performance: bool,
    /// Vendors that deliver nothing for some days.
    pub vendor_outages: Option<OutageVariant>,
}

impl EventVariants {
    /// Returns the number of variants of an event.
    #[must_use]
    pub fn count(&self, event: EventKey) -> usize {
        match event {
            EventKey::SetupTimePct => self.setup_time_pct.len(),
            EventKey::RunTimePct => self.run_time_pct.len(),
            EventKey::VariableConsumptionPct => self.variable_consumption_pct.len(),
            EventKey::RandomScrapPct => self.random_scrap_pct.len(),
            EventKey::LatePurchases => self.late_purchases.len(),
            EventKey::LateTransfers => self.late_transfers.len(),
            EventKey::StationStops => self.station_stops.len(),
            EventKey::VendorPerformance => self.vendor_performance.len(),
            EventKey::VendorOutages => self.vendor_outages.len(),
        }
    }

    /// Returns the number of combinations. An event without a variant does not count.
    #[must_use]
    pub fn combinations(&self) -> usize {
        let counts = EventKey::ALL.into_iter().map(|event| self.count(event));
        counts.fold(1, |product, count| product.saturating_mul(count.max(1)))
    }

    /// Returns the values of a combination.
    #[must_use]
    pub fn choose(&self, choice: &EventChoice) -> Events {
        let number = |event| choice.0.get(&event).copied();
        Events {
            setup_time_pct: pick(&self.setup_time_pct, number(EventKey::SetupTimePct)),
            run_time_pct: pick(&self.run_time_pct, number(EventKey::RunTimePct)),
            variable_consumption_pct: pick(
                &self.variable_consumption_pct,
                number(EventKey::VariableConsumptionPct),
            ),
            random_scrap_pct: pick(&self.random_scrap_pct, number(EventKey::RandomScrapPct)),
            late_purchases: pick(&self.late_purchases, number(EventKey::LatePurchases)),
            late_transfers: pick(&self.late_transfers, number(EventKey::LateTransfers)),
            station_stops: pick(&self.station_stops, number(EventKey::StationStops)),
            vendor_performance: number(EventKey::VendorPerformance).is_some(),
            vendor_outages: pick(&self.vendor_outages, number(EventKey::VendorOutages)),
        }
    }

    /// Returns whether a choice names one existing variant of each event that is on.
    pub(super) fn fits(&self, choice: &EventChoice) -> bool {
        EventKey::ALL.into_iter().all(|event| {
            let count = self.count(event);
            match choice.0.get(&event).map(|number| usize::try_from(*number)) {
                None => count == 0,
                Some(number) => number.is_ok_and(|number| (1..=count).contains(&number)),
            }
        })
    }

    pub(super) fn validate(&self, faults: &mut Faults) {
        let Self {
            setup_time_pct,
            run_time_pct,
            variable_consumption_pct,
            random_scrap_pct,
            late_purchases,
            late_transfers,
            station_stops,
            vendor_performance,
            vendor_outages,
        } = self;
        check(EventKey::SetupTimePct, setup_time_pct, faults);
        check(EventKey::RunTimePct, run_time_pct, faults);
        check(
            EventKey::VariableConsumptionPct,
            variable_consumption_pct,
            faults,
        );
        check(EventKey::RandomScrapPct, random_scrap_pct, faults);
        check(EventKey::LatePurchases, late_purchases, faults);
        check(EventKey::LateTransfers, late_transfers, faults);
        check(EventKey::StationStops, station_stops, faults);
        faults.check(
            matches!(vendor_performance[..], [] | [true]),
            "event_variants.vendor_performance",
            "must be [true] or empty",
        );
        check(EventKey::VendorOutages, vendor_outages, faults);
    }
}

fn pick<T: Copy>(variants: &[T], number: Option<u32>) -> Option<T> {
    let index = usize::try_from(number?).ok()?.checked_sub(1)?;
    variants.get(index).copied()
}

/// A variant as a list of paths and numbers for the rules.
trait Variant: Copy + Eq + std::hash::Hash {
    /// The variant without a distribution that has no effect.
    fn effective(self) -> Self;
    /// The path of the range, empty for the variant itself, and the range.
    fn range(&self) -> (&'static str, Range);
    /// The path and the value of the number that is not in the range.
    fn single(&self) -> Option<(&'static str, Decimal)>;
}

impl Variant for Range {
    fn effective(self) -> Self {
        Range::effective(self)
    }

    fn range(&self) -> (&'static str, Range) {
        ("", *self)
    }

    fn single(&self) -> Option<(&'static str, Decimal)> {
        None
    }
}

impl Variant for LateVariant {
    fn effective(self) -> Self {
        Self {
            days: self.days.effective(),
            ..self
        }
    }

    fn range(&self) -> (&'static str, Range) {
        ("days", self.days)
    }

    fn single(&self) -> Option<(&'static str, Decimal)> {
        Some(("percent", self.percent))
    }
}

impl Variant for StopVariant {
    fn effective(self) -> Self {
        Self {
            repair_hours: self.repair_hours.effective(),
            ..self
        }
    }

    fn range(&self) -> (&'static str, Range) {
        ("repair_hours", self.repair_hours)
    }

    fn single(&self) -> Option<(&'static str, Decimal)> {
        Some(("mean_open_hours", self.mean_open_hours))
    }
}

impl Variant for OutageVariant {
    fn effective(self) -> Self {
        Self {
            days: self.days.effective(),
            ..self
        }
    }

    fn range(&self) -> (&'static str, Range) {
        ("days", self.days)
    }

    fn single(&self) -> Option<(&'static str, Decimal)> {
        Some(("mean_days_between", self.mean_days_between))
    }
}

fn check<T: Variant>(event: EventKey, variants: &[T], faults: &mut Faults) {
    let setting = registry::event(event);
    let mut positions = std::collections::HashMap::new();
    for (index, variant) in variants.iter().enumerate() {
        let place = format!("event_variants.{}[{index}]", event.key());
        let (path, range) = variant.range();
        let part = |name: &str| {
            if path.is_empty() {
                name.to_owned()
            } else {
                format!("{path}.{name}")
            }
        };
        let single = variant
            .single()
            .map(|(name, value)| (name.to_owned(), value));
        let ends = [(part("low"), range.low), (part("high"), range.high)];
        for (name, number) in single.into_iter().chain(ends) {
            let rule = setting.values.iter().find(|value| value.path == name);
            let Some(rule) = rule else {
                unreachable!("the value {name} of {event:?} is missing in the registry")
            };
            if let Some(message) = rule.number_fault(number) {
                faults.check(false, format!("{place}.{name}"), message);
            }
        }
        let field = if path.is_empty() {
            place.clone()
        } else {
            format!("{place}.{path}")
        };
        faults.check(range.low <= range.high, field, LOW_ABOVE_HIGH);
        let first = *positions.entry(variant.effective()).or_insert(index);
        if first != index {
            faults.check(false, place, format!("{EQUAL_VARIANT} {}", first + 1));
        }
    }
}
