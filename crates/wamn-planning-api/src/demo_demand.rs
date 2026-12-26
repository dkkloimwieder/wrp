//! Generate an import document from a single catalog snapshot.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use axum::{
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{Datelike, NaiveDate, SecondsFormat};
use serde::Deserialize;
use serde_json::{Number, Value, json};
use sqlx::{PgConnection, PgPool};
use wamn_sim::generate::{
    DemandFault,
    catalog::{self, WorkingDay},
    orders::{self, Shape, add_days},
};

use crate::{
    IMPORT_BYTES,
    error::{Error, JsonBody},
};

// Both quantity columns are numeric(18,6).
const MAX_QTY: u64 = 999_999_999_999;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    site: String,
    start_date: Option<NaiveDate>,
    min_days: Option<Value>,
    days_per_level: Option<Value>,
    sales_days: Option<Number>,
    orders: Option<Number>,
    lines_per_order: Option<Number>,
    items: Option<Number>,
    min_levels: Option<Number>,
    min_qty: Option<Number>,
    max_qty: Option<Number>,
    forecast_weeks: Option<Number>,
    forecast_percent: Option<Number>,
    scenario: Option<String>,
    prefix: Option<String>,
    seed: Option<Number>,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(StatusCode::UNPROCESSABLE_ENTITY, message)
}

impl From<DemandFault> for Error {
    fn from(fault: DemandFault) -> Self {
        invalid(match fault {
            DemandFault::TooFewItems {
                available,
                min_levels,
            } if min_levels > 1 => format!(
                "Only {available} items with at least {min_levels} BOM levels qualify at this site (min_levels)."
            ),
            DemandFault::TooFewItems { available, .. } => {
                format!("Only {available} items qualify at this site.")
            }
            DemandFault::NoWorkingDay { item, .. } => {
                format!("The sales_days span for {item} has 0 working days.")
            }
            DemandFault::LateDate { field } => format!("{field} takes the date past year 9999."),
            DemandFault::NoCustomer => "There are 0 active customers.".into(),
            // Only a simulation asks for the other data.
            other => return Self::from_source(format!("Unexpected fault: {other:?}")),
        })
    }
}

fn delay(field: &str, value: Option<Value>) -> Result<u64, Error> {
    value
        .unwrap_or(Value::from(0))
        .as_u64()
        .ok_or_else(|| invalid(format!("{field} must be a whole number of 0 or more.")))
}

fn integer(
    field: &str,
    value: Option<Number>,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, Error> {
    value
        .unwrap_or_else(|| default.into())
        .as_u64()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| {
            invalid(format!(
                "{field} must be a whole number from {min} to {max}."
            ))
        })
}

struct Span {
    working: Vec<WorkingDay>,
    mondays: BTreeSet<NaiveDate>,
}

fn forecast_dates(start: NaiveDate, weeks: u64) -> Result<BTreeSet<NaiveDate>, DemandFault> {
    let offset = u64::from(start.weekday().num_days_from_monday());
    (0..weeks)
        .map(|week| add_days(start, (7 - offset) % 7 + 7 * week, "forecast_weeks"))
        .collect()
}

async fn open_sales(
    db: &mut PgConnection,
    prefix: &str,
) -> Result<(BTreeSet<String>, BTreeSet<String>), Error> {
    let prefix = format!("{prefix}-");
    let old_orders: Vec<String> = sqlx::query_scalar(
        "SELECT o.number FROM sales_order o JOIN sales_order_status s ON s.id=o.status_id
         WHERE s.open AND starts_with(o.number,$1) AND substr(o.number,length($1)+1) ~ '^[1-9][0-9]*$'",
    )
    .bind(&prefix)
    .fetch_all(&mut *db)
    .await?;
    let old_lines: Vec<String> = sqlx::query_scalar(
        "SELECT l.number FROM sales_order_line l JOIN sales_order_line_status s ON s.id=l.status_id
         JOIN sales_order o ON o.id=l.sales_order_id
         WHERE s.open AND starts_with(o.number,$1) AND substr(o.number,length($1)+1) ~ '^[1-9][0-9]*$'
           AND l.line_number > 0 AND l.number=o.number || '-' || l.line_number",
    )
    .bind(&prefix)
    .fetch_all(db)
    .await?;
    Ok((
        old_orders.into_iter().collect(),
        old_lines.into_iter().collect(),
    ))
}

fn check_size(bytes: usize) -> Result<(), Error> {
    if bytes > IMPORT_BYTES {
        return Err(invalid("The import limit is 64 MiB."));
    }
    Ok(())
}

