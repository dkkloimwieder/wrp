mod common;

use std::process::Command;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use common::{Fixture, SchedFixture, at};
use sched_core::{
    BookingPhase, ExtKey, LockedBooking, LockedState, MaterialConstraintMode, SchedTime,
};
use sqlx::{ConnectOptions, PgPool};
use uuid::Uuid;
use wamn_sched::{
    Extracted, RunOptions, RunStatus, RunType, SkipReason, apply_schedule, extract, run,
};

#[sqlx::test(migrations = "../../migrations")]
async fn cli_stores_fence_default_and_override(pool: PgPool) -> Result<()> {
    for ignore in [true, false] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wamn-sched"));
        cmd.env(
            "DATABASE_URL",
            pool.connect_options().to_url_lossy().as_str(),
        )
        .args(["run", "--horizon-days", "1"]);
        if ignore {
            cmd.arg("--ignore-frozen-time-fence");
        }
        let out = cmd.output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stored: bool = sqlx::query_scalar(
            "SELECT respect_frozen_time_fence FROM sched_run WHERE status = 'published'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(stored, !ignore);
    }
    Ok(())
}

fn instant(offset_s: i64) -> DateTime<Utc> {
    at(0) + TimeDelta::seconds(offset_s)
}

struct Job {
    base: Fixture,
    options: RunOptions,
    resource: Uuid,
    operation: Uuid,
}

impl Job {
    async fn new(pool: &PgPool) -> Result<Self> {
        let base = Fixture::new(pool.clone()).await?;
        let s = SchedFixture { base: &base };
        let calendar = s.calendar("shift").await?;
        s.exception(calendar, instant(10), instant(1000), true)
            .await?;
        let resource = s
            .resource(
                "machine",
                calendar,
                "work_center",
                Some(base.site.work_center),
            )
            .await?;
        let part = base.item("part").await?;
        base.buy(part, 1).await?;
        let order = base.work_order("job", part, 1, 0, 2, 3).await?;
        sqlx::query("UPDATE work_order_operation SET run_rate = 60")
            .execute(pool)
            .await?;
        sqlx::query(
            "INSERT INTO sched_site_policy (site_location_id, frozen_time_fence_s)
             VALUES ($1, 345600)",
        )
        .bind(base.site.id)
        .execute(pool)
        .await?;
        let options = RunOptions {
            extract: s.options(),
            run_type: RunType::Authoritative,
        };
        Ok(Self {
            base,
            options,
            resource,
            operation: order.operation,
        })
    }

    async fn apply(&self) -> Result<()> {
        let pool = &self.base.pool;
        let schedule = run(pool, &self.options).await?;
        assert_eq!(
            apply_schedule(pool, schedule.run_id, true)
                .await?
                .applied_operations,
            1
        );
        Ok(())
    }

    async fn read(&self) -> Result<Extracted> {
        Ok(extract(&self.base.pool, &self.options.extract).await?)
    }

    async fn explicit(&self) -> Result<()> {
        sqlx::query(
            "INSERT INTO sched_work_order_operation_policy (work_order_operation_id, locked)
             VALUES ($1, true)",
        )
        .bind(self.operation)
        .execute(&self.base.pool)
        .await?;
        Ok(())
    }

    fn booking(&self, phase: BookingPhase, start_at: i64, end_at: i64) -> LockedBooking {
        LockedBooking {
            resource_id: ExtKey(self.resource.to_string()),
            req_line_number: 1,
            quantity: 1,
            phase,
            start_at: SchedTime(start_at),
            end_at: SchedTime(end_at),
        }
    }
}

fn lock(data: &Extracted) -> Option<&LockedState> {
    data.snapshot.orders[0].operations[0].lock.as_ref()
}

