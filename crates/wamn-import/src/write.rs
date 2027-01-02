//! Writes resolved rows and finds the row of a failed check.

use std::collections::BTreeSet;

use sqlx::{AssertSqlSafe, Connection, PgConnection};

use crate::{Batch, Count, Row, RowError, SETS, catalog::Table};

// The source type is part of the import key, so every row has it. Name the lot instead.
const LOT_TYPE_CHECK: &str = "item_source_standard_lot_type_check";

// All identifiers and default expressions come from the catalog. Only the
// bound JSON contains user data. Keep absent fields distinct from JSON null.
fn statement(name: &str, table: &Table) -> String {
    let mut columns = Vec::new();
    let mut values = Vec::new();
    let mut matches = Vec::new();
    let mut changes = Vec::new();
    let mut updates = Vec::new();
    for (column, col) in &table.columns {
        let present = format!("s.fields ? '{column}'");
        let default = col.default.as_deref().unwrap_or("NULL");
        columns.push(column.as_str());
        values.push(if default == "NULL" || column == "id" {
            format!("s.{column}")
        } else {
            format!("CASE WHEN {present} THEN s.{column} ELSE {default} END")
        });
        if table.primary.contains(column) {
            matches.push(format!("t.{column}=s.{column}"));
        } else {
            changes.push(format!(
                "({present} AND t.{column} IS DISTINCT FROM s.{column})"
            ));
            // Old documents name only the good units of a work order. Units started
            // follow them until the two differ, because then the lot has its own yield.
            let kept = if name == "work_order" && column == "start_qty" {
                "CASE WHEN s.fields ? 'quantity' AND t.start_qty=t.quantity THEN s.quantity ELSE t.start_qty END"
                    .to_owned()
            } else {
                format!("t.{column}")
            };
            updates.push(format!(
                "{column}=CASE WHEN {present} THEN s.{column} ELSE {kept} END"
            ));
        }
    }
    let update = if updates.is_empty() {
        String::new()
    } else {
        format!(
            "WHEN MATCHED AND ({}) THEN UPDATE SET {}",
            changes.join(" OR "),
            updates.join(",")
        )
    };
    format!(
        "WITH actions AS (
        MERGE INTO {name} t
        USING (SELECT fields,r.* FROM jsonb_array_elements($1::jsonb) j(fields)
               CROSS JOIN LATERAL jsonb_populate_record(NULL::{name},fields) r
               ORDER BY {}) s ON {}
        {update}
        WHEN NOT MATCHED BY TARGET THEN INSERT ({}) VALUES ({})
        RETURNING merge_action() AS action
    ) SELECT count(*) FILTER (WHERE action='INSERT'),count(*) FILTER (WHERE action='UPDATE') FROM actions",
        table.primary.join(","),
        matches.join(" AND "),
        columns.join(","),
        values.join(",")
    )
}

fn json(value: &impl serde::Serialize) -> sqlx::Result<String> {
    serde_json::to_string(value).map_err(|e| sqlx::Error::Encode(Box::new(e)))
}

/// Writes one complete row that is already checked and has IDs.
///
/// # Errors
///
/// Returns database failures, also a failed check of the row.
pub async fn save(db: &mut PgConnection, name: &str, table: &Table, row: &Row) -> sqlx::Result<()> {
    execute(db, &statement(name, table), &[row], false).await?;
    Ok(())
}

async fn execute(
    db: &mut PgConnection,
    sql: &str,
    rows: &[&Row],
    probe: bool,
) -> sqlx::Result<Count> {
    let mut savepoint = db.begin().await?;
    let body = json(&rows)?;
    let result = sqlx::query_as(AssertSqlSafe(sql))
        .bind(body)
        .fetch_one(&mut *savepoint)
        .await;
    if probe || result.is_err() {
        savepoint.rollback().await?;
    } else {
        savepoint.commit().await?;
    }
    result.map(|(inserted, updated)| Count {
        inserted,
        updated,
        deleted: None,
    })
}

/// Returns the reason for a failed check that has a yield at fault.
#[must_use]
pub fn yield_reason(check: &str) -> Option<&'static str> {
    match check {
        name if name.ends_with("_yield_pct_check") => {
            Some("must be above 0 and at most 100, with up to six decimal places")
        }
        _ => None,
    }
}

/// Returns the fields and the reason for a failed check of the vendor values.
#[must_use]
pub fn vendor_reason(check: &str) -> Option<(&'static str, &'static str)> {
    const DAYS: &str = "days_late_low, days_late_likely, days_late_high";
    let (_, rule) = check.split_once("item_source_").or_else(|| {
        // Both tables have the same checks.
        check.split_once("vendor_performance_")
    })?;
    match rule {
        "vendor_type_check" => Some((
            "source_type, unit_cost, on_time_pct, days_late_low, days_late_likely, days_late_high",
            "Only a purchase source can have a price and the values of a vendor. Send null for them.",
        )),
        "reliability_complete_check" => Some((
            "on_time_pct, days_late_low, days_late_likely, days_late_high",
            "Give all four values or none.",
        )),
        "on_time_pct_check" => Some(("on_time_pct", "The value must be from 0 to 100.")),
        "days_late_check" => Some((DAYS, "The three values must ascend and be from 0 to 3650.")),
        "unit_cost_check" => Some((
            "unit_cost",
            "The price must be 0 or more and below 1000000000000.",
        )),
        _ => None,
    }
}

