use sqlx::PgConnection;
use uuid::Uuid;

use super::{Clock, Extracted, Orders};
use crate::Error;

/// Append firmed work commitments and unclaimed planned work orders (S5, S15, S20).
pub(super) async fn load(
    _db: &mut PgConnection,
    _clock: Clock,
    _mrp_run_id: Uuid,
    _orders: &mut Orders,
    _data: &mut Extracted,
) -> Result<(), Error> {
    Ok(())
}
