//! The demand of a run: which items sell, how much of each one, and when more or less.
//!
//! The profile has averages and no order. All generators read it, and none of them reads the
//! rows of another one.

use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use mrp_core::{ExtKey, NodeKey};
use rust_decimal::{Decimal, RoundingStrategy};
use sim_core::demand::Need;

use super::catalog::{Catalog, SaleItem};
use super::factory::Factory;
use super::load::{self, HoursFault, SiteOrders};
use super::orders::{SalesDates, positions};
use super::{DemandFault, LoadSettings, MAX_QUANTITY, OrderSettings, Peak, Quantity, orders};

/// Millionths of a unit.
const UNIT: u128 = 1_000_000;
/// The smallest change of the total demand, a thousandth of a unit.
const STEP: u128 = UNIT / 1_000;
/// One percent of a [Curve].
const PERCENT: u128 = 1_000_000;
/// One percent inside a [Curve]. The products with it still fit into 128 bits.
const FINE: u128 = PERCENT * 1_000_000;
/// One of this many items of a site sells more than the others.
const TOP_ITEMS: usize = 5;

/// The demand of each day in percent of the average.
///
/// The curve is level except for one smooth top. It has only whole numbers, because the last
/// digit of a sine depends on the machine. So each machine gives the same quantities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Curve {
    top: Option<Top>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Top {
    day: i64,
    /// Demand on the top day in parts of [FINE].
    high: u128,
    length: u128,
    /// Demand of the other days in parts of [FINE].
    low: u128,
}

/// Returns `(L^2 - 4 d^2)^2`, which is `L^4` at the top and 0 at both ends.
fn height(length: u128, distance: u64) -> u128 {
    let distance = 2 * u128::from(distance);
    if distance >= length {
        return 0;
    }
    (length * length - distance * distance).pow(2)
}

/// Returns the heights of all working days of the main part, and the most that they can have.
///
/// `sites` has the number of sites that work on each day.
fn heights(day: u32, length_days: u32, sites: &[u32]) -> (u128, u128) {
    let length = u128::from(length_days);
    let days = (0_u32..).zip(sites);
    let sum =
        days.map(|(at, sites)| height(length, u64::from(at.abs_diff(day))) * u128::from(*sites));
    let all: u128 = sites.iter().map(|sites| u128::from(*sites)).sum();
    (sum.sum(), length.pow(4) * all)
}

/// Returns the highest possible percent of a top, because no day can have less than 0.
///
/// The top is on `day` of the main part and lasts `length_days`. `sites` has one entry for
/// each day of the main part: the number of sites that work on it. If nobody works while the
/// top lasts, every percent is possible.
///
/// # Panics
///
/// Panics if the top is outside the days or has no length.
#[must_use]
pub fn highest_peak(day: u32, length_days: u32, sites: &[u32]) -> u32 {
    assert!(
        usize::try_from(day).is_ok_and(|day| day < sites.len()) && length_days > 0,
        "the top on day {day} with {length_days} days must be in the {} days",
        sites.len()
    );
    let (sum, all) = heights(day, length_days, sites);
    let most = (100 * all).checked_div(sum);
    most.and_then(|most| u32::try_from(most).ok())
        .unwrap_or(u32::MAX)
}

impl Curve {
    /// Returns a curve with the same demand on every day.
    #[must_use]
    pub fn level() -> Self {
        Self { top: None }
    }

    /// Returns a curve with one top.
    ///
    /// `sites` has the number of sites that work on each day of the main part. The orders are
    /// only on working days, so the average over these days is 100 percent. A day counts once
    /// for each site that works on it.
    ///
    /// # Errors
    ///
    /// Returns [DemandFault::PeakTooHigh] if a day would have less than 0 percent.
    ///
    /// # Panics
    ///
    /// Panics if the top is outside the days, has no length or is below 100 percent, and if no
    /// site works in the main part.
    pub fn new(peak: &Peak, sites: &[u32]) -> Result<Self, DemandFault> {
        let most = highest_peak(peak.day, peak.length_days, sites);
        assert!(peak.percent >= 100, "a top must be at least the average");
        if peak.percent > most {
            return Err(DemandFault::PeakTooHigh { most });
        }
        if peak.percent == 100 {
            return Ok(Self::level());
        }
        let percent = u128::from(peak.percent);
        let (sum, all) = heights(peak.day, peak.length_days, sites);
        assert!(all > 0, "a site must work in the main part");
        Ok(Self {
            top: Some(Top {
                day: peak.day.into(),
                high: percent * FINE,
                length: peak.length_days.into(),
                low: (100 * all - percent * sum) * FINE / (all - sum),
            }),
        })
    }

