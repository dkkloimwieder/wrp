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
    /// Wall time of its calculation divided by the replans that it really calculated.
    pub seconds_per_replan: Decimal,
    /// The threads of its calculation.
    pub threads: u32,
}

impl Speed {
    /// Returns the expected seconds for this number of replans, rounded up.
    ///
    /// Count only the replans that every trial makes. Days after the counted ones can add
    /// time. Another catalog or another number of threads makes the answer wrong.
    #[must_use]
    pub fn seconds(&self, replans: u64) -> Option<u64> {
        let seconds = self.seconds_per_replan.checked_mul(replans.into())?;
        u64::try_from(seconds.ceil()).ok()
    }
}

/// Returns the speed of the last completed run of this engine version.
///
/// Absent without such a run. A run from before the measurement does not count.
///
/// # Errors
///
/// Returns an error for a database failure.
pub async fn last_speed(pool: &PgPool) -> Result<Option<Speed>, Error> {
    let row: Option<(Uuid, Decimal, i32)> = sqlx::query_as(
        "SELECT id, seconds_per_replan, coalesce((settings->>'threads')::integer, 1)
         FROM sim_run
         WHERE status = 'completed' AND engine_version = $1 AND seconds_per_replan IS NOT NULL
         ORDER BY completed_at DESC, id DESC LIMIT 1",
    )
    .bind(env!("CARGO_PKG_VERSION"))
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(run_id, seconds_per_replan, threads)| Speed {
        run_id,
        seconds_per_replan,
        threads: threads.unsigned_abs(),
    }))
}
