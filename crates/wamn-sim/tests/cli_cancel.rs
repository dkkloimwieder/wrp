//! Cancel and delete with the wamn-sim command.

#[path = "common/command.rs"]
mod command;
#[path = "common/factory.rs"]
mod factory;

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, ChildStderr, Command, ExitStatus, Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use command::{File, url};
use factory::{DISPLAY, Factory, TestResult};
use serde_json::json;
use sqlx::PgPool;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_sim::{RunStatus, read_record};

// The document of the command names this code.
const CANCELED: Option<i32> = Some(3);
const PATIENCE: Duration = Duration::from_secs(120);
const PAUSE: Duration = Duration::from_millis(50);

/// A command that simulates.
struct Simulation {
    program: Child,
    log: BufReader<ChildStderr>,
    id: Uuid,
    _settings: File,
}

impl Simulation {
    /// Starts the command and reads the ID of its run.
    fn start(pool: &PgPool, trials: u32) -> Result<Self> {
        let settings = File::new(
            &json!({
                "start_date": "2026-01-05", "warm_up_days": 3, "days": 57, "trials": trials,
                "policies": [{"name": "base", "display_horizon_days": DISPLAY}]
            })
            .to_string(),
        )?;
        let mut program = command(pool, &["run", "--input", settings.path()?])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut log = BufReader::new(program.stderr.take().context("stderr")?);
        let mut line = String::new();
        log.read_line(&mut line)?;
        let id = line
            .trim()
            .strip_prefix("Simulation run ")
            .context("the ID")?;
        let id = id.strip_suffix(" started").context("the start")?.parse()?;
        Ok(Self {
            program,
            log,
            id,
            _settings: settings,
        })
    }

    /// Starts a run that calculates for longer than any test waits.
    async fn start_long(pool: &PgPool) -> Result<Self> {
        let run = Self::start(pool, 1000)?;
        timeout(PATIENCE, async {
            while read_record(pool, run.id).await?.replans_done == 0 {
                sleep(PAUSE).await;
            }
            anyhow::Ok(())
        })
        .await??;
        Ok(run)
    }

    fn press_ctrl_c(&self) -> Result<()> {
        self.signal("-INT")
    }

    fn signal(&self, name: &str) -> Result<()> {
        let sent = Command::new("kill")
            .args([name, &self.program.id().to_string()])
            .status()?;
        assert!(sent.success());
        Ok(())
    }

    async fn wait(&mut self) -> Result<ExitStatus> {
        timeout(PATIENCE, async {
            loop {
                if let Some(status) = self.program.try_wait()? {
                    return Ok(status);
                }
                sleep(PAUSE).await;
            }
        })
        .await?
    }

    /// Waits for the end and checks that the command reports a canceled run.
    async fn assert_canceled(mut self, pool: &PgPool) -> Result<()> {
        let status = self.wait().await?;
        let mut log = String::new();
        self.log.read_to_string(&mut log)?;
        assert_eq!(status.code(), CANCELED, "{log}");
        let end = format!("Simulation run {} was canceled\n", self.id);
        assert!(log.ends_with(&end), "{log}");
        let mut table = String::new();
        let stdout = self.program.stdout.as_mut().context("stdout")?;
        stdout.read_to_string(&mut table)?;
        assert_eq!(table, "");
        let record = read_record(pool, self.id).await?;
        assert_eq!(record.status, RunStatus::Canceled);
        assert_eq!(record.error_message, None);
        assert!(record.replans_done > 0);
        Ok(())
    }
}

impl Drop for Simulation {
    // Only a failed test still has the program.
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
    }
}

fn command(pool: &PgPool, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_wamn-sim"));
    command
        .env("DATABASE_URL", url(pool))
        .env("RUST_BACKTRACE", "0")
        .args(args);
    command
}

fn success(out: Output) -> Result<String> {
    assert!(out.status.success(), "{}", String::from_utf8(out.stderr)?);
    Ok(String::from_utf8(out.stdout)?)
}