    /// Returns the demand of a day in millionths of a percent of the average.
    ///
    /// The days count from the first day of the main part. Earlier days are negative.
    #[must_use]
    pub fn at(&self, day: i64) -> u64 {
        let Some(top) = &self.top else {
            return narrow(100 * PERCENT);
        };
        let full = top.length.pow(4);
        let height = height(top.length, day.abs_diff(top.day));
        let value = top.low * (full - height) + top.high * height;
        let whole = full * (FINE / PERCENT);
        narrow((value + whole / 2) / whole)
    }
}

// The limits of the settings keep a curve below 2^64.
fn narrow(value: u128) -> u64 {
    let Ok(value) = value.try_into() else {
        unreachable!("the demand of a day must be at most 500 percent");
    };
    value
}

/// An item that a site sells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoldItem {
    /// Position in the items of its site in the [Catalog].
    pub item: usize,
    /// Average sales units of the main part, in millionths.
    pub units: u128,
    /// Whether the item belongs to the items that sell more.
    pub is_top: bool,
}

/// The items that one site sells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteDemand {
    /// Position of the site in the [Catalog].
    pub site: usize,
    /// Items in the order of the draw.
    pub items: Vec<SoldItem>,
}

/// The average demand of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemandProfile {
    /// Sites with generated orders. Empty for a profile of given sales.
    pub(super) sites: Vec<SiteDemand>,
    /// The curve of the demand.
    pub(super) curve: Curve,
    /// Base units that the sales need in `days`, without the parts.
    pub(super) needs: BTreeMap<NodeKey, Need>,
    /// Days of the needs.
    pub(super) days: u32,
    /// Days of the run from the first sale on.
    pub(super) selling_days: u32,
    /// Items with a sale of a part of a base unit.
    pub(super) sold_in_parts: BTreeSet<ExtKey>,
}

/// A sales line that already exists, for [DemandProfile::from_sales].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GivenSale {
    /// The sold item at its site.
    pub node: NodeKey,
    /// Whether the line belongs to the common demand pool.
    pub is_common: bool,
    /// Need date.
    pub date: NaiveDate,
    /// Open base units.
    pub quantity: Decimal,
}

fn node(catalog: &Catalog, site: usize, item: &SaleItem) -> NodeKey {
    NodeKey {
        item_id: item.id.clone(),
        site_location_id: catalog.sites[site].id.clone(),
    }
}

/// Converts millionths of a unit into a quantity.
fn quantity(units: u128) -> Result<Decimal, DemandFault> {
    let units = i128::try_from(units).map_err(|_| DemandFault::OutOfRange)?;
    Decimal::try_from_i128_with_scale(units, 6).map_err(|_| DemandFault::OutOfRange)
}

