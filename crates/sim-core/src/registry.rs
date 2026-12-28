//! The list of all settings of a policy, of its items, of a condition and of the start.
//!
//! One list feeds the settings answer of the API, the rules for limits, modes,
//! groups and events, and the labels in names and messages. A path in a fault
//! keeps the key of a setting. Every other text uses its label.
//!
//! The list has no name of a policy or of a condition. The random events have
//! their own list, because an event has several values.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::settings::{
    DEFAULT_PEAK_DAYS, DEFAULT_PRIORITY_RULE, DEFAULT_RELEASE_DAYS, DEFAULT_SCHEDULE_DAYS,
    Distribution, EventKey, ItemGroup, OrdersFrom, StartPreset, StockFrom,
};

/// The part of the input that has a setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Place {
    /// A field of a policy.
    Policy,
    /// A field of `item_settings` in a policy.
    ItemSettings,
    /// A field of an entry of `conditions`.
    Conditions,
    /// An event of `event_variants`.
    EventVariants,
    /// A field of the run that decides about the start.
    Run,
    /// A field of `generated_orders`.
    GeneratedOrders,
    /// A field of `generated_stock`.
    GeneratedStock,
}

impl Place {
    /// All places in the order of the settings list.
    pub const ALL: [Self; 7] = [
        Self::Policy,
        Self::ItemSettings,
        Self::Conditions,
        Self::EventVariants,
        Self::Run,
        Self::GeneratedOrders,
        Self::GeneratedStock,
    ];

    /// Returns the name of the place in JSON.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Policy => "policy",
            Self::ItemSettings => "item_settings",
            Self::Conditions => "conditions",
            Self::EventVariants => "event_variants",
            Self::Run => "run",
            Self::GeneratedOrders => "generated_orders",
            Self::GeneratedStock => "generated_stock",
        }
    }
}

/// The type of the plain value, or of the value of `set`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueType {
    /// A whole JSON number.
    Whole,
    /// A decimal number as text.
    Decimal,
    /// True or false.
    Flag,
    /// One of the choices.
    Choice,
    /// Any text.
    Text,
}

/// What a number of a setting counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingUnit {
    /// Days.
    Days,
    /// Base units of each item.
    Units,
    /// Percent.
    Percent,
    /// Percent more or less than the planned time or the BOM quantity. 0 is no change.
    PercentChange,
    /// Hours.
    Hours,
}

/// How a change object changes the stored value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// One value in place of every stored value.
    Set,
    /// The stored value plus or minus this percent.
    Percent,
}

impl Mode {
    /// Returns the key of the mode in a change object.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Percent => "percent",
        }
    }
}

/// The value of a choice as JSON has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ChoiceValue {
    /// A whole number.
    Whole(u32),
    /// A text.
    Text(&'static str),
    /// True or false.
    Flag(bool),
}

/// One possible value of a setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Choice {
    /// The value in JSON.
    pub value: ChoiceValue,
    /// The text for a user.
    pub label: &'static str,
}

/// What an omitted setting means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultValue {
    /// The stored value of each item, or no change.
    Stored,
    /// The system setting at the start of the run.
    System,
    /// This whole number.
    Whole(i64),
    /// This text.
    Text(&'static str),
    /// True or false.
    Flag(bool),
}

/// One setting with its labels and its limits.
///
/// The JSON form has no `default`, because the default of some settings and
/// the names of the forecast scenarios come from the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Setting {
    /// The name in JSON.
    pub key: &'static str,
    /// The part of the input that has it.
    pub place: Place,
    /// The name for a user.
    pub label: &'static str,
    /// One sentence about the effect.
    pub help: &'static str,
    /// What a number counts. Absent if the setting has no unit.
    pub unit: Option<SettingUnit>,
    /// The type of the plain value, or of the value of `set`.
    #[serde(rename = "type")]
    pub value_type: ValueType,
    /// The modes of a change object. Empty means a plain value.
    pub modes: &'static [Mode],
    /// Lowest number of `set` or of the plain value.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub min: Option<Decimal>,
    /// Highest number of `set` or of the plain value.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub max: Option<Decimal>,
    /// Most decimal places of `set` or of the plain value.
    pub decimal_places: Option<u32>,
    /// Lowest number of `percent`. Absent without this mode.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub percent_min: Option<Decimal>,
    /// Highest number of `percent`. Absent without this mode.
    #[serde(with = "rust_decimal::serde::str_option")]
    pub percent_max: Option<Decimal>,
    /// What an omitted setting means.
    #[serde(skip)]
    pub default: DefaultValue,
    /// The fixed choices. A setting can also accept other values.
    pub choices: Option<&'static [Choice]>,
    /// Item groups that can have their own change. Empty means none.
    pub groups: &'static [ItemGroup],
    /// The event that needs at least one variant for this setting.
    pub needs_event: Option<EventKey>,
    /// Whether `vary` accepts the setting.
    pub vary: bool,
}

/// One random event with its labels and the limits of its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EventSetting {
    /// The event, with its name in JSON.
    pub key: EventKey,
    /// Always [Place::EventVariants].
    pub place: Place,
    /// The name for a user.
    pub label: &'static str,
    /// What the event does.
    pub help: &'static str,
    /// What one value is for and which numbers are normal.
    pub note: &'static str,
    /// The values of a variant. All are required.
    pub values: &'static [EventValue],
}

