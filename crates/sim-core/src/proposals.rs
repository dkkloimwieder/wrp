//! One proposed change for each problem of an item.
//!
//! Each function has the present values of the item in the selected policy and returns the
//! entry of a test, or the reason why there is none.

use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

use crate::problems::{Problem, holding_cost};
use crate::settings::{Change, ItemEntry};

/// Longest order period of an item setting.
const MAX_PERIOD: u32 = 366;
const DAYS_OF_YEAR: u32 = 365;

/// How an item at a site gets its units.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SupplyType {
    /// A vendor sends them.
    #[default]
    Bought,
    /// The site makes them.
    Made,
    /// Another site sends them.
    Transferred,
}

/// The values of an item at a site behind the proposals.
///
/// The settings are those of the selected policy, after its item settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemFacts {
    /// Number of the item.
    pub item: String,
    /// Number of the site.
    pub site: String,
    /// How the item gets its units.
    pub supply: SupplyType,
    /// Whether the item has whole units.
    pub whole_units: bool,
    /// Whether MRP plans the item at a reorder point.
    pub reorder_point: bool,
    /// Present safety stock in units.
    pub safety_stock_qty: Decimal,
    /// Present order period in days. Absent for an item with a fixed order quantity.
    pub order_period_days: Option<u32>,
    /// Present working days that a purchase arrives before its need.
    pub order_early_days: u32,
    /// Average demand of one day.
    ///
    /// Absent if the run did not store it, as the next two values.
    pub daily_demand: Option<Decimal>,
    /// Lowest stock at p10 of the trials.
    pub untouched_units: Decimal,
    /// Late days that this item caused in one line, at p90 of the lines, rounded up.
    pub late_days_p90: Option<u32>,
    /// Days late of its late deliveries at p90, rounded up.
    pub delivery_days_late_p90: Option<u32>,
    /// Average units of an order.
    pub average_order_qty: Decimal,
    /// Days that an average order covers.
    pub days_of_order: Decimal,
    /// Setup cost of an average order.
    pub setup_cost: Decimal,
    /// Standard cost of one unit.
    pub unit_cost: Decimal,
    /// Largest order of its source.
    pub max_order_qty: Option<Decimal>,
}

/// Why a problem has no proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoProposal {
    /// MRP plans the item at a reorder point.
    ReorderPoint,
    /// The item has no safety stock that could be smaller.
    NoSafetyStock,
    /// The orders have a fixed quantity.
    FixedQuantity,
    /// Only a purchase can be ordered early.
    NotBought,
    /// The orders cannot be larger.
    LargestOrder,
    /// The proposal is the present value.
    Unchanged,
    /// Purchases already arrive earlier than the proposal asks for.
    EarlyEnough,
    /// The item also has too little stock, and that proposal asks for more safety stock.
    TooLittleStock,
    /// The run did not store the late days of the single lines or deliveries.
    DaysNotStored,
    /// The policy changes the setting, and nobody knows its present value.
    PresentUnknown,
    /// A value is missing or too large for the calculation.
    Unknown,
}

impl NoProposal {
    /// Returns the sentence for a user.
    #[must_use]
    pub fn text(self) -> &'static str {
        match self {
            Self::ReorderPoint => {
                "This item is planned at a reorder point, so this setting has no effect."
            }
            Self::NoSafetyStock => {
                "This item has no safety stock. Fewer units in stock need smaller orders."
            }
            Self::FixedQuantity => {
                "This item has a fixed order quantity, so its order period has no effect."
            }
            Self::NotBought => "Only purchases can be ordered early, and nobody buys this item.",
            Self::LargestOrder => "The largest order of the source is already used.",
            Self::Unchanged => "The proposal is equal to the present value.",
            Self::EarlyEnough => {
                "This item is already ordered more days early than its late deliveries need."
            }
            Self::TooLittleStock => {
                "This item also has too little stock, so less safety stock is no proposal."
            }
            Self::DaysNotStored => {
                "The run does not store the late days of single lines and deliveries that this proposal needs."
            }
            Self::PresentUnknown => {
                "The policy already changes this setting, so the present value of the item is not known."
            }
            Self::Unknown => "The values of this item give no proposal.",
        }
    }
}

/// The entry of a test, or the reason why there is none.
pub type Proposal = Result<ItemEntry, NoProposal>;

/// Returns the proposal for a problem. A problem without a change to try has none.
#[must_use]
pub fn propose(problem: Problem, item: &ItemFacts, holding_cost_pct: Decimal) -> Option<Proposal> {
    Some(match problem {
        Problem::TooLittleStock => too_little_stock(item),
        Problem::SupplyRisk => supply_risk(item),
        Problem::TooMuchStock => too_much_stock(item),
        Problem::LotSize => lot_size(item, holding_cost_pct),
        Problem::UnstablePlan => unstable_plan(item),
        Problem::NotEnoughData => return None,
    })
}

/// Too little stock: the safety stock grows by the demand of the late days.
///
/// # Errors
///
/// Returns the reason why there is no proposal.
pub fn too_little_stock(item: &ItemFacts) -> Proposal {
    let (Some(demand), Some(days)) = (item.daily_demand, item.late_days_p90) else {
        return Err(NoProposal::DaysNotStored);
    };
    let more = demand.checked_mul(days.into());
    let units = more.and_then(|more| item.safety_stock_qty.checked_add(more));
    safety_stock(item, units.ok_or(NoProposal::Unknown)?)
}

