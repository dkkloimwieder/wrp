//! Items and work centers of a simulation that need a check.

use axum::{
    Json,
    extract::{
        Path, Query, State,
        rejection::{PathRejection, QueryRejection},
    },
};
use serde::Deserialize;
use serde_json::Value;
use sim_core::problems::Problem;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::ItemCheckRequest;

use super::{DEFAULT_LIMIT, MAX_LIMIT, invalid, run_id};
use crate::error::Error;

const fn one() -> u32 {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Items {
    #[serde(default = "one")]
    policy: u32,
    #[serde(default = "one")]
    condition: u32,
    item: Option<String>,
    site: Option<String>,
    problem: Option<Problem>,
    search: Option<String>,
    sort: Option<String>,
    #[serde(default)]
    all: bool,
    limit: Option<u32>,
    #[serde(default)]
    offset: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Centers {
    #[serde(default = "one")]
    policy: u32,
    #[serde(default = "one")]
    condition: u32,
}

pub(crate) async fn items(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<Items>, QueryRejection>,
) -> Result<Json<Value>, Error> {
    let run = run_id(path)?;
    let Query(query) = query.map_err(|_| invalid("query"))?;
    let id = |name: &str, text: Option<String>| {
        let id = text.map(|text| Uuid::try_parse(&text)).transpose();
        id.map_err(|_| invalid(name))
    };
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(invalid("limit"));
    }
    let by_item = match query.sort.as_deref() {
        None => None,
        Some("item") => Some(true),
        Some("-item") => Some(false),
        Some(_) => return Err(invalid("sort")),
    };
    let size = |number: u32| usize::try_from(number).unwrap_or(usize::MAX);
    let request = ItemCheckRequest {
        policy: query.policy,
        condition: query.condition,
        item: id("item", query.item)?,
        site: id("site", query.site)?,
        problem: query.problem,
        search: query.search,
        by_item,
        all: query.all,
        limit: size(limit),
        offset: size(query.offset),
    };
    Ok(Json(wamn_sim::read_item_check(&pool, run, &request).await?))
}

pub(crate) async fn centers(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<Centers>, QueryRejection>,
) -> Result<Json<Value>, Error> {
    let id = run_id(path)?;
    let Query(query) = query.map_err(|_| invalid("query"))?;
    let case = (query.policy, query.condition);
    Ok(Json(wamn_sim::read_center_check(&pool, id, case).await?))
}
