//! Uploaded orders and stock for simulations. They are never live rows.
//!
//! A set has only business numbers, so it stays valid after a new import of the catalog. A
//! run reads it through temporary tables with the names of the live tables. All queries and
//! rules of a live start then work for it too.

mod rows;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Map, Value};
use sim_core::settings::SettingFault;
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;
use wamn_import::catalog::{self, Table};
use wamn_import::tables::{ORDERS, STOCK};

use crate::{Error, error};
pub(crate) use rows::FromBom;
use rows::Known;
pub use rows::{OPERATIONS, RowFault, Summary};

/// Most rows of one set in all tables together.
pub const MAX_ROWS: usize = 50_000;
/// Most sets of one delete.
pub const MAX_DELETED_DATA_SETS: usize = 100;
/// Most characters of a name.
const MAX_NAME: usize = 200;
/// Rows in the message of a set that does not fit the catalog any more.
const SHOWN: usize = 10;

/// A stored data set without its rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataSet {
    /// Identifier for the settings of a run.
    pub id: Uuid,
    /// Unique name.
    pub name: String,
    /// Time of the upload.
    pub created_at: DateTime<Utc>,
    /// Size of the stored rows.
    pub bytes: i32,
    /// The numbers of its rows at the upload.
    pub summary: Summary,
    /// Stored simulations that name the set.
    pub simulations: i64,
}

/// A data set that a run uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsedDataSet {
    /// What the run takes from it: `orders` or `stock`.
    pub purpose: &'static str,
    /// Identifier of the set.
    pub id: String,
    /// Name at the start of the run.
    pub name: String,
}

/// The rows of a set for one purpose.
pub(crate) struct Source {
    pub(crate) id: Uuid,
    pub(crate) document: Map<String, Value>,
}

/// Checks the rows of a new set against the catalog and stores all of them or none.
///
/// # Errors
///
/// Returns [wrong rows](Error::data_set_faults), [a name that exists](Error::is_data_set_name_taken),
/// [an invalid data set](Error::is_invalid_data_set) for a wrong name or number of rows, and
/// database failures.
pub async fn store_data_set(
    pool: &PgPool,
    name: &str,
    document: Map<String, Value>,
) -> Result<DataSet, Error> {
    if name.trim().is_empty() || name.chars().count() > MAX_NAME {
        return Err(error::invalid_data_set(format!(
            "The name must have 1 to {MAX_NAME} characters."
        )));
    }
    let lists = document.values().filter_map(Value::as_array);
    let count: usize = lists.map(Vec::len).sum();
    if count == 0 {
        return Err(error::invalid_data_set(
            "The data set has no row.".to_owned(),
        ));
    }
    if count > MAX_ROWS {
        return Err(error::invalid_data_set(format!(
            "The data set has {count} rows. The limit is {MAX_ROWS}."
        )));
    }
    let source = Source {
        id: Uuid::now_v7(),
        document,
    };
    let mut tx = open(pool).await?;
    let tables = hide(&mut tx, &[ORDERS, STOCK]).await?;
    let (summary, _, faults) = fill(&mut tx, &tables, &source).await?;
    tx.rollback().await?;
    if !faults.is_empty() {
        return Err(error::wrong_rows(faults));
    }
    let text = Value::Object(source.document).to_string();
    let bytes = i32::try_from(text.len()).unwrap_or(i32::MAX);
    let encode = |source| Error::from(sqlx::Error::Encode(Box::new(source)));
    let created_at: Option<DateTime<Utc>> = sqlx::query_scalar(
        "INSERT INTO sim_data_set (id, name, document, summary, bytes)
         VALUES ($1, $2, $3::jsonb, $4::jsonb, $5)
         ON CONFLICT (name) DO NOTHING RETURNING created_at",
    )
    .bind(source.id)
    .bind(name)
    .bind(text)
    .bind(serde_json::to_string(&summary).map_err(encode)?)
    .bind(bytes)
    .fetch_optional(pool)
    .await?;
    let Some(created_at) = created_at else {
        return Err(error::data_set_name_taken(name));
    };
    Ok(DataSet {
        id: source.id,
        name: name.to_owned(),
        created_at,
        bytes,
        summary,
        simulations: 0,
    })
}

