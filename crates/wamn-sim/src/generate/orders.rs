//! Draws the items, the dates, the customers and the quantities of generated sales orders.
//!
//! `Cargo.lock` fixes the version of `rand` and therefore the output of [StdRng]. Do not
//! change the order of the draws, because a copy of a run must give the same orders.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use chrono::{Datelike, Days, NaiveDate, TimeDelta};
use mrp_core::NodeKey;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{RngExt, SeedableRng};
use rust_decimal::Decimal;

use super::catalog::{Catalog, SaleItem};
use super::draw::{draw, whole};
use super::profile::{DemandProfile, SiteDemand};
use super::{DemandFault, MAX_LINES, OrderSettings, Quantity};

/// Distance between the seeds of two parts of a run.
const PART_SEED: u64 = 1_000_000;
/// The limits of the drawn quantity that a demand from a load does not use. They are fixed,
/// so another load changes no date, no customer and no item.
const UNUSED_QUANTITY: (u64, u64) = (1, 10);
/// Longest time from the start of a run to a generated order, in days.
const MAX_DAYS: u64 = 4_382;
/// Name of this generator in the keys of its random values.
const NAME: &str = "orders";

/// Moves a date, or names the setting that takes it past year 9999.
///
/// # Errors
///
/// Returns [DemandFault::LateDate].
pub fn add_days(
    start: NaiveDate,
    days: u64,
    field: &'static str,
) -> Result<NaiveDate, DemandFault> {
    start
        .checked_add_days(Days::new(days))
        .filter(|date| date.year() <= 9999)
        .ok_or(DemandFault::LateDate { field })
}

/// The chosen items of one site and the random numbers that follow.
#[derive(Debug)]
pub struct Choice {
    items: Vec<usize>,
    rng: StdRng,
}

/// Chooses the items that one site sells.
///
/// Items that no BOM of the site uses come first. The others fill the rest.
///
/// # Errors
///
/// Returns [DemandFault::TooFewItems] if fewer items have enough levels.
pub fn choose(
    items: &[SaleItem],
    min_levels: u64,
    count: usize,
    seed: u64,
) -> Result<Choice, DemandFault> {
    let positions = (0..items.len()).filter(|&at| items[at].levels >= min_levels);
    let (mut components, mut chosen): (Vec<_>, Vec<_>) =
        positions.partition(|&at| items[at].is_part);
    let available = chosen.len() + components.len();
    if count > available {
        return Err(DemandFault::TooFewItems {
            available,
            min_levels,
        });
    }
    let mut rng = StdRng::seed_from_u64(seed);
    chosen.shuffle(&mut rng);
    components.shuffle(&mut rng);
    chosen.extend(components);
    chosen.truncate(count);
    chosen.shuffle(&mut rng);
    Ok(Choice { items: chosen, rng })
}

impl Choice {
    /// Returns the positions of the chosen items in the list that [choose] got.
    #[must_use]
    pub fn items(&self) -> &[usize] {
        &self.items
    }

    /// Goes on with the same random numbers and draws the orders.
    #[must_use]
    pub fn draw(self, shape: Shape) -> Draw {
        Draw::new(self.rng, shape)
    }
}

/// The numbers that decide about the orders of one draw.
#[derive(Debug, Clone)]
pub struct Shape {
    /// Working days of each chosen item. None is 0.
    pub spans: Vec<usize>,
    /// Number of days in the range of each draw.
    pub range: usize,
    /// Number of customers, at least 1.
    pub customers: usize,
    /// Number of orders.
    pub orders: usize,
    /// Lines of each order, at most the number of the chosen items.
    pub lines: usize,
    /// Smallest and largest quantity of a line.
    pub quantity: (u64, u64),
}

/// One order with positions in the lists of the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawnOrder {
    /// Number of the order, from 1.
    pub number: usize,
    /// Position of the customer.
    pub customer: usize,
    /// Lines in their order.
    pub lines: Vec<DrawnLine>,
}

