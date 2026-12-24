//! Hourly rates of work centers and the standard cost calculation.
use axum::{Json, extract::State, http::StatusCode};
use chrono::{NaiveDate, SecondsFormat};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    actions::{action, decimal_string},
    error::{Error, JsonBody},
    import::single::COST_RANGE,
};

type Response = Result<Json<Value>, Error>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Run {
    date: Option<NaiveDate>,
}

pub(crate) async fn run(State(pool): State<PgPool>, JsonBody(input): JsonBody<Run>) -> Response {
    let result =
        action(async move { wamn_mrp::calculate_standard_costs(&pool, input.date).await }).await?;
    Ok(Json(json!({
        "date": result.cost_date,
        "items": result.items,
        "calculated_at": result.calculated_at.to_rfc3339_opts(SecondsFormat::Micros, true),
    })))
}

// A Value has no default. A forgotten key fails instead of changing every site.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rates {
    site_location_id: Value,
    labor_rate: Value,
    overhead_rate: Value,
}

fn rate(field: &str, value: &Value) -> Result<Option<Decimal>, Error> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .and_then(decimal_string)
        .filter(|n| (Decimal::ZERO..Decimal::from(1_000_000_000_000_i64)).contains(n))
        .map(Some)
        .ok_or_else(|| {
            Error::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("{field} is a decimal string or null. It {COST_RANGE}"),
            )
        })
}

/// Sets both rates of all work centers at one site, or at every site.
pub(crate) async fn rates(
    State(pool): State<PgPool>,
    JsonBody(input): JsonBody<Rates>,
) -> Response {
    let labor = rate("labor_rate", &input.labor_rate)?;
    let overhead = rate("overhead_rate", &input.overhead_rate)?;
    let site = match &input.site_location_id {
        Value::Null => None,
        id => {
            let id = id.as_str().and_then(|id| Uuid::parse_str(id).ok());
            Some(id.ok_or_else(|| {
                Error::new(
                    StatusCode::BAD_REQUEST,
                    "site_location_id must be a UUID or null.",
                )
            })?)
        }
    };
    let mut tx = pool.begin().await?;
    if let Some(site) = site {
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT FROM location WHERE id=$1 AND site)")
                .bind(site)
                .fetch_one(&mut *tx)
                .await?;
        if !known {
            return Err(Error::new(StatusCode::NOT_FOUND, "Unknown site."));
        }
    }
    let changed = sqlx::query(
        "WITH locked AS MATERIALIZED (
             SELECT id FROM work_center WHERE $1::uuid IS NULL OR site_location_id=$1
             ORDER BY id FOR NO KEY UPDATE)
         UPDATE work_center w SET labor_rate=$2, overhead_rate=$3 FROM locked WHERE w.id=locked.id",
    )
    .bind(site)
    .bind(labor)
    .bind(overhead)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    let text = |rate: Option<Decimal>| rate.map(|n| n.normalize().to_string());
    Ok(Json(json!({
        "site_location_id": site.map(|id| id.to_string()),
        "labor_rate": text(labor),
        "overhead_rate": text(overhead),
        "work_centers": changed,
    })))
}
