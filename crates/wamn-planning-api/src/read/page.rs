use std::collections::BTreeMap;

use axum::{
    extract::{Path, Request, rejection::PathRejection},
    http::StatusCode,
    response::Response,
};
use serde_json::Value;
use sqlx::{Arguments, AssertSqlSafe, PgConnection, PgPool, postgres::PgArguments};
use uuid::Uuid;

use crate::readable::{CLAIM, FIRM_FIELDS, FIRM_STATUS, FIRM_STATUSES};

use super::{
    Column, Error, ExportTimeout, Tables, columns, export, invalid, json,
    parameters::{names, parameters},
    primary_key, rows, snapshot, table_source,
};

pub(super) async fn read(
    pool: PgPool,
    tables: &Tables,
    path: Result<Path<String>, PathRejection>,
    request: Request,
    export: Option<ExportTimeout>,
) -> Result<Response, Error> {
    let Path(table) = path.map_err(|_| invalid("table"))?;
    let table = table.as_str();
    let result = tables.results.contains(&table) || tables.details.contains(&table);
    if !result && !tables.whole.contains(&table) {
        return Err(Error::new(StatusCode::NOT_FOUND, "Unknown table."));
    }
    let mut params = parameters(request).await?;
    let selected = if export.is_some() {
        for key in ["limit", "offset", "group_by"] {
            if params.contains_key(key) {
                return Err(invalid(key));
            }
        }
        names(params.remove("columns"), "columns")?
    } else {
        None
    };
    let group = params.remove("group_by");
    let sort = names(params.remove("sort"), "sort")?;
    let (default, max) = if group.is_some() {
        (1000, 10000)
    } else {
        (100, 1000)
    };
    let limit = number(params.remove("limit"), "limit", default, 1, max)?;
    let offset = number(params.remove("offset"), "offset", 0, 0, i64::MAX)?;
    let mut tx = snapshot(&pool).await?;
    let mut args = PgArguments::default();
    let mut filters = Vec::new();
    let run = if result {
        let requested = params
            .remove("run")
            .map(|v| uuid::Uuid::parse_str(v.as_str().unwrap_or_default()))
            .transpose()
            .map_err(|_| invalid("run"))?;
        if requested.is_none() && !tables.published {
            return Err(invalid("run"));
        }
        let run = tables.run(&mut tx, requested).await?;
        args.add(run).map_err(Error::from_source)?;
        filters.push(tables.run_filter(table));
        run
    } else {
        None
    };
    let planned_page = table == "mrp_planned_order" && group.is_none();
    let (source, fields) = filtered(
        &mut tx,
        table,
        params,
        filters,
        group.as_ref().and_then(Value::as_str),
        &mut args,
    )
    .await?;
    let (source, fields, keys) = if let Some(group) = group {
        grouped(
            &source,
            &fields,
            group.as_str().unwrap_or_default(),
            result && tables.prefix == "sched",
        )?
    } else {
        let keys = primary_key(&fields);
        (format!("SELECT * FROM {source}"), fields, keys)
    };
    let mut joins = Vec::new();
    let order = ordering(table, sort.as_deref(), &fields, keys, &mut joins)?;
    if let Some(ExportTimeout(timeout)) = export {
        let (header, output) = export::projection(table, &fields, selected.as_deref(), &mut joins)?;
        let sql = format!(
            "SELECT {output} FROM ({source}) t {} {order}",
            joins.join(" ")
        );
        return export::download(tx, table, run, header, sql, args, timeout).await;
    }
    let order = format!("{} {order}", joins.join(" "));
    let count = format!("SELECT count(*) FROM ({source}) t");
    let total: i64 = sqlx::query_scalar_with(AssertSqlSafe(count), args.clone())
        .fetch_one(&mut *tx)
        .await?;
    args.add(limit).map_err(Error::from_source)?;
    args.add(offset).map_err(Error::from_source)?;
    let source = format!(
        "({source}) t {order} LIMIT ${} OFFSET ${}",
        args.len() - 1,
        args.len()
    );
    let mut fields = fields;
    let source = if planned_page {
        planned_orders(&source, &mut fields)
    } else {
        source
    };
    let page = rows(&mut tx, &fields, &source, args).await?;
    tx.commit().await?;
    Ok(json(format!(r#"{{"rows":[{page}],"total":{total}}}"#)))
}

// Number the limited rows before joining the labels. A hash join can reorder them.
fn planned_orders(page: &str, fields: &mut Vec<Column>) -> String {
    let mut joins = Vec::new();
    let mut labels = String::new();
    for &(name, expr, needed) in FIRM_FIELDS {
        super::add_joins(&mut joins, needed);
        let column = Column {
            name: name.into(),
            ty: if name.ends_with(".id") {
                "uuid"
            } else {
                "text"
            }
            .into(),
            key: None,
        };
        labels.push_str(&format!(",{expr} AS {}", column.quoted()));
        fields.push(column);
    }
    format!(
        "(SELECT t.*{labels} FROM
            (SELECT p.*, row_number() OVER () AS position FROM (SELECT t.* FROM {page}) p) t
            {}) t ORDER BY t.position",
        joins.join(" ")
    )
}

#[derive(Clone, Copy)]
pub(crate) enum OrderTable {
    Planned,
    Firm,
}

pub(crate) async fn order_ids(
    pool: &PgPool,
    orders: OrderTable,
    run: Option<Uuid>,
    filters: super::parameters::Members,
    after: Option<Uuid>,
    limit: usize,
) -> Result<(Vec<Uuid>, usize), Error> {
    let (table, run_column) = match orders {
        OrderTable::Planned => ("mrp_planned_order", "mrp_run_id"),
        OrderTable::Firm => ("mrp_firm_planned_order", "origin_run_id"),
    };
    if matches!(orders, OrderTable::Planned) && run.is_none() {
        return Err(invalid("run"));
    }
    let params = filters.filters()?;
    let mut tx = snapshot(pool).await?;
    let mut args = PgArguments::default();
    let mut conditions = Vec::new();
    if let Some(id) = run {
        // Firm orders retain their origin IDs even after the run leaves the ledger.
        if matches!(orders, OrderTable::Planned) {
            super::MRP.run(&mut tx, Some(id)).await?;
        }
        args.add(id).map_err(Error::from_source)?;
        conditions.push(format!("{run_column}=$1"));
    }
    if let Some(id) = after {
        args.add(id).map_err(Error::from_source)?;
        conditions.push(format!("id > ${}", args.len()));
    }
    let (source, _) = filtered(&mut tx, table, params, conditions, None, &mut args).await?;
    // Count before LIMIT, in the same statement that selects the part.
    args.add(i64::try_from(limit).map_err(Error::from_source)?)
        .map_err(Error::from_source)?;
    let sql = format!(
        "SELECT id, count(*) OVER () FROM {source} ORDER BY id LIMIT ${}",
        args.len()
    );
    let rows: Vec<(Uuid, i64)> = sqlx::query_as_with(AssertSqlSafe(sql), args)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let total = rows.first().map_or(0, |row| row.1);
    let remaining = usize::try_from(total).map_err(Error::from_source)? - rows.len();
    Ok((rows.into_iter().map(|row| row.0).collect(), remaining))
}

/// Returns the rows of a table that its page shows with these filters, as the text after FROM.
///
/// The caller runs it with the arguments in the same transaction.
pub(crate) async fn matching(
    db: &mut PgConnection,
    table: &str,
    filters: BTreeMap<String, Value>,
) -> Result<(String, PgArguments), Error> {
    let mut args = PgArguments::default();
    let (rows, _) = filtered(db, table, filters, Vec::new(), None, &mut args).await?;
    Ok((rows, args))
}

async fn filtered(
    db: &mut PgConnection,
    table: &str,
    mut params: BTreeMap<String, Value>,
    mut filters: Vec<String>,
    group: Option<&str>,
    args: &mut PgArguments,
) -> Result<(String, Vec<Column>), Error> {
    let search = params.remove("search");
    let search_in = names(params.remove("search_in"), "search_in")?;
    let mut fields = columns(db, table).await?;
    let mut source = table_source(table, &fields);
    if table == "mrp_planned_order" {
        let status = params.remove("firm_status");
        let by_status = group.is_some_and(|g| g.split(',').any(|name| name == "firm_status"));
        if by_status || status.is_some() {
            source = firm_source(status, by_status, &mut fields, args)?;
        }
    }
    for (name, value) in params {
        filters.push(filter(db, &fields, &name, value, args).await?);
    }
    if !filters.is_empty() {
        source.push_str(" WHERE ");
        source.push_str(&filters.join(" AND "));
    }
    if let Some(value) = search {
        let term = value
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('\0'))
            .ok_or_else(|| invalid("search"))?;
        source = searched(table, &fields, source, term, search_in.as_deref(), args)?;
    } else if search_in.is_some() {
        return Err(invalid("search_in"));
    }
    Ok((source, fields))
}

// Scope the join so id and other raw filters stay unambiguous. Only grouping
// needs the computed column in the source, never a default CSV export.
fn firm_source(
    status: Option<Value>,
    by_status: bool,
    fields: &mut Vec<Column>,
    args: &mut PgArguments,
) -> Result<String, Error> {
    let mut select = "SELECT t.*".to_owned();
    if by_status {
        select.push_str(&format!(", {FIRM_STATUS} AS firm_status"));
        fields.push(Column {
            name: "firm_status".into(),
            ty: "text".into(),
            key: None,
        });
    }
    select.push_str(&format!(" FROM mrp_planned_order t {CLAIM}"));
    if let Some(value) = status {
        let list = match value {
            Value::Array(list) => list,
            scalar => vec![scalar],
        };
        let mut values = Vec::new();
        for v in &list {
            let Some(s) = v.as_str().filter(|s| FIRM_STATUSES.contains(s)) else {
                return Err(invalid("firm_status"));
            };
            values.push(s);
        }
        args.add(values).map_err(Error::from_source)?;
        select.push_str(&format!(
            " WHERE {FIRM_STATUS} = ANY(${}::text[])",
            args.len()
        ));
    }
    Ok(format!("({select})"))
}

// Keep joins inside the search so groups, counts and pages see the same raw rows.
// Raw filters run in their own scope to keep unqualified column names unambiguous.
fn searched(
    table: &str,
    fields: &[Column],
    source: String,
    term: &str,
    search_in: Option<&str>,
    args: &mut PgArguments,
) -> Result<String, Error> {
    let raw = |name: &str| fields.iter().find(|c| c.ty == "text" && c.name == name);
    let mut joins = Vec::new();
    let mut expressions = Vec::new();
    if let Some(list) = search_in {
        let readable = crate::readable::sort_fields(table, fields.iter().map(|c| c.name.as_str()));
        for name in list.split(',') {
            let expr = if let Some(c) = raw(name) {
                format!("t.{}", c.quoted())
            } else {
                super::readable_expression(&readable, name, &mut joins)
                    .filter(|_| crate::readable::is_text(name))
                    .ok_or_else(|| invalid("search_in"))?
                    .to_owned()
            };
            if !expressions.contains(&expr) {
                expressions.push(expr);
            }
        }
    } else {
        for name in ["number", "code", "name"] {
            if let Some(c) = raw(name) {
                expressions.push(format!("t.{}", c.quoted()));
            }
        }
        if expressions.is_empty() {
            return Err(Error::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Specify search_in for a table without number, code or name.",
            ));
        }
    }
    args.add(term).map_err(Error::from_source)?;
    let tests = expressions
        .iter()
        .map(|expr| format!("strpos(lower({expr}), lower(${}::text)) > 0", args.len()))
        .collect::<Vec<_>>()
        .join(" OR ");
    Ok(format!(
        "(SELECT t.* FROM (SELECT * FROM {source}) t {} WHERE {tests})",
        joins.join(" ")
    ))
}

