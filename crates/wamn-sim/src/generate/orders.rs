//! Draws the items, the dates, the customers and the quantities of generated sales orders.
//!
//! `Cargo.lock` fixes the version of `rand` and therefore the output of [StdRng]. Do not
//! change the order of the draws, because a copy of a run must give the same orders.

use chrono::{Datelike, Days, NaiveDate};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{RngExt, SeedableRng};

use super::DemandFault;
use super::catalog::SaleItem;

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
