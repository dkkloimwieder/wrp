//! A late chain of lots on one machine, with an MRP run and a scheduling run on each day.
//!
//! A pump needs a motor. Each takes all eight hours of one day on the same
//! machine. The shop has no other work. The factory does what the schedule says.

#[path = "common/factory.rs"]
mod factory;

use chrono::{DateTime, NaiveDate, Utc};
use factory::TestResult;
use factory::mrp::{Fixture, at};
use mrp_core::fixture::day;
use sched_core::material::MaterialScope;
use sched_core::{CapacityMode, Direction, MaterialConstraintMode, PriorityPolicy};
use sqlx::PgPool;
use uuid::Uuid;

/// Days until a test stops to wait.
const DAYS: i32 = 12;

#[derive(Debug, Clone, Copy)]
struct Case {
    /// Need date of the only sale.
    need: i32,
    plan_capacity: bool,
    /// The machine stands still on this day, against the schedule.
    stop: Option<i32>,
    max_days_early: i32,
}

impl Default for Case {
    fn default() -> Self {
        Self {
            need: 5,
            plan_capacity: true,
            stop: None,
            max_days_early: 0,
        }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct Scheduled {
    firm: Option<Uuid>,
    item_id: Uuid,
    release_date: NaiveDate,
    due_at: DateTime<Utc>,
    scheduled_start_at: Option<DateTime<Utc>>,
}

struct Shop {
    base: Fixture,
    wire: Uuid,
    motor: Uuid,
    pump: Uuid,
}

impl Shop {
    async fn new(pool: &PgPool, need: i32) -> TestResult<Self> {
        let base = Fixture::new(pool.clone()).await?;
        let wire = base.item("wire").await?;
        base.buy(wire, 1).await?;
        base.stock("wires", wire, 100).await?;
        let motor = base.item("motor").await?;
        let bom = base.bom("motor", motor).await?;
        base.component(bom, 1, wire, 1, 100).await?;
        base.make(motor, bom, 1).await?;
        let pump = base.item("pump").await?;
        let bom = base.bom("pump", pump).await?;
        base.component(bom, 1, motor, 1, 100).await?;
        base.make(pump, bom, 1).await?;
        let sale = base.sales_order("sale").await?;
        base.sales_line(sale, 1, pump, 1, 0, need).await?;
        sqlx::raw_sql(
            "UPDATE bom_operation SET run_rate = 0.125, setup_time = 0;
             UPDATE system_setting SET capacity_limit_pct = 100;
             INSERT INTO shift_calendar VALUES (uuidv7(), 'day', 'Day');
             INSERT INTO shift_calendar_window
                 SELECT uuidv7(), c.id, d, time '06:00', time '14:00', NULL
                 FROM shift_calendar c CROSS JOIN generate_series(0, 6) d;
             INSERT INTO work_center_shift_calendar
                 SELECT w.id, c.id FROM work_center w, shift_calendar c;
             INSERT INTO sched_resource (id, site_location_id, code, name, shift_calendar_id,
                                         resource_type, work_center_id, efficiency_factor)
                 SELECT uuidv7(), w.site_location_id, w.number, w.number, c.id, 'work_center', w.id, 1
                 FROM work_center w, shift_calendar c;",
        )
        .execute(pool)
        .await?;
        Ok(Self {
            base,
            wire,
            motor,
            pump,
        })
    }

    /// Adds an open work order of one day that should have ended on day -1.
    ///
    /// Its part arrives long after the test, so the order never starts.
    async fn add_stuck_job(&self) -> TestResult {
        let bolt = self.base.item("bolt").await?;
        self.base.buy(bolt, 35).await?;
        let gear = self.base.item("gear").await?;
        let bom = self.base.bom("gear", gear).await?;
        self.base.component(bom, 1, bolt, 1, 100).await?;
        self.base.make(gear, bom, 1).await?;
        let sale = self.base.sales_order("late sale").await?;
        self.base.sales_line(sale, 1, gear, 1, 0, -1).await?;
        let job = self.base.work_order("stuck", gear, 1, 0, -3, -1).await?;
        self.base.work_order_input(job, 1, bolt, 1, 0, 100).await?;
        sqlx::query("UPDATE work_order_operation SET run_rate = 0.125, setup_time = 0")
            .execute(&self.base.pool)
            .await?;
        sqlx::query("UPDATE bom_operation SET run_rate = 0.125, setup_time = 0")
            .execute(&self.base.pool)
            .await?;
        Ok(())
    }

    /// Adds an item of one machine day with a sale of one unit.
    async fn add_item(&self, label: &str, need: i32) -> TestResult<Uuid> {
        let item = self.base.item(label).await?;
        let bom = self.base.bom(label, item).await?;
        self.base.component(bom, 1, self.wire, 1, 100).await?;
        self.base.make(item, bom, 1).await?;
        let sale = self.base.sales_order(&format!("{label} sale")).await?;
        self.base.sales_line(sale, 1, item, 1, 0, need).await?;
        sqlx::query("UPDATE bom_operation SET run_rate = 0.125, setup_time = 0")
            .execute(&self.base.pool)
            .await?;
        Ok(item)
    }

    /// Returns the existing hours of each day in the published plan.
    async fn existing_hours(&self) -> TestResult<Vec<(NaiveDate, i64)>> {
        Ok(sqlx::query_as(
            "SELECT l.load_date, l.existing_s / 3600 FROM mrp_capacity_load l
             JOIN mrp_planning_control c ON c.authoritative_run_id = l.mrp_run_id
             WHERE l.existing_s > 0 ORDER BY l.load_date",
        )
        .fetch_all(&self.base.pool)
        .await?)
    }

    async fn plan(&self, today: i32, case: Case) -> TestResult<Vec<Scheduled>> {
        let pool = &self.base.pool;
        let options = wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions {
                display_horizon_days: 40,
                plan_capacity: Some(case.plan_capacity),
                ..wamn_mrp::ExtractOptions::new(at(today))
            },
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        };
        let mrp = wamn_mrp::run(pool, &options).await?.run_id;
        let options = wamn_sched::RunOptions {
            extract: wamn_sched::ExtractOptions {
                snapshot_at: at(today),
                horizon_end_at: at(today + 40),
                capacity_mode: CapacityMode::Finite,
                direction: Direction::Forward,
                material_mode: MaterialConstraintMode::On,
                supply_links: None,
                material_scope: MaterialScope::Operation,
                max_days_early: case.max_days_early,
                priority_policy: PriorityPolicy::DueDate,
                fail_fast: true,
                mrp_run_id: Some(mrp),
            },
            run_type: wamn_sched::RunType::Authoritative,
        };
        let run = wamn_sched::run(pool, &options).await?.run_id;
        Ok(sqlx::query_as(
            "SELECT f.id AS firm, p.item_id, p.release_date, o.due_at, s.scheduled_start_at
             FROM sched_operation_schedule s
             JOIN sched_order o ON o.id = s.sched_order_id
             LEFT JOIN mrp_firm_planned_order f ON f.id = o.firm_planned_order_id
                OR f.origin_planned_order_id = o.planned_order_id
             JOIN mrp_planned_order p ON p.id = coalesce(o.planned_order_id, f.origin_planned_order_id)
             WHERE s.sched_run_id = $1 ORDER BY s.scheduled_start_at, p.id",
        )
        .bind(run)
        .fetch_all(pool)
        .await?)
    }

    // Due times of the pump in the published schedule.
    async fn due_times_of_the_pump(&self) -> TestResult<Vec<DateTime<Utc>>> {
        Ok(sqlx::query_scalar(
            "SELECT o.due_at FROM sched_order o
             JOIN sched_planning_control c ON c.authoritative_run_id = o.sched_run_id
             WHERE o.item_id = $1",
        )
        .bind(self.pump)
        .fetch_all(&self.base.pool)
        .await?)
    }

    // One machine makes one unit on a day. The next plan sees only the stock.
    async fn make(&self, item: Uuid, today: i32) -> TestResult {
        let part = if item == self.pump {
            self.motor
        } else {
            self.wire
        };
        sqlx::query("UPDATE inventory SET quantity = quantity - 1 WHERE item_id = $1")
            .bind(part)
            .execute(&self.base.pool)
            .await?;
        self.base.stock(&format!("made-{today}"), item, 1).await?;
        Ok(())
    }
}

/// Returns the day on which the machine makes the pump.
async fn day_of_the_pump(pool: &PgPool, case: Case) -> TestResult<Option<i32>> {
    produce(&Shop::new(pool, case.need).await?, case).await
}

async fn produce(shop: &Shop, case: Case) -> TestResult<Option<i32>> {
    for today in 0..DAYS {
        for lot in shop.plan(today, case).await? {
            let starts = lot.scheduled_start_at.map(|at| at.date_naive());
            if starts != Some(day(today)) || case.stop == Some(today) {
                continue;
            }
            // Replace the firm supply with the stock that the shop just made.
            let firm = lot.firm.ok_or("the lot starting today must be firm")?;
            wamn_mrp::unfirm_planned_orders(&shop.base.pool, &[firm]).await?;
            shop.make(lot.item_id, today).await?;
            if lot.item_id == shop.pump {
                return Ok(Some(today));
            }
        }
    }
    Ok(None)
}

#[sqlx::test(migrations = "../../migrations")]
async fn without_a_stop_the_pump_is_in_time(pool: PgPool) -> TestResult {
    let case = Case::default();
    assert_eq!(day_of_the_pump(&pool, case).await?, Some(4));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_stop_of_one_day_delays_the_pump_by_one_day(pool: PgPool) -> TestResult {
    // The motor should start on day 3. The pump then needs day 4, so both are late.
    let case = Case {
        stop: Some(3),
        ..Case::default()
    };
    assert_eq!(day_of_the_pump(&pool, case).await?, Some(5));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_stop_has_the_same_result_with_capacity_off(pool: PgPool) -> TestResult {
    let case = Case {
        plan_capacity: false,
        stop: Some(3),
        ..Case::default()
    };
    assert_eq!(day_of_the_pump(&pool, case).await?, Some(5));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_chain_that_starts_too_late_takes_its_two_days(pool: PgPool) -> TestResult {
    let case = Case {
        need: 1,
        ..Case::default()
    };
    assert_eq!(day_of_the_pump(&pool, case).await?, Some(1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_later_plan_keeps_the_first_due_time(pool: PgPool) -> TestResult {
    let shop = Shop::new(&pool, 5).await?;
    // The factory does nothing. The sale needs the pump on day 5. The motor is
    // due on the original release date of the pump.
    for today in 0..9 {
        let lots = shop.plan(today, Case::default()).await?;
        assert_eq!(lots.len(), 2);
        let due = |item| {
            let mut rows = lots.iter().filter(|lot| lot.item_id == item);
            rows.next().expect("one lot for each item").due_at
        };
        assert_eq!(due(shop.motor), at(4), "motor on day {today}");
        assert_eq!(due(shop.pump), at(5), "pump on day {today}");
        assert_eq!(lots[0].release_date, day(3));
        assert_eq!(lots[1].release_date, day(4));
        let first = lots[0].scheduled_start_at.map(|at| at.date_naive());
        assert_eq!(lots[0].item_id, shop.motor);
        assert_eq!(first, Some(day(today.max(3))));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firming_and_conversion_keep_the_first_due_time(pool: PgPool) -> TestResult {
    let shop = Shop::new(&pool, 5).await?;
    shop.plan(7, Case::default()).await?;
    assert_eq!(shop.due_times_of_the_pump().await?, [at(5)]);
    let lot: Uuid = sqlx::query_scalar(
        "SELECT p.id FROM mrp_planned_order p
         JOIN mrp_planning_control c ON c.authoritative_run_id = p.mrp_run_id
         WHERE p.item_id = $1 AND p.past_due",
    )
    .bind(shop.pump)
    .fetch_one(&pool)
    .await?;
    let firm = wamn_mrp::firm_planned_order(&pool, lot).await?;
    shop.plan(8, Case::default()).await?;
    assert_eq!(shop.due_times_of_the_pump().await?, [at(5)]);
    wamn_mrp::convert_firm_planned_order(&pool, firm.id).await?;
    // The work order had to end on day 8. Two days later there is still one pump.
    shop.plan(10, Case::default()).await?;
    assert_eq!(shop.due_times_of_the_pump().await?, [at(5)]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_late_open_job_does_not_block_other_work_for_long(pool: PgPool) -> TestResult {
    // MRP books the hours of the open job today, and the job cannot use them.
    // Without a limit for early starts, the chain starts when the machine is free.
    let shop = Shop::new(&pool, 5).await?;
    shop.add_stuck_job().await?;
    let case = Case {
        max_days_early: -1,
        ..Case::default()
    };
    assert_eq!(produce(&shop, case).await?, Some(1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_late_open_job_does_not_delay_a_chain_with_zero_days_early(pool: PgPool) -> TestResult {
    // Its hours count on the day of each plan. The chain keeps its own days before the sale.
    let shop = Shop::new(&pool, 5).await?;
    shop.add_stuck_job().await?;
    assert_eq!(produce(&shop, Case::default()).await?, Some(4));
    let jobs: Vec<i64> = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_planned_order p JOIN item i ON i.id = p.item_id
         WHERE i.number LIKE '%gear' GROUP BY p.mrp_run_id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        jobs, [0_i64; 0],
        "no run plans a second lot for the late job"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_267_a_started_overdue_job_still_needs_its_remaining_days(pool: PgPool) -> TestResult {
    let shop = Shop::new(&pool, 1).await?;
    // Ten motors take ten days. The job should be over, but it began on day -3.
    let f = &shop.base;
    let job = f.work_order("motors", shop.motor, 10, 0, -11, -1).await?;
    f.work_order_input(job, 1, shop.wire, 10, 10, 100).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 0.125, setup_time = 0")
        .execute(&pool)
        .await?;
    sqlx::query(
        "WITH header AS (
             INSERT INTO production_execution (number, site_location_id, started_at)
             VALUES ('motors', $1, $2) RETURNING id
         )
         INSERT INTO production_execution_operation
             (production_execution_id, line_number, number, work_order_operation_id,
              work_center_id, started_at)
         SELECT id, 1, 'motors', $3, $4, $2 FROM header",
    )
    .bind(f.site.id)
    .bind(at(-3))
    .bind(job.operation)
    .bind(f.site.work_center)
    .execute(&pool)
    .await?;
    for plan_capacity in [false, true] {
        let case = Case {
            plan_capacity,
            ..Case::default()
        };
        for today in [0, 1] {
            let lots = shop.plan(today, case).await?;
            // MRP plans no second motor, and the pump waits for the job.
            assert_eq!(lots.len(), 1, "day {today}");
            assert_eq!(lots[0].item_id, shop.pump);
            let start = lots[0].scheduled_start_at.map(|at| at.date_naive());
            assert_eq!(start, Some(day(today + 10)), "day {today}, {case:?}");
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_268_firm_past_due_lots_share_the_hours_of_the_machine(pool: PgPool) -> TestResult {
    let shop = Shop::new(&pool, 30).await?;
    let mut late = Vec::new();
    for label in ["one", "two", "three"] {
        late.push(shop.add_item(label, -1).await?);
    }
    shop.plan(0, Case::default()).await?;
    let lots: Vec<Uuid> = sqlx::query_scalar(
        "SELECT p.id FROM mrp_planned_order p
         JOIN mrp_planning_control c ON c.authoritative_run_id = p.mrp_run_id
         WHERE p.item_id = ANY($1) AND p.past_due ORDER BY p.id",
    )
    .bind(&late)
    .fetch_all(&pool)
    .await?;
    assert_eq!(lots.len(), 3);
    let mut firm = Vec::new();
    for lot in lots {
        firm.push(wamn_mrp::firm_planned_order(&pool, lot).await?.id);
    }
    let other = shop.add_item("other", 2).await?;
    for converted in [false, true] {
        if converted {
            for id in &firm {
                wamn_mrp::convert_firm_planned_order(&pool, *id).await?;
            }
            sqlx::query("UPDATE work_order_operation SET run_rate = 0.125, setup_time = 0")
                .execute(&pool)
                .await?;
        }
        for today in [0, 1] {
            let lots = shop.plan(today, Case::default()).await?;
            let lot = lots.iter().find(|lot| lot.item_id == other);
            let release = lot.map(|lot| lot.release_date);
            // Each published slot reserves one shift. Conversion starts from
            // the day 1 schedule, which includes the fourth job.
            // On day 1 the unworked day 0 shift joins that day's shift.
            let expected = match (converted, today) {
                (false, 0) => vec![(day(0), 8), (day(1), 8), (day(2), 8)],
                (true, 0) => (1..=4).map(|d| (day(d), 8)).collect(),
                _ => vec![(day(1), 16), (day(2), 8), (day(3), 8)],
            };
            assert_eq!(
                shop.existing_hours().await?,
                expected,
                "{converted} {today}"
            );
            // The other lot is due on day 2. It fits on day 1 or is late with this release.
            assert_eq!(release, Some(day(1)), "{converted} {today}");
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_269_closed_days_do_not_move_the_due_time(pool: PgPool) -> TestResult {
    let shop = Shop::new(&pool, 3).await?;
    // The site works from Monday to Friday. The sale is due on Thursday, day 3.
    sqlx::query("UPDATE calendar SET workday_mask = 31")
        .execute(&pool)
        .await?;
    for plan_capacity in [true, false] {
        let case = Case {
            plan_capacity,
            ..Case::default()
        };
        for today in [3, 4, 7, 8, 9, 10, 11] {
            shop.plan(today, case).await?;
            assert_eq!(shop.due_times_of_the_pump().await?, [at(3)], "day {today}");
        }
    }
    let firm: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_firm_planned_order WHERE item_id=$1 AND status='firmed'",
    )
    .bind(shop.pump)
    .fetch_one(&pool)
    .await?;
    let job = wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
    let due: DateTime<Utc> =
        sqlx::query_scalar("SELECT required_completion_at FROM work_order WHERE id = $1")
            .bind(job.order_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(due, at(3));
    Ok(())
}
