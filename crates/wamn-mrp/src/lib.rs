//! Snapshot extraction and result persistence for WAMN material requirements planning.

pub mod accept;
mod control;
pub mod convert;
mod error;
pub mod extract;
pub mod ops;
pub mod persist;
mod run;
pub mod snapshot_file;

pub use accept::{Commitment, accept_proposal};
pub use control::{RunKind, RunOptions, set_planning_timezone};
pub use convert::{ConvertedOrder, convert_commitment};
pub use error::Error;
pub use extract::{ExtractOptions, Extracted, extract};
pub use mrp_core::RunStatus;
pub use persist::PersistSummary;
pub use run::{RunOutcome, run};

/// Individual stages for integration tests that interrupt or interleave runs.
///
/// Tests can supply arbitrary results and snapshot metadata. Production callers
/// use [crate::run()] to keep the plan and its snapshot together.
#[cfg(feature = "test-util")]
pub mod test_util {
    pub use crate::control::{
        PublishOutcome, RunHandle, admit, complete_simulation, fail, publish, update_after_extract,
    };
    pub use crate::run::extract_for_run;

    /// Writes caller-supplied output to exercise ledger checks and rollback.
    pub async fn persist(
        pool: &sqlx::PgPool,
        run: &RunHandle,
        result: &mrp_core::PlanningResult,
    ) -> Result<crate::PersistSummary, crate::Error> {
        crate::persist::persist(pool, run, result).await
    }
}

use rust_decimal::Decimal;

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
    use super::{Decimal, Error, base_quantity};

    #[test]
    fn conversion_preserves_fractional_units_and_rejects_overflow() -> Result<(), Error> {
        assert_eq!(base_quantity(Decimal::new(125, 2), 12.into())?, 15.into());
        assert_eq!(base_quantity(Decimal::ZERO, 12.into())?, Decimal::ZERO);
        assert!(base_quantity(Decimal::MAX, 12.into()).is_err_and(|e| e.is_invalid_quantity()));
        Ok(())
    }
}