fn warning(data: &Extracted, reason: &str) {
    assert_eq!(lock(data), None);
    assert_eq!(data.warnings.len(), 1);
    let text = &data.warnings[0];
    assert!(
        text.contains("work:test-job") && text.contains("test-job-10") && text.contains(reason),
        "{text}"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn automatic_freeze_uses_half_open_window_and_exact_booking(pool: PgPool) -> Result<()> {
    let mut job = Job::new(&pool).await?;
    job.apply().await?;
    sqlx::query("UPDATE sched_site_policy SET frozen_time_fence_s = 10")
        .execute(&pool)
        .await?;
    assert_eq!(lock(&job.read().await?), None);
    job.options.extract.snapshot_at = instant(1);
    assert_eq!(
        lock(&job.read().await?),
        Some(&LockedState::FrozenSchedule {
            start_at: SchedTime(9),
            end_at: SchedTime(69),
            bookings: vec![job.booking(BookingPhase::Run, 9, 69)],
        })
    );
    job.options.extract.snapshot_at = instant(11);
    assert_eq!(lock(&job.read().await?), None);
    job.options.extract.snapshot_at = instant(10);
    assert!(lock(&job.read().await?).is_some());
    job.options.extract.respect_frozen_time_fence = false;
    assert_eq!(lock(&job.read().await?), None);
    job.options.extract.respect_frozen_time_fence = true;
    sqlx::query("UPDATE sched_site_policy SET frozen_time_fence_s = 0")
        .execute(&pool)
        .await?;
    assert_eq!(lock(&job.read().await?), None);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn preserves_setup_and_run_segments_across_a_shift_break(pool: PgPool) -> Result<()> {
    let job = Job::new(&pool).await?;
    sqlx::raw_sql(
        "UPDATE work_order_operation SET setup_time = 5;
         UPDATE shift_calendar_exception SET end_at = start_at + interval '30 seconds';
         INSERT INTO shift_calendar_exception (id, shift_calendar_id, start_at, end_at, available)
         SELECT uuidv7(), shift_calendar_id,
                end_at + interval '1 minute', end_at + interval '2 minutes', true
         FROM shift_calendar_exception;",
    )
    .execute(&pool)
    .await?;
    job.apply().await?;
    assert_eq!(
        lock(&job.read().await?),
        Some(&LockedState::FrozenSchedule {
            start_at: SchedTime(10),
            end_at: SchedTime(135),
            bookings: vec![
                job.booking(BookingPhase::Setup, 10, 15),
                job.booking(BookingPhase::Run, 15, 40),
                job.booking(BookingPhase::Run, 100, 135)
            ],
        })
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn explicit_lock_ignores_window_and_option_but_must_still_have_work(
    pool: PgPool,
) -> Result<()> {
    let mut job = Job::new(&pool).await?;
    job.apply().await?;
    job.explicit().await?;
    sqlx::query("UPDATE sched_site_policy SET frozen_time_fence_s = 1")
        .execute(&pool)
        .await?;
    assert!(lock(&job.read().await?).is_some());
    job.options.extract.respect_frozen_time_fence = false;
    assert!(lock(&job.read().await?).is_some());
    job.options.extract.snapshot_at = instant(20);
    assert_eq!(
        lock(&job.read().await?),
        Some(&LockedState::FrozenSchedule {
            start_at: SchedTime(-10),
            end_at: SchedTime(50),
            bookings: vec![job.booking(BookingPhase::Run, -10, 50)],
        })
    );
    for offset_s in [70, 71] {
        job.options.extract.snapshot_at = instant(offset_s);
        warning(&job.read().await?, "ended");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn explicit_lock_needs_an_applied_row_and_both_dates_must_match(pool: PgPool) -> Result<()> {
    let job = Job::new(&pool).await?;
    job.explicit().await?;
    warning(&job.read().await?, "matching");
    job.apply().await?;
    assert!(lock(&job.read().await?).is_some());
    sqlx::query(
        "UPDATE work_order_operation SET planned_end_at = planned_end_at + interval '1 microsecond'",
    )
    .execute(&pool)
    .await?;
    warning(&job.read().await?, "matching");
    sqlx::raw_sql(
        "UPDATE sched_work_order_operation_policy SET locked = false;
         UPDATE work_order_operation SET planned_end_at = planned_end_at - interval '1 microsecond',
             planned_start_at = planned_start_at + interval '1 microsecond';",
    )
    .execute(&pool)
    .await?;
    let data = job.read().await?;
    assert_eq!(lock(&data), None);
    assert!(data.warnings.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn moved_operation_cannot_freeze_under_another_order(pool: PgPool) -> Result<()> {
    let job = Job::new(&pool).await?;
    job.apply().await?;
    let other = job
        .base
        .work_order("other", job.base.item("other").await?, 1, 0, 2, 3)
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 60, line_number = 20 WHERE id = $1")
        .bind(other.operation)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE work_order_operation SET work_order_id = $1 WHERE id = $2")
        .bind(other.id)
        .bind(job.operation)
        .execute(&pool)
        .await?;
    let moved = ExtKey(job.operation.to_string());
    for explicit in [false, true] {
        if explicit {
            job.explicit().await?;
        }
        let data = job.read().await?;
        let step = data
            .snapshot
            .orders
            .iter()
            .flat_map(|o| &o.operations)
            .find(|op| op.op_id == moved)
            .context("missing moved operation")?;
        assert_eq!(step.lock, None);
        if explicit {
            assert_eq!(data.warnings.len(), 1);
            assert!(data.warnings[0].contains("No matching applied schedule"));
        } else {
            assert!(data.warnings.is_empty());
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn started_work_keeps_only_a_running_lock(pool: PgPool) -> Result<()> {
    let job = Job::new(&pool).await?;
    job.apply().await?;
    job.explicit().await?;
    assert!(matches!(
        lock(&job.read().await?),
        Some(LockedState::FrozenSchedule { .. })
    ));
    SchedFixture { base: &job.base }
        .execution(job.operation, "work", instant(-5))
        .await?;
    assert!(matches!(
        lock(&job.read().await?),
        Some(LockedState::InProgress { .. })
    ));
    sqlx::query("UPDATE production_execution_operation SET ended_at = $1")
        .bind(at(0))
        .execute(&pool)
        .await?;
    assert_eq!(lock(&job.read().await?), None);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn drifted_order_waits_for_a_successful_apply(pool: PgPool) -> Result<()> {
    let job = Job::new(&pool).await?;
    let schedule = run(&pool, &job.options).await?;
    sqlx::query("UPDATE work_order SET quantity = 2")
        .execute(&pool)
        .await?;
    let result = apply_schedule(&pool, schedule.run_id, false).await?;
    assert_eq!(result.skipped[0].reason, SkipReason::Changed);
    assert_eq!(lock(&job.read().await?), None);
    job.apply().await?;
    assert!(lock(&job.read().await?).is_some());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_dates_do_not_freeze_alongside_applied_work(pool: PgPool) -> Result<()> {
    let job = Job::new(&pool).await?;
    job.apply().await?;
    SchedFixture { base: &job.base }.advisory_run().await?;
    sqlx::query("UPDATE bom_operation SET run_rate = 60")
        .execute(&pool)
        .await?;
    let firm = sqlx::query_scalar("SELECT id FROM mrp_firm_planned_order")
        .fetch_one(&pool)
        .await?;
    let converted = wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
    let data = job.read().await?;
    assert_eq!(data.snapshot.orders.len(), 2);
    for order in data.snapshot.orders {
        let step = &order.operations[0];
        if step.op_id.0 == job.operation.to_string() {
            assert!(step.lock.is_some());
        } else {
            assert_eq!(
                order.order_ref,
                sched_core::OrderRef::WorkOrder(ExtKey(converted.order_id.to_string()))
            );
            assert_eq!(step.prior_planned_start_at, Some(SchedTime(86400)));
            assert_eq!(step.lock, None);
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ejected_order_loses_its_freeze(pool: PgPool) -> Result<()> {
    let job = Job::new(&pool).await?;
    job.apply().await?;
    assert!(lock(&job.read().await?).is_some());
    sqlx::query("UPDATE work_order_operation SET run_rate = NULL")
        .execute(&pool)
        .await?;
    let data = job.read().await?;
    assert!(data.snapshot.orders.is_empty());
    assert_eq!(data.ejected_orders[0].operations[0].op_id, job.operation);
    assert!(data.warnings.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn changed_primary_line_or_selector_and_inactive_resource_prevent_freezing(
    pool: PgPool,
) -> Result<()> {
    let job = Job::new(&pool).await?;
    job.apply().await?;
    sqlx::query(
        "INSERT INTO sched_work_order_operation_resource_req
            (id, work_order_operation_id, line_number, resource_id, is_primary)
         VALUES (uuidv7(), $1, 2, $2, true)",
    )
    .bind(job.operation)
    .bind(job.resource)
    .execute(&pool)
    .await?;
    warning(&job.read().await?, "primary");
    let s = SchedFixture { base: &job.base };
    let group = s.group("other", None).await?;
    sqlx::query(
        "UPDATE sched_work_order_operation_resource_req
         SET line_number = 1, group_id = $1, resource_id = NULL",
    )
    .bind(group)
    .execute(&pool)
    .await?;
    warning(&job.read().await?, "primary");
    s.member(group, job.resource).await?;
    assert!(lock(&job.read().await?).is_some());
    sqlx::raw_sql(
        "DELETE FROM sched_work_order_operation_resource_req;
         UPDATE sched_resource SET active = false;",
    )
    .execute(&pool)
    .await?;
    warning(&job.read().await?, "inactive");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn zero_duration_has_no_booking_to_freeze(pool: PgPool) -> Result<()> {
    let mut job = Job::new(&pool).await?;
    sqlx::query(
        "INSERT INTO sched_work_order_operation_policy (work_order_operation_id, fixed_run_s)
         VALUES ($1, 0)",
    )
    .bind(job.operation)
    .execute(&pool)
    .await?;
    job.apply().await?;
    job.options.extract.snapshot_at = instant(-1);
    warning(&job.read().await?, "booking");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn next_publication_keeps_applied_times_despite_a_rate_change(pool: PgPool) -> Result<()> {
    let job = Job::new(&pool).await?;
    job.apply().await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 30")
        .execute(&pool)
        .await?;
    let outcome = run(&pool, &job.options).await?;
    assert_eq!(outcome.status, RunStatus::Published);
    let step: (String, DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "SELECT status, scheduled_start_at, scheduled_end_at
         FROM sched_operation_schedule WHERE sched_run_id = $1",
    )
    .bind(outcome.run_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(step, ("locked".into(), instant(10), instant(70)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn frozen_work_reports_blocked_material(pool: PgPool) -> Result<()> {
    let mut job = Job::new(&pool).await?;
    job.apply().await?;
    let mrp = wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new(at(0)),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?;
    sqlx::query(
        "INSERT INTO work_order_operation_line
             (work_order_operation_id, line_number, number, item_id, expected_quantity, type_id, status_id)
         VALUES ($1, 1, 'new-input', $2, 1,
             (SELECT id FROM work_order_operation_line_type WHERE code = 'input'),
             (SELECT id FROM work_order_operation_line_status WHERE code = 'open'))",
    )
    .bind(job.operation)
    .bind(job.base.item("component").await?)
    .execute(&pool)
    .await?;
    job.options.extract.mrp_run_id = Some(mrp.run_id);
    job.options.extract.material_mode = MaterialConstraintMode::On;
    let outcome = run(&pool, &job.options).await?;
    let messages: Vec<String> = sqlx::query_scalar(
        "SELECT exception_type FROM sched_exception_message WHERE sched_run_id = $1",
    )
    .bind(outcome.run_id)
    .fetch_all(&pool)
    .await?;
    assert!(
        messages.iter().any(|m| m == "locked_material_violation"),
        "{messages:?}"
    );
    Ok(())
}
