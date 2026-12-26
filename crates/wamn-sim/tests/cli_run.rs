//! Complete runs of the wamn-sim command on a small factory.

#[path = "common/command.rs"]
mod command;
#[path = "common/factory.rs"]
mod factory;

use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context, Result};
use command::{File, url};
use factory::{DISPLAY, Factory, TestResult};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{RunStatus, format_run, read_run};

/// Runs a settings file. A stored failure then has the stack after its first line.
fn simulate(pool: &PgPool, settings: &File) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_wamn-sim"))
        .env("DATABASE_URL", url(pool))
        .env("RUST_BACKTRACE", "1")
        .args(["run", "--input", settings.path()?])
        .output()?)
}

/// Settings of an example file for only a few days.
fn short(days: u32) -> Result<File> {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/no-events.json");
    let mut settings: Value = serde_json::from_str(&std::fs::read_to_string(example)?)?;
    settings["warm_up_days"] = json!(3);
    settings["days"] = json!(days);
    // Two lines never ship, so the extra days would take most of the time.
    settings["max_extra_days"] = json!(0);
    for policy in settings["policies"].as_array_mut().context("policies")? {
        policy["display_horizon_days"] = json!(DISPLAY);
    }
    File::new(&settings.to_string())
}

/// Reads the ID in the first line of the log and returns it with the other lines.
fn started(out: &Output) -> Result<(Uuid, String)> {
    let log = String::from_utf8(out.stderr.clone())?;
    let (first, rest) = log.split_once('\n').context("a line")?;
    let id = first.strip_prefix("Simulation run ").context("the ID")?;
    let id = id.strip_suffix(" started").context("the start")?;
    Ok((id.parse()?, rest.to_owned()))
}

#[sqlx::test(migrations = "../../migrations")]
async fn run_calculates_a_small_factory_and_prints_its_table(pool: PgPool) -> TestResult {
    let factory = Factory::new(&pool, "UTC").await?;
    factory.demand().await?;
    // Nobody needs the wire after this date, but the catalog looks wrong.
    sqlx::query("UPDATE item_source SET expiration_at = '2026-02-20T00:00Z' WHERE item_id = $1")
        .bind(factory.wire)
        .execute(&pool)
        .await?;
    let out = simulate(&pool, &short(27)?)?;
    let (id, log) = started(&out)?;
    assert!(out.status.success(), "{log}");
    let warning = format!("Warning: Last source for item {}", factory.wire);
    assert!(log.starts_with(&warning), "{log}");
    // The second warning is about the short warm-up.
    assert_eq!(log.lines().count(), 2, "{log}");

    let stored = read_run(&pool, id).await?;
    let text = String::from_utf8(out.stdout)?;
    assert_eq!(text, format_run(&stored));
    assert!(text.contains(&format!(
        "{id}  status completed  trials 2 of 2  schedules 60 of 60"
    )));
    assert!(text.contains(&warning), "{text}");
    // Ten lines are due. The part of the valve takes 60 days, and nobody orders the
    // gasket of the cap.
    let mut lines = text
        .lines()
        .skip_while(|line| *line != "Sales lines")
        .skip(2);
    let base: Vec<u32> = lines
        .next()
        .and_then(|line| line.strip_prefix("base"))
        .context("the line of the base policy")?
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let [due, on_time, missed, late, not_shipped] = base[..] else {
        return Err(text.into());
    };
    assert_eq!(
        (due, on_time + missed, late + not_shipped),
        (10, 10, missed)
    );
    assert_eq!(not_shipped, 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn faults_of_the_start_data_are_one_line_and_leave_a_failed_run(pool: PgPool) -> TestResult {
    let factory = Factory::new(&pool, "UTC").await?;
    factory.demand().await?;
    let order = factory.west.purchase_order("open").await?;
    let line = factory
        .west
        .purchase_line(order, 1, factory.bolt, 3, 0, 1)
        .await?;
    sqlx::query(
        "UPDATE purchase_order_line SET promised_at = NULL, requested_at = NULL WHERE id = $1",
    )
    .bind(line)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE work_center SET labor_rate = NULL WHERE id = $1")
        .bind(factory.east.site.work_center)
        .execute(&pool)
        .await?;
    let out = simulate(&pool, &short(2)?)?;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let (id, log) = started(&out)?;
    let record = read_run(&pool, id).await?.record;
    assert_eq!(record.status, RunStatus::Failed);
    let message = record.error_message.context("message")?;
    let (first, stack) = message.split_once('\n').context("a stack")?;
    assert!(stack.contains("0: "), "{stack}");
    assert_eq!(
        first,
        "1 open purchase has no receipt date and never arrives: test-open-1. \
         Work center test-east-center at site test-east needs labor_rate and overhead_rate. \
         For example, operation test-motor-test-east-A-10 uses it."
    );
    assert!(log.contains(first), "{log}");
    Ok(())
}

// The API shows only the first line, so a line break in a number must not hide the reason.
#[sqlx::test(migrations = "../../migrations")]
async fn a_line_break_in_a_number_does_not_split_the_message(pool: PgPool) -> TestResult {
    let factory = Factory::new(&pool, "UTC").await?;
    sqlx::query(
        "UPDATE bom_operation SET number = E'a\\nb', run_rate = 0.0000000000001 WHERE id = $1",
    )
    .bind(factory.second_operation)
    .execute(&pool)
    .await?;
    let (id, _) = started(&simulate(&pool, &short(2)?)?)?;
    let message = read_run(&pool, id).await?.record.error_message;
    let message = message.context("message")?;
    let (first, stack) = message.split_once('\n').context("a stack")?;
    assert!(stack.starts_with("   0: "), "{stack}");
    assert!(first.starts_with("the data setup could not be read for the scheduler: "));
    assert!(
        first.ends_with("operation a b: run rate must be positive after truncation"),
        "{first}"
    );
    Ok(())
}
