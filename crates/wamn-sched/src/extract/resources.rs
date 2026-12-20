use sched_core::SchedulingSnapshot;
use sqlx::PgConnection;

use super::Clock;
use crate::Error;

/// Load resources, groups, capabilities and setup matrices (S4, S5, S18, S19).
pub(super) async fn load(
    _db: &mut PgConnection,
    _clock: Clock,
    _snapshot: &mut SchedulingSnapshot,
) -> Result<(), Error> {
    Ok(())
}
