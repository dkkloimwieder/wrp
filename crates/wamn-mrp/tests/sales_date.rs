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

#[sqlx::test(migrations = "../../migrations")]
async fn firm_promise_overrides_requested_date(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = f.item("gear").await?;
    let bolt = f.item("bolt").await?;
    let bom = f.bom("gear", gear).await?;
    f.make(gear, bom, 1).await?;
    f.buy(bolt, 3).await?;
    f.component(bom, 1, bolt, 2, 100).await?;
    f.stock("bolts", bolt, 100).await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(),'day','Day');
         INSERT INTO work_center_shift_calendar SELECT w.id,c.id FROM work_center w CROSS JOIN shift_calendar c;
         INSERT INTO shift_calendar_window SELECT uuidv7(),id,d,'08:00','16:00',NULL
         FROM shift_calendar CROSS JOIN generate_series(0,6) d;
         UPDATE bom_operation SET run_rate=0.5,setup_time=0;
         UPDATE system_setting SET plan_capacity=true,capacity_limit_pct=100;"
    ).execute(&pool).await?;
    let order = f.sales_order("sale").await?;
    let line = f.sales_line(order, 1, gear, 4, 0, 0).await?;
    sqlx::query("UPDATE sales_order_line SET requested_at=$1, promised_at=$2")
        .bind(at(0))
        .bind(at(2))
        .execute(&pool)
        .await?;
    wamn_mrp::sales::firm(&pool, &[line], &[]).await?;
    check_need(&pool, 2).await?;
    wamn_mrp::sales::unfirm(&pool, &[line], &[]).await?;
    check_need(&pool, 0).await
}

async fn check_need(pool: &PgPool, expected: i32) -> Result<()> {
    sqlx::query("UPDATE system_setting SET sales_date='requested'")
        .execute(pool)
        .await?;
    let id = run(
        pool,
        &RunOptions {
            run_type: RunType::Simulation,
            extract: ExtractOptions::new(snapshot_at()),
            snapshot_uri: None,
        },
    )
    .await?
    .run_id;
    let dates: Vec<NaiveDate> = sqlx::query_scalar(
        "SELECT need_date FROM mrp_requirement
         WHERE mrp_run_id=$1 AND demand_sales_order_line_id IS NOT NULL",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    assert_eq!(dates, [day(expected)]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firm_lines_and_releases_change_together(pool: PgPool) -> Result<()> {
    use mrp_core::{DemandRef, ExtKey};
    use wamn_mrp::sales::{firm, unfirm};

    let (f, _, line) = gear(&pool).await?;
    let release = f.sales_release(line, 1, 4, 12).await?;
    let read = || async { wamn_mrp::extract(&pool, &ExtractOptions::new(snapshot_at())).await };
    let before = read().await?;
    assert!(before.firm_sales.is_empty());
    assert!(
        firm(&pool, &[line], &[Uuid::nil()])
            .await
            .unwrap_err()
            .is_unknown_id()
    );
    assert_eq!(read().await?, before);
    firm(&pool, &[line], &[release]).await?;
    let after = read().await?;
    assert_eq!(after.snapshot, before.snapshot);
    assert_eq!(after.base_firming_seq, before.base_firming_seq + 1);
    let released = DemandRef::SalesOrderLineRelease(ExtKey(release.to_string()));
    assert_eq!(
        after.firm_sales,
        [
            DemandRef::SalesOrderLine(ExtKey(line.to_string())),
            released.clone()
        ]
        .into()
    );
    let mut bytes = Vec::new();
    wamn_mrp::snapshot_file::write(&mut bytes, &after)?;
    assert_eq!(
        wamn_mrp::snapshot_file::read(bytes.as_slice())?.firm_sales,
        after.firm_sales
    );
    firm(&pool, &[line], &[release]).await?;
    assert_eq!(read().await?, after);
    unfirm(&pool, &[line], &[release]).await?;
    assert!(read().await?.firm_sales.is_empty());
    sqlx::query("UPDATE sales_order_line SET promised_at=NULL")
        .execute(&pool)
        .await?;
    assert!(
        firm(&pool, &[line], &[release])
            .await
            .unwrap_err()
            .is_missing_promise()
    );
    assert!(read().await?.firm_sales.is_empty());
    firm(&pool, &[], &[release]).await?;
    let only = read().await?;
    assert_eq!(only.firm_sales, [released.clone()].into());
    assert!(
        only.snapshot
            .demands
            .iter()
            .any(|d| d.demand == released && d.need_date == day(12))
    );
    sqlx::query("UPDATE sales_order_line_release SET status_id=(SELECT id FROM sales_order_line_release_status WHERE code='closed')").execute(&pool).await?;
    assert!(
        unfirm(&pool, &[], &[release])
            .await
            .unwrap_err()
            .is_closed()
    );
    assert!(read().await?.firm_sales.is_empty());
    Ok(())
}
