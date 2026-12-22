//! JSON over HTTP for planning data, runs and order actions.
//!
//! The service calls the planning and scheduling libraries. It holds no
//! planning or scheduling logic.

use axum::Router;
use sqlx::PgPool;

/// Builds the service for one database.
pub fn router(pool: PgPool) -> Router {
    Router::new().with_state(pool)
}
