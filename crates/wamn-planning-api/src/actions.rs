pub(crate) mod bulk;

use axum::{
    Json,
    extract::{Path, State, rejection::PathRejection},
    http::StatusCode,
};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use rust_decimal::Decimal;
use sched_core::{CapacityMode, Direction, MaterialConstraintMode, PriorityPolicy};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
pub(crate) use wamn_import::decimal_string;

use crate::error::{Error, JsonBody};

type Response = Result<Json<Value>, Error>;

// Dropping the HTTP handler detaches the task. An admitted run can still finish.
pub(crate) async fn action<T, E>(
    work: impl Future<Output = Result<T, E>> + Send + 'static,
) -> Result<T, Error>
where
    T: Send + 'static,
    E: Send + Into<Error> + 'static,
{
    tokio::spawn(work)
        .await
        .map_err(Error::from_source)?
        .map_err(Into::into)
}

// Both libraries and their nested errors append backtraces after the first line.
fn message(error: &dyn std::error::Error) -> String {
    error
        .to_string()
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(StatusCode::UNPROCESSABLE_ENTITY, message)
}

// Only a request that made a run meets this error. Somebody deleted the row of the run.
fn run_deleted() -> Error {
    Error::new(
        StatusCode::CONFLICT,
        "The run was stopped, because its data was deleted.",
    )
}

impl From<wamn_mrp::Error> for Error {
    fn from(error: wamn_mrp::Error) -> Self {
        if error.is_invalid_cost_data() {
            Error::costs(error.cost_faults().to_vec())
        } else if error.is_unknown_order() {
            Error::new(StatusCode::NOT_FOUND, message(&error))
        } else if error.is_unknown_run() {
            run_deleted()
        } else if error.is_run_in_progress()
            || error.is_stale_planned_order()
            || error.is_missing_run_component()
            || error.is_cancelled_firm_planned_order()
            || error.is_fractional_plan()
        {
            Error::new(StatusCode::CONFLICT, message(&error))
        } else if error.is_internal_invariant() {
            Error::from_source(error)
        } else if error.is_invalid_horizon()
            || error.is_invalid_run_scope()
            || error.is_invalid_timezone()
            || error.is_unknown_id()
            || error.is_invalid_quantity()
            || error.is_fraction()
            || error.is_wrong_uom()
            || error.is_missing_calendar()
            || error.is_zero_capacity()
            || error.is_invalid_duration()
            || error.is_inactive_bom_site()
            || error.is_missing_bom_operation()
            || error.is_receipt_schedule_error()
            || error.is_planning_error()
        {
            invalid(message(&error))
        } else {
            Error::from_source(error)
        }
    }
}

