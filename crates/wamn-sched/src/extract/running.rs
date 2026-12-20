use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Clock, Extracted, Orders, RunningOperation};
use crate::Error;

/// Select the earliest open execution per open work order operation (S13, S21).
pub(super) async fn load(
    _db: &mut PgConnection,
    _as_of_at: DateTime<Utc>,
) -> Result<BTreeMap<Uuid, RunningOperation>, Error> {
    Ok(BTreeMap::new())
}

/// Pin actual resources and elapsed work with no material wait (S22, S23, U4, U5).
pub(super) async fn pin(
    _db: &mut PgConnection,
    _clock: Clock,
    _orders: &mut Orders,
    _data: &mut Extracted,
) -> Result<(), Error> {
    Ok(())
}