/// One line of a [DrawnOrder].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawnLine {
    /// Position of the item in the chosen items.
    pub item: usize,
    /// Position of the working day in the span of the item.
    pub day: usize,
    /// Whole number of units.
    pub quantity: u64,
}

/// Draws one order after the other.
///
/// The first orders use each chosen item once. After that, each order takes a sample.
#[derive(Debug)]
pub struct Draw {
    rng: StdRng,
    shape: Shape,
    indices: Vec<usize>,
    offset: usize,
    order: usize,
}

impl Draw {
    fn new(rng: StdRng, shape: Shape) -> Self {
        // The last order in the first pass can wrap back to the first item.
        let indices = (0..shape.spans.len()).chain(0..shape.lines).collect();
        Self {
            rng,
            shape,
            indices,
            offset: 0,
            order: 0,
        }
    }
}

impl Iterator for Draw {
    type Item = DrawnOrder;

    fn next(&mut self) -> Option<DrawnOrder> {
        let Self { rng, shape, .. } = self;
        if self.order == shape.orders {
            return None;
        }
        self.order += 1;
        let count = shape.spans.len();
        let draw = rng.random_range(0..shape.range.max(1));
        let customer = rng.random_range(0..shape.customers);
        // Walk the shuffled items once for coverage. Then sample each order independently.
        let chosen = if self.offset < count {
            let start = self.offset;
            self.offset += shape.lines;
            &self.indices[start..self.offset]
        } else {
            let (sample, _) = self.indices[..count].partial_shuffle(rng, shape.lines);
            &*sample
        };
        let (low, high) = shape.quantity;
        let lines = chosen.iter().map(|&item| {
            let span = shape.spans[item];
            DrawnLine {
                item,
                // Rotate the draw so every day is reachable even in a longer list.
                day: if span == shape.range {
                    draw
                } else {
                    (draw + self.order - 1) % span
                },
                quantity: rng.random_range(low..=high),
            }
        });
        Some(DrawnOrder {
            number: self.order,
            customer,
            lines: lines.collect(),
        })
    }
}

/// The items that one site sells, with the random numbers of its main part.
pub(super) struct SiteChoice {
    /// Position of the site in the catalog.
    pub(super) site: usize,
    /// Lines of each order.
    pub(super) lines: usize,
    pub(super) choice: Choice,
    seed: u64,
}

/// Chooses the items of each site that can sell something.
///
/// The sites have the order of their numbers, and each one has its own seed. Else two sites
/// would sell on the same days.
pub(super) fn choices(
    catalog: &Catalog,
    settings: &OrderSettings,
) -> Result<Vec<SiteChoice>, DemandFault> {
    let levels = u64::from(settings.min_levels);
    let mut sites: Vec<_> = (0..catalog.sites.len()).collect();
    sites.sort_by_key(|&at| &catalog.sites[at].number);
    let mut choices = Vec::new();
    let mut seed = settings.seed;
    for site in sites {
        let items = &catalog.sites[site].items;
        let available = items.iter().filter(|item| item.levels >= levels).count();
        let count = available.min(positions(settings.most_items()));
        if count == 0 {
            continue;
        }
        choices.push(SiteChoice {
            site,
            lines: positions(settings.lines_per_order).min(count),
            choice: choose(items, levels, count, seed)?,
            seed,
        });
        seed = seed.wrapping_add(1);
    }
    if choices.is_empty() {
        let items = catalog.sites.iter().flat_map(|site| &site.items);
        return Err(match items.map(|item| item.levels).max() {
            Some(deepest) => DemandFault::TooFewLevels { deepest },
            None => DemandFault::NoItem,
        });
    }
    Ok(choices)
}

