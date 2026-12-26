//! Upload, list and delete of the data sets of simulations.

mod csv;

use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Query, State},
    http::{StatusCode, Uri},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{DataSet, OPERATIONS};

use super::{DEFAULT_LIMIT, MAX_LIMIT, Selection, time};
use crate::{
    actions::action,
    error::{Error, JsonBody},
};

/// Most faults of one answer.
const FAULTS: usize = 500;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Upload {
    name: String,
    rows: Option<Map<String, Value>>,
    /// Texts of CSV files by name, in place of the rows.
    csv: Option<BTreeMap<String, String>>,
}

/// Stores all rows of a data set, or none if one is wrong.
pub(crate) async fn post(
    State(pool): State<PgPool>,
    JsonBody(Upload { name, rows, csv }): JsonBody<Upload>,
) -> Result<(StatusCode, Json<Value>), Error> {
    let (rows, files) = match (rows, csv) {
        (Some(rows), None) => {
            let orders = rows.get("work_order").and_then(Value::as_array);
            let mut orders = orders.into_iter().flatten().enumerate();
            // Only a file has this field, because its rows have no operations.
            if let Some((row, order)) = orders.find(|(_, row)| row.get(OPERATIONS).is_some()) {
                let fault = json!({
                    "file": null, "line": null, "table": "work_order", "row": row,
                    "field": OPERATIONS, "value": order[OPERATIONS], "count": 1,
                    "message": "Unknown field."
                });
                return Err(refused(&[fault], 1));
            }
            (rows, None)
        }
        (None, Some(files)) => {
            // A large file must not stop the other requests.
            let read = tokio::task::spawn_blocking(move || csv::read(&files));
            let mut files = read.await.map_err(Error::from_source)??;
            if files.faults_total > 0 {
                return Err(refused(&files.faults, files.faults_total));
            }
            (std::mem::take(&mut files.document), Some(files))
        }
        _ => {
            return Err(Error::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Send either rows or csv.",
            ));
        }
    };
    let set = action(async move {
        let stored = wamn_sim::store_data_set(&pool, &name, rows).await;
        stored.map_err(|error| {
            let faults = error.data_set_faults();
            if faults.is_empty() {
                return Error::from(error);
            }
            let described = faults.iter().take(FAULTS).map(|fault| match &files {
                Some(files) => files.describe(fault),
                None => {
                    let mut fault = json!(fault);
                    fault["file"] = Value::Null;
                    fault["line"] = Value::Null;
                    fault
                }
            });
            refused(&described.collect::<Vec<_>>(), faults.len())
        })
    })
    .await?;
    Ok((StatusCode::CREATED, Json(answer(&set))))
}

/// Names the first wrong rows and the number of all. Equal faults of several rows are one
/// entry.
fn refused(shown: &[Value], total: usize) -> Error {
    let noun = if total == 1 { "error" } else { "errors" };
    Error::with_details(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!("The data set has {total} {noun}. Nothing was stored."),
        json!({"errors_total": total, "errors": shown}),
    )
}

fn answer(set: &DataSet) -> Value {
    let mut fields = json!(set.summary);
    fields["id"] = json!(set.id.to_string());
    fields["name"] = json!(set.name);
    fields["created_at"] = json!(time(set.created_at));
    fields["bytes"] = json!(set.bytes);
    fields["simulations"] = json!(set.simulations);
    fields
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    limit: Option<u32>,
    offset: Option<u32>,
}

pub(crate) async fn list(State(pool): State<PgPool>, uri: Uri) -> Result<Json<Value>, Error> {
    let invalid = || Error::new(StatusCode::BAD_REQUEST, "Invalid query parameters.");
    let Query(page) = Query::<Page>::try_from_uri(&uri).map_err(|_| invalid())?;
    let limit = page.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(invalid());
    }
    let (sets, total) = wamn_sim::list_data_sets(&pool, limit, page.offset.unwrap_or(0)).await?;
    let sets: Vec<_> = sets.iter().map(answer).collect();
    Ok(Json(json!({"data_sets": sets, "total": total})))
}

pub(crate) async fn delete(
    State(pool): State<PgPool>,
    JsonBody(Selection { ids }): JsonBody<Selection>,
) -> Result<Json<Value>, Error> {
    let ids: Vec<Uuid> = ids
        .iter()
        .map(|id| Uuid::parse_str(id))
        .collect::<Result<_, _>>()
        .map_err(|_| Error::bad_request())?;
    if ids.is_empty() {
        return Err(Error::bad_request());
    }
    let used = action(async move { wamn_sim::delete_data_sets(&pool, &ids).await }).await?;
    Ok(Json(json!({"used_by_simulations": used})))
}
