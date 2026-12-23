//! Capacity available by local date and processing time for a make lot.

use std::collections::BTreeMap;

use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{ExtKey, PlanError, error, qty};

/// Capacity inputs from the same snapshot as the planning routes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityInput {
    /// Calendars keyed by work center ID.
    pub work_centers: BTreeMap<ExtKey, WorkCenterCapacity>,
    /// Active operations in line order, keyed by fully rated BOM revision ID.
    pub routes: BTreeMap<ExtKey, Vec<CapacityOperation>>,
}

/// Seconds available on one local date.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityDay {
    /// Longest opening time of any one station.
    pub station_s: i64,
    /// Combined opening time after applying the load limit.
    pub bucket_s: i64,
}

/// Weekly hours and dated overrides for one work center.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCenterCapacity {
    /// Catalog number for messages.
    pub number: String,
    /// Ignore the bucket limit while retaining the single-station limit.
    pub unlimited: bool,
    /// Regular working time from Monday through Sunday.
    pub weekly: [CapacityDay; 7],
    /// Differences through the last placement date, including the partial first day.
    pub dates: BTreeMap<NaiveDate, CapacityDay>,
}

impl WorkCenterCapacity {
    /// Returns the available time on a planning date.
    pub fn on(&self, date: NaiveDate) -> CapacityDay {
        let weekday = date.weekday() as usize;
        self.dates
            .get(&date)
            .copied()
            .unwrap_or(self.weekly[weekday])
    }
}

/// Timing of one active operation on a fully rated route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityOperation {
    /// Operation to which the booking belongs.
    pub bom_operation_id: ExtKey,
    /// Work center providing the time.
    pub work_center_id: ExtKey,
    /// Setup in seconds, before rounding the operation.
    pub setup_s: Decimal,
    /// Base units processed per hour.
    pub run_rate: Decimal,
}

impl CapacityOperation {
    /// Returns setup and processing time rounded up once to whole seconds.
    ///
    /// # Errors
    ///
    /// Rejects negative inputs, a nonpositive rate or arithmetic overflow.
    pub fn required_s(&self, quantity: Decimal) -> Result<i64, PlanError> {
        if quantity < Decimal::ZERO {
            return Err(error::invalid_quantity("quantity", quantity));
        }
        if self.setup_s < Decimal::ZERO {
            return Err(error::invalid_quantity("setup_s", self.setup_s));
        }
        if self.run_rate <= Decimal::ZERO {
            return Err(error::invalid_quantity("run_rate", self.run_rate));
        }
        // Round in the numerator to preserve a remainder even when division
        // would round a value just above an integer down to that integer.
        let total = qty::checked_add(
            qty::checked_mul(self.setup_s, self.run_rate)?,
            qty::checked_mul(quantity, Decimal::from(3600))?,
        )?;
        qty::ceil_to_multiple(total, self.run_rate)?
            .checked_div(self.run_rate)
            .and_then(|seconds| i64::try_from(seconds).ok())
            .ok_or_else(|| error::arithmetic_overflow("operation seconds"))
    }
}
