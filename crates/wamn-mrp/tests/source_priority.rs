mod common;

use chrono::NaiveDate;
use common::{Fixture, snapshot_at};
use mrp_core::fixture::day;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::{
    ExtractOptions, RunOptions, RunType, convert_firm_planned_order, firm_planned_order, run,
};

#[sqlx::test(migrations = "../../migrations")]
async fn each_purchase_keeps_its_selected_vendor(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    let preferred_vendor = f.vendor;
    let preferred = f.buy(item, 10).await?;
    f.vendor = f.vendor("backup", None).await?;
    let backup = f.buy(item, 2).await?;
    sqlx::query("UPDATE item_source SET priority = 2 WHERE id = $1")
        .bind(backup)
        .execute(&pool)
        .await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, item, 3, 0, 5).await?;
    f.sales_line(sale, 2, item, 4, 0, 15).await?;
    let options = RunOptions {
        extract: ExtractOptions::new(snapshot_at()),
        run_type: RunType::Authoritative,
        snapshot_uri: None,
    };
    let published = run(&pool, &options).await?;
    let orders: Vec<(Uuid, NaiveDate, Uuid)> = sqlx::query_as(
        "SELECT id, available_date, item_source_id FROM mrp_planned_order
         WHERE mrp_run_id = $1 ORDER BY available_date",
    )
    .bind(published.run_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(orders.len(), 2);
    for ((id, available, source), (date, expected, vendor)) in orders.into_iter().zip([
        (day(5), backup, f.vendor),
        (day(15), preferred, preferred_vendor),
    ]) {
        assert_eq!((available, source), (date, expected));
        let firm = firm_planned_order(&pool, id).await?;
        assert_eq!(firm.item_source_id, expected);
        assert_eq!(firm.vendor_id, Some(vendor));
        let converted = convert_firm_planned_order(&pool, firm.id).await?;
        let actual: Uuid = sqlx::query_scalar("SELECT vendor_id FROM purchase_order WHERE id = $1")
            .bind(converted.order_id)
            .fetch_one(&pool)
            .await?;
        assert_eq!(actual, vendor);
    }
    Ok(())
}
