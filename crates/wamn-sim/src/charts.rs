//! Rows of the chart tables, written in small documents.

use rust_decimal::Decimal;
use serde::Serialize;
use serde::ser::{SerializeSeq, Serializer};
use sim_core::charts::{CenterRow, Charts, DayRow, LineResult, LineRow, SiteDayRow, StockRow};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::Error;
use crate::store::check_id;

// Both limits together keep one JSON document below ten megabytes. With many trials
// the values of the trials decide its size, and with few trials the keys of the rows.
const VALUES_PER_INSERT: usize = 200_000;
const ROWS_PER_INSERT: usize = 5_000;

/// The columns of a day that have a value for each trial.
const DAY_COLUMNS: usize = 8;
/// The columns of a day of a site that have a value for each trial.
const SITE_COLUMNS: usize = 5;
/// The columns of an item that have a value for each day and trial.
const STOCK_COLUMNS: usize = 2;
/// The columns of a work center that have a value for each day and trial.
const CENTER_COLUMNS: usize = 5;

// The keys of each row are the column names of its table.
#[derive(Serialize)]
struct Row<'a, T> {
    sim_run_id: &'a str,
    #[serde(flatten)]
    row: T,
}

#[derive(Serialize)]
struct Line<'a> {
    policy_number: u32,
    condition_number: u32,
    sales_order_line_id: &'a str,
    sales_order_id: &'a str,
    customer_id: &'a str,
    sales_order_number: Option<&'a str>,
    sales_order_line_number: Option<&'a str>,
    item_id: &'a str,
    site_location_id: &'a str,
    need_date: chrono::NaiveDate,
    quantity: Decimal,
    standard_cost: Option<Decimal>,
    #[serde(serialize_with = "days_late")]
    days_late: &'a [LineResult],
    #[serde(serialize_with = "open_days")]
    open_days: &'a [LineResult],
}

impl<'a> From<&'a LineRow> for Line<'a> {
    fn from(row: &'a LineRow) -> Self {
        let numbers = row.owner.numbers.as_ref();
        Self {
            policy_number: row.policy_number,
            condition_number: row.condition_number,
            sales_order_line_id: &row.sales_order_line_id.0,
            sales_order_id: &row.owner.sales_order_id.0,
            customer_id: &row.owner.customer_id.0,
            sales_order_number: numbers.map(|(order, _)| &**order),
            sales_order_line_number: numbers.map(|(_, line)| &**line),
            item_id: &row.item_id.0,
            site_location_id: &row.site_location_id.0,
            need_date: row.need_date,
            quantity: row.quantity,
            standard_cost: row.standard_cost,
            days_late: &row.results,
            open_days: &row.results,
        }
    }
}

fn days<S: Serializer>(
    results: &[LineResult],
    serializer: S,
    read: fn(LineResult) -> Option<u16>,
) -> Result<S::Ok, S::Error> {
    let mut list = serializer.serialize_seq(Some(results.len()))?;
    for result in results {
        list.serialize_element(&read(*result))?;
    }
    list.end()
}

fn days_late<S: Serializer>(results: &&[LineResult], serializer: S) -> Result<S::Ok, S::Error> {
    days(results, serializer, |result| match result {
        LineResult::Shipped { days_late } => Some(days_late),
        LineResult::NotShipped { .. } => None,
    })
}

fn open_days<S: Serializer>(results: &&[LineResult], serializer: S) -> Result<S::Ok, S::Error> {
    days(results, serializer, |result| match result {
        LineResult::Shipped { .. } => None,
        LineResult::NotShipped { open_days } => Some(open_days),
    })
}

/// Checks that every key can be stored.
pub(crate) fn check_ids(charts: &Charts) -> Result<(), Error> {
    for row in &charts.site_days {
        check_id("site_location_id", &row.site_location_id.0)?;
    }
    for row in &charts.lines {
        check_id("sales_order_line_id", &row.sales_order_line_id.0)?;
        check_id("sales_order_id", &row.owner.sales_order_id.0)?;
        check_id("customer_id", &row.owner.customer_id.0)?;
        check_id("item_id", &row.item_id.0)?;
        check_id("site_location_id", &row.site_location_id.0)?;
    }
    for row in &charts.centers {
        check_id("work_center_id", &row.work_center_id.0)?;
    }
    for row in &charts.item_stock {
        check_id("item_id", &row.item_id.0)?;
        check_id("site_location_id", &row.site_location_id.0)?;
    }
    Ok(())
}

/// Inserts all rows. Only one document is in memory at a time.
pub(crate) async fn insert(
    db: &mut PgConnection,
    run_id: Uuid,
    charts: &Charts,
) -> sqlx::Result<()> {
    let run = &run_id.to_string();
    let Charts {
        days,
        site_days,
        lines,
        item_stock,
        centers,
    } = charts;
    let values = |row: &DayRow| row.stock_value.len() * DAY_COLUMNS;
    let sql = "INSERT INTO sim_daily
               SELECT * FROM jsonb_populate_recordset(NULL::sim_daily, $1::text::jsonb)";
    insert_rows(db, run, sql, days, values, |row| row).await?;
    let values = |row: &SiteDayRow| row.stock_value.len() * SITE_COLUMNS;
    let sql = "INSERT INTO sim_site_daily
               SELECT * FROM jsonb_populate_recordset(NULL::sim_site_daily, $1::text::jsonb)";
    insert_rows(db, run, sql, site_days, values, |row| row).await?;
    let values = |row: &LineRow| row.results.len();
    let sql = "INSERT INTO sim_line_result
               SELECT * FROM jsonb_populate_recordset(NULL::sim_line_result, $1::text::jsonb)";
    insert_rows(db, run, sql, lines, values, Line::from).await?;
    let values = |row: &StockRow| row.seconds.len() + row.unit_seconds.len() * STOCK_COLUMNS;
    let sql = "INSERT INTO sim_item_daily
               SELECT * FROM jsonb_populate_recordset(NULL::sim_item_daily, $1::text::jsonb)";
    insert_rows(db, run, sql, item_stock, values, |row| row).await?;
    let values = |row: &CenterRow| row.open_seconds.len() + row.run_seconds.len() * CENTER_COLUMNS;
    let sql = "INSERT INTO sim_center_daily
               SELECT * FROM jsonb_populate_recordset(NULL::sim_center_daily, $1::text::jsonb)";
    insert_rows(db, run, sql, centers, values, |row| row).await
}

async fn insert_rows<'a, T, R: Serialize>(
    db: &mut PgConnection,
    sim_run_id: &str,
    sql: &'static str,
    rows: &'a [T],
    values: impl Fn(&T) -> usize,
    stored: impl Fn(&'a T) -> R,
) -> sqlx::Result<()> {
    // Every row of a table has the same number of days and trials.
    let values = rows.first().map_or(1, values).max(1);
    for rows in rows.chunks((VALUES_PER_INSERT / values).clamp(1, ROWS_PER_INSERT)) {
        let rows: Vec<_> = rows
            .iter()
            .map(|row| Row {
                sim_run_id,
                row: stored(row),
            })
            .collect();
        let document =
            serde_json::to_string(&rows).map_err(|source| sqlx::Error::Encode(Box::new(source)))?;
        sqlx::query(sql).bind(document).execute(&mut *db).await?;
    }
    Ok(())
}
