//! Capacity available by local date and processing time for a make lot.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{ExtKey, PlanError, error, qty};

mod bookings;
pub(crate) mod by_date;
mod closures;
mod place;
mod production;
pub(crate) use bookings::Bookings;
pub(crate) use production::Production;

/// Returns the operations of a make source that takes hours, or none.
pub(crate) fn rated_route<'a>(
    snapshot: &'a crate::PlanningSnapshot,
    source: &crate::ItemSource,
) -> Option<(&'a CapacityInput, &'a [CapacityOperation])> {
    let input = snapshot.capacity.as_ref()?;
    let route = input.routes.get(source.bom_revision_id.as_ref()?)?;
    let rated = source.source_type == crate::SourceType::Make && !route.is_empty();
    rated.then_some((input, route))
}

fn no_buffer(days: &u32) -> bool {
    *days == 0
}

fn daily() -> u32 {
    1
}

impl Default for CapacityInput {
    fn default() -> Self {
        Self {
            period_days: 1,
            capacity_buffer_days: 0,
            work_centers: BTreeMap::new(),
            routes: BTreeMap::new(),
            stored_operations: Vec::new(),
            existing_orders: Vec::new(),
            past_open_s: BTreeMap::new(),
        }
    }
}

impl CapacityInput {
    pub(super) fn period(&self, date: NaiveDate) -> NaiveDate {
        if self.period_days == 7 {
            date.checked_sub_days(chrono::Days::new(
                date.weekday().num_days_from_monday().into(),
            ))
            .unwrap_or(NaiveDate::MIN)
        } else {
            date
        }
    }
    pub(super) fn limit(
        &self,
        wc: &WorkCenterCapacity,
        start: NaiveDate,
        today: NaiveDate,
    ) -> Result<i64, PlanError> {
        if self.period_days == 1 {
            return Ok(wc.on(start).bucket_s);
        }
        (0..self.period_days)
            .filter_map(|i| start.checked_add_days(chrono::Days::new(i.into())))
            .filter(|d| *d >= today)
            .try_fold(0i64, |total, d| {
                total
                    .checked_add(wc.on(d).bucket_s)
                    .ok_or_else(|| error::arithmetic_overflow("period capacity"))
            })
    }
}

/// Capacity inputs from the same snapshot as the planning routes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityInput {
    /// One day or a week starting on Monday.
    #[serde(default = "daily")]
    pub period_days: u32,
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
    /// Open seconds by work center of released work that was booked on days before today.
    ///
    /// These seconds can only delay the expected finish of a late lot. They take no
    /// place from another lot. Only [Self::add_released_order] fills them, for the
    /// simulation. A snapshot of the database books such seconds today.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub past_open_s: BTreeMap<ExtKey, i64>,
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
    pub receipt_date: NaiveDate,
    /// Outstanding operations in route order.
    pub operations: Vec<RemainingOperation>,
}

/// Hours of one operation of a released order, as MRP planned them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleasedOperation<'a> {
    /// Center performing the work.
    pub work_center_id: &'a ExtKey,
    /// Whole seconds still required, zero for finished work.
    pub open_s: i64,
    /// Seconds per day from the plan that released the order, also for days that are over.
    ///
    /// Empty only for a lot that was late in this plan. Such a lot has no hours.
    pub booked: &'a BTreeMap<NaiveDate, i64>,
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
    /// Total seconds including new planned orders. A late lot books no hours.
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

    /// Books the hours of a released order on the days of its plan.
    ///
    /// Each booked day from today on keeps all its seconds, also if the work is
    /// already done. So no other lot moves when work is early. Open seconds
    /// above this sum belong to days that are over. They go to [Self::past_open_s].
    /// A late lot without booked days books nothing.
    ///
    /// Use this for each order that the simulation released. Do not use
    /// [Self::add_started_order] for it, which drops the first days of early work.
    ///
    /// # Errors
    ///
    /// Rejects negative seconds and an overflow of the sum.
    pub fn add_released_order<'a>(
        &mut self,
        operations: impl IntoIterator<Item = ReleasedOperation<'a>>,
        today: NaiveDate,
    ) -> Result<(), PlanError> {
        for op in operations {
            if op.open_s < 0 || op.booked.values().any(|&s| s < 0) {
                return Err(error::invalid_snapshot(
                    "released operation seconds",
                    "negative",
                ));
            }
            if op.booked.is_empty() {
                continue;
            }
            let days: BTreeMap<_, _> = op.booked.range(today..).map(|(&d, &s)| (d, s)).collect();
            let overflow = || error::arithmetic_overflow("released operation seconds");
            let kept = days
                .values()
                .try_fold(0_i64, |sum, &s| sum.checked_add(s))
                .ok_or_else(overflow)?;
            if op.open_s > kept {
                let past = self
                    .past_open_s
                    .entry(op.work_center_id.clone())
                    .or_default();
                *past = past.checked_add(op.open_s - kept).ok_or_else(overflow)?;
            }
            if !days.is_empty() {
                self.stored_operations.push(StoredOperation {
                    work_center_id: op.work_center_id.clone(),
                    days,
                });
            }
        }
        Ok(())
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
            today: first,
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
        if !matches!(self.period_days, 1 | 7) {
            return Err(error::invalid_snapshot(
                "capacity period must be 1 or 7",
                self.period_days,
            ));
        }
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
        for (id, &seconds) in &self.past_open_s {
            if seconds < 0 {
                return Err(error::invalid_snapshot("past open seconds", "negative"));
            }
            centers.insert(id);
        }
        for id in centers {
            self.check_week(id)?;
        }
        Ok(())
    }
}
