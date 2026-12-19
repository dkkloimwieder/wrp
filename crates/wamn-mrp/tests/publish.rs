mod common;

use std::fs::File;
use std::time::Duration;

use chrono::{DateTime, Utc};
use common::planning::Policy;
use common::{Fixture, snapshot_at};
use mrp_core::plan;
use sqlx::PgPool;
use tokio::time::timeout;
use uuid::Uuid;
use wamn_mrp::persist::load_run;
use wamn_mrp::run::extract_for_run;
use wamn_mrp::{
    Error, ExtractOptions, PersistSummary, PublishOutcome, RunHandle, RunKind, RunOptions,
    RunStatus, admit, complete_simulation, fail, persist, publish, run, snapshot_file,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn options(kind: RunKind) -> RunOptions {
    RunOptions {
        extract: ExtractOptions::new(snapshot_at()),
        kind,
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

async fn ready(pool: &PgPool, kind: RunKind) -> TestResult<RunHandle> {
    let handle = admit(pool, &options(kind)).await?;
    let data = extract_for_run(pool, &handle).await?;
    persist(pool, &handle, &plan(&data.snapshot)?).await?;
    Ok(handle)
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct Control {
    authoritative_run_id: Option<Uuid>,
    published_admission_seq: i64,
    next_admission_seq: i64,
    last_acceptance_seq: i64,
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

#[sqlx::test(migrations = "../../migrations")]
async fn first_publication_releases_the_lock_and_rejects_a_second_publish(
    pool: PgPool,
) -> TestResult {
    let mut first = ready(&pool, RunKind::Authoritative).await?;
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
    let second = admit(&pool, &options(RunKind::Authoritative)).await?;
    assert_eq!(second.admission_seq(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn pipelines_supersede_without_changing_prior_output(pool: PgPool) -> TestResult {
    fixture(&pool).await?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("first.json");
    let mut opts = options(RunKind::Authoritative);
    opts.snapshot_uri = Some(path.display().to_string());
    let first = run(&pool, &opts).await?;
    assert_eq!(first.status, RunStatus::Published);
    assert_eq!(first.admission_seq, 1);
    assert_eq!(
        first.counts,
        PersistSummary {
            planned_orders: 1,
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
async fn acceptance_after_extraction_keeps_the_prior_plan(pool: PgPool) -> TestResult {
    fixture(&pool).await?;
    let opts = options(RunKind::Authoritative);
    let prior = run(&pool, &opts).await?;
    let mut candidate = admit(&pool, &opts).await?;
    let data = extract_for_run(&pool, &candidate).await?;
    sqlx::query("UPDATE mrp_planning_control SET last_acceptance_seq = last_acceptance_seq + 1")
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
async fn publication_waits_for_acceptance_to_commit(pool: PgPool) -> TestResult {
    let prior = run(&pool, &options(RunKind::Authoritative)).await?;
    let published = state(&pool, prior.run_id).await?;
    assert_completed(&published, "published");
    let mut candidate = ready(&pool, RunKind::Authoritative).await?;
    let id = candidate.run_id();

    let mut acceptance = pool.begin().await?;
    sqlx::query("SELECT * FROM mrp_planning_control WHERE singleton_key FOR UPDATE")
        .execute(&mut *acceptance)
        .await?;
    let accepted: Control = sqlx::query_as(
        "UPDATE mrp_planning_control SET last_acceptance_seq = last_acceptance_seq + 1
         WHERE singleton_key RETURNING *",
    )
    .fetch_one(&mut *acceptance)
    .await?;
    assert_eq!(accepted.authoritative_run_id, Some(prior.run_id));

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
            .fetch_one(&mut *acceptance)
            .await?;
            if blocked {
                return Ok::<(), sqlx::Error>(());
            }
            assert!(
                !task.is_finished(),
                "publication finished before acceptance committed"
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
    acceptance.commit().await?;

    let outcome = timeout(Duration::from_secs(10), task).await??;
    assert_eq!(outcome?, PublishOutcome::Stale);
    assert_completed(&state(&pool, id).await?, "stale");
    assert_eq!(control(&pool).await?, accepted);
    assert_eq!(state(&pool, prior.run_id).await?, published);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn earlier_admission_cannot_supersede_a_later_publication(pool: PgPool) -> TestResult {
    let mut earlier = ready(&pool, RunKind::Authoritative).await?;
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
    let mut candidate = ready(&pool, RunKind::Authoritative).await?;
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
    let opts = options(RunKind::Authoritative);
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
async fn completion_checks_kind_and_requires_persisted_simulation(pool: PgPool) -> TestResult {
    let mut active = ready(&pool, RunKind::Authoritative).await?;
    let before = control(&pool).await?;
    assert!(
        complete_simulation(&pool, &mut active)
            .await
            .is_err_and(|e| e.is_wrong_run_kind())
    );
    let mut sim = admit(&pool, &options(RunKind::Simulation)).await?;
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
            .is_err_and(|e| e.is_wrong_run_kind())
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
    let published = run(&pool, &options(RunKind::Authoritative)).await?;
    let before = control(&pool).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT * FROM mrp_planning_control FOR UPDATE")
        .execute(&mut *tx)
        .await?;
    let sim = timeout(
        Duration::from_secs(10),
        run(&pool, &options(RunKind::Simulation)),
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
    let opts = options(RunKind::Authoritative);
    let prior = run(&pool, &opts).await?;
    let mut candidate = ready(&pool, RunKind::Authoritative).await?;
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

#[sqlx::test(migrations = "../../migrations")]
async fn lost_lock_session_does_not_mask_committed_publication(pool: PgPool) -> TestResult {
    let mut candidate = ready(&pool, RunKind::Authoritative).await?;
    // Terminate only this test database's session holding the WAMN-MRP lock.
    let terminated: bool = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid, 5000) FROM pg_locks
         WHERE database = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND locktype = 'advisory' AND granted AND objsubid = 1
           AND ((classid::bigint << 32) | objid::bigint) = $1",
    )
    .bind(i64::from_be_bytes(*b"WAMN-MRP"))
    .fetch_one(&pool)
    .await?;
    assert!(terminated);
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
    let opts = options(RunKind::Authoritative);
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
    use mrp_core::{Action, ActionTarget, TriggerKind, fixture::day};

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
    let opts = options(RunKind::Authoritative);
    let first = run(&pool, &opts).await?.run_id;
    let loaded = load_run(&pool, first).await?;
    assert_eq!(loaded.planned_orders.len(), 1);
    let refill = &loaded.planned_orders[0];
    assert_eq!(refill.trigger_kind, TriggerKind::SafetyStockRefill);
    assert_eq!(refill.quantity, 3.into());
    assert_eq!(refill.available_date, day(2));
    assert_eq!(loaded.actions.len(), 1);
    let breach = &loaded.actions[0];
    assert_eq!(breach.target, ActionTarget::Node);
    assert_eq!(breach.node, refill.node);
    assert_eq!(breach.action, Action::Shortage);
    assert_eq!(breach.scheduled_qty, Some(3.into()));
    assert_eq!(breach.scheduled_date, Some(day(0)));
    assert_eq!(breach.suggested_date, Some(day(2)));

    let id: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND trigger_kind = 'safety_stock_refill'",
    )
    .bind(first)
    .fetch_one(&pool)
    .await?;
    wamn_mrp::accept_proposal(&pool, id).await?;
    let next = run(&pool, &opts).await?.run_id;
    let rerun = load_run(&pool, next).await?;
    assert!(rerun.planned_orders.is_empty());
    assert!(rerun.actions.contains(breach));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unsupported_forecast_respects_scenario_scope_and_calculation_horizon(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 1).await?;
    let mut opts = options(RunKind::Simulation);
    let snapshot = wamn_mrp::extract(&pool, &opts.extract).await?.snapshot;
    let cutoff = snapshot.calc_horizon_date;
    assert!(cutoff > snapshot.display_horizon_date);
    sqlx::query(
        "INSERT INTO demand_forecast
            (id, item_id, site_location_id, demand_pool_id, bucket_date, quantity, uom_id, scenario)
         VALUES (uuidv7(), $1, $2, $3, $4, 0, $5, 'baseline'),
                (uuidv7(), $1, $2, $3, $4, 5, $5, 'growth')",
    )
    .bind(item)
    .bind(f.site.id)
    .bind(f.demand_pool)
    .bind(cutoff)
    .bind(f.uom)
    .execute(&pool)
    .await?;
    wamn_mrp::extract(&pool, &opts.extract).await?;
    opts.extract.forecast_scenario = "growth".into();
    opts.extract.scope_subsidiary_id = Some(f.subsidiary("other").await?);
    wamn_mrp::extract(&pool, &opts.extract).await?;
    opts.extract.scope_subsidiary_id = Some(f.site.subsidiary);
    sqlx::query("UPDATE demand_forecast SET bucket_date = $1::date + 1 WHERE scenario = 'growth'")
        .bind(cutoff)
        .execute(&pool)
        .await?;
    let after = wamn_mrp::extract(&pool, &opts.extract).await?;
    assert_eq!(after.snapshot.calc_horizon_date, cutoff);
    sqlx::query("UPDATE demand_forecast SET bucket_date = $1 WHERE scenario = 'growth'")
        .bind(cutoff)
        .execute(&pool)
        .await?;
    let err = run(&pool, &opts)
        .await
        .err()
        .ok_or("simulation ignored forecast demand")?;
    assert!(err.is_unsupported_policy());
    let message = err.to_string();
    assert!(message.contains("forecast"), "{message}");
    assert!(message.contains(&item.to_string()));
    assert!(message.contains(&f.site.id.to_string()));
    let id = sqlx::query_scalar("SELECT id FROM mrp_run WHERE simulation")
        .fetch_one(&pool)
        .await?;
    let failed = state(&pool, id).await?;
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.error_message, Some(message));

    sqlx::query("UPDATE item_planning_policy SET planning_method = 'none' WHERE item_id = $1")
        .bind(item)
        .execute(&pool)
        .await?;
    assert_eq!(run(&pool, &opts).await?.status, RunStatus::Completed);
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
    let outcome = run(&pool, &options(RunKind::Authoritative)).await?;
    assert_eq!(outcome.warnings.len(), 1);
    assert!(outcome.warnings[0].contains(&line.to_string()));
    Ok(())
}
