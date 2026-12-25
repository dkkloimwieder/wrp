//! Late orders after their conversion, when a new order could come earlier.

mod common;

use common::planning::Policy;
use common::{Fixture, at};
use mrp_core::fixture::day;
use mrp_core::{PlanningResult, SupplyType, plan};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::{ExtractOptions, RunOptions, RunType};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn extract_options() -> ExtractOptions {
    ExtractOptions {
        display_horizon_days: 40,
        ..ExtractOptions::new(at(0))
    }
}

/// Runs MRP, then firms and converts the only order for the item.
async fn order(pool: &PgPool, item: Uuid) -> TestResult {
    let options = RunOptions {
        extract: extract_options(),
        run_type: RunType::Authoritative,
        snapshot_uri: None,
    };
    let run = wamn_mrp::run(pool, &options).await?.run_id;
    let sql = "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2
               ORDER BY order_type DESC LIMIT 1";
    let planned = sqlx::query_scalar(sql)
        .bind(run)
        .bind(item)
        .fetch_one(pool)
        .await?;
    let firm = wamn_mrp::firm_planned_order(pool, planned).await?;
    wamn_mrp::convert_firm_planned_order(pool, firm.id).await?;
    Ok(())
}

async fn replan(pool: &PgPool) -> TestResult<(PlanningResult, Vec<(SupplyType, Option<i64>)>)> {
    let snapshot = wamn_mrp::extract(pool, &extract_options()).await?.snapshot;
    let wanted = snapshot.supplies.iter().map(|row| {
        let date = row.wanted_date.map(|date| (date - day(0)).num_days());
        (row.supply_type, date)
    });
    Ok((plan(&snapshot)?, wanted.collect()))
}

// A sale on day 5. The order takes nine days, and then a new one takes no day.
async fn after_a_shorter_lead_time(f: &Fixture, item: Uuid) -> TestResult<Vec<Option<i64>>> {
    f.sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 5)
        .await?;
    order(&f.pool, item).await?;
    sqlx::query("UPDATE item_source SET lead_time_days = 0")
        .execute(&f.pool)
        .await?;
    let (result, wanted) = replan(&f.pool).await?;
    assert!(
        result.planned_orders.is_empty(),
        "{:?}",
        result.planned_orders
    );
    Ok(wanted.into_iter().map(|(_, date)| date).collect())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_late_converted_purchase_is_not_ordered_again(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 9).await?;
    assert_eq!(after_a_shorter_lead_time(&f, item).await?, [Some(5)]);
    // Without the run, only the dates of the purchase are left.
    sqlx::query("UPDATE mrp_firm_planned_order SET origin_run_id = uuidv7()")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE purchase_order_line SET requested_at = $1")
        .bind(at(7))
        .execute(&pool)
        .await?;
    let (_, wanted) = replan(&pool).await?;
    assert_eq!(wanted, [(SupplyType::PurchaseOrderLine, Some(7))]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_late_converted_job_is_not_ordered_again(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("pump").await?;
    let bom = f.bom("pump", item).await?;
    f.make(item, bom, 9).await?;
    assert_eq!(after_a_shorter_lead_time(&f, item).await?, [Some(5)]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_late_converted_transfer_is_not_ordered_again(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    let mut origin = f.clone();
    origin.site = f.site("origin", f.site.subsidiary, 127).await?;
    origin.policy(item, Policy::default()).await?;
    origin.buy(item, 0).await?;
    origin.stock("stock", item, 10).await?;
    f.transfer(item, origin.site.id, 9).await?;
    assert_eq!(after_a_shorter_lead_time(&f, item).await?, [Some(5)]);
    // One part of the transfer is on its way. Both legs keep the date.
    sqlx::query("UPDATE transfer_order_line SET fulfilled_quantity = 4")
        .execute(&pool)
        .await?;
    let (result, wanted) = replan(&pool).await?;
    assert!(
        result.planned_orders.is_empty(),
        "{:?}",
        result.planned_orders
    );
    assert_eq!(wanted.len(), 2);
    assert!(wanted.iter().all(|(_, date)| *date == Some(5)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn more_processing_days_after_the_conversion_order_nothing(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let bought = f.item("motor").await?;
    f.buy(bought, 0).await?;
    let made = f.item("pump").await?;
    let bom = f.bom("pump", made).await?;
    f.make(made, bom, 0).await?;
    let moved = f.item("bolt").await?;
    let mut origin = f.clone();
    origin.site = f.site("origin", f.site.subsidiary, 127).await?;
    origin.policy(moved, Policy::default()).await?;
    origin.buy(moved, 0).await?;
    origin.stock("stock", moved, 10).await?;
    f.transfer(moved, origin.site.id, 0).await?;
    let sale = f.sales_order("sale").await?;
    for (line, item) in [(1, bought), (2, made), (3, moved)] {
        f.sales_line(sale, line, item, 10, 0, 5).await?;
        order(&pool, item).await?;
        let policy = Policy {
            gr_processing_days: 2,
            ..Policy::default()
        };
        f.policy(item, policy).await?;
    }
    // The goods come on day 5 and are usable on day 7. A new order could be usable on day 5.
    let (result, wanted) = replan(&pool).await?;
    assert!(
        result.planned_orders.is_empty(),
        "{:?}",
        result.planned_orders
    );
    assert_eq!(wanted.len(), 3);
    assert!(
        wanted.iter().all(|(_, date)| *date == Some(3)),
        "{wanted:?}"
    );
    Ok(())
}
