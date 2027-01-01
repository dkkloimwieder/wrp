//! Edit one catalog record. Refuse an edit that adds a planning error.
//!
//! Share the import lock, value checks and MERGE. The planning rules belong
//! to the MRP and scheduling libraries. This module only compares their
//! errors before and after the edit.

use std::collections::HashSet;

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{post, put},
};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::{AssertSqlSafe, Connection, PgConnection, PgPool};
use uuid::Uuid;
use wamn_mrp::whole_units;

use super::{
    Batch, Row, RowError, catalog,
    catalog::Table,
    edit::{KeyPath, import_key_taken, path_key, unknown},
    lock,
    records::{COST_FIELDS, Insert, RECORDS, Record, UNIT_TYPE, VENDOR_PERFORMANCE},
    resolve, write,
};
use crate::{
    actions::decimal_string,
    error::{Error, JsonBody},
    read,
};

/// Range of a unit cost or an hourly rate.
pub(crate) const COST_RANGE: &str = "must be 0 or more and below 1000000000000.";

type Response = Result<Json<Value>, Error>;

const TIMEZONE: &str =
    "All sites share one planning time zone. Change it with PUT /api/setting/timezone.";

/// Adds the routes of every editable record.
pub(crate) fn routes() -> Router<PgPool> {
    let mut router = Router::new();
    for record in RECORDS {
        if record.insert == Insert::Post {
            let create = async move |State(pool): State<PgPool>, JsonBody(row): JsonBody<Row>| {
                change(&pool, record, None, Some(row)).await
            };
            router = router.route(&record.path(), post(create));
        }
        let update =
            async move |State(pool): State<PgPool>, path: KeyPath, JsonBody(row): JsonBody<Row>| {
                change(&pool, record, Some(path_key(path)?), Some(row)).await
            };
        let mut methods = put(update);
        if record.insert != Insert::Never {
            methods = methods.delete(async move |State(pool): State<PgPool>, path: KeyPath| {
                change(&pool, record, Some(path_key(path)?), None).await
            });
        }
        router = router.route(&record.key_path(), methods);
    }
    router
}

fn refuse(table: &str, field: &str, message: impl Into<String>) -> Error {
    Error::record(vec![RowError::new(table, 0, field, message)])
}

async fn change(pool: &PgPool, record: &Record, key: Option<Row>, input: Option<Row>) -> Response {
    let creating = key.is_none();
    let key = key
        .unwrap_or_else(|| Row::from_iter([("id".to_owned(), Uuid::now_v7().to_string().into())]));
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    let tables = catalog::load_tables(&mut tx, &[record.table]).await?;
    let table = &tables[record.table];
    let fields = read::returning(&mut tx, record.table).await?;
    // No edit changes a key column, so new references do not need to wait.
    let stored = select(&mut tx, record, &fields, &key, "FOR NO KEY UPDATE").await?;
    let row = match input {
        _ if stored.is_none() && !creating && record.insert != Insert::Put => {
            return Err(unknown(record.table));
        }
        None if stored.is_none() => return Err(unknown(record.table)),
        None => {
            check_references(&mut tx, record, &key).await?;
            None
        }
        Some(input) => {
            let row = merge(record, creating, &key, stored.as_ref(), input)?;
            Some(prepare(&mut tx, record, table, row).await?)
        }
    };

    let names = changed(record, stored.as_ref(), row.as_ref());
    // A deletion or a link gives the key here, which is no cost field. Only a simulation reads
    // the reliability of a vendor.
    let only_costs = record.table == VENDOR_PERFORMANCE
        || names.split(", ").all(|field| COST_FIELDS.contains(&field));

    // Most edits leave no error at all. Compare with the earlier state only
    // if errors remain, because each check reads the whole catalog.
    let now = Utc::now();
    let mut attempt = tx.begin().await?;
    apply(&mut attempt, record, table, &key, row.as_ref()).await?;
    if record.table == UNIT_TYPE {
        check_fractions(&mut attempt, &key).await?;
    }
    let after = if only_costs {
        Vec::new()
    } else {
        faults(&mut attempt, record, now).await?
    };
    if after.is_empty() {
        attempt.commit().await?;
    } else {
        attempt.rollback().await?;
        let before: HashSet<_> = faults(&mut tx, record, now)
            .await?
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        let mut added = after.into_iter().filter(|(key, _)| !before.contains(key));
        if let Some((_, reason)) = added.next() {
            let mut message = format!("This edit adds a planning error: {reason}.");
            match added.count() {
                0 => {}
                1 => message += " It also adds 1 other error.",
                n => message += &format!(" It also adds {n} other errors."),
            }
            return Err(refuse(record.table, &names, message));
        }
        apply(&mut tx, record, table, &key, row.as_ref()).await?;
    }
    let result = match row {
        Some(_) => select(&mut tx, record, &fields, &key, "").await?,
        None => stored,
    };
    let saved = result.ok_or_else(|| unknown(record.table))?;
    tx.commit().await?;
    Ok(Json(saved.into()))
}

