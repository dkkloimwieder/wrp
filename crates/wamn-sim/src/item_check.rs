//! Items and work centers of a completed run that need a check.
//!
//! The tables have only numbers that nobody can calculate later. This module calculates the
//! money, the percents and the problems when somebody reads them.

mod proposals;

use std::cmp::Reverse;
use std::collections::BTreeMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::problems::{ItemValues, Problem, holding_cost};
use sim_core::result::round_stored;
use sqlx::{FromRow, PgConnection, PgPool};
use uuid::Uuid;

use self::proposals::Settings;
use crate::store::{READ_ONLY, record as read_record};
use crate::{Error, RunRecord, RunStatus};

/// Which rows of a policy and condition to read.
#[derive(Debug, Clone, Default)]
pub struct ItemCheckRequest {
    /// Number of the policy, from one.
    pub policy: u32,
    /// Number of the condition, from one.
    pub condition: u32,
    /// Only this item.
    pub item: Option<Uuid>,
    /// Only this site.
    pub site: Option<Uuid>,
    /// Only items with this problem.
    pub problem: Option<Problem>,
    /// Only items with this text in their number, in any case.
    pub search: Option<String>,
    /// Whether the rows follow the numbers of the items: true for ascending, false for
    /// descending. Absent means the weight of the problems.
    pub by_item: Option<bool>,
    /// Also items without a problem.
    pub all: bool,
    /// Most rows of the answer.
    pub limit: usize,
    /// Rows before the first one of the answer.
    pub offset: usize,
}

#[derive(Debug, FromRow)]
struct ItemRow {
    item_id: Uuid,
    item: String,
    item_name: String,
    site_location_id: Uuid,
    site: String,
    made: bool,
    standard_cost: Decimal,
    stock_qty: Decimal,
    untouched_qty: Decimal,
    waiting_days: i32,
    orders: i32,
    order_qty: Decimal,
    setup_seconds: i64,
    setup_cost: Decimal,
    late_deliveries: i32,
    delaying_deliveries: i32,
    planned_qty: Decimal,
    changed_qty: Decimal,
    // Absent for a run from before migration 0034.
    daily_demand: Option<Decimal>,
    late_days_p90: Option<i32>,
    delivery_days_late_p90: Option<i32>,
}

#[derive(Debug, FromRow)]
struct ReasonRow {
    item_id: Uuid,
    site_location_id: Uuid,
    reason: String,
    vendor_id: Option<Uuid>,
    vendor: Option<String>,
    late_days: Decimal,
    late_lines: i32,
    trials: i32,
}

fn text(value: Decimal) -> String {
    round_stored(value).normalize().to_string()
}

/// Reads the record of a completed run and checks the numbers of the case.
async fn completed(
    db: &mut PgConnection,
    run: Uuid,
    (policy, condition): (u32, u32),
) -> Result<Option<RunRecord>, Error> {
    let record = read_record(db, run).await?;
    if record.status != RunStatus::Completed {
        return Err(crate::error::run_without_results(run, record.status));
    }
    let within = |number: u32, count: usize| {
        usize::try_from(number).is_ok_and(|number| (1..=count).contains(&number))
    };
    let known =
        within(policy, record.policy_names().len()) && within(condition, record.conditions().len());
    Ok(known.then_some(record))
}

/// Whether the values of a case are known. A run from before them and a failed case have none.
///
/// The table of the items came together with the one of the weeks, and it is never empty.
async fn is_recorded(
    db: &mut PgConnection,
    run: Uuid,
    (policy, condition): (u32, u32),
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM sim_item_check WHERE sim_run_id = $1)
            AND NOT EXISTS (SELECT FROM sim_case WHERE sim_run_id = $1 AND policy_number = $2
                                AND condition_number = $3 AND status = 'failed')",
    )
    .bind(run)
    .bind(i64::from(policy))
    .bind(i64::from(condition))
    .fetch_one(db)
    .await
}