fn number(
    value: Option<Value>,
    name: &str,
    default: i64,
    min: i64,
    max: i64,
) -> Result<i64, Error> {
    let Some(value) = value else {
        return Ok(default);
    };
    value
        .as_str()
        .unwrap_or_default()
        .parse()
        .ok()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| invalid(name))
}

impl Column {
    fn numeric(&self) -> bool {
        matches!(
            self.base_type(),
            "smallint" | "integer" | "bigint" | "numeric"
        )
    }

    fn temporal(&self) -> bool {
        matches!(self.ty.as_str(), "date" | "timestamp with time zone")
    }
}

async fn filter(
    db: &mut PgConnection,
    fields: &[Column],
    name: &str,
    value: Value,
    args: &mut PgArguments,
) -> Result<String, Error> {
    let find = |name: &str| fields.iter().find(|c| c.name == name);
    let (column, op) = if let Some(c) = find(name) {
        (c, "=")
    } else if let Some(c) = name.strip_suffix("_from").and_then(find) {
        (c, ">=")
    } else if let Some(c) = name.strip_suffix("_to").and_then(find) {
        (c, "<=")
    } else {
        return Err(invalid(name));
    };
    if op != "=" && !column.numeric() && !column.temporal() && column.ty != "time without time zone"
    {
        return Err(invalid(name));
    }
    let c = column.quoted();
    let ty = column.base_type();
    let list = match value {
        Value::Array(values) if op == "=" => values,
        v => vec![v],
    };
    if list.is_empty() {
        return Ok("FALSE".into());
    }
    let mut tests = Vec::new();
    let mut values = Vec::new();
    for v in list {
        match v {
            Value::Null if op == "=" => {
                if tests.is_empty() {
                    tests.push(format!("{c} IS NULL"));
                }
            }
            Value::String(s) if !s.contains('\0') => values.push(s),
            Value::Number(_) | Value::Bool(_) => values.push(v.to_string()),
            _ => return Err(invalid(name)),
        }
    }
    if !values.is_empty() {
        // Validate just the inputs. Errors from the read itself stay database errors.
        let valid: bool = sqlx::query_scalar(
            "SELECT bool_and(pg_input_is_valid(v,$2) AND pg_input_is_valid(v,$3))
             FROM unnest($1::text[]) v",
        )
        .bind(&values)
        .bind(&column.ty)
        .bind(ty)
        .fetch_one(&mut *db)
        .await?;
        if !valid {
            return Err(invalid(name));
        }
        // Resolve relative dates and zone-free timestamps before CSV changes the zone.
        if column.temporal() {
            let sql = format!("SELECT v::{ty}::text FROM unnest($1::text[]) v");
            values = sqlx::query_scalar(AssertSqlSafe(sql))
                .bind(&values)
                .fetch_all(&mut *db)
                .await?;
        }
        if values.len() == 1 {
            args.add(&values[0]).map_err(Error::from_source)?;
            tests.push(format!("{c} {op} ${}::text::{ty}", args.len()));
        } else if ty == "uuid" {
            let ids: Vec<uuid::Uuid> = sqlx::query_scalar("SELECT $1::text[]::uuid[]")
                .bind(&values)
                .fetch_one(db)
                .await?;
            args.add(ids).map_err(Error::from_source)?;
            tests.push(format!("{c} = ANY(${}::uuid[])", args.len()));
        } else {
            args.add(values).map_err(Error::from_source)?;
            tests.push(format!("{c} = ANY(${}::text[]::{ty}[])", args.len()));
        }
    }
    Ok(format!("({})", tests.join(" OR ")))
}

