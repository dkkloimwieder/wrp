//! Generate an import document from a single catalog snapshot.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use axum::{
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Datelike, Days, NaiveDate, SecondsFormat, Utc};
use rand::{RngExt, SeedableRng, rngs::StdRng, seq::SliceRandom};
use serde::Deserialize;
use serde_json::{Number, Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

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

#[derive(sqlx::FromRow)]
struct Site {
    id: Uuid,
    subsidiary: String,
    demand_pool: String,
    timezone: String,
    start: NaiveDate,
}

struct Span {
    working: Vec<DateTime<Utc>>,
    mondays: BTreeSet<NaiveDate>,
}

async fn working_days(
    db: &mut PgConnection,
    site: &Site,
    start: NaiveDate,
    days: i32,
) -> Result<Vec<DateTime<Utc>>, Error> {
    let dates = sqlx::query_scalar(
        "SELECT (d.day + time '15:00') AT TIME ZONE $4
         FROM location_calendar lc JOIN calendar c ON c.id=lc.calendar_id AND c.active
         CROSS JOIN (SELECT $2::date + n AS day FROM generate_series(0,$3::int-1) n) d
         LEFT JOIN calendar_exception e ON e.calendar_id=c.id AND e.exception_date=d.day
         WHERE lc.site_location_id=$1
           AND coalesce(e.working_day, c.workday_mask & (1 << (extract(isodow FROM d.day)::int-1)) <> 0)
         ORDER BY d.day",
    )
    .bind(site.id)
    .bind(start)
    .bind(days)
    .bind(&site.timezone)
    .fetch_all(db)
    .await?;
    Ok(dates)
}

fn add_days(start: NaiveDate, days: u64, field: &str) -> Result<NaiveDate, Error> {
    start
        .checked_add_days(Days::new(days))
        .filter(|date| date.year() <= 9999)
        .ok_or_else(|| invalid(format!("{field} takes the date past year 9999.")))
}

fn forecast_dates(start: NaiveDate, weeks: u64) -> Result<BTreeSet<NaiveDate>, Error> {
    let offset = u64::from(start.weekday().num_days_from_monday());
    (0..weeks)
        .map(|week| add_days(start, (7 - offset) % 7 + 7 * week, "forecast_weeks"))
        .collect()
}

/// Names an item at a site.
type Key = (Uuid, String);

#[derive(Default)]
struct Part {
    // Each parent with the levels that it adds: one for a BOM, none for a transfer.
    parents: Vec<(Key, u64)>,
    is_input: bool,
    remaining: usize,
    levels: u64,
    unit: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Route {
    site: Uuid,
    number: String,
    unit: Option<String>,
    // The site that sends the item, or None when this site makes it.
    origin: Option<Uuid>,
    child: Option<String>,
    is_input: bool,
}

type Item = (String, String, u64);

async fn candidates(
    db: &mut PgConnection,
    site: &Site,
    min_levels: u64,
) -> Result<(Vec<Item>, Vec<Item>), Error> {
    // As in MRP, a make source must resolve to exactly one revision.
    // Check the BOM on start_date before applying any sales delays.
    // A site BOM can use an item even when its parent has no active source.
    // Read every site because a transferred item takes its levels from its origin.
    // Any make source in effect hides the transfers, even one without a usable
    // revision. MRP rejects such a route, so the item cannot qualify.
    let rows = sqlx::query_as::<_, Route>(
        "WITH revisions AS (
            SELECT r.id, r.bom_id, r.site_location_id
            FROM bom_revision r
            JOIN bom_revision_status rs ON rs.id=r.status_id AND rs.code='active'
            JOIN bom b ON b.id=r.bom_id
            JOIN bom_status bs ON bs.id=b.status_id AND bs.code='active'
            JOIN bom_site a ON a.bom_id=r.bom_id AND a.site_location_id=r.site_location_id
            WHERE a.active
              AND (r.effective_at IS NULL OR (r.effective_at AT TIME ZONE $1)::date <= $2)
              AND (r.expiration_at IS NULL OR (r.expiration_at AT TIME ZONE $1)::date >= $2)
         ), sources AS (
            SELECT * FROM item_source
            WHERE active
              AND (effective_at IS NULL OR (effective_at AT TIME ZONE $1)::date <= $2)
              AND (expiration_at IS NULL OR (expiration_at AT TIME ZONE $1)::date >= $2)
         ), made AS (
            SELECT s.site_location_id, s.item_id, r.id AS revision,
                   count(*) OVER (PARTITION BY s.id) AS matches
            FROM sources s
            JOIN bom_item bi ON bi.bom_id=s.bom_id AND bi.item_id=s.item_id
            JOIN revisions r ON r.bom_id=s.bom_id AND r.site_location_id=s.site_location_id
            WHERE s.source_type='make'
              AND (s.bom_revision_id IS NULL OR s.bom_revision_id=r.id)
         ), routes AS (
            SELECT site_location_id, item_id, revision, NULL::uuid AS origin
            FROM made WHERE matches=1
            UNION ALL
            SELECT s.site_location_id, s.item_id, NULL, s.src_site_location_id
            FROM sources s
            WHERE s.source_type='transfer' AND NOT EXISTS (
                SELECT FROM sources m WHERE m.source_type='make'
                  AND (m.site_location_id,m.item_id)=(s.site_location_id,s.item_id))
         ), inputs AS (
            SELECT o.bom_revision_id, r.site_location_id, child.number
            FROM bom_operation o
            JOIN revisions r ON r.id=o.bom_revision_id
            JOIN bom_operation_status os ON os.id=o.status_id AND os.code='active'
            JOIN bom_operation_line l ON l.bom_operation_id=o.id
            JOIN bom_operation_line_status ls ON ls.id=l.status_id AND ls.code='active'
            JOIN bom_operation_line_type t ON t.id=l.type_id AND t.code='input'
            JOIN item child ON child.id=l.item_id
         )
         SELECT r.site_location_id AS site, i.number,
                CASE WHEN st.code='active' AND NOT p.phantom AND p.planning_method <> 'none'
                     THEN u.code END AS unit,
                r.origin, inputs.number AS child,
                (r.site_location_id,i.number) IN (SELECT site_location_id,number FROM inputs) AS is_input
         FROM routes r
         JOIN item i ON i.id=r.item_id
         JOIN item_status st ON st.id=i.status_id
         LEFT JOIN item_planning_policy p ON p.site_location_id=r.site_location_id AND p.item_id=i.id
         LEFT JOIN unit_of_measure u ON u.id=coalesce(i.sales_uom_id,i.stock_uom_id)
         LEFT JOIN inputs ON inputs.bom_revision_id=r.revision",
    )
    .bind(&site.timezone)
    .bind(site.start)
    .fetch_all(db)
    .await?;

    // The map gives both groups a stable order by item number before the shuffle.
    let mut parts = BTreeMap::<Key, Part>::new();
    for row in rows {
        let key = (row.site, row.number);
        let part = parts.entry(key.clone()).or_default();
        part.unit = row.unit;
        part.is_input = row.is_input;
        // The item itself counts as a level where it is made.
        let (step, input) = match row.origin {
            Some(origin) => (0, Some((origin, key.1.clone()))),
            None => (1, row.child.map(|child| (row.site, child))),
        };
        part.levels = step;
        if let Some(input) = input {
            part.remaining += 1;
            parts.entry(input).or_default().parents.push((key, step));
        }
    }
    // Resolve each item once, from leaves to parents. Cycles and their
    // ancestors keep unresolved inputs and cannot qualify.
    let mut ready: Vec<_> = parts
        .iter()
        .filter(|(_, p)| p.remaining == 0)
        .map(|(key, _)| key.clone())
        .collect();
    while let Some(key) = ready.pop() {
        let levels = parts[&key].levels;
        for (parent, step) in parts[&key].parents.clone() {
            let Some(part) = parts.get_mut(&parent) else {
                unreachable!("Every parent has a source")
            };
            part.levels = part.levels.max(levels + step);
            part.remaining -= 1;
            if part.remaining == 0 {
                ready.push(parent);
            }
        }
    }
    let mut finished = Vec::new();
    let mut components = Vec::new();
    for ((at, number), part) in parts {
        if at == site.id
            && part.remaining == 0
            && part.levels >= min_levels
            && let Some(unit) = part.unit
        {
            if part.is_input {
                components.push((number, unit, part.levels));
            } else {
                finished.push((number, unit, part.levels));
            }
        }
    }
    Ok((finished, components))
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
    let site = sqlx::query_as::<_, Site>(
        "SELECT l.id, s.number AS subsidiary, p.number AS demand_pool, t.timezone,
                coalesce($2::date,(current_timestamp AT TIME ZONE t.timezone)::date) AS start
         FROM location l JOIN subsidiary s ON s.id=l.subsidiary_id
         CROSS JOIN system_setting t CROSS JOIN demand_pool p
         WHERE l.site AND l.number=$1 AND p.is_default",
    )
    .bind(&req.site)
    .bind(req.start_date)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| {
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
    let customers: Vec<String> = sqlx::query_scalar(
        "SELECT c.number FROM customer c JOIN customer_status s ON s.id=c.status_id
         WHERE s.code='active' ORDER BY c.number",
    )
    .fetch_all(&mut *tx)
    .await?;
    if customers.is_empty() {
        return Err(invalid("There are 0 active customers."));
    }

    let (mut items, mut components) = candidates(&mut tx, &site, levels).await?;
    let available = items.len() + components.len();
    let count = usize::try_from(count).map_err(Error::from_source)?;
    if count > available {
        if levels > 1 {
            return Err(invalid(format!(
                "Only {available} items with at least {levels} BOM levels qualify at this site (min_levels)."
            )));
        }
        return Err(invalid(format!(
            "Only {available} items qualify at this site."
        )));
    }
    // Cargo.lock fixes the rand version and therefore the StdRng output.
    let mut rng = StdRng::seed_from_u64(seed);
    items.shuffle(&mut rng);
    components.shuffle(&mut rng);
    items.extend(components);
    items.truncate(count);
    items.shuffle(&mut rng);

    let length = i32::try_from(days).map_err(Error::from_source)?;
    let mut spans = BTreeMap::new();
    let mut selected = Vec::with_capacity(count);
    for (number, unit, depth) in items {
        let extra = days_per_level
            .checked_mul(depth)
            .ok_or_else(|| invalid("days_per_level takes the date past year 9999."))?;
        let first = add_days(earliest, extra, "days_per_level")?;
        if let Entry::Vacant(entry) = spans.entry(first) {
            add_days(first, days - 1, "sales_days")?;
            let working = working_days(&mut tx, &site, first, length).await?;
            if working.is_empty() {
                return Err(invalid(format!(
                    "The sales_days span for {number} has 0 working days."
                )));
            }
            entry.insert(Span {
                working,
                mondays: forecast_dates(first, weeks)?,
            });
        }
        selected.push((number, unit, first));
    }
    // Keep the original range. Changing it can change how many draws rand consumes.
    let original_count = match spans.get(&site.start) {
        Some(span) => span.working.len(),
        None => working_days(&mut tx, &site, site.start, length)
            .await?
            .len(),
    };
    let (mut old_orders, mut old_lines) = open_sales(&mut tx, &prefix).await?;

    let mut body = br#"{"sales_order":["#.to_vec();
    let mut details = br#"],"sales_order_line":["#.to_vec();
    let mut totals = BTreeMap::<&str, (&str, u128, &Span)>::new();
    let orders = usize::try_from(orders).map_err(Error::from_source)?;
    let lines = usize::try_from(lines).map_err(Error::from_source)?;
    // The last order in the first pass can wrap back to the first item.
    let mut indices: Vec<_> = (0..count).chain(0..lines).collect();
    let mut offset = 0;
    for order in 1..=orders {
        let number = format!("{prefix}-{order}");
        let draw = rng.random_range(0..original_count.max(1));
        let customer = &customers[rng.random_range(0..customers.len())];
        old_orders.remove(&number);
        append(
            &mut body,
            json!({
                "number": number, "type": "standard", "status": "open", "customer": customer,
                "site_location": req.site, "subsidiary": site.subsidiary
            }),
        )?;
        // Walk the shuffled items once for coverage. Then sample each order independently.
        let chosen = if offset < count {
            let start = offset;
            offset += lines;
            &indices[start..offset]
        } else {
            indices[..count].partial_shuffle(&mut rng, lines).0
        };
        for (index, &item) in chosen.iter().enumerate() {
            let (item, unit, first) = &selected[item];
            let span = &spans[first];
            // Rotate the draw so every day is reachable even in a longer list.
            let day = if span.working.len() == original_count {
                draw
            } else {
                (draw + order - 1) % span.working.len()
            };
            let date = span.working[day];
            if date.year() > 9999 {
                return Err(invalid("sales_days takes the UTC date past year 9999."));
            }
            let date = date.to_rfc3339_opts(SecondsFormat::Micros, true);
            let line = index + 1;
            let qty = rng.random_range(min..=max);
            totals.entry(item).or_insert((unit, 0, span)).1 += u128::from(qty);
            let line_number = format!("{number}-{line}");
            old_lines.remove(&line_number);
            append(
                &mut details,
                json!({
                    "sales_order": number, "line_number": line, "number": line_number,
                    "status": "open", "item": item, "uom": unit, "demand_pool": site.demand_pool,
                    "ordered_quantity": qty.to_string(), "requested_at": date, "promised_at": date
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
