mod common;

use std::process::Command;

use anyhow::{Context, Result};
use mrp_core::{ExtKey, SupplyKind};
use rust_decimal::Decimal;
use sqlx::{ConnectOptions, PgPool};
use uuid::Uuid;

const SEED: &[&str] = &["seed-demo", "--as-of", "2026-02-02"];
const INSTANT: &str = "2026-02-02T00:00:00Z";
const RUN: &[&str] = &["run", "--snapshot-at", INSTANT];

fn command(pool: &PgPool) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wamn-mrp"));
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

#[sqlx::test(migrations = "../../migrations")]
async fn accept_and_show_keep_the_original_snapshot_after_republication(
    pool: PgPool,
) -> Result<()> {
    success(&pool, SEED)?;
    let instant = "2026-02-02T07:15:30.123456Z";
    let origin = id(&success(&pool, &["run", "--snapshot-at", instant])?)?;
    let shown = success(&pool, &["show"])?;
    let header = shown.lines().next().context("missing run header")?;
    assert_eq!(id(header)?, origin);
    assert!(header.contains(instant), "missing snapshot in {header}");
    let proposal: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type = 'work'",
    )
    .bind(origin)
    .fetch_one(&pool)
    .await?;
    let proposal = proposal.to_string();
    let accepted = success(&pool, &["accept", &proposal])?;
    let commitment = id(&accepted)?.to_string();
    let check_origin = |output: &str| {
        assert!(
            output.contains(&commitment),
            "missing commitment in {output}"
        );
        assert!(
            output.contains(&origin.to_string()),
            "missing origin run in {output}"
        );
        assert!(
            output.contains(instant),
            "missing original snapshot in {output}"
        );
    };
    check_origin(&accepted);
    check_origin(&success(&pool, &["show", "--commitment", &commitment])?);

    let later = success(&pool, &["run", "--snapshot-at", "2026-02-03T12:00:00Z"])?;
    assert!(later.contains("published"));
    assert_ne!(id(&later)?, origin);
    check_origin(&success(&pool, &["accept", &proposal])?);
    check_origin(&success(&pool, &["show", "--commitment", &commitment])?);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn convert_reports_changed_purchase_availability(pool: PgPool) -> Result<()> {
    use common::planning::Policy;
    use mrp_core::fixture::day;

    let f = common::Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    let policy = |gr_processing_days| Policy {
        gr_processing_days,
        ..Policy::default()
    };
    f.policy(item, policy(1)).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 1, 0, 2)
        .await?;
    let instant = common::snapshot_at().to_rfc3339();
    success(&pool, &["run", "--snapshot-at", &instant])?;
    let proposal =
        sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE order_type = 'purchase'")
            .fetch_one(&pool)
            .await?;
    let firm = wamn_mrp::accept_proposal(&pool, proposal).await?;
    assert_eq!(firm.quantity, Decimal::ONE);
    assert_eq!(firm.receipt_date, day(1));
    assert_eq!(firm.available_date, day(2));

    f.policy(item, policy(2)).await?;
    let args = ["convert", &firm.id.to_string()];
    let output = success(&pool, &args)?;
    let change = format!(
        "Availability changed  frozen {}  operational {}",
        day(2),
        day(3)
    );
    assert!(
        output.lines().any(|line| line == change),
        "missing {change} in {output}"
    );
    let retry = success(&pool, &args)?;
    assert_eq!(id(&retry)?, id(&output)?);
    assert!(!retry.contains("Availability changed"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn convert_reports_the_frozen_phantom_leaf_and_fallback_operation(
    pool: PgPool,
) -> Result<()> {
    use common::planning::Policy;

    let f = common::Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let kit = f.item("kit").await?;
    let bolt = f.item("bolt").await?;
    let pump_bom = f.bom("pump-bom", pump).await?;
    let kit_bom = f.bom("kit-bom", kit).await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    f.component(pump_bom, 1, kit, 1, 0).await?;
    let leaf = f.component(kit_bom, 1, bolt, 1, 0).await?;
    f.make(pump, pump_bom, 1).await?;
    f.make(kit, kit_bom, 1).await?;
    f.buy(bolt, 1).await?;
    f.sales_line(f.sales_order("sale").await?, 1, pump, 1, 0, 5)
        .await?;
    let instant = common::snapshot_at().to_rfc3339();
    success(&pool, &["run", "--snapshot-at", &instant])?;
    let proposal: Uuid = sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE item_id = $1")
        .bind(pump)
        .fetch_one(&pool)
        .await?;
    let commitment = id(&success(&pool, &["accept", &proposal.to_string()])?)?;
    let frozen: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_commitment_line WHERE commitment_id = $1 AND line_number = 1
         AND bom_operation_line_id = $2 AND quantity = 1",
    )
    .bind(commitment)
    .bind(leaf)
    .fetch_one(&pool)
    .await?;
    let args = ["convert", &commitment.to_string()];
    let output = success(&pool, &args)?;
    let job = id(&output)?;
    let inputs: Vec<(i32, i32, Uuid, Decimal, Option<Uuid>)> = sqlx::query_as(
        "SELECT o.line_number, l.line_number, l.item_id, l.expected_quantity, l.bom_operation_line_id
         FROM work_order_operation o JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
         WHERE o.work_order_id = $1",
    )
    .bind(job)
    .fetch_all(&pool)
    .await?;
    assert_eq!(inputs, [(10, 1, bolt, Decimal::ONE, None)]);
    let notice = format!("Fallback  commitment line {frozen}  line 1  operation 10");
    assert!(
        output.lines().any(|line| line == notice),
        "missing fallback in {output}"
    );
    let retry = success(&pool, &args)?;
    assert_eq!(id(&retry)?, job);
    assert!(retry.contains("created false"));
    assert!(!retry.contains("Fallback"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn demo_converted_work_replaces_the_pump_proposal(pool: PgPool) -> Result<()> {
    success(&pool, &["migrate"])?;
    success(&pool, SEED)?;
    let first = success(&pool, RUN)?;
    assert!(first.contains("published"));
    let run_id = id(&first)?;
    let shown = success(&pool, &["show"])?;
    assert_eq!(id(&shown)?, run_id);
    for label in [
        "Proposals",
        "Requirements",
        "Actions",
        "Uncertain",
        "DC Distribution Center",
        "PLANT Plant",
        "transfer",
        "purchase",
        "ROTOR",
        "PUMP",
    ] {
        assert!(shown.contains(label), "missing {label} in {shown}");
    }
    let pump = shown
        .lines()
        .find(|line| line.contains("PUMP") && line.split_whitespace().any(|v| v == "work"))
        .context("no pump work proposal")?;
    assert!(pump.contains("PLANT Plant"));
    let (requirement, demand, projected): (Uuid, Uuid, chrono::NaiveDate) = sqlx::query_as(
        "SELECT id, demand_id, projected_coverage_date FROM mrp_requirement
         WHERE mrp_run_id = $1 AND demand_type = 'sales_order_line' AND required_qty = 10",
    )
    .bind(run_id)
    .fetch_one(&pool)
    .await?;
    let row = shown
        .lines()
        .find(|line| line.starts_with(&requirement.to_string()))
        .context("missing sales requirement")?;
    assert!(row.contains("sales_order_line") && row.contains(&demand.to_string()));
    assert!(row.contains("DC Distribution Center") && row.contains("COMMON"));
    assert!(row.contains(&projected.to_string()));
    let reason: String = sqlx::query_scalar(
        "SELECT reason FROM mrp_action_message WHERE mrp_run_id = $1 AND action = 'past_due_release'",
    )
    .bind(run_id)
    .fetch_one(&pool)
    .await?;
    assert!(
        shown
            .lines()
            .any(|line| line.contains("PLANT Plant") && line.ends_with(&reason))
    );
    let proposal = id(pump)?;
    let accepted = success(&pool, &["accept", &proposal.to_string()])?;
    assert!(accepted.contains("true"));
    let commitment = id(&accepted)?;
    let converted = success(&pool, &["convert", &commitment.to_string()])?;
    assert!(converted.contains("work"));
    assert!(!converted.contains("Availability changed"));
    let job = id(&converted)?;

    let dir = tempfile::tempdir()?;
    let file = dir.path().join("second.json");
    let next = id(&success(
        &pool,
        &[
            "run",
            "--snapshot-at",
            INSTANT,
            "--snapshot-file",
            file.to_str().context("snapshot path")?,
        ],
    )?)?;
    assert_ne!(next, run_id);
    let snapshot = wamn_mrp::snapshot_file::read(std::fs::File::open(file)?)?.snapshot;
    let pump_id: Uuid = sqlx::query_scalar("SELECT id FROM item WHERE number = 'PUMP'")
        .fetch_one(&pool)
        .await?;
    let item = ExtKey(pump_id.to_string());
    let pumps: Vec<_> = snapshot
        .supplies
        .iter()
        .filter(|s| s.node.item_id == item)
        .collect();
    assert_eq!(pumps.len(), 1);
    assert_eq!(pumps[0].kind, SupplyKind::WorkOrder);
    assert_eq!(pumps[0].id, ExtKey(job.to_string()));
    assert_eq!(pumps[0].remaining_qty, Decimal::TEN);
    let firmed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM mrp_commitment WHERE item_id = $1 AND status = 'firmed')",
    )
    .bind(pump_id)
    .fetch_one(&pool)
    .await?;
    assert!(!firmed);
    let current = success(&pool, &["show"])?;
    assert_eq!(id(&current)?, next);
    assert!(
        current
            .lines()
            .any(|line| line.contains("PUMP") && line.ends_with("work_order"))
    );
    assert!(
        !current
            .lines()
            .any(|line| line.contains("PUMP") && line.split_whitespace().any(|v| v == "work"))
    );
    let supply: (i64, bool) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM mrp_planned_order p JOIN item i ON i.id = p.item_id
                 WHERE p.mrp_run_id = $1 AND i.number = 'PUMP' AND p.order_type = 'work'),
                EXISTS (SELECT FROM mrp_pegging WHERE mrp_run_id = $1 AND supply_type = 'work_order'
                        AND supply_id = $2 AND pegged_qty = 10)",
    )
    .bind(next)
    .bind(job)
    .fetch_one(&pool)
    .await?;
    assert_eq!(supply, (0, true));
    assert!(
        success(&pool, &["show", "--run", &run_id.to_string()])?.contains(&proposal.to_string())
    );
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn empty_database_migrates_and_invalid_commands_report_errors(pool: PgPool) -> Result<()> {
    let out = Command::new(env!("CARGO_BIN_EXE_wamn-mrp"))
        .env("DATABASE_URL", "invalid")
        .args([
            "--database-url",
            pool.connect_options().to_url_lossy().as_str(),
            "migrate",
        ])
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(failure(&pool, &["show"])?.contains("authoritative"));
    assert!(
        failure(&pool, &["set-timezone", "No/Such_Zone"])?.contains("invalid planning timezone")
    );
    success(&pool, SEED)?;
    assert!(failure(&pool, SEED)?.contains("already contains items"));
    let missing = Uuid::now_v7().to_string();
    let message = failure(&pool, &["accept", &missing])?;
    assert!(message.contains("unknown") && message.contains(&missing));
    assert!(failure(&pool, &["show", "--run", &missing])?.contains(&missing));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scoped_simulation_saves_snapshot_and_preserves_authority(pool: PgPool) -> Result<()> {
    success(&pool, SEED)?;
    let published = id(&success(&pool, RUN)?)?;
    let owner: Uuid = sqlx::query_scalar("SELECT id FROM subsidiary WHERE number = 'DEMO'")
        .fetch_one(&pool)
        .await?;
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("snapshot.json");
    let simulation = success(
        &pool,
        &[
            "simulate",
            "--snapshot-at",
            INSTANT,
            "--horizon-days",
            "30",
            "--subsidiary",
            &owner.to_string(),
            "--snapshot-file",
            file.to_str().context("snapshot path")?,
        ],
    )?;
    let simulated = id(&simulation)?;
    assert_ne!(published, simulated);
    assert!(simulation.contains("status completed"));
    let snapshot = wamn_mrp::snapshot_file::read(std::fs::File::open(file)?)?.snapshot;
    assert_eq!(
        snapshot.scope_subsidiary_id,
        Some(mrp_core::ExtKey(owner.to_string()))
    );
    assert_eq!(
        (snapshot.display_horizon_date - snapshot.as_of_date).num_days(),
        30
    );
    let authority: Uuid =
        sqlx::query_scalar("SELECT authoritative_run_id FROM mrp_planning_control")
            .fetch_one(&pool)
            .await?;
    assert_eq!(authority, published);
    assert_eq!(id(&success(&pool, &["show"])?)?, published);
    let shown = success(&pool, &["show", "--run", &simulated.to_string()])?;
    assert_eq!(id(&shown)?, simulated);
    assert!(shown.contains("status completed  simulation"));
    assert!(shown.contains("UTC"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn show_counts_uncertain_pegs_within_uncovered_demand(pool: PgPool) -> Result<()> {
    use common::allocation::{Demand, Supply};

    let f = common::Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 2).await?;
    f.stock("free", item, 4).await?;
    let hold = f.inspection_stock("hold", item, 6).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 3)
        .await?;
    f.lock(
        f.allocation("reservation").await?,
        1,
        item,
        Supply::Inventory(&hold),
        Demand::Sales(sale, None),
        6,
    )
    .await?;
    let instant = common::snapshot_at().to_rfc3339();
    success(&pool, &["run", "--snapshot-at", &instant])?;
    let shown = success(&pool, &["show"])?;
    let coverage = shown
        .lines()
        .find(|line| line.ends_with("inventory"))
        .context("missing inventory coverage")?;
    assert!(
        coverage
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("10 4 0 6 6 yes unknown")
    );
    assert!(shown.contains("blocked_reservation"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stored_timezone_overrides_the_legacy_environment_at_midnight(pool: PgPool) -> Result<()> {
    success(&pool, &["set-timezone", "America/New_York"])?;
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("snapshot.json");
    let out = command(&pool)
        .env("WAMN_MRP_TIMEZONE", "UTC")
        .args([
            "run",
            "--snapshot-at",
            &common::snapshot_at().to_rfc3339(),
            "--snapshot-file",
        ])
        .arg(&file)
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let snapshot = wamn_mrp::snapshot_file::read(std::fs::File::open(file)?)?.snapshot;
    assert_eq!(snapshot.as_of_date, mrp_core::fixture::day(-1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn new_york_conversion_preserves_today_purchase_without_reordering(
    pool: PgPool,
) -> Result<()> {
    let f = common::Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 0).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 0)
        .await?;
    success(&pool, &["set-timezone", "America/New_York"])?;
    // Midnight UTC is still the previous day in New York. A conversion using
    // UTC would move this same-day receipt back another day, making it overdue.
    let instant = common::snapshot_at().to_rfc3339();
    let run = ["run", "--snapshot-at", &instant];
    let first = id(&success(&pool, &run)?)?;
    assert!(success(&pool, &["show"])?.contains("America/New_York"));
    let proposal: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type = 'purchase'",
    )
    .bind(first)
    .fetch_one(&pool)
    .await?;
    let commitment = id(&success(&pool, &["accept", &proposal.to_string()])?)?;
    let order = id(&success(&pool, &["convert", &commitment.to_string()])?)?;
    let receipt: chrono::NaiveDate = sqlx::query_scalar(
        "SELECT (promised_at AT TIME ZONE 'America/New_York')::date
         FROM purchase_order_line WHERE purchase_order_id = $1",
    )
    .bind(order)
    .fetch_one(&pool)
    .await?;
    assert_eq!(receipt, mrp_core::fixture::day(-1));
    let next = id(&success(&pool, &run)?)?;
    let result = wamn_mrp::persist::load_run(&pool, next).await?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements.len(), 1);
    assert_eq!(result.requirements[0].covered_on_time_qty, Decimal::TEN);
    Ok(())
}
