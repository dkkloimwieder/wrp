//! Run and inspect WAMN material requirements planning.

#[path = "wamn-mrp/seed.rs"]
mod seed;
#[path = "wamn-mrp/show.rs"]
mod show;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use clap::{Args, Parser, Subcommand};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::{ConvertOptions, ExtractOptions, RunKind, RunOptions};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// PostgreSQL connection URL.
    #[arg(long, global = true, env = "DATABASE_URL", hide_env_values = true)]
    database_url: Option<String>,
    /// PostgreSQL planning timezone. Use the same timezone for every command on one database.
    #[arg(long, global = true, env = "WAMN_MRP_TIMEZONE", default_value = "UTC")]
    timezone: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Apply pending database migrations.
    Migrate,
    /// Load a two-site example into a migrated database with no items.
    SeedDemo {
        /// First planning day (YYYY-MM-DD, defaults to today in UTC).
        #[arg(long)]
        as_of: Option<NaiveDate>,
    },
    /// Plan all sites and attempt to publish the result.
    Run(PlanArgs),
    /// Plan without changing the authoritative run.
    Simulate {
        #[command(flatten)]
        plan: PlanArgs,
        /// Limit the simulation to one subsidiary UUID.
        #[arg(long)]
        subsidiary: Option<Uuid>,
    },
    /// Show proposals, requirement coverage and actions.
    Show {
        /// Run UUID (defaults to the authoritative run).
        #[arg(long)]
        run: Option<Uuid>,
    },
    /// Firm a proposal from the authoritative run.
    Accept { proposal_id: Uuid },
    /// Create or retrieve the operational order for a commitment.
    Convert { commitment_id: Uuid },
}

#[derive(Args)]
struct PlanArgs {
    /// Planning instant in RFC 3339 format (defaults to now).
    #[arg(long, value_parser = DateTime::parse_from_rfc3339)]
    snapshot_at: Option<DateTime<chrono::FixedOffset>>,
    /// Number of days in the display horizon.
    #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u32).range(1..))]
    horizon_days: u32,
    /// Write a new snapshot document at this path.
    #[arg(long)]
    snapshot_file: Option<String>,
}

async fn plan(
    pool: &PgPool,
    args: PlanArgs,
    timezone: String,
    kind: RunKind,
    subsidiary: Option<Uuid>,
) -> Result<()> {
    let instant = args.snapshot_at.map_or_else(Utc::now, |t| t.to_utc());
    let options = RunOptions {
        kind,
        extract: ExtractOptions {
            timezone,
            display_horizon_days: args.horizon_days,
            scope_subsidiary_id: subsidiary,
            ..ExtractOptions::new(instant)
        },
        snapshot_uri: args.snapshot_file,
    };
    let result = wamn_mrp::run(pool, &options).await?;
    let status = format!("{:?}", result.status).to_ascii_lowercase();
    println!(
        "Run {}  status {status}  admission {}",
        result.run_id, result.admission_seq
    );
    let counts = result.counts;
    println!(
        "Proposals {}  Requirements {}  Pegs {}  Actions {}  Warnings {}",
        counts.planned_orders,
        counts.requirements,
        counts.peggings,
        counts.actions,
        result.warnings.len()
    );
    for warning in result.warnings {
        println!("Warning  {warning}");
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let url = cli
        .database_url
        .context("Set DATABASE_URL or pass --database-url")?;
    let pool = PgPool::connect(&url)
        .await
        .context("Could not connect to PostgreSQL")?;
    match cli.command {
        Command::Migrate => {
            wamn_mrp::migrate(&pool).await?;
            println!("Database migrations are up to date.");
        }
        Command::SeedDemo { as_of } => {
            let date = as_of.unwrap_or_else(|| Utc::now().date_naive());
            seed::load(&pool, date).await?;
            println!("Loaded the two-site demo for {date}.");
        }
        Command::Run(args) => plan(&pool, args, cli.timezone, RunKind::Authoritative, None).await?,
        Command::Simulate {
            plan: args,
            subsidiary,
        } => {
            plan(&pool, args, cli.timezone, RunKind::Simulation, subsidiary).await?;
        }
        Command::Show { run } => show::display(&pool, run).await?,
        Command::Accept { proposal_id } => {
            let c = wamn_mrp::accept_proposal(&pool, proposal_id).await?;
            println!("Commitment {}  created {}", c.id, c.created);
        }
        Command::Convert { commitment_id } => {
            let options = ConvertOptions {
                timezone: cli.timezone,
            };
            let order = wamn_mrp::convert_commitment(&pool, commitment_id, &options).await?;
            let kind = format!("{:?}", order.order_type).to_ascii_lowercase();
            println!(
                "Order {}  type {kind}  created {}",
                order.order_id, order.created
            );
        }
    }
    Ok(())
}
