//! A database with two sites, three work centers and a two-level product.
#![expect(dead_code, reason = "each test file uses another part of the factory")]
#![expect(clippy::expect_used, reason = "a failed step stops the test")]

#[path = "../../../wamn-mrp/tests/common/mod.rs"]
pub mod mrp;

use chrono::{DateTime, NaiveDate, Utc};
use mrp::Fixture;
use mrp::manufacturing::Bom;
use mrp::planning::{LotLimits, Policy};
use mrp_core::fixture::day;
use rust_decimal::Decimal;
use sim_core::settings::RunSettings;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{CompleteSettings, complete_settings};

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Calendar days that each plan of the tests covers.
pub const DISPLAY: u32 = 40;

pub fn decimal(text: &str) -> Decimal {
    text.parse().expect("a decimal")
}

/// Items of the factory. The west site makes the pump, the east site makes the motor.
#[derive(Debug, Clone)]
pub struct Factory {
    pub west: Fixture,
    pub east: Fixture,
    /// Made in the west from parts in both operations. Its yield is 90 percent.
    pub pump: Uuid,
    pub pump_bom: Bom,
    pub second_operation: Uuid,
    /// BOM lines of the shell, the kit and the motor.
    pub pump_lines: [Uuid; 3],
    /// Bought in the west, with one day of goods processing and some stock.
    pub shell: Uuid,
    /// A phantom of two bolts.
    pub kit: Uuid,
    pub bolt: Uuid,
    /// Made in the east and sent to the west.
    pub motor: Uuid,
    pub wire: Uuid,
    /// Bought with a lead time that is longer than the display horizon.
    pub slow: Uuid,
    pub valve: Uuid,
    /// Made from a gasket that MRP never orders.
    pub cap: Uuid,
    pub gasket: Uuid,
}

async fn run(pool: &PgPool, sql: &'static str) -> sqlx::Result<()> {
    sqlx::raw_sql(sql).execute(pool).await?;
    Ok(())
}

async fn operation(f: &Fixture, bom: Bom, line: i32, center: Uuid) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO bom_operation (bom_revision_id, line_number, number, work_center_id, type_id, status_id)
         SELECT bom_revision_id, $2, number || '-next', $3, type_id, status_id
         FROM bom_operation WHERE id = $1 RETURNING id",
    )
    .bind(bom.operation)
    .bind(line)
    .bind(center)
    .fetch_one(&f.pool)
    .await
}

fn multiple(multiple: i64, max: i64) -> LotLimits {
    LotLimits {
        min: Decimal::ZERO,
        max: Some(max.into()),
        multiple: Some(multiple.into()),
    }
}

