//! Checks the values of a document and replaces its business numbers by IDs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::{
    Batch, Row, RowError, SETS,
    catalog::{Table, Unique, supplied_id},
};

/// Reads a decimal number without a sign for groups of digits.
///
/// Returns nothing for another text and for more digits than a [Decimal] has.
#[must_use]
pub fn decimal_string(text: &str) -> Option<Decimal> {
    if text.contains('_') {
        return None;
    }
    Decimal::from_str_exact(text).ok()
}

/// Renames the fields of the rows to columns and checks each value.
///
/// Set `by_id` for one complete row with column names and IDs in place of a document.
///
/// # Errors
///
/// Returns database failures. The faults of the rows go into `errors`.
pub async fn prepare(
    db: &mut PgConnection,
    name: &str,
    table: &Table,
    batch: &mut Batch,
    errors: &mut Vec<RowError>,
    by_id: bool,
) -> sqlx::Result<()> {
    let fields: HashMap<_, _> = table
        .columns
        .iter()
        .filter(|(c, _)| by_id || *c != "id" || supplied_id(name))
        .map(|(c, col)| (if by_id { c.as_str() } else { table.field(c) }, (c, col)))
        .collect();
    let mut checks = BTreeMap::<&str, Vec<(usize, &str, String)>>::new();
    for (i, row) in batch.rows.iter_mut().enumerate() {
        for (key, value) in std::mem::take(row) {
            let Some(&(column, col)) = fields.get(key.as_str()) else {
                errors.push(RowError::new(name, i, &key, "Unknown field."));
                continue;
            };
            let valid = if value.is_null() {
                !col.required
            } else if !by_id && col.target.is_some() {
                true
            } else {
                let text = value.as_str().unwrap_or_default();
                match col.sql_type.as_str() {
                    "text" => value.is_string() && !text.contains('\0'),
                    "boolean" => value.is_boolean(),
                    "integer" => value.as_i64().is_some_and(|n| i32::try_from(n).is_ok()),
                    "smallint" => value.as_i64().is_some_and(|n| i16::try_from(n).is_ok()),
                    ty => {
                        let numeric = ty.starts_with("numeric");
                        let accepted = if by_id && numeric {
                            value.as_str().and_then(decimal_string).is_some()
                        } else {
                            value.is_string() && !text.contains('\0')
                                || numeric && value.is_number()
                        };
                        if accepted {
                            checks.entry(ty).or_default().push((
                                i,
                                column,
                                if value.is_number() {
                                    value.to_string()
                                } else {
                                    text.into()
                                },
                            ));
                            true
                        } else {
                            false
                        }
                    }
                }
            };
            if !valid {
                let reason = if by_id && col.sql_type.starts_with("numeric") {
                    if matches!(name, "item_planning_policy" | "item_source") {
                        "Expected a decimal string in the family base unit.".into()
                    } else {
                        "Expected a decimal string.".into()
                    }
                } else {
                    expected(&col.sql_type)
                };
                errors.push(RowError::new(name, i, &key, reason));
            }
            row.insert(column.clone(), value);
        }
    }
    // PostgreSQL checks precision, ranges and calendar dates. Normalize time
    // values before comparing keys so equivalent offsets match the same row.
    for (ty, values) in checks {
        let numeric = ty.starts_with("numeric");
        let normalized = if numeric && by_id {
            format!("CASE WHEN v::numeric = v::{ty} THEN v END")
        } else if numeric {
            "CASE WHEN v::numeric NOT IN ('NaN','Infinity','-Infinity') THEN v END".into()
        } else {
            format!("to_json(v::{ty}) #>> '{{}}'")
        };
        let shape = match ty {
            "date" => "v ~ '^[0-9]{4}-[0-9]{2}-[0-9]{2}$'",
            "timestamp with time zone" => {
                "v ~ '^[0-9]{4}-[0-9]{2}-[0-9]{2}[T ][0-9]{2}:[0-9]{2}(:[0-9]{2}([.][0-9]+)?)?(Z|[+-][0-9]{2}(:?[0-9]{2})?)$'"
            }
            "time without time zone" => "v ~ '^[0-9]{2}:[0-9]{2}(:[0-9]{2}([.][0-9]+)?)?$'",
            _ => "true",
        };
        let sql = format!(
            "SELECT CASE WHEN {shape} AND pg_input_is_valid(v,'{ty}') THEN {normalized} END FROM unnest($1::text[]) v"
        );
        let checked: Vec<Option<String>> = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(
                values
                    .iter()
                    .map(|(_, _, v)| v.as_str())
                    .collect::<Vec<_>>(),
            )
            .fetch_all(&mut *db)
            .await?;
        for ((i, column, _), result) in values.into_iter().zip(checked) {
            match result {
                Some(text) if !numeric => {
                    batch.rows[i].insert(column.into(), Value::String(text));
                }
                Some(_) => {}
                None => errors.push(RowError::new(
                    name,
                    i,
                    if by_id { column } else { table.field(column) },
                    expected(ty),
                )),
            }
        }
    }
    Ok(())
}

