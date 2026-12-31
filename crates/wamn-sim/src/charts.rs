//! Rows of the chart tables, written in small documents.

use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;
use sched_core::SchedTime;
use serde::Serialize;
use serde::ser::{SerializeSeq, Serializer};
use serde_json::{Value, json};
use sim_core::charts::{
    CenterRow, Charts, DayRow, LineResult, LineRow, SiteDayRow, StockRow, VendorRow,
};
use sim_core::ids::SupplyKey;
use sim_core::item_check::CenterWeekRow;
use sim_core::late_days::{
    LateKey, LateLineRow, LateReasonRow, LateStep, ReasonDays, days as late_days,
};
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
/// About the size of a late line with its steps, counted in values.
const STEP_VALUES: usize = 400;
/// The columns of a vendor that have a value for each trial.
const VENDOR_COLUMNS: usize = 7;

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

#[derive(Serialize)]
struct Reason<'a> {
    policy_number: u32,
    condition_number: u32,
    row_number: usize,
    #[serde(flatten)]
    key: &'a LateKey,
    late_days: Decimal,
    late_lines: u32,
    trials: u32,
}

/// Numbers the rows of each case from one. The rows of a case follow each other.
fn reasons(rows: &[LateReasonRow]) -> Vec<Reason<'_>> {
    let case = |row: &LateReasonRow| (row.policy_number, row.condition_number);
    let cases = rows.chunk_by(|a, b| case(a) == case(b));
    let rows = cases.flat_map(|rows| (1..).zip(rows));
    rows.map(|(row_number, row)| Reason {
        policy_number: row.policy_number,
        condition_number: row.condition_number,
        row_number,
        key: &row.key,
        late_days: row.late_days,
        late_lines: row.late_lines,
        trials: row.trials,
    })
    .collect()
}

#[derive(Serialize)]
struct LateLine<'a> {
    policy_number: u32,
    condition_number: u32,
    sales_order_line_id: &'a str,
    trial: u32,
    late_days: u32,
    shipped_at: Option<DateTime<Utc>>,
    steps: Vec<Value>,
    rest: Vec<Value>,
}

/// Seconds of the run as a time. `start_at` is the first midnight.
fn time(start_at: DateTime<Utc>, at: SchedTime) -> Option<DateTime<Utc>> {
    start_at.checked_add_signed(Duration::try_seconds(at.0)?)
}

fn step(start_at: DateTime<Utc>, step: &LateStep) -> Value {
    let (order_type, number) = match step.order {
        SupplyKey::Purchase(id) => ("purchase", id.0),
        SupplyKey::Transfer(id) => ("transfer", id.0),
        SupplyKey::Job(id) => ("work_order", id.0),
        SupplyKey::Planned(id) => ("planned_order", id.0),
    };
    let time = |at| time(start_at, at);
    let reasons = step
        .reasons
        .iter()
        .map(|row: &ReasonDays| json!({"reason": row.reason, "late_days": late_days(row.micros)}));
    json!({
        "type": step.step,
        "order_type": order_type,
        "order_number": number,
        "item_id": step.node.item_id,
        "site_location_id": step.node.site_location_id,
        "vendor_id": step.vendor_id,
        "origin_site_location_id": step.origin_site_location_id,
        "work_center_id": step.work_center_id,
        "start_at": step.start_at.and_then(time),
        "end_at": time(step.end_at),
        "normal_end_at": step.normal_end_at.and_then(time),
        "reasons": reasons.collect::<Vec<_>>(),
    })
}

