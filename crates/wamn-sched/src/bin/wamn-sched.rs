//! Run WAMN production scheduling.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeDelta, Utc};
use clap::{Args, Parser, Subcommand, ValueEnum};
use sched_core::{CapacityMode, Direction, DispatchPolicy, MaterialConstraintMode};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{ExtractOptions, RunKind, RunOptions};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// PostgreSQL connection URL.
    #[arg(long, global = true, env = "DATABASE_URL", hide_env_values = true)]
    database_url: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Schedule production and publish the result unless simulating.
    Run(RunArgs),
}

#[derive(Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
enum Policy {
    Edd,
    PriorityEdd,
    CriticalRatio,
    SetupAwareEdd,
}

#[derive(Args)]
struct RunArgs {
    /// Scheduling instant in RFC 3339 format (defaults to now).
    #[arg(long, value_parser = DateTime::parse_from_rfc3339)]
    as_of: Option<DateTime<chrono::FixedOffset>>,
    /// Number of 86400-second days in the scheduling horizon.
    #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u32).range(1..))]
    horizon_days: u32,
    /// Infinite capacity requires --simulation.
    #[arg(long, default_value = "finite", value_parser = ["finite", "infinite"])]
    capacity_mode: String,
    /// Direction of scheduling.
    #[arg(long, default_value = "forward", value_parser = ["forward", "backward"])]
    direction: String,
    /// Respect material availability.
    #[arg(long, default_value = "on", value_parser = ["on", "off"])]
    material: String,
    /// Dispatch policy for ready operations.
    #[arg(long, value_enum, default_value = "edd")]
    policy: Policy,
    /// Required only for setup_aware_edd.
    #[arg(long)]
    lookahead_seconds: Option<u64>,
    /// MRP run supplying advisory orders and material pegs.
    #[arg(long)]
    mrp_run: Option<Uuid>,
    /// Save a schedule without publishing it.
    #[arg(long)]
    simulation: bool,
}

fn options(args: RunArgs) -> Result<RunOptions> {
    let dispatch_policy = match (args.policy, args.lookahead_seconds) {
        (Policy::Edd, None) => DispatchPolicy::Edd,
        (Policy::PriorityEdd, None) => DispatchPolicy::PriorityEdd,
        (Policy::CriticalRatio, None) => DispatchPolicy::CriticalRatio,
        (Policy::SetupAwareEdd, Some(lookahead_seconds)) => {
            DispatchPolicy::SetupAwareEdd { lookahead_seconds }
        }
        (Policy::SetupAwareEdd, None) => {
            bail!("--policy setup_aware_edd requires --lookahead-seconds")
        }
        (_, Some(_)) => bail!("--lookahead-seconds requires --policy setup_aware_edd"),
    };
    let as_of_at = args.as_of.map_or_else(Utc::now, |t| t.to_utc());
    let horizon_end_at = TimeDelta::try_days(i64::from(args.horizon_days))
        .and_then(|span| as_of_at.checked_add_signed(span))
        .context("Scheduling horizon exceeds the supported date range")?;
    Ok(RunOptions {
        kind: if args.simulation {
            RunKind::Simulation
        } else {
            RunKind::Authoritative
        },
        extract: ExtractOptions {
            as_of_at,
            horizon_end_at,
            capacity_mode: if args.capacity_mode == "infinite" {
                CapacityMode::Infinite
            } else {
                CapacityMode::Finite
            },
            direction: if args.direction == "backward" {
                Direction::Backward
            } else {
                Direction::Forward
            },
            material_mode: if args.material == "off" {
                MaterialConstraintMode::Off
            } else {
                MaterialConstraintMode::On
            },
            dispatch_policy,
            mrp_run_id: args.mrp_run,
        },
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let Command::Run(args) = cli.command;
    let options = options(args)?;
    let url = cli
        .database_url
        .context("Set DATABASE_URL or pass --database-url")?;
    let pool = PgPool::connect(&url)
        .await
        .context("Could not connect to PostgreSQL")?;
    let result = wamn_sched::run(&pool, &options).await?;
    let status = format!("{:?}", result.status).to_ascii_lowercase();
    println!(
        "Run {}  status {status}  admission {}",
        result.run_id, result.admission_seq
    );
    let counts = result.counts;
    println!(
        "Operations {}  Bookings {}  Load rows {}  Exceptions {}  Work orders {}  Warnings {}",
        counts.operations,
        counts.bookings,
        counts.load_rows,
        counts.exceptions,
        counts.work_orders,
        result.warnings.len()
    );
    for warning in result.warnings {
        println!("Warning  {warning}");
    }
    Ok(())
}