// The row lock of the type makes this check wait for running postings and firming.
// They share the lock until they commit, so the check reads what they wrote.
async fn check_fractions(db: &mut PgConnection, key: &Row) -> Result<(), Error> {
    let id = key.get("id").and_then(Value::as_str);
    let found = whole_units::fractions(db, None).await?;
    let own: Vec<_> = found
        .iter()
        .filter(|f| f.counts)
        .filter(|f| {
            f.links
                .iter()
                .any(|l| l.table == UNIT_TYPE && Some(l.id.as_str()) == id)
        })
        .collect();
    if own.is_empty() {
        return Ok(());
    }
    Err(refuse(
        UNIT_TYPE,
        "whole_units",
        whole_units::describe(&own),
    ))
}

fn filter(record: &Record) -> String {
    record
        .key
        .iter()
        .map(|key| {
            let ty = if *key == "exception_date" {
                "date"
            } else {
                "uuid"
            };
            format!("t.{key}=($1::jsonb->>'{key}')::{ty}")
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn json(value: &impl serde::Serialize) -> Result<String, Error> {
    serde_json::to_string(value).map_err(Error::from_source)
}

async fn select(
    db: &mut PgConnection,
    record: &Record,
    fields: &str,
    key: &Row,
    locking: &str,
) -> Result<Option<Row>, Error> {
    let (table, filter) = (record.table, filter(record));
    let sql = format!(
        "WITH stored AS (SELECT {fields} FROM {table} t WHERE {filter} {locking})
         SELECT row_to_json(stored)::text FROM stored"
    );
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(json(key)?)
        .fetch_optional(db)
        .await?;
    text.map(|t| serde_json::from_str(&t).map_err(Error::from_source))
        .transpose()
}

fn same(left: &Value, right: &Value) -> bool {
    let id = |value: &Value| value.as_str().and_then(|s| Uuid::parse_str(s).ok());
    left == right || id(left).is_some_and(|l| Some(l) == id(right))
}

// Accept a complete stored row, but take only the editable fields from it.
fn merge(
    record: &Record,
    creating: bool,
    key: &Row,
    stored: Option<&Row>,
    input: Row,
) -> Result<Row, Error> {
    let mut row = Row::new();
    let mut errors = Vec::new();
    let mut fault =
        |field: &str, message: &str| errors.push(RowError::new(record.table, 0, field, message));
    let editable =
        |field: &str| record.fields.contains(&field) || (creating && record.fixed.contains(&field));
    for (field, value) in input {
        if editable(&field) {
            row.insert(field, value);
            continue;
        }
        let current = if creating {
            None
        } else {
            stored
                .and_then(|s| s.get(&field))
                .or_else(|| key.get(&field))
        };
        if current.is_some_and(|current| same(current, &value)) {
            continue;
        }
        fault(
            &field,
            match field.as_str() {
                "timezone" if record.table == "calendar" => TIMEZONE,
                "id" if creating => "The server assigns id.",
                _ if current.is_some() => {
                    "This field cannot change. Omit it or send the stored value."
                }
                _ => "Unknown field.",
            },
        );
    }
    for field in record.fields.iter().chain(record.fixed) {
        if editable(field) && !row.contains_key(*field) {
            fault(
                field,
                "This field is required. Use null for an empty optional value.",
            );
        }
    }
    if !errors.is_empty() {
        return Err(Error::record(errors));
    }
    for (field, value) in key {
        row.insert(field.clone(), value.clone());
    }
    if let Some(stored) = stored {
        for field in record.fixed {
            row.insert((*field).into(), stored[*field].clone());
        }
    }
    Ok(row)
}

async fn prepare(
    db: &mut PgConnection,
    record: &Record,
    table: &Table,
    row: Row,
) -> Result<Row, Error> {
    let mut batch = Batch {
        rows: vec![row],
        ..Batch::default()
    };
    let mut errors = Vec::new();
    resolve::prepare(db, record.table, table, &mut batch, &mut errors, true).await?;
    let row = batch.rows.remove(0);
    // The base catalog has no checks for these two columns.
    if record.table == "bom_operation" && errors.is_empty() {
        let value = |field: &str| row[field].as_str().and_then(decimal_string);
        if value("setup_time").is_some_and(|n| n < Decimal::ZERO) {
            errors.push(RowError::new(
                record.table,
                0,
                "setup_time",
                "must be nonnegative.",
            ));
        }
        // The scheduler stores whole seconds in 32 bits.
        if value("setup_time").is_some_and(|n| n > Decimal::from(i32::MAX)) {
            let reason = format!("must be at most {} seconds.", i32::MAX);
            errors.push(RowError::new(record.table, 0, "setup_time", reason));
        }
        if value("run_rate").is_some_and(|n| n <= Decimal::ZERO) {
            errors.push(RowError::new(
                record.table,
                0,
                "run_rate",
                "must be positive.",
            ));
        }
    }
    if !errors.is_empty() {
        return Err(Error::record(errors));
    }
    if record.insert == Insert::Post && import_key_taken(db, record.table, table, &row).await? {
        let columns = table.keys[0].columns.join(", ");
        return Err(refuse(
            record.table,
            &columns,
            "Another row already has this import key.",
        ));
    }
    Ok(row)
}

async fn apply(
    db: &mut PgConnection,
    record: &Record,
    table: &Table,
    key: &Row,
    row: Option<&Row>,
) -> Result<(), Error> {
    let Some(row) = row else {
        let sql = format!("DELETE FROM {} t WHERE {}", record.table, filter(record));
        return match sqlx::query(AssertSqlSafe(sql))
            .bind(json(key)?)
            .execute(db)
            .await
        {
            Ok(_) => Ok(()),
            Err(error) => {
                // Another transaction can add a reference after the first check.
                let user = error
                    .as_database_error()
                    .filter(|e| e.is_foreign_key_violation())
                    .and_then(|e| e.table());
                Err(match user {
                    Some(user) => referenced(record.table, user),
                    None => error.into(),
                })
            }
        };
    };
    if let Err(error) = write::save(db, record.table, table, row).await {
        return Err(write_error(db, record, row, error).await?);
    }
    Ok(())
}

fn referenced(table: &str, users: &str) -> Error {
    Error::new(
        StatusCode::CONFLICT,
        format!("Cannot delete this {table} because rows in {users} refer to it."),
    )
}

async fn check_references(db: &mut PgConnection, record: &Record, key: &Row) -> Result<(), Error> {
    let [column] = record.key else {
        return Ok(());
    };
    let references: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.conrelid::regclass::text, a.attname::text
         FROM pg_constraint c JOIN pg_attribute a ON a.attrelid=c.conrelid AND a.attnum=c.conkey[1]
         WHERE c.contype='f' AND c.confrelid=$1::text::regclass ORDER BY 1, 2",
    )
    .bind(record.table)
    .fetch_all(&mut *db)
    .await?;
    let mut users = Vec::new();
    for (user, field) in references {
        let sql = format!("SELECT EXISTS (SELECT FROM {user} WHERE {field}=$1::uuid)");
        if sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(key[*column].as_str())
            .fetch_one(&mut *db)
            .await?
        {
            users.push(user);
        }
    }
    if users.is_empty() {
        return Ok(());
    }
    Err(referenced(record.table, &users.join(", ")))
}

async fn write_error(
    db: &mut PgConnection,
    record: &Record,
    row: &Row,
    error: sqlx::Error,
) -> Result<Error, sqlx::Error> {
    let Some(info) = error.as_database_error() else {
        return Ok(error.into());
    };
    if info.code().as_deref() == Some("54000") {
        return Ok(refuse(record.table, "code", "The value is too long."));
    }
    let Some(check) = info.constraint() else {
        return Ok(error.into());
    };
    if let Some((fields, reason)) = write::vendor_reason(check) {
        return Ok(refuse(record.table, fields, reason));
    }
    let columns = write::constraint_columns(db, record.table, check).await?;
    let fields = columns.join(", ");
    if info.is_foreign_key_violation() {
        if !columns.iter().any(|c| record.key.contains(&c.as_str())) {
            return Ok(refuse(
                record.table,
                &fields,
                "does not reference an existing record.",
            ));
        }
        let known = fields == "site_location_id"
            && sqlx::query_scalar("SELECT EXISTS (SELECT FROM location WHERE id=$1::uuid)")
                .bind(row[&fields].as_str())
                .fetch_one(db)
                .await?;
        return Ok(if known {
            refuse(record.table, &fields, "must identify a site.")
        } else {
            unknown(&fields)
        });
    }
    if !info.is_check_violation() {
        return Ok(error.into());
    }
    // PostgreSQL decides which check failed. Describe it without exposing SQL.
    let reason = match fields.as_str() {
        "capacity_limit_pct" => "must be from 1 to 100.",
        "workday_mask" => "must be from 1 to 127. Monday is 1 and Sunday is 64.",
        "weekday" => "must be from 0 (Monday) to 6 (Sunday).",
        "duration_s" => "must be from 1 to 86400.",
        "end_time, duration_s" => "Set exactly one of end_time and duration_s.",
        "start_at, end_at" => "end_at must be after start_at.",
        "efficiency_factor" => "must be positive.",
        "component_yield_pct" | "operation_yield_pct" => {
            "must be above 0 and at most 100 with up to six decimal places."
        }
        "quantity_per_unit" => "must be nonnegative.",
        "unit_cost" | "labor_rate" | "overhead_rate" => COST_RANGE,
        _ => "This value is not allowed.",
    };
    Ok(refuse(record.table, &fields, reason))
}

// Names the changed fields for a planning error, or the key of a link or deletion.
fn changed(record: &Record, stored: Option<&Row>, row: Option<&Row>) -> String {
    let names: Vec<_> = match (stored, row) {
        (Some(stored), Some(row)) => {
            let number = |v: &Value| v.as_str().and_then(decimal_string);
            let equal =
                |a: &Value, b: &Value| a == b || number(a).is_some_and(|n| Some(n) == number(b));
            let differs = |f: &&&str| !equal(&stored[**f], &row[**f]);
            record.fields.iter().filter(differs).copied().collect()
        }
        (None, Some(_)) => record.fields.to_vec(),
        _ => Vec::new(),
    };
    if names.is_empty() {
        record.key.join(", ")
    } else {
        names.join(", ")
    }
}

/// Reads all planning errors, each with a key that is stable across the edit.
async fn faults(
    db: &mut PgConnection,
    record: &Record,
    now: DateTime<Utc>,
) -> Result<Vec<(String, String)>, Error> {
    // Library errors append a backtrace after the first line.
    let first = |error: String| error.lines().next().unwrap_or_default().to_owned();
    let plan = wamn_mrp::extract::catalog_faults(db, now).await?;
    let mut found: Vec<_> = plan
        .faults
        .into_iter()
        .map(|fault| {
            let text = first(fault.error.to_string());
            let text = if fault.subject.is_empty() {
                text
            } else {
                format!("{}: {text}", fault.subject)
            };
            (format!("mrp {}", fault.key), text)
        })
        .collect();
    let scheduling = matches!(record.table, "bom_operation" | "sched_resource")
        || record.table.starts_with("shift_calendar");
    if scheduling {
        let faults = wamn_sched::extract::catalog_faults(db, now, &plan.revisions).await?;
        found.extend(faults.into_iter().map(|fault| {
            (
                format!("scheduling {}", fault.key),
                first(fault.error.to_string()),
            )
        }));
    }
    Ok(found)
}
