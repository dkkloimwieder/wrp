//! Run with `cargo bench -p wamn-mrp --bench pipeline --features test-util`.
//! DATABASE_URL selects the server. MRP_BENCH_FAMILIES sets the workload size.

use std::env;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};
use uuid::Uuid;
use wamn_mrp::test_util::{PublishOutcome, admit, extract_for_run, persist_compact, publish};
use wamn_mrp::{ExtractOptions, PersistSummary, RunOptions, RunType, migrate};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let families = match env::var("MRP_BENCH_FAMILIES") {
        Ok(value) => value.parse::<i32>().context("Invalid MRP_BENCH_FAMILIES")?,
        Err(env::VarError::NotPresent) => 500,
        Err(error) => return Err(error.into()),
    };
    ensure!(families > 0, "MRP_BENCH_FAMILIES must be positive");
    let server: PgConnectOptions = env::var("DATABASE_URL")
        .context("Set DATABASE_URL")?
        .parse()?;
    let mut admin = PgConnection::connect_with(&server).await?;
    // Only the generated hexadecimal UUID enters these SQL identifiers.
    let name = format!("mrp_bench_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut admin)
        .await?;
    println!("database={name} families={families}");

    // Join before propagating errors so even a panic leaves a chance to clean up.
    let result = tokio::spawn(benchmark(server.database(&name), name.clone(), families)).await;
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
        .execute(&mut admin)
        .await
        .with_context(|| format!("Could not drop {name}"))?;
    result?
}

async fn benchmark(connection: PgConnectOptions, name: String, families: i32) -> Result<()> {
    let pool = PgPool::connect_with(connection).await?;
    let actual: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await?;
    ensure!(
        actual == name,
        "Expected scratch database {name}, got {actual}"
    );
    migrate(&pool).await?;
    let options = RunOptions {
        extract: ExtractOptions::new("2026-01-05T00:00:00Z".parse()?),
        run_type: RunType::Authoritative,
        snapshot_uri: None,
    };
    let mut tx = pool.begin().await?;
    sqlx::query(
        "CREATE TEMP TABLE workload ON COMMIT DROP AS
         SELECT generate_series(1, $1::int) AS n, $2::date AS day0",
    )
    .bind(families)
    .bind(options.extract.snapshot_at.date_naive())
    .execute(&mut *tx)
    .await?;
    sqlx::raw_sql(include_str!("pipeline.sql"))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    sqlx::query("ANALYZE").execute(&pool).await?;

    // Warm the caches and give every measured publication a plan to supersede.
    let (_, counts) = measure(&pool, &options).await?;
    let guards = insert_guards(&pool).await?;
    let mut guarded = [Times::default(); 3];
    let mut unguarded = [Times::default(); 3];
    for i in 0..3 {
        for (enabled, samples) in [(true, &mut guarded), (false, &mut unguarded)] {
            if !enabled || i > 0 {
                for (drop, create) in &guards {
                    let sql = if enabled { create } else { drop };
                    sqlx::query(AssertSqlSafe(sql.as_str()))
                        .execute(&pool)
                        .await?;
                }
            }
            let (times, written) = measure(&pool, &options).await?;
            ensure!(
                written == counts,
                "Output changed from {counts:?} to {written:?}"
            );
            samples[i] = times;
            println!("run={} guards={enabled} {times}", i + 1);
        }
    }
    // PersistSummary counts the actual inserts. The control row and firm planned orders
    // are shared across runs, so count them separately outside the timers.
    let (control, firm_planned_orders, lines): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM mrp_planning_control),
                (SELECT count(*) FROM mrp_firm_planned_order),
                (SELECT count(*) FROM mrp_firm_planned_order_line)",
    )
    .fetch_one(&pool)
    .await?;
    println!(
        "rows per run: mrp_run=1 mrp_planned_order={} mrp_supply={} mrp_requirement={} mrp_pegging={} mrp_action_message={}",
        counts.planned_orders,
        counts.supplies,
        counts.requirements,
        counts.peggings,
        counts.actions
    );
    println!(
        "shared rows: mrp_planning_control={control} mrp_firm_planned_order={firm_planned_orders} \
         mrp_firm_planned_order_line={lines}"
    );
    let with = median(guarded);
    let without = median(unguarded);
    println!("median guards=true {with}");
    println!("median guards=false {without}");
    let share = 100.0 * (1.0 - without.persist.div_duration_f64(with.persist));
    println!("guard share of persistence={share:.1}%");
    pool.close().await;
    Ok(())
}

// Save the definitions from the scratch database to restore the five guards
// between samples. Leave the foreign keys and all other triggers in place.
async fn insert_guards(pool: &PgPool) -> Result<Vec<(String, String)>> {
    let guards = sqlx::query_as(
        "SELECT format('DROP TRIGGER %I ON %s', tgname, tgrelid::regclass),
                pg_get_triggerdef(oid)
         FROM pg_trigger
         WHERE tgrelid IN ('mrp_planned_order'::regclass, 'mrp_supply'::regclass, 'mrp_requirement'::regclass,
                           'mrp_pegging'::regclass, 'mrp_action_message'::regclass)
           AND tgname = tgrelid::regclass::text || '_insert_guard'
         ORDER BY tgname",
    )
    .fetch_all(pool)
    .await?;
    ensure!(guards.len() == 5, "Expected five output insert guards");
    Ok(guards)
}

#[derive(Clone, Copy, Default)]
struct Times {
    extract: Duration,
    plan: Duration,
    persist: Duration,
}

impl std::fmt::Display for Times {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "extract={:.3?} plan={:.3?} persist+publish={:.3?}",
            self.extract, self.plan, self.persist
        )
    }
}

fn median(samples: [Times; 3]) -> Times {
    let middle = |mut values: [Duration; 3]| {
        values.sort_unstable();
        values[1]
    };
    Times {
        extract: middle(samples.map(|t| t.extract)),
        plan: middle(samples.map(|t| t.plan)),
        persist: middle(samples.map(|t| t.persist)),
    }
}

async fn measure(pool: &PgPool, options: &RunOptions) -> Result<(Times, PersistSummary)> {
    let mut handle = admit(pool, options).await?;
    let start = Instant::now();
    let data = extract_for_run(pool, &handle).await?;
    let extract = start.elapsed();
    ensure!(
        data.warnings.is_empty(),
        "Extraction warnings: {:?}",
        data.warnings
    );

    let start = Instant::now();
    let result = mrp_core::plan_compact(&data.snapshot)?;
    let plan = start.elapsed();

    let start = Instant::now();
    let counts = persist_compact(pool, &handle, result).await?;
    drop(data.snapshot);
    let outcome = publish(pool, &mut handle).await?;
    let persist = start.elapsed();
    ensure!(outcome == PublishOutcome::Published, "Run was stale");
    Ok((
        Times {
            extract,
            plan,
            persist,
        },
        counts,
    ))
}