fn failure(out: Output) -> Result<String> {
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    Ok(String::from_utf8(out.stderr)?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_command_cancels_and_deletes_the_run_of_another(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let run = Simulation::start_long(&pool).await?;
    let id = run.id.to_string();
    let message = failure(command(&pool, &["delete", &id]).output()?)?;
    assert_eq!(
        message,
        format!("Error: these simulation runs are running, cancel them first: {id}\n")
    );
    let text = success(command(&pool, &["cancel", &id]).output()?)?;
    let texts = [
        format!("Simulation run {id} stops and will be canceled\n"),
        format!("Simulation run {id} is canceled\n"),
    ];
    assert!(texts.contains(&text), "{text}");
    run.assert_canceled(&pool).await?;

    let message = failure(command(&pool, &["cancel", &id]).output()?)?;
    assert_eq!(
        message,
        format!("Error: simulation run {id} has already ended. Its status is canceled\n")
    );
    let unknown = Uuid::now_v7().to_string();
    let message = failure(command(&pool, &["delete", &id, &unknown]).output()?)?;
    assert_eq!(
        message,
        format!("Error: unknown simulation runs: {unknown}\n")
    );
    let text = success(command(&pool, &["delete", &id]).output()?)?;
    assert_eq!(text, "Deleted 1 simulation run\n");
    let gone = read_record(&pool, id.parse()?).await;
    assert!(gone.is_err_and(|error| error.is_unknown_run()));
    // The list of IDs is required.
    let out = command(&pool, &["delete"]).output()?;
    assert_eq!(out.status.code(), Some(2));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ctrl_c_cancels_the_run(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let run = Simulation::start_long(&pool).await?;
    run.press_ctrl_c()?;
    run.assert_canceled(&pool).await?;
    Ok(())
}

/// Waits until a session of this database waits for a lock of the table `sim_result`.
async fn wait_for_lock(pool: &PgPool, mode: &str) -> Result<()> {
    timeout(PATIENCE, async {
        loop {
            let waits: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted AND mode = $1
                   AND relation = 'sim_result'::regclass AND database =
                       (SELECT oid FROM pg_database WHERE datname = current_database()))",
            )
            .bind(mode)
            .fetch_one(pool)
            .await?;
            if waits {
                return Ok(());
            }
            sleep(PAUSE).await;
        }
    })
    .await?
}

#[sqlx::test(migrations = "../../migrations")]
async fn ctrl_c_after_the_end_of_the_run_leaves_at_once(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    // The write of the results waits for this lock.
    let mut barrier = pool.begin().await?;
    sqlx::query("LOCK TABLE sim_result IN SHARE MODE")
        .execute(&mut *barrier)
        .await?;
    let mut run = Simulation::start(&pool, 1)?;
    wait_for_lock(&pool, "RowExclusiveLock").await?;
    // This lock comes after the write, and the read of the results then waits for it.
    let other = pool.clone();
    let lock = tokio::spawn(async move {
        let mut tx = other.begin().await?;
        sqlx::query("LOCK TABLE sim_result IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        Ok::<_, sqlx::Error>(tx)
    });
    wait_for_lock(&pool, "AccessExclusiveLock").await?;
    barrier.commit().await?;
    let lock = lock.await??;
    wait_for_lock(&pool, "AccessShareLock").await?;
    run.press_ctrl_c()?;
    // The document of the command names this code.
    assert_eq!(run.wait().await?.code(), Some(130));
    lock.commit().await?;
    let record = read_record(&pool, run.id).await?;
    assert_eq!(record.status, RunStatus::Completed);
    Ok(())
}

// The cancel ends such a run at once. Its command learns this later.
#[sqlx::test(migrations = "../../migrations")]
async fn a_command_without_its_session_reports_the_cancel(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let run = Simulation::start_long(&pool).await?;
    // It must not see the end of its session before the cancel.
    run.signal("-STOP")?;
    let ended: Vec<bool> = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid, 10000) FROM pg_locks
         WHERE locktype = 'advisory' AND objsubid = 1 AND granted
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND (classid::bigint << 32 | objid::bigint) = $1",
    )
    .bind(i64::from_be_bytes(*b"WAMN-SIM"))
    .fetch_all(&pool)
    .await?;
    assert_eq!(ended, [true]);
    let id = run.id.to_string();
    let text = success(command(&pool, &["cancel", &id]).output()?)?;
    assert_eq!(text, format!("Simulation run {id} is canceled\n"));
    run.signal("-CONT")?;
    run.assert_canceled(&pool).await?;
    Ok(())
}
