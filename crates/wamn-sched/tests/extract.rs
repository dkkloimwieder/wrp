mod common;

use chrono::TimeDelta;
use common::{at, snapshot_at};
use sched_core::{CapacityMode, Direction, MaterialConstraintMode, PriorityPolicy, SchedTime};
use sqlx::PgPool;
use wamn_sched::{ExtractOptions, extract};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn options() -> ExtractOptions {
    ExtractOptions {
        snapshot_at: snapshot_at() + TimeDelta::milliseconds(900),
        horizon_end_at: at(1) + TimeDelta::milliseconds(100),
        capacity_mode: CapacityMode::Infinite,
        direction: Direction::Backward,
        material_mode: MaterialConstraintMode::On,
        priority_policy: PriorityPolicy::PriorityDueDate,
        fail_fast: false,
        respect_frozen_time_fence: true,
        mrp_run_id: None,
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn control_read_requires_both_transaction_settings(pool: PgPool) -> TestResult {
    // Only the requested transaction can see the control row.
    sqlx::raw_sql(
        "UPDATE mrp_planning_control SET planning_timezone = 'America/Chicago';
         ALTER TABLE mrp_planning_control RENAME TO actual_control;
         CREATE VIEW mrp_planning_control AS
         SELECT * FROM actual_control
         WHERE current_setting('transaction_isolation') = 'repeatable read'
           AND current_setting('transaction_read_only') = 'on'
         ORDER BY singleton_key;",
    )
    .execute(&pool)
    .await?;
    let data = extract(&pool, &options()).await?;
    assert_eq!(data.planning_timezone, "America/Chicago");
    let config = data.snapshot.config;
    // Midnight to midnight UTC after dropping both fractions.
    assert_eq!(config.horizon_end_at, SchedTime(86_400));
    assert_eq!(config.capacity_mode, CapacityMode::Infinite);
    assert_eq!(config.direction, Direction::Backward);
    assert_eq!(config.material_mode, MaterialConstraintMode::On);
    assert_eq!(config.priority_policy, PriorityPolicy::PriorityDueDate);
    assert!(data.snapshot.orders.is_empty());
    assert!(data.work_order_inputs.is_empty());
    assert!(data.warnings.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn horizon_must_advance_by_a_whole_second(pool: PgPool) -> TestResult {
    let mut opts = options();
    for end in [
        at(-1),
        opts.snapshot_at,
        snapshot_at() + TimeDelta::milliseconds(999),
    ] {
        opts.horizon_end_at = end;
        assert!(
            extract(&pool, &opts)
                .await
                .is_err_and(|e| e.is_invalid_horizon())
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_timezone_names_the_stored_zone(pool: PgPool) -> TestResult {
    sqlx::query("UPDATE mrp_planning_control SET planning_timezone = 'No/Such_Zone'")
        .execute(&pool)
        .await?;
    let error = extract(&pool, &options())
        .await
        .err()
        .ok_or("accepted invalid timezone")?;
    assert!(error.is_invalid_timezone());
    assert!(error.to_string().contains("No/Such_Zone"));
    Ok(())
}