impl Factory {
    /// Fills the database. All stations work on weekdays, some of them in two shifts.
    pub async fn new(pool: &PgPool, timezone: &str) -> TestResult<Self> {
        sqlx::query("UPDATE system_setting SET timezone = $1")
            .bind(timezone)
            .execute(pool)
            .await?;
        let west = Fixture::new(pool.clone()).await?;
        let mut east = west.clone();
        east.site = west.site("east", west.site.subsidiary, 0b001_1111).await?;
        let press: Uuid = sqlx::query_scalar(
            "INSERT INTO work_center (site_location_id, number, name, type_id, status_id)
             SELECT site_location_id, 'test-press', 'test-press', type_id, status_id
             FROM work_center WHERE id = $1 RETURNING id",
        )
        .bind(west.site.work_center)
        .fetch_one(pool)
        .await?;

        let slow_policy = Policy {
            gr_processing_days: 1,
            ..Policy::default()
        };
        let wire = east.item("wire").await?;
        east.buy(wire, 3).await?;
        let motor = east.item("motor").await?;
        let bom = east.bom("motor", motor).await?;
        east.component(bom, 1, wire, 3, Decimal::new(95_238_095, 6))
            .await?;
        east.make(motor, bom, 2).await?;
        west.policy(motor, slow_policy).await?;
        west.transfer(motor, east.site.id, 2).await?;

        let shell = west.item("shell").await?;
        west.policy(shell, slow_policy).await?;
        west.buy(shell, 4).await?;
        let bolt = west.item("bolt").await?;
        west.buy_with_limits(bolt, 2, multiple(10, 60)).await?;
        let kit = west.item("kit").await?;
        let phantom = Policy {
            phantom: true,
            ..Policy::default()
        };
        west.policy(kit, phantom).await?;
        let kit_bom = west.bom("kit", kit).await?;
        west.component(kit_bom, 1, bolt, 2, 100).await?;
        west.make(kit, kit_bom, 0).await?;

        let pump = west.item("pump").await?;
        let pump_bom = west.bom("pump", pump).await?;
        let second_operation = operation(&west, pump_bom, 20, press).await?;
        let second = Bom {
            operation: second_operation,
            ..pump_bom
        };
        let pump_lines = [
            west.component(pump_bom, 1, shell, 1, Decimal::new(98_039_216, 6))
                .await?,
            west.component(second, 1, kit, 2, 100).await?,
            west.component(second, 2, motor, 1, 100).await?,
        ];
        west.make(pump, pump_bom, 3).await?;

        let slow = west.item("slow").await?;
        west.buy(slow, 60).await?;
        let valve = west.item("valve").await?;
        let valve_bom = west.bom("valve", valve).await?;
        west.component(valve_bom, 1, slow, 1, 100).await?;
        west.make(valve, valve_bom, 1).await?;
        let gasket = west.item("gasket").await?;
        west.buy(gasket, 1).await?;
        let cap = west.item("cap").await?;
        let cap_bom = west.bom("cap", cap).await?;
        west.component(cap_bom, 1, gasket, 1, 100).await?;
        west.make(cap, cap_bom, 1).await?;

        run(
            pool,
            "UPDATE item SET unit_cost = 4;
             UPDATE item_planning_policy SET planning_method = 'none'
                 WHERE item_id = (SELECT id FROM item WHERE number = 'test-gasket');
             UPDATE work_center SET labor_rate = 30, overhead_rate = 50;
             UPDATE item_source SET standard_lot_qty = 5, order_multiple = 1, max_order_qty = 6
                 WHERE source_type = 'make'
                   AND item_id = (SELECT id FROM item WHERE number = 'test-pump');
             UPDATE item_source SET standard_lot_qty = 10
                 WHERE source_type = 'make' AND standard_lot_qty IS NULL;
             UPDATE item_source SET max_order_qty = 4 WHERE source_type = 'transfer';
             UPDATE bom_operation SET operation_yield_pct=90 WHERE line_number=20 AND bom_revision_id IN (SELECT s.bom_revision_id FROM item_source s JOIN item i ON i.id=s.item_id WHERE i.number='test-pump');
             UPDATE bom_operation SET run_rate = 2.5, setup_time = 1800;
             UPDATE bom_operation SET run_rate = 1.3, setup_time = 2700.5
                 WHERE number LIKE 'test-motor%';
             INSERT INTO shift_calendar VALUES (uuidv7(), 'early', 'Early'), (uuidv7(), 'both', 'Both');
             INSERT INTO shift_calendar_window
                 SELECT uuidv7(), c.id, d, w.s, w.e, NULL
                 FROM shift_calendar c CROSS JOIN generate_series(0, 4) d
                 JOIN (VALUES ('early', time '06:00', time '14:00'), ('both', '06:00', '14:00'),
                              ('both', '14:00', '22:00')) w(code, s, e) ON w.code = c.code;
             INSERT INTO shift_calendar_exception (id, shift_calendar_id, start_at, end_at, available)
                 SELECT uuidv7(), id, '2026-01-13T00:00Z', '2026-01-13T18:00Z', false
                 FROM shift_calendar WHERE code = 'both';
             INSERT INTO work_center_shift_calendar
                 SELECT w.id, c.id FROM work_center w JOIN shift_calendar c ON c.code = 'both';
             INSERT INTO sched_resource (id, site_location_id, code, name, shift_calendar_id,
                                         resource_type, work_center_id, efficiency_factor)
                 SELECT uuidv7(), w.site_location_id, w.number, w.number, c.id, 'work_center', w.id, 1
                 FROM work_center w JOIN shift_calendar c ON c.code = 'both';
             INSERT INTO sched_resource (id, site_location_id, code, name, shift_calendar_id,
                                         resource_type, efficiency_factor)
                 SELECT uuidv7(), w.site_location_id, 'press-2', 'press-2', c.id, 'tooling', 0.8
                 FROM work_center w JOIN shift_calendar c ON c.code = 'early'
                 WHERE w.number = 'test-press';
             INSERT INTO sched_resource_group (id, site_location_id, work_center_id, code, name)
                 SELECT uuidv7(), site_location_id, id, 'presses', 'presses' FROM work_center
                 WHERE number = 'test-press';
             INSERT INTO sched_resource_group_member (group_id, resource_id, site_location_id)
                 SELECT g.id, r.id, g.site_location_id FROM sched_resource_group g
                 JOIN sched_resource r ON r.code IN ('test-press', 'press-2');
             INSERT INTO sched_bom_operation_policy (bom_operation_id, queue_s, move_s, wait_s)
                 SELECT id, 600, 1200, 1800 FROM bom_operation WHERE number LIKE 'test-pump%';
             INSERT INTO sched_site_policy (site_location_id, receiving_cutoff_time)
                 SELECT id, CASE WHEN number = 'test-site' THEN time '09:30' ELSE '00:00' END
                 FROM location WHERE site;
             INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
                 SELECT calendar_id, '2026-01-14', false FROM location_calendar;",
        )
        .await?;
        // The west site works from Monday to Saturday.
        sqlx::query("UPDATE calendar SET workday_mask = 63 WHERE id = $1")
            .bind(west.site.calendar)
            .execute(pool)
            .await?;
        Ok(Self {
            west,
            east,
            pump,
            pump_bom,
            second_operation,
            pump_lines,
            shell,
            kit,
            bolt,
            motor,
            wire,
            slow,
            valve,
            cap,
            gasket,
        })
    }

