use axum::{
    extract::{Query, State},
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use uuid::Uuid;

use crate::{error::Error, tables};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Parameters {
    run: Option<String>,
}

pub(crate) async fn catalog(State(pool): State<PgPool>, uri: Uri) -> Result<Response, Error> {
    read(pool, uri, tables::CATALOG, &[], "").await
}

pub(crate) async fn operations(State(pool): State<PgPool>, uri: Uri) -> Result<Response, Error> {
    read(pool, uri, tables::OPERATIONS, &[], "").await
}

pub(crate) async fn mrp(State(pool): State<PgPool>, uri: Uri) -> Result<Response, Error> {
    read(pool, uri, tables::MRP, tables::MRP_RESULTS, "mrp").await
}

pub(crate) async fn scheduling(State(pool): State<PgPool>, uri: Uri) -> Result<Response, Error> {
    read(
        pool,
        uri,
        tables::SCHEDULING_INPUTS,
        tables::SCHEDULING_RESULTS,
        "sched",
    )
    .await
}

async fn read(
    pool: PgPool,
    uri: Uri,
    whole: &[&str],
    results: &[&str],
    prefix: &str,
) -> Result<Response, Error> {
    let invalid = || {
        Error::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "Invalid query parameters.",
        )
    };
    let Query(params) = Query::<Parameters>::try_from_uri(&uri).map_err(|_| invalid())?;
    let requested = match params.run {
        Some(_) if results.is_empty() => return Err(invalid()),
        Some(id) => Some(Uuid::parse_str(&id).map_err(|_| invalid())?),
        None => None,
    };
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let run = if let Some(id) = requested {
        let sql = format!("SELECT id FROM {prefix}_run WHERE id=$1");
        let found = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        if found.is_none() {
            return Err(Error::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "Unknown run.",
            ));
        }
        found
    } else if results.is_empty() {
        None
    } else {
        let sql = format!("SELECT authoritative_run_id FROM {prefix}_planning_control");
        sqlx::query_scalar(AssertSqlSafe(sql))
            .fetch_one(&mut *tx)
            .await?
    };
    let mut body = String::from("{");
    for &table in whole.iter().chain(results) {
        if body.len() > 1 {
            body.push(',');
        }
        body.push_str(&format!("\"{table}\":["));
        let filter = if !results.contains(&table) {
            String::new()
        } else if table == "sched_capacity_load_capability" {
            "WHERE capacity_load_id IN (SELECT id FROM sched_capacity_load WHERE sched_run_id=$1)"
                .into()
        } else {
            format!("WHERE {prefix}_run_id=$1")
        };
        let rows = rows(&mut tx, table, &filter, run).await?;
        body.push_str(&rows);
        body.push(']');
    }
    tx.commit().await?;
    body.push('}');
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

// Table names come from the fixed lists. PostgreSQL quotes column names, including
// generated columns. Qualify sort keys to order by the original column values.
async fn rows(
    db: &mut PgConnection,
    table: &str,
    filter: &str,
    run: Option<Uuid>,
) -> sqlx::Result<String> {
    let (columns, keys): (String, String) = sqlx::query_as(
        r#"
        SELECT string_agg(
          CASE a.atttypid
            WHEN 'numeric'::regtype THEN format('trim_scale(%1$I)::text AS %1$I',attname)
            WHEN 'timestamptz'::regtype THEN format(
              $$CASE WHEN isfinite(%1$I) THEN
                 to_char(%1$I AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"')
                ELSE %1$I::text END AS %1$I$$,attname)
            WHEN 'date'::regtype THEN format(
              $$CASE WHEN isfinite(%1$I) THEN to_char(%1$I::timestamp,'YYYY-MM-DD')
                ELSE %1$I::text END AS %1$I$$,attname)
            WHEN 'time'::regtype THEN format($$to_char(%1$I,'HH24:MI:SS') AS %1$I$$,attname)
            ELSE quote_ident(attname)
          END, ', ' ORDER BY attnum),
          string_agg(format('t.%I',attname) ||
            CASE WHEN attcollation <> 0 THEN ' COLLATE "C"' ELSE '' END,
            ', ' ORDER BY array_position(i.indkey::smallint[],attnum))
            FILTER (WHERE attnum = ANY(i.indkey))
        FROM pg_catalog.pg_attribute a
        JOIN pg_catalog.pg_index i ON i.indrelid=a.attrelid AND i.indisprimary
        WHERE a.attrelid=to_regclass($1) AND attnum>0 AND NOT attisdropped
        "#,
    )
    .bind(table)
    .fetch_one(&mut *db)
    .await?;
    let sql = format!(
        "SELECT COALESCE(string_agg(row_to_json(r)::text, ','), '')
        FROM (SELECT {columns} FROM {table} t {filter} ORDER BY {keys}) r"
    );
    let mut query = sqlx::query_scalar(AssertSqlSafe(sql));
    if !filter.is_empty() {
        query = query.bind(run);
    }
    query.fetch_one(db).await
}
