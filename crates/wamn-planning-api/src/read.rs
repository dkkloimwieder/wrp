mod export;
mod page;
mod parameters;

pub(crate) use page::{OrderTable, matching, order_ids};
pub(crate) use parameters::Members;

use axum::{
    Extension,
    extract::{Path, Query, Request, State, rejection::PathRejection},
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use sqlx::{
    Arguments, AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction, postgres::PgArguments,
};
use uuid::Uuid;

use crate::{error::Error, tables};

// A whole run can exceed PostgreSQL's 1 GB string limit and exhaust browser memory.
pub(crate) const RUN_ROW_LIMIT: i64 = 500_000;

/// Longest path of a sale in one answer.
const PATH_STEPS: i32 = 1_000;

#[derive(Clone, Copy, Debug)]
pub(crate) struct RunLimit(pub i64);

#[derive(Clone, Copy, Debug)]
pub(crate) struct ExportTimeout(pub std::time::Duration);

struct Tables {
    whole: &'static [&'static str],
    results: &'static [&'static str],
    /// Results that only the reads of one table return.
    details: &'static [&'static str],
    prefix: &'static str,
    path: &'static str,
    /// Whether a published run answers a read without a run ID.
    published: bool,
}

const CATALOG: Tables = Tables {
    whole: tables::CATALOG,
    results: &[],
    details: &[],
    prefix: "catalog",
    path: "/api/catalog",
    published: false,
};
const OPERATIONS: Tables = Tables {
    whole: tables::OPERATIONS,
    results: &[],
    details: &[],
    prefix: "operations",
    path: "/api/operations",
    published: false,
};
const MRP: Tables = Tables {
    whole: tables::MRP,
    results: tables::MRP_RESULTS,
    details: &[],
    prefix: "mrp",
    path: "/api/mrp",
    published: true,
};
const SCHEDULING: Tables = Tables {
    whole: tables::SCHEDULING_INPUTS,
    results: tables::SCHEDULING_RESULTS,
    details: tables::SCHEDULING_DETAILS,
    prefix: "sched",
    path: "/api/scheduling",
    published: true,
};
const SIMULATION: Tables = Tables {
    whole: &[],
    results: tables::SIMULATION_RESULTS,
    details: &[],
    prefix: "sim",
    path: "/api/simulation",
    published: false,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Parameters {
    run: Option<String>,
}

pub(crate) async fn catalog(State(pool): State<PgPool>, uri: Uri) -> Result<Response, Error> {
    read(pool, uri, tables::CATALOG, None).await
}

pub(crate) async fn operations(State(pool): State<PgPool>, uri: Uri) -> Result<Response, Error> {
    read(pool, uri, tables::OPERATIONS, None).await
}

pub(crate) async fn mrp(
    State(pool): State<PgPool>,
    uri: Uri,
    Extension(limit): Extension<RunLimit>,
) -> Result<Response, Error> {
    read(pool, uri, MRP.whole, Some((&MRP, limit.0))).await
}

pub(crate) async fn scheduling(
    State(pool): State<PgPool>,
    uri: Uri,
    Extension(limit): Extension<RunLimit>,
) -> Result<Response, Error> {
    read(pool, uri, SCHEDULING.whole, Some((&SCHEDULING, limit.0))).await
}

/// Selects a finished schedule, by default the published one.
async fn finished_schedule(db: &mut PgConnection, requested: Option<Uuid>) -> Result<Uuid, Error> {
    let run = SCHEDULING
        .run(&mut *db, requested)
        .await?
        .ok_or_else(|| Error::new(StatusCode::CONFLICT, "No schedule is published."))?;
    if let Some(status) = sqlx::query_scalar::<_, String>(
        "SELECT status FROM sched_run WHERE id=$1 AND status IN ('running','failed')",
    )
    .bind(run)
    .fetch_optional(db)
    .await?
    {
        return Err(Error::new(
            StatusCode::CONFLICT,
            format!("The scheduling run has status '{status}'."),
        ));
    }
    Ok(run)
}

pub(crate) async fn scheduling_summary(
    State(pool): State<PgPool>,
    uri: Uri,
) -> Result<Response, Error> {
    let requested = requested_run(&uri, true)?;
    let mut tx = snapshot(&pool).await?;
    let run = finished_schedule(&mut tx, requested).await?;
    let body = sqlx::query_scalar(concat!(
        include_str!("read/summary_dates.sql"),
        include_str!("../../wamn-mrp/src/extract/day_starts.sql"),
        include_str!("read/summary.sql")
    ))
    .bind(run)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(json(body))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathParameters {
    run: Option<String>,
    sale: String,
}

/// Returns the steps from a sale back along the holders of its schedule.
pub(crate) async fn scheduling_path(
    State(pool): State<PgPool>,
    uri: Uri,
) -> Result<Response, Error> {
    let invalid_query = || Error::new(StatusCode::BAD_REQUEST, "Invalid query parameters.");
    let Query(params) = Query::<PathParameters>::try_from_uri(&uri).map_err(|_| invalid_query())?;
    let id = |text: &str| Uuid::parse_str(text).map_err(|_| invalid_query());
    let sale = id(&params.sale)?;
    let requested = params.run.as_deref().map(id).transpose()?;
    let mut tx = snapshot(&pool).await?;
    let run = finished_schedule(&mut tx, requested).await?;
    let explained: bool = sqlx::query_scalar("SELECT explained FROM sched_run WHERE id=$1")
        .bind(run)
        .fetch_one(&mut *tx)
        .await?;
    if !explained {
        return Err(Error::new(
            StatusCode::CONFLICT,
            "The scheduling run has no explanation.",
        ));
    }
    let body = sqlx::query_scalar(include_str!("read/path.sql"))
        .bind(run)
        .bind(sale)
        .bind(PATH_STEPS)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "Unknown sale."))?;
    tx.commit().await?;
    Ok(json(body))
}

