//! Generated start data: sales orders and opening stock that exist only in one run.
//!
//! Each kind of data has its own module. [catalog] is the only module that reads the
//! database. All others are pure: the same input gives the same rows, and the order of the
//! input rows does not matter.
//!
//! The [demand profile](profile::DemandProfile) decides what the factory sells on average.
//! [orders] and [stock] read the profile and never the rows of each other. So a new
//! generator changes none of them.

pub mod catalog;
mod draw;
pub mod factory;
pub mod load;
pub mod orders;
pub mod profile;
pub mod stock;

use rust_decimal::Decimal;

/// Most sales lines of one run, over all sites.
pub const MAX_LINES: u64 = 100_000;
/// Largest quantity of a line and of a row of stock. Both columns are numeric(18,6).
pub const MAX_QUANTITY: u64 = 999_999_999_999;

/// Settings of the generated orders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderSettings {
    /// Orders for each site in `sales_days`.
    pub orders: u32,
    /// Lines of each order. A site with fewer items has fewer lines.
    pub lines_per_order: u32,
    /// Most items that each site sells. A site with fewer items or fewer sales lines sells fewer.
    pub items: u32,
    /// Fewest levels of the BOM of a sold item.
    pub min_levels: u32,
    /// Calendar days over which the orders are spread, at least 1.
    pub sales_days: u32,
    /// How large the lines are.
    pub quantity: Quantity,
    /// Start value of the random numbers of the orders.
    pub seed: u64,
}

impl OrderSettings {
    /// Returns the most items that a site can sell. Each sold item needs a line.
    #[must_use]
    pub fn most_items(&self) -> u32 {
        let lines = self.orders.saturating_mul(self.lines_per_order);
        self.items.min(lines)
    }
}

/// How large the lines of generated orders are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Quantity {
    /// Any whole number between two limits.
    Range {
        /// Smallest quantity in sales units, at least 1.
        min: u64,
        /// Largest quantity in sales units.
        max: u64,
    },
    /// As large as the busiest work center allows.
    Load(LoadSettings),
}

/// The size and the shape of a demand that comes from a load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadSettings {
    /// Largest average load of a work center in percent of its normal open hours.
    pub load_percent: u32,
    /// The top of the demand, or none for a level demand.
    pub peak: Option<Peak>,
    /// Most difference of a line from the normal quantity of its item, 0 to 100 percent.
    pub variation_percent: u32,
    /// Share of the first fifth of the items in the volume of a site. 20 is equal.
    pub top_items_percent: u32,
}

/// One smooth top of the demand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peak {
    /// Demand on the top day in percent of the average, at least 100.
    pub percent: u32,
    /// Day of the top, counted from the first day of the main part.
    pub day: u32,
    /// Days from the begin of the rise to the end of the fall.
    pub length_days: u32,
}

/// Settings of the generated opening stock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StockSettings {
    /// Whether the stock covers the lead time of each item.
    pub cover_lead_time: bool,
    /// Fewest more days of demand.
    pub min_cover_days: u32,
    /// Most more days of demand.
    pub max_cover_days: u32,
    /// Smallest share of the calculated stock in percent.
    pub min_stock_percent: u32,
    /// Largest share of the calculated stock in percent.
    pub max_stock_percent: u32,
    /// Chance of each item to have no stock, in percent.
    pub empty_items_percent: u32,
    /// Start value of the random numbers of the stock.
    pub seed: u64,
}

/// A reason why the catalog cannot give the requested data.
///
/// Each caller writes its own sentence, because the settings have other names there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DemandFault {
    /// A site has fewer items for a sale than requested.
    TooFewItems {
        /// Items that qualify.
        available: usize,
        /// The requested number of BOM levels.
        min_levels: u64,
    },
    /// No site has an item for a sale.
    NoItem,
    /// Every item for a sale has fewer BOM levels than requested.
    TooFewLevels {
        /// Levels of the deepest BOM.
        deepest: u64,
    },
    /// There is no active customer.
    NoCustomer,
    /// An item has no working day for its orders.
    NoWorkingDay {
        /// Number of the item.
        item: String,
        /// Number of the site.
        site: String,
    },
    /// A date is past year 9999.
    LateDate {
        /// The setting that moves the date.
        field: &'static str,
    },
    /// The run has more sales lines than [MAX_LINES].
    TooManyLines {
        /// Lines of all sites, with the earlier and later orders.
        lines: u64,
        /// Sites with orders.
        sites: usize,
    },
    /// The top of the demand is too high for its length and the days.
    PeakTooHigh {
        /// The highest possible percent.
        most: u32,
    },
    /// The smallest demand already loads a work center with more than the target.
    LoadTooLow {
        /// Number of the work center.
        work_center: String,
        /// Number of its site.
        site: String,
        /// Load with one unit for each line, rounded up to one decimal place.
        percent: Decimal,
    },
    /// The quantity of an item reaches its limit below the target.
    LoadTooHigh {
        /// Number of the item.
        item: String,
        /// The highest possible load, rounded down to one decimal place.
        percent: Decimal,
    },
    /// The chosen items use no work center with open hours.
    NoOpenHours,
    /// A quantity of an item is too large.
    LargeQuantity {
        /// Number of the item.
        item: String,
    },
    /// The calendars give no date for an order of an item.
    NoLeadTime {
        /// Number of the item.
        item: String,
    },
    /// A calculated quantity is outside the numbers of MRP.
    OutOfRange,
}