/// One type of distribution for the range of a variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DistributionType {
    /// The type, with its name in JSON.
    pub value: Distribution,
    /// The name for a user.
    pub label: &'static str,
    /// Which values are common.
    pub help: &'static str,
}

/// Every distribution, for all events. The first one is the default.
pub const DISTRIBUTIONS: &[DistributionType] = &[
    DistributionType {
        value: Distribution::Normal,
        label: "Normal",
        help: "The middle of the range is the most common value. The ends are rare.",
    },
    DistributionType {
        value: Distribution::Even,
        label: "Even",
        help: "Every value in the range is equally likely. For days late, every whole day.",
    },
    DistributionType {
        value: Distribution::LongTail,
        label: "Long tail",
        help: "Most values are near low, and a few are near high.",
    },
];

/// Returns the label and the help of a distribution.
#[must_use]
pub fn distribution(value: Distribution) -> &'static DistributionType {
    let Some(found) = DISTRIBUTIONS.iter().find(|row| row.value == value) else {
        unreachable!("the distribution {value:?} is missing in the list")
    };
    found
}

/// One number of a variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EventValue {
    /// The path inside the variant, for example `days.low`.
    pub path: &'static str,
    /// The name for a user.
    pub label: &'static str,
    /// What the number counts.
    pub unit: SettingUnit,
    /// Lowest number.
    #[serde(with = "rust_decimal::serde::str")]
    pub min: Decimal,
    /// Highest number.
    #[serde(with = "rust_decimal::serde::str")]
    pub max: Decimal,
    /// Most decimal places.
    pub decimal_places: u32,
}

impl EventValue {
    /// Returns what is wrong with a number, or nothing.
    #[must_use]
    pub fn number_fault(&self, number: Decimal) -> Option<String> {
        limit_fault(
            (Some(self.min), Some(self.max), Some(self.decimal_places)),
            number,
        )
    }
}

/// Most decimal places of a percent value.
const PERCENT_PLACES: u32 = 4;
/// Most decimal places of a quantity.
const QUANTITY_PLACES: u32 = 6;

const fn whole(number: u32) -> Option<Decimal> {
    Some(Decimal::from_parts(number, 0, 0, false, 0))
}

/// The smallest number above zero with these decimal places.
const fn smallest(places: u32) -> Option<Decimal> {
    Some(Decimal::from_parts(1, 0, 0, false, places))
}

/// Highest number of days that the database can store.
const MAX_STORED: Option<Decimal> = whole(i32::MAX.cast_unsigned());
const YEAR: Option<Decimal> = whole(366);
/// Highest whole number that a web page reads exactly.
const EXACT: Option<Decimal> = Some(Decimal::from_parts(u32::MAX, (1 << 21) - 1, 0, false, 0));
/// Highest quantity of a sales line in the database.
const MAX_QUANTITY: Option<Decimal> = Some(Decimal::from_parts(3_567_587_327, 232, 0, false, 0));
const HUNDRED: Option<Decimal> = whole(100);
const PERCENT_MAX: Option<Decimal> = whole(1_000);
/// With this percent the result can be zero.
const TO_ZERO: Option<Decimal> = Some(Decimal::from_parts(100, 0, 0, true, 0));
/// With this percent the result stays above zero.
const ABOVE_ZERO: Option<Decimal> = Some(Decimal::from_parts(999_999, 0, 0, true, 4));

const SET: &[Mode] = &[Mode::Set];
const PERCENT: &[Mode] = &[Mode::Percent];
const BOTH: &[Mode] = &[Mode::Set, Mode::Percent];
const PURCHASED: &[ItemGroup] = &[ItemGroup::Purchased];

const fn plain(
    place: Place,
    key: &'static str,
    label: &'static str,
    help: &'static str,
) -> Setting {
    Setting {
        key,
        place,
        label,
        help,
        unit: None,
        value_type: ValueType::Text,
        modes: &[],
        min: None,
        max: None,
        decimal_places: None,
        percent_min: None,
        percent_max: None,
        default: DefaultValue::Stored,
        choices: None,
        groups: &[],
        needs_event: None,
        vary: true,
    }
}

const fn policy(key: &'static str, label: &'static str, help: &'static str) -> Setting {
    plain(Place::Policy, key, label, help)
}

const fn items(key: &'static str, label: &'static str, help: &'static str) -> Setting {
    Setting {
        groups: &ItemGroup::ALL,
        ..plain(Place::ItemSettings, key, label, help)
    }
}

const fn condition(key: &'static str, label: &'static str, help: &'static str) -> Setting {
    plain(Place::Conditions, key, label, help)
}

/// A setting of the start. All policies and conditions of a run have the same start, so
/// `vary` has none of them.
const fn of_start(
    place: Place,
    key: &'static str,
    label: &'static str,
    help: &'static str,
) -> Setting {
    Setting {
        vary: false,
        ..plain(place, key, label, help)
    }
}

