//! Where the orders and the stock at the start of a run come from.

use serde::{Deserialize, Serialize};

use super::{CombineDays, Faults, RunSettings};
use crate::registry::{self, Mode, Place};

/// Days from the begin of the rise to the end of the fall of a peak that names none.
pub const DEFAULT_PEAK_DAYS: u32 = 42;
/// Quantity limits of a request that names only the other one.
pub const DEFAULT_QUANTITY: (u64, u64) = (1, 10);

/// Where all orders of a run come from: sales, purchases, transfers and work orders.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrdersFrom {
    /// The database.
    #[default]
    Live,
    /// The generator. The orders exist only in the run.
    Generated,
    /// An uploaded data set.
    DataSet,
}

/// Where the units on hand at the start come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StockFrom {
    /// The database.
    Live,
    /// The generator. The stock exists only in the run.
    Generated,
    /// An uploaded data set.
    DataSet,
    /// Nowhere. The factory starts empty.
    None,
}

impl OrdersFrom {
    /// Returns the name in JSON.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Generated => "generated",
            Self::DataSet => "data_set",
        }
    }
}

impl StockFrom {
    /// Returns the name in JSON.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Generated => "generated",
            Self::DataSet => "data_set",
            Self::None => "none",
        }
    }
}

/// One choice for the generated orders, the generated stock and the warm-up.
///
/// It fills each value that a request leaves out. The run stores all values, so a later
/// change of a preset does not change a copy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartPreset {
    /// A level demand with enough stock.
    #[default]
    Steady,
    /// One top of the demand with enough stock.
    Seasonal,
    /// Small quantities between two limits.
    Demo,
}

impl StartPreset {
    /// Whether a policy without an own value plans with capacity in a run with a preset.
    pub const PLAN_CAPACITY: bool = true;
    /// Days of combined needs of a policy without an own value in a run with a preset.
    pub const COMBINE_DAYS: CombineDays = CombineDays::Days(7);

    /// All presets in the order of the settings list.
    pub const ALL: [Self; 3] = [Self::Steady, Self::Seasonal, Self::Demo];

    /// Returns the name in JSON.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Steady => "steady",
            Self::Seasonal => "seasonal",
            Self::Demo => "demo",
        }
    }

    /// Returns the name for a user.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Steady => "Steady demand, enough stock",
            Self::Seasonal => "Seasonal peak, enough stock",
            Self::Demo => "Fixed small quantities",
        }
    }

    /// Returns what the preset does.
    #[must_use]
    pub const fn help(self) -> &'static str {
        match self {
            Self::Steady => {
                "The demand loads the busiest work center with 80 percent. Each item starts with stock for its lead time and for 2 to 10 more days of its average need. Items with a very small need can start without a unit. The policies plan with capacity and combine the needs of 7 days, unless they have own values. At a high load, this gives a better result."
            }
            Self::Seasonal => {
                "The demand loads the busiest work center with 70 percent on average and has one peak of 160 percent. The stock is the same as with a steady demand. The policies plan with capacity and combine the needs of 7 days, unless they have own values. At a high load, this gives a better result."
            }
            Self::Demo => {
                "50 orders for 5 items with 1 to 10 units each. The load of the factory can have any value."
            }
        }
    }
}

/// Settings of the generated sales orders.
///
/// The quantities have two forms. Either `load_percent` with the values of the shape is
/// present, or `min_qty` and `max_qty` are. The other form is absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedOrders {
    /// Number of the only site with orders. Absent means all sites.
    pub site: Option<String>,
    /// Orders for each site in `sales_days`.
    pub orders: u32,
    /// Lines of each order.
    pub lines_per_order: u32,
    /// Most items that each site sells. A site with fewer items or fewer sales lines sells fewer.
    pub items: u32,
    /// Fewest levels of the BOM of a sold item.
    pub min_levels: u32,
    /// Largest average load of a work center in percent of its normal open hours.
    pub load_percent: Option<u32>,
    /// Demand on the top day in percent of the average. 100 is level.
    pub peak_percent: Option<u32>,
    /// Day of the top, counted from the first counted day or from a later first sale.
    pub peak_day: Option<u32>,
    /// Days from the begin of the rise to the end of the fall.
    pub peak_length_days: Option<u32>,
    /// Most difference of a line from the normal quantity of its item in percent.
    pub quantity_variation_percent: Option<u32>,
    /// Share of the largest fifth of the items in the volume. 20 is equal.
    pub top_items_percent: Option<u32>,
    /// Smallest quantity of a line in sales units.
    pub min_qty: Option<u64>,
    /// Largest quantity of a line in sales units.
    pub max_qty: Option<u64>,
    /// Days from the start to the first sale. Only the start of a run knows the default.
    pub min_days: Option<u32>,
    /// Days over which the orders are spread.
    pub sales_days: u32,
    /// Start value of the random numbers of the orders.
    pub seed: u64,
}

