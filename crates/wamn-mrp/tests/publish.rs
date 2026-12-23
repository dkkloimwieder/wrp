mod common;

use std::fs::File;
use std::time::Duration;

use chrono::{DateTime, Utc};
use common::planning::Policy;
use common::{Fixture, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::plan;
use sqlx::PgPool;
use tokio::time::timeout;
use uuid::Uuid;
use wamn_mrp::persist::load_run;
use wamn_mrp::test_util::{
    PublishOutcome, RunHandle, admit, complete_simulation, extract_for_run, fail, persist, publish,
};
use wamn_mrp::{
    Error, ExtractOptions, PersistSummary, RunOptions, RunStatus, RunType,
    convert_firm_planned_order, extract, firm_planned_order, run, set_planning_timezone,
    snapshot_file,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn options(run_type: RunType) -> RunOptions {
    RunOptions {
        extract: ExtractOptions::new(snapshot_at()),
        run_type,
        snapshot_uri: None,
    }
}

async fn demand(pool: &PgPool) -> sqlx::Result<(Fixture, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, item, 5, 0, 1).await?;
    Ok((f, item))
}

async fn fixture(pool: &PgPool) -> sqlx::Result<()> {
    let (f, item) = demand(pool).await?;
    f.buy(item, 3).await?;
    Ok(())
}

async fn ready(pool: &PgPool, run_type: RunType) -> TestResult<RunHandle> {
    let handle = admit(pool, &options(run_type)).await?;
    let data = extract_for_run(pool, &handle).await?;
    persist(pool, &handle, &plan(&data.snapshot)?).await?;
    Ok(handle)
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct Control {
    authoritative_run_id: Option<Uuid>,
    published_admission_seq: i64,
    next_admission_seq: i64,
    last_firming_seq: i64,
}

async fn control(pool: &PgPool) -> sqlx::Result<Control> {
    sqlx::query_as("SELECT * FROM mrp_planning_control WHERE singleton_key")
        .fetch_one(pool)
        .await
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct State {
    status: String,
    completed_at: Option<DateTime<Utc>>,
    error_message: Option<String>,
}

async fn state(pool: &PgPool, id: Uuid) -> sqlx::Result<State> {
    sqlx::query_as("SELECT status, completed_at, error_message FROM mrp_run WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
}

fn assert_completed(row: &State, expected: &str) {
    assert_eq!(row.status, expected);
    assert!(row.completed_at.is_some());
    assert_eq!(row.error_message, None);
}

async fn check_result_statistics(pool: &PgPool, run_type: RunType) -> TestResult {
    fixture(pool).await?;
    let tables = [
        "mrp_planned_order",
        "mrp_supply",
        "mrp_requirement",
        "mrp_pegging",
        "mrp_action_message",
    ];
    let estimate = |table| {
        sqlx::query_scalar::<_, i64>(
            "SELECT reltuples::bigint FROM pg_class WHERE oid = $1::regclass",
        )
        .bind(table)
        .fetch_one(pool)
    };
    for table in tables {
        assert_eq!(estimate(table).await?, -1, "{table}");
    }
    run(pool, &options(run_type)).await?;
    for table in tables {
        assert!(estimate(table).await? >= 0, "{table} has no statistics");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn publication_updates_result_statistics(pool: PgPool) -> TestResult {
    check_result_statistics(&pool, RunType::Authoritative).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulation_updates_result_statistics(pool: PgPool) -> TestResult {
    check_result_statistics(&pool, RunType::Simulation).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn published_run_keeps_its_status_when_statistics_time_out(pool: PgPool) -> TestResult {
    fixture(&pool).await?;
    let mut blocker = pool.begin().await?;
    sqlx::query("LOCK TABLE mrp_planned_order IN SHARE UPDATE EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await?;
    let runner = PgPool::connect_with(
        pool.connect_options()
            .as_ref()
            .clone()
            .options([("lock_timeout", "100ms")]),
    )
    .await?;
    let outcome = run(&runner, &options(RunType::Authoritative)).await?;
    runner.close().await;
    blocker.rollback().await?;

    assert_eq!(outcome.status, RunStatus::Published);
    assert_completed(&state(&pool, outcome.run_id).await?, "published");
    assert_eq!(
        control(&pool).await?.authoritative_run_id,
        Some(outcome.run_id)
    );
    assert_eq!(outcome.warnings.len(), 1);
    assert!(outcome.warnings[0].contains("lock timeout"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn timezone_change_after_admission_cannot_move_the_snapshot_day(pool: PgPool) -> TestResult {
    let mut candidate = admit(&pool, &options(RunType::Authoritative)).await?;
    let change = set_planning_timezone(&pool, "America/New_York").await;
    let data = extract_for_run(&pool, &candidate).await?;
    assert_eq!(data.snapshot.snapshot_date, day(0));
    assert!(change.is_err_and(|e| e.is_run_in_progress()));
    fail(&pool, &mut candidate, "cancelled").await?;

    let simulation = admit(&pool, &options(RunType::Simulation)).await?;
    set_planning_timezone(&pool, "America/New_York").await?;
    let data = extract_for_run(&pool, &simulation).await?;
    assert_eq!(data.snapshot.snapshot_date, day(-1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn timezone_change_after_extraction_cannot_split_sale_and_receipt_dates(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 1, 0, 1)
        .await?;
    let opts = options(RunType::Authoritative);
    let mut candidate = admit(&pool, &opts).await?;
    let data = extract_for_run(&pool, &candidate).await?;
    let change = set_planning_timezone(&pool, "America/New_York").await;
    persist(&pool, &candidate, &plan(&data.snapshot)?).await?;
    assert_eq!(
        publish(&pool, &mut candidate).await?,
        PublishOutcome::Published
    );

    let planned_order =
        sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1")
            .bind(candidate.run_id())
            .fetch_one(&pool)
            .await?;
    let firm_planned_order = firm_planned_order(&pool, planned_order).await?;
    assert_eq!(firm_planned_order.receipt_date, day(1));
    convert_firm_planned_order(&pool, firm_planned_order.id).await?;
    let next = extract(&pool, &opts.extract).await?.snapshot;
    assert_eq!(
        (
            next.demands[0].need_date,
            next.supplies[0].fixed_receipt_date
        ),
        (day(1), Some(day(1)))
    );
    assert!(change.is_err_and(|e| e.is_run_in_progress()));
    set_planning_timezone(&pool, "America/New_York").await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn first_publication_releases_the_lock_and_rejects_a_second_publish(
    pool: PgPool,
) -> TestResult {
    let mut first = ready(&pool, RunType::Authoritative).await?;
    assert_eq!(publish(&pool, &mut first).await?, PublishOutcome::Published);
    let after = control(&pool).await?;
    assert_eq!(after.authoritative_run_id, Some(first.run_id()));
    assert_eq!(after.published_admission_seq, first.admission_seq());
    let published = state(&pool, first.run_id()).await?;
    assert_completed(&published, "published");

    assert!(
        publish(&pool, &mut first)
            .await
            .is_err_and(|e| e.is_wrong_run_status())
    );
    assert_eq!(control(&pool).await?, after);
    assert_eq!(state(&pool, first.run_id()).await?, published);
    let second = admit(&pool, &options(RunType::Authoritative)).await?;
    assert_eq!(second.admission_seq(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn pipelines_supersede_without_changing_prior_output(pool: PgPool) -> TestResult {
    fixture(&pool).await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("first.json");
    let mut opts = options(RunType::Authoritative);
    opts.snapshot_uri = Some(path.display().to_string());
    let first = run(&pool, &opts).await?;
    assert_eq!(first.status, RunStatus::Published);
    assert_eq!(first.admission_seq, 1);
    assert_eq!(
        first.counts,
        PersistSummary {
            planned_orders: 1,
            planned_order_loads: 0,
            capacity_loads: 0,
            supplies: 1,
            requirements: 1,
            peggings: 1,
            actions: 1,
        }
    );
    assert!(first.warnings.is_empty());
    let original = load_run(&pool, first.run_id).await?;
    assert_eq!(snapshot_file::replay(File::open(path)?)?.1, original);
    let prior = state(&pool, first.run_id).await?;
    assert_completed(&prior, "published");

    opts.snapshot_uri = None;
    let second = run(&pool, &opts).await?;
    assert_eq!(second.status, RunStatus::Published);
    assert_eq!(second.admission_seq, 2);
    assert_eq!(second.counts, first.counts);
    let current = control(&pool).await?;
    assert_eq!(current.authoritative_run_id, Some(second.run_id));
    assert_eq!(current.published_admission_seq, 2);
    assert_completed(&state(&pool, second.run_id).await?, "published");
    let retired = state(&pool, first.run_id).await?;
    assert_completed(&retired, "superseded");
    assert_eq!(retired.completed_at, prior.completed_at);
    assert_eq!(load_run(&pool, first.run_id).await?, original);
    assert_eq!(load_run(&pool, second.run_id).await?, original);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firming_after_extraction_keeps_the_prior_plan(pool: PgPool) -> TestResult {
    fixture(&pool).await?;
    let opts = options(RunType::Authoritative);
    let prior = run(&pool, &opts).await?;
    let mut candidate = admit(&pool, &opts).await?;
    let data = extract_for_run(&pool, &candidate).await?;
    sqlx::query("UPDATE mrp_planning_control SET last_firming_seq = last_firming_seq + 1")
        .execute(&pool)
        .await?;
    persist(&pool, &candidate, &plan(&data.snapshot)?).await?;
    let before = control(&pool).await?;
    assert_eq!(before.authoritative_run_id, Some(prior.run_id));
    assert_eq!(publish(&pool, &mut candidate).await?, PublishOutcome::Stale);
    assert_eq!(control(&pool).await?, before);
    assert_completed(&state(&pool, prior.run_id).await?, "published");
    assert_completed(&state(&pool, candidate.run_id()).await?, "stale");
    let next = run(&pool, &opts).await?;
    assert_eq!(next.status, RunStatus::Published);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn publication_waits_for_firming_to_commit(pool: PgPool) -> TestResult {
    let prior = run(&pool, &options(RunType::Authoritative)).await?;
    let published = state(&pool, prior.run_id).await?;
    assert_completed(&published, "published");
    let mut candidate = ready(&pool, RunType::Authoritative).await?;
    let id = candidate.run_id();

    let mut firming = pool.begin().await?;
    sqlx::query("SELECT * FROM mrp_planning_control WHERE singleton_key FOR UPDATE")
        .execute(&mut *firming)
        .await?;
    let firmed: Control = sqlx::query_as(
        "UPDATE mrp_planning_control SET last_firming_seq = last_firming_seq + 1
         WHERE singleton_key RETURNING *",
    )
    .fetch_one(&mut *firming)
    .await?;
    assert_eq!(firmed.authoritative_run_id, Some(prior.run_id));

    let publisher = pool.clone();
    let mut task = tokio::spawn(async move { publish(&publisher, &mut candidate).await });
    // Observe the database wait so a slow task start cannot satisfy the timeout.
    timeout(Duration::from_secs(10), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks
                 WHERE relation = 'mrp_planning_control'::regclass
                   AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *firming)
            .await?;
            if blocked {
                return Ok::<(), sqlx::Error>(());
            }
            assert!(
                !task.is_finished(),
                "publication finished before firming committed"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert!(
        timeout(Duration::from_millis(100), &mut task)
            .await
            .is_err()
    );
    firming.commit().await?;

    let outcome = timeout(Duration::from_secs(10), task).await??;
    assert_eq!(outcome?, PublishOutcome::Stale);
    assert_completed(&state(&pool, id).await?, "stale");
    assert_eq!(control(&pool).await?, firmed);
    assert_eq!(state(&pool, prior.run_id).await?, published);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn earlier_admission_cannot_supersede_a_later_publication(pool: PgPool) -> TestResult {
    let mut earlier = ready(&pool, RunType::Authoritative).await?;
    assert_eq!(earlier.admission_seq(), 1);
    let later = common::seed_later_publication(&pool, earlier.run_id()).await?;
    let before = control(&pool).await?;
    assert_eq!(before.authoritative_run_id, Some(later));
    assert_eq!(before.published_admission_seq, 2);
    let published = state(&pool, later).await?;
    assert_completed(&published, "published");

    assert_eq!(publish(&pool, &mut earlier).await?, PublishOutcome::Stale);
    assert_completed(&state(&pool, earlier.run_id()).await?, "stale");
    assert_eq!(state(&pool, later).await?, published);
    assert_eq!(control(&pool).await?, before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn equal_admission_number_is_stale(pool: PgPool) -> TestResult {
    let mut candidate = ready(&pool, RunType::Authoritative).await?;
    sqlx::query("UPDATE mrp_planning_control SET published_admission_seq = $1")
        .bind(candidate.admission_seq())
        .execute(&pool)
        .await?;
    let before = control(&pool).await?;
    assert_eq!(publish(&pool, &mut candidate).await?, PublishOutcome::Stale);
    assert_eq!(control(&pool).await?, before);
    assert_completed(&state(&pool, candidate.run_id()).await?, "stale");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn incomplete_or_failed_run_cannot_publish(pool: PgPool) -> TestResult {
    let opts = options(RunType::Authoritative);
    let mut handle = admit(&pool, &opts).await?;
    let before = control(&pool).await?;
    let running = state(&pool, handle.run_id()).await?;
    assert!(
        publish(&pool, &mut handle)
            .await
            .is_err_and(|e| e.is_run_not_persisted())
    );
    assert_eq!(state(&pool, handle.run_id()).await?, running);
    extract_for_run(&pool, &handle).await?;
    assert!(
        publish(&pool, &mut handle)
            .await
            .is_err_and(|e| e.is_run_not_persisted())
    );
    assert_eq!(state(&pool, handle.run_id()).await?, running);
    assert!(
        admit(&pool, &opts)
            .await
            .is_err_and(|e| e.is_run_in_progress())
    );
    fail(&pool, &mut handle, "cancelled").await?;
    let failed = state(&pool, handle.run_id()).await?;
    assert!(
        publish(&pool, &mut handle)
            .await
            .is_err_and(|e| e.is_wrong_run_status())
    );
    assert_eq!(state(&pool, handle.run_id()).await?, failed);
    assert_eq!(control(&pool).await?, before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn completion_checks_type_and_requires_persisted_simulation(pool: PgPool) -> TestResult {
    let mut active = ready(&pool, RunType::Authoritative).await?;
    let before = control(&pool).await?;
    assert!(
        complete_simulation(&pool, &mut active)
            .await
            .is_err_and(|e| e.is_wrong_run_type())
    );
    let mut sim = admit(&pool, &options(RunType::Simulation)).await?;
    let running = state(&pool, sim.run_id()).await?;
    assert!(
        complete_simulation(&pool, &mut sim)
            .await
            .is_err_and(|e| e.is_run_not_persisted())
    );
    let data = extract_for_run(&pool, &sim).await?;
    persist(&pool, &sim, &plan(&data.snapshot)?).await?;
    assert!(
        publish(&pool, &mut sim)
            .await
            .is_err_and(|e| e.is_wrong_run_type())
    );
    assert_eq!(state(&pool, sim.run_id()).await?, running);
    complete_simulation(&pool, &mut sim).await?;
    assert_completed(&state(&pool, sim.run_id()).await?, "completed");
    assert!(
        complete_simulation(&pool, &mut sim)
            .await
            .is_err_and(|e| e.is_wrong_run_status())
    );
    assert_eq!(control(&pool).await?, before);
    assert_eq!(
        publish(&pool, &mut active).await?,
        PublishOutcome::Published
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulation_pipeline_finishes_while_control_is_locked(pool: PgPool) -> TestResult {
    fixture(&pool).await?;
    let published = run(&pool, &options(RunType::Authoritative)).await?;
    let before = control(&pool).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT * FROM mrp_planning_control FOR UPDATE")
        .execute(&mut *tx)
        .await?;
    let sim = timeout(
        Duration::from_secs(10),
        run(&pool, &options(RunType::Simulation)),
    )
    .await??;
    tx.rollback().await?;
    assert_eq!(sim.admission_seq, 0);
    assert_eq!(sim.status, RunStatus::Completed);
    assert_eq!(sim.counts, published.counts);
    assert_completed(&state(&pool, sim.run_id).await?, "completed");
    assert_eq!(control(&pool).await?, before);
    assert_completed(&state(&pool, published.run_id).await?, "published");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_supersession_rolls_back_the_entire_publication(pool: PgPool) -> TestResult {
    let opts = options(RunType::Authoritative);
    let prior = run(&pool, &opts).await?;
    let mut candidate = ready(&pool, RunType::Authoritative).await?;
    let before = control(&pool).await?;
    let published = state(&pool, prior.run_id).await?;
    let running = state(&pool, candidate.run_id()).await?;
    sqlx::query(
        "ALTER TABLE mrp_run ADD CONSTRAINT prevent_supersession CHECK (status <> 'superseded')",
    )
    .execute(&pool)
    .await?;
    let err = publish(&pool, &mut candidate)
        .await
        .err()
        .ok_or("expected rollback")?;
    assert!(
        err.is_database() && err.to_string().contains("prevent_supersession"),
        "{err}"
    );
    assert_eq!(control(&pool).await?, before);
    assert_eq!(state(&pool, prior.run_id).await?, published);
    assert_eq!(state(&pool, candidate.run_id()).await?, running);
    assert!(
        admit(&pool, &opts)
            .await
            .is_err_and(|e| e.is_run_in_progress())
    );
    sqlx::query("ALTER TABLE mrp_run DROP CONSTRAINT prevent_supersession")
        .execute(&pool)
        .await?;
    assert_eq!(
        publish(&pool, &mut candidate).await?,
        PublishOutcome::Published
    );
    Ok(())
}

async fn terminate_lock_session(pool: &PgPool) -> TestResult {
    // Terminate only this test database's session holding the WAMN-MRP lock.
    let terminated: bool = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid, 5000) FROM pg_locks
         WHERE database = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND locktype = 'advisory' AND granted AND objsubid = 1
           AND ((classid::bigint << 32) | objid::bigint) = $1",
    )
    .bind(i64::from_be_bytes(*b"WAMN-MRP"))
    .fetch_one(pool)
    .await?;
    assert!(terminated);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn timezone_change_after_session_loss_prevents_obsolete_publication(
    pool: PgPool,
) -> TestResult {
    let mut candidate = ready(&pool, RunType::Authoritative).await?;
    terminate_lock_session(&pool).await?;
    set_planning_timezone(&pool, "America/New_York").await?;
    let outcome = publish(&pool, &mut candidate).await;
    assert!(
        matches!(&outcome, Err(e) if e.is_wrong_run_status()),
        "{outcome:?}"
    );
    assert_eq!(state(&pool, candidate.run_id()).await?.status, "failed");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lost_lock_session_does_not_mask_committed_publication(pool: PgPool) -> TestResult {
    let mut candidate = ready(&pool, RunType::Authoritative).await?;
    terminate_lock_session(&pool).await?;
    assert_eq!(
        publish(&pool, &mut candidate).await?,
        PublishOutcome::Published
    );
    assert_eq!(
        control(&pool).await?.authoritative_run_id,
        Some(candidate.run_id())
    );
    assert_completed(&state(&pool, candidate.run_id()).await?, "published");
    Ok(())
}

async fn failed_pipeline(pool: &PgPool) -> TestResult<Error> {
    let opts = options(RunType::Authoritative);
    let err = run(pool, &opts)
        .await
        .err()
        .ok_or("pipeline unexpectedly succeeded")?;
    let id = sqlx::query_scalar("SELECT id FROM mrp_run WHERE admission_seq = 1")
        .fetch_one(pool)
        .await?;
    let failed = state(pool, id).await?;
    assert_eq!(failed.status, "failed");
    assert!(failed.completed_at.is_some());
    assert_eq!(failed.error_message, Some(err.to_string()));
    let after = control(pool).await?;
    assert_eq!(after.authoritative_run_id, None);
    assert_eq!(after.published_admission_seq, 0);
    let next = admit(pool, &opts).await?;
    assert_eq!(next.admission_seq(), 2);
    Ok(err)
}

#[sqlx::test(migrations = "../../migrations")]
async fn extraction_error_is_recorded_and_returned(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    sqlx::query("DELETE FROM location_calendar WHERE site_location_id = $1")
        .bind(f.site.id)
        .execute(&pool)
        .await?;
    assert!(failed_pipeline(&pool).await?.is_missing_calendar());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn hard_safety_stock_persists_a_node_shortage_and_firms_one_refill(
    pool: PgPool,
) -> TestResult {
    use mrp_core::{ActionTarget, ActionType, TriggerType, fixture::day};

    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 2).await?;
    f.stock("bin", item, 10).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 8, 0, 0)
        .await?;
    sqlx::query(
        "UPDATE item_planning_policy SET safety_stock_qty = 5, safety_stock_policy = 'hard'
         WHERE item_id = $1",
    )
    .bind(item)
    .execute(&pool)
    .await?;
    let opts = options(RunType::Authoritative);
    let first = run(&pool, &opts).await?.run_id;
    let loaded = load_run(&pool, first).await?;
    assert_eq!(loaded.planned_orders.len(), 1);
    let refill = &loaded.planned_orders[0];
    assert_eq!(refill.trigger_type, TriggerType::SafetyStockRefill);
    assert_eq!(refill.quantity, 3.into());
    assert_eq!(refill.available_date, day(2));
    assert_eq!(loaded.actions.len(), 1);
    let breach = &loaded.actions[0];
    assert_eq!(breach.target, ActionTarget::ItemSitePool);
    assert_eq!(breach.node, refill.node);
    assert_eq!(breach.action_type, ActionType::Shortage);
    assert_eq!(breach.scheduled_qty, Some(3.into()));
    assert_eq!(breach.scheduled_date, Some(day(0)));
    assert_eq!(breach.suggested_date, Some(day(2)));

    let id: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order
         WHERE mrp_run_id = $1 AND trigger_type = 'safety_stock_refill'",
    )
    .bind(first)
    .fetch_one(&pool)
    .await?;
    wamn_mrp::firm_planned_order(&pool, id).await?;
    let next = run(&pool, &opts).await?.run_id;
    let rerun = load_run(&pool, next).await?;
    assert!(rerun.planned_orders.is_empty());
    assert!(rerun.actions.contains(breach));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn forecast_and_safety_stock_publish_in_base_units(pool: PgPool) -> TestResult {
    use mrp_core::{DemandRef, ExtKey, SupplyRef, TriggerType, fixture::day};

    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 1).await?;
    sqlx::query("UPDATE item_planning_policy SET safety_stock_qty = 2 WHERE item_id = $1")
        .bind(item)
        .execute(&pool)
        .await?;
    f.stock("floor", item, 2).await?;
    f.uom = f.case;
    let bucket = f.forecast(item, "baseline", 1, 5).await?;
    let outcome = run(&pool, &options(RunType::Authoritative)).await?;
    assert_eq!(outcome.status, RunStatus::Published);
    assert_eq!(
        control(&pool).await?.authoritative_run_id,
        Some(outcome.run_id)
    );
    let result = load_run(&pool, outcome.run_id).await?;
    let forecast = result
        .requirement(&DemandRef::Forecast(ExtKey(bucket.to_string())))
        .ok_or("missing forecast requirement")?;
    assert_eq!(forecast.need_date, day(5));
    assert_eq!(forecast.required_qty, 12.into());
    assert_eq!(forecast.covered_on_time_qty, 12.into());
    assert_eq!(result.planned_orders.len(), 2);
    let refill = result
        .planned_orders
        .iter()
        .find(|o| o.trigger_type == TriggerType::SafetyStockRefill)
        .ok_or("missing refill")?;
    assert_eq!(refill.quantity, 2.into());
    let order = result
        .planned_orders
        .iter()
        .find(|o| o.trigger_type == TriggerType::MrpShortage)
        .ok_or("missing planned order for the forecast")?;
    assert_eq!(order.quantity, 10.into());
    assert_eq!(result.pegs(forecast.id).count(), 2);
    for (supply, qty) in [
        (SupplyRef::AggregatedInventory(forecast.node.clone()), 2),
        (SupplyRef::Planned(order.id), 10),
    ] {
        assert!(
            result
                .pegs(forecast.id)
                .any(|p| p.supply == supply && p.pegged_qty == qty.into())
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_route_fails_in_planning_and_preserves_the_error(pool: PgPool) -> TestResult {
    demand(&pool).await?;
    assert!(failed_pipeline(&pool).await?.is_planning_error());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn persistence_error_is_recorded_after_rollback(pool: PgPool) -> TestResult {
    fixture(&pool).await?;
    sqlx::query("ALTER TABLE mrp_pegging ADD CONSTRAINT reject_pegs CHECK (false)")
        .execute(&pool)
        .await?;
    let err = failed_pipeline(&pool).await?;
    assert!(
        err.is_database() && err.to_string().contains("reject_pegs"),
        "{err}"
    );
    let any: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM mrp_planned_order)")
        .fetch_one(&pool)
        .await?;
    assert!(!any);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn pipeline_preserves_extraction_warnings(pool: PgPool) -> TestResult {
    let dest = Fixture::new(pool.clone()).await?;
    let item = dest.item("part").await?;
    let mut origin = dest.clone();
    origin.site = dest.site("origin", dest.site.subsidiary, 127).await?;
    origin.policy(item, Policy::default()).await?;
    origin.buy(item, 1).await?;
    dest.transfer(item, origin.site.id, 8).await?;
    let order = dest.transfer_order("to", origin.site.id, 7, 4).await?;
    let line = dest.transfer_line(order, 1, item, 10, 0, 0).await?;
    let outcome = run(&pool, &options(RunType::Authoritative)).await?;
    assert_eq!(outcome.warnings.len(), 1);
    assert!(outcome.warnings[0].contains(&line.to_string()));
    Ok(())
}
