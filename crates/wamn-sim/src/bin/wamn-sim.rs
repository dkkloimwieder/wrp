//! Run the WAMN factory simulation.

use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::Value;
use sqlx::PgPool;
use tokio::runtime::Builder;
use tokio::sync::oneshot;
use uuid::Uuid;
use wamn_sim::{
    Error, RunStatus, SimulationSettings, StartedRun, cancel_run, check_settings, delete_runs,
    format_check, format_run, parse_settings, read_run, start_run,
};

/// Exit code of the command run if somebody canceled the run.
const CANCELED: u8 = 3;
/// Exit code after a Ctrl-C that cannot cancel the run, as for a program that the signal ends.
const INTERRUPTED: i32 = 130;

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
    /// The command waits for the end of the calculation. Ctrl-C cancels the run.
    /// A second Ctrl-C, or one after the end of the run, ends the command at once
    /// with the exit code 130. A canceled run has no results, and the exit code is 3.
    Run {
        /// JSON file with the settings. See crates/wamn-sim/examples.
        #[arg(long)]
        input: PathBuf,
    },
    /// Check the settings and the data without a start, and print what a run would do.
    ///
    /// The command stores nothing and also works during a run. If the simulation
    /// cannot start, the exit code is 1.
    Check {
        /// JSON file with the settings. See crates/wamn-sim/examples.
        #[arg(long)]
        input: PathBuf,
    },
    /// Print the state and the results of a stored run.
    Show {
        /// ID of the run.
        run_id: Uuid,
    },
    /// Stop a running simulation, also one of another process.
    ///
    /// The command does not wait for the end, which takes a few seconds.
    Cancel {
        /// ID of the run.
        run_id: Uuid,
    },
    /// Delete runs that have ended, with all their results.
    ///
    /// Either all runs disappear or none. Nobody can undo it.
    Delete {
        /// IDs of the runs, at most 100.
        #[arg(required = true)]
        run_ids: Vec<Uuid>,
    },
}

fn read_document(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Could not read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("{} is not JSON", path.display()))
}

fn read_settings(path: &Path) -> Result<SimulationSettings> {
    parse_settings(&read_document(path)?).map_err(listed)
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

/// Listens for Ctrl-C from now until the end of the command.
///
/// The first one gives a message to the receiver. The next one ends the command, and so
/// does each one after the end of the receiver. An own thread listens, because
/// the main thread can wait for the output or for the threads of a lost run.
fn listen() -> std::io::Result<oneshot::Receiver<()>> {
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let (ask, asked) = oneshot::channel();
    std::thread::spawn(move || {
        runtime.block_on(async {
            let mut ask = Some(ask);
            while tokio::signal::ctrl_c().await.is_ok() {
                if ask.take().is_none_or(|ask| ask.send(()).is_err()) {
                    std::process::exit(INTERRUPTED);
                }
            }
        });
    });
    Ok(asked)
}

/// Waits for the end of the run. A message of `asked` cancels the run.
async fn complete(
    pool: &PgPool,
    run: StartedRun,
    mut asked: oneshot::Receiver<()>,
) -> Result<(), Error> {
    let id = run.run_id();
    let mut end = pin!(run.complete(|warnings| {
        for warning in warnings {
            eprintln!("Warning: {warning}");
        }
    }));
    tokio::select! {
        end = &mut end => return end,
        Ok(()) = &mut asked => {
            eprintln!("Simulation run {id} stops. Press Ctrl-C again to leave at once.");
            // The run can hold the lock that the request needs, so both must go on.
            let pool = pool.clone();
            tokio::spawn(async move {
                match cancel_run(&pool, id).await {
                    // The run ended first, and its end says more.
                    Err(error) if !error.is_run_already_ended() => {
                        eprintln!("Could not cancel the run: {error}");
                    }
                    _ => {}
                }
            });
        }
    }
    end.await
}

async fn connect(url: Option<String>) -> Result<PgPool> {
    let url = url.context("Set DATABASE_URL or pass --database-url")?;
    PgPool::connect(&url)
        .await
        .context("Could not connect to PostgreSQL")
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<ExitCode> {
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
            match complete(&pool, run, listen()?).await {
                Err(error) if error.is_run_canceled() => {
                    eprintln!("Simulation run {id} was canceled");
                    return Ok(ExitCode::from(CANCELED));
                }
                end => end?,
            }
            show(&pool, id).await?;
        }
        Command::Check { input } => {
            let document = read_document(&input)?;
            let answer = check_settings(&connect(cli.database_url).await?, &document).await?;
            print!("{}", format_check(&answer));
            if !answer.can_start {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Show { run_id } => show(&connect(cli.database_url).await?, run_id).await?,
        Command::Cancel { run_id } => {
            let pool = connect(cli.database_url).await?;
            let text = match cancel_run(&pool, run_id).await? {
                RunStatus::Running => "stops and will be canceled",
                _ => "is canceled",
            };
            println!("Simulation run {run_id} {text}");
        }
        Command::Delete { run_ids } => {
            let pool = connect(cli.database_url).await?;
            let deleted = delete_runs(&pool, &run_ids).await?;
            let ending = if deleted == 1 { "" } else { "s" };
            println!("Deleted {deleted} simulation run{ending}");
        }
    }
    Ok(ExitCode::SUCCESS)
}
