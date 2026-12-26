use std::time::Duration;

use sqlx::PgPool;
use tokio::time::sleep;

/// Time between two questions whether a clear waits.
const QUESTION_INTERVAL: Duration = Duration::from_secs(1);

/// Returns as soon as a clear waits for the reads of start data.
///
/// A check of a simulation can read for more than half a minute, and no row names it. So it
/// gives way. Only a clear takes the exclusive lock on `mrp_run`.
pub(crate) async fn requested(pool: &PgPool) {
    loop {
        sleep(QUESTION_INTERVAL).await;
        let waits: sqlx::Result<bool> = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT FROM pg_locks WHERE NOT granted AND mode = 'AccessExclusiveLock'
                    AND relation = 'mrp_run'::regclass
                    AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
        )
        .fetch_one(pool)
        .await;
        // The check itself reports a lost database.
        if waits.unwrap_or(false) {
            return;
        }
    }
}
