//! Measures the replans of a simulation without storing anything.
//!
//! `cargo run --release -p wamn-sim --example pilot -- --input settings.json --rows replans.csv`
//!
//! Prints the mean time of each step of a replan and the peak memory. With
//! `--lots` it also counts the planned lots that each plan changes.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::NaiveDate;
use clap::Parser;
use mrp_core::{CompactPlanningResult, ExtKey, OrderType};
use rust_decimal::Decimal;
use sim_core::planner::Stage;
use sim_core::runner::{self, RunWatch, TrialId};
use sqlx::PgPool;
use wamn_sim::{complete_settings, parse_settings, start_data};

#[derive(Parser)]
struct Cli {
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    database_url: String,
    /// Settings of the run in JSON.
    #[arg(long)]
    input: PathBuf,
    /// File for one row of each replan.
    #[arg(long)]
    rows: Option<PathBuf>,
    /// Count new and dropped lots. This takes some time between the steps.
    #[arg(long)]
    lots: bool,
}

/// Item, site, type, receipt date and good units of a planned order.
type Lot = (ExtKey, ExtKey, OrderType, NaiveDate, Decimal);

#[derive(Debug, Default, Clone)]
struct Row {
    date: NaiveDate,
    /// Input of MRP, MRP, input of the scheduler, scheduler and factory.
    steps: [Duration; 5],
    planned_orders: usize,
    operations: usize,
    kept: usize,
    new: usize,
    dropped: usize,
}

struct Clock {
    step: usize,
    since: Instant,
    rows: Vec<Row>,
    lots: BTreeMap<Lot, usize>,
}

struct Watch {
    count_lots: bool,
    trials: Mutex<BTreeMap<TrialId, Clock>>,
}

impl Watch {
    fn with<T>(&self, trial: TrialId, work: impl FnOnce(&mut Clock) -> T) -> T {
        // Take the clock out, so the threads do not wait for each other.
        let lock = || self.trials.lock().unwrap_or_else(PoisonError::into_inner);
        let clock = lock().remove(&trial);
        let mut clock = clock.unwrap_or_else(|| Clock {
            step: 4,
            since: Instant::now(),
            rows: Vec::new(),
            lots: BTreeMap::new(),
        });
        let result = work(&mut clock);
        lock().insert(trial, clock);
        result
    }
}

fn lots(result: &CompactPlanningResult<'_>) -> BTreeMap<Lot, usize> {
    let mut lots = BTreeMap::new();
    for order in result.planned_orders() {
        let node = order.node;
        let key = (
            node.item_id.clone(),
            node.site_location_id.clone(),
            order.order_type,
            order.receipt_date,
            order.quantity,
        );
        *lots.entry(key).or_default() += 1;
    }
    lots
}

impl RunWatch for Watch {
    fn stage(&self, trial: TrialId, date: NaiveDate, stage: Stage<'_>) {
        let now = Instant::now();
        self.with(trial, |clock| {
            if let Some(row) = clock.rows.last_mut() {
                row.steps[clock.step] += now - clock.since;
            }
            clock.step = match stage {
                Stage::MrpInput => {
                    clock.rows.push(Row {
                        date,
                        ..Row::default()
                    });
                    0
                }
                Stage::Mrp(_) => 1,
                Stage::Plan(result) => {
                    if self.count_lots {
                        let next = lots(result);
                        let old = std::mem::replace(&mut clock.lots, next);
                        let kept = clock.lots.iter().map(|(lot, count)| {
                            old.get(lot).copied().unwrap_or_default().min(*count)
                        });
                        let kept: usize = kept.sum();
                        if let Some(row) = clock.rows.last_mut() {
                            row.kept = kept;
                            row.new = clock.lots.values().sum::<usize>() - kept;
                            row.dropped = old.values().sum::<usize>() - kept;
                        }
                    }
                    if let Some(row) = clock.rows.last_mut() {
                        row.planned_orders = result.planned_orders().len();
                    }
                    2
                }
                Stage::ScheduleInput => {
                    // A day with only a schedule has its own row.
                    if clock.rows.last().is_none_or(|row| row.date != date) {
                        clock.rows.push(Row {
                            date,
                            ..Row::default()
                        });
                    }
                    2
                }
                Stage::Schedule(_) => 3,
                Stage::Factory(result) => {
                    if let Some(row) = clock.rows.last_mut() {
                        row.operations = result.operations.len();
                    }
                    4
                }
            };
            clock.since = Instant::now();
        });
    }

    fn trial_done(&self, trial: TrialId) {
        let now = Instant::now();
        self.with(trial, |clock| {
            if let Some(row) = clock.rows.last_mut() {
                row.steps[clock.step] += now - clock.since;
            }
        });
    }
}

