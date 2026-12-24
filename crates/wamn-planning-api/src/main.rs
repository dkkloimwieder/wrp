//! Serve the planning API on a local address.

use std::net::SocketAddr;

use anyhow::{Context, Result};
use clap::Parser;
use futures_util::TryStreamExt;
use sqlx::PgPool;
use tokio::net::TcpListener;
use wamn_planning_api::{RunEvent, RunObserver};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// PostgreSQL connection URL.
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    database_url: Option<String>,
    /// Address to listen on. The service has no login.
    #[arg(long, default_value = "127.0.0.1:7820")]
    listen: SocketAddr,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let url = cli
        .database_url
        .context("Set DATABASE_URL or pass --database-url")?;
    let pool = PgPool::connect(&url)
        .await
        .context("Could not connect to PostgreSQL")?;
    // A service that stopped during a simulation left its run in the state running.
    match wamn_sim::fail_lost_runs(&pool).await {
        Ok(runs) => {
            for run in runs {
                eprintln!("Simulation run {run} lost its service and has ended.");
            }
        }
        // All other requests work without the simulation tables.
        Err(error) => eprintln!("Could not check for lost simulation runs: {error}"),
    }
    let listener = TcpListener::bind(cli.listen)
        .await
        .with_context(|| format!("Could not listen on {}", cli.listen))?;
    println!("Listening on http://{}", listener.local_addr()?);
    let observe: RunObserver = |id, event| match event {
        RunEvent::Warning(warning) => eprintln!("Simulation run {id}: {warning}"),
        RunEvent::Failure(error) => {
            eprintln!("Simulation run {id} ended with an error: {error}");
        }
        RunEvent::Canceled => eprintln!("Simulation run {id} was canceled."),
    };
    let app = wamn_planning_api::router(pool).layer(axum::Extension(observe));
    let app = app.layer(axum::middleware::map_response(
        async |response: axum::response::Response| {
            if let Some(error) = response
                .extensions()
                .get::<std::sync::Arc<dyn std::error::Error + Send + Sync>>()
            {
                eprintln!("Request failed: {error}");
            }
            if response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .is_some_and(|v| v == "text/csv; charset=utf-8")
            {
                return response.map(|body| {
                    axum::body::Body::from_stream(
                        body.into_data_stream()
                            .inspect_err(|error| eprintln!("CSV export failed: {error}")),
                    )
                });
            }
            response
        },
    ));
    axum::serve(listener, app).await?;
    Ok(())
}
