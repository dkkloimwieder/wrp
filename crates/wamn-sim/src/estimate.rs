//! The speed of earlier runs, for an estimate before a start.

use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;

use crate::Error;

/// The speed of a completed run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Speed {
    /// The run that was measured.
    pub run_id: Uuid,
    /// Wall time of its calculation divided by its replans.
    pub seconds_per_replan: Decimal,
    /// The threads of its calculation.
    pub threads: u32,
}

/// Returns the speed of the last completed run of this engine version.
///
/// Nothing calls it yet, and the answer is always that no run is known.
///
/// # Errors
///
/// Returns an error for a database failure.
#[expect(unused_variables, reason = "the estimate is not built yet")]
pub async fn last_speed(pool: &PgPool) -> Result<Option<Speed>, Error> {
    Ok(None)
}
