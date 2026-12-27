//! The speed of earlier runs, for an estimate before a start.

use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;

use crate::Error;

/// Work of an MRP run with its schedule, in tenths of a unit.
///
/// The time of a run is measured for one unit, so two runs with other intervals can be
/// compared.
pub(crate) const PLAN_TENTHS: u64 = 10;
/// Work of a schedule without an MRP run, in tenths of a unit. It is measured with 500 lines.
pub(crate) const SCHEDULE_TENTHS: u64 = 4;

/// Returns the units of work of these schedules. Some of them come with an MRP run.
pub(crate) fn units(schedules: u64, mrp_runs: u64) -> Decimal {
    let alone = schedules.saturating_sub(mrp_runs);
    let tenth = Decimal::new(1, 1);
    Decimal::from(mrp_runs) * (Decimal::from(PLAN_TENTHS) * tenth)
        + Decimal::from(alone) * (Decimal::from(SCHEDULE_TENTHS) * tenth)
}

/// The speed of a completed run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Speed {
    /// The run that was measured.
    pub run_id: Uuid,
    /// Wall time of its calculation divided by the units that it really calculated. A unit is
    /// an MRP run with its schedule, and a schedule alone is 0.4 units.
    pub seconds_per_replan: Decimal,
    /// The threads of its calculation.
    pub threads: u32,
}

impl Speed {
    /// Returns the expected seconds for this number of units, rounded up.
    ///
    /// Count only the units that every trial makes. Days after the counted ones can add
    /// time. Another catalog or another number of threads makes the answer wrong.
    #[must_use]
    pub fn seconds(&self, units: Decimal) -> Option<u64> {
        let seconds = self.seconds_per_replan.checked_mul(units)?;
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
    speed(pool, None).await
}

/// Returns the speed of this run, or that of the last completed run if it has none.
pub(crate) async fn speed(pool: &PgPool, run: Option<Uuid>) -> Result<Option<Speed>, Error> {
    let row: Option<(Uuid, Decimal, i32)> = sqlx::query_as(
        "SELECT id, seconds_per_replan, coalesce((settings->>'threads')::integer, 1)
         FROM sim_run
         WHERE status = 'completed' AND engine_version = $1 AND seconds_per_replan IS NOT NULL
         ORDER BY id IS NOT DISTINCT FROM $2 DESC, completed_at DESC, id DESC LIMIT 1",
    )
    .bind(env!("CARGO_PKG_VERSION"))
    .bind(run)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(run_id, seconds_per_replan, threads)| Speed {
        run_id,
        seconds_per_replan,
        threads: threads.unsigned_abs(),
    }))
}
