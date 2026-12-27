//! Checksums of the start data, and conditions that change it.

#[path = "common/factory.rs"]
mod factory;

use std::collections::BTreeSet;
use std::sync::Arc;

use factory::{Factory, TestResult, prepare, settings};
use mrp_core::ItemSource;
use serde_json::Value;
use sim_core::SimError;
use sim_core::input::StartData;
use sim_core::settings::{ByGroup, Change, Condition};
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool};
use wamn_sim::test_util::fingerprint_tables;
use wamn_sim::{SimulationSettings, StartedRun, read_record, start_data, start_run};

/// Tables that do not change a simulation or that must be empty for a start.
const LEFT_OUT: [&str; 22] = [
    // Results and the settings of a run.
    "_sqlx_migrations",
    "item_standard_cost",
    "mrp_action_message",
    "mrp_capacity_load",
    "mrp_firm_planned_order_load",
    "mrp_pegging",
    "mrp_planned_order",
    "mrp_planning_control",
    "mrp_requirement",
    "mrp_run",
    "mrp_supply",
    "sched_capacity_load",
    "sched_center_day",
    "sched_exception_message",
    "sched_gap",
    "sched_holder",
    "sched_planning_control",
    "sched_run",
    "sched_sale",
    "sched_start_reason",
    "sim_",
    "system_setting",
];
/// Values of the scheduler for real orders. The simulation uses those of the BOM.
const WORK: [&str; 2] = ["sched_work_order", "sched_transfer"];

#[sqlx::test(migrations = "../../migrations")]
async fn every_table_is_in_a_checksum_or_left_out_on_purpose(pool: PgPool) -> TestResult {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT relname::text FROM pg_class
         WHERE relkind IN ('r', 'p') AND relnamespace = 'public'::regnamespace",
    )
    .fetch_all(&pool)
    .await?;
    let listed: Vec<_> = fingerprint_tables().collect();
    let parts: BTreeSet<_> = listed.iter().copied().collect();
    assert_eq!(parts.len(), listed.len(), "a table is in two parts");
    let forgotten: Vec<_> = tables
        .iter()
        .filter(|table| {
            let left_out = LEFT_OUT.iter().chain(&WORK);
            let left_out = left_out.filter(|start| table.starts_with(**start)).count();
            left_out + usize::from(parts.contains(table.as_str())) != 1
        })
        .collect();
    assert!(forgotten.is_empty(), "{forgotten:?}");
    Ok(())
}