/// Returns the working days of a site in the main part, or a fault if there is none.
pub(super) fn main_days<'a>(
    catalog: &'a Catalog,
    row: &SiteChoice,
    dates: &SalesDates,
) -> Result<&'a [NaiveDate], DemandFault> {
    let site = &catalog.sites[row.site];
    let days = dates.days_of(0, &site.working_days);
    match row.choice.items().first() {
        Some(item) if days.is_empty() => Err(DemandFault::NoWorkingDay {
            item: site.items[*item].number.clone(),
            site: site.number.clone(),
        }),
        _ => Ok(days),
    }
}

/// Returns the items that each site sells.
///
/// # Errors
///
/// Returns the faults of the items.
pub fn sold_items(
    catalog: &Catalog,
    settings: &OrderSettings,
) -> Result<BTreeSet<NodeKey>, DemandFault> {
    let mut sold = BTreeSet::new();
    for row in choices(catalog, settings)? {
        let site = &catalog.sites[row.site];
        sold.extend(row.choice.items().iter().map(|item| NodeKey {
            item_id: site.items[*item].id.clone(),
            site_location_id: site.id.clone(),
        }));
    }
    Ok(sold)
}

pub(super) fn positions(count: u32) -> usize {
    usize::try_from(count).unwrap_or(usize::MAX)
}

/// The dates of the generated orders of a run.
///
/// The main part has the orders of the settings. The parts before and after it repeat the
/// draw with other seeds, so the plans of the last days still see later orders. An order of
/// one part never depends on another part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SalesDates {
    first: NaiveDate,
    main: NaiveDate,
    days: u32,
    last: NaiveDate,
}

impl SalesDates {
    /// Sets the dates of a run.
    ///
    /// The sales begin `min_days` after the `start`. The main part begins on the first
    /// counted day, or on the first sale if that is later. No order is due after `last`, the
    /// last date that a plan reads, or more than 4,382 days after the start.
    ///
    /// # Errors
    ///
    /// Returns [DemandFault::LateDate] for a date after year 9999.
    ///
    /// # Panics
    ///
    /// Panics if the main part has no day.
    pub fn new(
        start: NaiveDate,
        min_days: u32,
        first_counted: NaiveDate,
        sales_days: u32,
        last: NaiveDate,
    ) -> Result<Self, DemandFault> {
        assert!(sales_days > 0, "the main part must have a day");
        let first = add_days(start, min_days.into(), "min_days")?;
        let main = first.max(first_counted);
        add_days(main, u64::from(sales_days) - 1, "sales_days")?;
        let limit = add_days(start, MAX_DAYS, "sales_days").unwrap_or(NaiveDate::MAX);
        Ok(Self {
            first,
            main,
            days: sales_days,
            last: last.min(limit),
        })
    }

    /// Returns the first day of the main part.
    #[must_use]
    pub fn main(&self) -> NaiveDate {
        self.main
    }

    /// Returns the numbers of the parts, 0 for the main part and negative ones before it.
    fn parts(&self) -> RangeInclusive<i64> {
        let days = i64::from(self.days);
        let before = (self.main - self.first).num_days();
        let after = (self.last - self.main).num_days().max(0);
        -((before + days - 1) / days)..=after / days
    }

    fn part_start(&self, part: i64) -> NaiveDate {
        self.main + TimeDelta::days(part * i64::from(self.days))
    }

    /// Returns those of the sorted days that are in a part.
    fn days_of<'a>(&self, part: i64, days: &'a [NaiveDate]) -> &'a [NaiveDate] {
        let start = self.part_start(part);
        let end = self.part_start(part + 1);
        &days[days.partition_point(|day| *day < start)..days.partition_point(|day| *day < end)]
    }

    /// Returns the first day of the first part and the number of days of all parts.
    ///
    /// The working days of each site in the [Catalog] must cover this range.
    #[must_use]
    pub fn range(&self) -> (NaiveDate, u32) {
        let parts = self.parts();
        let count = (parts.end() - parts.start() + 1) * i64::from(self.days);
        let start = self.part_start(*parts.start());
        (start, u32::try_from(count).unwrap_or(u32::MAX))
    }
}

