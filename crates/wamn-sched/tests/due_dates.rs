//! Due dates of planned and firm orders in the scheduler and after the conversion.

mod common;

use chrono::{DateTime, NaiveDate, Utc};
use common::mrp::planning::Policy;
use common::{Fixture, SchedFixture, at};
use mrp_core::fixture::day;
use sched_core::OrderRef;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{ExtractOptions, extract};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Receipt date and due date of one order.
type Dates = (NaiveDate, NaiveDate);

struct Shop {
    base: Fixture,
}

impl Shop {
    /// Creates a site with one machine that works eight hours on each day.
    async fn new(pool: &PgPool) -> TestResult<Self> {
        let base = Fixture::new(pool.clone()).await?;
        sqlx::raw_sql(
            "UPDATE system_setting SET capacity_limit_pct = 100;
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
        Ok(Self { base })
    }

    /// Adds an item that takes one machine day for each unit, with one sale.
    async fn item(&self, label: &str, quantity: i32, need: i32) -> TestResult<Uuid> {
        let f = &self.base;
        let item = f.item(label).await?;
        f.make(item, f.bom(label, item).await?, 1).await?;
        let sale = f.sales_order(label).await?;
        f.sales_line(sale, 1, item, quantity, 0, need).await?;
        sqlx::query("UPDATE bom_operation SET run_rate = 0.125, setup_time = 0")
            .execute(&f.pool)
            .await?;
        Ok(item)
    }

    /// Publishes a plan of day zero.
    async fn plan(&self, plan_capacity: bool) -> TestResult<Uuid> {
        let options = wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions {
                plan_capacity: Some(plan_capacity),
                ..wamn_mrp::ExtractOptions::new(at(0))
            },
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        };
        Ok(wamn_mrp::run(&self.base.pool, &options).await?.run_id)
    }

    /// Returns the dates of each planned and firm order in the snapshot of the scheduler.
    async fn dates(&self, mrp_run_id: Uuid) -> TestResult<Vec<Dates>> {
        let options = ExtractOptions {
            horizon_end_at: at(60),
            mrp_run_id: Some(mrp_run_id),
            fail_fast: true,
            ..SchedFixture { base: &self.base }.options()
        };
        let mut dates = Vec::new();
        for order in extract(&self.base.pool, &options).await?.snapshot.orders {
            let sql = match order.order_ref {
                OrderRef::PlannedOrder(_) => {
                    "SELECT receipt_date FROM mrp_planned_order WHERE id = $1::uuid"
                }
                OrderRef::FirmPlannedOrder(_) => {
                    "SELECT receipt_date FROM mrp_firm_planned_order WHERE id = $1::uuid"
                }
                other => return Err(format!("unexpected order {other:?}").into()),
            };
            let (OrderRef::PlannedOrder(id) | OrderRef::FirmPlannedOrder(id)) = order.order_ref
            else {
                unreachable!("the query above has the same orders")
            };
            let receipt = sqlx::query_scalar(sql)
                .bind(id.0)
                .fetch_one(&self.base.pool)
                .await?;
            dates.push((receipt, day(i32::try_from(order.due_at.0 / 86_400)?)));
        }
        dates.sort_unstable();
        Ok(dates)
    }

    /// Firms the planned order with the latest receipt.
    async fn firm_last(&self, mrp_run_id: Uuid) -> TestResult<Uuid> {
        let last = sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1
             ORDER BY receipt_date DESC, id LIMIT 1",
        )
        .bind(mrp_run_id)
        .fetch_one(&self.base.pool)
        .await?;
        Ok(wamn_mrp::firm_planned_order(&self.base.pool, last)
            .await?
            .id)
    }

    /// Converts a firm order and returns the date on which the work order is due.
    async fn convert(&self, firm: Uuid) -> TestResult<NaiveDate> {
        let job = wamn_mrp::convert_firm_planned_order(&self.base.pool, firm).await?;
        let due: DateTime<Utc> =
            sqlx::query_scalar("SELECT required_completion_at FROM work_order WHERE id = $1")
                .bind(job.order_id)
                .fetch_one(&self.base.pool)
                .await?;
        Ok(due.date_naive())
    }
}

fn dates<const N: usize>(rows: [(i32, i32); N]) -> Vec<Dates> {
    rows.map(|(receipt, due)| (day(receipt), day(due))).to_vec()
}

