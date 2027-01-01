//! A sale of ten gears with two days of production.
mod common;

use anyhow::Result;
use chrono::NaiveDate;
use common::{Fixture, at, snapshot_at};
use mrp_core::fixture::day;
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::{ExtractOptions, RunOptions, RunType, run};

async fn gear(pool: &PgPool) -> Result<(Fixture, Uuid, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = f.item("gear").await?;
    let bom = f.bom("gear", gear).await?;
    f.make(gear, bom, 2).await?;
    let order = f.sales_order("sale").await?;
    let line = f.sales_line(order, 1, gear, 10, 0, 10).await?;
    sqlx::query("UPDATE sales_order_line SET promised_at=$1")
        .bind(at(14))
        .execute(pool)
        .await?;
    Ok((f, gear, line))
}

async fn check(pool: &PgPool, choice: &str, expected: &[(i32, i32, i32)]) -> Result<()> {
    sqlx::query("UPDATE system_setting SET sales_date=$1")
        .bind(choice)
        .execute(pool)
        .await?;
    let options = RunOptions {
        run_type: RunType::Simulation,
        extract: ExtractOptions::new(snapshot_at()),
        snapshot_uri: None,
    };
    let id = run(pool, &options).await?.run_id;
    let saved: String = sqlx::query_scalar("SELECT sales_date FROM mrp_run WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    assert_eq!(saved, choice);
    let lots: Vec<(Decimal, NaiveDate, NaiveDate)> = sqlx::query_as(
        "SELECT quantity, release_date, receipt_date FROM mrp_planned_order
         WHERE mrp_run_id=$1 ORDER BY receipt_date",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    assert_eq!(
        lots,
        expected
            .iter()
            .map(|&(qty, start, end)| (qty.into(), day(start), day(end)))
            .collect::<Vec<_>>(),
        "{choice}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn preferred_and_only_dates(pool: PgPool) -> Result<()> {
    gear(&pool).await?;
    check(&pool, "promised", &[(10, 12, 14)]).await?;
    check(&pool, "requested", &[(10, 8, 10)]).await?;
    sqlx::query("UPDATE sales_order_line SET promised_at=NULL")
        .execute(&pool)
        .await?;
    for choice in ["promised", "requested"] {
        check(&pool, choice, &[(10, 8, 10)]).await?;
    }
    sqlx::query("UPDATE sales_order_line SET requested_at=NULL, promised_at=$1")
        .bind(at(14))
        .execute(&pool)
        .await?;
    for choice in ["promised", "requested"] {
        check(&pool, choice, &[(10, 12, 14)]).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn releases_and_mixed_sales(pool: PgPool) -> Result<()> {
    let (f, gear, line) = gear(&pool).await?;
    f.sales_release(line, 1, 10, 12).await?;
    for choice in ["promised", "requested"] {
        check(&pool, choice, &[(10, 10, 12)]).await?;
    }
    let order = f.sales_order("other").await?;
    let other = f.sales_line(order, 1, gear, 10, 0, 10).await?;
    sqlx::query("UPDATE sales_order_line SET promised_at=$1 WHERE id=$2")
        .bind(at(14))
        .bind(other)
        .execute(&pool)
        .await?;
    check(&pool, "promised", &[(10, 10, 12), (10, 12, 14)]).await?;
    check(&pool, "requested", &[(10, 8, 10), (10, 10, 12)]).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn same_day_forecast_includes_shipped_units(pool: PgPool) -> Result<()> {
    let (f, gear, _) = gear(&pool).await?;
    sqlx::query(
        "UPDATE item_planning_policy SET forecast_consume_back_days=0,forecast_consume_fwd_days=0",
    )
    .execute(&pool)
    .await?;
    f.forecast(gear, "baseline", 10, 10).await?;
    check(&pool, "promised", &[(10, 8, 10), (10, 12, 14)]).await?;
    check(&pool, "requested", &[(10, 8, 10)]).await?;
    sqlx::query("UPDATE sales_order_line SET fulfilled_quantity=10")
        .execute(&pool)
        .await?;
    check(&pool, "promised", &[(10, 8, 10)]).await?;
    check(&pool, "requested", &[]).await
}
