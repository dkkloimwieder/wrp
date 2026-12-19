//! Snapshot extraction and result persistence for WAMN material requirements planning.

pub mod accept;
pub mod control;
pub mod convert;
mod error;
pub mod extract;
pub mod ops;
pub mod persist;
pub mod run;
pub mod snapshot_file;

pub use accept::{Commitment, accept_proposal};
pub use control::{
    PublishOutcome, RunHandle, RunKind, RunOptions, admit, complete_simulation, fail, publish,
    set_planning_timezone, update_after_extract,
};
pub use convert::{ConvertedOrder, convert_commitment};
pub use error::Error;
pub use extract::{ExtractOptions, Extracted, extract};
pub use mrp_core::RunStatus;
pub use persist::{PersistSummary, persist};
pub use run::{RunOutcome, run};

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
