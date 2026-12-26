//! Upload, list and delete of the data sets of simulations.

use axum::{
    Json,
    extract::{Query, State},
    http::{StatusCode, Uri},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{DataSet, RowFault};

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
    rows: Map<String, Value>,
}

/// Stores all rows of a data set, or none if one is wrong.
pub(crate) async fn post(
    State(pool): State<PgPool>,
    JsonBody(Upload { name, rows }): JsonBody<Upload>,
) -> Result<(StatusCode, Json<Value>), Error> {
    let set = action(async move { wamn_sim::store_data_set(&pool, &name, rows).await }).await?;
    Ok((StatusCode::CREATED, Json(answer(&set))))
}

/// Names each wrong row. Equal faults of several rows are one entry.
pub(super) fn refused(faults: &[RowFault]) -> Error {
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