pub(crate) async fn catalog_table(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Result<Response, Error> {
    page::read(pool, &CATALOG, path, request, None).await
}

pub(crate) async fn operations_table(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Result<Response, Error> {
    page::read(pool, &OPERATIONS, path, request, None).await
}

pub(crate) async fn mrp_table(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Result<Response, Error> {
    page::read(pool, &MRP, path, request, None).await
}

pub(crate) async fn scheduling_table(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Result<Response, Error> {
    page::read(pool, &SCHEDULING, path, request, None).await
}

pub(crate) async fn simulation_table(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Result<Response, Error> {
    page::read(pool, &SIMULATION, path, request, None).await
}

pub(crate) async fn mrp_export(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    Extension(timeout): Extension<ExportTimeout>,
    request: Request,
) -> Result<Response, Error> {
    page::read(pool, &MRP, path, request, Some(timeout)).await
}

pub(crate) async fn scheduling_export(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    Extension(timeout): Extension<ExportTimeout>,
    request: Request,
) -> Result<Response, Error> {
    page::read(pool, &SCHEDULING, path, request, Some(timeout)).await
}

async fn snapshot(pool: &PgPool) -> sqlx::Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

fn invalid(name: &str) -> Error {
    Error::new(
        StatusCode::BAD_REQUEST,
        format!("Invalid parameter {name}."),
    )
}

// Sorting and CSV projection can request the same join more than once.
fn readable_expression(
    fields: &[crate::readable::Field],
    name: &str,
    joins: &mut Vec<&'static str>,
) -> Option<&'static str> {
    let &(_, expr, needed) = fields.iter().find(|field| field.0 == name)?;
    add_joins(joins, needed);
    Some(expr)
}

fn add_joins(joins: &mut Vec<&'static str>, needed: &[&'static str]) {
    for &join in needed {
        if !joins.contains(&join) {
            joins.push(join);
        }
    }
}

impl Tables {
    async fn run(
        &self,
        db: &mut PgConnection,
        requested: Option<Uuid>,
    ) -> Result<Option<Uuid>, Error> {
        let prefix = self.prefix;
        if let Some(id) = requested {
            let sql = format!("SELECT id FROM {prefix}_run WHERE id=$1");
            let found = sqlx::query_scalar(AssertSqlSafe(sql))
                .bind(id)
                .fetch_optional(db)
                .await?;
            if found.is_none() {
                return Err(Error::new(StatusCode::NOT_FOUND, "Unknown run."));
            }
            Ok(found)
        } else {
            let sql = format!("SELECT authoritative_run_id FROM {prefix}_planning_control");
            Ok(sqlx::query_scalar(AssertSqlSafe(sql)).fetch_one(db).await?)
        }
    }

    fn run_filter(&self, table: &str) -> String {
        if tables::SIMULATION_RESULTS.contains(&table) {
            "sim_run_id=$1 AND EXISTS (SELECT FROM sim_run WHERE id=$1 AND status='completed')"
                .into()
        } else if table == "sched_capacity_load_capability" {
            "capacity_load_id IN (SELECT id FROM sched_capacity_load WHERE sched_run_id=$1)".into()
        } else {
            format!("{}_run_id=$1", self.prefix)
        }
    }

    async fn check_size(&self, db: &mut PgConnection, run: Uuid, limit: i64) -> Result<(), Error> {
        let parts = self
            .results
            .iter()
            .map(|table| format!("SELECT 1 FROM {table} WHERE {}", self.run_filter(table)))
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        let sql = format!("SELECT EXISTS (SELECT 1 FROM ({parts}) r OFFSET $2 LIMIT 1)");
        if sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(run)
            .bind(limit)
            .fetch_one(db)
            .await?
        {
            return Err(Error::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "This run has more than {limit} rows. Read its tables with {}/table/{{table}}.",
                    self.path
                ),
            ));
        }
        Ok(())
    }
}

fn requested_run(uri: &Uri, accepts_run: bool) -> Result<Option<Uuid>, Error> {
    let invalid_query = || Error::new(StatusCode::BAD_REQUEST, "Invalid query parameters.");
    let Query(params) = Query::<Parameters>::try_from_uri(uri).map_err(|_| invalid_query())?;
    match params.run {
        Some(_) if !accepts_run => Err(invalid_query()),
        Some(id) => Uuid::parse_str(&id).map(Some).map_err(|_| invalid_query()),
        None => Ok(None),
    }
}

async fn read(
    pool: PgPool,
    uri: Uri,
    whole: &[&str],
    plan: Option<(&Tables, i64)>,
) -> Result<Response, Error> {
    let requested = requested_run(&uri, plan.is_some())?;
    let mut tx = snapshot(&pool).await?;
    let mut body = String::from("{");
    let mut sources = whole
        .iter()
        .map(|&table| (table, String::new(), PgArguments::default()))
        .collect::<Vec<_>>();
    if let Some((tables, limit)) = plan {
        let run = tables.run(&mut tx, requested).await?;
        if let Some(id) = run {
            tables.check_size(&mut tx, id, limit).await?;
        }
        for &table in tables.results {
            let mut args = PgArguments::default();
            args.add(run).map_err(Error::from_source)?;
            sources.push((table, format!("WHERE {}", tables.run_filter(table)), args));
        }
    }
    for (table, filter, args) in sources {
        if body.len() > 1 {
            body.push(',');
        }
        body.push_str(&format!("\"{table}\":["));
        let columns = columns(&mut tx, table).await?;
        let order = primary_key(&columns);
        let source = table_source(table, &columns);
        let source = format!("{source} t {filter} ORDER BY {}", order.join(","));
        body.push_str(&rows(&mut tx, &columns, &source, args).await?);
        body.push(']');
    }
    tx.commit().await?;
    body.push('}');
    Ok(json(body))
}

fn json(body: String) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

#[derive(sqlx::FromRow, Clone)]
struct Column {
    name: String,
    ty: String,
    key: Option<i32>,
}

impl Column {
    // Keep precision for validation. Compare without rounding the filter value.
    fn base_type(&self) -> &str {
        self.ty.split_once('(').map_or(&self.ty, |(base, _)| base)
    }

    fn quoted(&self) -> String {
        format!("\"{}\"", self.name.replace('"', "\"\""))
    }

    fn sort(&self) -> String {
        let column = self.quoted();
        if self.ty == "text" {
            format!(r#"t.{column} COLLATE "C""#)
        } else {
            format!("t.{column}")
        }
    }

    fn output(&self) -> String {
        let c = self.quoted();
        match self.base_type() {
            "numeric" => format!("trim_scale(t.{c})::text AS {c}"),
            "timestamp with time zone" => format!(
                r#"CASE WHEN isfinite(t.{c}) THEN
                to_char(t.{c} AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"')
                ELSE t.{c}::text END AS {c}"#
            ),
            _ => format!("t.{c}"),
        }
    }
}

async fn columns(db: &mut PgConnection, table: &str) -> sqlx::Result<Vec<Column>> {
    let mut fields: Vec<Column> = sqlx::query_as(
        "SELECT a.attname AS name, format_type(a.atttypid,a.atttypmod) AS ty,
                array_position(i.indkey::smallint[],a.attnum) AS key
         FROM pg_catalog.pg_attribute a
         JOIN pg_catalog.pg_index i ON i.indrelid=a.attrelid AND i.indisprimary
         WHERE a.attrelid=$1::text::regclass AND attnum>0 AND NOT attisdropped
         ORDER BY a.attnum",
    )
    .bind(table)
    .fetch_all(db)
    .await?;
    if tables::mrp_load(table) {
        for name in ["work_center.number", "work_center.name"] {
            fields.push(Column {
                name: name.into(),
                ty: "text".into(),
                key: None,
            });
        }
    }
    Ok(fields)
}

// Hide the backtrace before filtering, grouping, sorting or returning a run.
fn table_source(table: &str, columns: &[Column]) -> String {
    if tables::mrp_load(table) {
        return format!(
            r#"(SELECT l.*, wc.number AS "work_center.number", wc.name AS "work_center.name"
            FROM {table} l JOIN work_center wc ON wc.id=l.work_center_id)"#
        );
    }
    if !columns.iter().any(|c| c.name == "error_message") {
        return table.to_owned();
    }
    let fields = columns
        .iter()
        .map(|column| {
            let c = column.quoted();
            if column.name == "error_message" {
                format!(r"split_part({c}, E'\n', 1) AS {c}")
            } else {
                c
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("(SELECT {fields} FROM {table})")
}

fn primary_key(columns: &[Column]) -> Vec<String> {
    let mut keys: Vec<_> = columns.iter().filter(|c| c.key.is_some()).collect();
    keys.sort_by_key(|c| c.key);
    keys.into_iter().map(Column::sort).collect()
}

pub(crate) async fn returning(db: &mut PgConnection, table: &str) -> sqlx::Result<String> {
    Ok(projection(&columns(db, table).await?))
}

fn projection(columns: &[Column]) -> String {
    columns
        .iter()
        .map(Column::output)
        .collect::<Vec<_>>()
        .join(",")
}

async fn rows(
    db: &mut PgConnection,
    columns: &[Column],
    source: &str,
    args: PgArguments,
) -> sqlx::Result<String> {
    let output = projection(columns);
    let sql = format!(
        "SELECT COALESCE(string_agg(row_to_json(r)::text, ','), '')
        FROM (SELECT {output} FROM {source}) r"
    );
    sqlx::query_scalar_with(AssertSqlSafe(sql), args)
        .fetch_one(db)
        .await
}
