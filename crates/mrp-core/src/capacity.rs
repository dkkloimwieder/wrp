//! Capacity available by local date and processing time for a make lot.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{ExtKey, PlanError, error, qty};

mod bookings;
mod closures;
mod place;
mod production;
pub(crate) use bookings::{Bookings, Loads};
pub(crate) use production::{Placement, Production};

fn no_buffer(days: &u32) -> bool {
    *days == 0
}

/// Capacity inputs from the same snapshot as the planning routes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityInput {
    /// Extra site working days before receipt for lots covering sales or forecasts.
    #[serde(default, skip_serializing_if = "no_buffer")]
    pub capacity_buffer_days: u32,
    /// Calendars keyed by work center ID.
    pub work_centers: BTreeMap<ExtKey, WorkCenterCapacity>,
    /// Active operations in line order, keyed by fully rated BOM revision ID.
    pub routes: BTreeMap<ExtKey, Vec<CapacityOperation>>,
    /// Preserved bookings of firm orders and converted jobs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stored_operations: Vec<StoredOperation>,
    /// Dated jobs with known remaining work but no usable bookings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub existing_orders: Vec<ExistingOrder>,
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
    /// Returns setup and processing time for the units started, rounded up once to whole seconds.
    ///
    /// # Errors
    ///
    /// Rejects negative inputs, a nonpositive rate or arithmetic overflow.
    pub fn required_s(&self, start_qty: Decimal) -> Result<i64, PlanError> {
        if start_qty < Decimal::ZERO {
            return Err(error::invalid_quantity("quantity", start_qty));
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
            qty::checked_mul(start_qty, Decimal::from(3600))?,
        )?;
        qty::ceil_to_multiple(total, self.run_rate)?
            .checked_div(self.run_rate)
            .and_then(|seconds| i64::try_from(seconds).ok())
            .ok_or_else(|| error::arithmetic_overflow("operation seconds"))
    }
}

/// Preserved days for one operation of a firm order or work order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredOperation {
    /// Center on which the operation was booked.
    pub work_center_id: ExtKey,
    /// Seconds per day from the original plan.
    pub days: BTreeMap<NaiveDate, i64>,
}

/// Unbooked production work with a known physical receipt date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingOrder {
    /// Stable order key for breaking ties on receipt date.
    pub id: ExtKey,
    /// Completion before goods processing.
    ///
    /// For an order from a past due lot, use the required release date of the lot.
    /// It is before day zero, so the search for free hours goes forward.
    pub receipt_date: NaiveDate,
    /// Outstanding operations in route order.
    pub operations: Vec<RemainingOperation>,
}

/// Setup and processing still required by one operation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RemainingOperation {
    /// Center performing the work.
    pub work_center_id: ExtKey,
    /// Whole seconds still required.
    pub remaining_s: i64,
}

/// Work on one day of a planned operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedOrderLoad {
    /// Run-local lot key.
    pub planned_order_id: crate::PlannedOrderId,
    /// Operation on the chosen revision.
    pub bom_operation_id: ExtKey,
    /// Center performing the work.
    pub work_center_id: ExtKey,
    /// Local planning date.
    pub load_date: NaiveDate,
    /// Whole seconds booked on this day.
    pub load_s: i64,
}

/// Nonempty day of a finite work center.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CapacityLoad {
    /// Center performing the work.
    pub work_center_id: ExtKey,
    /// Local planning date.
    pub load_date: NaiveDate,
    /// Whole seconds after the load limit.
    pub capacity_s: i64,
    /// Seconds already committed before planning.
    pub existing_s: i64,
    /// Total seconds including new planned orders. A past due order reserves no hours.
    pub load_s: i64,
}