pub(crate) async fn merge(
    db: &mut PgConnection,
    name: &str,
    table: &Table,
    batch: &Batch,
    errors: &mut Vec<RowError>,
) -> sqlx::Result<Count> {
    // Release unique keys and ranges before inserting replacement members.
    let probe = !errors.is_empty();
    let mut deleted = None;
    if !probe && let Some((_, _, field)) = SETS.iter().find(|(set, _, _)| *set == name) {
        let matches = table
            .primary
            .iter()
            .map(|c| format!("t.{c}=s.{c}"))
            .collect::<Vec<_>>()
            .join(" AND ");
        let delete = format!(
            "WITH removed AS (
                DELETE FROM {name} t WHERE t.{field}_id IN
                    (SELECT value::uuid FROM jsonb_array_elements_text($1::jsonb))
                AND NOT EXISTS (SELECT FROM jsonb_populate_recordset(NULL::{name}, $2::jsonb) s WHERE {matches})
                RETURNING 1
            ) SELECT count(*) FROM removed"
        );
        deleted = Some(
            sqlx::query_scalar(AssertSqlSafe(delete))
                .bind(json(&batch.parents)?)
                .bind(json(&batch.rows)?)
                .fetch_one(&mut *db)
                .await?,
        );
    }
    let sql = statement(name, table);
    // After validation fails, probe only the remaining rows, all of them in one batch.
    // Preserve their input positions and roll back each probe, including successful ones.
    let invalid: BTreeSet<_> = errors
        .iter()
        .filter(|e| e.table == name)
        .map(|e| e.row)
        .collect();
    let places: Vec<_> = (0..batch.rows.len())
        .filter(|place| !invalid.contains(place))
        .collect();
    let mut pending = Vec::new();
    if !places.is_empty() {
        pending.push(places);
    }
    while let Some(places) = pending.pop() {
        let rows: Vec<_> = places.iter().map(|place| &batch.rows[*place]).collect();
        let error = match execute(db, &sql, &rows, probe).await {
            Ok(count) if rows.len() == batch.rows.len() => return Ok(Count { deleted, ..count }),
            Ok(_) => continue,
            Err(error) => error,
        };
        let Some(info) = error.as_database_error() else {
            return Err(error);
        };
        let code = info.code().unwrap_or_default();
        let oversized = code == "54000" && info.message().starts_with("index row");
        let value_error = oversized || code.starts_with("22") || code == "23514";
        if !code.starts_with("23")
            && !value_error
            && !matches!(code.as_ref(), "P0001" | "21000")
            && info.constraint().is_none()
        {
            return Err(error);
        }
        // A skipped parent can make an otherwise valid reference fail. PostgreSQL checks the
        // references after the values of all rows, so this hides no value error.
        if probe && (code == "23503" || !value_error && rows.len() == 1) {
            continue;
        }
        // Split a failed batch to collect independent value errors. The outer
        // transaction rolls back all successful batches if any row failed.
        if (value_error || probe) && rows.len() > 1 {
            let (left, right) = places.split_at(places.len() / 2);
            pending.push(right.to_vec());
            pending.push(left.to_vec());
            continue;
        }
        let constraint = info.constraint();
        let column = info
            .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
            .and_then(|e| e.column());
        // Find the first prefix that fails the same check. A shorter prefix
        // might instead fail a reference to a later row in this table.
        let mut low = 0;
        let mut high = rows.len();
        while high > low + 1 {
            let mid = low + (high - low) / 2;
            let probe = execute(db, &sql, &rows[..mid], true).await;
            if probe
                .as_ref()
                .err()
                .and_then(|e| e.as_database_error())
                .is_some_and(|e| e.code() == info.code() && e.constraint() == constraint)
            {
                high = mid;
            } else {
                low = mid;
            }
        }
        let row = rows[low];
        let yield_reason = constraint.and_then(yield_reason);
        let field = if let Some(column) = column {
            table.field(column).to_string()
        } else if yield_reason.is_some() {
            if constraint.is_some_and(|c| c.contains("component_yield")) {
                "component_yield_pct".into()
            } else {
                "operation_yield_pct".into()
            }
        } else if let Some((fields, _)) = constraint.and_then(vendor_reason) {
            fields.into()
        } else if oversized {
            table
                .keys
                .iter()
                .flat_map(|k| &k.columns)
                .filter_map(|c| row.get(c)?.as_str().map(|s| (s.len(), table.field(c))))
                .max()
                .map(|(_, field)| field.to_string())
                .unwrap_or_default()
        } else if constraint == Some(LOT_TYPE_CHECK) {
            "standard_lot_qty".into()
        } else if let Some(check) = constraint {
            let columns = constraint_columns(db, name, check).await?;
            columns
                .iter()
                .find(|c| row.contains_key(*c))
                .map(|c| table.field(c).to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let message = constraint.map_or_else(
            || {
                if oversized {
                    "The index entry is too large."
                } else {
                    "The row failed a database check."
                }
                .into()
            },
            |c| {
                if c == "firm_sale_unchanged" {
                    info.message().to_owned()
                } else if let Some(reason) = yield_reason {
                    format!("The yield {reason}.")
                } else if let Some((_, reason)) = vendor_reason(c) {
                    reason.into()
                } else if c == LOT_TYPE_CHECK {
                    "Only a make source can have a normal lot size.".into()
                } else {
                    format!("Constraint {c} failed.")
                }
            },
        );
        errors.push(RowError::new(name, places[low], &field, message));
    }
    Ok(Count {
        deleted,
        ..Count::default()
    })
}

/// Returns the columns of a constraint.
///
/// # Errors
///
/// Returns database failures.
pub async fn constraint_columns(
    db: &mut PgConnection,
    name: &str,
    check: &str,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT a.attname FROM pg_constraint c JOIN pg_attribute a
         ON a.attrelid=c.conrelid AND a.attnum=ANY(c.conkey)
         WHERE c.conrelid=$1::regclass AND c.conname=$2 ORDER BY a.attnum",
    )
    .bind(name)
    .bind(check)
    .fetch_all(db)
    .await
}
