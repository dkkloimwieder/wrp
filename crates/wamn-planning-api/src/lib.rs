//! JSON over HTTP for planning data, runs and order actions.
//!
//! The service calls the planning and scheduling libraries. It holds no
//! planning or scheduling logic.

mod actions;
mod clear;
mod costs;
mod demo_catalog;
mod demo_demand;
mod error;
mod forecast_csv;
mod import;
mod read;
mod readable;
mod simulation;
mod tables;

use std::time::Duration;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    http::StatusCode,
    routing::{get, post, put},
};
#[cfg(feature = "test-util")]
pub use clear::clear_groups;
use error::Error;
pub use simulation::{RunEvent, RunObserver};
use sqlx::PgPool;

const EXPORT_SEND_TIMEOUT: Duration = Duration::from_secs(60);
const IMPORT_BYTES: usize = 64 * 1024 * 1024;
const SIMULATION_BYTES: usize = 16 * 1024 * 1024;

/// Builds the service for one database.
///
/// Add a [RunObserver] as an extension to see the warnings and errors of
/// background runs.
pub fn router(pool: PgPool) -> Router {
    routes(pool, read::RUN_ROW_LIMIT, EXPORT_SEND_TIMEOUT)
}

/// Builds the service with a smaller limit for tests of whole reads.
#[cfg(feature = "test-util")]
pub fn router_with_run_limit(pool: PgPool, limit: i64) -> Router {
    routes(pool, limit, EXPORT_SEND_TIMEOUT)
}

/// Builds the service with a shorter send timeout for tests of stalled downloads.
#[cfg(feature = "test-util")]
pub fn router_with_export_timeout(pool: PgPool, timeout: Duration) -> Router {
    routes(pool, read::RUN_ROW_LIMIT, timeout)
}

fn routes(pool: PgPool, limit: i64, timeout: Duration) -> Router {
    let send_timeout = axum::Extension(read::ExportTimeout(timeout));
    let run_limit = axum::Extension(read::RunLimit(limit));
    Router::new()
        .route("/api/openapi.json", get(openapi))
        .route(
            "/api/import",
            post(import::post).layer(DefaultBodyLimit::max(IMPORT_BYTES)),
        )
        .route("/api/clear", post(clear::post))
        .route("/api/setting/capacity", put(actions::capacity))
        .route("/api/setting/holding-cost", put(actions::holding_cost))
        .route("/api/setting/timezone", put(timezone))
        .route(
            "/api/demand-forecast.csv",
            get(forecast_csv::export)
                .post(forecast_csv::upload)
                .layer(DefaultBodyLimit::max(IMPORT_BYTES)),
        )
        .route("/api/mrp/run", post(actions::mrp))
        .route("/api/scheduling/run", post(actions::scheduling))
        .route("/api/mrp/planned-order/firm", post(actions::bulk::firm))
        .route(
            "/api/mrp/firm-planned-order/convert",
            post(actions::bulk::convert),
        )
        .route(
            "/api/mrp/firm-planned-order/unfirm",
            post(actions::bulk::unfirm),
        )
        .route("/api/mrp/planned-order/{id}/firm", post(actions::firm))
        .route(
            "/api/mrp/firm-planned-order/{id}/convert",
            post(actions::convert),
        )
        .route(
            "/api/catalog/item-planning-policy/{item_id}/{site_location_id}",
            put(import::edit::policy).delete(import::edit::delete_policy),
        )
        .route(
            "/api/catalog/item-source",
            post(import::edit::create_source),
        )
        .route(
            "/api/catalog/item-source/{id}",
            put(import::edit::source).delete(import::edit::delete_source),
        )
        .merge(import::single::routes())
        .route("/api/catalog", get(read::catalog))
        .route("/api/operations", get(read::operations))
        .route("/api/mrp", get(read::mrp).layer(run_limit))
        .route("/api/scheduling", get(read::scheduling).layer(run_limit))
        .route("/api/scheduling/summary", get(read::scheduling_summary))
        .route("/api/scheduling/path", get(read::scheduling_path))
        .route("/api/catalog/table/{table}", get(read::catalog_table))
        .route("/api/operations/table/{table}", get(read::operations_table))
        .route("/api/mrp/table/{table}", get(read::mrp_table))
        .route("/api/scheduling/table/{table}", get(read::scheduling_table))
        .route(
            "/api/mrp/export/{table}",
            get(read::mrp_export)
                .post(read::mrp_export)
                .layer(send_timeout),
        )
        .route(
            "/api/scheduling/export/{table}",
            get(read::scheduling_export)
                .post(read::scheduling_export)
                .layer(send_timeout),
        )
        .route(
            "/api/simulation/run",
            post(simulation::run).layer(DefaultBodyLimit::max(SIMULATION_BYTES)),
        )
        .route(
            "/api/simulation/check",
            post(simulation::check).layer(DefaultBodyLimit::max(SIMULATION_BYTES)),
        )
        .route("/api/simulation/setting", get(simulation::settings))
        .route("/api/simulation", get(simulation::list))
        .route(
            "/api/simulation/{id}",
            get(simulation::detail).layer(axum::Extension(simulation::CompletedRuns::default())),
        )
        .route("/api/simulation/{id}/cancel", post(simulation::cancel))
        .route(
            "/api/simulation/{id}/test",
            get(simulation::test_result)
                .post(simulation::test)
                .layer(DefaultBodyLimit::max(SIMULATION_BYTES)),
        )
        .route(
            "/api/simulation/{id}/test/check",
            post(simulation::check_test).layer(DefaultBodyLimit::max(SIMULATION_BYTES)),
        )
        .route("/api/simulation/delete", post(simulation::delete))
        .route(
            "/api/simulation/data-set",
            get(simulation::data_set::list)
                .post(simulation::data_set::post)
                .layer(DefaultBodyLimit::max(SIMULATION_BYTES)),
        )
        .route(
            "/api/simulation/data-set/delete",
            post(simulation::data_set::delete),
        )
        .route("/api/simulation/metric", get(simulation::metric::list))
        .route("/api/simulation/{id}/metric", get(simulation::metric::read))
        .route(
            "/api/simulation/{id}/metric/distribution",
            get(simulation::metric::distribution),
        )
        .route(
            "/api/simulation/{id}/item-check",
            get(simulation::item_check::items),
        )
        .route(
            "/api/simulation/{id}/center-check",
            get(simulation::item_check::centers),
        )
        .route("/api/simulation/table/{table}", get(read::simulation_table))
        .route("/api/demo/catalog", get(demo_catalog::get))
        .route("/api/demo/demand", post(demo_demand::post))
        .route("/api/cost/standard/run", post(costs::run))
        .route("/api/setting/work-center-rate", put(costs::rates))
        .fallback(async || Error::new(StatusCode::NOT_FOUND, "Unknown path."))
        .method_not_allowed_fallback(async || {
            Error::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "This method is not allowed.",
            )
        })
        .with_state(pool)
}

async fn openapi() -> impl axum::response::IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        include_str!("../../../docs/openapi.json"),
    )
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
    wamn_mrp::set_planning_timezone(&pool, &setting.timezone).await?;
    Ok(axum::Json(setting))
}