/// Runs a small simulation and returns the checksums that it stored.
async fn checksums(pool: &PgPool) -> TestResult<Value> {
    policy_checksums(pool, &["a"]).await
}
async fn policy_checksums(pool: &PgPool, names: &[&str]) -> TestResult<Value> {
    let run: StartedRun = loop {
        let settings = SimulationSettings::from(settings(2, names));
        match start_run(pool, settings).await {
            // PostgreSQL frees the lock of the last run a moment later.
            Err(error) if error.is_run_in_progress() => {}
            run => break run?,
        }
    };
    let id = run.run_id();
    run.complete(|_| ()).await?;
    let record = read_record(pool, id).await?;
    Ok(record.start_data.ok_or("checksums")?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_change_of_the_data_changes_only_the_checksum_of_its_part(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut last = checksums(&pool).await?;
    assert_eq!(policy_checksums(&pool, &["a", "b"]).await?, last);
    // The results of a run are not a part of the next start.
    assert_eq!(checksums(&pool).await?, last);

    // Another session writes times in another way.
    let options = pool.connect_options().as_ref().clone();
    let options = options.options([("TimeZone", "Asia/Tokyo"), ("DateStyle", "German")]);
    let other = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options)
        .await?;
    assert_eq!(checksums(&other).await?, last);
    other.close().await;

    for (sql, part) in [
        (
            "UPDATE item SET name = name || ' 2' WHERE number = 'test-bolt'",
            "catalog",
        ),
        ("UPDATE inventory SET quantity = quantity + 1", "stock"),
        (
            "UPDATE purchase_order_line SET ordered_quantity = ordered_quantity + 1",
            "purchases",
        ),
        (
            "UPDATE sales_order_line SET ordered_quantity = ordered_quantity + 1",
            "sales",
        ),
        (
            "INSERT INTO production_execution (number, site_location_id, started_at)
                 SELECT 'E', id, '2026-01-02' FROM location WHERE number = 'test-site'",
            "open_orders",
        ),
    ] {
        let changed = sqlx::query(AssertSqlSafe(sql)).execute(&pool).await?;
        assert!(changed.rows_affected() > 0, "{sql}");
        let next = checksums(&pool).await?;
        for name in ["catalog", "stock", "purchases", "sales", "open_orders"] {
            assert_eq!(next[name] != last[name], name == part, "{sql}: {name}");
        }
        last = next;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn changed_items_need_no_own_extraction_and_leave_the_stored_case_alone(
    pool: PgPool,
) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let plain = prepare(&pool, settings(5, &["a"])).await?;
    let expected = start_data(&pool, &plain).await?;
    let mut run = settings(5, &["a", "early", "stock"]);
    // The slow part needs 60 days, and now 40 more. The first range does not cover them.
    run.policies[1].item_settings.order_early_days = Some(ByGroup::All(Change::Set(40)));
    run.policies[2].item_settings.safety_stock_days = Some(ByGroup::All(Change::Set(9)));
    let data = start_data(&pool, &prepare(&pool, run).await?).await?;
    assert_eq!((data.cases.len(), data.bases.len()), (3, 1));
    assert!(data.cases.iter().all(|case| case.fault.is_none()));
    let last = |start: &StartData, case: usize| start.cases[case].horizons.values().max().copied();
    assert_eq!(data.cases[0].horizons, expected.cases[0].horizons);
    assert_eq!(data.cases[2].horizons, expected.cases[0].horizons);
    let [stored, early] = [last(&expected, 0), last(&data, 1)].map(|date| date.expect("a plan"));
    // The site works on six days of each week.
    assert!(early >= stored + chrono::Days::new(40), "{stored} {early}");
    let covered = data.bases[0].snapshot.calc_horizon_date;
    assert!(covered >= early && expected.bases[0].snapshot.calc_horizon_date < early);

    // The stored data has the same items, and both changed policies start with the same stock.
    let inputs = |case: usize| data.inputs(&data.cases[case]);
    assert_eq!(
        data.bases[0].snapshot.policies,
        expected.bases[0].snapshot.policies
    );
    assert!(Arc::ptr_eq(&inputs(0)?, &data.bases[0]));
    for case in [1, 2] {
        let changed = inputs(case)?;
        assert_ne!(changed.snapshot.policies, data.bases[0].snapshot.policies);
        assert_eq!(changed.opening.stock, data.bases[0].opening.stock);
        assert_eq!(changed.snapshot.sources, data.bases[0].snapshot.sources);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_changed_condition_leaves_the_case_of_the_stored_data_alone(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let plain = prepare(&pool, settings(5, &["a"])).await?;
    let expected = start_data(&pool, &plain).await?;
    let mut changed = plain.clone();
    let slow = Condition {
        transfer_days: Some(Change::Set(60)),
        sales_known_days: Some(Change::Set(3)),
        ..Condition::new("slow")
    };
    changed.run.conditions.push(slow);
    let data = start_data(&pool, &changed).await?;
    assert_eq!((data.cases.len(), data.conditions.len()), (2, 2));
    assert_eq!(data.bases.len(), 1);
    let (stored, only) = (&data.cases[0], &expected.cases[0]);
    assert_eq!(stored.horizons, only.horizons);
    assert!(stored.item_changes.is_empty() && stored.fault.is_none());
    let sources = |data: &StartData, case: usize| -> Result<Vec<ItemSource>, SimError> {
        let inputs = data.inputs(&data.cases[case])?;
        let mut sources = inputs.snapshot.sources.clone();
        sources.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(sources)
    };
    assert_eq!(sources(&data, 0)?, sources(&expected, 0)?);

    // The changed case is the stored case of a database with these transfer days.
    let rows =
        sqlx::query("UPDATE item_source SET lead_time_days = 60 WHERE source_type = 'transfer'")
            .execute(&pool)
            .await?;
    assert!(rows.rows_affected() > 0);
    let slow = start_data(&pool, &plain).await?;
    assert_ne!(slow.cases[0].horizons, only.horizons);
    assert_eq!(data.cases[1].horizons, slow.cases[0].horizons);
    assert_eq!(sources(&data, 1)?, sources(&slow, 0)?);
    // The snapshot of all cases covers the slow one.
    assert_eq!(
        data.bases[0].snapshot.calc_horizon_date,
        slow.bases[0].snapshot.calc_horizon_date
    );
    Ok(())
}