/// Three lots of one machine day for the same need. The first one is early, because the
/// day of the second one is full, and the third one is late.
async fn full_machine(pool: &PgPool) -> TestResult<(Shop, Uuid)> {
    let shop = Shop::new(pool).await?;
    for label in ["one", "two", "three"] {
        shop.item(label, 1, 2).await?;
    }
    let run = shop.plan(true).await?;
    Ok((shop, run))
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_the_late_lot_is_due_at_its_need(pool: PgPool) -> TestResult {
    let (shop, run) = full_machine(&pool).await?;
    let expected = dates([(1, 1), (2, 2), (3, 2)]);
    assert_eq!(shop.dates(run).await?, expected);
    // The due date stays the same for the firm order and for the work order.
    let firm = shop.firm_last(run).await?;
    assert_eq!(shop.dates(run).await?, expected);
    assert_eq!(shop.convert(firm).await?, day(2));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_lot_in_time_keeps_its_due_date_after_a_change_of_the_calendar(
    pool: PgPool,
) -> TestResult {
    let shop = Shop::new(&pool).await?;
    shop.item("pump", 1, 3).await?;
    let run = shop.plan(true).await?;
    assert_eq!(shop.dates(run).await?, dates([(3, 3)]));
    // The site now closes on the day of the receipt and of the need.
    sqlx::query(
        "INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
         VALUES ($1, $2, false)",
    )
    .bind(shop.base.site.calendar)
    .bind(day(3))
    .execute(&pool)
    .await?;
    assert_eq!(shop.dates(run).await?, dates([(3, 3)]));
    let firm = shop.firm_last(run).await?;
    assert_eq!(shop.dates(run).await?, dates([(3, 3)]));
    assert_eq!(shop.convert(firm).await?, day(3));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_firm_order_without_its_run_is_due_at_its_receipt(pool: PgPool) -> TestResult {
    let (shop, run) = full_machine(&pool).await?;
    let firm = shop.firm_last(run).await?;
    // Nobody knows the need of an order whose run was removed.
    sqlx::query("UPDATE mrp_firm_planned_order SET origin_run_id = uuidv7() WHERE id = $1")
        .bind(firm)
        .execute(&pool)
        .await?;
    let next = shop.plan(true).await?;
    assert!(shop.dates(next).await?.contains(&(day(3), day(3))));
    assert_eq!(shop.convert(firm).await?, day(3));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn goods_processing_comes_before_the_need(pool: PgPool) -> TestResult {
    let shop = Shop::new(&pool).await?;
    let item = shop.item("slow", 10, 5).await?;
    let policy = Policy {
        gr_processing_days: 2,
        ..Policy::default()
    };
    shop.base.policy(item, policy).await?;
    let run = shop.plan(false).await?;
    // The lot takes ten days and is late for the need of day 5.
    assert_eq!(shop.dates(run).await?, dates([(10, 3)]));
    let firm = shop.firm_last(run).await?;
    // A later change of the processing days does not move the due date.
    shop.base.policy(item, Policy::default()).await?;
    assert_eq!(shop.dates(run).await?, dates([(10, 3)]));
    assert_eq!(shop.convert(firm).await?, day(3));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_refill_keeps_its_receipt_with_a_far_sale_and_without_a_need(pool: PgPool) -> TestResult {
    let shop = Shop::new(&pool).await?;
    let item = shop.item("spare", 1, 30).await?;
    sqlx::query("UPDATE item_planning_policy SET safety_stock_qty = 1 WHERE item_id = $1")
        .bind(item)
        .execute(&pool)
        .await?;
    let run = shop.plan(false).await?;
    // The first lot fills the safety stock today, and the second one fills it again after
    // the sale. One of them has a peg to the sale of day 30, and the other has no need.
    assert_eq!(shop.dates(run).await?, dates([(1, 1), (30, 30)]));
    let pegged: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT s.planned_order_id) FROM mrp_supply s
         JOIN mrp_pegging p ON p.supply_id = s.id WHERE s.planned_order_id IS NOT NULL",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(pegged, 1);
    let firm = shop.firm_last(run).await?;
    assert_eq!(shop.convert(firm).await?, day(30));
    Ok(())
}
