//! Snapshot extraction and result persistence for WAMN material requirements planning.

mod control;
pub mod convert;
mod day;
mod error;
pub mod extract;
pub mod firm;
pub mod ops;
pub mod persist;
pub mod progress;
mod run;
pub mod sales;
pub mod snapshot_file;
mod standard_cost;
pub mod undo;
pub mod whole_units;

pub use control::{RunOptions, RunType, set_planning_timezone};
pub use convert::{
    AvailabilityChange, ConvertedOrder, FallbackAssignment, convert_firm_planned_order,
};
#[doc(inline)]
pub use cost_core::{CostFault, CostFaultCode};
pub use error::Error;
pub use extract::{CombineDays, ExtractOptions, Extracted, GivenSale, Rows, extract, extract_on};
pub use firm::{FirmPlannedOrder, firm_planned_order};
pub use mrp_core::RunStatus;
pub use persist::PersistSummary;
pub use run::{RunOutcome, run};
pub use standard_cost::{StandardCostSummary, calculate_standard_costs};
pub use undo::{Refusal, RefusalReason, UndoResult, Undone, unfirm_planned_orders};

/// Individual stages for integration tests that interrupt or interleave runs.
///
/// Tests can supply arbitrary results and snapshot metadata. Production callers
/// use [crate::run()] to keep the plan and its snapshot together.
#[cfg(feature = "test-util")]
pub mod test_util {
    pub mod flow;

    pub use crate::control::{
        PublishOutcome, RunHandle, admit, complete_simulation, fail, publish, update_after_extract,
    };
    pub use crate::run::extract_for_run;

    /// Consumes a compact plan using the production writer.
    pub async fn persist_compact(
        pool: &sqlx::PgPool,
        run: &RunHandle,
        result: mrp_core::CompactPlanningResult<'_>,
    ) -> Result<crate::PersistSummary, crate::Error> {
        crate::persist::persist(pool, run, crate::persist::Plan::Compact(result.into())).await
    }

    /// Writes caller-supplied output to exercise ledger checks and rollback.
    pub async fn persist(
        pool: &sqlx::PgPool,
        run: &RunHandle,
        result: &mrp_core::PlanningResult,
    ) -> Result<crate::PersistSummary, crate::Error> {
        crate::persist::persist(pool, run, crate::persist::Plan::Owned(result)).await
    }

    /// Writes one row per statement to exercise batch boundaries on small plans.
    pub async fn persist_one_row_batches(
        pool: &sqlx::PgPool,
        run: &RunHandle,
        result: &mrp_core::PlanningResult,
    ) -> Result<crate::PersistSummary, crate::Error> {
        crate::persist::persist_in_batches(pool, run, crate::persist::Plan::Owned(result), 1).await
    }
}

use rust_decimal::Decimal;
use uuid::Uuid;

/// Convert a nonnegative quantity in a compatible unit before aggregation.
fn base_quantity(quantity: Decimal, conversion_rate: Decimal) -> Result<Decimal, Error> {
    if quantity < Decimal::ZERO || conversion_rate <= Decimal::ZERO {
        return Err(error::quantity());
    }
    quantity
        .checked_mul(conversion_rate)
        .filter(|v| quantity.is_zero() || !v.is_zero())
        .ok_or_else(error::quantity)
}

// checked_mul can reduce scale. Postings and reservations can lose only trailing zeros.
fn exact_base_quantity(quantity: Decimal, rate: Decimal) -> Result<Decimal, Error> {
    let product = base_quantity(quantity, rate)?;
    let mut left = quantity.mantissa();
    let mut right = rate.mantissa();
    for _ in product.scale()..quantity.scale() + rate.scale() {
        for factor in [2, 5] {
            if left % factor == 0 {
                left /= factor;
            } else if right % factor == 0 {
                right /= factor;
            } else {
                return Err(error::quantity());
            }
        }
    }
    Ok(product)
}

// Fields shared by allocation matching, rollover and reservation checks.
#[derive(sqlx::FromRow)]
struct Reservation {
    id: Uuid,
    number: String,
    uom_id: Uuid,
    remaining: Decimal,
    conversion_rate: Option<String>,
    supply_purchase_order_line_release_id: Option<Uuid>,
}

impl Reservation {
    fn invalid_quantity(&self) -> Error {
        self.invalid_quantity_for(self.remaining)
    }

    fn invalid_quantity_for(&self, quantity: Decimal) -> Error {
        error::posting_quantity(format_args!(
            "allocation line {} ({}), quantity {}, uom_id {}, rate {}",
            self.number,
            self.id,
            quantity,
            self.uom_id,
            self.conversion_rate.as_deref().unwrap_or("NULL")
        ))
    }

    // Return the open quantity in base units and the rate for partial withdrawals.
    fn converted(&self) -> Result<(Decimal, Decimal), Error> {
        let rate = self
            .conversion_rate
            .as_deref()
            .ok_or_else(|| error::wrong_allocation_uom(&self.number, self.id, self.uom_id))?;
        let rate = Decimal::from_str_exact(rate).map_err(|_| self.invalid_quantity())?;
        Ok((self.exact_base_quantity(self.remaining, rate)?, rate))
    }

    fn exact_base_quantity(&self, quantity: Decimal, rate: Decimal) -> Result<Decimal, Error> {
        exact_base_quantity(quantity, rate).map_err(|_| self.invalid_quantity_for(quantity))
    }
}

// Process closed releases first, then open releases in FIFO order. The parent
// balance trims the latest releases first. Blanket lines have no cap.
fn reconcile_release(
    qty: Decimal,
    closed: bool,
    unassigned: &mut Decimal,
    residual: &mut Option<Decimal>,
) -> Result<(Decimal, Decimal), Error> {
    let absorbed = (*unassigned).min(qty);
    *unassigned = unassigned
        .checked_sub(absorbed)
        .ok_or_else(error::quantity)?;
    let mut remaining = if closed {
        Decimal::ZERO
    } else {
        qty.checked_sub(absorbed).ok_or_else(error::quantity)?
    };
    if let Some(balance) = residual {
        remaining = remaining.min(*balance);
        *balance = balance.checked_sub(remaining).ok_or_else(error::quantity)?;
    }
    Ok((remaining, absorbed))
}

/// Apply pending migrations from the workspace's migrations directory.
pub async fn migrate(pool: &sqlx::PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    sqlx::migrate!("../../migrations").run(pool).await
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{Decimal, Error, base_quantity};

    // sqlx uses the number as a key. Two files with one number break each database.
    #[test]
    fn each_migration_has_its_own_number() {
        let migrator = sqlx::migrate!("../../migrations");
        let numbers = migrator.iter().map(|migration| migration.version);
        let numbers: BTreeSet<_> = numbers.collect();
        assert_eq!(numbers.len(), migrator.iter().count());
    }

    #[test]
    fn conversion_preserves_fractional_units_and_rejects_overflow() -> Result<(), Error> {
        assert_eq!(base_quantity(Decimal::new(125, 2), 12.into())?, 15.into());
        assert_eq!(base_quantity(Decimal::ZERO, 12.into())?, Decimal::ZERO);
        assert!(base_quantity(Decimal::MAX, 12.into()).is_err_and(|e| e.is_invalid_quantity()));
        Ok(())
    }
}
