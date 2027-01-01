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
use wamn_mrp::{CombineDays, ExtractOptions, RunOptions, RunType};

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
    /// Firm work starting within this many days, or all scheduled work.
    SetFirmWindowDays { days: String },
    /// Choose the preferred date of a sale.
    SetSalesDate {
        #[arg(value_parser=["promised","requested"])]
        date: String,
    },
    /// Choose how schedules use MRP assignments.
    SetSupplyLinks {
        #[arg(value_parser=["shared","fixed"])]
        links: String,
    },
    /// Set the tolerance for late open orders. Omit days to count all orders.
    SetOpenOrderToleranceDays { days: Option<i32> },
    /// Plan capacity by day or week.
    SetCapacityPeriodDays { days: i32 },
    /// Start grouping on fixed dates or the first need.
    SetCombineStart { start: String },
    /// Apply pending database migrations.
    Migrate,
    /// Set the database planning timezone using a PostgreSQL timezone name.
    SetTimezone { name: String },
    /// Limit planned orders plus requirements. Pass "none" to clear the limit.
    SetMaxPlanRows { limit: String },
    /// Combine needs within this many calendar days for items that can only be made.
    ///
    /// Pass "item" to use the planning policy of each item.
    SetCombineDays {
        #[arg(value_name = "DAYS|item", value_parser = combine_days)]
        days: CombineDays,
    },
    /// Load a two-site example into a migrated database with no items.
    SeedDemo {
        /// First planning day (YYYY-MM-DD, defaults to today in UTC).
        #[arg(long)]
        snapshot_date: Option<NaiveDate>,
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
    /// Show a run's planned orders, coverage and actions, or inspect one firm planned order.
    Show {
        /// Run UUID (defaults to the authoritative run).
        #[arg(long)]
        run: Option<Uuid>,
        /// Show the firm planned order with this UUID and its original snapshot.
        #[arg(long, conflicts_with = "run")]
        firm_planned_order: Option<Uuid>,
    },
    /// Firm a planned order from the authoritative snapshot without rechecking live demand.
    ///
    /// Run planning again to see changes since publication. A retry returns
    /// the same firm planned order even after a newer publication.
    Firm { planned_order_id: Uuid },
    /// Create or retrieve the operational order for a firm planned order.
    Convert { firm_planned_order_id: Uuid },
    /// Calculate and store the standard cost of every item and site.
    StandardCost {
        /// Date for sources and BOM revisions (YYYY-MM-DD, defaults to today in the planning time zone).
        #[arg(long)]
        date: Option<NaiveDate>,
    },
}

#[derive(Args)]
struct PlanArgs {
    /// Planning instant in RFC 3339 format (defaults to now).
    #[arg(long, value_parser = DateTime::parse_from_rfc3339)]
    snapshot_at: Option<DateTime<chrono::FixedOffset>>,
    /// Number of days in the display horizon.
    #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u32).range(1..))]
    horizon_days: u32,
    /// Override the system capacity setting for this run.
    #[arg(long, value_parser = ["on", "off"])]
    capacity: Option<String>,
    /// Override the system setting that combines the needs of made items.
    ///
    /// Pass a number of calendar days, or "item" to use the policy of each item.
    #[arg(long, value_name = "DAYS|item", value_parser = combine_days)]
    combine_days: Option<CombineDays>,
    /// Write a new snapshot document at this path.
    #[arg(long)]
    snapshot_file: Option<String>,
}

fn combine_days(text: &str) -> Result<CombineDays, String> {
    if text == "item" {
        return Ok(CombineDays::Item);
    }
    // The database stores a 32-bit integer.
    text.parse::<u32>()
        .ok()
        .filter(|&days| i32::try_from(days).is_ok())
        .map(CombineDays::Days)
        .ok_or_else(|| format!("use an integer between 0 and {} or item", i32::MAX))
}

