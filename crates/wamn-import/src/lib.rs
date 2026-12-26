//! Imports documents with business numbers into the tables of the catalog and the orders.
//!
//! The planning service imports into the live tables. A simulation fills temporary tables of
//! the same names with [fill], so both have the same rules and the same texts.

pub mod catalog;
mod error;
pub mod resolve;
pub mod tables;
pub mod write;

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;
use serde_json::{Map, Value};
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use wamn_mrp::whole_units::{self, Fraction};

use catalog::{SETS, Table};
pub use error::Error;
pub use resolve::decimal_string;

/// One row by field name.
pub type Row = Map<String, Value>;
/// What an import changed, by table.
pub type Counts = BTreeMap<String, Count>;

/// Number of rows that an import changed in one table.
#[derive(Debug, Default, Serialize)]
pub struct Count {
    /// New rows.
    pub inserted: i64,
    /// Rows with another value than before.
    pub updated: i64,
    /// Deleted members, only for a table whose rows belong to a set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted: Option<i64>,
}

/// The rows of one table.
#[derive(Debug, Default)]
pub struct Batch {
    /// Rows in the order of the document.
    pub rows: Vec<Row>,
    /// IDs of the parents whose sets the rows replace.
    pub parents: Vec<Value>,
    /// Parent row index and the rows of its nested set.
    pub nested: Vec<(usize, std::ops::Range<usize>)>,
}

/// A fault of one field of a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RowError {
    /// Table of the row.
    pub table: String,
    /// Position in the list of the table, from zero.
    pub row: usize,
    /// Field of the document. It is empty for a fault of the complete row.
    pub field: String,
    /// What is wrong.
    pub message: String,
}

impl RowError {
    /// Creates the fault of one field.
    pub fn new(table: &str, row: usize, field: &str, message: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            row,
            field: field.into(),
            message: message.into(),
        }
    }
}

/// Locks out all other imports and edits until the transaction ends.
///
/// # Errors
///
/// Returns database failures.
pub async fn lock(db: &mut PgConnection) -> sqlx::Result<()> {
    // Serialize imports, including matches on keys without a unique index.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('wamn-planning-api/import',0))")
        .execute(&mut *db)
        .await?;
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *db)
        .await?;
    Ok(())
}

/// Imports a parsed document and preserves the input row numbers for CSV callers.
///
/// The inner error has every fault of the rows. Nothing is stored then.
///
/// # Errors
///
/// Returns database failures.
pub async fn apply(
    pool: &PgPool,
    document: Map<String, Value>,
) -> Result<Result<Counts, Vec<RowError>>, Error> {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    let tables = catalog::load(&mut tx).await?;
    let counts = match fill(&mut tx, &tables, document, |_, _| None).await? {
        Ok(counts) => counts,
        Err(errors) => return Ok(Err(errors)),
    };
    tx.commit().await?;
    for (name, count) in &counts {
        if count.inserted + count.updated > 1_000 {
            // unpack accepts only known table names.
            let sql = format!("ANALYZE {name}");
            if let Err(error) = sqlx::query(AssertSqlSafe(sql)).execute(pool).await {
                eprintln!("ANALYZE failed for {name}: {error}");
            }
        }
    }
    Ok(Ok(counts))
}