const fn of_run(key: &'static str, label: &'static str, help: &'static str) -> Setting {
    of_start(Place::Run, key, label, help)
}

const fn orders(key: &'static str, label: &'static str, help: &'static str) -> Setting {
    of_start(Place::GeneratedOrders, key, label, help)
}

const fn stock(key: &'static str, label: &'static str, help: &'static str) -> Setting {
    of_start(Place::GeneratedStock, key, label, help)
}

const fn number(
    row: Setting,
    unit: Option<SettingUnit>,
    min: Option<Decimal>,
    max: Option<Decimal>,
) -> Setting {
    Setting {
        unit,
        value_type: ValueType::Whole,
        min,
        max,
        decimal_places: Some(0),
        ..row
    }
}

const fn days(row: Setting, min: Option<Decimal>, max: Option<Decimal>) -> Setting {
    Setting {
        unit: Some(SettingUnit::Days),
        value_type: ValueType::Whole,
        min,
        max,
        decimal_places: Some(0),
        ..row
    }
}

const fn quantity(row: Setting, min: Option<Decimal>) -> Setting {
    Setting {
        unit: Some(SettingUnit::Units),
        value_type: ValueType::Decimal,
        min,
        decimal_places: Some(QUANTITY_PLACES),
        ..row
    }
}

/// A setting without `set` has no limits for it.
const fn percent_only(row: Setting, unit: SettingUnit) -> Setting {
    Setting {
        unit: Some(unit),
        value_type: ValueType::Decimal,
        ..row
    }
}

const fn rate(row: Setting, min: Option<Decimal>) -> Setting {
    Setting {
        unit: Some(SettingUnit::Percent),
        value_type: ValueType::Decimal,
        min,
        max: HUNDRED,
        decimal_places: Some(PERCENT_PLACES),
        ..row
    }
}

/// Adds a list of modes and the limits of a percent.
const fn modes(row: Setting, modes: &'static [Mode], percent_min: Option<Decimal>) -> Setting {
    Setting {
        modes,
        percent_min,
        percent_max: match percent_min {
            Some(_) => PERCENT_MAX,
            None => None,
        },
        ..row
    }
}

const fn choice(value: &'static str, label: &'static str) -> Choice {
    Choice {
        value: ChoiceValue::Text(value),
        label,
    }
}

const fn preset(preset: StartPreset) -> Choice {
    choice(preset.name(), preset.label())
}

const fn flag(value: bool, label: &'static str) -> Choice {
    Choice {
        value: ChoiceValue::Flag(value),
        label,
    }
}