impl DemandProfile {
    /// Chooses the items and sizes the demand of generated orders.
    ///
    /// `dates` are those of the orders, and `selling_days` are the simulated days from the
    /// first sale on. A quantity from a load needs the factory.
    ///
    /// # Errors
    ///
    /// Returns the faults of the items, of the curve and of the load, and
    /// [DemandFault::NoWorkingDay] for a site without a working day in the main part.
    ///
    /// # Panics
    ///
    /// Panics if the settings ask for a load and there is no factory.
    pub fn from_settings(
        catalog: &Catalog,
        factory: Option<&Factory>,
        settings: &OrderSettings,
        dates: &SalesDates,
        selling_days: u32,
    ) -> Result<Self, DemandFault> {
        let choices = orders::choices(catalog, settings)?;
        let mut working = Vec::with_capacity(choices.len());
        for row in &choices {
            let days = orders::main_days(catalog, row, dates)?;
            let days = days.iter().map(|day| (*day - dates.main()).num_days());
            // The main part has at most as many days as the settings.
            working.push(
                days.filter_map(|day| u32::try_from(day).ok())
                    .collect::<Vec<_>>(),
            );
        }
        let all: usize = choices.iter().map(|row| row.choice.items().len()).sum();
        let mut sold = Vec::with_capacity(all);
        for (at, row) in choices.iter().enumerate() {
            let chosen = row.choice.items();
            let count = chosen.len();
            let top = top_items(count, &settings.quantity);
            for (index, item) in chosen.iter().enumerate() {
                let item_row = &catalog.sites[row.site].items[*item];
                let lines = u64::from(settings.orders) * row.lines as u64;
                sold.push(Candidate {
                    site: at,
                    item: *item,
                    is_top: index < top.count,
                    share: top.share(index, count, all),
                    lines: (lines, count as u64),
                    rate: in_range(item_row.rate)?,
                    number: &item_row.number,
                    node: node(catalog, row.site, item_row),
                });
            }
        }
        let (curve, units) = match &settings.quantity {
            Quantity::Range { min, max } => {
                let middle = u128::from(*min) + u128::from(*max);
                for row in &sold {
                    row.check_quantity(u128::from(*max) * UNIT)?;
                }
                let units = sold.iter().map(|row| {
                    let (lines, count) = row.lines;
                    u128::from(lines) * middle * UNIT / (2 * u128::from(count))
                });
                (Curve::level(), units.collect())
            }
            Quantity::Load(load) => {
                let Some(factory) = factory else {
                    unreachable!("a demand from a load must have the factory");
                };
                let days = settings.sales_days;
                let curve = match &load.peak {
                    Some(peak) => {
                        let mut sites = vec![0; positions(days)];
                        for day in working.iter().flatten() {
                            sites[positions(*day)] += 1;
                        }
                        Curve::new(peak, &sites)?
                    }
                    None => Curve::level(),
                };
                let orders = choices.iter().zip(working).map(|(row, days)| {
                    let site = &catalog.sites[row.site];
                    let items = row.choice.items().iter();
                    let items = items.map(|item| node(catalog, row.site, &site.items[*item]));
                    SiteOrders {
                        orders: settings.orders,
                        lines: row.lines,
                        items: items.map(|node| factory.paths.position(&node)).collect(),
                        days,
                    }
                });
                let orders: Vec<_> = orders.collect();
                (
                    curve,
                    Search::new(factory, load, days, &orders, &sold).run()?,
                )
            }
        };
        let mut profile = Self {
            sites: choices
                .iter()
                .map(|row| SiteDemand {
                    site: row.site,
                    items: Vec::new(),
                })
                .collect(),
            curve,
            needs: BTreeMap::new(),
            days: settings.sales_days,
            selling_days,
            sold_in_parts: BTreeSet::new(),
        };
        let units: Vec<u128> = units;
        for (row, units) in sold.into_iter().zip(units) {
            if !row.rate.is_integer() {
                profile.sold_in_parts.insert(row.node.item_id.clone());
            }
            profile.sites[row.site].items.push(SoldItem {
                item: row.item,
                units,
                is_top: row.is_top,
            });
            let need = profile.needs.entry(row.node).or_default();
            need.common = in_range(quantity(units)?.checked_mul(row.rate))?;
        }
        Ok(profile)
    }

    /// Measures the average demand of sales that already exist.
    ///
    /// Give the open sales with a need date in the simulated days. The average covers the
    /// days from the first to the last of these dates, and the curve is level.
    ///
    /// # Errors
    ///
    /// Returns [DemandFault::OutOfRange] for a sum that is too large.
    pub fn from_sales(sales: &[GivenSale]) -> Result<Self, DemandFault> {
        let mut needs = BTreeMap::<_, Need>::new();
        let mut sold_in_parts = BTreeSet::new();
        for sale in sales {
            let need = needs.entry(sale.node.clone()).or_default();
            let (common, other) = if sale.is_common {
                (sale.quantity, Decimal::ZERO)
            } else {
                (Decimal::ZERO, sale.quantity)
            };
            need.add(common, other).map_err(load::too_large)?;
            need.other_pool |= !sale.is_common;
            if !sale.quantity.is_integer() {
                sold_in_parts.insert(sale.node.item_id.clone());
            }
        }
        let first = sales.iter().map(|sale| sale.date).min();
        let last = sales.iter().map(|sale| sale.date).max();
        let days = first
            .zip(last)
            .map(|(first, last)| (last - first).num_days() + 1);
        let days = u32::try_from(days.unwrap_or(1)).map_err(|_| DemandFault::OutOfRange)?;
        Ok(Self {
            sites: Vec::new(),
            curve: Curve::level(),
            needs,
            days,
            selling_days: days,
            sold_in_parts,
        })
    }

    /// Returns the curve of the demand.
    #[must_use]
    pub fn curve(&self) -> &Curve {
        &self.curve
    }

