//! Complete catalog rows addressed by UUID. Share the import lock, value checks and MERGE.
use std::{collections::BTreeMap, error::Error as _};

use axum::{
    Json,
    extract::{Path, State, rejection::PathRejection},
    http::StatusCode,
};
use chrono::{Datelike, NaiveDate};
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use uuid::Uuid;
use wamn_mrp::{extract::Catalog, whole_units};

use super::{Batch, Row, catalog, catalog::Table, lock, resolve, row_id, write};
use crate::{
    error::{Error, JsonBody},
    read,
};

const POLICY: &str = "item_planning_policy";
const SOURCE: &str = "item_source";
type Response = Result<Json<Value>, Error>;
pub(super) type KeyPath = Result<Path<BTreeMap<String, String>>, PathRejection>;

fn invalid(reason: impl Into<String>) -> Error {
    Error::new(StatusCode::UNPROCESSABLE_ENTITY, reason)
}

pub(super) fn unknown(name: &str) -> Error {
    Error::new(StatusCode::NOT_FOUND, format!("Unknown {name}."))
}

/// Reads the key columns of one record from its path.
pub(super) fn path_key(path: KeyPath) -> Result<Row, Error> {
    let bad = |reason: String| Error::new(StatusCode::BAD_REQUEST, reason);
    let Path(fields) = path.map_err(|_| bad("Invalid path.".into()))?;
    let mut key = Row::new();
    for (field, text) in fields {
        let value = if field == "exception_date" {
            // PostgreSQL has no year 0. Another form could name a different date.
            text.parse::<NaiveDate>()
                .ok()
                .filter(|date| date.year() > 0 && date.to_string() == text)
                .map(|_| text)
                .ok_or_else(|| bad(format!("{field} must be a date (YYYY-MM-DD).")))?
        } else {
            Uuid::parse_str(&text)
                .map_err(|_| bad(format!("{field} must be a UUID.")))?
                .to_string()
        };
        key.insert(field, value.into());
    }
    Ok(key)
}

pub(crate) async fn policy(
    State(pool): State<PgPool>,
    path: KeyPath,
    JsonBody(row): JsonBody<Row>,
) -> Response {
    edit(&pool, POLICY, path_key(path)?, Some(row)).await
}

pub(crate) async fn delete_policy(State(pool): State<PgPool>, path: KeyPath) -> Response {
    edit(&pool, POLICY, path_key(path)?, None).await
}

pub(crate) async fn create_source(
    State(pool): State<PgPool>,
    JsonBody(row): JsonBody<Row>,
) -> Response {
    if row.contains_key("id") {
        return Err(invalid("The server assigns id."));
    }
    edit(&pool, SOURCE, Row::new(), Some(row)).await
}

pub(crate) async fn source(
    State(pool): State<PgPool>,
    path: KeyPath,
    JsonBody(row): JsonBody<Row>,
) -> Response {
    edit(&pool, SOURCE, path_key(path)?, Some(row)).await
}

pub(crate) async fn delete_source(State(pool): State<PgPool>, path: KeyPath) -> Response {
    edit(&pool, SOURCE, path_key(path)?, None).await
}