/// Every setting, in the order of the settings list.
pub const SETTINGS: &[Setting] = &[
    Setting {
        default: DefaultValue::Whole(1),
        ..days(
            policy(
                "replan_days",
                "Days between MRP runs",
                "Calendar days from one MRP run to the next.",
            ),
            whole(1),
            MAX_STORED,
        )
    },
    Setting {
        default: DefaultValue::Whole(DEFAULT_SCHEDULE_DAYS as i64),
        ..days(
            policy(
                "schedule_days",
                "Days between schedules",
                "Calendar days from one schedule to the next. Each MRP run also makes a new schedule. It is at most the days between MRP runs.",
            ),
            whole(1),
            MAX_STORED,
        )
    },
    Setting {
        default: DefaultValue::Whole(DEFAULT_RELEASE_DAYS as i64),
        ..days(
            policy(
                "release_days",
                "Release window",
                "Calendar days of the release window. A planned work order with a scheduled start in the window becomes a real job. 0 means at its start. Otherwise the window is at least the days between MRP runs.",
            ),
            whole(0),
            MAX_STORED,
        )
    },
    Setting {
        value_type: ValueType::Choice,
        default: DefaultValue::Text("schedule"),
        choices: Some(&[
            choice("planned", "As planned at the release"),
            choice("schedule", "From the last schedule"),
        ]),
        ..policy(
            "released_work_dates",
            "Dates of released work",
            "Finish dates and hours that MRP uses for released jobs.",
        )
    },
    Setting {
        value_type: ValueType::Flag,
        default: DefaultValue::Flag(true),
        choices: Some(&[flag(true, "Yes"), flag(false, "No")]),
        ..policy(
            "allow_short_production",
            "Short production",
            "If units are lost, each released order that waits for them runs with fewer units, and MRP plans the missing units as new orders. No means that the order waits until the units are made again.",
        )
    },
    Setting {
        default: DefaultValue::Whole(180),
        ..days(
            policy(
                "display_horizon_days",
                "Planning horizon",
                "Calendar days that each plan covers. It is at least the days between MRP runs.",
            ),
            whole(1),
            MAX_STORED,
        )
    },
    Setting {
        default: DefaultValue::System,
        ..days(
            policy(
                "open_order_tolerance_days",
                "Open order tolerance",
                "Count open orders up to this many days late. Zero means on time. Null counts every order from the first day.",
            ),
            whole(0),
            MAX_STORED,
        )
    },
    Setting {
        default: DefaultValue::System,
        choices: Some(&[
            Choice {
                value: ChoiceValue::Whole(1),
                label: "Day",
            },
            Choice {
                value: ChoiceValue::Whole(7),
                label: "Week",
            },
        ]),
        ..days(
            policy(
                "capacity_period_days",
                "Capacity period",
                "Count work center hours by day or by week from Monday.",
            ),
            whole(1),
            whole(7),
        )
    },
    Setting {
        value_type: ValueType::Choice,
        default: DefaultValue::System,
        choices: Some(&[
            choice("fixed", "Fixed blocks"),
            choice("first_need", "First need"),
        ]),
        ..policy(
            "combine_start",
            "Start of combined days",
            "Start each group on a fixed date or at its first need.",
        )
    },
    Setting {
        default: DefaultValue::System,
        choices: Some(&[choice("item", "Setting of each item")]),
        ..days(
            policy(
                "combine_days",
                "Combined days of made items",
                "Needs within this many calendar days share one lot, for items that can only be made.",
            ),
            whole(0),
            MAX_STORED,
        )
    },
    Setting {
        value_type: ValueType::Flag,
        default: DefaultValue::System,
        choices: Some(&[flag(true, "Yes"), flag(false, "No")]),
        ..policy(
            "plan_capacity",
            "Plan with capacity",
            "MRP places lots only where a work center has free hours.",
        )
    },
    Setting {
        default: DefaultValue::System,
        // The present rule has no limit for the decimal places.
        decimal_places: None,
        ..rate(
            policy(
                "capacity_limit_pct",
                "Capacity limit",
                "Usable percent of the open hours. A limit on the work center wins.",
            ),
            whole(1),
        )
    },
    Setting {
        default: DefaultValue::System,
        ..days(
            policy(
                "capacity_buffer_days",
                "Capacity buffer",
                "Working days of the site that MRP tries to keep between the end of a lot and its receipt. Only for new lots that cover sales or forecasts.",
            ),
            whole(0),
            MAX_STORED,
        )
    },
    Setting {
        default: DefaultValue::Whole(0),
        ..days(
            policy(
                "max_days_early",
                "Early start",
                "Calendar days that a lot may start before its release date. -1 means no limit.",
            ),
            Some(Decimal::NEGATIVE_ONE),
            MAX_STORED,
        )
    },
    Setting {
        value_type: ValueType::Choice,
        default: DefaultValue::Text("operation"),
        choices: Some(&[
            choice("operation", "Parts of the operation"),
            choice("order", "Parts of the complete job"),
        ]),
        ..policy(
            "material_scope",
            "Parts before the start",
            "Parts that a job needs before it starts.",
        )
    },
    Setting {
        value_type: ValueType::Choice,
        default: DefaultValue::Text("shared"),
        choices: Some(&[
            choice("shared", "Shared supply"),
            choice("fixed", "Fixed assignments"),
        ]),
        ..policy(
            "supply_links",
            "Supply links",
            "Choose which MRP assignments bind the schedule.",
        )
    },
    Setting {
        value_type: ValueType::Choice,
        default: DefaultValue::Text(DEFAULT_PRIORITY_RULE.name()),
        choices: Some(&[
            choice("due_date", "Due date"),
            choice("priority_due_date", "Priority, then due date"),
            choice("critical_ratio", "Critical ratio"),
            choice("latest_start", "Latest start"),
        ]),
        ..policy(
            "priority_policy",
            "Order of the work",
            "Order in which the scheduler places work. Latest start means the due date minus the remaining work, counted in the normal opening hours.",
        )
    },
    Setting {
        default: DefaultValue::Text("baseline"),
        ..policy("forecast_scenario", "Forecast", "Forecast that MRP uses.")
    },
    Setting {
        value_type: ValueType::Choice,
        default: DefaultValue::Text("stored"),
        choices: Some(&[
            choice("stored", "Stored priority"),
            choice("cheapest", "Lowest price"),
            choice("fastest", "Shortest lead time"),
            choice("most_reliable", "Most reliable"),
        ]),
        ..policy(
            "vendor_choice",
            "Choice of the vendor",
            "Vendor that MRP prefers for an item with several purchase sources. If it cannot deliver in time, MRP can still take another one. A vendor without values for its reliability comes last. The estimated cost keeps the stored priority.",
        )
    },
    modes(
        quantity(
            items(
                "safety_stock_qty",
                "Safety stock",
                "Quantity of each item that stays in stock.",
            ),
            whole(0),
        ),
        BOTH,
        TO_ZERO,
    ),
    modes(
        days(
            items(
                "safety_stock_days",
                "Safety stock in days",
                "Each item keeps stock for this many days of its average demand.",
            ),
            whole(0),
            YEAR,
        ),
        SET,
        None,
    ),
    modes(
        days(
            items(
                "order_period_days",
                "Order period",
                "One order covers the needs of this many days. The combined days of the policy win.",
            ),
            whole(1),
            YEAR,
        ),
        BOTH,
        TO_ZERO,
    ),
    modes(
        quantity(
            items(
                "fixed_order_qty",
                "Fixed order quantity",
                "Quantity of each order, for items with a fixed order quantity.",
            ),
            smallest(QUANTITY_PLACES),
        ),
        BOTH,
        ABOVE_ZERO,
    ),
    modes(
        quantity(
            items(
                "reorder_point_qty",
                "Reorder point",
                "Stock at which MRP orders again, for items with a reorder point.",
            ),
            whole(0),
        ),
        BOTH,
        TO_ZERO,
    ),
    modes(
        quantity(
            items(
                "max_stock_qty",
                "Maximum stock",
                "Stock that an order fills up to, for items with a minimum and a maximum.",
            ),
            smallest(QUANTITY_PLACES),
        ),
        BOTH,
        ABOVE_ZERO,
    ),
    Setting {
        groups: PURCHASED,
        ..modes(
            days(
                items(
                    "order_early_days",
                    "Order early",
                    "Working days that a purchase arrives before its need.",
                ),
                whole(0),
                YEAR,
            ),
            SET,
            None,
        )
    },
    Setting {
        needs_event: Some(EventKey::AssemblyScrapPct),
        ..modes(
            rate(
                items(
                    "planned_yield_pct",
                    "Planned yield",
                    "Good units that the plan expects from 100 started units.",
                ),
                smallest(PERCENT_PLACES),
            ),
            BOTH,
            ABOVE_ZERO,
        )
    },
    Setting {
        needs_event: Some(EventKey::PartUsePct),
        ..modes(
            rate(
                items(
                    "scrap_allowance_pct",
                    "Scrap allowance",
                    "Extra bought parts that the plan adds, in percent. Made parts have none, because the planned yield covers their loss. The group is the one of the parent item.",
                ),
                whole(0),
            ),
            BOTH,
            TO_ZERO,
        )
    },
    Setting {
        value_type: ValueType::Choice,
        choices: Some(&[choice("rop", "Reorder point")]),
        groups: PURCHASED,
        ..modes(
            items(
                "planning_method",
                "Planning method",
                "Order from the stock level in place of the dated needs.",
            ),
            SET,
            None,
        )
    },
    modes(
        percent_only(
            items(
                "forecast_qty",
                "Forecast quantity",
                "Forecast quantities that the plan assumes.",
            ),
            SettingUnit::Units,
        ),
        PERCENT,
        TO_ZERO,
    ),
    modes(
        days(
            condition(
                "supplier_lead_time_days",
                "Supplier lead time",
                "Real and planned lead time of purchases. Open purchases keep their dates.",
            ),
            whole(0),
            whole(3_650),
        ),
        BOTH,
        TO_ZERO,
    ),
    modes(
        days(
            condition(
                "transfer_days",
                "Transfer time",
                "Real and planned days of a transfer between two sites.",
            ),
            whole(0),
            whole(365),
        ),
        BOTH,
        TO_ZERO,
    ),
    modes(
        percent_only(
            condition(
                "setup_time",
                "Setup time",
                "Real and planned setup times of all operations.",
            ),
            SettingUnit::Percent,
        ),
        PERCENT,
        TO_ZERO,
    ),
    modes(
        percent_only(
            condition(
                "sales_qty",
                "Sales quantity",
                "Open quantity of each sales line. The number of lines stays the same.",
            ),
            SettingUnit::Units,
        ),
        PERCENT,
        ABOVE_ZERO,
    ),
    modes(
        days(
            condition(
                "sales_known_days",
                "Notice of sales",
                "A plan sees a sale only so many days before its need date.",
            ),
            whole(0),
            whole(3_650),
        ),
        SET,
        None,
    ),
    Setting {
        value_type: ValueType::Choice,
        choices: Some(&[
            preset(StartPreset::Steady),
            preset(StartPreset::Seasonal),
            preset(StartPreset::Demo),
        ]),
        default: DefaultValue::Text(StartPreset::Steady.name()),
        ..of_run(
            "start_preset",
            "Preset",
            "One choice for the generated orders, the generated stock and the warm-up. It fills each value that you leave out. Only with generated orders.",
        )
    },
    Setting {
        value_type: ValueType::Choice,
        choices: Some(&[
            choice(OrdersFrom::Live.name(), "Orders of the database"),
            choice(OrdersFrom::Generated.name(), "Generated orders"),
            choice(OrdersFrom::DataSet.name(), "Orders of a data set"),
        ]),
        default: DefaultValue::Text(OrdersFrom::Live.name()),
        ..of_run(
            "orders_from",
            "Source of the orders",
            "Where all orders come from: sales, forecasts, purchases, work orders, transfers and firm orders. Generated and uploaded orders exist only in the run, and the run leaves out all orders of the database.",
        )
    },
    Setting {
        value_type: ValueType::Choice,
        choices: Some(&[
            choice(StockFrom::Live.name(), "Stock of the database"),
            choice(StockFrom::Generated.name(), "Generated stock"),
            choice(StockFrom::DataSet.name(), "Stock of a data set"),
            choice(StockFrom::None.name(), "No stock"),
        ]),
        ..of_run(
            "stock_from",
            "Opening stock",
            "Where the units on hand at the start come from. Without a value, live orders have the stock of the database, orders of a data set have its stock if it has some, and all others have generated stock.",
        )
    },
    orders(
        "site",
        "Site",
        "Only this site gets orders. Without a value, every site with an item for a sale gets them.",
    ),
    Setting {
        default: DefaultValue::Whole(500),
        ..number(
            orders(
                "orders",
                "Number of orders",
                "Number of orders for each site in the sales days. By default all of them are due in the counted days.",
            ),
            None,
            whole(1),
            whole(100_000),
        )
    },
    Setting {
        default: DefaultValue::Whole(1),
        ..number(
            orders(
                "lines_per_order",
                "Lines of an order",
                "Each line has another item. Without a number of items, each site sells at least so many items.",
            ),
            None,
            whole(1),
            whole(1_000),
        )
    },
    Setting {
        default: DefaultValue::Whole(500),
        ..number(
            orders(
                "items",
                "Items",
                "Most items that each site sells. A site with fewer items or fewer sales lines sells fewer.",
            ),
            None,
            whole(1),
            whole(100_000),
        )
    },
    Setting {
        default: DefaultValue::Whole(1),
        ..number(
            orders(
                "min_levels",
                "Levels of the BOM",
                "A sold item has at least so many levels of parts.",
            ),
            None,
            whole(1),
            whole(1_000),
        )
    },
    Setting {
        default: DefaultValue::Whole(80),
        ..number(
            orders(
                "load_percent",
                "Load",
                "The demand is as large as possible, but on average it loads no work center with more than this percent of its normal open hours. Only the busiest work center of all sites reaches it. Not together with the smallest or the largest quantity.",
            ),
            Some(SettingUnit::Percent),
            whole(1),
            whole(200),
        )
    },
    Setting {
        default: DefaultValue::Whole(100),
        ..number(
            orders(
                "peak_percent",
                "Peak",
                "Demand on the top day in percent of the average. 100 is a level demand. The load stays the average of the counted days, so the load at the top is higher.",
            ),
            Some(SettingUnit::Percent),
            whole(100),
            whole(500),
        )
    },
    Setting {
        default: DefaultValue::Stored,
        ..number(
            orders(
                "peak_day",
                "Day of the peak",
                "Day of the top, counted from the first counted day, or from the first sale if that is later. Without a value, the middle of the sales days. Only with a peak above 100.",
            ),
            Some(SettingUnit::Days),
            whole(0),
            whole(4_381),
        )
    },
    Setting {
        default: DefaultValue::Whole(DEFAULT_PEAK_DAYS as i64),
        ..number(
            orders(
                "peak_length_days",
                "Length of the peak",
                "Days from the begin of the rise to the end of the fall. Only with a peak above 100.",
            ),
            Some(SettingUnit::Days),
            whole(7),
            whole(3_650),
        )
    },
    Setting {
        default: DefaultValue::Whole(20),
        ..number(
            orders(
                "quantity_variation_percent",
                "Variation of the quantities",
                "Most difference of a line from the normal quantity of its item.",
            ),
            Some(SettingUnit::Percent),
            whole(0),
            HUNDRED,
        )
    },
    Setting {
        default: DefaultValue::Whole(60),
        ..number(
            orders(
                "top_items_percent",
                "Share of the top items",
                "Share of one fifth of the items in the volume of a site, counted in sales units. 20 gives each item the same share. Each line has at least one unit, so with few units for each line the real share is lower. The check shows it.",
            ),
            Some(SettingUnit::Percent),
            whole(20),
            whole(95),
        )
    },
    Setting {
        default: DefaultValue::Stored,
        ..number(
            orders(
                "min_qty",
                "Smallest quantity",
                "Smallest quantity of a line in sales units. It replaces the load. Without a value it is 1.",
            ),
            None,
            whole(1),
            MAX_QUANTITY,
        )
    },
    Setting {
        default: DefaultValue::Stored,
        ..number(
            orders(
                "max_qty",
                "Largest quantity",
                "Largest quantity of a line in sales units. It replaces the load. Without a value it is 10, or the smallest quantity if that is higher.",
            ),
            None,
            whole(1),
            MAX_QUANTITY,
        )
    },
    Setting {
        default: DefaultValue::Stored,
        ..number(
            orders(
                "min_days",
                "Days before the first sale",
                "Days from the start to the first sale. Without a value, the sales begin on the first day with generated stock, and after the warm-up with every other stock.",
            ),
            Some(SettingUnit::Days),
            whole(0),
            whole(3_650),
        )
    },
    Setting {
        default: DefaultValue::Stored,
        ..number(
            orders(
                "sales_days",
                "Sales days",
                "Days over which the orders are spread. Without a value, the counted days. Before and after them, more orders come at the same rate.",
            ),
            Some(SettingUnit::Days),
            whole(1),
            whole(4_382),
        )
    },
    Setting {
        default: DefaultValue::Whole(1),
        ..number(
            orders(
                "seed",
                "Start value of the orders",
                "Another value gives other orders with the same settings.",
            ),
            None,
            whole(0),
            EXACT,
        )
    },
    Setting {
        value_type: ValueType::Flag,
        default: DefaultValue::Flag(true),
        choices: Some(&[flag(true, "Yes"), flag(false, "No")]),
        ..stock(
            "cover_lead_time",
            "Cover the lead time",
            "Each item starts with enough units for its own lead time and for a few more days of its average need. Subassemblies and parts have stock too. No means only the days of demand below.",
        )
    },
    Setting {
        default: DefaultValue::Whole(2),
        ..number(
            stock(
                "min_cover_days",
                "Fewest days of demand",
                "Each item gets its own number of days between the two values.",
            ),
            Some(SettingUnit::Days),
            whole(0),
            whole(3_650),
        )
    },
    Setting {
        default: DefaultValue::Whole(10),
        ..number(
            stock(
                "max_cover_days",
                "Most days of demand",
                "Each item gets its own number of days between the two values.",
            ),
            Some(SettingUnit::Days),
            whole(0),
            whole(3_650),
        )
    },
    Setting {
        default: DefaultValue::Whole(100),
        ..number(
            stock(
                "min_stock_percent",
                "Smallest share of the stock",
                "Each item gets a share of its calculated stock between the two values.",
            ),
            Some(SettingUnit::Percent),
            whole(0),
            PERCENT_MAX,
        )
    },
    Setting {
        default: DefaultValue::Whole(100),
        ..number(
            stock(
                "max_stock_percent",
                "Largest share of the stock",
                "Each item gets a share of its calculated stock between the two values.",
            ),
            Some(SettingUnit::Percent),
            whole(0),
            PERCENT_MAX,
        )
    },
    Setting {
        default: DefaultValue::Whole(0),
        ..number(
            stock(
                "empty_items_percent",
                "Items without stock",
                "Chance of each item to start without stock.",
            ),
            Some(SettingUnit::Percent),
            whole(0),
            HUNDRED,
        )
    },
    Setting {
        default: DefaultValue::Whole(1),
        ..number(
            stock(
                "seed",
                "Start value of the stock",
                "Another value gives another stock with the same settings.",
            ),
            None,
            whole(0),
            EXACT,
        )
    },
];