    /// Adds stock, one open purchase and sales until about day 30.
    pub async fn demand(&self) -> TestResult<Uuid> {
        self.west.stock("shells", self.shell, 5).await?;
        self.west.stock("bolts", self.bolt, 25).await?;
        self.east.stock("wires", self.wire, 20).await?;
        let order = self.west.purchase_order("shells").await?;
        let purchase = self
            .west
            .purchase_line(order, 1, self.shell, 9, 2, 3)
            .await?;
        let sale = self.west.sales_order("pumps").await?;
        for (line, quantity, need) in [
            (1, 4, 6),
            (2, 13, 12),
            (3, 2, 13),
            (4, 7, 17),
            (5, 5, 21),
            (6, 6, 27),
        ] {
            let id = self
                .west
                .sales_line(sale, line, self.pump, quantity, 0, need)
                .await?;
            if line == 2 {
                self.west.sales_release(id, 1, 6, 11).await?;
                self.west.sales_release(id, 2, 7, 12).await?;
            }
        }
        let sale = self.west.sales_order("motors").await?;
        self.west.sales_line(sale, 1, self.motor, 3, 0, 9).await?;
        self.west.sales_line(sale, 2, self.bolt, 8, 0, 4).await?;
        // The part of the valve comes after the last day of a plan.
        self.west.sales_line(sale, 3, self.valve, 1, 0, 20).await?;
        // Only one of two gaskets is there.
        self.west.sales_line(sale, 4, self.cap, 2, 0, 10).await?;
        self.west.stock("gaskets", self.gasket, 1).await?;
        Ok(purchase)
    }
}

/// Settings of a run from day zero, with one policy for each name.
pub fn settings(days: u32, policies: &[&str]) -> RunSettings {
    let mut settings = sim_core::fixture::settings(days, policies);
    settings.start_date = day(0);
    for policy in &mut settings.policies {
        policy.display_horizon_days = DISPLAY;
    }
    settings
}

/// Replaces every omitted value of the settings, as the start of a run does.
pub async fn prepare(pool: &PgPool, run: RunSettings) -> Result<CompleteSettings, wamn_sim::Error> {
    complete_settings(pool, run.into()).await
}

/// Returns the first instant of a date in the planning time zone.
pub async fn midnight(pool: &PgPool, date: NaiveDate) -> sqlx::Result<DateTime<Utc>> {
    sqlx::query_scalar(concat!(
        "SELECT ",
        wamn_mrp::day_start_sql!("$1", "timezone"),
        " FROM system_setting"
    ))
    .bind(date)
    .fetch_one(pool)
    .await
}
