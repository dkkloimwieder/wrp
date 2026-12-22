//! JSON over HTTP for planning data, runs and order actions.
//!
//! The service calls the planning and scheduling libraries. It holds no
//! planning or scheduling logic.

mod demo_catalog;
mod demo_demand;
mod error;
mod forecast_csv;
mod import;
mod read;
mod tables;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    http::StatusCode,
    routing::{get, post, put},
};
use error::Error;
use sqlx::PgPool;

const IMPORT_BYTES: usize = 64 * 1024 * 1024;

/// Builds the service for one database.
pub fn router(pool: PgPool) -> Router {
    Router::new()
        .route(
            "/api/import",
            post(import::post).layer(DefaultBodyLimit::max(IMPORT_BYTES)),
        )
        .route("/api/setting/timezone", put(timezone))
        .route(
            "/api/demand-forecast.csv",
            get(forecast_csv::export)
                .post(forecast_csv::upload)
                .layer(DefaultBodyLimit::max(IMPORT_BYTES)),
        )
        .route("/api/catalog", get(read::catalog))
        .route("/api/operations", get(read::operations))
        .route("/api/mrp", get(read::mrp))
        .route("/api/scheduling", get(read::scheduling))
        .route("/api/demo/catalog", get(demo_catalog::get))
        .route("/api/demo/demand", post(demo_demand::post))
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

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Timezone {
    timezone: String,
}

async fn timezone(
    axum::extract::State(pool): axum::extract::State<PgPool>,
    error::JsonBody(setting): error::JsonBody<Timezone>,
) -> Result<axum::Json<Timezone>, Error> {
    wamn_mrp::set_planning_timezone(&pool, &setting.timezone)
        .await
        .map_err(|error| {
            if error.is_invalid_timezone() {
                Error::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_data",
                    error.to_string(),
                )
            } else if error.is_run_in_progress() {
                Error::new(StatusCode::CONFLICT, "run_in_progress", error.to_string())
            } else {
                Error::internal()
            }
        })?;
    Ok(axum::Json(setting))
}