fn late_line(start_at: DateTime<Utc>, row: &LateLineRow) -> LateLine<'_> {
    let line = &row.line;
    let rest = line.rest.iter().map(|row| {
        let node = row.node.as_ref();
        json!({
            "reason": row.days.reason,
            "late_days": late_days(row.days.micros),
            "item_id": node.map(|node| &node.item_id),
            "site_location_id": node.map(|node| &node.site_location_id),
            "work_center_id": row.work_center_id,
        })
    });
    LateLine {
        policy_number: row.policy_number,
        condition_number: row.condition_number,
        sales_order_line_id: &line.line.0,
        trial: row.trial,
        late_days: line.late_days,
        shipped_at: line.shipped_at.and_then(|at| time(start_at, at)),
        steps: line.steps.iter().map(|row| step(start_at, row)).collect(),
        rest: rest.collect(),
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
    for LateReasonRow { key, .. } in &charts.late_reasons {
        for (name, id) in [
            ("item_id", &key.item_id),
            ("site_location_id", &key.site_location_id),
            ("vendor_id", &key.vendor_id),
            ("origin_site_location_id", &key.origin_site_location_id),
            ("work_center_id", &key.work_center_id),
        ] {
            id.as_ref().map_or(Ok(()), |id| check_id(name, &id.0))?;
        }
    }
    for row in &charts.vendors {
        check_id("vendor_id", &row.vendor_id.0)?;
    }
    for row in &charts.item_checks {
        check_id("item_id", &row.item_id.0)?;
        check_id("site_location_id", &row.site_location_id.0)?;
    }
    for row in &charts.center_weeks {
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
        item_checks,
        center_weeks,
        late_reasons,
        late_lines,
        vendors,
    } = charts;
    let values = |row: &DayRow| row.stock_value.len() * DAY_COLUMNS;
    let sql = "INSERT INTO sim_daily
               SELECT * FROM jsonb_populate_recordset(NULL::sim_daily, $1::text::jsonb) WHERE seconds > 0";
    insert_rows(db, run, sql, days, values, |row| row).await?;
    let values = |row: &SiteDayRow| row.stock_value.len() * SITE_COLUMNS;
    let sql = "INSERT INTO sim_site_daily
               SELECT * FROM jsonb_populate_recordset(NULL::sim_site_daily, $1::text::jsonb) WHERE seconds > 0";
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
    insert_rows(db, run, sql, centers, values, |row| row).await?;
    let values = |row: &VendorRow| row.orders.len() * VENDOR_COLUMNS;
    let sql = "INSERT INTO sim_vendor_result
               SELECT * FROM jsonb_populate_recordset(NULL::sim_vendor_result, $1::text::jsonb)";
    insert_rows(db, run, sql, vendors, values, |row| row).await?;
    let sql = "INSERT INTO sim_item_check
               SELECT * FROM jsonb_populate_recordset(NULL::sim_item_check, $1::text::jsonb)";
    insert_rows(db, run, sql, item_checks, |_| 1, |row| row).await?;
    let values = |row: &CenterWeekRow| row.waiting_seconds.len() * 5;
    let sql = "INSERT INTO sim_center_week
               SELECT * FROM jsonb_populate_recordset(NULL::sim_center_week, $1::text::jsonb)";
    insert_rows(db, run, sql, center_weeks, values, |row| row).await?;
    let sql = "INSERT INTO sim_late_reason
               SELECT * FROM jsonb_populate_recordset(NULL::sim_late_reason, $1::text::jsonb)";
    insert_rows(db, run, sql, &reasons(late_reasons), |_| 1, |row| row).await?;
    if late_lines.is_empty() {
        return Ok(());
    }
    let start_at: DateTime<Utc> = sqlx::query_scalar(concat!(
        "SELECT ",
        wamn_mrp::day_start_sql!("settings->>'start_date'", "settings->>'timezone'"),
        "
         FROM sim_run WHERE id = $1"
    ))
    .bind(run_id)
    .fetch_one(&mut *db)
    .await?;
    let sql = "INSERT INTO sim_late_line
               SELECT * FROM jsonb_populate_recordset(NULL::sim_late_line, $1::text::jsonb)";
    let values = |_: &LateLineRow| STEP_VALUES;
    insert_rows(db, run, sql, late_lines, values, |row| {
        late_line(start_at, row)
    })
    .await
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
