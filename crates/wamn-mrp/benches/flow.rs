//! Plan, firm, convert and replan in a disposable database.

use std::env;

use anyhow::{Context, Result, bail, ensure};
use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};
use uuid::Uuid;
use wamn_mrp::{migrate, test_util::flow};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let families = match env::var("MRP_BENCH_FAMILIES") {
        Ok(value) => value.parse::<i32>().context("Invalid MRP_BENCH_FAMILIES")?,
        Err(env::VarError::NotPresent) => 500,
        Err(error) => return Err(error.into()),
    };
    ensure!(families > 0, "MRP_BENCH_FAMILIES must be positive");
    let selection = match env::var("MRP_BENCH_WORKLOAD") {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => "pipeline".into(),
        Err(error) => return Err(error.into()),
    };
    let workload = match selection.as_str() {
        "pipeline" => flow::Workload::Pipeline,
        "mixed" => flow::Workload::Mixed,
        _ => bail!("Invalid MRP_BENCH_WORKLOAD {selection:?}, expected pipeline or mixed"),
    };
    let server: PgConnectOptions = env::var("DATABASE_URL")
        .context("Set DATABASE_URL")?
        .parse()?;
    let mut admin = PgConnection::connect_with(&server.clone().database("postgres")).await?;
    // Only the generated hexadecimal UUID enters these SQL identifiers.
    let name = format!("mrp_flow_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut admin)
        .await?;
    println!("database={name} families={families} workload={selection}");

    // Join before propagating errors so the database is dropped even after a panic.
    let result = tokio::spawn(benchmark(
        server.database(&name),
        name.clone(),
        families,
        workload,
    ))
    .await;
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
        .execute(&mut admin)
        .await
        .with_context(|| format!("Could not drop {name}"))?;
    result?
}

async fn benchmark(
    connection: PgConnectOptions,
    name: String,
    families: i32,
    workload: flow::Workload,
) -> Result<()> {
    let pool = PgPool::connect_with(connection).await?;
    let actual: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await?;
    ensure!(
        actual == name,
        "Expected scratch database {name}, got {actual}"
    );
    migrate(&pool).await?;
    let report = flow::run(&pool, families, workload).await?;
    println!("{}", report.details);
    pool.close().await;
    ensure!(report.passed, "Flow checks failed");
    Ok(())
}
