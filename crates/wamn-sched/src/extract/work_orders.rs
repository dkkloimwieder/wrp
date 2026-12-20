use sqlx::PgConnection;

use super::{Clock, Extracted, Orders};
use crate::Error;

/// Load open work orders, their remaining operations and apply baselines (S5, S8, S13–S16).
pub(super) async fn load(
    _db: &mut PgConnection,
    _clock: Clock,
    _orders: &mut Orders,
    _data: &mut Extracted,
) -> Result<(), Error> {
    Ok(())
}