const fn value(
    path: &'static str,
    label: &'static str,
    unit: SettingUnit,
    (min, max): (Decimal, Decimal),
    decimal_places: u32,
) -> EventValue {
    EventValue {
        path,
        label,
        unit,
        min,
        max,
        decimal_places,
    }
}

const fn event_setting(
    key: EventKey,
    label: &'static str,
    help: &'static str,
    note: &'static str,
    values: &'static [EventValue],
) -> EventSetting {
    EventSetting {
        key,
        place: Place::EventVariants,
        label,
        help,
        note,
        values,
    }
}

const ZERO: Decimal = Decimal::ZERO;
const THOUSAND: Decimal = Decimal::ONE_THOUSAND;
/// Highest number of hours or days of an event.
const EVENT_MAX: Decimal = Decimal::from_parts(100_000, 0, 0, false, 0);
const TO_MINUS_100: (Decimal, Decimal) = (Decimal::from_parts(100, 0, 0, true, 0), THOUSAND);
const ABOVE_MINUS_100: (Decimal, Decimal) = (Decimal::from_parts(999_999, 0, 0, true, 4), THOUSAND);
const SHARE: (Decimal, Decimal) = (ZERO, Decimal::ONE_HUNDRED);
const LONG: (Decimal, Decimal) = (ZERO, EVENT_MAX);