fn expected(ty: &str) -> String {
    match ty {
        "date" => "Expected YYYY-MM-DD.".into(),
        "timestamp with time zone" => {
            "Expected YYYY-MM-DDTHH:MM:SS with a UTC offset or Z. A space can replace T.".into()
        }
        "time without time zone" => "Expected HH:MM or HH:MM:SS.".into(),
        _ if ty.starts_with("numeric") => format!("Expected a finite number that fits {ty}."),
        _ => format!("Expected {ty}."),
    }
}

type Key = Vec<Value>;

#[derive(Default)]
pub(crate) struct Index {
    // The first key is the business key. The others allow partial updates.
    // A key with more than one match has no unique id.
    keys: Vec<HashMap<Key, Option<Value>>>,
    sites: HashMap<Value, Value>,
    group_sites: HashMap<Value, Value>,
}

pub(crate) async fn index(db: &mut PgConnection, name: &str, table: &Table) -> sqlx::Result<Index> {
    let mut index = Index {
        keys: vec![HashMap::new(); table.keys.len()],
        ..Index::default()
    };
    let mut fields: BTreeSet<_> = table
        .keys
        .iter()
        .flat_map(|k| k.columns.iter().chain(&k.flag))
        .map(String::as_str)
        .collect();
    if table.columns.contains_key("id") {
        fields.insert("id");
    }
    if name == "location" {
        fields.insert("site");
    }
    let sql = format!(
        "SELECT row_to_json(r)::text FROM (SELECT {} FROM {name}) r",
        fields.into_iter().collect::<Vec<_>>().join(",")
    );
    let existing: Vec<String> = sqlx::query_scalar(AssertSqlSafe(sql)).fetch_all(db).await?;
    for text in existing {
        let row: Row = serde_json::from_str(&text).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
        let id = row.get("id").unwrap_or(&Value::Null);
        if name == "location" && row["site"] == true {
            index.sites.insert(row["number"].clone(), id.clone());
        }
        if name == "sched_resource_group" {
            index
                .group_sites
                .insert(id.clone(), row["site_location_id"].clone());
        }
        for (key, lookup) in table.keys.iter().zip(&mut index.keys) {
            if let Some(values) = key_values(table, key, &row) {
                lookup
                    .entry(values)
                    .and_modify(|id| *id = None)
                    .or_insert_with(|| Some(id.clone()));
            }
        }
    }
    Ok(index)
}

fn key_values(table: &Table, key: &Unique, row: &Row) -> Option<Key> {
    if let Some(flag) = &key.flag
        && row.get(flag) != Some(&Value::Bool(true))
    {
        return None;
    }
    key.columns
        .iter()
        .map(|c| {
            let col = &table.columns[c];
            match row.get(c) {
                Some(v) if !v.is_null() => Some(v.clone()),
                _ if !col.required && key.columns.len() > 1 => Some(Value::Null),
                _ => None,
            }
        })
        .collect()
}