// Encode each row once so a large request cannot build an unbounded JSON tree.
fn append(rows: &mut Vec<u8>, row: Value) -> Result<(), Error> {
    if rows.last() != Some(&b'[') {
        rows.push(b',');
    }
    serde_json::to_writer(&mut *rows, &row).map_err(Error::from_source)?;
    check_size(rows.len())
}

fn weekly(sales: u128, days: u64, percent: u64) -> Result<String, Error> {
    // Round once, after scaling the full sales total.
    sales
        .checked_mul(7)
        .and_then(|n| n.checked_mul(u128::from(percent)))
        .map(|n| n.div_ceil(u128::from(days) * 100))
        .filter(|&n| n <= u128::from(MAX_QTY))
        .map(|n| n.to_string())
        .ok_or_else(|| invalid(format!("Weekly quantity exceeds the maximum of {MAX_QTY}.")))
}

pub(crate) async fn post(
    State(pool): State<PgPool>,
    JsonBody(req): JsonBody<Request>,
) -> Result<Response, Error> {
    let orders = integer("orders", req.orders, 50, 1, u64::MAX)?;
    let lines = integer("lines_per_order", req.lines_per_order, 1, 1, u64::MAX)?;
    let count = integer("items", req.items, 5, 1, u64::MAX)?;
    let levels = integer("min_levels", req.min_levels, 1, 1, u64::MAX)?;
    let days = integer("sales_days", req.sales_days, 60, 1, u64::MAX)?;
    let min_days = delay("min_days", req.min_days)?;
    let days_per_level = delay("days_per_level", req.days_per_level)?;
    let weeks = integer("forecast_weeks", req.forecast_weeks, 12, 0, u64::MAX)?;
    let percent = integer("forecast_percent", req.forecast_percent, 100, 0, u64::MAX)?;
    let max = integer("max_qty", req.max_qty, 200, 1, MAX_QTY)?;
    let min = integer("min_qty", req.min_qty, 10, 1, max)?;
    let seed = integer("seed", req.seed, 1, 0, u64::MAX)?;
    let prefix = req.prefix.unwrap_or_else(|| "DEMO".into());
    let scenario = req.scenario.unwrap_or_else(|| "baseline".into());

    if lines > count {
        return Err(invalid(format!(
            "lines_per_order exceeds the {count} selected items."
        )));
    }
    let line_count = u128::from(orders) * u128::from(lines);
    if line_count < u128::from(count) {
        return Err(invalid(format!(
            "Only {line_count} sales lines are available for {count} items."
        )));
    }
    // Even with empty business keys, a line or forecast needs at least 100 bytes.
    let max_lines = (IMPORT_BYTES / (100 + 2 * prefix.len())) as u128;
    if line_count > max_lines {
        return Err(invalid(format!(
            "With {lines} lines per order, at most {} orders fit the 64 MiB import limit.",
            max_lines / u128::from(lines)
        )));
    }
    let max_forecasts = (IMPORT_BYTES / (100 + scenario.len())) as u128;
    if u128::from(count) * u128::from(weeks) > max_forecasts {
        return Err(invalid(format!(
            "forecast_weeks must be from 0 to {} for this import.",
            max_forecasts / u128::from(count)
        )));
    }

    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let sites = catalog::sites(&mut tx, Some(&req.site), req.start_date).await?;
    let site = sites.into_iter().next().ok_or_else(|| {
        invalid("Unknown site. Found 0 sites with that number and a default demand pool.")
    })?;
    let last = NaiveDate::from_ymd_opt(9999, 12, 31)
        .ok_or_else(|| Error::from_source("Cannot represent the last date of year 9999."))?;
    let available = (last - site.start).num_days() + 1;
    if site.start.year() < 1 || available <= 0 {
        return Err(invalid("The start_date year must be from 1 to 9999."));
    }
    if days > available.unsigned_abs() {
        return Err(invalid(format!(
            "Only {available} dates are available for sales_days."
        )));
    }
    let earliest = add_days(site.start, min_days, "min_days")?;
    let customers = catalog::customers(&mut tx).await?;
    if customers.is_empty() {
        return Err(DemandFault::NoCustomer.into());
    }

    let items = catalog::sale_items(&mut tx, &site.timezone, site.start)
        .await?
        .remove(&site.id)
        .unwrap_or_default();
    let count = usize::try_from(count).map_err(Error::from_source)?;
    let choice = orders::choose(&items, levels, count, seed)?;

    let length = i32::try_from(days).map_err(Error::from_source)?;
    let mut spans = BTreeMap::new();
    let mut selected = Vec::with_capacity(count);
    for &at in choice.items() {
        let item = &items[at];
        let extra = days_per_level
            .checked_mul(item.levels)
            .ok_or_else(|| invalid("days_per_level takes the date past year 9999."))?;
        let first = add_days(earliest, extra, "days_per_level")?;
        if let Entry::Vacant(entry) = spans.entry(first) {
            add_days(first, days - 1, "sales_days")?;
            let working = catalog::working_days(&mut tx, &site, first, length).await?;
            if working.is_empty() {
                return Err(DemandFault::NoWorkingDay {
                    item: item.number.clone(),
                    site: site.number.clone(),
                }
                .into());
            }
            entry.insert(Span {
                working,
                mondays: forecast_dates(first, weeks)?,
            });
        }
        selected.push((item, first));
    }
    // Keep the original range. Changing it can change how many draws rand consumes.
    let original_count = match spans.get(&site.start) {
        Some(span) => span.working.len(),
        None => catalog::working_days(&mut tx, &site, site.start, length)
            .await?
            .len(),
    };
    let (mut old_orders, mut old_lines) = open_sales(&mut tx, &prefix).await?;

    let mut body = br#"{"sales_order":["#.to_vec();
    let mut details = br#"],"sales_order_line":["#.to_vec();
    let mut totals = BTreeMap::<&str, (&str, u128, &Span)>::new();
    let orders = usize::try_from(orders).map_err(Error::from_source)?;
    let lines = usize::try_from(lines).map_err(Error::from_source)?;
    let draw = choice.draw(Shape {
        spans: selected
            .iter()
            .map(|(_, first)| spans[first].working.len())
            .collect(),
        range: original_count,
        customers: customers.len(),
        orders,
        lines,
        quantity: (min, max),
    });
    for order in draw {
        let number = format!("{prefix}-{}", order.number);
        old_orders.remove(&number);
        append(
            &mut body,
            json!({
                "number": number, "type": "standard", "status": "open",
                "customer": customers[order.customer].number,
                "site_location": req.site, "subsidiary": site.subsidiary
            }),
        )?;
        for (index, row) in order.lines.iter().enumerate() {
            let (item, first) = &selected[row.item];
            let span = &spans[first];
            let date = span.working[row.day].at;
            if date.year() > 9999 {
                return Err(invalid("sales_days takes the UTC date past year 9999."));
            }
            let date = date.to_rfc3339_opts(SecondsFormat::Micros, true);
            let line = index + 1;
            totals
                .entry(&item.number)
                .or_insert((&item.unit, 0, span))
                .1 += u128::from(row.quantity);
            let line_number = format!("{number}-{line}");
            old_lines.remove(&line_number);
            append(
                &mut details,
                json!({
                    "sales_order": number, "line_number": line, "number": line_number,
                    "status": "open", "item": item.number, "uom": item.unit,
                    "demand_pool": site.demand_pool, "ordered_quantity": row.quantity.to_string(),
                    "requested_at": date, "promised_at": date
                }),
            )?;
        }
        check_size(body.len() + details.len())?;
    }
    for (rows, old) in [(&mut body, old_orders), (&mut details, old_lines)] {
        for number in old {
            append(rows, json!({"number":number,"status":"closed"}))?;
        }
    }
    check_size(body.len() + details.len())?;
    body.append(&mut details);

    if weeks > 0 {
        let forecast = |item: &str, unit: &str, date: NaiveDate, quantity: &str| {
            json!({
                "item": item, "site_location": req.site, "demand_pool": site.demand_pool,
                "bucket_date": date, "quantity": quantity, "uom": unit, "scenario": scenario
            })
        };
        body.extend_from_slice(br#"],"demand_forecast":["#);
        for (&item, &(unit, sales, span)) in &totals {
            let quantity = weekly(sales, days, percent)?;
            for &day in &span.mondays {
                append(&mut body, forecast(item, unit, day, &quantity))?;
            }
        }
        let old = sqlx::query_as::<_, (String, String, NaiveDate)>(
            "SELECT i.number,u.code,f.bucket_date FROM demand_forecast f
             JOIN item i ON i.id=f.item_id JOIN unit_of_measure u ON u.id=f.uom_id
             WHERE f.site_location_id=$1 AND f.scenario=$2 AND f.bucket_date >= $3
               AND f.demand_pool_id=default_demand_pool_id() AND f.quantity<>0
             ORDER BY i.number,f.bucket_date",
        )
        .bind(site.id)
        .bind(&scenario)
        .bind(site.start)
        .fetch_all(&mut *tx)
        .await?;
        for (item, unit, day) in old {
            if totals
                .get(item.as_str())
                .is_none_or(|(_, _, span)| !span.mondays.contains(&day))
            {
                append(&mut body, forecast(&item, &unit, day, "0"))?;
            }
        }
    }
    tx.commit().await?;
    body.extend_from_slice(b"]}");
    check_size(body.len())?;
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}
