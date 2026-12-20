mod common;

use anyhow::Result;
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use common::{Fixture, SchedFixture, at};
use mrp_core::fixture::day;
use rust_decimal::Decimal;
use sched_core::MaterialConstraintMode;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{AssignScope, RunOptions, RunType, SkipReason, apply_schedule, assign_schedule};

#[sqlx::test(migrations = "../../migrations")]
async fn applied_work_supplies_the_next_plan_and_stays_frozen(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    wamn_mrp::set_planning_timezone(&pool, "Asia/Tokyo").await?;
    let product = f.item("assembly").await?;
    let part = f.item("part").await?;
    f.buy(part, 1).await?;
    f.stock("stock", part, 2).await?;
    let bom = f.bom("assembly", product).await?;
    f.component(bom, 1, part, 1, 0).await?;
    f.make(product, bom, 1).await?;
    sqlx::raw_sql(
        "UPDATE bom_operation SET run_rate = 1;
         INSERT INTO bom_operation
             (bom_revision_id, line_number, number, work_center_id, run_rate, type_id, status_id)
         SELECT bom_revision_id, 5, 'prep', work_center_id, 2, type_id, status_id FROM bom_operation;",
    )
    .execute(&pool)
    .await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, product, 2, 0, 4)
        .await?;
    let other = f.item("other").await?;
    f.buy(other, 1).await?;
    let changed = f.work_order("changed", other, 1, 0, 3, 6).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;

    let mrp = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(at(0)),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let first = wamn_mrp::run(&pool, &mrp).await?;
    let planned = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2",
    )
    .bind(first.run_id)
    .bind(product)
    .fetch_one(&pool)
    .await?;
    let firm = wamn_mrp::firm_planned_order(&pool, planned).await?;
    let work = wamn_mrp::convert_firm_planned_order(&pool, firm.id)
        .await?
        .order_id;

    // Prep, component demand and supply fall on three different local days.
    let s = SchedFixture { base: &f };
    let calendar = s.calendar("night").await?;
    let hour = TimeDelta::hours(1);
    let midnight = |offset| at(offset) - hour * 9;
    s.exception(calendar, midnight(1) - hour, midnight(1) + hour, true)
        .await?;
    s.exception(calendar, midnight(2), midnight(2) + hour * 5, true)
        .await?;
    s.resource("R", calendar, "work_center", Some(f.site.work_center))
        .await?;
    sqlx::query(
        "INSERT INTO sched_site_policy (site_location_id, frozen_time_fence_s) VALUES ($1, 86400)",
    )
    .bind(f.site.id)
    .execute(&pool)
    .await?;
    let mut opts = RunOptions {
        extract: s.options(),
        run_type: RunType::Authoritative,
    };
    opts.extract.mrp_run_id = Some(first.run_id);
    opts.extract.material_mode = MaterialConstraintMode::On;
    let schedule = wamn_sched::run(&pool, &opts).await?;
    assert_eq!(schedule.counts.orders, 2);

    sqlx::query("UPDATE work_order SET quantity = 2 WHERE id = $1")
        .bind(changed.id)
        .execute(&pool)
        .await?;
    assert!(
        apply_schedule(&pool, schedule.run_id, true)
            .await
            .is_err_and(|e| e.is_changed_orders())
    );
    let applied = apply_schedule(&pool, schedule.run_id, false).await?;
    assert_eq!(applied.skipped.len(), 1);
    assert_eq!(applied.skipped[0].work_order_id, changed.id);
    assert_eq!(applied.skipped[0].reason, SkipReason::Changed);
    let assigned = assign_schedule(&pool, schedule.run_id, &AssignScope::All).await?;
    assert_eq!(
        (
            assigned.assignments,
            assigned.operations,
            assigned.skipped_operations
        ),
        (1, 2, 1)
    );

    let next = wamn_mrp::run(&pool, &mrp).await?;
    assert_eq!(next.counts.planned_orders, 0);
    let supply: Vec<(Uuid, NaiveDate, Decimal)> = sqlx::query_as(
        "SELECT s.work_order_id, p.effective_avail_date, p.pegged_qty
         FROM mrp_requirement r
         JOIN mrp_pegging p ON (p.mrp_run_id, p.requirement_id) = (r.mrp_run_id, r.id)
         JOIN mrp_supply s ON (s.mrp_run_id, s.id) = (p.mrp_run_id, p.supply_id)
         WHERE r.mrp_run_id = $1 AND r.demand_sales_order_line_id = $2",
    )
    .bind(next.run_id)
    .bind(sale)
    .fetch_all(&pool)
    .await?;
    assert_eq!(supply, [(work, day(2), Decimal::from(2))]);
    let needs: Vec<NaiveDate> = sqlx::query_scalar(
        "SELECT r.need_date FROM mrp_requirement r
         JOIN work_order_operation_line l ON l.id = r.demand_work_order_operation_line_id
         JOIN work_order_operation o ON o.id = l.work_order_operation_id
         WHERE r.mrp_run_id = $1 AND o.work_order_id = $2 AND r.item_id = $3 AND o.line_number = 10",
    ).bind(next.run_id).bind(work).bind(part).fetch_all(&pool).await?;
    assert_eq!(needs, [day(1)]);

    opts.extract.mrp_run_id = Some(next.run_id);
    let published = wamn_sched::run(&pool, &opts).await?;
    let control: (Uuid, Uuid) =
        sqlx::query_as("SELECT authoritative_run_id, applied_run_id FROM sched_planning_control")
            .fetch_one(&pool)
            .await?;
    assert_eq!(control, (published.run_id, schedule.run_id));
    let frozen: (DateTime<Utc>, DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT o.due_at, s.scheduled_start_at, s.scheduled_end_at
         FROM sched_order o
         JOIN sched_operation_schedule s ON (s.sched_run_id, s.sched_order_id) = (o.sched_run_id, o.id)
         JOIN work_order w ON w.id = o.work_order_id
         JOIN work_order_operation op ON op.id = s.work_order_operation_id
         WHERE o.sched_run_id = $1 AND w.id = $2 AND s.line_number = 10 AND s.status = 'locked'
           AND o.due_at = w.required_completion_at AND s.scheduled_start_at = op.planned_start_at
           AND s.scheduled_end_at = op.planned_end_at AND s.scheduled_end_at = w.planned_end_at",
    ).bind(published.run_id).bind(work).fetch_one(&pool).await?;
    assert_eq!(frozen, (midnight(4), midnight(1), midnight(2) + hour));
    Ok(())
}
