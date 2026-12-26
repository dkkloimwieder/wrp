//! Every condition of the settings with every combination of the event variants.
//!
//! Each entry of the matrix is one condition of the run. The base of the
//! comparison is the first policy in the same condition, so a comparison never
//! mixes two variants.

use std::collections::BTreeSet;

use rust_decimal::Decimal;

use crate::registry;
use crate::settings::{
    Condition, Distribution, EventChoice, EventKey, EventVariants, LateVariant, OutageVariant,
    Range, STORED_DATA, StopVariant,
};

/// Returns each entry with each combination of the variants.
///
/// The entries change slowest. Then the events follow in the order of
/// [EventKey], and the last one changes fastest. If no event has a variant,
/// the answer has the entries without a change.
///
/// The name has only the events with several variants. The name of the stored
/// data is left out before them, if it is the only entry and has no change.
#[must_use]
pub fn matrix(entries: &[Condition], variants: &EventVariants) -> Vec<Condition> {
    let choices = choices(variants);
    let only_stored = entries.len() == 1
        && Condition {
            event_variants: EventChoice::default(),
            ..entries[0].clone()
        } == Condition::new(STORED_DATA);
    let mut names = BTreeSet::new();
    let mut matrix = Vec::with_capacity(entries.len().saturating_mul(choices.len()));
    for entry in entries {
        for choice in &choices {
            let events = choice.0.iter();
            let events = events
                .filter(|(event, _)| variants.count(**event) > 1)
                .map(|(event, number)| describe(*event, variants, *number));
            let mut parts: Vec<String> = events.collect();
            if !only_stored || parts.is_empty() {
                parts.insert(0, entry.name.clone());
            }
            matrix.push(Condition {
                name: unique_name(parts.join("; "), &mut names),
                event_variants: choice.clone(),
                ..entry.clone()
            });
        }
    }
    matrix
}

fn choices(variants: &EventVariants) -> Vec<EventChoice> {
    let mut choices = vec![EventChoice::default()];
    for event in EventKey::ALL {
        let count = u32::try_from(variants.count(event)).unwrap_or(u32::MAX);
        if count == 0 {
            continue;
        }
        let with = |choice: EventChoice| {
            (1..=count).map(move |number| {
                let mut choice = choice.clone();
                choice.0.insert(event, number);
                choice
            })
        };
        choices = choices.into_iter().flat_map(with).collect();
    }
    choices
}

/// Returns the name, or the name with a number after it if somebody has it already.
///
/// The answer is then in `names`.
pub fn unique_name(name: String, names: &mut BTreeSet<String>) -> String {
    let numbered = (2..).map(|number| format!("{name} ({number})"));
    let mut candidates = std::iter::once(name.clone()).chain(numbered);
    let Some(name) = candidates.find(|candidate| !names.contains(candidate)) else {
        unreachable!("the numbers after a name never end");
    };
    names.insert(name.clone());
    name
}

/// Returns the label of an event and the values of one variant.
fn describe(event: EventKey, variants: &EventVariants, number: u32) -> String {
    let choice = EventChoice([(event, number)].into());
    let events = variants.choose(&choice);
    let change = |range: Range| span(range, signed, |_| " %");
    let late = |variant: LateVariant| {
        let days = span(variant.days, plain, days);
        format!("{} %, {days}", plain(variant.percent))
    };
    let stops = |variant: StopVariant| {
        let mean = variant.mean_open_hours;
        let repair = span(variant.repair_hours, plain, hours);
        format!("every {} open{}, repair {repair}", plain(mean), hours(mean))
    };
    let outages = |variant: OutageVariant| {
        let mean = variant.mean_days_between;
        let length = span(variant.days, plain, days);
        format!("every {}{}, {length}", plain(mean), days(mean))
    };
    let text = match event {
        EventKey::SetupTimePct => events.setup_time_pct.map(change),
        EventKey::RunTimePct => events.run_time_pct.map(change),
        EventKey::PartUsePct => events.part_use_pct.map(change),
        EventKey::AssemblyScrapPct => events.assembly_scrap_pct.map(|r| span(r, plain, |_| " %")),
        EventKey::LatePurchases => events.late_purchases.map(late),
        EventKey::LateTransfers => events.late_transfers.map(late),
        EventKey::StationStops => events.station_stops.map(stops),
        EventKey::VendorPerformance => Some("on".to_owned()),
        EventKey::VendorOutages => events.vendor_outages.map(outages),
    };
    let label = registry::event(event).label;
    format!("{label}: {}", text.unwrap_or_default())
}

// The unit follows the high value.
fn span(range: Range, number: fn(Decimal) -> String, unit: fn(Decimal) -> &'static str) -> String {
    let unit = unit(range.high);
    if range.is_fixed() {
        return format!("{}{unit}", number(range.low));
    }
    // The normal distribution is the usual one, so only the others are in the name.
    let distribution = match range.distribution {
        Distribution::Normal => String::new(),
        other => format!(", {}", registry::distribution(other).label.to_lowercase()),
    };
    let (low, high) = (number(range.low), number(range.high));
    format!("{low} to {high}{unit}{distribution}")
}

fn days(number: Decimal) -> &'static str {
    if number == Decimal::ONE {
        " day"
    } else {
        " days"
    }
}

fn hours(number: Decimal) -> &'static str {
    if number == Decimal::ONE {
        " hour"
    } else {
        " hours"
    }
}

fn plain(number: Decimal) -> String {
    number.normalize().to_string()
}

// A change of zero has no sign.
fn signed(number: Decimal) -> String {
    let sign = if number > Decimal::ZERO { "+" } else { "" };
    format!("{sign}{}", plain(number))
}
