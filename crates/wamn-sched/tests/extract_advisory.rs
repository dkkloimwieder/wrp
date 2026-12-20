mod common;

use chrono::{DateTime, TimeDelta, Utc};
use common::{Fixture, SchedFixture, at};
use rust_decimal::Decimal;
use sched_core::{ExtKey, OrderRef, RunDuration, SchedTime};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{RunOptions, RunType, extract, run};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[sqlx::test(migrations = "../../migrations")]
async fn mrp_operations_wait_for_local_midnight_on_release_date(pool: PgPool) -> TestResult {
    check_starts(pool, at(0)).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn past_releases_keep_local_midnight_but_operations_wait_for_snapshot(
    pool: PgPool,
) -> TestResult {
    check_starts(pool, at(3)).await
}

async fn check_starts(pool: PgPool, snapshot_at: DateTime<Utc>) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    sqlx::query("UPDATE mrp_planning_control SET planning_timezone = 'Asia/Tokyo'")
        .execute(&pool)
        .await?;
    let mut options = s.options();
    options.snapshot_at = snapshot_at;
    options.mrp_run_id = Some(s.advisory_run().await?);
    f.work_order("A", f.item("part").await?, 1, 0, 0, 1).await?;
    let calendar = s.calendar("always").await?;
    s.exception(calendar, at(0), at(4), true).await?;
    s.resource("R", calendar, "work_center", Some(f.site.work_center))
        .await?;
    sqlx::raw_sql(
        "UPDATE work_order_operation SET run_rate = 1; UPDATE bom_operation SET run_rate = 1;",
    )
    .execute(&pool)
    .await?;

    let outcome = run(
        &pool,
        &RunOptions {
            run_type: RunType::Simulation,
            extract: options,
        },
    )
    .await?;
    let starts: Vec<(Option<DateTime<Utc>>, DateTime<Utc>)> = sqlx::query_as(
        "SELECT o.earliest_start_at, op.scheduled_start_at
         FROM sched_order o JOIN sched_operation_schedule op
           ON op.sched_run_id = o.sched_run_id AND op.sched_order_id = o.id
         WHERE o.sched_run_id = $1
         ORDER BY o.work_order_id IS NULL, o.firm_planned_order_id IS NULL",
    )
    .bind(outcome.run_id)
    .fetch_all(&pool)
    .await?;
    let [work, firm, planned] = starts.as_slice() else {
        return Err("expected one scheduled operation per order source".into());
    };
    assert_eq!(work.0, None);
    for ((earliest_start_at, start_at), day) in [(firm, 1), (planned, 2)] {
        let release_at = at(day) - TimeDelta::hours(9);
        assert_eq!(*earliest_start_at, Some(release_at));
        assert!(*start_at >= snapshot_at.max(release_at));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firmed_and_unclaimed_work_use_their_frozen_routes(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let item = f.item("part").await?;
    let old = f.bom("old", item).await?;
    let new = f.bom("new", item).await?;
    let source = f.make(item, new, 1).await?;
    s.group("crew", Some(f.site.work_center)).await?;
    sqlx::query("UPDATE bom_operation SET optional = true, run_rate = 5 WHERE id = $1")
        .bind(new.operation)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO sched_bom_operation_policy (bom_operation_id, fixed_run_s)
                 VALUES ($1, 45)",
    )
    .bind(old.operation)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO bom_operation
                (bom_revision_id, line_number, number, type_id, status_id, work_center_id)
                SELECT bom_revision_id, 20, 'retired', type_id,
                       (SELECT id FROM bom_operation_status WHERE code = 'inactive'), work_center_id
                FROM bom_operation WHERE id = $1 ORDER BY id",
    )
    .bind(new.operation)
    .execute(&pool)
    .await?;
    let run: Uuid = sqlx::query_scalar("INSERT INTO mrp_run
        (id, admission_seq, base_firming_seq, status, engine_version, snapshot_at, calc_horizon_date)
        VALUES (uuidv7(), 1, 0, 'running', 'test', '2026-01-05 00:00Z', '2026-02-01') RETURNING id")
        .fetch_one(&pool).await?;
    let claimed = Uuid::now_v7();
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    for (id, bom) in [(claimed, old), (second, new), (first, new)] {
        sqlx::query(
            "INSERT INTO mrp_planned_order
            (id, mrp_run_id, item_id, site_location_id, demand_pool_id, item_source_id,
             order_type, bom_id, bom_revision_id, quantity, required_release_date,
             release_date, receipt_date, available_date, trigger_type)
            VALUES ($1, $2, $3, $4, $5, $6, 'work', $7, $8, 2.500,
                    '2026-01-04', '2026-01-05', '2026-01-06', '2026-01-07', 'mrp_shortage')",
        )
        .bind(id)
        .bind(run)
        .bind(item)
        .bind(f.site.id)
        .bind(f.demand_pool)
        .bind(source)
        .bind(bom.id)
        .bind(bom.revision)
        .execute(&pool)
        .await?;
    }
    sqlx::query(
        "INSERT INTO mrp_planned_order
        (id, mrp_run_id, item_id, site_location_id, demand_pool_id, item_source_id,
         order_type, vendor_id, quantity, required_release_date, release_date, receipt_date,
         available_date, trigger_type)
        SELECT uuidv7(), mrp_run_id, item_id, site_location_id, demand_pool_id, item_source_id,
               'purchase', $1, quantity, required_release_date, release_date, receipt_date,
               available_date, trigger_type FROM mrp_planned_order WHERE id = $2 ORDER BY id",
    )
    .bind(f.vendor)
    .bind(claimed)
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        "UPDATE mrp_run SET status = 'published';
                   UPDATE mrp_planning_control SET planning_timezone = 'America/Chicago';",
    )
    .execute(&pool)
    .await?;
    let firm_planned_order: Uuid = sqlx::query_scalar("INSERT INTO mrp_firm_planned_order
        (id, origin_run_id, origin_planned_order_id, item_id, site_location_id, demand_pool_id,
         item_source_id, order_type, bom_id, bom_revision_id, quantity, release_date, receipt_date, available_date)
        SELECT uuidv7(), mrp_run_id, id, item_id, site_location_id, demand_pool_id, item_source_id,
               order_type, bom_id, bom_revision_id, quantity, release_date, receipt_date, available_date
        FROM mrp_planned_order WHERE id = $1 ORDER BY id RETURNING id")
        .bind(claimed).fetch_one(&pool).await?;

    let mut opts = s.options();
    assert!(extract(&pool, &opts).await?.snapshot.orders.is_empty());
    opts.mrp_run_id = Some(run);
    let data = extract(&pool, &opts).await?;
    assert!(data.work_order_inputs.is_empty());
    let orders = &data.snapshot.orders;
    assert_eq!(orders.len(), 3);
    for order in orders {
        // Chicago midnight on Jan 6 is 30 hours from Jan 5 midnight UTC.
        assert_eq!(order.due_at, SchedTime(108_000));
        assert_eq!(order.operations.len(), 1);
        let op = &order.operations[0];
        assert_eq!(op.prior_planned_start_at, None);
        assert_eq!(op.remaining_qty, Decimal::new(25, 1));
        if order.order_ref == OrderRef::FirmPlannedOrder(ExtKey(firm_planned_order.to_string())) {
            assert_eq!(
                order.durable_key,
                "firm_planned_order:test-part/test-site/COMMON/2026-01-05/2026-01-06/2.5"
            );
            assert_eq!(op.op_id.0, old.operation.to_string());
            assert_eq!(op.durable_key, "test-old-test-site-A-10");
            assert_eq!(op.run_duration, RunDuration::FixedSeconds(45));
        } else {
            let suffix = if order.order_ref == OrderRef::PlannedOrder(ExtKey(first.to_string())) {
                ""
            } else {
                assert_eq!(
                    order.order_ref,
                    OrderRef::PlannedOrder(ExtKey(second.to_string()))
                );
                "#2"
            };
            assert_eq!(
                order.durable_key,
                format!("planned:test-part/test-site/COMMON/2026-01-05/2026-01-06/2.5{suffix}")
            );
            assert_eq!(op.op_id.0, new.operation.to_string());
            assert_eq!(op.run_duration, RunDuration::RatePerHour(Decimal::from(5)));
        }
    }
    Ok(())
}