async fn edit(pool: &PgPool, name: &str, mut key: Row, input: Option<Row>) -> Response {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    let deleting = input.is_none();
    let deleting_policy = deleting && name == POLICY;
    let before = Catalog::before_edit(&mut tx).await?;
    if let Some(mut row) = input {
        if name == SOURCE {
            if let Some(id) = key.get("id") {
                // The item and destination identify the source on historical orders.
                let (item, site): (Uuid, Uuid) = sqlx::query_as(
                    "SELECT item_id,site_location_id FROM item_source WHERE id=$1::uuid FOR UPDATE",
                )
                .bind(id.as_str())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| unknown(SOURCE))?;
                key.insert("item_id".into(), item.to_string().into());
                key.insert("site_location_id".into(), site.to_string().into());
            } else {
                key.insert("id".into(), Uuid::now_v7().to_string().into());
            }
        }
        for (field, value) in &key {
            row.entry(field).or_insert_with(|| value.clone());
        }
        save(&mut tx, name, &key, row).await?;
        check_fractions(&mut tx, name, &key).await?;
    }

    let fields = read::returning(&mut tx, name).await?;
    let filter = if name == SOURCE {
        "t.id=($1::jsonb->>'id')::uuid"
    } else {
        "t.item_id=($1::jsonb->>'item_id')::uuid AND t.site_location_id=($1::jsonb->>'site_location_id')::uuid"
    };
    let query = if deleting {
        format!("DELETE FROM {name} t WHERE {filter} RETURNING {fields}")
    } else {
        format!("SELECT {fields} FROM {name} t WHERE {filter}")
    };
    let sql = format!("WITH saved AS ({query}) SELECT row_to_json(saved)::text FROM saved");
    let text: String = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(serde_json::to_string(&key).map_err(Error::from_source)?)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| {
            if deleting
                && error
                    .as_database_error()
                    .is_some_and(|e| e.is_foreign_key_violation())
            {
                source_conflict()
            } else {
                error.into()
            }
        })?
        .ok_or_else(|| unknown(name))?;
    let saved: Value = serde_json::from_str(&text).map_err(Error::from_source)?;
    let id = |field: &str| {
        Uuid::parse_str(saved[field].as_str().unwrap_or_default()).map_err(Error::from_source)
    };
    let (item, site) = (id("item_id")?, id("site_location_id")?);
    if deleting_policy
        && let Some(reason) = sqlx::query_scalar::<_, String>(include_str!("policy_use.sql"))
            .bind(item)
            .bind(site)
            .fetch_optional(&mut *tx)
            .await?
    {
        return Err(Error::new(
            StatusCode::CONFLICT,
            format!("Cannot delete this policy because {reason} still requires it."),
        ));
    }
    before
        .validate_edit(&mut tx, (!deleting_policy).then_some((item, site)))
        .await
        .map_err(|error| validation_error(name, deleting, error))?;
    tx.commit().await?;
    Ok(Json(saved))
}

async fn check_fractions(db: &mut PgConnection, name: &str, key: &Row) -> Result<(), Error> {
    let id = row_id(name, key);
    let found = whole_units::fractions(db, Some(&[name])).await?;
    let own = |f: &whole_units::Fraction| {
        f.table == name && f.links.first().map(|l| &l.id) == id.as_ref()
    };
    match found.into_iter().find(own) {
        Some(f) => Err(invalid(format!(
            "{}: {} is not whole, but item {} has whole units.",
            f.column, f.quantity, f.item
        ))),
        None => Ok(()),
    }
}

async fn save(db: &mut PgConnection, name: &str, key: &Row, row: Row) -> Result<(), Error> {
    let tables = catalog::load_tables(db, &[name]).await?;
    let table = &tables[name];
    for field in table.columns.keys() {
        if !row.contains_key(field) {
            return Err(invalid(format!(
                "{field} is required. Use null for an empty optional value."
            )));
        }
    }
    let mut batch = Batch {
        rows: vec![row],
        ..Batch::default()
    };
    let mut errors = Vec::new();
    resolve::prepare(db, name, table, &mut batch, &mut errors, true).await?;
    if let Some(error) = errors.first() {
        return Err(invalid(format!("{}: {}", error.field, error.message)));
    }
    let row = &batch.rows[0];
    for (field, value) in key {
        if row[field] != *value {
            return Err(invalid(format!("{field} must match the existing key.")));
        }
    }
    if name == SOURCE {
        // Do not make the import business key ambiguous, even for inactive sources.
        if import_key_taken(db, name, table, row).await? {
            return Err(invalid(format!(
                "Another source has the same import key ({}).",
                table.keys[0].columns.join(", ")
            )));
        }
    }
    if let Err(error) = write::save(db, name, table, row).await {
        return Err(write_error(db, name, row, error).await?);
    }
    Ok(())
}

/// Returns whether another row already has the first import key of this row.
pub(super) async fn import_key_taken(
    db: &mut PgConnection,
    name: &str,
    table: &Table,
    row: &Row,
) -> Result<bool, Error> {
    let matches = table.keys[0]
        .columns
        .iter()
        .map(|field| format!("t.{field} IS NOT DISTINCT FROM s.{field}"))
        .collect::<Vec<_>>()
        .join(" AND ");
    let sql = format!(
        "SELECT EXISTS (SELECT FROM {name} t, jsonb_populate_record(NULL::{name},$1::jsonb) s WHERE t.id<>s.id AND {matches})"
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(serde_json::to_string(row).map_err(Error::from_source)?)
        .fetch_one(db)
        .await?)
}

fn source_conflict() -> Error {
    Error::new(
        StatusCode::CONFLICT,
        "The item_source is still required. Provide replacement coverage if needed and set active=false.",
    )
}

