//! Shared workload, measurements and checks for the two authoritative plans.

mod checks;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::time::{Duration, Instant};

use sqlx::PgPool;
use uuid::Uuid;

use super::{PublishOutcome, admit, extract_for_run, persist, publish};
use crate::{
    Error, ExtractOptions, RunOptions, RunType, convert_firm_planned_order, error,
    firm_planned_order,
};

/// Input data for the two plans.
#[derive(Debug, Clone, Copy)]
pub enum Workload {
    /// Use the pipeline benchmark data unchanged.
    Pipeline,
    /// Vary vendor sources, lot limits and planning policies by family.
    Mixed,
}

/// Measurements and all check results, including examples of failures.
#[derive(Debug)]
pub struct Report {
    /// True when all six checks passed.
    pub passed: bool,
    /// Results by check letter, combining all three order types for check a.
    pub checks: BTreeMap<char, CheckResult>,
    /// Printable output for the benchmark or a failing assertion.
    pub details: String,
}

/// Failures grouped by stable case label.
#[derive(Debug, Default)]
pub struct CheckResult {
    /// Each distinct case and its frequency.
    pub cases: BTreeMap<String, Case>,
}

impl CheckResult {
    /// Total failures across all cases.
    pub fn failures(&self) -> usize {
        self.cases.values().map(|case| case.count).sum()
    }
}

/// One distinct failure and its first example.
#[derive(Debug)]
pub struct Case {
    /// Number of failures with this label.
    pub count: usize,
    /// Item number for the example from checks b through e.
    pub item: Option<String>,
    example: String,
}

/// Loads the selected workload into an empty migrated database and checks conversion.
pub async fn run(pool: &PgPool, families: i32, workload: Workload) -> Result<Report, Error> {
    if families <= 0 {
        return Err(error::flow("Expected a positive family count"));
    }
    let options = RunOptions {
        extract: ExtractOptions::new("2026-01-05T00:00:00Z".parse().map_err(error::flow)?),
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
    sqlx::raw_sql(include_str!("../../benches/pipeline.sql"))
        .execute(&mut *tx)
        .await?;
    if let Workload::Mixed = workload {
        sqlx::raw_sql(include_str!("../../benches/flow_mixed.sql"))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    sqlx::query("ANALYZE").execute(pool).await?;

    let mut report = Report {
        passed: true,
        checks: BTreeMap::new(),
        details: String::new(),
    };
    let first = measure(pool, &options, 1, &mut report.details).await?;
    let planned =
        sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 ORDER BY id")
            .bind(first)
            .fetch_all(pool)
            .await?;
    let mut firming = Samples::default();
    for id in planned {
        let start = Instant::now();
        let order = firm_planned_order(pool, id).await?;
        firming
            .entry(order.order_type)
            .or_default()
            .push(start.elapsed());
    }
    timings(&mut report.details, "firming", firming).map_err(error::flow)?;

    let firm = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id, order_type FROM mrp_firm_planned_order WHERE origin_run_id = $1 ORDER BY id",
    )
    .bind(first)
    .fetch_all(pool)
    .await?;
    let mut conversion = Samples::default();
    let mut notices = checks::Notices::default();
    for (id, order_type) in firm {
        let start = Instant::now();
        let order = convert_firm_planned_order(pool, id).await?;
        conversion
            .entry(order_type)
            .or_default()
            .push(start.elapsed());
        notices.record(pool, id, order).await?;
    }
    timings(&mut report.details, "conversion", conversion).map_err(error::flow)?;
    let second = measure(pool, &options, 2, &mut report.details).await?;

    let messages = sqlx::query_as::<_, (String, i64, i64)>(
        "SELECT action_type, count(*) FILTER (WHERE mrp_run_id = $1),
                             count(*) FILTER (WHERE mrp_run_id = $2)
         FROM mrp_action_message WHERE mrp_run_id IN ($1, $2)
         GROUP BY action_type ORDER BY action_type",
    )
    .bind(first)
    .bind(second)
    .fetch_all(pool)
    .await?;
    writeln!(
        report.details,
        "{:<30} {:>8} {:>8}",
        "action_type", "run1", "run2"
    )
    .map_err(error::flow)?;
    for (action, a, b) in messages {
        writeln!(report.details, "{action:<30} {a:>8} {b:>8}").map_err(error::flow)?;
    }
    checks::evaluate(pool, first, second, notices, &mut report).await?;
    Ok(report)
}

async fn measure(
    pool: &PgPool,
    options: &RunOptions,
    number: u8,
    out: &mut String,
) -> Result<Uuid, Error> {
    let mut handle = admit(pool, options).await?;
    let start = Instant::now();
    let data = extract_for_run(pool, &handle).await?;
    let extract = start.elapsed();
    if !data.warnings.is_empty() {
        return Err(error::flow(format!(
            "Extraction warnings: {:?}",
            data.warnings
        )));
    }

    let start = Instant::now();
    let result = mrp_core::plan(&data.snapshot)?;
    let plan = start.elapsed();

    let start = Instant::now();
    let counts = persist(pool, &handle, &result).await?;
    let outcome = publish(pool, &mut handle).await?;
    let persist = start.elapsed();
    if outcome != PublishOutcome::Published {
        return Err(error::flow("Run was stale"));
    }
    writeln!(
        out,
        "run{number}={} extract={extract:.3?} plan={plan:.3?} persist+publish={persist:.3?}",
        handle.run_id()
    )
    .map_err(error::flow)?;
    writeln!(
        out,
        "rows run{number} mrp_run=1 mrp_planned_order={} mrp_supply={} mrp_requirement={} mrp_pegging={} mrp_action_message={}",
        counts.planned_orders,
        counts.supplies,
        counts.requirements,
        counts.peggings,
        counts.actions
    ).map_err(error::flow)?;
    Ok(handle.run_id())
}

type Samples = BTreeMap<String, Vec<Duration>>;

fn timings(out: &mut String, stage: &str, samples: Samples) -> std::fmt::Result {
    let total: Duration = samples.values().flatten().sum();
    writeln!(out, "{stage} total={total:.3?}")?;
    for (order_type, mut calls) in samples {
        calls.sort_unstable();
        let n = calls.len();
        let median = (calls[(n - 1) / 2] + calls[n / 2]) / 2;
        let subtotal: Duration = calls.iter().sum();
        writeln!(
            out,
            "  {order_type} calls={n} total={subtotal:.3?} median={median:.3?}"
        )?;
    }
    Ok(())
}