impl From<wamn_sched::Error> for Error {
    fn from(error: wamn_sched::Error) -> Self {
        if error.is_unknown_mrp_run() {
            Error::new(StatusCode::NOT_FOUND, message(&error))
        } else if error.is_unknown_run() {
            run_deleted()
        } else if error.is_run_in_progress() || error.is_unusable_mrp_run() {
            Error::new(StatusCode::CONFLICT, message(&error))
        } else if error.is_invalid_horizon()
            || error.is_invalid_run_mode()
            || error.is_invalid_material_scope()
            || error.is_invalid_max_days_early()
            || error.is_invalid_timezone()
            || error.is_unknown_value()
            || error.is_invalid_quantity()
            || error.is_wrong_uom()
            || error.is_missing_calendar()
            || error.is_invalid_duration()
            || error.is_missing_bom_operation()
            || error.is_missing_resource()
            || error.is_invalid_transfer()
            || error.is_invalid_requirements()
            || error.is_invalid_scheduling_input()
        {
            invalid(message(&error))
        } else {
            Error::from_source(error)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Capacity {
    plan_capacity: bool,
    capacity_limit_pct: Value,
    capacity_buffer_days: Option<i32>,
    #[serde(default, deserialize_with = "present")]
    firm_window_days: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    open_order_tolerance_days: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    sales_date: Option<Value>,
    capacity_period_days: Option<i32>,
    combine_start: Option<String>,
    supply_links: Option<sched_core::shared::SupplyLinks>,
    // Preserve explicit null so callers can clear a previously configured limit.
    #[serde(default, deserialize_with = "present")]
    max_plan_rows: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    combine_days: Option<Value>,
}

fn present<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(de).map(Some)
}

// The database stores a 32-bit integer.
fn setting_days(name: &str, value: &Value, other: &str) -> Result<i32, Error> {
    value
        .as_i64()
        .and_then(|days| i32::try_from(days).ok())
        .filter(|&days| days >= 0)
        .ok_or_else(|| {
            invalid(format!(
                "{name} must be an integer between 0 and {} or {other}.",
                i32::MAX
            ))
        })
}

pub(crate) async fn capacity(
    State(pool): State<PgPool>,
    JsonBody(input): JsonBody<Capacity>,
) -> Response {
    let bad_limit = || invalid("capacity_limit_pct must be a decimal between 1 and 100.");
    let limit = match &input.capacity_limit_pct {
        Value::String(s) => decimal_string(s),
        Value::Number(n) => {
            let text = n.as_str();
            if let Some((base, _)) = text.split_once(['e', 'E']) {
                Decimal::from_str_exact(base).and_then(|_| Decimal::from_scientific(text))
            } else {
                Decimal::from_str_exact(text)
            }
            .ok()
        }
        _ => return Err(Error::bad_request()),
    }
    .ok_or_else(bad_limit)?;
    if !(Decimal::ONE..=Decimal::ONE_HUNDRED).contains(&limit) {
        return Err(bad_limit());
    }
    if input.capacity_buffer_days.is_some_and(|days| days < 0) {
        return Err(invalid("capacity_buffer_days must be nonnegative."));
    }
    let rows = match &input.max_plan_rows {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_i64()
                .filter(|&n| n >= 1)
                .ok_or_else(|| invalid("max_plan_rows must be a positive integer or null."))?,
        ),
    };
    let combined = match &input.combine_days {
        None | Some(Value::Null) => None,
        Some(value) => Some(setting_days("combine_days", value, "null")?),
    };
    let window = match &input.firm_window_days {
        None | Some(Value::Null) => None,
        Some(v) => Some(setting_days("firm_window_days", v, "null")?),
    };
    let tolerance = match &input.open_order_tolerance_days {
        None | Some(Value::Null) => None,
        Some(v) => Some(setting_days("open_order_tolerance_days", v, "null")?),
    };
    if !matches!(input.capacity_period_days, None | Some(1 | 7)) {
        return Err(invalid("capacity_period_days must be 1 or 7."));
    }
    if !matches!(
        input.combine_start.as_deref(),
        None | Some("first_need" | "fixed")
    ) {
        return Err(invalid("combine_start must be first_need or fixed."));
    }
    let sales_date = match &input.sales_date {
        None => None,
        Some(value) => match value.as_str() {
            Some(date @ ("promised" | "requested")) => Some(date),
            _ => return Err(invalid("sales_date must be promised or requested.")),
        },
    };
    type SavedCapacity = (
        Decimal,
        i32,
        Option<i64>,
        Option<i32>,
        Option<i32>,
        Option<i32>,
        i32,
        String,
        String,
        String,
    );
    let (saved, days, max_plan_rows, combined, window, tolerance, period, start, links, sales_date): SavedCapacity =
        sqlx::query_as(
            "UPDATE system_setting SET plan_capacity=$1, capacity_limit_pct=$2,
             capacity_buffer_days=coalesce($3,capacity_buffer_days),
             max_plan_rows=CASE WHEN $4 THEN $5 ELSE max_plan_rows END,
             combine_days=CASE WHEN $6 THEN $7 ELSE combine_days END,
             firm_window_days=CASE WHEN $8 THEN $9 ELSE firm_window_days END,
             open_order_tolerance_days=CASE WHEN $14 THEN $10 ELSE open_order_tolerance_days END,
             capacity_period_days=coalesce($11,capacity_period_days),
             combine_start=coalesce($12,combine_start), supply_links=coalesce($13,supply_links),
             sales_date=coalesce($15,sales_date)
         WHERE singleton_key
         RETURNING capacity_limit_pct, capacity_buffer_days, max_plan_rows, combine_days,
                   firm_window_days, open_order_tolerance_days, capacity_period_days, combine_start, supply_links, sales_date",
        )
        .bind(input.plan_capacity)
        .bind(limit)
        .bind(input.capacity_buffer_days)
        .bind(input.max_plan_rows.is_some())
        .bind(rows)
        .bind(input.combine_days.is_some())
        .bind(combined)
        .bind(input.firm_window_days.is_some())
        .bind(window)
        .bind(tolerance)
        .bind(input.capacity_period_days)
        .bind(input.combine_start)
        .bind(input.supply_links.map(|v| v.code()))
        .bind(input.open_order_tolerance_days.is_some())
        .bind(sales_date)
        .fetch_one(&pool)
        .await?;
    Ok(Json(json!({
        "plan_capacity": input.plan_capacity,
        "capacity_limit_pct": saved.normalize().to_string(),
        "capacity_buffer_days": days,
        "max_plan_rows": max_plan_rows,
        "combine_days": combined,
        "firm_window_days":window,"open_order_tolerance_days":tolerance,
        "capacity_period_days":period,"combine_start":start,
        "supply_links": links, "sales_date": sales_date,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HoldingCost {
    holding_cost_pct: String,
}

/// Sets the default of the holding cost for new simulations.
pub(crate) async fn holding_cost(
    State(pool): State<PgPool>,
    JsonBody(input): JsonBody<HoldingCost>,
) -> Response {
    let limits = Decimal::ZERO..=Decimal::ONE_THOUSAND;
    let pct = decimal_string(&input.holding_cost_pct).map(|pct| pct.normalize());
    let pct = pct.filter(|pct| limits.contains(pct) && pct.scale() <= 6);
    let pct = pct.ok_or_else(|| {
        invalid("holding_cost_pct must be a decimal string from 0 to 1000 with at most 6 decimal places.")
    })?;
    sqlx::query("UPDATE system_setting SET holding_cost_pct = $1 WHERE singleton_key")
        .bind(pct)
        .execute(&pool)
        .await?;
    Ok(Json(json!({"holding_cost_pct": pct.to_string()})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Mrp {
    snapshot_at: Option<DateTime<Utc>>,
    horizon_days: Option<i64>,
    forecast_scenario: Option<String>,
    plan_capacity: Option<bool>,
    combine_days: Option<Value>,
    #[serde(default)]
    simulation: bool,
}

pub(crate) async fn mrp(State(pool): State<PgPool>, JsonBody(input): JsonBody<Mrp>) -> Response {
    let mut extract = wamn_mrp::ExtractOptions::new(input.snapshot_at.unwrap_or_else(Utc::now));
    extract.plan_capacity = input.plan_capacity;
    if let Some(value) = &input.combine_days {
        extract.combine_days = Some(if value == "item" {
            wamn_mrp::CombineDays::Item
        } else {
            wamn_mrp::CombineDays::Days(
                setting_days("combine_days", value, "\"item\"")?.unsigned_abs(),
            )
        });
    }
    if let Some(days) = input.horizon_days {
        extract.display_horizon_days =
            u32::try_from(days).map_err(|_| invalid("Planning horizon is out of range."))?;
    }
    if let Some(scenario) = input.forecast_scenario {
        extract.forecast_scenario = scenario;
    }
    let options = wamn_mrp::RunOptions {
        extract,
        run_type: if input.simulation {
            wamn_mrp::RunType::Simulation
        } else {
            wamn_mrp::RunType::Authoritative
        },
        snapshot_uri: None,
    };
    let run = action(async move { wamn_mrp::run(&pool, &options).await }).await?;
    let counts = run.counts;
    // Null in a request means the system setting, so a client could not send it back safely.
    let combined = run
        .combine_days
        .map_or_else(|| json!("item"), |days| json!(days));
    Ok(Json(json!({
        "run_id": run.run_id.to_string(), "status": run.status,
        "plan_capacity": run.plan_capacity, "capacity_limit_pct":run.capacity_limit_pct,
        "capacity_buffer_days":run.capacity_buffer_days, "combine_days": combined,
        "admission_seq": run.admission_seq, "warnings": run.warnings,
        "counts": {
            "planned_order_loads": counts.planned_order_loads, "capacity_loads": counts.capacity_loads,
            "planned_orders": counts.planned_orders, "supplies": counts.supplies,
            "requirements": counts.requirements, "peggings": counts.peggings, "actions": counts.actions
        }
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Empty {}

fn order_id(path: Result<Path<String>, PathRejection>) -> Result<Uuid, Error> {
    let invalid_id = || Error::new(StatusCode::BAD_REQUEST, "Invalid order id.");
    let Path(id) = path.map_err(|_| invalid_id())?;
    Uuid::parse_str(&id).map_err(|_| invalid_id())
}

pub(crate) async fn firm(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    _: JsonBody<Empty>,
) -> Response {
    let id = order_id(path)?;
    let order = action(async move { wamn_mrp::firm_planned_order(&pool, id).await }).await?;
    let text = |id: Uuid| id.to_string();
    Ok(Json(json!({
        "id": order.id.to_string(),
        "origin_run_id": order.origin_run_id.to_string(),
        "origin_snapshot_at": order.origin_snapshot_at.map(|at| at.to_rfc3339_opts(SecondsFormat::Micros, true)),
        "origin_planned_order_id": order.origin_planned_order_id.to_string(),
        "item_id": order.item_id.to_string(),
        "site_location_id": order.site_location_id.to_string(),
        "demand_pool_id": order.demand_pool_id.to_string(),
        "item_source_id": order.item_source_id.to_string(),
        "order_type": order.order_type,
        "intercompany": order.intercompany,
        "vendor_id": order.vendor_id.map(text),
        "src_site_location_id": order.src_site_location_id.map(text),
        "bom_id": order.bom_id.map(text),
        "bom_revision_id": order.bom_revision_id.map(text),
        "quantity": order.quantity.normalize().to_string(),
        "start_qty": order.start_qty.normalize().to_string(),
        "release_date": order.release_date,
        "receipt_date": order.receipt_date,
        "available_date": order.available_date,
        "mrp_start_date": order.mrp_start_date,
        "mrp_due_date": order.mrp_due_date,
        "status": order.status,
        "converted_purchase_order_id": order.converted_purchase_order_id.map(text),
        "converted_work_order_id": order.converted_work_order_id.map(text),
        "converted_transfer_order_id": order.converted_transfer_order_id.map(text),
        "created": order.created
    })))
}

pub(crate) async fn convert(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    _: JsonBody<Empty>,
) -> Response {
    let id = order_id(path)?;
    let order =
        action(async move { wamn_mrp::convert_firm_planned_order(&pool, id).await }).await?;
    Ok(Json(conversion(&order)))
}

fn conversion(order: &wamn_mrp::ConvertedOrder) -> Value {
    let change = order.availability_change.map(|change| {
        json!({
            "frozen_date": change.frozen_date, "operational_date": change.operational_date
        })
    });
    let assignments: Vec<_> = order
        .fallback_assignments
        .iter()
        .map(|row| {
            json!({
                "firm_planned_order_line_id": row.firm_planned_order_line_id.to_string(),
                "line_number": row.line_number, "operation_number": row.operation_number
            })
        })
        .collect();
    json!({
        "order_type": order.order_type, "order_id": order.order_id.to_string(),
        "created": order.created, "availability_change": change, "fallback_assignments": assignments
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scheduling {
    mrp_run_id: Option<String>,
    snapshot_at: Option<DateTime<Utc>>,
    horizon_days: Option<i64>,
    capacity_mode: Option<String>,
    direction: Option<String>,
    material_mode: Option<String>,
    material_scope: Option<Value>,
    supply_links: Option<sched_core::shared::SupplyLinks>,
    max_days_early: Option<Value>,
    priority_policy: Option<String>,
    lookahead_s: Option<i64>,
    #[serde(default)]
    fail_fast: bool,
    #[serde(default)]
    simulation: bool,
}

impl Scheduling {
    fn priority(&self) -> Result<PriorityPolicy, Error> {
        let policy = self.priority_policy.as_deref().unwrap_or("due_date");
        if policy == "setup_aware_due_date" {
            let seconds = self
                .lookahead_s
                .ok_or_else(|| invalid("Set lookahead_s for setup_aware_due_date."))?;
            let lookahead_s = u64::try_from(seconds)
                .ok()
                .filter(|&value| i32::try_from(value).is_ok())
                .ok_or_else(|| invalid("lookahead_s must be between 0 and 2147483647."))?;
            return Ok(PriorityPolicy::SetupAwareDueDate { lookahead_s });
        }
        if self.lookahead_s.is_some() {
            return Err(invalid("lookahead_s requires setup_aware_due_date."));
        }
        match policy {
            "due_date" => Ok(PriorityPolicy::DueDate),
            "priority_due_date" => Err(invalid(
                "priority_due_date is only available in stored schedules. Choose another priority_policy.",
            )),
            "critical_ratio" => Ok(PriorityPolicy::CriticalRatio),
            "latest_start" => Ok(PriorityPolicy::LatestStart),
            _ => Err(invalid("Unknown priority_policy.")),
        }
    }

    async fn options(&self, pool: &PgPool) -> Result<wamn_sched::RunOptions, Error> {
        let snapshot_at = self.snapshot_at.unwrap_or_else(Utc::now);
        let horizon_end_at = TimeDelta::try_days(self.horizon_days.unwrap_or(180))
            .and_then(|duration| snapshot_at.checked_add_signed(duration))
            .ok_or_else(|| invalid("Scheduling horizon is out of range."))?;
        let capacity_mode = match self.capacity_mode.as_deref().unwrap_or("finite") {
            "finite" => CapacityMode::Finite,
            "infinite" => CapacityMode::Infinite,
            _ => return Err(invalid("Unknown capacity_mode.")),
        };
        let direction = match self.direction.as_deref().unwrap_or("forward") {
            "forward" => Direction::Forward,
            "backward" => Direction::Backward,
            _ => return Err(invalid("Unknown direction.")),
        };
        let material_mode = match self.material_mode.as_deref().unwrap_or("on") {
            "on" => MaterialConstraintMode::On,
            "off" => MaterialConstraintMode::Off,
            _ => return Err(invalid("Unknown material_mode.")),
        };
        let material_scope = match &self.material_scope {
            None => wamn_sched::MaterialScope::default(),
            Some(value) => match value.as_str() {
                Some("operation") => wamn_sched::MaterialScope::Operation,
                Some("order") => wamn_sched::MaterialScope::Order,
                _ => return Err(invalid("material_scope must be operation or order.")),
            },
        };
        wamn_sched::extract::validate_material_scope(material_scope, material_mode)?;
        let max_days_early = match &self.max_days_early {
            None => 0,
            Some(value) => value
                .as_i64()
                .and_then(|days| i32::try_from(days).ok())
                .ok_or_else(|| {
                    invalid("max_days_early must be an integer between -1 and 2147483647.")
                })?,
        };
        wamn_sched::extract::validate_max_days_early(max_days_early, material_mode)?;
        let priority_policy = self.priority()?;
        let id = match &self.mrp_run_id {
            Some(id) => Uuid::parse_str(id).map_err(|_| Error::bad_request())?,
            None => sqlx::query_scalar::<_, Option<Uuid>>(
                "SELECT authoritative_run_id FROM mrp_planning_control WHERE singleton_key",
            )
            .fetch_one(pool)
            .await?
            .ok_or_else(|| Error::new(StatusCode::CONFLICT, "No MRP run is published."))?,
        };
        Ok(wamn_sched::RunOptions {
            run_type: if self.simulation {
                wamn_sched::RunType::Simulation
            } else {
                wamn_sched::RunType::Authoritative
            },
            extract: wamn_sched::ExtractOptions {
                snapshot_at,
                horizon_end_at,
                capacity_mode,
                direction,
                material_mode,
                material_scope,
                supply_links: self.supply_links,
                max_days_early,
                priority_policy,
                fail_fast: self.fail_fast,
                mrp_run_id: Some(id),
            },
        })
    }
}

pub(crate) async fn scheduling(
    State(pool): State<PgPool>,
    JsonBody(input): JsonBody<Scheduling>,
) -> Response {
    let run = action(async move {
        let options = input.options(&pool).await?;
        wamn_sched::run(&pool, &options).await.map_err(Error::from)
    })
    .await?;
    let status = match run.status {
        wamn_sched::RunStatus::Published => "published",
        wamn_sched::RunStatus::Completed => "completed",
    };
    let counts = run.counts;
    Ok(Json(json!({
        "run_id": run.run_id.to_string(), "status": status,
        "admission_seq": run.admission_seq, "warnings": run.warnings,
        "counts": {
            "operations": counts.operations, "bookings": counts.bookings, "load_rows": counts.load_rows,
            "exceptions": counts.exceptions, "orders": counts.orders,"firmed_orders":run.firmed_orders,
            "transfers": counts.transfers, "late_transfers": counts.late_transfers
        }
    })))
}
