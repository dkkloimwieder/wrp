//! The opening stock of a run that starts like a working factory.
//!
//! Each item has enough units for its own lead time and for some more days of its average
//! need, and also its safety stock. The need goes down through all BOMs, so each subassembly
//! and each part has stock too. A running factory has goods on order and in work for its lead
//! times. A generated start has none, so the stock takes their place.

use std::collections::BTreeMap;

use mrp_core::schedule::CalendarIndex;
use mrp_core::{NodeKey, PlanningSnapshot};
use rust_decimal::{Decimal, RoundingStrategy};
use sim_core::warm_up::own_days;

use super::draw::{draw, whole};
use super::factory::Factory;
use super::profile::DemandProfile;
use super::{DemandFault, MAX_QUANTITY, StockSettings};

/// Name of this generator in the keys of its random values.
const NAME: &str = "stock";
/// Decimal places of a quantity.
const QUANTITY_SCALE: u32 = 6;
/// A division can leave a rest in the last digits, which must not change a whole number.
const EXACT_SCALE: u32 = 9;

/// The values that each item draws. Each one has its own random number.
#[derive(Debug, Clone, Copy)]
enum Part {
    /// Days of demand after the lead time.
    CoverDays = 0,
    /// Whether the rest of a whole item gives one more unit.
    Rest = 1,
    /// Share of the calculated stock.
    Share = 2,
    /// Whether the item starts without stock.
    Empty = 3,
}

/// Units of one item at a site in the common pool. They have no lot and never expire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StockRow {
    /// The item at its site.
    pub node: NodeKey,
    /// Base units, more than zero.
    pub units: Decimal,
    /// Whole days of the average need that the units cover. Absent without a need.
    pub cover_days: Option<u64>,
}

/// The generated opening stock and what the checks of a run tell about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stock {
    /// Rows in the order of the keys, at most one for each item and site.
    pub rows: Vec<StockRow>,
    /// Items at a site that the sales need and MRP plans, but that have no unit.
    pub items_without_stock: usize,
    /// Items at a site that the sales need, but that MRP does not plan.
    pub not_planned: usize,
    /// Items at a site that a project needs and that keep the pool of the project.
    pub other_pool: usize,
    /// Longest lead time of an item with a need, in days.
    pub longest_lead_days: u64,
}

fn in_range(value: Option<Decimal>) -> Result<Decimal, DemandFault> {
    value.ok_or(DemandFault::OutOfRange)
}

/// Calculates the opening stock.
///
/// `snapshot` has the stored policies, sources and calendars. Give the snapshot of an
/// extraction, because a snapshot for the cost has no calendars. A change of a policy or a
/// condition must not be in it, so all cases start with the same factory.
///
/// # Errors
///
/// Returns [DemandFault::NoLeadTime] if the calendars give no date for an order,
/// [DemandFault::LargeQuantity] for a stock that no column can hold, and
/// [DemandFault::OutOfRange].
pub fn generate(
    factory: &Factory,
    snapshot: &PlanningSnapshot,
    profile: &DemandProfile,
    settings: &StockSettings,
) -> Result<Stock, DemandFault> {
    let calendars = CalendarIndex::new(snapshot);
    let sources: BTreeMap<_, _> = snapshot.sources.iter().map(|row| (&row.id, row)).collect();
    let policies = snapshot.policies.iter().map(|row| {
        let node = NodeKey {
            item_id: row.item_id.clone(),
            site_location_id: row.site_location_id.clone(),
        };
        (node, row)
    });
    // The keys give one order for every order of the rows.
    let policies: BTreeMap<_, _> = policies.collect();
    let needs = profile.all_needs(factory)?;
    let mut stock = Stock::default();
    for (node, policy) in policies {
        // An item without a source that no BOM uses has only the need of its sales.
        let Some(position) = factory.paths.position(&node) else {
            let need = profile.needs.get(&node);
            let needed = need.is_some_and(|need| need.common > Decimal::ZERO);
            let is_planned = policy.replenishes_stock() || policy.phantom;
            stock.not_planned += usize::from(needed && !is_planned);
            continue;
        };
        let (need, good) = (&needs[position], &factory.goods[position]);
        let needed = need.common > Decimal::ZERO;
        stock.other_pool += usize::from(need.other > Decimal::ZERO);
        if !policy.replenishes_stock() {
            // The need of a phantom goes to its parts.
            stock.not_planned += usize::from(needed && !policy.phantom);
            continue;
        }
        let random = |part: Part| {
            draw(
                settings.seed,
                NAME,
                [&good.item, &good.site],
                0,
                part as i32,
            )
        };
        let mut units = Decimal::ZERO;
        if needed {
            let no_date = || DemandFault::NoLeadTime {
                item: good.item.clone(),
            };
            let source = factory.preferred.get(&node).and_then(|id| sources.get(id));
            let mut days = 0;
            if let Some(source) = source {
                let calendars = calendars.as_ref().map_err(|_| no_date())?;
                let processing = policy.gr_processing_days;
                days = own_days(calendars, source, processing, snapshot.snapshot_date)
                    .map_err(|_| no_date())?;
            }
            stock.longest_lead_days = stock.longest_lead_days.max(days);
            if !settings.cover_lead_time {
                days = 0;
            }
            let (low, high) = (settings.min_cover_days, settings.max_cover_days);
            days += u64::from(whole(&mut random(Part::CoverDays), low, high));
            // One large sale must not give stock for many weeks.
            let days = days.min(profile.selling_days.into());
            units = in_range(need.common.checked_mul(days.into()))?;
            units = in_range(units.checked_div(profile.days.into()))?;
        }
        units = in_range(units.checked_add(policy.safety_stock_qty))?;
        let (low, high) = (settings.min_stock_percent, settings.max_stock_percent);
        let share = whole(&mut random(Part::Share), low, high);
        units = in_range(units.checked_mul(share.into()))? / Decimal::ONE_HUNDRED;
        if random(Part::Empty).chance(settings.empty_items_percent.into(), 100) {
            units = Decimal::ZERO;
        }
        if factory.is_whole(&node.item_id, &profile.sold_in_parts) {
            units = whole_units(units, |rest| random(Part::Rest).chance(rest, REST));
        } else {
            units = units
                .round_dp_with_strategy(QUANTITY_SCALE, RoundingStrategy::MidpointAwayFromZero);
        }
        if units > Decimal::from(MAX_QUANTITY) {
            return Err(DemandFault::LargeQuantity {
                item: good.item.clone(),
            });
        }
        if units.is_zero() {
            stock.items_without_stock += usize::from(needed);
            continue;
        }
        let cover = units.checked_mul(profile.days.into());
        let cover = cover
            .filter(|_| needed)
            .and_then(|n| n.checked_div(need.common));
        stock.rows.push(StockRow {
            node,
            units: units.normalize(),
            cover_days: cover.map(|days| u64::try_from(days.floor()).unwrap_or(u64::MAX)),
        });
    }
    Ok(stock)
}

/// Parts of one unit in the chance of a rest.
const REST: u64 = 1_000_000_000;

/// Returns the whole units. The rest is the chance of one more unit.
///
/// Rounding up would give one unit to each slow item, and a large catalog has thousands.
fn whole_units(units: Decimal, one_more: impl FnOnce(u64) -> bool) -> Decimal {
    let exact = units.round_dp_with_strategy(EXACT_SCALE, RoundingStrategy::MidpointAwayFromZero);
    let full = exact.floor();
    let rest = u64::try_from((exact - full) * Decimal::from(REST)).unwrap_or(0);
    if one_more(rest) {
        full + Decimal::ONE
    } else {
        full
    }
}
