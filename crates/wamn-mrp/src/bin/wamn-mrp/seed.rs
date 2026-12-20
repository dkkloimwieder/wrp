//! Install the demo atomically, including the empty catalog check.

use anyhow::{Result, ensure};
use chrono::NaiveDate;
use sqlx::PgPool;

pub(super) async fn load(pool: &PgPool, snapshot_date: NaiveDate) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("LOCK TABLE item IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    let populated: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM item)")
        .fetch_one(&mut *tx)
        .await?;
    ensure!(
        !populated,
        "Cannot seed the demo because the database already contains items"
    );

    // Pass the date to the SQL block as a bound, transaction-local value.
    sqlx::query("SELECT set_config('wamn.demo_date', $1::date::text, true)")
        .bind(snapshot_date)
        .execute(&mut *tx)
        .await?;
    sqlx::raw_sql(include_str!("seed.sql"))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