const LATE_VALUES: &[EventValue] = &[
    value("percent", "Late", SettingUnit::Percent, SHARE, 6),
    value("days.low", "Days late from", SettingUnit::Days, LONG, 6),
    value("days.high", "Days late to", SettingUnit::Days, LONG, 6),
];

/// Every random event, in the order of the matrix.
pub const EVENTS: &[EventSetting] = &[
    event_setting(
        EventKey::SetupTimePct,
        "Random setup time",
        "The real setup time is longer or shorter than the planned one.",
        "One value for each operation of a job. 0 is the planned time, 25 is 25 % longer and -10 is 10 % shorter. The type of the distribution decides which values are common.",
        &[
            value("low", "From", SettingUnit::PercentChange, TO_MINUS_100, 4),
            value("high", "To", SettingUnit::PercentChange, TO_MINUS_100, 4),
        ],
    ),
    event_setting(
        EventKey::RunTimePct,
        "Random run time",
        "The real run time is longer or shorter than the planned one.",
        "One value for each operation of a job. 0 is the planned time, 25 is 25 % longer and -10 is 10 % shorter. The type of the distribution decides which values are common.",
        &[
            value(
                "low",
                "From",
                SettingUnit::PercentChange,
                ABOVE_MINUS_100,
                4,
            ),
            value("high", "To", SettingUnit::PercentChange, ABOVE_MINUS_100, 4),
        ],
    ),
    event_setting(
        EventKey::PartUsePct,
        "Random use of parts",
        "A job uses more or fewer bought parts than the BOM quantity without its scrap allowance. Made parts have no such change, because their loss is their own scrap.",
        "One value for each bought part of a job. 0 is the BOM quantity without the allowance, and 3 is 3 % more. The type of the distribution decides which values are common.",
        &[
            value("low", "From", SettingUnit::PercentChange, TO_MINUS_100, 4),
            value("high", "To", SettingUnit::PercentChange, TO_MINUS_100, 4),
        ],
    ),
    event_setting(
        EventKey::AssemblyScrapPct,
        "Scrap of assemblies",
        "A job loses a part of its started units. This replaces the planned yield.",
        "One value for each job. 0 means no loss, also if the plan expects one. The type of the distribution decides which values are common.",
        &[
            value("low", "From", SettingUnit::Percent, SHARE, 6),
            value("high", "To", SettingUnit::Percent, SHARE, 6),
        ],
    ),
    event_setting(
        EventKey::LatePurchases,
        "Late purchases",
        "A share of the purchases arrives late. The others arrive on the promised date.",
        "One value for each late purchase. Whole days, at least 1. The type of the distribution decides which values are common.",
        LATE_VALUES,
    ),
    event_setting(
        EventKey::LateTransfers,
        "Late transfers",
        "A share of the transfers arrives late. The others arrive on the promised date.",
        "One value for each late transfer. Whole days, at least 1. The type of the distribution decides which values are common.",
        LATE_VALUES,
    ),
    event_setting(
        EventKey::StationStops,
        "Station stops",
        "Every station stops from time to time and needs a repair, also an idle one.",
        "One value for each stop. The open hours are a mean, so short times between two stops are common and long ones are rare. The repair counts elapsed hours. The type of the distribution decides which repair times are common.",
        &[
            value(
                "mean_open_hours",
                "Mean open hours between stops",
                SettingUnit::Hours,
                (Decimal::from_parts(1, 0, 0, false, 6), EVENT_MAX),
                6,
            ),
            value(
                "repair_hours.low",
                "Repair hours from",
                SettingUnit::Hours,
                LONG,
                6,
            ),
            value(
                "repair_hours.high",
                "Repair hours to",
                SettingUnit::Hours,
                LONG,
                6,
            ),
        ],
    ),
    event_setting(
        EventKey::VendorPerformance,
        "Reliability of the vendors",
        "Each purchase is late as often and as long as the values of its source or its vendor say.",
        "On or off, so it has no values here. The only variant is true. A vendor without values uses the late purchases, or delivers on time without that event.",
        &[],
    ),
    event_setting(
        EventKey::VendorOutages,
        "Outages of vendors",
        "From time to time a vendor delivers nothing for some days. Goods that are due then arrive on the day after the outage.",
        "One value for each outage, in calendar days. Each vendor has its own outages, which are the same for all policies. The days between two outages are a mean, so short times are common and long ones are rare. The type of the distribution decides which lengths are common.",
        &[
            value(
                "mean_days_between",
                "Mean days between outages",
                SettingUnit::Days,
                (Decimal::ONE, EVENT_MAX),
                6,
            ),
            value("days.low", "Days from", SettingUnit::Days, LONG, 6),
            value("days.high", "Days to", SettingUnit::Days, LONG, 6),
        ],
    ),
];

