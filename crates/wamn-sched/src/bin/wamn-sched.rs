//! Run WAMN production scheduling.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeDelta, Utc};
use clap::{Args, Parser, Subcommand, ValueEnum};
use sched_core::{CapacityMode, Direction, MaterialConstraintMode, PriorityPolicy};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{ExtractOptions, RunOptions, RunType};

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
    DueDate,
    PriorityDueDate,
    CriticalRatio,
    LatestStart,
    SetupAwareDueDate,
}

#[derive(Clone, Copy, ValueEnum)]
enum MaterialScope {
    /// Each operation waits for its own parts.
    Operation,
    /// The first operation of an unstarted job waits for all parts.
    Order,
}

#[derive(Args)]
struct RunArgs {
    /// Scheduling instant in RFC 3339 format (defaults to now).
    #[arg(long, value_parser = DateTime::parse_from_rfc3339)]
    snapshot_at: Option<DateTime<chrono::FixedOffset>>,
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
    /// Wait for parts at each operation or for all parts before the job starts.
    /// Order requires --material on.
    #[arg(long, value_enum, default_value = "operation")]
    material_scope: MaterialScope,
    /// Share free units or keep every MRP assignment.
    #[arg(long,value_parser=["shared","fixed"])]
    supply_links: Option<String>,
    /// Allow planned and firm planned orders to start this many calendar days early.
    /// Use -1 for no release date limit. Early starts require --material on.
    #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
    max_days_early: i32,
    /// Priority policy for ready operations.
    #[arg(long, value_enum, default_value = "due_date")]
    priority_policy: Policy,
    /// Required only for setup_aware_due_date.
    #[arg(long)]
    lookahead_s: Option<u64>,
    /// Fail the run on the first error in an order or a transfer.
    #[arg(long)]
    fail_fast: bool,
    /// MRP run supplying advisory orders and material pegs.
    #[arg(long)]
    mrp_run: Option<Uuid>,
    /// Save a schedule without publishing it.
    #[arg(long)]
    simulation: bool,
}

fn options(args: RunArgs) -> Result<RunOptions> {
    let priority_policy = match (args.priority_policy, args.lookahead_s) {
        (Policy::DueDate, None) => PriorityPolicy::DueDate,
        (Policy::PriorityDueDate, None) => PriorityPolicy::PriorityDueDate,
        (Policy::CriticalRatio, None) => PriorityPolicy::CriticalRatio,
        (Policy::LatestStart, None) => PriorityPolicy::LatestStart,
        (Policy::SetupAwareDueDate, Some(lookahead_s)) => {
            PriorityPolicy::SetupAwareDueDate { lookahead_s }
        }
        (Policy::SetupAwareDueDate, None) => {
            bail!("--priority-policy setup_aware_due_date requires --lookahead-s")
        }
        (_, Some(_)) => bail!("--lookahead-s requires --priority-policy setup_aware_due_date"),
    };
    let snapshot_at = args.snapshot_at.map_or_else(Utc::now, |t| t.to_utc());
    let horizon_end_at = TimeDelta::try_days(i64::from(args.horizon_days))
        .and_then(|span| snapshot_at.checked_add_signed(span))
        .context("Scheduling horizon exceeds the supported date range")?;
    Ok(RunOptions {
        run_type: if args.simulation {
            RunType::Simulation
        } else {
            RunType::Authoritative
        },
        extract: ExtractOptions {
            snapshot_at,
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
            material_scope: match args.material_scope {
                MaterialScope::Operation => wamn_sched::MaterialScope::Operation,
                MaterialScope::Order => wamn_sched::MaterialScope::Order,
            },
            max_days_early: args.max_days_early,
            supply_links: args.supply_links.as_deref().map(|v| {
                if v == "fixed" {
                    sched_core::shared::SupplyLinks::Fixed
                } else {
                    sched_core::shared::SupplyLinks::Shared
                }
            }),
            priority_policy,
            fail_fast: args.fail_fast,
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
    println!("Firmed orders {}", result.firmed_orders);
    let counts = result.counts;
    println!(
        "Operations {}  Bookings {}  Load rows {}  Exceptions {}  Orders {}  Warnings {}",
        counts.operations,
        counts.bookings,
        counts.load_rows,
        counts.exceptions,
        counts.orders,
        result.warnings.len()
    );
    println!(
        "Transfers {}  Late transfers {}",
        counts.transfers, counts.late_transfers
    );
    for warning in result.warnings {
        println!("Warning  {warning}");
    }
    Ok(())
}
