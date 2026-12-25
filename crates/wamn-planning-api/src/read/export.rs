use std::time::Duration;

use axum::{
    body::Body,
    http::header,
    response::{IntoResponse, Response},
};
use futures_util::stream;
use sqlx::{AssertSqlSafe, Postgres, Row, Transaction, postgres::PgArguments};
use tokio::sync::mpsc::{self, error::SendTimeoutError};
use uuid::Uuid;

use super::{Column, Error, invalid};
use crate::{readable, tables};

pub(super) fn projection(
    table: &str,
    fields: &[Column],
    selected: Option<&str>,
    joins: &mut Vec<&'static str>,
) -> Result<(Vec<String>, String), Error> {
    let mut extra = readable::fields(table);
    if table == "mrp_planned_order" && selected.is_some() {
        extra.extend_from_slice(readable::FIRM_FIELDS);
    }
    let names: Vec<_> = match selected {
        Some(list) => list.split(',').collect(),
        None => fields
            .iter()
            .map(|c| c.name.as_str())
            .chain(extra.iter().map(|c| c.0))
            .collect(),
    };
    let mut header = Vec::new();
    let mut expressions = Vec::new();
    for name in names {
        if header.iter().any(|n| n == name) {
            return Err(invalid("columns"));
        }
        let (expr, ty) = if let Some(c) = fields.iter().find(|c| c.name == name) {
            (format!("t.{}", c.quoted()), c.base_type())
        } else {
            let expr = super::readable_expression(&extra, name, joins)
                .ok_or_else(|| invalid("columns"))?;
            let ty = match name {
                _ if table == "mrp_planned_order" && name.ends_with(".id") => "uuid",
                "requirement.need_date" => "date",
                "operation_schedule.line_number" => "integer",
                _ => "text",
            };
            (expr.to_owned(), ty)
        };
        header.push(name.to_owned());
        expressions.push(cell(table, &expr, ty));
    }
    Ok((header, expressions.join(",")))
}

fn cell(table: &str, c: &str, ty: &str) -> String {
    match ty {
        "text" => format!(r"CASE WHEN left({c},1) IN ('=','+','-','@',E'\t',E'\r')
                              THEN '''' || {c} ELSE {c} END"),
        "numeric" => format!("trim_scale({c})::text"),
        "date" => format!("CASE WHEN NOT isfinite({c}) THEN {c}::text
                           WHEN extract(year FROM {c}) BETWEEN 1 AND 9999 THEN to_char({c},'YYYY/MM/DD')
                           ELSE replace({c}::text,'-','/') END"),
        "timestamp with time zone" => {
            // PostgreSQL's TZ uses the session zone. Set it locally for this transaction.
            let zone = match table {
                "sched_run" => "set_config('TimeZone',t.planning_timezone,true)",
                _ if tables::SCHEDULING_RESULTS.contains(&table)
                    || tables::SCHEDULING_DETAILS.contains(&table) =>
                    "(SELECT set_config('TimeZone',planning_timezone,true) FROM sched_run WHERE id=$1)",
                _ => "(SELECT set_config('TimeZone',timezone,true) FROM system_setting)",
            };
            format!("CASE WHEN {zone} IS NOT NULL AND isfinite({c}) THEN
                       CASE WHEN extract(year FROM {c}) BETWEEN 1 AND 9999 THEN to_char({c},'YYYY/MM/DD HH24:MI TZ')
                       ELSE replace(split_part({c}::text,' ',1),'-','/') || substr({c}::text,strpos({c}::text,' ')) END
                     ELSE {c}::text END")
        }
        _ => format!("{c}::text"),
    }
}

pub(super) async fn download(
    mut tx: Transaction<'static, Postgres>,
    table: &str,
    run: Option<Uuid>,
    names: Vec<String>,
    sql: String,
    args: PgArguments,
    timeout: Duration,
) -> Result<Response, Error> {
    let declare = format!("DECLARE export_rows NO SCROLL CURSOR FOR {sql}");
    sqlx::query_with(AssertSqlSafe(declare), args)
        .persistent(false)
        .execute(&mut *tx)
        .await?;
    let mut writer = csv::Writer::from_writer(Vec::new());
    writer.write_record(names).map_err(Error::from_source)?;
    let header = writer.into_inner().map_err(Error::from_source)?;
    let (sender, receiver) = mpsc::channel(1);
    let task = tokio::spawn(send_rows(tx, sender, header, timeout));
    // The task reports errors separately so a full channel cannot hide a failure.
    let chunks = stream::try_unfold((receiver, task), |(mut receiver, task)| async move {
        if let Some(bytes) = receiver.recv().await {
            return Ok::<_, axum::BoxError>(Some((bytes, (receiver, task))));
        }
        task.await??;
        Ok(None)
    });
    let filename = match run {
        Some(id) => format!("{table}-{id}.csv"),
        None => format!("{table}.csv"),
    };
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        Body::from_stream(chunks),
    )
        .into_response())
}

async fn send_rows(
    mut tx: Transaction<'static, Postgres>,
    sender: mpsc::Sender<Vec<u8>>,
    mut chunk: Vec<u8>,
    timeout: Duration,
) -> Result<(), axum::BoxError> {
    loop {
        match sender.send_timeout(chunk, timeout).await {
            Ok(()) if !sender.is_closed() => {}
            Err(SendTimeoutError::Timeout(_)) => {
                tx.rollback().await?;
                return Err("The CSV download stalled.".into());
            }
            _ => return Ok(tx.rollback().await?),
        }
        let rows = sqlx::query("FETCH FORWARD 512 FROM export_rows")
            .persistent(false)
            .fetch_all(&mut *tx)
            .await?;
        if rows.is_empty() {
            tx.commit().await?;
            return Ok(());
        }
        let mut writer = csv::Writer::from_writer(Vec::new());
        for row in rows {
            for index in 0..row.len() {
                writer.write_field(row.try_get::<Option<&str>, _>(index)?.unwrap_or_default())?;
            }
            writer.write_record(None::<&str>)?;
        }
        chunk = writer.into_inner()?;
    }
}
