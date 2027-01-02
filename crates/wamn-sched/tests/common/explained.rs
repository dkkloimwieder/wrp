//! The plant of the design of an explained schedule, planned by MRP.
//!
//! Stations M0 to M2 open Monday to Friday from 06:00 to 22:00. The purchased part X
//! arrives on Monday at 12:00. Orders O and P start first. Q needs O, S1 needs P, and S2
//! and T need Q. P is before Q on station M1.

use chrono::{DateTime, Duration, NaiveTime, Utc};
use uuid::Uuid;

use super::{Fixture, SchedFixture, at};

/// The plant, its sales lines and its MRP run.
#[derive(Debug)]
pub struct Example {
    /// Catalog and site.
    pub base: Fixture,
    /// Lines for S1, S2 and T. The first two end 10 and 18 hours late.
    pub lines: [Uuid; 3],
    /// Published plan.
    pub mrp_run: Uuid,
}

/// Returns an hour of a day. Day 0 is a Monday.
pub fn hour(day: i32, hour: i64) -> DateTime<Utc> {
    at(day) + Duration::hours(hour)
}

impl Example {
    /// Stores the plant and runs MRP.
    pub async fn new(pool: &sqlx::PgPool) -> anyhow::Result<Self> {
        let base = Fixture::new(pool.clone()).await?;
        let f = &base;
        let s = SchedFixture { base: f };
        let time = |hour| NaiveTime::from_hms_opt(hour, 0, 0).unwrap_or(NaiveTime::MIN);
        s.site_policy(time(12)).await?;
        let calendar = s.calendar("shifts").await?;
        for day in 0..5 {
            s.window(calendar, day, time(6), Some(time(22)), None)
                .await?;
        }
        let mut stations = Vec::new();
        for code in ["M0", "M1", "M2"] {
            stations.push(s.resource(code, calendar, "other", None).await?);
        }
        let part = f.item("X").await?;
        f.buy(part, 30).await?;
        f.purchase_line(f.purchase_order("X").await?, 1, part, 1, 0, 0)
            .await?;
        let mut boms = Vec::new();
        let mut items = Vec::new();
        for (name, station, hours, days) in [
            ("O", 0, 14, 0),
            ("P", 1, 10, 0),
            ("Q", 1, 8, 0),
            ("S1", 2, 4, 0),
            ("S2", 2, 4, 0),
            ("T", 2, 2, 2),
        ] {
            let item = f.item(name).await?;
            let bom = f.bom(name, item).await?;
            f.make(item, bom, days).await?;
            sqlx::query(
                "WITH policy AS (
                     INSERT INTO sched_bom_operation_policy (bom_operation_id, fixed_run_s)
                     VALUES ($1, $2 * 3600)
                 )
                 INSERT INTO sched_bom_operation_resource_req
                     (id, bom_operation_id, line_number, resource_id, is_primary)
                 VALUES (uuidv7(), $1, 1, $3, true)",
            )
            .bind(bom.operation)
            .bind(hours)
            .bind(stations[station])
            .execute(pool)
            .await?;
            items.push(item);
            boms.push(bom);
        }
        for (user, used) in [
            (1, part),
            (2, items[0]),
            (3, items[1]),
            (4, items[2]),
            (5, items[2]),
        ] {
            f.component(boms[user], 1, used, 1, 100).await?;
        }
        let sale = f.sales_order("sale").await?;
        let lines = [
            f.sales_line(sale, 1, items[3], 1, 0, 0).await?,
            f.sales_line(sale, 2, items[4], 1, 0, 0).await?,
            f.sales_line(sale, 3, items[5], 1, 0, 2).await?,
        ];
        let options = wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new(super::snapshot_at()),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        };
        let mrp_run = wamn_mrp::run(pool, &options).await?.run_id;
        Ok(Self {
            base,
            lines,
            mrp_run,
        })
    }

    /// Schedules from Monday at 06:00 to Friday at 22:00.
    pub fn options(&self) -> wamn_sched::RunOptions {
        let s = SchedFixture { base: &self.base };
        wamn_sched::RunOptions {
            run_type: wamn_sched::RunType::Authoritative,
            extract: wamn_sched::ExtractOptions {
                snapshot_at: hour(0, 6),
                horizon_end_at: hour(4, 22),
                material_mode: sched_core::MaterialConstraintMode::On,
                mrp_run_id: Some(self.mrp_run),
                ..s.options()
            },
        }
    }
}