    /// Returns the sites with generated orders and their items.
    #[must_use]
    pub fn sites(&self) -> &[SiteDemand] {
        &self.sites
    }

    /// Returns the need of each item of the factory in the days of the profile.
    pub(super) fn all_needs(&self, factory: &Factory) -> Result<Vec<Need>, DemandFault> {
        let paths = &factory.paths;
        let mut needs = vec![Need::default(); paths.nodes().len()];
        for (node, need) in &self.needs {
            if let Some(position) = paths.position(node) {
                needs[position] = need.clone();
            }
        }
        paths.pass_on(&mut needs).map_err(load::too_large)?;
        Ok(needs)
    }
}

fn in_range(value: Option<Decimal>) -> Result<Decimal, DemandFault> {
    value.ok_or(DemandFault::OutOfRange)
}

/// The items of a site that sell more than the others.
struct TopItems {
    count: usize,
    percent: u32,
}

/// Returns the first fifth of the items, rounded half up and at least one.
///
/// The rule is off if the fifth has at least its share of the items already.
fn top_items(items: usize, quantity: &Quantity) -> TopItems {
    let count = ((items + TOP_ITEMS / 2) / TOP_ITEMS).max(1);
    match quantity {
        Quantity::Load(load) if load.top_items_percent as usize * items > 100 * count => TopItems {
            count,
            percent: load.top_items_percent,
        },
        Quantity::Load(_) | Quantity::Range { .. } => TopItems {
            count: 0,
            percent: 0,
        },
    }
}

impl TopItems {
    /// Returns the share of an item in the demand of all sites as a fraction.
    ///
    /// A site has the share of its items in all items.
    fn share(&self, index: usize, items: usize, all: usize) -> (u128, u128) {
        let (percent, group) = if self.count == 0 {
            (100, items)
        } else if index < self.count {
            (self.percent, self.count)
        } else {
            (100 - self.percent, items - self.count)
        };
        let share = items as u128 * u128::from(percent);
        (share, 100 * all as u128 * group as u128)
    }
}

/// A chosen item before the size of the demand is known.
struct Candidate<'a> {
    /// Position in the sites with orders.
    site: usize,
    item: usize,
    is_top: bool,
    /// Share of the total demand as a fraction.
    share: (u128, u128),
    /// Expected lines of the main part as a fraction.
    lines: (u64, u64),
    rate: Decimal,
    number: &'a str,
    node: NodeKey,
}

impl Candidate<'_> {
    /// Refuses a quantity in millionths that a column cannot hold in one of the units.
    fn check_quantity(&self, units: u128) -> Result<(), DemandFault> {
        let most = Decimal::from(MAX_QUANTITY);
        let base = quantity(units).ok().and_then(|n| n.checked_mul(self.rate));
        if units > u128::from(MAX_QUANTITY) * UNIT || base.is_none_or(|n| n > most) {
            return Err(DemandFault::LargeQuantity {
                item: self.number.to_owned(),
            });
        }
        Ok(())
    }
}

/// What a total demand does with the factory.
enum Fit {
    /// Every work center is at most at the target.
    Fits,
    /// A work center is above the target.
    Above { center: usize, percent: Decimal },
    /// A quantity of this item reaches its limit.
    Limit { item: String },
}

/// Finds the largest demand that a load allows.
struct Search<'a> {
    factory: &'a Factory,
    target: Decimal,
    days: u32,
    /// Largest quantity of a line in percent of percent of the units of its item.
    largest_line: u128,
    sold: Vec<(&'a Candidate<'a>, Option<usize>)>,
    /// Average periods with a need of each item.
    periods: Vec<Decimal>,
}

