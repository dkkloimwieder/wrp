mod common;

use std::process::Command;

use anyhow::{Context, Result};
use mrp_core::{ExtKey, SupplyType};
use rust_decimal::Decimal;
use sqlx::{ConnectOptions, PgPool};
use uuid::Uuid;

const SEED: &[&str] = &["seed-demo", "--snapshot-date", "2026-02-02"];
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
async fn firm_and_show_keep_the_original_snapshot_after_republication(pool: PgPool) -> Result<()> {
    success(&pool, SEED)?;
    let instant = "2026-02-02T07:15:30.123456Z";
    let origin = id(&success(&pool, &["run", "--snapshot-at", instant])?)?;
    let shown = success(&pool, &["show"])?;
    let header = shown.lines().next().context("missing run header")?;
    assert_eq!(id(header)?, origin);
    assert!(header.contains(instant), "missing snapshot in {header}");
    let planned_order: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type = 'work'",
    )
    .bind(origin)
    .fetch_one(&pool)
    .await?;
    let planned_order = planned_order.to_string();
    let firmed = success(&pool, &["firm", &planned_order])?;
    let firm_planned_order = id(&firmed)?.to_string();
    let check_origin = |output: &str| {
        assert!(
            output.contains(&firm_planned_order),
            "missing firm planned order in {output}"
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
    check_origin(&firmed);
    check_origin(&success(
        &pool,
        &["show", "--firm-planned-order", &firm_planned_order],
    )?);

    let later = success(&pool, &["run", "--snapshot-at", "2026-02-03T12:00:00Z"])?;
    assert!(later.contains("published"));
    assert_ne!(id(&later)?, origin);
    check_origin(&success(&pool, &["firm", &planned_order])?);
    check_origin(&success(
        &pool,
        &["show", "--firm-planned-order", &firm_planned_order],
    )?);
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
    let planned_order =
        sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE order_type = 'purchase'")
            .fetch_one(&pool)
            .await?;
    let firm = wamn_mrp::firm_planned_order(&pool, planned_order).await?;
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
    f.component(pump_bom, 1, kit, 1, 100).await?;
    let leaf = f.component(kit_bom, 1, bolt, 1, 100).await?;
    f.make(pump, pump_bom, 1).await?;
    f.make(kit, kit_bom, 1).await?;
    f.buy(bolt, 1).await?;
    f.sales_line(f.sales_order("sale").await?, 1, pump, 1, 0, 5)
        .await?;
    let instant = common::snapshot_at().to_rfc3339();
    success(&pool, &["run", "--snapshot-at", &instant])?;
    let planned_order: Uuid =
        sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE item_id = $1")
            .bind(pump)
            .fetch_one(&pool)
            .await?;
    let firm_planned_order = id(&success(&pool, &["firm", &planned_order.to_string()])?)?;
    let frozen: Uuid = sqlx::query_scalar(
        "UPDATE mrp_firm_planned_order_line SET consuming_operation_id = NULL
         WHERE firm_planned_order_id = $1 AND line_number = 1
         AND bom_operation_line_id = $2 AND quantity = 1 RETURNING id",
    )
    .bind(firm_planned_order)
    .bind(leaf)
    .fetch_one(&pool)
    .await?;
    let args = ["convert", &firm_planned_order.to_string()];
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
    let notice = format!("Fallback  firm planned order line {frozen}  line 1  operation 10");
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
async fn demo_converted_work_replaces_the_planned_order_for_pumps(pool: PgPool) -> Result<()> {
    success(&pool, &["migrate"])?;
    success(&pool, SEED)?;
    let first = success(&pool, RUN)?;
    assert!(first.contains("published"));
    let run_id = id(&first)?;
    let shown = success(&pool, &["show"])?;
    assert_eq!(id(&shown)?, run_id);
    for label in [
        "Planned orders",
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
        .context("no planned work order for pumps")?;
    assert!(pump.contains("PLANT Plant"));
    let (requirement, demand, projected): (Uuid, Uuid, chrono::NaiveDate) = sqlx::query_as(
        "SELECT id, demand_sales_order_line_id, projected_coverage_date FROM mrp_requirement
         WHERE mrp_run_id = $1 AND demand_sales_order_line_id IS NOT NULL AND required_qty = 10",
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
        "SELECT reason FROM mrp_action_message
         WHERE mrp_run_id = $1 AND action_type = 'past_due_release'",
    )
    .bind(run_id)
    .fetch_one(&pool)
    .await?;
    assert!(
        shown
            .lines()
            .any(|line| line.contains("PLANT Plant") && line.ends_with(&reason))
    );
    let planned_order = id(pump)?;
    let firmed = success(&pool, &["firm", &planned_order.to_string()])?;
    assert!(firmed.contains("true"));
    let firm_planned_order = id(&firmed)?;
    let converted = success(&pool, &["convert", &firm_planned_order.to_string()])?;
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
    assert_eq!(pumps[0].supply_type, SupplyType::WorkOrder);
    assert_eq!(pumps[0].id, ExtKey(job.to_string()));
    assert_eq!(pumps[0].remaining_qty, Decimal::TEN);
    let firmed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM mrp_firm_planned_order
             WHERE item_id = $1 AND status = 'firmed')",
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
                EXISTS (SELECT FROM mrp_pegging p JOIN mrp_supply s
                        ON s.mrp_run_id = p.mrp_run_id AND s.id = p.supply_id
                        WHERE p.mrp_run_id = $1 AND s.work_order_id = $2 AND pegged_qty = 10)",
    )
    .bind(next)
    .bind(job)
    .fetch_one(&pool)
    .await?;
    assert_eq!(supply, (0, true));
    assert!(
        success(&pool, &["show", "--run", &run_id.to_string()])?
            .contains(&planned_order.to_string())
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
    let message = failure(&pool, &["firm", &missing])?;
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
        (snapshot.display_horizon_date - snapshot.snapshot_date).num_days(),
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
async fn run_stores_cancel_and_decrease_qty_and_show_keeps_reschedule_out_first(
    pool: PgPool,
) -> Result<()> {
    let f = common::Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    let purchase = f.purchase_order("purchase").await?;
    let needed = f.purchase_line(purchase, 1, item, 10, 0, 2).await?;
    let unused = f.purchase_line(purchase, 2, item, 8, 0, 2).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 4, 0, 6)
        .await?;
    let run = id(&success(
        &pool,
        &["run", "--snapshot-at", &common::snapshot_at().to_rfc3339()],
    )?)?;
    let stored: Vec<(String, Uuid, Decimal, Decimal)> = sqlx::query_as(
        "SELECT a.action_type, s.purchase_order_line_id, a.scheduled_qty, a.suggested_qty
         FROM mrp_action_message a
         JOIN mrp_supply s ON s.mrp_run_id = a.mrp_run_id AND s.id = a.supply_id
         WHERE a.mrp_run_id = $1 AND a.suggested_date IS NULL ORDER BY a.action_type",
    )
    .bind(run)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        stored,
        [
            ("cancel".into(), unused, 8.into(), Decimal::ZERO),
            ("decrease_qty".into(), needed, Decimal::TEN, 4.into()),
        ]
    );
    let shown = success(&pool, &["show"])?;
    let actions: Vec<_> = shown
        .split_whitespace()
        .filter(|word| {
            matches!(
                *word,
                "reschedule_out" | "cancel" | "decrease_qty" | "excess_within_horizon"
            )
        })
        .collect();
    assert_eq!(actions, ["reschedule_out", "cancel", "decrease_qty"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_57_run_stores_decrease_for_a_future_sale(pool: PgPool) -> Result<()> {
    use common::allocation::{Demand, Supply};

    let f = common::Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    let purchase = f.purchase_order("purchase").await?;
    let line = f.purchase_line(purchase, 1, item, 10, 0, 3).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 6, 0, 300)
        .await?;
    f.lock(
        f.allocation("locks").await?,
        1,
        item,
        Supply::Purchase(line, None),
        Demand::Sales(sale, None),
        6,
    )
    .await?;

    let run = id(&success(
        &pool,
        &["run", "--snapshot-at", &common::snapshot_at().to_rfc3339()],
    )?)?;
    let stored: Vec<(String, Uuid, Decimal, Decimal)> = sqlx::query_as(
        "SELECT a.action_type, s.purchase_order_line_id, a.scheduled_qty, a.suggested_qty
         FROM mrp_action_message a
         JOIN mrp_supply s ON s.mrp_run_id = a.mrp_run_id AND s.id = a.supply_id
         WHERE a.mrp_run_id = $1",
    )
    .bind(run)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        stored,
        [("decrease_qty".into(), line, Decimal::TEN, 6.into())]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn run_and_show_link_the_lot_peg_and_expiring_stock(pool: PgPool) -> Result<()> {
    use mrp_core::fixture::day;
    use mrp_core::{ActionTarget, SupplyRef};

    let f = common::Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    f.lot_stock("LOT-A", item, 10, 6).await?;
    f.stock("free", item, 4).await?;
    let sale = f.sales_order("sale").await?;
    let early = f.sales_line(sale, 1, item, 4, 0, 3).await?;
    // After expiry, the same node also needs an aggregate supply row.
    let late = f.sales_line(sale, 2, item, 4, 0, 7).await?;
    let run = id(&success(
        &pool,
        &["run", "--snapshot-at", &common::snapshot_at().to_rfc3339()],
    )?)?;
    type StoredPeg = (
        Uuid,
        chrono::NaiveDate,
        Option<String>,
        Decimal,
        Option<Decimal>,
    );
    let stored: Vec<StoredPeg> = sqlx::query_as(
        "SELECT r.demand_sales_order_line_id, r.need_date, s.lot_id, p.pegged_qty, a.scheduled_qty
         FROM mrp_supply s
         JOIN mrp_pegging p ON p.mrp_run_id = s.mrp_run_id AND p.supply_id = s.id
         JOIN mrp_requirement r ON r.mrp_run_id = p.mrp_run_id AND r.id = p.requirement_id
         LEFT JOIN mrp_action_message a ON a.mrp_run_id = s.mrp_run_id AND a.supply_id = s.id
                                       AND a.action_type = 'expiring_stock'
         WHERE s.mrp_run_id = $1 AND s.supply_type = 'inventory' AND s.inventory_id IS NULL
           AND p.pegging_type = 'soft'
         ORDER BY r.need_date",
    )
    .bind(run)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        stored,
        [
            (
                early,
                day(3),
                Some("LOT-A".into()),
                4.into(),
                Some(6.into())
            ),
            (late, day(7), None, 4.into(), None),
        ]
    );

    let loaded = wamn_mrp::persist::load_run(&pool, run).await?;
    let lot = ExtKey("LOT-A".into());
    assert_eq!(
        loaded.actions[0].target,
        ActionTarget::LotInventory(lot.clone())
    );
    assert!(loaded.peggings.iter().any(|peg| matches!(
        &peg.supply, SupplyRef::LotInventory { node, lot_id }
            if node == &loaded.actions[0].node && lot_id == &lot
    )));
    assert!(loaded.peggings.iter().any(|peg| matches!(
        &peg.supply, SupplyRef::AggregatedInventory(node) if node == &loaded.actions[0].node
    )));
    let shown = success(&pool, &["show"])?;
    for (sale_line, date, supply) in [
        (early, day(3), "inventory LOT-A"),
        (late, day(7), "inventory"),
    ] {
        let sale_line = sale_line.to_string();
        let date = date.to_string();
        assert!(
            shown.lines().any(|line| line.contains(&sale_line)
                && line.contains(&date)
                && line.ends_with(supply)),
            "{shown}"
        );
    }
    assert!(
        shown
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("expiring_stock inventory LOT-A 2026-01-10 - 6"),
        "{shown}"
    );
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
    assert!(shown.contains("blocked_allocation"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stored_timezone_overrides_the_legacy_environment_at_midnight(pool: PgPool) -> Result<()> {
    success(&pool, &["set-timezone", "America/New_York"])?;
    assert!(
        failure(&pool, &["set-timezone", "No/Such_Zone"])?.contains("invalid planning timezone")
    );
    let zone: String = sqlx::query_scalar("SELECT timezone FROM system_setting")
        .fetch_one(&pool)
        .await?;
    assert_eq!(zone, "America/New_York");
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
    assert_eq!(snapshot.snapshot_date, mrp_core::fixture::day(-1));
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
    let planned_order: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type = 'purchase'",
    )
    .bind(first)
    .fetch_one(&pool)
    .await?;
    let firm_planned_order = id(&success(&pool, &["firm", &planned_order.to_string()])?)?;
    let order = id(&success(
        &pool,
        &["convert", &firm_planned_order.to_string()],
    )?)?;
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

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_override_is_local_to_run_or_simulation(pool: PgPool) -> Result<()> {
    for (command, value, expected) in [("run", "on", true), ("simulate", "off", false)] {
        let run = id(&success(&pool, &[command, "--capacity", value])?)?;
        let used: bool = sqlx::query_scalar("SELECT plan_capacity FROM mrp_run WHERE id=$1")
            .bind(run)
            .fetch_one(&pool)
            .await?;
        assert_eq!(used, expected);
    }
    failure(&pool, &["run", "--capacity", "yes"])?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn max_plan_rows_can_be_set_and_cleared(pool: PgPool) -> Result<()> {
    success(&pool, SEED)?;
    failure(&pool, &["set-max-plan-rows", "0"])?;
    success(&pool, &["set-max-plan-rows", "1"])?;
    let error = failure(&pool, RUN)?;
    assert!(error.contains("max_plan_rows = 1"), "{error}");
    assert!(error.contains("shorter horizon, less demand or a larger maximum order quantity"));
    success(&pool, &["set-max-plan-rows", "none"])?;
    success(&pool, RUN)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn combine_days_can_be_set_and_overridden(pool: PgPool) -> Result<()> {
    success(&pool, SEED)?;
    let used = async |args: &[&str]| -> Result<Option<i32>> {
        let run = id(&success(&pool, &[&["simulate"], args].concat())?)?;
        let days = sqlx::query_scalar("SELECT combine_days FROM mrp_run WHERE id = $1")
            .bind(run)
            .fetch_one(&pool)
            .await?;
        Ok(days)
    };
    assert_eq!(used(&[]).await?, None);
    success(&pool, &["set-combine-days", "7"])?;
    assert_eq!(used(&[]).await?, Some(7));
    assert_eq!(used(&["--combine-days", "0"]).await?, Some(0));
    assert_eq!(used(&["--combine-days", "item"]).await?, None);
    success(&pool, &["set-combine-days", "item"])?;
    assert_eq!(used(&[]).await?, None);
    for bad in ["-1", "1.5", "x", "2147483648"] {
        let value = format!("--combine-days={bad}");
        failure(&pool, &["simulate", &value])?;
        failure(&pool, &["set-combine-days", "--", bad])?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn standard_cost_prints_all_errors_or_the_number_of_items(pool: PgPool) -> Result<()> {
    success(&pool, SEED)?;
    let args = ["standard-cost", "--date", "2026-02-02"];
    let errors = failure(&pool, &args)?;
    assert!(errors.contains("The estimated cost has "), "{errors}");
    for field in ["unit_cost", "labor_rate", "run_rate"] {
        assert!(errors.contains(field), "missing {field} in {errors}");
    }
    let rows = "SELECT count(*) FROM item_standard_cost WHERE cost_date = '2026-02-02'";
    let count: i64 = sqlx::query_scalar(rows).fetch_one(&pool).await?;
    assert_eq!(count, 0);

    sqlx::raw_sql(
        "UPDATE item SET unit_cost = 2;
         UPDATE work_center SET labor_rate = 30, overhead_rate = 50;
         UPDATE bom_operation SET run_rate = 10",
    )
    .execute(&pool)
    .await?;
    let output = success(&pool, &args)?;
    let count: i64 = sqlx::query_scalar(rows).fetch_one(&pool).await?;
    assert!(count > 0);
    assert!(
        output.starts_with(&format!("Estimated cost for 2026-02-02  items {count}  ")),
        "{output}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn set_sales_date(pool: PgPool) -> Result<()> {
    failure(&pool, &["set-sales-date", "other"])?;
    for date in ["requested", "promised"] {
        success(&pool, &["set-sales-date", date])?;
        let saved: String = sqlx::query_scalar("SELECT sales_date FROM system_setting")
            .fetch_one(&pool)
            .await?;
        assert_eq!(saved, date);
    }
    Ok(())
}
