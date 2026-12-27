//! Rules for items that need a check, with their limits.
//!
//! The rules read only stored values, so a new limit also applies to old runs.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::SimError;
use crate::basis::{per, times};

/// Fewest orders over all trials for every rule except [Problem::TooMuchStock].
pub const MIN_ORDERS: u32 = 10;
/// Percent of the late deliveries that delayed a sale, from which on the supply is a risk.
pub const SUPPLY_RISK_PCT: u32 = 25;
/// Largest quotient of the setup cost and the holding cost of half a lot, in both directions.
pub const LOT_SIZE_FACTOR: u32 = 4;
/// Percent of plan change above which a plan is unstable.
pub const PLAN_CHANGE_PCT: u32 = 50;

/// A problem of an item at a site, in the order of their weight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Problem {
    /// The item caused late days.
    TooLittleStock,
    /// Many late deliveries delayed a sale.
    SupplyRisk,
    /// Nobody touched a part of the stock.
    TooMuchStock,
    /// The lots are too small or too large.
    LotSize,
    /// The plan changes much between two plans.
    UnstablePlan,
    /// Too few orders for the other rules.
    NotEnoughData,
}

/// Texts and limit of a problem for a user interface.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ProblemInfo {
    /// The problem.
    pub value: Problem,
    /// Short name.
    pub label: &'static str,
    /// The rule in one sentence.
    pub help: &'static str,
    /// The limit of the rule, absent if it has none.
    pub limit: Option<u32>,
    /// Unit of the limit.
    pub unit: Option<&'static str>,
}

/// Every problem in the order of their weight.
pub const PROBLEMS: [ProblemInfo; 6] = [
    ProblemInfo {
        value: Problem::TooLittleStock,
        label: "Too little stock",
        help: "Late days of sales belong to this item, because its order started too late or came late.",
        limit: None,
        unit: None,
    },
    ProblemInfo {
        value: Problem::SupplyRisk,
        label: "Supply risk",
        help: "At least this percent of the late deliveries delayed a sale.",
        limit: Some(SUPPLY_RISK_PCT),
        unit: Some("percent"),
    },
    ProblemInfo {
        value: Problem::TooMuchStock,
        label: "Too much stock",
        help: "A part of the stock was never used. This can be a safety stock on purpose.",
        limit: None,
        unit: None,
    },
    ProblemInfo {
        value: Problem::LotSize,
        label: "Lot size",
        help: "The setup cost of a lot and the holding cost of half a lot differ by more than this factor.",
        limit: Some(LOT_SIZE_FACTOR),
        unit: Some("factor"),
    },
    ProblemInfo {
        value: Problem::UnstablePlan,
        label: "Unstable plan",
        help: "More than this percent of the planned units of the next 28 days changes from one plan to the next.",
        limit: Some(PLAN_CHANGE_PCT),
        unit: Some("percent"),
    },
    ProblemInfo {
        value: Problem::NotEnoughData,
        label: "Not enough data",
        help: "The item has fewer orders in all trials than this number. Only the rule for too much stock applies.",
        limit: Some(MIN_ORDERS),
        unit: Some("orders"),
    },
];

/// Values of an item at a site over all trials of a case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemValues {
    /// Whether the site makes the item.
    pub made: bool,
    /// Trials of the run.
    pub trials: u32,
    /// Counted days of each trial.
    pub days: u32,
    /// Estimated cost of one unit.
    pub standard_cost: Decimal,
    /// Holding cost of one year in percent of the stock value.
    pub holding_cost_pct: Decimal,
    /// Lowest stock that no trial went below, at 10 percent of the trials.
    pub untouched_qty: Decimal,
    /// Orders of all trials.
    pub orders: u32,
    /// Units of these orders.
    pub order_qty: Decimal,
    /// Setup cost of these orders.
    pub setup_cost: Decimal,
    /// Late days that belong to the item, over all trials.
    pub late_days: Decimal,
    /// Late deliveries of all trials.
    pub late_deliveries: u32,
    /// Those of them that delayed a sale.
    pub delaying_deliveries: u32,
    /// Planned units of the next 28 days, over all plans and trials.
    pub planned_qty: Decimal,
    /// Changed units of these days.
    pub changed_qty: Decimal,
}

/// Returns the cost of holding a stock value for some days. A year has 365 days.
///
/// # Errors
///
/// Returns an error if a number is too large.
pub fn holding_cost(value: Decimal, pct: Decimal, days: u32) -> Result<Decimal, SimError> {
    let cost = times(times(value, pct)?, days.into())?;
    per(cost, Decimal::from(36_500))
}

impl ItemValues {
    /// Returns the changed units in percent of the planned ones, absent without planned units.
    #[must_use]
    pub fn plan_change_pct(&self) -> Option<Decimal> {
        let changed = self.changed_qty.checked_mul(Decimal::ONE_HUNDRED)?;
        changed.checked_div(self.planned_qty)
    }

    /// Returns the setup cost of one lot divided by the holding cost of half a lot, until the
    /// next lot. Absent without a lot or a cost.
    fn lot_quotient(&self) -> Result<Option<Decimal>, SimError> {
        if !self.made || self.orders == 0 {
            return Ok(None);
        }
        let orders = Decimal::from(self.orders);
        let setup = per(self.setup_cost, orders)?;
        let half = per(self.order_qty, orders * Decimal::TWO)?;
        let value = times(half, self.standard_cost)?;
        // All lots together cover the days of all trials.
        let all = holding_cost(value, self.holding_cost_pct, self.days)?;
        let holding = per(times(all, self.trials.into())?, orders)?;
        Ok(setup.checked_div(holding))
    }

    /// Returns the problems in the order of their weight.
    ///
    /// # Errors
    ///
    /// Returns an error if a number is too large.
    pub fn problems(&self) -> Result<Vec<Problem>, SimError> {
        let enough = self.orders >= MIN_ORDERS;
        let mut found = Vec::new();
        let mut check = |is_true: bool, problem| {
            if is_true {
                found.push(problem);
            }
        };
        check(
            enough && self.late_days > Decimal::ZERO,
            Problem::TooLittleStock,
        );
        let delaying = u64::from(self.delaying_deliveries) * 100;
        let risk = delaying >= u64::from(self.late_deliveries) * u64::from(SUPPLY_RISK_PCT);
        check(
            enough && self.late_deliveries > 0 && risk,
            Problem::SupplyRisk,
        );
        let untouched = self.untouched_qty > Decimal::ZERO && self.standard_cost > Decimal::ZERO;
        check(untouched, Problem::TooMuchStock);
        let factor = Decimal::from(LOT_SIZE_FACTOR);
        let wrong = |quotient: Decimal| quotient > factor || quotient * factor < Decimal::ONE;
        let quotient = self.lot_quotient()?;
        check(enough && quotient.is_some_and(wrong), Problem::LotSize);
        let change = self.plan_change_pct();
        let unstable = change.is_some_and(|pct| pct > PLAN_CHANGE_PCT.into());
        check(enough && unstable, Problem::UnstablePlan);
        check(!enough, Problem::NotEnoughData);
        Ok(found)
    }
}