impl<'a> Search<'a> {
    fn new(
        factory: &'a Factory,
        load: &LoadSettings,
        days: u32,
        orders: &[SiteOrders],
        sold: &'a [Candidate<'a>],
    ) -> Self {
        let rows = sold.iter();
        let rows = rows.map(|row| (row, factory.paths.position(&row.node)));
        let peak = load.peak.map_or(100, |peak| peak.percent);
        Self {
            factory,
            target: load.load_percent.into(),
            days,
            largest_line: u128::from(100 + load.variation_percent) * u128::from(peak),
            periods: load::average_periods(factory, orders),
            sold: rows.collect(),
        }
    }

    /// Returns the units of each item for a total demand in thousandths of a unit.
    ///
    /// Each expected line has at least one unit.
    fn units(&self, total: u128) -> Vec<u128> {
        let rows = self.sold.iter();
        rows.map(|(row, _)| {
            let (share, all) = row.share;
            let units = (total * STEP * share + all / 2) / all;
            let (lines, items) = row.lines;
            units.max((u128::from(lines) * UNIT).div_ceil(items.into()))
        })
        .collect()
    }

    fn hours(&self, units: &[u128]) -> Result<Vec<load::Hours>, HoursFault> {
        let mut needs = vec![Need::default(); self.factory.goods.len()];
        for ((row, position), units) in self.sold.iter().zip(units) {
            if let Some(position) = position {
                let units = quantity(*units)?.checked_mul(row.rate);
                needs[*position].common = units.ok_or(HoursFault::OutOfRange)?;
            }
        }
        let paths = &self.factory.paths;
        paths.pass_on(&mut needs).map_err(load::too_large)?;
        load::hours(self.factory, &needs, &self.periods)
    }

    fn fit(&self, total: u128) -> Result<Fit, DemandFault> {
        let units = self.units(total);
        for ((row, _), units) in self.sold.iter().zip(&units) {
            // A line has at most all units of its item, times the variation and the top, and
            // one unit from the rounding of other lines.
            let line = (units * self.largest_line).div_ceil(10_000) + UNIT;
            if row.check_quantity(line).is_err() {
                let item = row.number.to_owned();
                return Ok(Fit::Limit { item });
            }
        }
        let hours = match self.hours(&units) {
            Ok(hours) => hours,
            Err(HoursFault::TooManyLots(position)) => {
                let item = self.factory.goods[position].item.clone();
                return Ok(Fit::Limit { item });
            }
            Err(HoursFault::OutOfRange) => {
                let largest = self
                    .sold
                    .iter()
                    .zip(&units)
                    .max_by_key(|(_, units)| **units);
                let item = largest.map(|((row, _), _)| row.number.to_owned());
                let item = item.unwrap_or_default();
                return Ok(Fit::Limit { item });
            }
        };
        Ok(match load::busiest(self.factory, &hours, self.days)? {
            Some((center, percent)) if percent > self.target => Fit::Above { center, percent },
            _ => Fit::Fits,
        })
    }

    /// Returns the load of the busiest work center, rounded down to one decimal place.
    fn possible(&self, total: u128) -> Decimal {
        let hours = self.hours(&self.units(total)).ok();
        let busiest = hours.and_then(|hours| load::busiest(self.factory, &hours, self.days).ok());
        let percent = busiest
            .flatten()
            .map_or(Decimal::ZERO, |(_, percent)| percent);
        percent.round_dp_with_strategy(1, RoundingStrategy::ToZero)
    }

    fn uses_open_hours(&self) -> Result<bool, DemandFault> {
        let one = self.units(0);
        match self.hours(&one) {
            Ok(hours) => Ok(load::busiest(self.factory, &hours, self.days)?.is_some()),
            // The search finds the item.
            Err(_) => Ok(true),
        }
    }

    /// Returns the units of each item for the largest total at which every load fits.
    fn run(&self) -> Result<Vec<u128>, DemandFault> {
        if !self.uses_open_hours()? {
            return Err(DemandFault::NoOpenHours);
        }
        match self.fit(0)? {
            Fit::Fits => {}
            Fit::Above { center, percent } => {
                let center = &self.factory.centers[center];
                return Err(DemandFault::LoadTooLow {
                    work_center: center.number.clone(),
                    site: center.site.clone(),
                    percent: percent.round_dp_with_strategy(1, RoundingStrategy::AwayFromZero),
                });
            }
            Fit::Limit { item } => {
                return Err(DemandFault::LoadTooHigh {
                    item,
                    percent: Decimal::ZERO,
                });
            }
        }
        // More units never give fewer hours, so one point divides all totals.
        let (mut fits, mut above) = (0, UNIT / STEP);
        let mut stop = loop {
            match self.fit(above)? {
                Fit::Fits => (fits, above) = (above, above * 2),
                stop => break stop,
            }
        };
        while above - fits > 1 {
            let middle = fits + (above - fits) / 2;
            match self.fit(middle)? {
                Fit::Fits => fits = middle,
                other => (above, stop) = (middle, other),
            }
        }
        match stop {
            Fit::Limit { item } => Err(DemandFault::LoadTooHigh {
                item,
                percent: self.possible(fits),
            }),
            Fit::Fits | Fit::Above { .. } => Ok(self.units(fits)),
        }
    }
}
