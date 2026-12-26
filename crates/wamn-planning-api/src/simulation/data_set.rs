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
use wamn_sim::DataSet;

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
        (Some(rows), None) => (rows, None),
        (None, Some(files)) => {
            let mut files = csv::read(&files)?;
            if !files.faults.is_empty() {
                return Err(refused(&files.faults));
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
            let described = faults.iter().map(|fault| match &files {
                Some(files) => files.describe(fault),
                None => {
                    let mut fault = json!(fault);
                    fault["file"] = Value::Null;
                    fault["line"] = Value::Null;
                    fault
                }
            });
            refused(&described.collect::<Vec<_>>())
        })
    })
    .await?;
    Ok((StatusCode::CREATED, Json(answer(&set))))
}

/// Names each wrong row. Equal faults of several rows are one entry.
fn refused(faults: &[Value]) -> Error {
    let noun = if faults.len() == 1 { "error" } else { "errors" };
    let shown = &faults[..faults.len().min(FAULTS)];
    Error::with_details(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "The data set has {} {noun}. Nothing was stored.",
            faults.len()
        ),
        json!({"errors_total": faults.len(), "errors": shown}),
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