impl GeneratedOrders {
    /// Returns the orders of a preset, spread over these days.
    #[must_use]
    pub fn new(preset: StartPreset, sales_days: u32) -> Self {
        let orders = Self {
            site: None,
            orders: 500,
            lines_per_order: 1,
            items: 500,
            min_levels: 1,
            load_percent: Some(80),
            peak_percent: Some(100),
            peak_day: None,
            peak_length_days: None,
            quantity_variation_percent: Some(20),
            top_items_percent: Some(60),
            min_qty: None,
            max_qty: None,
            min_days: None,
            sales_days,
            seed: 1,
        };
        match preset {
            StartPreset::Steady => orders,
            // The orders count for each site. More of them load a site that works for the
            // others with more than the target, also with one unit for each line.
            StartPreset::Seasonal => Self {
                orders: 250,
                items: 250,
                load_percent: Some(70),
                peak_percent: Some(160),
                peak_day: Some(sales_days / 2),
                peak_length_days: Some(DEFAULT_PEAK_DAYS),
                ..orders
            },
            StartPreset::Demo => Self {
                orders: 50,
                items: 5,
                load_percent: None,
                peak_percent: None,
                quantity_variation_percent: None,
                top_items_percent: None,
                min_qty: Some(DEFAULT_QUANTITY.0),
                max_qty: Some(DEFAULT_QUANTITY.1),
                ..orders
            },
        }
    }

    /// Returns whether the demand has a top.
    #[must_use]
    pub fn has_peak(&self) -> bool {
        self.peak_percent.is_some_and(|percent| percent > 100)
    }

    // The registry has the limits of each number.
    fn numbers(&self) -> [(&'static str, Option<u64>); 14] {
        [
            ("orders", Some(self.orders.into())),
            ("lines_per_order", Some(self.lines_per_order.into())),
            ("items", Some(self.items.into())),
            ("min_levels", Some(self.min_levels.into())),
            ("load_percent", self.load_percent.map(Into::into)),
            ("peak_percent", self.peak_percent.map(Into::into)),
            ("peak_length_days", self.peak_length_days.map(Into::into)),
            (
                "quantity_variation_percent",
                self.quantity_variation_percent.map(Into::into),
            ),
            ("top_items_percent", self.top_items_percent.map(Into::into)),
            ("min_qty", self.min_qty),
            ("max_qty", self.max_qty),
            ("min_days", self.min_days.map(Into::into)),
            ("sales_days", Some(self.sales_days.into())),
            ("seed", Some(self.seed)),
        ]
    }

    fn validate(&self, faults: &mut Faults) {
        let path = |name: &str| format!("{}.{name}", Place::GeneratedOrders.key());
        check_numbers(Place::GeneratedOrders, &self.numbers(), faults);
        faults.check(
            self.lines_per_order <= self.items,
            path("lines_per_order"),
            format!("must be at most items ({})", self.items),
        );
        let range = self.min_qty.is_some() || self.max_qty.is_some();
        if self.load_percent.is_some() {
            let message = "is not possible together with min_qty or max_qty";
            faults.check(!range, path("load_percent"), message);
        } else {
            for (name, value) in [("min_qty", self.min_qty), ("max_qty", self.max_qty)] {
                let message = "is required without load_percent";
                faults.check(value.is_some(), path(name), message);
            }
            for (name, value) in [
                ("peak_percent", self.peak_percent),
                (
                    "quantity_variation_percent",
                    self.quantity_variation_percent,
                ),
                ("top_items_percent", self.top_items_percent),
            ] {
                let message = "is possible only with load_percent";
                faults.check(value.is_none(), path(name), message);
            }
        }
        if let (Some(min), Some(max)) = (self.min_qty, self.max_qty) {
            let message = format!("must be at most max_qty ({max})");
            faults.check(min <= max, path("min_qty"), message);
        }
        for (name, value) in [
            ("peak_day", self.peak_day),
            ("peak_length_days", self.peak_length_days),
        ] {
            if self.has_peak() {
                let message = "is required with peak_percent above 100";
                faults.check(value.is_some(), path(name), message);
            } else {
                let message = "is possible only with peak_percent above 100";
                faults.check(value.is_none(), path(name), message);
            }
        }
        if let Some(day) = self.peak_day.filter(|_| self.has_peak()) {
            let last = self.sales_days.saturating_sub(1);
            faults.check(
                day <= last,
                path("peak_day"),
                format!(
                    "must be at most {last}, because the top must be within sales_days ({})",
                    self.sales_days
                ),
            );
        }
    }
}

/// Settings of the generated opening stock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedStock {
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
    /// Chance of each item to start without stock in percent.
    pub empty_items_percent: u32,
    /// Start value of the random numbers of the stock.
    pub seed: u64,
}

/// Every preset has this stock.
impl Default for GeneratedStock {
    fn default() -> Self {
        Self {
            cover_lead_time: true,
            min_cover_days: 2,
            max_cover_days: 10,
            min_stock_percent: 100,
            max_stock_percent: 100,
            empty_items_percent: 0,
            seed: 1,
        }
    }
}

