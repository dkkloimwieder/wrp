mod common;

use std::process::Command;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveTime, Utc};
use common::{Fixture, SchedFixture, at};
use sqlx::{ConnectOptions, PgPool};
use uuid::Uuid;

const RUN: &[&str] = &[
    "run",
    "--snapshot-at",
    "2026-01-05T01:00:00.123+01:00",
    "--horizon-days",
    "2",
];

fn command(pool: &PgPool) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wamn-sched"));
    cmd.env(
        "DATABASE_URL",
        pool.connect_options().to_url_lossy().as_str(),
    );
    cmd
}

fn success(pool: &PgPool, args: &[&str]) -> Result<String> {
    let out = command(pool).args(args).output()?;
    assert!(
        out.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn failure(pool: &PgPool, args: &[&str]) -> Result<String> {
    let out = command(pool).args(args).output()?;
    assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
    assert!(out.stdout.is_empty());
    Ok(String::from_utf8(out.stderr)?)
}

fn id(text: &str) -> Result<Uuid> {
    text.split_whitespace()
        .find_map(|word| word.parse().ok())
        .with_context(|| format!("Missing UUID in {text:?}"))
}

async fn authority(pool: &PgPool) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar(
        "SELECT authoritative_run_id FROM sched_planning_control ORDER BY singleton_key",
    )
    .fetch_one(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn priority_policy_values_match_help_and_stored_codes(pool: PgPool) -> Result<()> {
    let policies = [
        "due_date",
        "priority_due_date",
        "critical_ratio",
        "setup_aware_due_date",
    ];
    let help = success(&pool, &["run", "--help"])?;
    assert!(
        help.contains(&format!("[possible values: {}]", policies.join(", "))),
        "{help}"
    );
    for policy in policies {
        let mut args = vec![
            "run",
            "--simulation",
            "--capacity-mode",
            "infinite",
            "--priority-policy",
            policy,
        ];
        if policy == "setup_aware_due_date" {
            args.extend(["--lookahead-s", "30"]);
        }
        let run_id = id(&success(&pool, &args)?)?;
        let stored: String =
            sqlx::query_scalar("SELECT priority_policy FROM sched_run WHERE id = $1")
                .bind(run_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(stored, policy);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn infinite_simulation_overloads_the_machine_and_finite_publication_serializes_work(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let calendar = s.calendar("first hour").await?;
    for weekday in [0, 1] {
        s.window(calendar, weekday, NaiveTime::MIN, None, Some(3600))
            .await?;
    }
    let machine = s
        .resource("lathe", calendar, "work_center", Some(f.site.work_center))
        .await?;
    let part = f.item("part").await?;
    for label in ["B", "A"] {
        f.work_order(label, part, 1, 0, 0, 2).await?;
    }
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;

    let simulation = success(
        &pool,
        &[RUN, &["--capacity-mode", "infinite", "--simulation"]].concat(),
    )?;
    let sim = id(&simulation)?;
    assert!(simulation.contains(&format!("Run {sim}  status completed  admission 0")));
    assert!(simulation.contains("Operations 2  Bookings 2  Load rows 1  Exceptions 1  Orders 2"));
    assert_eq!(authority(&pool).await?, None);

    let published = success(&pool, RUN)?;
    let finite = id(&published)?;
    assert!(published.contains(&format!("Run {finite}  status published  admission 1")));
    assert_eq!(authority(&pool).await?, Some(finite));
    let runs: Vec<(Uuid, String, bool, String)> = sqlx::query_as(
        "SELECT id, status, simulation, capacity_mode FROM sched_run
         WHERE snapshot_at = $1 AND horizon_end_at = $2 AND direction = 'forward'
           AND material_mode = 'on' AND priority_policy = 'due_date' AND lookahead_s IS NULL
           AND completed_at IS NOT NULL ORDER BY admission_seq",
    )
    .bind(at(0))
    .bind(at(2))
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        runs,
        [
            (sim, "completed".into(), true, "infinite".into()),
            (finite, "published".into(), false, "finite".into()),
        ]
    );

    // Each order needs the entire one-hour shift. Only finite B waits for Tuesday.
    let monday_end = "2026-01-05T01:00:00Z".parse()?;
    let tuesday_end = "2026-01-06T01:00:00Z".parse()?;
    type Operation = (Uuid, String, String, DateTime<Utc>, DateTime<Utc>);
    let ops: Vec<Operation> = sqlx::query_as(
        "SELECT s.sched_run_id, w.number, s.status, s.scheduled_start_at, s.scheduled_end_at
         FROM sched_operation_schedule s JOIN sched_order o ON o.id = s.sched_order_id
         JOIN work_order w ON w.id = o.work_order_id
         JOIN sched_run r ON r.id = s.sched_run_id ORDER BY r.admission_seq, w.number",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        ops,
        [
            (sim, "test-A".into(), "scheduled".into(), at(0), monday_end),
            (sim, "test-B".into(), "scheduled".into(), at(0), monday_end),
            (
                finite,
                "test-A".into(),
                "scheduled".into(),
                at(0),
                monday_end
            ),
            (
                finite,
                "test-B".into(),
                "scheduled".into(),
                at(1),
                tuesday_end
            ),
        ]
    );
    type Load = (Uuid, Uuid, DateTime<Utc>, DateTime<Utc>, i64, i64);
    let loads: Vec<Load> = sqlx::query_as(
        "SELECT l.sched_run_id, l.resource_id, l.bucket_start_at, l.bucket_end_at,
                l.capacity_s, l.load_s
         FROM sched_capacity_load l JOIN sched_run r ON r.id = l.sched_run_id
         ORDER BY r.admission_seq, l.bucket_start_at",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        loads,
        [
            (sim, machine, at(0), at(1), 3600, 7200),
            (finite, machine, at(0), at(1), 3600, 3600),
            (finite, machine, at(1), at(2), 3600, 3600),
        ]
    );
    let overloads: Vec<(Uuid, Uuid, DateTime<Utc>)> = sqlx::query_as(
        "SELECT sched_run_id, resource_id, occur_at FROM sched_exception_message
         WHERE exception_type = 'capacity_overload' ORDER BY occur_at, id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(overloads, [(sim, machine, at(0))]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_options_and_unknown_mrp_run_are_refused_before_admission(
    pool: PgPool,
) -> Result<()> {
    assert!(failure(&pool, &["run", "--capacity-mode", "infinite"])?.contains("simulation"));
    for args in [
        &["run", "--priority-policy", "setup_aware_due_date"][..],
        &["run", "--lookahead-s", "5"],
        &[
            "run",
            "--priority-policy",
            "priority_due_date",
            "--lookahead-s",
            "0",
        ],
        &[
            "run",
            "--priority-policy",
            "critical_ratio",
            "--lookahead-s",
            "1",
        ],
    ] {
        assert!(failure(&pool, args)?.contains("--lookahead-s"));
    }
    assert!(failure(&pool, &["run", "--horizon-days", "0"])?.contains("--horizon-days"));
    let missing = Uuid::now_v7().to_string();
    let error = failure(&pool, &["run", "--mrp-run", &missing])?;
    assert!(error.contains("unknown") && error.contains(&missing));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM sched_run")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn setup_aware_policy_reaches_the_engine_and_failures_go_to_stderr(
    pool: PgPool,
) -> Result<()> {
    let setup = [
        "run",
        "--priority-policy",
        "setup_aware_due_date",
        "--lookahead-s",
        "30",
    ];
    let out = command(&pool).args(setup).output()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let message: String = sqlx::query_scalar(
        "SELECT error_message FROM sched_run WHERE status = 'failed'
         AND priority_policy = 'setup_aware_due_date' AND lookahead_s = 30
         AND horizon_end_at - snapshot_at = interval '4320 hours' ORDER BY id",
    )
    .fetch_one(&pool)
    .await?;
    assert!(message.contains("unsupported feature: setup-aware selection"));
    assert!(String::from_utf8(out.stderr)?.contains(&message));
    let output = success(
        &pool,
        &[
            &setup[..],
            &[
                "--simulation",
                "--capacity-mode",
                "infinite",
                "--direction",
                "backward",
                "--material",
                "off",
            ],
        ]
        .concat(),
    )?;
    let stored: Uuid = sqlx::query_scalar(
        "SELECT id FROM sched_run WHERE status = 'completed' AND direction = 'backward'
         AND material_mode = 'off' AND priority_policy = 'setup_aware_due_date'
         AND lookahead_s = 30 ORDER BY id",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, id(&output)?);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fail_fast_is_opt_in_and_saved_at_admission(pool: PgPool) -> Result<()> {
    for (args, expected) in [(&["run", "--fail-fast"][..], true), (&["run"], false)] {
        let run = id(&success(&pool, args)?)?;
        let stored: bool = sqlx::query_scalar("SELECT fail_fast FROM sched_run WHERE id = $1")
            .bind(run)
            .fetch_one(&pool)
            .await?;
        assert_eq!(stored, expected);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn apply_reports_skips_and_honors_strict(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let calendar = s.calendar("day").await?;
    s.exception(calendar, at(0), at(1), true).await?;
    s.resource("R", calendar, "work_center", Some(f.site.work_center))
        .await?;
    let item = f.item("part").await?;
    for label in ["A", "B", "C"] {
        f.work_order(label, item, 1, 0, 0, 2).await?;
    }
    sqlx::query("UPDATE work_order_operation SET run_rate = 1 WHERE number <> 'test-C-10'")
        .execute(&pool)
        .await?;
    let run = id(&success(&pool, RUN)?)?.to_string();
    sqlx::query("UPDATE work_order SET quantity = 2 WHERE number = 'test-B'")
        .execute(&pool)
        .await?;
    assert!(failure(&pool, &["apply", &run, "--strict"])?.contains("work:test-B"));
    let output = success(&pool, &["apply", &run])?;
    assert_eq!(
        output.lines().collect::<Vec<_>>(),
        [
            "Applied orders 1  Operations 1  Skipped orders 2",
            "Skipped  work:test-B  changed",
            "Skipped  work:test-C  unscheduled",
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn assign_accepts_repeated_work_orders_then_all(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let calendar = s.calendar("day").await?;
    s.exception(calendar, at(0), at(1), true).await?;
    s.resource("R", calendar, "work_center", Some(f.site.work_center))
        .await?;
    let item = f.item("part").await?;
    let a = f.work_order("A", item, 1, 0, 2, 3).await?;
    let b = f.work_order("B", item, 1, 0, 2, 3).await?;
    f.work_order("C", item, 1, 0, 2, 3).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    let run = id(&success(&pool, RUN)?)?.to_string();
    success(&pool, &["apply", &run])?;
    let output = success(
        &pool,
        &[
            "assign",
            &run,
            "--work-order",
            &a.id.to_string(),
            "--work-order",
            &b.id.to_string(),
        ],
    )?;
    assert_eq!(
        output.trim(),
        "Assignments 2  Operations 2  Skipped operations 0"
    );
    assert_eq!(
        success(&pool, &["assign", &run])?.trim(),
        "Assignments 1  Operations 1  Skipped operations 0"
    );
    Ok(())
}
