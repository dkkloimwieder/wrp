//! Forecast files use business numbers and the default demand pool.

use std::collections::HashMap;

use axum::{
    Json,
    extract::{Query, Request, State},
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use csv::StringRecord;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::{Error, error, import};

const COLUMNS: [&str; 6] = [
    "item",
    "site_location",
    "bucket_date",
    "quantity",
    "uom",
    "scenario",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filters {
    site: Option<String>,
    scenario: Option<String>,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

pub(crate) async fn export(State(pool): State<PgPool>, uri: Uri) -> Result<Response, Error> {
    let Query(filters) =
        Query::<Filters>::try_from_uri(&uri).map_err(|_| invalid("Invalid query parameters."))?;
    if filters
        .site
        .iter()
        .chain(&filters.scenario)
        .any(|s| s.contains('\0'))
    {
        return Err(invalid("Invalid query parameters."));
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    if let Some(site) = &filters.site {
        let found: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT FROM location WHERE site AND number=$1)")
                .bind(site)
                .fetch_one(&mut *tx)
                .await?;
        if !found {
            return Err(Error::new(StatusCode::NOT_FOUND, "Unknown site."));
        }
    }
    let rows: Vec<(String, String, String, String, String, String)> = sqlx::query_as(
        r#"SELECT i.number,l.number,to_char(f.bucket_date,'YYYY-MM-DD'),
                  trim_scale(f.quantity)::text,u.code,f.scenario
           FROM demand_forecast f
           JOIN item i ON i.id=f.item_id
           JOIN location l ON l.id=f.site_location_id
           JOIN unit_of_measure u ON u.id=f.uom_id
           WHERE f.demand_pool_id=default_demand_pool_id()
             AND ($1::text IS NULL OR l.number=$1)
             AND ($2::text IS NULL OR f.scenario=$2)
           ORDER BY i.number COLLATE "C",l.number COLLATE "C",f.scenario COLLATE "C",f.bucket_date"#,
    )
    .bind(filters.site)
    .bind(filters.scenario)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut file = csv::Writer::from_writer(Vec::new());
    file.write_record(COLUMNS).map_err(Error::from_source)?;
    for row in rows {
        file.serialize(row).map_err(Error::from_source)?;
    }
    let bytes = file
        .into_inner()
        .map_err(|error| Error::from_source(error.into_error()))?;
    Ok(([(header::CONTENT_TYPE, "text/csv; charset=utf-8")], bytes).into_response())
}

fn check_header(header: &StringRecord, line: usize) -> Result<(), Error> {
    for (index, name) in header.iter().enumerate() {
        if !COLUMNS.contains(&name) {
            return Err(invalid(format!("Unknown column '{name}' on line {line}.")));
        }
        if header.iter().take(index).any(|other| other == name) {
            return Err(invalid(format!("Repeated column '{name}' on line {line}.")));
        }
    }
    for name in &COLUMNS[..4] {
        if !header.iter().any(|column| column == *name) {
            return Err(invalid(format!("Missing column '{name}' on line {line}.")));
        }
    }
    Ok(())
}

struct Source {
    line: usize,
    default_uom: bool,
    unknown_item: bool,
    first: Option<usize>,
}

/// Gives each record of a CSV text to a function, with the line on which it starts.
///
/// An error of the function ends the read.
pub(crate) fn for_each_record(
    input: &str,
    mut each: impl FnMut(usize, &StringRecord) -> Result<(), Error>,
) -> Result<(), Error> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(input.as_bytes());
    let mut record = StringRecord::new();
    let mut start = 0;
    let mut line = 1;
    // The reader reports positions before blank lines and the LF in CRLF.
    // Count each break up to the first byte of the record.
    let mut breaks = input
        .match_indices(['\r', '\n'])
        .filter(|(offset, _)| !input[*offset..].starts_with("\r\n"))
        .peekable();
    while reader
        .read_record(&mut record)
        .map_err(|_| invalid("Invalid CSV record."))?
    {
        let end = usize::try_from(reader.position().byte()).map_err(Error::from_source)?;
        let content = input[start..end].trim_start_matches(['\r', '\n']);
        let offset = end - content.len();
        while breaks.next_if(|(index, _)| *index < offset).is_some() {
            line += 1;
        }
        start = end;
        each(line, &record)?;
    }
    Ok(())
}

fn parse(input: &str) -> Result<(Vec<Value>, Vec<Source>), Error> {
    let mut records = Vec::new();
    for_each_record(input, |line, record| {
        records.push((line, record.clone()));
        Ok(())
    })?;
    let mut records = records.into_iter();
    let Some((line, header)) = records.next() else {
        return Err(invalid(
            "Missing CSV header. Include item, site_location, bucket_date and quantity.",
        ));
    };
    check_header(&header, line)?;
    let mut rows = Vec::new();
    let mut sources = Vec::new();
    for (line, record) in records {
        if let Some(name) = header.get(record.len()) {
            return Err(invalid(format!("Missing column '{name}' on line {line}.")));
        }
        if record.len() > header.len() {
            return Err(invalid(format!(
                "Extra column after '{}' on line {line}.",
                &header[header.len() - 1]
            )));
        }
        let mut row: Value = Value::Object(
            header
                .iter()
                .zip(&record)
                .map(|(name, value)| (name.to_owned(), Value::from(value)))
                .collect(),
        );
        if row["scenario"].as_str().unwrap_or_default().is_empty() {
            row["scenario"] = "baseline".into();
        }
        sources.push(Source {
            line,
            default_uom: row["uom"].as_str().unwrap_or_default().is_empty(),
            unknown_item: false,
            first: None,
        });
        rows.push(row);
    }
    Ok((rows, sources))
}

pub(crate) async fn upload(
    State(pool): State<PgPool>,
    request: Request,
) -> Result<Response, Error> {
    let bytes = error::body(request, &pool, "text/csv").await?;
    let input = std::str::from_utf8(&bytes).map_err(|error| {
        let line = 1 + bytes[..error.valid_up_to()]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        invalid(format!("Invalid UTF-8 on line {line}."))
    })?;
    let (mut rows, mut sources) = parse(input)?;
    let demand_pool: String = sqlx::query_scalar("SELECT number FROM demand_pool WHERE is_default")
        .fetch_one(&pool)
        .await?;
    let units: HashMap<String, Option<String>> = sqlx::query_as(
        "SELECT i.number,u.code FROM item i LEFT JOIN unit_of_measure u ON u.id=i.stock_uom_id",
    )
    .fetch_all(&pool)
    .await?
    .into_iter()
    .collect();
    let mut seen = HashMap::new();
    for (row, source) in rows.iter_mut().zip(&mut sources) {
        row["demand_pool"] = Value::from(demand_pool.as_str());
        if source.default_uom {
            let item = row["item"].as_str().unwrap_or_default();
            let unit = units.get(item);
            source.unknown_item = unit.is_none();
            row["uom"] = json!(unit);
        }
        let key = (
            &row["item"],
            &row["site_location"],
            &row["bucket_date"],
            &row["scenario"],
        );
        let first = *seen.entry(key).or_insert(source.line);
        if first != source.line {
            source.first = Some(first);
        }
    }

    let document = Map::from_iter([("demand_forecast".into(), Value::Array(rows))]);
    let mut errors = match import::apply(&pool, document).await? {
        Ok(counts) => return Ok(Json(counts).into_response()),
        Err(errors) => errors,
    };
    errors.sort_by_key(|e| e.row);
    let mut details = Vec::new();
    for error in errors {
        let source = &sources[error.row];
        let mut field = error.field.as_str();
        let mut message = error.message;
        match field {
            "uom" if source.unknown_item => continue,
            "uom" if source.default_uom => {
                field = "item";
                message = "This item has no stock unit. Provide uom.".into();
            }
            "demand_pool" | "" => field = "item",
            _ => {}
        }
        if let Some(first) = source.first
            && message == "Duplicate row."
        {
            field = "item";
            message = format!("Duplicate of line {first}.");
        }
        details.push(json!({"line":source.line,"field":field,"message":message}));
    }
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    Ok((
        status,
        Json(json!({
            "code":error::code(status),"message":"Check the forecast rows.","errors":details
        })),
    )
        .into_response())
}