async fn plan(
    pool: &PgPool,
    args: PlanArgs,
    run_type: RunType,
    subsidiary: Option<Uuid>,
) -> Result<()> {
    let instant = args.snapshot_at.map_or_else(Utc::now, |t| t.to_utc());
    let options = RunOptions {
        run_type,
        extract: ExtractOptions {
            plan_capacity: args.capacity.map(|value| value == "on"),
            combine_days: args.combine_days,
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
        "Planned orders {}  Requirements {}  Pegs {}  Actions {}  Warnings {}",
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
        Command::SeedDemo { snapshot_date } => {
            let date = snapshot_date.unwrap_or_else(|| Utc::now().date_naive());
            seed::load(&pool, date).await?;
            println!("Loaded the two-site demo for {date}.");
        }
        Command::SetTimezone { name } => {
            wamn_mrp::set_planning_timezone(&pool, &name).await?;
            println!("Planning timezone  {name}");
        }
        Command::SetMaxPlanRows { limit } => {
            let rows = if limit == "none" {
                None
            } else {
                Some(
                    limit
                        .parse::<i64>()
                        .ok()
                        .filter(|&n| n >= 1)
                        .context("Use a positive integer or none for max_plan_rows")?,
                )
            };
            sqlx::query("UPDATE system_setting SET max_plan_rows=$1 WHERE singleton_key")
                .bind(rows)
                .execute(&pool)
                .await?;
            println!("Maximum plan rows  {limit}");
        }
        Command::SetSalesDate { date } => {
            sqlx::query("UPDATE system_setting SET sales_date=$1 WHERE singleton_key")
                .bind(&date)
                .execute(&pool)
                .await?;
            println!("Sales date  {date}");
        }
        Command::SetSupplyLinks { links } => {
            sqlx::query("UPDATE system_setting SET supply_links=$1 WHERE singleton_key")
                .bind(links)
                .execute(&pool)
                .await?;
        }
        Command::SetFirmWindowDays { days } => {
            let days = if days == "all" {
                None
            } else {
                Some(days.parse::<i32>()?)
            };
            sqlx::query("UPDATE system_setting SET firm_window_days=$1 WHERE singleton_key")
                .bind(days)
                .execute(&pool)
                .await?;
        }
        Command::SetOpenOrderToleranceDays { days } => {
            sqlx::query(
                "UPDATE system_setting SET open_order_tolerance_days=$1 WHERE singleton_key",
            )
            .bind(days)
            .execute(&pool)
            .await?;
        }
        Command::SetCapacityPeriodDays { days } => {
            sqlx::query("UPDATE system_setting SET capacity_period_days=$1 WHERE singleton_key")
                .bind(days)
                .execute(&pool)
                .await?;
        }
        Command::SetCombineStart { start } => {
            sqlx::query("UPDATE system_setting SET combine_start=$1 WHERE singleton_key")
                .bind(start)
                .execute(&pool)
                .await?;
        }
        Command::SetCombineDays { days } => {
            let days = match days {
                CombineDays::Item => None,
                CombineDays::Days(days) => Some(days),
            };
            sqlx::query("UPDATE system_setting SET combine_days=$1 WHERE singleton_key")
                .bind(days.map(i64::from))
                .execute(&pool)
                .await?;
            match days {
                Some(days) => println!("Combined days  {days}"),
                None => println!("Combined days  item"),
            }
        }
        Command::Run(args) => plan(&pool, args, RunType::Authoritative, None).await?,
        Command::Simulate {
            plan: args,
            subsidiary,
        } => {
            plan(&pool, args, RunType::Simulation, subsidiary).await?;
        }
        Command::Show {
            firm_planned_order: Some(id),
            ..
        } => show::firm_planned_order(&pool, id).await?,
        Command::Show {
            run,
            firm_planned_order: None,
        } => show::display(&pool, run).await?,
        Command::Firm { planned_order_id } => {
            let c = wamn_mrp::firm_planned_order(&pool, planned_order_id).await?;
            println!("Firm planned order {}  created {}", c.id, c.created);
            show::origin(c.origin_run_id, c.origin_snapshot_at);
        }
        Command::StandardCost { date } => {
            let result = wamn_mrp::calculate_standard_costs(&pool, date).await?;
            println!(
                "Estimated cost for {}  items {}  calculated {}",
                result.cost_date,
                result.items,
                result
                    .calculated_at
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            );
        }
        Command::Convert {
            firm_planned_order_id,
        } => {
            let order = wamn_mrp::convert_firm_planned_order(&pool, firm_planned_order_id).await?;
            let order_type = format!("{:?}", order.order_type).to_ascii_lowercase();
            println!(
                "Order {}  type {order_type}  created {}",
                order.order_id, order.created
            );
            if let Some(change) = order.availability_change {
                println!(
                    "Availability changed  frozen {}  operational {}",
                    change.frozen_date, change.operational_date
                );
            }
            for assignment in order.fallback_assignments {
                println!(
                    "Fallback  firm planned order line {}  line {}  operation {}",
                    assignment.firm_planned_order_line_id,
                    assignment.line_number,
                    assignment.operation_number
                );
            }
        }
    }
    Ok(())
}
