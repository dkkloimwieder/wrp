use sqlx::PgConnection;
use uuid::Uuid;

use super::{Clock, Extracted, Orders};
use crate::Error;

/// Resolve pegs into readiness and precedence for operations yet to start (U4, S24–S27).
pub(super) async fn load(
    _db: &mut PgConnection,
    _clock: Clock,
    _mrp_run_id: Uuid,
    _orders: &mut Orders,
    _data: &mut Extracted,
) -> Result<(), Error> {
    Ok(())
}