/// Returns a page of the stored sets, the newest first, and the number of all.
///
/// # Errors
///
/// Returns database failures.
pub async fn list_data_sets(
    pool: &PgPool,
    limit: u32,
    offset: u32,
) -> Result<(Vec<DataSet>, i64), Error> {
    let total = sqlx::query_scalar("SELECT count(*) FROM sim_data_set")
        .fetch_one(pool)
        .await?;
    let rows: Vec<(Uuid, String, DateTime<Utc>, i32, String, i64)> = sqlx::query_as(
        "SELECT d.id, d.name, d.created_at, d.bytes, d.summary::text,
                (SELECT count(*) FROM sim_run r
                 WHERE d.id::text IN (r.settings #>> '{orders_data_set,id}',
                                      r.settings #>> '{stock_data_set,id}'))
         FROM sim_data_set d ORDER BY d.created_at DESC, d.id DESC LIMIT $1 OFFSET $2",
    )
    .bind(i64::from(limit))
    .bind(i64::from(offset))
    .fetch_all(pool)
    .await?;
    let sets = rows
        .into_iter()
        .map(|(id, name, created_at, bytes, summary, simulations)| {
            Ok(DataSet {
                id,
                name,
                created_at,
                bytes,
                summary: decode(&summary)?,
                simulations,
            })
        });
    Ok((sets.collect::<Result<_, Error>>()?, total))
}

/// Deletes sets and returns how many stored simulations used them.
///
/// The simulations keep their results, but a copy of them needs another set.
///
/// # Errors
///
/// Returns [an unknown data set](Error::is_unknown_data_set) without a delete, an
/// [invalid data set](Error::is_invalid_data_set) for too many IDs, and database failures.
pub async fn delete_data_sets(pool: &PgPool, ids: &[Uuid]) -> Result<i64, Error> {
    let ids: BTreeSet<_> = ids.iter().copied().collect();
    if ids.len() > MAX_DELETED_DATA_SETS {
        return Err(error::invalid_data_set(format!(
            "Send at most {MAX_DELETED_DATA_SETS} different IDs."
        )));
    }
    let ids: Vec<_> = ids.into_iter().collect();
    let mut tx = pool.begin().await?;
    let used = sqlx::query_scalar(
        "SELECT count(*) FROM sim_run WHERE settings #>> '{orders_data_set,id}' = ANY($1::uuid[]::text[])
            OR settings #>> '{stock_data_set,id}' = ANY($1::uuid[]::text[])",
    )
    .bind(&ids)
    .fetch_one(&mut *tx)
    .await?;
    let deleted = sqlx::query("DELETE FROM sim_data_set WHERE id = ANY($1)")
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    if deleted.rows_affected() != ids.len() as u64 {
        return Err(error::unknown_data_set());
    }
    tx.commit().await?;
    Ok(used)
}

fn decode<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, Error> {
    serde_json::from_str(text).map_err(|source| sqlx::Error::Decode(Box::new(source)).into())
}

/// Begins a transaction that can hide live tables. A deletion of the data waits for it.
///
/// It has the lock of [begin_read](wamn_mrp::extract::begin_read).
pub(crate) async fn open(pool: &PgPool) -> Result<Transaction<'static, Postgres>, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .await?;
    sqlx::query("LOCK TABLE mrp_run IN ACCESS SHARE MODE")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Hides live tables behind empty temporary tables until the transaction ends.
///
/// The transaction is read-only after this. PostgreSQL then refuses each write to a live
/// table, but not to a temporary one.
pub(crate) async fn hide(
    db: &mut PgConnection,
    groups: &[&[&str]],
) -> Result<BTreeMap<String, Table>, Error> {
    // Later the names mean the temporary tables, and those have no foreign key.
    let tables = catalog::load(db).await?;
    let mut sql: String = groups
        .concat()
        .iter()
        .map(|name| {
            format!("CREATE TEMPORARY TABLE {name} (LIKE {name} INCLUDING ALL) ON COMMIT DROP;")
        })
        .collect();
    // A prepared statement keeps the table that its name meant before.
    sql += "DISCARD PLANS; SET TRANSACTION READ ONLY;";
    sqlx::raw_sql(AssertSqlSafe(sql)).execute(db).await?;
    Ok(tables)
}

/// Writes the rows of a set into the temporary tables of [hide].
///
/// Returns the numbers of the set, the work orders with the operations of the BOM and each wrong
/// row. With a wrong row, the tables are not complete.
pub(crate) async fn fill(
    db: &mut PgConnection,
    tables: &BTreeMap<String, Table>,
    source: &Source,
) -> Result<(Summary, FromBom, Vec<RowFault>), Error> {
    let known = Known::read(db).await?;
    let times = rows::times(db, &source.document, &known).await?;
    let mut done = rows::complete(db, source.id, &source.document, &known, &times).await?;
    let document = std::mem::take(&mut done.document);
    let filled: Vec<_> = document.keys().cloned().collect();
    let id = |table: &str, row| done.id(table, row);
    let found = wamn_import::fill(db, tables, document, id).await?;
    let faults = done.faults(&source.document, &known, found.err().unwrap_or_default());
    if faults.is_empty() && !filled.is_empty() {
        let sql = format!("ANALYZE {}", filled.join(", "));
        sqlx::raw_sql(AssertSqlSafe(sql)).execute(db).await?;
    }
    Ok((done.summary, done.from_bom, faults))
}

/// Reads a stored set for a run, or returns the fault of its setting.
pub(crate) async fn load(
    db: &mut PgConnection,
    purpose: &'static str,
    id: &str,
) -> Result<(UsedDataSet, Summary, Source), Error> {
    let gone = || {
        let message = "is not a data set of this database. It was deleted. Choose another one.";
        error::invalid_settings(vec![SettingFault::new(field(purpose), message)])
    };
    let id = Uuid::try_parse(id).map_err(|_| gone())?;
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT name, summary::text, document::text FROM sim_data_set WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    let (name, summary, document) = row.ok_or_else(gone)?;
    let summary: Summary = decode(&summary)?;
    let (is_usable, message) = match purpose {
        "orders" => (summary.has_orders, "has no open sales line"),
        _ => (summary.has_stock, "has no usable stock"),
    };
    if !is_usable {
        let fault = SettingFault::new(field(purpose), message);
        return Err(error::invalid_settings(vec![fault]));
    }
    let used = UsedDataSet {
        purpose,
        id: id.to_string(),
        name,
    };
    let document = decode(&document)?;
    Ok((used, summary, Source { id, document }))
}

fn field(purpose: &str) -> String {
    format!("{purpose}_data_set.id")
}

/// Returns the fault of a stored set whose rows do not fit the present catalog.
pub(crate) fn misfit(purpose: &str, faults: &[RowFault]) -> Error {
    let names = faults.iter().take(SHOWN).map(|fault| {
        let value = fault.value.as_deref().unwrap_or_default();
        format!(
            "{} row {} ({} {value}: {})",
            fault.table, fault.row, fault.field, fault.message
        )
    });
    let mut message = format!(
        "has rows that do not fit the catalog: {}",
        names.collect::<Vec<_>>().join(", ")
    );
    if faults.len() > SHOWN {
        message += &format!(" and {} more", faults.len() - SHOWN);
    }
    error::invalid_settings(vec![SettingFault::new(field(purpose), message)])
}

/// Returns the numbers of the rows with these IDs. The IDs of other records stay unknown.
pub(crate) async fn numbers(
    db: &mut PgConnection,
    ids: &[Uuid],
) -> sqlx::Result<Vec<(Uuid, String)>> {
    let sets: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM sim_data_set
         WHERE left(id::text, 26) IN (SELECT left(v::text, 26) FROM unnest($1::uuid[]) v)",
    )
    .bind(ids)
    .fetch_all(&mut *db)
    .await?;
    let mut places = Vec::new();
    for set in sets {
        let known = ids
            .iter()
            .filter_map(|id| Some((set, *id, rows::place(set, *id)?)));
        places.extend(known);
    }
    let mut numbers = Vec::new();
    for (set, id, (table, row)) in places {
        let row: Option<String> = sqlx::query_scalar(
            "SELECT (document -> $2 -> $3)::text FROM sim_data_set WHERE id = $1",
        )
        .bind(set)
        .bind(table)
        .bind(i32::try_from(row).unwrap_or(i32::MAX))
        .fetch_one(&mut *db)
        .await?;
        let row = row.and_then(|row| serde_json::from_str(&row).ok());
        numbers.extend(row.map(|row| (id, rows::describe(table, &row))));
    }
    Ok(numbers)
}