impl CapacityInput {
    /// Keep the last booked seconds of each started operation or reconstruct the entire order.
    ///
    /// Supply one map per outstanding operation in route order, empty for a missing
    /// booking. For a changed route or quantity, use `existing_orders` directly.
    pub fn add_started_order(&mut self, order: ExistingOrder, days: Vec<BTreeMap<NaiveDate, i64>>) {
        let mut kept = Vec::with_capacity(order.operations.len());
        if days.len() == order.operations.len() {
            for (op, mut days) in order.operations.iter().zip(days) {
                let mut left = op.remaining_s;
                for seconds in days.values_mut().rev() {
                    if *seconds < 0 || left < 0 {
                        break;
                    }
                    *seconds = (*seconds).min(left);
                    left -= *seconds;
                }
                if left != 0 {
                    break;
                }
                days.retain(|_, s| *s != 0);
                kept.push(StoredOperation {
                    work_center_id: op.work_center_id.clone(),
                    days,
                });
            }
        }
        if kept.len() == order.operations.len() {
            self.stored_operations.extend(kept);
        } else {
            self.existing_orders.push(order);
        }
    }

    fn center(&self, id: &ExtKey) -> Result<&WorkCenterCapacity, PlanError> {
        self.work_centers
            .get(id)
            .ok_or_else(|| error::invalid_snapshot("work center calendar", id))
    }

    fn check_week(&self, id: &ExtKey) -> Result<(), PlanError> {
        let wc = self.center(id)?;
        if !wc.unlimited && wc.weekly.iter().all(|day| day.bucket_s == 0) {
            return Err(error::invalid_snapshot(
                "zero weekly capacity at work center",
                (&wc.number, id),
            ));
        }
        Ok(())
    }

    /// Checks that the setups of a route fit the search window of an empty shop.
    ///
    /// Uses the regular week and the placement of a run. A lot of any size
    /// needs at least this time.
    ///
    /// # Errors
    ///
    /// Returns the error of a run that finds no day for the work.
    pub fn check_setups(
        &self,
        route: &[CapacityOperation],
        first: NaiveDate,
        horizon: NaiveDate,
    ) -> Result<(), PlanError> {
        let steps = route
            .iter()
            .map(|op| {
                Ok(RemainingOperation {
                    work_center_id: op.work_center_id.clone(),
                    // Even the smallest lot rounds up to one second.
                    remaining_s: op.required_s(Decimal::ZERO)?.max(1),
                })
            })
            .collect::<Result<Vec<_>, PlanError>>()?;
        let empty = Bookings::default();
        let shop = place::Shop {
            unloaded: true,
            input: self,
            booked: &empty,
            trial: &empty,
            first,
            horizon,
        };
        let mut blocked = vec![false; steps.len()];
        shop.walk(
            &steps,
            place::Direction::Forward,
            first,
            &mut blocked,
            false,
        )?;
        Ok(())
    }

    pub(crate) fn validate_route(&self, revision: &ExtKey) -> Result<(), PlanError> {
        let Some(route) = self.routes.get(revision) else {
            return Ok(());
        };
        let mut ids = BTreeSet::new();
        for op in route {
            if !ids.insert(&op.bom_operation_id) {
                return Err(error::duplicate_key("BOM operation", &op.bom_operation_id));
            }
            self.check_week(&op.work_center_id)?;
        }
        Ok(())
    }

    pub(crate) fn validate_hours(&self) -> Result<(), PlanError> {
        for (id, wc) in &self.work_centers {
            if wc
                .weekly
                .iter()
                .chain(wc.dates.values())
                .any(|h| h.station_s < 0 || h.bucket_s < 0)
            {
                return Err(error::invalid_snapshot(
                    "negative work center seconds",
                    (&wc.number, id),
                ));
            }
        }
        let mut centers = BTreeSet::new();
        for stored in &self.stored_operations {
            if stored.days.values().any(|&s| s < 0) {
                return Err(error::invalid_snapshot(
                    "stored operation seconds",
                    "negative",
                ));
            }
            self.center(&stored.work_center_id)?;
        }
        for op in self.existing_orders.iter().flat_map(|job| &job.operations) {
            if op.remaining_s < 0 {
                return Err(error::invalid_snapshot(
                    "remaining operation seconds",
                    "negative",
                ));
            }
            if op.remaining_s > 0 {
                centers.insert(&op.work_center_id);
            }
        }
        for id in centers {
            self.check_week(id)?;
        }
        Ok(())
    }
}
