//! JSON over HTTP for planning data, runs and order actions.
//!
//! The service calls the planning and scheduling libraries. It holds no
//! planning or scheduling logic.

mod error;
mod read;
mod tables;

use axum::{Router, http::StatusCode, routing::get};
use error::Error;
use sqlx::PgPool;

/// Builds the service for one database.
pub fn router(pool: PgPool) -> Router {
    Router::new()
        .route("/api/catalog", get(read::catalog))
        .route("/api/operations", get(read::operations))
        .route("/api/mrp", get(read::mrp))
        .route("/api/scheduling", get(read::scheduling))
        .fallback(async || Error::new(StatusCode::NOT_FOUND, "not_found", "Unknown path."))
        .method_not_allowed_fallback(async || {
            Error::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "This method is not allowed.",
            )
        })
        .with_state(pool)
}
