//! Snapshot extraction and result persistence for WAMN material requirements planning.

mod error;
pub mod ops;

pub use error::Error;

/// Apply pending migrations from the workspace's migrations directory.
pub async fn migrate(pool: &sqlx::PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    sqlx::migrate!("../../migrations").run(pool).await
}