/// Too much stock: the safety stock falls by the units that nobody touched.
///
/// # Errors
///
/// Returns the reason why there is no proposal.
pub fn too_much_stock(item: &ItemFacts) -> Proposal {
    if item.safety_stock_qty.is_zero() && !item.reorder_point {
        return Err(NoProposal::NoSafetyStock);
    }
    let units = item.safety_stock_qty - item.untouched_units;
    safety_stock(item, units.max(Decimal::ZERO))
}

/// Supply risk: a purchase arrives as many days earlier as its late deliveries are late.
///
/// # Errors
///
/// Returns the reason why there is no proposal.
pub fn supply_risk(item: &ItemFacts) -> Proposal {
    if item.supply != SupplyType::Bought {
        return Err(NoProposal::NotBought);
    }
    if item.reorder_point {
        return Err(NoProposal::ReorderPoint);
    }
    let days = item.delivery_days_late_p90;
    let days = days.ok_or(NoProposal::DaysNotStored)?.min(MAX_PERIOD);
    if days == item.order_early_days {
        return Err(NoProposal::Unchanged);
    }
    if days < item.order_early_days {
        return Err(NoProposal::EarlyEnough);
    }
    Ok(ItemEntry {
        order_early_days: Some(Change::Set(days)),
        ..entry(item)
    })
}

/// Wrong size of the orders: the order period at which the setup cost of an order and the
/// holding cost of half an order are equal.
///
/// The period stops at the largest order of the source.
///
/// # Errors
///
/// Returns the reason why there is no proposal.
pub fn lot_size(item: &ItemFacts, holding_cost_pct: Decimal) -> Proposal {
    let unknown = NoProposal::Unknown;
    let half = item.average_order_qty / Decimal::TWO;
    let value = half.checked_mul(item.unit_cost).ok_or(unknown)?;
    // The holding cost of this value for the days of an order grows with the square of them.
    let yearly = holding_cost(value, holding_cost_pct, DAYS_OF_YEAR).map_err(|_| unknown)?;
    let holding = yearly
        .checked_mul(item.days_of_order)
        .ok_or(unknown)?
        .checked_div(DAYS_OF_YEAR.into())
        .ok_or(unknown)?;
    let square = item
        .days_of_order
        .checked_mul(item.days_of_order)
        .and_then(|days| days.checked_mul(item.setup_cost)?.checked_div(holding))
        .ok_or(unknown)?;
    let mut days = rounded_root(square).ok_or(unknown)?.clamp(1, MAX_PERIOD);
    if let Some(most) = item.max_order_qty {
        // The days that the largest order covers.
        let limit = most
            .checked_mul(item.days_of_order)
            .and_then(|days| days.checked_div(item.average_order_qty)?.floor().to_u32())
            .ok_or(unknown)?
            .max(1);
        if limit < days {
            if item
                .order_period_days
                .is_some_and(|present| present >= limit)
            {
                return Err(NoProposal::LargestOrder);
            }
            days = limit;
        }
    }
    order_period(item, days)
}

/// Unstable plan: the order period doubles. No period counts as one day.
///
/// # Errors
///
/// Returns the reason why there is no proposal.
pub fn unstable_plan(item: &ItemFacts) -> Proposal {
    let present = item.order_period_days.unwrap_or(0).max(1);
    order_period(item, present.saturating_mul(2).min(MAX_PERIOD))
}

fn entry(item: &ItemFacts) -> ItemEntry {
    ItemEntry {
        item: item.item.clone(),
        site: item.site.clone(),
        ..ItemEntry::default()
    }
}

fn safety_stock(item: &ItemFacts, units: Decimal) -> Proposal {
    if item.reorder_point {
        return Err(NoProposal::ReorderPoint);
    }
    // The daily demand is not rounded, so a product can end with a rest in the last digits.
    let half_up = rust_decimal::RoundingStrategy::MidpointAwayFromZero;
    let units = units.round_dp_with_strategy(9, half_up);
    let places = if item.whole_units { 0 } else { 6 };
    let units = units.round_dp_with_strategy(places, rust_decimal::RoundingStrategy::AwayFromZero);
    if units == item.safety_stock_qty {
        return Err(NoProposal::Unchanged);
    }
    Ok(ItemEntry {
        safety_stock_qty: Some(Change::Set(units.normalize())),
        ..entry(item)
    })
}

fn order_period(item: &ItemFacts, days: u32) -> Proposal {
    if item.reorder_point {
        return Err(NoProposal::ReorderPoint);
    }
    match item.order_period_days {
        None => Err(NoProposal::FixedQuantity),
        Some(present) if present == days => Err(NoProposal::Unchanged),
        Some(_) => Ok(ItemEntry {
            order_period_days: Some(Change::Set(days)),
            ..entry(item)
        }),
    }
}

/// Returns the square root, rounded half up to a whole number, without floating point.
fn rounded_root(square: Decimal) -> Option<u32> {
    let doubled = square.checked_mul(4.into())?.floor().to_u128()?.isqrt();
    u32::try_from(doubled.div_ceil(2)).ok()
}
