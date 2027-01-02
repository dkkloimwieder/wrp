//! Open work orders after their planned end, with a run on each later day.

mod common;

use common::{Fixture, at};
use mrp_core::SupplyType;
use mrp_core::fixture::day;
use sqlx::PgPool;
use wamn_mrp::{ExtractOptions, RunOptions, RunType};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn run(pool: &PgPool, today: i32) -> Result<uuid::Uuid, wamn_mrp::Error> {
    let options = RunOptions {
        extract: ExtractOptions {
            display_horizon_days: 40,
            ..ExtractOptions::new(at(today))
        },
        run_type: RunType::Authoritative,
        snapshot_uri: None,
    };
    Ok(wamn_mrp::run(pool, &options).await?.run_id)
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_262_five_daily_runs_order_nothing_for_the_need_of_a_late_job(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let motor = f.item("motor").await?;
    f.buy(motor, 2).await?;
    let pump = f.item("pump").await?;
    let bom = f.bom("pump", pump).await?;
    f.component(bom, 1, motor, 1, 100).await?;
    f.make(pump, bom, 2).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, pump, 5, 0, 3).await?;
    // The job should end on day 2. It never starts.
    let job = f.work_order("late", pump, 5, 0, 0, 2).await?;
    for today in 2..8 {
        let id = run(&pool, today).await?;
        let lots: i64 =
            sqlx::query_scalar("SELECT count(*) FROM mrp_planned_order WHERE mrp_run_id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(lots, 0, "day {today}");
        let pegs: Vec<(Option<uuid::Uuid>, bool, chrono::NaiveDate)> = sqlx::query_as(
            "SELECT s.work_order_id, p.supply_uncertain, p.effective_avail_date
             FROM mrp_pegging p
             JOIN mrp_supply s ON s.mrp_run_id = p.mrp_run_id AND s.id = p.supply_id
             WHERE p.mrp_run_id = $1",
        )
        .bind(id)
        .fetch_all(&pool)
        .await?;
        assert_eq!(pegs.len(), 1);
        assert_eq!((pegs[0].0, pegs[0].1), (Some(job.id), false));
        assert!(pegs[0].2 >= day(today));
        // From day 3 on, the planner sees that the job is overdue.
        let messages: Vec<String> = sqlx::query_scalar(
            "SELECT reason FROM mrp_action_message
             WHERE mrp_run_id = $1 AND action_type = 'late_component'",
        )
        .bind(id)
        .fetch_all(&pool)
        .await?;
        assert_eq!(messages.len(), usize::from(today > 2), "day {today}");
        assert!(messages.iter().all(|text| text.contains("is overdue")));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_263_an_overdue_purchase_is_not_ordered_again(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let motor = f.item("motor").await?;
    f.buy(motor, 2).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, motor, 5, 0, 9).await?;
    let order = f.purchase_order("late").await?;
    f.purchase_line(order, 1, motor, 5, 0, 2).await?;
    for today in [2, 3, 12] {
        let id = run(&pool, today).await?;
        let lots: i64 =
            sqlx::query_scalar("SELECT count(*) FROM mrp_planned_order WHERE mrp_run_id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(lots, 0, "day {today}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_order_that_comes_later_keeps_its_first_date(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let motor = f.item("motor").await?;
    f.buy(motor, 5).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, motor, 5, 0, 2).await?;
    // The run orders five motors too late for the sale. Somebody firms them.
    let id = run(&pool, 0).await?;
    let lot: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    wamn_mrp::firm_planned_order(&pool, lot).await?;
    // A purchase and a job have two dates.
    let order = f.purchase_order("other").await?;
    let line = f.purchase_line(order, 1, motor, 1, 0, 9).await?;
    sqlx::query("UPDATE purchase_order_line SET requested_at = $2 WHERE id = $1")
        .bind(line)
        .bind(at(4))
        .execute(&pool)
        .await?;
    let job = f.work_order("job", motor, 1, 0, 3, 8).await?;
    let read = async || -> Result<_, wamn_mrp::Error> {
        let input = wamn_mrp::extract(&pool, &ExtractOptions::new(at(0))).await?;
        let rows = input.snapshot.supplies.into_iter();
        let mut rows: Vec<_> = rows
            .map(|row| {
                (
                    row.supply_type,
                    if row.supply_type == SupplyType::FirmPlannedOrder {
                        row.mrp_dates.map(|dates| dates.due)
                    } else {
                        row.wanted_date
                    },
                    row.fixed_receipt_date,
                )
            })
            .collect();
        rows.sort();
        Ok(rows)
    };
    let set = async |date: i32| {
        sqlx::query("UPDATE work_order SET required_completion_at = $2 WHERE id = $1")
            .bind(job.id)
            .bind(at(date))
            .execute(&pool)
            .await
    };
    set(6).await?;
    let purchase = (SupplyType::PurchaseOrderLine, Some(day(4)), Some(day(9)));
    let firm = (SupplyType::FirmPlannedOrder, Some(day(2)), Some(day(5)));
    let work = |wanted: Option<i32>| (SupplyType::WorkOrder, wanted.map(day), Some(day(8)));
    assert_eq!(read().await?, [purchase, work(Some(6)), firm]);
    // A later or equal first date says nothing.
    for date in [8, 11] {
        set(date).await?;
        assert_eq!(read().await?, [purchase, work(None), firm]);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_267_a_started_job_without_rates_needs_its_planned_days(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let bom = f.bom("pump", pump).await?;
    f.make(pump, bom, 2).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, pump, 9, 0, 0).await?;
    // One of ten units is built. The planned interval has ten days.
    f.work_order("late", pump, 10, 1, -11, -1).await?;
    for today in 0..3 {
        let id = run(&pool, today).await?;
        let dates: Vec<chrono::NaiveDate> = sqlx::query_scalar(
            "SELECT effective_avail_date FROM mrp_pegging WHERE mrp_run_id = $1",
        )
        .bind(id)
        .fetch_all(&pool)
        .await?;
        assert_eq!(dates, [day(today + 10)], "day {today}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_274_a_started_job_without_open_operations_needs_no_more_days(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let motor = f.item("motor").await?;
    let bom = f.bom("motor", motor).await?;
    f.make(motor, bom, 2).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, motor, 1, 0, 0).await?;
    // Nine of ten units are built, and the only operation is closed.
    let job = f.work_order("late", motor, 10, 9, -11, -1).await?;
    sqlx::query(
        "UPDATE work_order_operation SET status_id =
             (SELECT id FROM work_order_operation_status WHERE code = 'closed') WHERE id = $1",
    )
    .bind(job.operation)
    .execute(&pool)
    .await?;
    let date = async |today: i32| -> Result<_, Box<dyn std::error::Error + Send + Sync>> {
        let id = run(&pool, today).await?;
        let sql = "SELECT effective_avail_date FROM mrp_pegging WHERE mrp_run_id = $1";
        let dates: Vec<chrono::NaiveDate> =
            sqlx::query_scalar(sql).bind(id).fetch_all(&pool).await?;
        Ok(dates)
    };
    for today in 0..3 {
        assert_eq!(date(today).await?, [day(today)], "day {today}");
    }
    // Without any operation, only the planned interval tells the duration.
    sqlx::query("DELETE FROM work_order_operation WHERE id = $1")
        .bind(job.operation)
        .execute(&pool)
        .await?;
    assert_eq!(date(3).await?, [day(13)]);
    Ok(())
}
