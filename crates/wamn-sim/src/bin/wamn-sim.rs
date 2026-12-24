//! Run the WAMN factory simulation.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{Error, SimulationSettings, format_run, parse_settings, read_run, start_run};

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
    /// Simulate the factory under each policy, store the results and print them.
    ///
    /// The command waits for the end of the calculation. If it stops before,
    /// the run has no results.
    Run {
        /// JSON file with the settings. See crates/wamn-sim/examples.
        #[arg(long)]
        input: PathBuf,
    },
    /// Print the state and the results of a stored run.
    Show {
        /// ID of the run.
        run_id: Uuid,
    },
}

fn read_settings(path: &Path) -> Result<SimulationSettings> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Could not read {}", path.display()))?;
    let document =
        serde_json::from_str(&text).with_context(|| format!("{} is not JSON", path.display()))?;
    parse_settings(&document).map_err(listed)
}

// One line for each fault. The error itself has all of them in one sentence.
fn listed(error: Error) -> anyhow::Error {
    let faults = error.setting_faults().iter().map(ToString::to_string);
    let problems = error
        .data_problems()
        .iter()
        .map(|problem| problem.message.clone());
    let lines: Vec<_> = faults.chain(problems).collect();
    if lines.is_empty() {
        return error.into();
    }
    let title = if error.is_invalid_settings() {
        "The settings are not valid."
    } else {
        "The simulation cannot start."
    };
    anyhow::anyhow!("{title}\n  {}", lines.join("\n  "))
}

async fn show(pool: &PgPool, id: Uuid) -> Result<()> {
    print!("{}", format_run(&read_run(pool, id).await?));
    Ok(())
}

async fn connect(url: Option<String>) -> Result<PgPool> {
    let url = url.context("Set DATABASE_URL or pass --database-url")?;
    PgPool::connect(&url)
        .await
        .context("Could not connect to PostgreSQL")
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Run { input } => {
            // Report wrong settings without a database.
            let settings = read_settings(&input)?;
            let pool = connect(cli.database_url).await?;
            let run = start_run(&pool, settings).await.map_err(listed)?;
            let id = run.run_id();
            // The run can take hours. Another shell can show its progress.
            eprintln!("Simulation run {id} started");
            run.complete(|warnings| {
                for warning in warnings {
                    eprintln!("Warning: {warning}");
                }
            })
            .await?;
            show(&pool, id).await
        }
        Command::Show { run_id } => show(&connect(cli.database_url).await?, run_id).await,
    }
}