fn millis(time: Duration) -> f64 {
    time.as_secs_f64() * 1_000.0
}

fn print_mean(name: &str, rows: &[Row]) {
    if rows.is_empty() {
        return;
    }
    let count = f64::from(u32::try_from(rows.len()).unwrap_or(u32::MAX));
    let mut line = format!("{name:<24}");
    let mut total = 0.0;
    for step in 0..5 {
        let time = millis(rows.iter().map(|row| row.steps[step]).sum()) / count;
        total += time;
        line += &format!("{time:>9.1}");
    }
    let orders: usize = rows.iter().map(|row| row.planned_orders).sum();
    let operations: usize = rows.iter().map(|row| row.operations).sum();
    println!(
        "{line}{total:>9.1}{:>9}{:>9}",
        orders / rows.len(),
        operations / rows.len()
    );
}

/// Reads the highest resident memory of this process.
fn peak_memory() -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmHWM"))?;
    Some(
        line.split_whitespace()
            .skip(1)
            .collect::<Vec<_>>()
            .join(" "),
    )
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let text = std::fs::read_to_string(&cli.input).context("Could not read the settings")?;
    let settings = parse_settings(&serde_json::from_str(&text)?)?;
    let pool = PgPool::connect(&cli.database_url).await?;
    let begin = Instant::now();
    let settings = complete_settings(&pool, settings).await?;
    let data = start_data(&pool, &settings).await?;
    pool.close().await;
    println!("Start data   {:.1} s", begin.elapsed().as_secs_f64());
    println!("Peak memory  {}", peak_memory().unwrap_or_default());
    for warning in &data.warnings {
        println!("Warning: {warning}");
    }

    let watch = Watch {
        count_lots: cli.lots,
        trials: Mutex::default(),
    };
    let begin = Instant::now();
    let result = runner::run(&data, &watch)?;
    let elapsed = begin.elapsed().as_secs_f64();
    let replans = data.settings.replans().unwrap_or_default();
    println!("All trials   {elapsed:.1} s for {replans} replans");
    println!("Peak memory  {}", peak_memory().unwrap_or_default());

    println!("\nMean of each replan in ms");
    println!(
        "{:<24}{:>9}{:>9}{:>9}{:>9}{:>9}{:>9}{:>9}{:>9}",
        "", "MRP in", "MRP", "sched in", "schedule", "factory", "sum", "orders", "steps"
    );
    let trials = watch
        .trials
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    for (index, policy) in data.settings.policies.iter().enumerate() {
        let rows = trials.iter().filter(|(id, _)| id.case.policy == index);
        let all: Vec<_> = rows.flat_map(|(_, clock)| clock.rows.clone()).collect();
        let first = trials.iter().find(|(id, _)| id.case.policy == index);
        let first = first
            .map(|(_, clock)| clock.rows.as_slice())
            .unwrap_or_default();
        let (count, middle) = (first.len(), first.len() / 2);
        let part = 10.min(count);
        println!("{}", policy.name);
        print_mean("  first 10", &first[..part]);
        print_mean("  middle 10", &first[middle - part / 2..middle + part / 2]);
        print_mean("  last 10", &first[count - part..]);
        print_mean("  all", &all);
    }
    println!();
    for case in &result.cases {
        let trial = &case.trials()[0];
        println!(
            "{}: due {}, on time {}, late {}, not shipped {}, stock {:.0}, setup {:.1} h, run {:.1} h",
            case.policy,
            trial.lines_due,
            trial.lines_on_time,
            trial.lines_late,
            trial.lines_not_shipped,
            trial.stock_value_avg,
            trial.setup_hours,
            trial.run_hours,
        );
    }
    if let Some(path) = cli.rows {
        let mut file = std::fs::File::create(path)?;
        writeln!(
            file,
            "policy,trial,date,mrp_input_ms,mrp_ms,schedule_input_ms,schedule_ms,factory_ms,planned_orders,operations,kept,new,dropped"
        )?;
        for (id, clock) in &trials {
            for row in &clock.rows {
                let steps: Vec<_> = row
                    .steps
                    .iter()
                    .map(|t| format!("{:.2}", millis(*t)))
                    .collect();
                writeln!(
                    file,
                    "{},{},{},{},{},{},{},{},{}",
                    id.case.policy + 1,
                    id.trial,
                    row.date,
                    steps.join(","),
                    row.planned_orders,
                    row.operations,
                    row.kept,
                    row.new,
                    row.dropped,
                )?;
            }
        }
    }
    Ok(())
}
