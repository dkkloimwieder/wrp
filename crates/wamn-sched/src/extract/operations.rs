use sched_core::{SchedOperation, SchedOrder};
use sqlx::PgConnection;

use super::{Clock, Orders};
use crate::Error;

/// Build route operations with durations, policies and resource requirements (S13–S20).
#[expect(
    dead_code,
    reason = "The work order and advisory loaders will share this route loader."
)]
pub(super) async fn load(
    _db: &mut PgConnection,
    _clock: Clock,
    _order: &SchedOrder,
    _orders: &Orders,
) -> Result<Vec<SchedOperation>, Error> {
    Ok(Vec::new())
}
