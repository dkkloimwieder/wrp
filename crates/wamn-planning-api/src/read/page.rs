use axum::{
    extract::{Path, Request, rejection::PathRejection},
    http::StatusCode,
    response::Response,
};
use serde_json::Value;
use sqlx::{Arguments, AssertSqlSafe, PgConnection, PgPool, postgres::PgArguments};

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
    let result = tables.results.contains(&table);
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
        let run = tables.run(&mut tx, requested).await?;
        args.add(run).map_err(Error::from_source)?;
        filters.push(tables.run_filter(table));
        run
    } else {
        None
    };
    let fields = columns(&mut tx, table).await?;
    for (name, value) in params {
        filters.push(filter(&mut tx, &fields, &name, value, &mut args).await?);
    }
    // The path matched a table in the fixed list. Column names come from its catalog.
    let mut source = table_source(table, &fields);
    if !filters.is_empty() {
        source.push_str(" WHERE ");
        source.push_str(&filters.join(" AND "));
    }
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
    let order = ordering(sort.as_deref(), &fields, keys, &mut joins)?;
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
    let page = rows(&mut tx, &fields, &source, args).await?;
    tx.commit().await?;
    Ok(json(format!(r#"{{"rows":[{page}],"total":{total}}}"#)))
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
    if op != "=" && !column.numeric() && !column.temporal() {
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
    sort: Option<&str>,
    fields: &[Column],
    keys: Vec<String>,
    joins: &mut Vec<&'static str>,
) -> Result<String, Error> {
    let mut order = Vec::new();
    let mut sql = String::new();
    if let Some(sort) = sort {
        for part in sort.split(',') {
            let (name, direction) = match part.strip_prefix('-') {
                Some(name) => (name, "DESC"),
                None => (part, "ASC"),
            };
            let key = if name == "item.number" && fields.iter().any(|c| c.name == "item_id") {
                if joins.is_empty() {
                    joins.push(crate::readable::ITEM);
                }
                r#"i."number" COLLATE "C""#.into()
            } else {
                fields
                    .iter()
                    .find(|c| c.name == name)
                    .ok_or_else(|| invalid("sort"))?
                    .sort()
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
