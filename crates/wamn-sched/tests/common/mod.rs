//! Scheduling rows for a site in the MRP database fixture.
#![expect(
    dead_code,
    reason = "Each test binary uses a different subset of scheduling rows."
)]

pub(crate) mod explained;
#[path = "../../../wamn-mrp/tests/common/mod.rs"]
pub(crate) mod mrp;

use chrono::{DateTime, NaiveTime, Utc};
use sqlx::Result;
use uuid::Uuid;

pub use mrp::{Fixture, at, snapshot_at};

/// Adds scheduling data to an existing fixture's site.
#[derive(Debug)]
pub struct SchedFixture<'a> {
    /// Operational catalog and site.
    pub base: &'a Fixture,
}

impl SchedFixture<'_> {
    /// Publishes two orders on one route and firms the earlier one.
    pub async fn advisory_run(&self) -> anyhow::Result<Uuid> {
        let f = self.base;
        let item = f.item("planned").await?;
        f.make(item, f.bom("route", item).await?, 1).await?;
        let sale = f.sales_order("sale").await?;
        f.sales_line(sale, 1, item, 2, 0, 2).await?;
        f.sales_line(sale, 2, item, 3, 0, 3).await?;
        let run = wamn_mrp::run(
            &f.pool,
            &wamn_mrp::RunOptions {
                extract: wamn_mrp::ExtractOptions::new(snapshot_at()),
                run_type: wamn_mrp::RunType::Authoritative,
                snapshot_uri: None,
            },
        )
        .await?;
        let first = sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 ORDER BY receipt_date LIMIT 1",
        )
        .bind(run.run_id)
        .fetch_one(&f.pool)
        .await?;
        wamn_mrp::firm_planned_order(&f.pool, first).await?;
        Ok(run.run_id)
    }

    /// Creates an active shift calendar.
    pub async fn calendar(&self, code: &str) -> Result<Uuid> {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO shift_calendar (id, code, name) VALUES ($1, $2, $2)")
            .bind(id)
            .bind(code)
            .execute(&self.base.pool)
            .await?;
        Ok(id)
    }

    /// Adds a weekly shift with either a wall-clock end or a duration in seconds.
    pub async fn window(
        &self,
        calendar: Uuid,
        weekday: i16,
        start: NaiveTime,
        end: Option<NaiveTime>,
        duration_s: Option<i32>,
    ) -> Result<Uuid> {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO shift_calendar_window
             (id, shift_calendar_id, weekday, start_time, end_time, duration_s)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(id)
        .bind(calendar)
        .bind(weekday)
        .bind(start)
        .bind(end)
        .bind(duration_s)
        .execute(&self.base.pool)
        .await?;
        Ok(id)
    }

    /// Adds overtime when available, or downtime otherwise.
    pub async fn exception(
        &self,
        calendar: Uuid,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        available: bool,
    ) -> Result<Uuid> {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO shift_calendar_exception
             (id, shift_calendar_id, start_at, end_at, available)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(id)
        .bind(calendar)
        .bind(start)
        .bind(end)
        .bind(available)
        .execute(&self.base.pool)
        .await?;
        Ok(id)
    }

    /// Links a resource to its work center, equipment or employee when applicable.
    pub async fn resource(
        &self,
        code: &str,
        calendar: Uuid,
        resource_type: &str,
        source: Option<Uuid>,
    ) -> Result<Uuid> {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO sched_resource
             (id, site_location_id, code, name, shift_calendar_id, resource_type,
              work_center_id, equipment_id, employee_id)
             VALUES ($1, $2, $3, $3, $4, $5,
                     CASE WHEN $5 = 'work_center' THEN $6::uuid END,
                     CASE WHEN $5 = 'equipment' THEN $6 END,
                     CASE WHEN $5 = 'operator' THEN $6 END)",
        )
        .bind(id)
        .bind(self.base.site.id)
        .bind(code)
        .bind(calendar)
        .bind(resource_type)
        .bind(source)
        .execute(&self.base.pool)
        .await?;
        Ok(id)
    }

    /// Creates a resource group with an optional work center.
    pub async fn group(&self, code: &str, work_center: Option<Uuid>) -> Result<Uuid> {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO sched_resource_group (id, site_location_id, work_center_id, code, name)
             VALUES ($1, $2, $3, $4, $4)",
        )
        .bind(id)
        .bind(self.base.site.id)
        .bind(work_center)
        .bind(code)
        .execute(&self.base.pool)
        .await?;
        Ok(id)
    }

    /// Adds a resource to a group.
    pub async fn member(&self, group: Uuid, resource: Uuid) -> Result<()> {
        sqlx::query(
            "INSERT INTO sched_resource_group_member (group_id, resource_id, site_location_id)
             VALUES ($1, $2, $3)",
        )
        .bind(group)
        .bind(resource)
        .bind(self.base.site.id)
        .execute(&self.base.pool)
        .await?;
        Ok(())
    }

    /// Sets the site's local receiving cutoff.
    pub async fn site_policy(&self, cutoff: NaiveTime) -> Result<()> {
        sqlx::query(
            "INSERT INTO sched_site_policy (site_location_id, receiving_cutoff_time)
             VALUES ($1, $2)",
        )
        .bind(self.base.site.id)
        .bind(cutoff)
        .execute(&self.base.pool)
        .await?;
        Ok(())
    }

    /// Extracts a forward schedule for the given horizon.
    pub async fn snapshot(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> std::result::Result<sched_core::SchedulingSnapshot, wamn_sched::Error> {
        use sched_core::{CapacityMode, Direction, MaterialConstraintMode, PriorityPolicy};

        let options = wamn_sched::ExtractOptions {
            snapshot_at: start,
            horizon_end_at: end,
            capacity_mode: CapacityMode::Infinite,
            direction: Direction::Forward,
            material_mode: MaterialConstraintMode::Off,
            supply_links: None,
            material_scope: wamn_sched::MaterialScope::Operation,
            max_days_early: 0,
            priority_policy: PriorityPolicy::DueDate,
            fail_fast: false,
            mrp_run_id: None,
        };
        Ok(wamn_sched::extract(&self.base.pool, &options)
            .await?
            .snapshot)
    }

    /// Schedules four days from midnight UTC.
    pub fn options(&self) -> wamn_sched::ExtractOptions {
        wamn_sched::ExtractOptions {
            snapshot_at: snapshot_at(),
            horizon_end_at: at(4),
            capacity_mode: sched_core::CapacityMode::Finite,
            direction: sched_core::Direction::Forward,
            material_mode: sched_core::MaterialConstraintMode::Off,
            supply_links: None,
            material_scope: wamn_sched::MaterialScope::Operation,
            max_days_early: 0,
            priority_policy: sched_core::PriorityPolicy::DueDate,
            fail_fast: false,
            mrp_run_id: None,
        }
    }

    /// Starts an execution at the site's work center.
    pub async fn execution(
        &self,
        operation: Uuid,
        number: &str,
        start: DateTime<Utc>,
    ) -> Result<()> {
        sqlx::query(
            "WITH header AS (
                 INSERT INTO production_execution (number, site_location_id, started_at)
                 VALUES ($1, $2, $3) RETURNING id
             )
             INSERT INTO production_execution_operation
                 (production_execution_id, line_number, number, work_order_operation_id,
                  work_center_id, started_at)
             SELECT id, 1, $1, $4, $5, $3 FROM header",
        )
        .bind(number)
        .bind(self.base.site.id)
        .bind(start)
        .bind(operation)
        .bind(self.base.site.work_center)
        .execute(&self.base.pool)
        .await?;
        Ok(())
    }
}
