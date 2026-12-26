//! The wamn-sim command.

#[path = "common/command.rs"]
mod command;
mod common;

use std::process::{Command, Output};

use anyhow::Result;
use command::{File, url};
use common::{TestResult, keys, new_run, result, result_rows};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{Counters, admit, format_run, read_run};

fn run_command(url: &str, args: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_wamn-sim"))
        .env("DATABASE_URL", url)
        .env("RUST_BACKTRACE", "0")
        .args(args)
        .output()?)
}

fn failure(out: &Output) -> Result<String> {
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    Ok(String::from_utf8(out.stderr.clone())?)
}

#[test]
fn wrong_settings_need_no_database_and_give_one_line_each() -> TestResult {
    let wrong = json!({"days": 0, "trials": 2000, "policies": [{"name": ""}]});
    let file = File::new(&wrong.to_string())?;
    let out = run_command("invalid", &["run", "--input", file.path()?])?;
    assert_eq!(
        failure(&out)?,
        "Error: The settings are not valid.
  start_date is required
  days must be at least 1
  trials must be from 1 to 1000
  policies[0].name must not be empty
"
    );
    let file = File::new("{\"days\": 1,}")?;
    let out = run_command("invalid", &["run", "--input", file.path()?])?;
    let message = failure(&out)?;
    assert!(message.contains("is not JSON"), "{message}");
    assert!(message.contains("line 1 column 12"), "{message}");
    let out = run_command("invalid", &["run", "--input", "/no/such/file.json"])?;
    assert!(failure(&out)?.contains("Could not read /no/such/file.json"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn show_prints_the_table_of_a_stored_run(pool: PgPool) -> TestResult {
    let result = result(keys(&pool).await?);
    let mut run = admit(&pool, &new_run()).await?;
    let id = run.run_id().to_string();
    let out = run_command(&url(&pool), &["show", &id])?;
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout)?;
    assert!(text.contains(&format!("{id}  status running")), "{text}");
    run.finish(&result, Counters::default()).await?;
    assert_eq!(result_rows(&pool).await?, (4, 2));

    let out = run_command(&url(&pool), &["show", &id])?;
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout)?;
    assert_eq!(text, format_run(&read_run(&pool, run.run_id()).await?));
    assert!(text.contains("Trials better / equal / worse than policy base"));

    let unknown = Uuid::now_v7().to_string();
    let message = failure(&run_command(&url(&pool), &["show", &unknown])?)?;
    assert!(message.contains(&unknown), "{message}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_start_that_is_not_possible_names_the_reason(pool: PgPool) -> TestResult {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/no-events.json");
    let running = admit(&pool, &new_run()).await?;
    let message = failure(&run_command(&url(&pool), &["run", "--input", example])?)?;
    assert!(message.contains("another simulation runs"), "{message}");
    assert!(message.contains(&running.run_id().to_string()), "{message}");
    drop(running);

    keys(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO sched_setup_family (id, code, name) VALUES (uuidv7(), 'RED', 'Red');
         INSERT INTO sched_resource_group (id, site_location_id, code, name)
             SELECT uuidv7(), id, 'RED', 'Red' FROM location WHERE site ORDER BY id LIMIT 1;
         INSERT INTO sched_setup_matrix (id, group_id, from_type, to_setup_family_id, setup_s)
             SELECT uuidv7(), g.id, 'any', f.id, 60
             FROM sched_resource_group g, sched_setup_family f WHERE g.code = 'RED'",
    )
    .execute(&pool)
    .await?;
    let message = failure(&run_command(&url(&pool), &["run", "--input", example])?)?;
    assert_eq!(
        message,
        "Error: The simulation cannot start.
  The database has 1 row in the setup matrix. A simulation cannot start with this data.
"
    );
    Ok(())
}