/// One line of a generated sales order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SalesLine {
    /// Position of the site in the [Catalog].
    pub site: usize,
    /// Number of the order.
    pub order: String,
    /// Number of the line in its order, from 1.
    pub line: u32,
    /// Position of the customer in the [Catalog].
    pub customer: usize,
    /// Position of the item in the items of its site.
    pub item: usize,
    /// Need date in the planning time zone.
    pub date: NaiveDate,
    /// Whole number of sales units.
    pub quantity: u64,
    /// The quantity in base units.
    pub base_quantity: Decimal,
}

/// Draws the sales orders of a run.
///
/// The orders have the numbers `SIM-{site}-{n}`. The main part begins with 1, later parts go
/// on, and earlier parts have an E before the number. So another end of the run changes no
/// number. An order outside the dates leaves a gap.
///
/// # Errors
///
/// Returns a fault for a catalog without a customer, for a main part without a working day,
/// for too many lines and for a quantity that is too large. The faults of the items are those
/// of the profile.
///
/// # Panics
///
/// Panics if the profile has other settings.
pub fn generate(
    catalog: &Catalog,
    profile: &DemandProfile,
    settings: &OrderSettings,
    dates: &SalesDates,
) -> Result<Vec<SalesLine>, DemandFault> {
    let choices = choices(catalog, settings)?;
    assert!(
        choices.len() == profile.sites.len(),
        "the profile must have the same settings as the orders"
    );
    if catalog.customers.is_empty() {
        return Err(DemandFault::NoCustomer);
    }
    let parts = dates.parts();
    // Count the lines first, because a wrong setting can ask for more than the memory has.
    let lines = choices.iter().map(|row| row.lines as u64);
    let lines = lines.sum::<u64>() * u64::from(settings.orders);
    let lines = lines.saturating_mul(parts.end().abs_diff(*parts.start()) + 1);
    if lines > MAX_LINES {
        return Err(DemandFault::TooManyLines {
            lines,
            sites: choices.len(),
        });
    }
    let mut found = Vec::new();
    for (row, demand) in choices.into_iter().zip(&profile.sites) {
        main_days(catalog, &row, dates)?;
        let site = SiteDraw {
            catalog,
            profile,
            settings,
            dates,
            demand,
            lines: row.lines,
        };
        // The main part goes on with the numbers of the choice, as the demo endpoint does.
        let mut main = Some(row.choice.rng);
        for part in parts.clone() {
            // Each other part has its own numbers, so it does not depend on the others.
            let distance = PART_SEED.wrapping_mul(part.unsigned_abs());
            let seed = if part < 0 {
                row.seed.wrapping_sub(distance)
            } else {
                row.seed.wrapping_add(distance)
            };
            let main = main.take_if(|_| part == 0);
            let rng = main.unwrap_or_else(|| StdRng::seed_from_u64(seed));
            site.draw(part, rng, &mut found)?;
        }
    }
    Ok(found)
}

/// Everything that the parts of one site share.
struct SiteDraw<'a> {
    catalog: &'a Catalog,
    profile: &'a DemandProfile,
    settings: &'a OrderSettings,
    dates: &'a SalesDates,
    demand: &'a SiteDemand,
    lines: usize,
}