/// Writes the rows of a document on an open transaction, without a lock.
///
/// The caller rolls back after a fault, because some rows can be there already. `new_id` can
/// give the ID of a new row from its table and its position. Otherwise it is random.
///
/// # Errors
///
/// Returns database failures.
pub async fn fill(
    db: &mut PgConnection,
    tables: &BTreeMap<String, Table>,
    document: Map<String, Value>,
    new_id: impl Fn(&str, usize) -> Option<String>,
) -> Result<Result<Counts, Vec<RowError>>, Error> {
    let mut errors = Vec::new();
    let mut batches = unpack(document, &mut errors);
    let mut order = Vec::new();
    let mut remaining: Vec<_> = batches.keys().map(String::as_str).collect();
    while !remaining.is_empty() {
        let Some(next) = remaining.iter().position(|name| {
            tables[*name]
                .parents
                .iter()
                .all(|p| !remaining.contains(&p.as_str()))
        }) else {
            return Err(error::reference_cycle());
        };
        order.push(remaining.remove(next).to_string());
    }

    let mut indexes = HashMap::new();
    for name in &order {
        let table = &tables[name];
        let Some(mut batch) = batches.remove(name) else {
            unreachable!("the order has only names of batches, not {name}");
        };
        resolve::prepare(db, name, table, &mut batch, &mut errors, false).await?;
        for (place, row) in batch.rows.iter_mut().enumerate() {
            if let Some(id) = new_id(name, place) {
                row.insert("id".to_owned(), id.into());
            }
        }
        let mut targets: Vec<_> = table
            .columns
            .values()
            .filter_map(|c| c.target.as_ref())
            .chain([name])
            .collect();
        while let Some(target) = targets.pop() {
            if !indexes.contains_key(target) {
                // A reference may itself contain a business key, such as a site.
                let referenced = &tables[target];
                if let Some(key) = referenced.keys.first() {
                    targets.extend(
                        key.columns
                            .iter()
                            .filter_map(|c| referenced.columns[c].target.as_ref()),
                    );
                }
                indexes.insert(
                    target.clone(),
                    resolve::index(db, target, &tables[target]).await?,
                );
            }
        }
        resolve::rows(name, table, &mut batch, &batches, &mut indexes, &mut errors);
        batches.insert(name.clone(), batch);
    }
    let mut counts = BTreeMap::new();
    for name in order {
        let batch = &batches[&name];
        let count = write::merge(db, &name, &tables[&name], batch, &mut errors).await?;
        counts.insert(name, count);
    }
    if errors.is_empty() {
        errors = fractions(db, &batches).await?;
        errors.extend(scrap_totals(db, &batches).await?);
    }
    if !errors.is_empty() {
        return Ok(Err(errors));
    }
    Ok(Ok(counts))
}

/// Returns the ID of a resolved row in the form of [`whole_units::Link`].
#[must_use]
pub fn row_id(name: &str, row: &Row) -> Option<String> {
    let id = |field| row.get(field).and_then(Value::as_str);
    if name == "item_planning_policy" {
        Some(format!("{}/{}", id("item_id")?, id("site_location_id")?))
    } else {
        id("id").map(str::to_owned)
    }
}

/// Reports each fraction of a whole item on the row of the document that made it.
///
/// A unit, an item, a unit type or an order header can affect many other rows. Such a
/// row gets one error, and only for quantities that a plan or an action still reads.
async fn fractions(
    db: &mut sqlx::PgConnection,
    batches: &BTreeMap<String, Batch>,
) -> Result<Vec<RowError>, Error> {
    let tables: Vec<_> = batches.keys().map(String::as_str).collect();
    let found = whole_units::fractions(db, Some(&tables)).await?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = HashMap::new();
    for (name, batch) in batches {
        for (i, row) in batch.rows.iter().enumerate() {
            if let Some(id) = row_id(name, row) {
                rows.insert((name.as_str(), id), i);
            }
        }
    }
    let mut errors = Vec::new();
    let mut others = BTreeMap::<_, Vec<&Fraction>>::new();
    for fraction in &found {
        let mut links = fraction
            .links
            .iter()
            .filter(|l| l.always || fraction.counts);
        let Some((link, row)) =
            links.find_map(|l| rows.get(&(l.table, l.id.clone())).map(|&row| (l, row)))
        else {
            continue;
        };
        if link.always {
            errors.push(RowError::new(
                link.table,
                row,
                link.field,
                fraction.to_string(),
            ));
        } else {
            let key = (link.table, row, link.field);
            others.entry(key).or_default().push(fraction);
        }
    }
    errors.extend(others.into_iter().map(|((table, row, field), fractions)| {
        RowError::new(table, row, field, whole_units::describe(&fractions))
    }));
    Ok(errors)
}