type Indexes = HashMap<String, Index>;

fn lookup<'a>(indexes: &'a Indexes, target: &str, value: &Value) -> Option<&'a Value> {
    let index = indexes.get(target)?;
    let key = match target {
        "location" if value.is_string() => return index.sites.get(value),
        "work_center" | "location" | "sched_resource" | "sched_resource_group" => {
            let label = if target.starts_with("sched_") {
                "code"
            } else {
                "number"
            };
            let site = indexes
                .get("location")?
                .sites
                .get(value.get("site_location")?)?;
            if value.as_object()?.len() != 2 {
                return None;
            }
            vec![site.clone(), value.get(label)?.clone()]
        }
        "sched_work_order_operation_resource_req" | "sched_bom_operation_resource_req" => {
            let operation = if target.starts_with("sched_bom") {
                "bom_operation"
            } else {
                "work_order_operation"
            };
            if value.as_object()?.len() != 2 {
                return None;
            }
            vec![
                lookup(indexes, operation, value.get(operation)?)?.clone(),
                value.get("line_number")?.clone(),
            ]
        }
        _ => vec![value.clone()],
    };
    index.keys.first()?.get(&key)?.as_ref()
}

fn resolve(
    name: &str,
    i: usize,
    row: &mut Row,
    table: &Table,
    indexes: &Indexes,
    errors: &mut Vec<RowError>,
    same_table: bool,
) {
    for (column, value) in row {
        let Some(target) = table.columns[column].target.as_deref() else {
            continue;
        };
        if (target == name) != same_table
            || value.is_null()
            || name == "location" && column == "site_location_id"
        {
            continue;
        }
        if column.ends_with("site_location_id") && !value.is_string() {
            errors.push(RowError::new(
                name,
                i,
                table.field(column),
                "Expected a site number.",
            ));
        } else if let Some(id) = lookup(indexes, target, value) {
            *value = id.clone();
        } else {
            errors.push(RowError::new(
                name,
                i,
                table.field(column),
                format!("Unknown {target}."),
            ));
        }
    }
}

fn new_id() -> Value {
    Value::String(Uuid::now_v7().to_string())
}