fn validation_error(name: &str, deleting: bool, error: wamn_mrp::Error) -> Error {
    let plan = error
        .source()
        .and_then(|e| e.downcast_ref::<mrp_core::PlanError>());
    if error.is_database() || error.is_internal_invariant() {
        return error.into();
    }
    let reason = error.to_string();
    let reason = reason.lines().next().unwrap_or_default();
    if deleting && name == POLICY {
        return Error::new(
            StatusCode::CONFLICT,
            format!("Deleting this policy changes the planning horizon: {reason}"),
        );
    }
    if deleting && plan.is_some_and(|p| p.is_missing_policy() || p.is_missing_route()) {
        return source_conflict();
    }
    let fields = if plan.is_some_and(mrp_core::PlanError::is_phantom_yield) {
        if name == POLICY {
            "phantom"
        } else {
            "operation_yield_pct"
        }
    } else if plan.is_some_and(mrp_core::PlanError::is_missing_calendar) {
        "site_location_id, src_site_location_id"
    } else if error.is_invalid_result()
        || plan.is_some_and(mrp_core::PlanError::is_lot_limit_exceeded)
    {
        "fixed_order_qty, max_stock_qty, reorder_point_qty, min_order_qty, max_order_qty, order_multiple, operation_yield_pct"
    } else if plan.is_some_and(mrp_core::PlanError::is_infeasible_lot) {
        "fixed_order_qty, min_order_qty, max_order_qty, order_multiple, operation_yield_pct"
    } else if name == POLICY {
        "planning_method, phantom, requires_engineering_def, gr_processing_days, planning_time_fence_days, lot_sizing_rule, combine_days, period_order_days"
    } else {
        "source_type, active, effective_at, expiration_at, lead_time_days, src_site_location_id, bom_id, bom_revision_id"
    };
    invalid(format!("{fields}: {reason}"))
}

async fn write_error(
    db: &mut PgConnection,
    name: &str,
    row: &Row,
    error: sqlx::Error,
) -> Result<Error, sqlx::Error> {
    let Some(info) = error.as_database_error() else {
        return Ok(error.into());
    };
    let Some(check) = info.constraint() else {
        return Ok(error.into());
    };
    if let Some(reason) = write::yield_reason(check) {
        let field = if check.contains("component_yield") {
            "component_yield_pct"
        } else {
            "operation_yield_pct"
        };
        return Ok(invalid(format!("{field}: {reason}.")));
    }
    if let Some((fields, reason)) = write::vendor_reason(check) {
        return Ok(invalid(format!("{fields}: {reason}")));
    }
    let fields = write::constraint_columns(db, name, check).await?.join(", ");
    if info.is_foreign_key_violation() {
        return Ok(
            if name == POLICY
                && fields == "site_location_id"
                && sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT FROM location WHERE id=$1::uuid)",
                )
                .bind(row["site_location_id"].as_str())
                .fetch_one(db)
                .await?
            {
                invalid("site_location_id must identify a site.")
            } else if name == POLICY {
                unknown(&fields)
            } else {
                invalid(format!(
                    "{fields} does not reference an existing record or site."
                ))
            },
        );
    }
    if !info.is_check_violation() {
        return Ok(error.into());
    }
    // PostgreSQL decides which check failed. Describe it without exposing SQL.
    let reason = match fields.as_str() {
        "planning_method" => "use none, mrp or rop",
        "lot_sizing_rule" => "use l4l, foq, poq or min_max",
        "safety_stock_policy" => "use soft or hard",
        "source_type" => "use buy, make or transfer",
        "priority" | "order_multiple" | "fixed_order_qty" | "period_order_days" => {
            "must be positive"
        }
        "lot_sizing_rule, fixed_order_qty" => "foq requires a fixed quantity",
        "lot_sizing_rule, period_order_days" => "poq requires a period length",
        "lot_sizing_rule, max_stock_qty" => "min_max requires a maximum stock quantity",
        "planning_method, lot_sizing_rule" => "mrp requires l4l, foq or poq",
        "planning_method, lot_sizing_rule, reorder_point_qty" => {
            "rop requires a reorder point and either foq or min_max"
        }
        "planning_method, pool_isolated" => "rop cannot isolate pools",
        "reorder_point_qty, max_stock_qty" => "maximum stock must exceed the reorder point",
        "standard_lot_qty" => "must be positive",
        "source_type, standard_lot_qty" => "only a make source can have a normal lot size",
        "min_order_qty, max_order_qty" => "the maximum must be positive and at least the minimum",
        "effective_at, expiration_at" => "expiration cannot precede the effective date",
        _ if fields.contains("source_type") => {
            "use only vendor_id for buy, bom_id with optional bom_revision_id for make, or a different src_site_location_id for transfer"
        }
        _ => "must be nonnegative",
    };
    Ok(invalid(format!("{fields}: {reason}.")))
}