/// Reports each work order of the document whose scrap is not the sum of its operations.
///
/// A plan reads the total for the output and the operations for the need of the parts. With
/// a wrong sum, only one of them would get smaller.
async fn scrap_totals(
    db: &mut sqlx::PgConnection,
    batches: &BTreeMap<String, Batch>,
) -> Result<Vec<RowError>, Error> {
    const TABLES: [(&str, &str); 2] = [
        ("work_order", "each operation"),
        ("work_order_operation", "the work order"),
    ];
    let rows = TABLES.map(|(table, _)| -> HashMap<String, usize> {
        let rows = batches.get(table).map_or(&[][..], |batch| &batch.rows);
        let ids = rows.iter().enumerate();
        ids.filter_map(|(i, row)| Some((row_id(table, row)?, i)))
            .collect()
    });
    if rows.iter().all(HashMap::is_empty) {
        return Ok(Vec::new());
    }
    let ids = rows.each_ref().map(|rows| rows.keys().collect::<Vec<_>>());
    let [orders, operations] = ids;
    let found: Vec<(String, String, String, String, Vec<String>)> = sqlx::query_as(
        "SELECT w.id::text, w.number, trim_scale(w.scrapped_quantity)::text,
                trim_scale(coalesce(sum(o.scrapped_quantity), 0))::text,
                coalesce(array_agg(o.id::text ORDER BY o.line_number)
                             FILTER (WHERE o.id IS NOT NULL), '{}')
         FROM work_order w LEFT JOIN work_order_operation o ON o.work_order_id = w.id
         WHERE w.id = ANY($1::text[]::uuid[]) OR w.id IN (
             SELECT work_order_id FROM work_order_operation WHERE id = ANY($2::text[]::uuid[]))
         GROUP BY w.id HAVING w.scrapped_quantity <> coalesce(sum(o.scrapped_quantity), 0)
         ORDER BY w.number",
    )
    .bind(orders)
    .bind(operations)
    .fetch_all(db)
    .await?;
    let errors = found.into_iter().filter_map(|row| {
        let (order, number, total, sum, steps) = row;
        // Without the order, report the first of its operations in the document.
        let step = steps.iter().filter_map(|id| rows[1].get(id)).min();
        let (row, (table, other)) = match rows[0].get(&order) {
            Some(row) => (row, TABLES[0]),
            None => (step?, TABLES[1]),
        };
        let message = format!(
            "{number} has {total} scrapped units, but its operations have {sum}. \
             Give the units of {other} too."
        );
        Some(RowError::new(table, *row, "scrapped_quantity", message))
    });
    Ok(errors.collect())
}

fn unpack(document: Row, errors: &mut Vec<RowError>) -> BTreeMap<String, Batch> {
    let mut batches = BTreeMap::new();
    for (name, value) in document {
        if !catalog::writable(&name) {
            errors.push(RowError::new(&name, 0, "", "Unknown table."));
            continue;
        }
        let Value::Array(values) = value else {
            errors.push(RowError::new(&name, 0, "", "Expected a list of rows."));
            continue;
        };
        let mut batch = Batch::default();
        for (i, value) in values.into_iter().enumerate() {
            if let Value::Object(row) = value {
                batch.rows.push(row)
            } else {
                errors.push(RowError::new(&name, i, "", "Expected an object."));
                batch.rows.push(Row::new());
            }
        }
        batches.insert(name, batch);
    }
    for (set, parent, _) in SETS {
        let Some(batch) = batches.get_mut(parent) else {
            continue;
        };
        let mut nested = Vec::new();
        for (i, row) in batch.rows.iter_mut().enumerate() {
            let Some(list) = row.remove(set) else {
                continue;
            };
            let Value::Array(list) = list else {
                errors.push(RowError::new(parent, i, set, "Expected a list of rows."));
                continue;
            };
            nested.push((i, list));
        }
        for (i, list) in nested {
            let batch = batches.entry(set.into()).or_default();
            let start = batch.rows.len();
            for value in list {
                if let Value::Object(row) = value {
                    batch.rows.push(row);
                } else {
                    errors.push(RowError::new(
                        set,
                        batch.rows.len(),
                        "",
                        "Expected an object.",
                    ));
                    batch.rows.push(Row::new());
                }
            }
            batch.nested.push((i, start..batch.rows.len()));
        }
    }
    batches
}
