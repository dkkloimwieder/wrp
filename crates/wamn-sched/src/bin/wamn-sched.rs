//! Run WAMN production scheduling.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeDelta, Utc};
use clap::{Args, Parser, Subcommand, ValueEnum};
use sched_core::{CapacityMode, Direction, MaterialConstraintMode, PriorityPolicy};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{AssignScope, ExtractOptions, RunOptions, RunType, SkipReason};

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
    /// Write a published schedule's planned dates to eligible work orders.
    Apply {
        run_id: Uuid,
        /// Reject the entire apply if any work order has changed.
        #[arg(long)]
        strict: bool,
    },
    /// Create production assignments from the applied schedule.
    Assign {
        run_id: Uuid,
        /// Limit assignments to these work orders. Repeat for each order.
        #[arg(long = "work-order")]
        work_orders: Vec<Uuid>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
enum Policy {
    DueDate,
    PriorityDueDate,
    CriticalRatio,
    SetupAwareDueDate,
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
    /// Priority policy for ready operations.
    #[arg(long, value_enum, default_value = "due_date")]
    priority_policy: Policy,
    /// Required only for setup_aware_due_date.
    #[arg(long)]
    lookahead_s: Option<u64>,
    /// Fail the run on the first order error.
    #[arg(long)]
    fail_fast: bool,
    /// Skip automatic freezing inside site time fences.
    #[arg(long)]
    ignore_frozen_time_fence: bool,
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
            priority_policy,
            fail_fast: args.fail_fast,
            respect_frozen_time_fence: !args.ignore_frozen_time_fence,
            mrp_run_id: args.mrp_run,
        },
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Run(args) => {
            let options = options(args)?;
            let pool = connect(cli.database_url).await?;
            run(&pool, &options).await
        }
        Command::Apply { run_id, strict } => {
            let pool = connect(cli.database_url).await?;
            let summary = wamn_sched::apply_schedule(&pool, run_id, strict).await?;
            println!(
                "Applied orders {}  Operations {}  Skipped orders {}",
                summary.applied_orders,
                summary.applied_operations,
                summary.skipped.len()
            );
            for order in summary.skipped {
                let reason = match order.reason {
                    SkipReason::Changed => "changed",
                    SkipReason::Unscheduled => "unscheduled",
                };
                println!("Skipped  {}  {reason}", order.durable_key);
            }
            Ok(())
        }
        Command::Assign {
            run_id,
            work_orders,
        } => {
            let pool = connect(cli.database_url).await?;
            let scope = if work_orders.is_empty() {
                AssignScope::All
            } else {
                AssignScope::WorkOrders(work_orders)
            };
            let summary = wamn_sched::assign_schedule(&pool, run_id, &scope).await?;
            println!(
                "Assignments {}  Operations {}  Skipped operations {}",
                summary.assignments, summary.operations, summary.skipped_operations
            );
            Ok(())
        }
    }
}

async fn connect(database_url: Option<String>) -> Result<PgPool> {
    let url = database_url.context("Set DATABASE_URL or pass --database-url")?;
    PgPool::connect(&url)
        .await
        .context("Could not connect to PostgreSQL")
}

async fn run(pool: &PgPool, options: &RunOptions) -> Result<()> {
    let result = wamn_sched::run(pool, options).await?;
    let status = format!("{:?}", result.status).to_ascii_lowercase();
    println!(
        "Run {}  status {status}  admission {}",
        result.run_id, result.admission_seq
    );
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
    for warning in result.warnings {
        println!("Warning  {warning}");
    }
    Ok(())
}
