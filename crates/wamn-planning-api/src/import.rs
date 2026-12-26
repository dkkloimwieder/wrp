//! The import and the edits of the catalog. The crate `wamn-import` has the rules of both.

pub(crate) mod edit;
mod records;
pub(crate) mod single;

use axum::{Json, extract::State};
use sqlx::PgPool;
pub(crate) use wamn_import::apply;
use wamn_import::{Batch, Counts, Row, RowError, catalog, lock, resolve, row_id, write};

use crate::error::{Error, JsonBody};

pub(crate) async fn post(
    State(pool): State<PgPool>,
    JsonBody(document): JsonBody<Row>,
) -> Result<Json<Counts>, Error> {
    apply(&pool, document).await?.map(Json).map_err(Error::rows)
}