pub(crate) fn rows(
    name: &str,
    table: &Table,
    batch: &mut Batch,
    batches: &BTreeMap<String, Batch>,
    indexes: &mut Indexes,
    errors: &mut Vec<RowError>,
) {
    if name == "location" {
        let index = indexes.entry(name.into()).or_default();
        for row in &batch.rows {
            if let Some(number) = row.get("number")
                && row.get("site") == Some(&Value::Bool(true))
            {
                index.sites.entry(number.clone()).or_insert_with(new_id);
            }
        }
        for (i, row) in batch.rows.iter_mut().enumerate() {
            if let Some(site) = row.get("site_location_id").or_else(|| row.get("number")) {
                if let Some(id) = index.sites.get(site) {
                    row.insert("site_location_id".into(), id.clone());
                } else {
                    errors.push(RowError::new(name, i, "site_location", "Unknown site."));
                }
            }
        }
    }

    for (i, row) in batch.rows.iter_mut().enumerate() {
        resolve(name, i, row, table, indexes, errors, false);
    }
    if let Some((_, parent, field)) = SETS.iter().find(|(set, _, _)| *set == name) {
        let column = format!("{field}_id");
        for (i, range) in &batch.nested {
            let Some(id) = batches[*parent].rows[*i].get("id") else {
                errors.push(RowError::new(
                    parent,
                    *i,
                    name,
                    "Could not resolve the parent.",
                ));
                continue;
            };
            if range.is_empty() {
                batch.parents.push(id.clone());
            }
            for j in range.clone() {
                if batch.rows[j]
                    .insert(column.clone(), id.clone())
                    .is_some_and(|v| v != *id)
                {
                    errors.push(RowError::new(name, j, field, "The parent does not match."));
                }
            }
        }
        for (i, row) in batch.rows.iter_mut().enumerate() {
            let Some(id) = row.get(&column) else { continue };
            batch.parents.push(id.clone());
            if *parent == "sched_resource_group"
                && let Some(site) = indexes[*parent].group_sites.get(id)
                && row
                    .insert("site_location_id".into(), site.clone())
                    .is_some_and(|v| v != *site)
            {
                errors.push(RowError::new(
                    name,
                    i,
                    "site_location",
                    "The site must match the group.",
                ));
            }
        }
    }
    let mut seen = HashSet::new();
    let mut unique = HashSet::new();
    for (i, row) in batch.rows.iter_mut().enumerate() {
        if name == "item_source" {
            let source = match row.get("source_type").and_then(Value::as_str) {
                Some("buy") => Some("vendor_id"),
                Some("make") => Some("bom_id"),
                Some("transfer") => Some("src_site_location_id"),
                _ => None,
            };
            if let Some(c) = source
                && row.get(c).is_none_or(Value::is_null)
            {
                errors.push(RowError::new(name, i, table.field(c), "Missing key field."));
            }
        }
        if name == "demand_forecast" {
            row.entry("scenario")
                .or_insert_with(|| Value::String("baseline".into()));
        }
        let index = indexes.entry(name.into()).or_default();
        let keys: Vec<_> = table
            .keys
            .iter()
            .enumerate()
            .filter_map(|(n, key)| key_values(table, key, row).map(|k| (n, k)))
            .collect();
        let Some((n, key)) = keys.first() else {
            if let Some(first) = table.keys.first() {
                for c in &first.columns {
                    if !row.contains_key(c) && table.columns[c].required {
                        errors.push(RowError::new(name, i, table.field(c), "Missing key field."));
                    }
                }
            }
            continue;
        };
        let existing = match index.keys[*n].get(key) {
            Some(None) => {
                errors.push(RowError::new(
                    name,
                    i,
                    table.field(&table.keys[*n].columns[0]),
                    "The key matches more than one row.",
                ));
                continue;
            }
            other => other.and_then(Option::as_ref),
        };
        let id = if table.columns.contains_key("id") {
            let id = existing
                .cloned()
                .or_else(|| row.get("id").cloned())
                .or_else(|| {
                    if name == "location" && row.get("site") == Some(&Value::Bool(true)) {
                        index.sites.get(row.get("number")?).cloned()
                    } else {
                        None
                    }
                })
                .unwrap_or_else(new_id);
            row.insert("id".into(), id.clone());
            Some(id)
        } else {
            None
        };
        if existing.is_none() {
            // Documents from before planned yields have no units started.
            if name == "work_order" && !row.contains_key("start_qty") {
                let good = row.get("quantity").cloned().unwrap_or_default();
                row.insert("start_qty".into(), good);
            }
            for (c, col) in &table.columns {
                if col.required && col.default.is_none() && !row.contains_key(c) {
                    errors.push(RowError::new(
                        name,
                        i,
                        table.field(c),
                        "Missing required field.",
                    ));
                }
            }
        }
        let duplicate = id.as_ref().is_some_and(|id| !seen.insert(id.clone()))
            || keys.iter().any(|key| !unique.insert(key.clone()));
        if duplicate {
            errors.push(RowError::new(
                name,
                i,
                table.field(&table.keys[*n].columns[0]),
                "Duplicate row.",
            ));
        }
        if let Some(id) = id {
            if name == "sched_resource_group"
                && let Some(site) = row.get("site_location_id")
            {
                index.group_sites.insert(id.clone(), site.clone());
            }
            for (n, key) in keys {
                index.keys[n].insert(key, Some(id.clone()));
            }
        }
    }
    for (i, row) in batch.rows.iter_mut().enumerate() {
        resolve(name, i, row, table, indexes, errors, true);
    }
}