/// Finds a setting by its place and its key.
#[must_use]
pub fn setting(place: Place, key: &str) -> Option<&'static Setting> {
    SETTINGS
        .iter()
        .find(|setting| setting.place == place && setting.key == key)
}

/// Returns the labels and limits of an event.
#[must_use]
pub fn event(key: EventKey) -> &'static EventSetting {
    let Some(event) = EVENTS.iter().find(|event| event.key == key) else {
        unreachable!("the event {key:?} is missing in the list")
    };
    event
}

/// Limits and decimal places of a number. Absent means no limit.
type Limits = (Option<Decimal>, Option<Decimal>, Option<u32>);

fn limit_fault((min, max, places): Limits, number: Decimal) -> Option<String> {
    let low = min.is_some_and(|min| number < min);
    let high = max.is_some_and(|max| number > max);
    match (min, max) {
        (Some(min), Some(max)) if low || high => {
            return Some(format!("must be from {min} to {max}"));
        }
        (Some(min), None) if low => return Some(format!("must be at least {min}")),
        (None, Some(max)) if high => return Some(format!("must be at most {max}")),
        _ => {}
    }
    places
        .filter(|places| number.normalize().scale() > *places)
        .map(|places| format!("must have at most {places} decimal places"))
}

impl Setting {
    /// Returns what is wrong with the number of a mode, or nothing.
    ///
    /// A plain value has the rules of [Mode::Set]. The text continues a sentence
    /// that starts with the field.
    #[must_use]
    pub fn number_fault(&self, mode: Mode, number: Decimal) -> Option<String> {
        let limits = match mode {
            Mode::Set => (self.min, self.max, self.decimal_places),
            Mode::Percent => (self.percent_min, self.percent_max, Some(PERCENT_PLACES)),
        };
        limit_fault(limits, number)
    }

    /// Returns what is wrong with a mode, or nothing.
    #[must_use]
    pub fn mode_fault(&self, mode: Mode) -> Option<String> {
        if self.modes.contains(&mode) {
            return None;
        }
        let known: Vec<_> = self.modes.iter().map(|mode| mode.key()).collect();
        Some(format!("supports only {}", known.join(" and ")))
    }

    /// Returns what is wrong with an own change of an item group, or nothing.
    #[must_use]
    pub fn group_fault(&self, group: ItemGroup) -> Option<String> {
        if self.groups.contains(&group) {
            return None;
        }
        let known: Vec<_> = self.groups.iter().map(|group| group.plural()).collect();
        Some(format!("supports only {}", known.join(" and ")))
    }
}