impl GeneratedStock {
    /// Returns whether items can start with less than the calculated stock.
    #[must_use]
    pub fn is_low(&self) -> bool {
        self.max_stock_percent < 100 || self.empty_items_percent > 0
    }

    fn validate(&self, faults: &mut Faults) {
        let path = |name: &str| format!("{}.{name}", Place::GeneratedStock.key());
        let numbers = [
            ("min_cover_days", self.min_cover_days),
            ("max_cover_days", self.max_cover_days),
            ("min_stock_percent", self.min_stock_percent),
            ("max_stock_percent", self.max_stock_percent),
            ("empty_items_percent", self.empty_items_percent),
        ];
        let mut numbers: Vec<_> = numbers
            .into_iter()
            .map(|(name, number)| (name, Some(u64::from(number))))
            .collect();
        numbers.push(("seed", Some(self.seed)));
        check_numbers(Place::GeneratedStock, &numbers, faults);
        faults.check(
            self.min_cover_days <= self.max_cover_days,
            path("min_cover_days"),
            format!("must be at most max_cover_days ({})", self.max_cover_days),
        );
        faults.check(
            self.min_stock_percent <= self.max_stock_percent,
            path("min_stock_percent"),
            format!(
                "must be at most max_stock_percent ({})",
                self.max_stock_percent
            ),
        );
    }
}

fn check_numbers(place: Place, numbers: &[(&str, Option<u64>)], faults: &mut Faults) {
    for (name, number) in numbers {
        let setting = registry::setting(place, name);
        let fault = setting
            .zip(*number)
            .and_then(|(setting, number)| setting.number_fault(Mode::Set, number.into()));
        if let Some(message) = fault {
            faults.check(false, format!("{}.{name}", place.key()), message);
        }
    }
}

/// The data set that gives the orders or the stock of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataSetChoice {
    /// Identifier of the set.
    pub id: String,
}

/// One generator of start data with the object of its settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Generator {
    /// The place of its settings. Its key is the name of the object in JSON.
    pub place: Place,
    /// The name for a user.
    pub label: &'static str,
}

/// Every generator. A run without the object of a generator has no such data.
pub const GENERATORS: &[Generator] = &[
    Generator {
        place: Place::GeneratedOrders,
        label: "Generated orders",
    },
    Generator {
        place: Place::GeneratedStock,
        label: "Generated stock",
    },
];

impl RunSettings {
    /// Returns where the opening stock comes from.
    ///
    /// Live orders have live stock if the settings do not name it, and all others have
    /// generated stock. The start of a run with the orders of a data set also takes the stock
    /// of this set if it has some.
    #[must_use]
    pub fn effective_stock_from(&self) -> StockFrom {
        self.stock_from.unwrap_or(match self.orders_from {
            OrdersFrom::Live => StockFrom::Live,
            OrdersFrom::Generated | OrdersFrom::DataSet => StockFrom::Generated,
        })
    }

    /// Checks the choices of the orders and the stock with their objects.
    pub(super) fn validate_start(&self, faults: &mut Faults) {
        let orders = self.orders_from == OrdersFrom::Generated;
        let stock = self.effective_stock_from() == StockFrom::Generated;
        // Only the start knows whether the set has stock.
        let open = self.orders_from == OrdersFrom::DataSet && self.stock_from.is_none();
        for (name, chosen, present) in [
            (
                "orders_data_set",
                self.orders_from == OrdersFrom::DataSet,
                self.orders_data_set.is_some(),
            ),
            (
                "stock_data_set",
                self.stock_from == Some(StockFrom::DataSet),
                self.stock_data_set.is_some(),
            ),
        ] {
            let choice = name.replace("data_set", "from");
            let message = if chosen {
                format!("is required with {choice} data_set")
            } else {
                format!("is possible only with {choice} data_set")
            };
            faults.check(chosen == present, name, message);
        }
        if !orders {
            let message = "is possible only with orders_from generated";
            faults.check(self.start_preset.is_none(), "start_preset", message);
        }
        for (generator, chosen, present, choice) in [
            (
                Place::GeneratedOrders,
                orders,
                self.generated_orders.is_some(),
                "orders_from",
            ),
            (
                Place::GeneratedStock,
                stock,
                self.generated_stock.is_some(),
                "stock_from",
            ),
        ] {
            let message = if chosen {
                format!("is required with {choice} generated")
            } else {
                format!("is possible only with {choice} generated")
            };
            let is_open = open && generator == Place::GeneratedStock;
            faults.check(chosen == present || is_open, generator.key(), message);
        }
        if let Some(settings) = &self.generated_orders {
            settings.validate(faults);
        }
        if let Some(settings) = &self.generated_stock {
            settings.validate(faults);
        }
        for (index, policy) in self.policies.iter().enumerate().filter(|_| orders) {
            faults.check(
                policy.forecast_scenario == super::default_scenario(),
                format!("policies[{index}].forecast_scenario"),
                "must be baseline, because the orders are generated",
            );
        }
    }
}