impl SiteDraw<'_> {
    /// Draws the orders of one part and keeps those inside the dates.
    fn draw(&self, part: i64, rng: StdRng, found: &mut Vec<SalesLine>) -> Result<(), DemandFault> {
        let site = &self.catalog.sites[self.demand.site];
        let days = self.dates.days_of(part, &site.working_days);
        if days.is_empty() {
            // A closed time before or after the main part is a real closure.
            return Ok(());
        }
        let shape = Shape {
            spans: vec![days.len(); self.demand.items.len()],
            range: days.len(),
            customers: self.catalog.customers.len(),
            orders: positions(self.settings.orders),
            lines: self.lines,
            quantity: match self.settings.quantity {
                Quantity::Range { min, max } => (min, max),
                Quantity::Load(_) => UNUSED_QUANTITY,
            },
        };
        let orders: Vec<_> = Draw::new(rng, shape).collect();
        let mut sizes = Sizes::new(self, &orders);
        for order in &orders {
            let number = self.number(part, order.number);
            for (line, row) in (1..).zip(&order.lines) {
                let date = days[row.day];
                // Size each line, so the end of the run changes no quantity.
                let quantity = sizes.next(&number, line, row, date);
                if date < self.dates.first || date > self.dates.last {
                    continue;
                }
                let position = self.demand.items[row.item].item;
                let item = &site.items[position];
                let base = item.rate;
                let base = base.and_then(|rate| Decimal::from(quantity).checked_mul(rate));
                found.push(SalesLine {
                    site: self.demand.site,
                    order: number.clone(),
                    line,
                    customer: order.customer,
                    item: position,
                    date,
                    quantity,
                    base_quantity: base.ok_or_else(|| DemandFault::LargeQuantity {
                        item: item.number.clone(),
                    })?,
                });
            }
        }
        Ok(())
    }

    fn number(&self, part: i64, order: usize) -> String {
        let site = &self.catalog.sites[self.demand.site].number;
        let orders = u64::from(self.settings.orders);
        let order = order as u64;
        if part < 0 {
            let number = (part.unsigned_abs() - 1) * orders + order;
            format!("SIM-{site}-E{number}")
        } else {
            let number = part.unsigned_abs() * orders + order;
            format!("SIM-{site}-{number}")
        }
    }
}

/// One sales unit in the numbers of [Sizes]: millionths of a unit, percent of the variation and
/// millionths of a percent of the curve.
const WHOLE: i128 = 1_000_000 * 100 * 100_000_000;

/// The quantities of the lines of one part.
struct Sizes<'a> {
    site: &'a SiteDraw<'a>,
    /// Lines of each item in this part.
    lines: Vec<u32>,
    /// What the rounding of the last line left, in parts of [WHOLE]. The items that sell more
    /// and the others each have their own rest.
    rests: [i128; 2],
}

impl<'a> Sizes<'a> {
    fn new(site: &'a SiteDraw<'a>, orders: &[DrawnOrder]) -> Self {
        let mut lines = vec![0; site.demand.items.len()];
        for line in orders.iter().flat_map(|order| &order.lines) {
            lines[line.item] += 1;
        }
        Self {
            site,
            lines,
            rests: [0; 2],
        }
    }

    /// Returns the sales units of the next line of an item.
    ///
    /// All lines of an item share its units, and each line has at least one unit. The rest of
    /// the rounding goes to the next line of an item with the same share. If each item has one
    /// line, all items would else round in the same direction.
    fn next(&mut self, order: &str, line: u32, row: &DrawnLine, date: NaiveDate) -> u64 {
        let Quantity::Load(load) = &self.site.settings.quantity else {
            return row.quantity;
        };
        let site = &self.site.catalog.sites[self.site.demand.site].number;
        let mut random = draw(self.site.settings.seed, NAME, [site, order], line, 0);
        let spread = load.variation_percent;
        let variation = whole(&mut random, 100 - spread, 100 + spread);
        let day = (date - self.site.dates.main).num_days();
        let curve = self.site.profile.curve.at(day);
        let item = &self.site.demand.items[row.item];
        let Ok(units) = i128::try_from(item.units) else {
            unreachable!("the profile must keep the units of an item below the limit");
        };
        let lines = i128::from(self.lines[row.item]);
        let share = units * i128::from(variation) * i128::from(curve);
        let rest = &mut self.rests[usize::from(item.is_top)];
        let share = (share + lines / 2) / lines + *rest;
        let quantity = (share + WHOLE / 2).div_euclid(WHOLE).max(1);
        *rest = share - quantity * WHOLE;
        let Ok(quantity) = u64::try_from(quantity) else {
            unreachable!("the profile must keep each line below the limit");
        };
        quantity
    }
}