fn grouped(
    source: &str,
    fields: &[Column],
    group: &str,
    schedule: bool,
) -> Result<(String, Vec<Column>, Vec<String>), Error> {
    let mut output = Vec::<Column>::new();
    let mut select = Vec::new();
    let mut keys = Vec::new();
    if !group.is_empty() {
        for part in group.split(',') {
            let (name, day) = match part.strip_suffix(":day") {
                Some(name) => (name, true),
                None => (part, false),
            };
            let mut column = fields
                .iter()
                .find(|c| c.name == name)
                .ok_or_else(|| invalid("group_by"))?
                .clone();
            if output.iter().any(|c| c.name == name) {
                return Err(invalid("group_by"));
            }
            let c = column.quoted();
            if day {
                if !schedule || column.ty != "timestamp with time zone" {
                    return Err(invalid("group_by"));
                }
                column.ty = "date".into();
                select.push(format!("({c} AT TIME ZONE (SELECT planning_timezone FROM sched_run WHERE id=$1))::date AS {c}"));
            } else {
                select.push(c);
            }
            keys.push(column.sort());
            output.push(column);
        }
    }
    // Group by position so :day uses the date expression, even with the same alias.
    let positions = (1..=keys.len())
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",");
    select.push("count(*) AS \"count\"".into());
    output.push(Column {
        name: "count".into(),
        ty: "bigint".into(),
        key: None,
    });
    for field in fields {
        if output.iter().any(|c| c.name == field.name) {
            continue;
        }
        let functions: &[&str] = if field.numeric() {
            &["sum"]
        } else if field.temporal() {
            &["min", "max"]
        } else {
            &[]
        };
        for function in functions {
            let sum = *function == "sum";
            let column = Column {
                name: format!("{function}_{}", field.name),
                ty: if sum {
                    "numeric".into()
                } else {
                    field.ty.clone()
                },
                key: None,
            };
            let cast = if sum { "::numeric" } else { "" };
            select.push(format!(
                "{function}({}){cast} AS {}",
                field.quoted(),
                column.quoted()
            ));
            output.push(column);
        }
    }
    let mut sql = format!("SELECT {} FROM {source}", select.join(","));
    if !keys.is_empty() {
        sql.push_str(&format!(" GROUP BY {positions}"));
    }
    Ok((sql, output, keys))
}

fn ordering(
    table: &str,
    sort: Option<&str>,
    fields: &[Column],
    keys: Vec<String>,
    joins: &mut Vec<&'static str>,
) -> Result<String, Error> {
    let mut order = Vec::new();
    let mut sql = String::new();
    if let Some(sort) = sort {
        let readable = crate::readable::sort_fields(table, fields.iter().map(|c| c.name.as_str()));
        for part in sort.split(',') {
            let (name, direction) = match part.strip_prefix('-') {
                Some(name) => (name, "DESC"),
                None => (part, "ASC"),
            };
            let key = if let Some(column) = fields.iter().find(|c| c.name == name) {
                column.sort()
            } else {
                let expr = super::readable_expression(&readable, name, joins)
                    .ok_or_else(|| invalid("sort"))?;
                if crate::readable::is_text(name) {
                    format!(r#"{expr} COLLATE "C""#)
                } else {
                    expr.to_owned()
                }
            };
            order.push(format!("{key} {direction} NULLS LAST"));
        }
    }
    order.extend(keys);
    if !order.is_empty() {
        sql.push_str(&format!(" ORDER BY {}", order.join(",")));
    }
    Ok(sql)
}