fn setting(record: &RunRecord, name: &str) -> u32 {
    let number = record.settings[name].as_u64();
    number
        .and_then(|number| u32::try_from(number).ok())
        .unwrap_or(1)
}

/// Reads the items of one policy and condition with their values and problems.
///
/// The order is late days, then the value of the untouched stock, then the numbers of the item
/// and the site. `recorded` is false for a run from before these values and for a failed policy. Nothing is
/// known then.
///
/// # Errors
///
/// Returns [an unknown run](Error::is_unknown_run), also for an unknown policy or condition,
/// [a run without results](Error::is_run_without_results) or a database failure.
pub async fn read_item_check(
    pool: &PgPool,
    run: Uuid,
    request: &ItemCheckRequest,
) -> Result<Value, Error> {
    let mut tx = pool.begin_with(READ_ONLY).await?;
    let case = (request.policy, request.condition);
    let Some(record) = completed(&mut tx, run, case).await? else {
        return Err(crate::error::unknown_run(run));
    };
    let recorded = is_recorded(&mut tx, run, case).await?;
    let (policy, condition) = (i64::from(case.0), i64::from(case.1));
    let rows: Vec<ItemRow> = sqlx::query_as(
        "SELECT c.*, item.number AS item, item.name AS item_name, site.number AS site
         FROM sim_item_check c
         JOIN item ON item.id = c.item_id
         JOIN location site ON site.id = c.site_location_id
         WHERE c.sim_run_id = $1 AND c.policy_number = $2 AND c.condition_number = $3
             AND ($4::uuid IS NULL OR c.item_id = $4)
             AND ($5::uuid IS NULL OR c.site_location_id = $5)
             AND ($6::text IS NULL OR strpos(lower(item.number), lower($6)) > 0)",
    )
    .bind(run)
    .bind(policy)
    .bind(condition)
    .bind(request.item)
    .bind(request.site)
    .bind(&request.search)
    .fetch_all(&mut *tx)
    .await?;
    let found: Vec<ReasonRow> = sqlx::query_as(
        "SELECT r.item_id, r.site_location_id, r.reason, r.vendor_id, vendor.number AS vendor,
                r.late_days, r.late_lines, r.trials
         FROM sim_late_reason r LEFT JOIN vendor ON vendor.id = r.vendor_id
         WHERE r.sim_run_id = $1 AND r.policy_number = $2 AND r.condition_number = $3
             AND r.item_id IS NOT NULL
         ORDER BY r.late_days DESC, r.row_number",
    )
    .bind(run)
    .bind(policy)
    .bind(condition)
    .fetch_all(&mut *tx)
    .await?;
    let mut reasons = BTreeMap::<_, Vec<ReasonRow>>::new();
    for row in found {
        let place = (row.item_id, row.site_location_id);
        reasons.entry(place).or_default().push(row);
    }

    let (trials, days) = (setting(&record, "trials"), setting(&record, "days"));
    let pct = record.settings["holding_cost_pct"].as_str();
    let pct: Decimal = pct.and_then(|pct| pct.parse().ok()).unwrap_or_default();
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let place = (row.item_id, row.site_location_id);
        let reasons = reasons.remove(&place).unwrap_or_default();
        let count = |number: i32| u32::try_from(number).unwrap_or(0);
        let values = ItemValues {
            made: row.made,
            trials,
            days,
            standard_cost: row.standard_cost,
            holding_cost_pct: pct,
            untouched_qty: row.untouched_qty,
            orders: count(row.orders),
            order_qty: row.order_qty,
            setup_cost: row.setup_cost,
            late_days: reasons.iter().map(|row| row.late_days).sum(),
            late_deliveries: count(row.late_deliveries),
            delaying_deliveries: count(row.delaying_deliveries),
            planned_qty: row.planned_qty,
            changed_qty: row.changed_qty,
        };
        let problems = values.problems()?;
        let shown = match request.problem {
            Some(problem) => problems.contains(&problem),
            // Too few orders alone are no reason to look at an item.
            None => request.all || problems.iter().any(|row| *row != Problem::NotEnoughData),
        };
        if shown {
            let untouched = row.untouched_qty * row.standard_cost;
            items.push((row, values, problems, reasons, untouched));
        }
    }
    items.sort_by_cached_key(|(row, values, _, _, untouched)| {
        let names = (row.item.clone(), row.site.clone());
        (Reverse(values.late_days), Reverse(*untouched), names)
    });
    if let Some(ascending) = request.by_item {
        items.sort_by(|a, b| {
            let order = (&a.0.item, &a.0.site).cmp(&(&b.0.item, &b.0.site));
            if ascending { order } else { order.reverse() }
        });
    }
    let total = items.len();
    let mean = |sum: Decimal| text(sum / Decimal::from(trials.max(1)));
    let page = items.into_iter().skip(request.offset).take(request.limit);
    let page: Vec<_> = page.collect();
    let places = page
        .iter()
        .map(|(row, ..)| (row.item_id, row.site_location_id));
    let places: Vec<_> = places.collect();
    let settings = Settings::read(&mut tx, &record, request.policy, &places).await?;
    tx.commit().await?;
    let rows = page
        .into_iter()
        .map(|(row, values, problems, reasons, untouched)| {
            let stock_value = row.stock_qty * row.standard_cost;
            let average = row.order_qty.checked_div(row.orders.into());
            let reasons = reasons.iter().map(|row| {
                json!({
                    "reason": row.reason, "vendor_id": row.vendor_id.map(|id| id.to_string()),
                    "vendor": row.vendor, "late_days": mean(row.late_days),
                    "late_lines": mean(row.late_lines.into()), "trials": row.trials
                })
            });
            Ok(json!({
                "item_id": row.item_id.to_string(),
                "item": row.item,
                "item_name": row.item_name,
                "site_location_id": row.site_location_id.to_string(),
                "site": row.site,
                "made": row.made,
                "problems": problems,
                "main_problem": problems.first(),
                "proposals": settings.proposals(&row, &values, &problems),
                "values": {
                    "late_days": mean(values.late_days),
                    "stock_qty": text(row.stock_qty),
                    "stock_value": text(stock_value),
                    "holding_cost": text(holding_cost(stock_value, pct, days)?),
                    "untouched_qty": text(row.untouched_qty),
                    "untouched_value": text(untouched),
                    "waiting_days": mean(row.waiting_days.into()),
                    "orders": mean(row.orders.into()),
                    "orders_total": row.orders,
                    "average_order_qty": average.map(text),
                    "setup_hours": mean(Decimal::from(row.setup_seconds) / Decimal::from(3_600)),
                    "setup_cost": mean(row.setup_cost),
                    "late_deliveries_total": row.late_deliveries,
                    "delaying_deliveries_total": row.delaying_deliveries,
                    "plan_change_pct": values.plan_change_pct().map(text),
                },
                "reasons": reasons.collect::<Vec<_>>(),
            }))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let pct = record.settings["holding_cost_pct"].clone();
    Ok(json!({
        "recorded": recorded, "trials": trials, "days": days, "holding_cost_pct": pct,
        "rows": rows, "total": total
    }))
}

#[derive(Debug, FromRow)]
struct WeekRow {
    work_center_id: Uuid,
    week: NaiveDate,
    open_hours: Decimal,
    load_mean: Option<Decimal>,
    load_p90: Option<Decimal>,
    waiting_mean: Option<Decimal>,
    waiting_p90: Option<Decimal>,
    stop_mean: Option<Decimal>,
    stop_p90: Option<Decimal>,
    held_mean: Option<Decimal>,
    held_p90: Option<Decimal>,
    gap_mean: Option<Decimal>,
    gap_p90: Option<Decimal>,
    behind_mean: Option<Decimal>,
    behind_p90: Option<Decimal>,
}

#[derive(Debug, FromRow)]
struct CenterRow {
    work_center_id: Uuid,
    number: Option<String>,
    name: Option<String>,
    site: Option<String>,
    late_days: Decimal,
}

/// Reads the work centers of one policy and condition by week, and which are bottlenecks.
///
/// A bottleneck caused late days, and ready work waited while its stations were busy or
/// stopped. A high load alone is no bottleneck.
///
/// # Errors
///
/// Returns the errors of [read_item_check].
pub async fn read_center_check(pool: &PgPool, run: Uuid, case: (u32, u32)) -> Result<Value, Error> {
    let mut tx = pool.begin_with(READ_ONLY).await?;
    let Some(record) = completed(&mut tx, run, case).await? else {
        return Err(crate::error::unknown_run(run));
    };
    let recorded = is_recorded(&mut tx, run, case).await?;
    let (policy, condition) = (i64::from(case.0), i64::from(case.1));
    let weeks: Vec<WeekRow> = sqlx::query_as(include_str!("item_check/weeks.sql"))
        .bind(run)
        .bind(policy)
        .bind(condition)
        .bind(recorded)
        .fetch_all(&mut *tx)
        .await?;
    let centers: Vec<CenterRow> = sqlx::query_as(
        "SELECT c.work_center_id, w.number, w.name, site.number AS site, coalesce((
                    SELECT sum(late_days) FROM sim_late_reason r
                    WHERE r.sim_run_id = $1 AND r.policy_number = $2 AND r.condition_number = $3
                        AND r.work_center_id = c.work_center_id
                ), 0) AS late_days
         FROM sim_center_daily c
         LEFT JOIN work_center w ON w.id = c.work_center_id
         LEFT JOIN location site ON site.id = w.site_location_id
         WHERE c.sim_run_id = $1 AND c.policy_number = $2 AND c.condition_number = $3
         ORDER BY late_days DESC, w.number, c.work_center_id",
    )
    .bind(run)
    .bind(policy)
    .bind(condition)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let trials = setting(&record, "trials");
    let mut waited = BTreeMap::<Uuid, Decimal>::new();
    for row in &weeks {
        *waited.entry(row.work_center_id).or_default() += row.waiting_mean.unwrap_or_default();
    }
    let centers = centers.iter().map(|row| {
        let waiting = waited.get(&row.work_center_id).copied().unwrap_or_default();
        json!({
            "work_center_id": row.work_center_id.to_string(), "work_center": row.number,
            "work_center_name": row.name, "site": row.site,
            "late_days": recorded.then(|| text(row.late_days / Decimal::from(trials.max(1)))),
            "waiting_hours": recorded.then(|| text(waiting)),
            "bottleneck": recorded.then(|| !row.late_days.is_zero() && !waiting.is_zero()),
        })
    });
    let weeks = weeks.iter().map(|row| {
        let pair = |mean: Option<Decimal>, p90: Option<Decimal>| {
            json!({"mean": mean.map(text), "p90": p90.map(text)})
        };
        json!({
            "work_center_id": row.work_center_id.to_string(), "week": row.week,
            "open_hours": text(row.open_hours),
            "load_pct": pair(row.load_mean, row.load_p90),
            "waiting_hours": pair(row.waiting_mean, row.waiting_p90),
            "stop_open_hours": pair(row.stop_mean, row.stop_p90),
            "held_hours": pair(row.held_mean, row.held_p90),
            "gap_hours": pair(row.gap_mean, row.gap_p90),
            "late_days_behind": pair(row.behind_mean, row.behind_p90),
        })
    });
    Ok(json!({
        "recorded": recorded, "trials": trials,
        "work_centers": centers.collect::<Vec<_>>(), "weeks": weeks.collect::<Vec<_>>()
    }))
}
