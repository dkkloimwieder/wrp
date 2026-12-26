//! The columns, keys and references of each table that an import can write.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::{PgConnection, Row};

use crate::tables;

/// Each set names its table, parent table and parent field.
pub const SETS: [(&str, &str, &str); 4] = [
    ("shift_calendar_window", "shift_calendar", "shift_calendar"),
    (
        "shift_calendar_exception",
        "shift_calendar",
        "shift_calendar",
    ),
    ("work_center_shift_calendar", "work_center", "work_center"),
    (
        "sched_resource_group_member",
        "sched_resource_group",
        "group",
    ),
];

/// One column of a table.
#[derive(Debug)]
pub struct Column {
    /// PostgreSQL type with its precision.
    pub sql_type: String,
    /// Whether NULL is not possible.
    pub required: bool,
    /// SQL expression of the default.
    pub default: Option<String>,
    /// Table that the value names.
    pub target: Option<String>,
}

/// A key that finds one row.
#[derive(Debug)]
pub struct Unique {
    /// Columns in the order of the key.
    pub columns: Vec<String>,
    /// A partial index applies only when this boolean is true.
    pub flag: Option<String>,
}

/// One table as an import sees it.
#[derive(Default, Debug)]
pub struct Table {
    /// Columns by name.
    pub columns: BTreeMap<String, Column>,
    /// Columns of the primary key.
    pub primary: Vec<String>,
    /// Business keys. The best one comes first.
    pub keys: Vec<Unique>,
    /// Tables that must come before this one.
    pub parents: BTreeSet<String>,
}

/// Returns whether an import can write a table.
pub fn writable(name: &str) -> bool {
    (tables::CATALOG.contains(&name)
        // Only the calculation writes standard costs.
        && !matches!(name, "system_setting" | "item_standard_cost")
        && (name == "unit_of_measure_type"
            || !(name.ends_with("_status") || name.ends_with("_type"))))
        || tables::OPERATIONS.contains(&name)
        || (tables::SCHEDULING_INPUTS.contains(&name)
            && !matches!(name, "sched_run" | "sched_planning_control"))
}

/// Returns whether the document gives the ID of a new row.
pub fn supplied_id(name: &str) -> bool {
    matches!(name, "lot" | "inventory")
}

impl Table {
    /// Returns the name of a column in a document. A reference has no `_id` there.
    pub fn field<'a>(&self, column: &'a str) -> &'a str {
        if self.columns.get(column).is_some_and(|c| c.target.is_some()) {
            column.strip_suffix("_id").unwrap_or(column)
        } else {
            column
        }
    }
}

/// Reads the description of all tables that an import can write or name.
///
/// Call it before a temporary table hides one of them.
///
/// # Errors
///
/// Returns database failures.
pub async fn load(db: &mut PgConnection) -> sqlx::Result<BTreeMap<String, Table>> {
    let names: Vec<_> = tables::CATALOG
        .iter()
        .chain(tables::OPERATIONS)
        .chain(tables::SCHEDULING_INPUTS)
        .copied()
        .collect();
    load_tables(db, &names).await
}

/// Reads the description of some tables.
///
/// Reading defaults and index predicates takes a lock on each named table.
///
/// # Errors
///
/// Returns database failures.
pub async fn load_tables(
    db: &mut PgConnection,
    names: &[&str],
) -> sqlx::Result<BTreeMap<String, Table>> {
    let mut tables = BTreeMap::<String, Table>::new();
    // Follow each pair of columns to the referenced id. For example,
    // bom_revision.bom_id reaches bom.id through bom_site.bom_id.
    let rows = sqlx::query(
        "
        WITH RECURSIVE links AS (
            SELECT c.conrelid src,k.a,c.confrelid dst,k.b
            FROM pg_constraint c, unnest(c.conkey,c.confkey) k(a,b)
            WHERE c.contype='f' AND c.connamespace=current_schema::regnamespace
        ), targets AS (
            SELECT attrelid,attnum,attrelid AS target FROM pg_attribute WHERE attname='id'
            UNION
            SELECT src,a,target FROM links JOIN targets ON (dst,b)=(attrelid,attnum)
        )
        SELECT t.relname,a.attname,format_type(a.atttypid,a.atttypmod) AS sql_type,
               a.attnotnull,pg_get_expr(d.adbin,d.adrelid) AS default_value,
               r.relname AS target,
               ARRAY(SELECT DISTINCT dst::regclass::text FROM links WHERE src=t.oid AND dst<>src) AS parents
        FROM pg_class t JOIN pg_attribute a ON a.attrelid=t.oid
        LEFT JOIN pg_attrdef d ON (d.adrelid,d.adnum)=(t.oid,a.attnum)
        LEFT JOIN targets x ON (x.attrelid,x.attnum)=(t.oid,a.attnum) AND a.attname LIKE '%\\_id'
        LEFT JOIN pg_class r ON r.oid=x.target
        WHERE t.relnamespace=current_schema::regnamespace AND t.relname=ANY($1)
          AND a.attnum>0 AND NOT a.attisdropped AND a.attgenerated=''
    ",
    )
    .bind(names)
    .fetch_all(&mut *db)
    .await?;
    for row in rows {
        let name: String = row.try_get("relname")?;
        let table = tables.entry(name.clone()).or_default();
        let target: Option<String> = row.try_get("target")?;
        if target.as_deref().is_some_and(|t| t.starts_with("mrp_")) {
            continue;
        }
        table
            .parents
            .extend(row.try_get::<Vec<String>, _>("parents")?);
        if let Some(parent) = &target
            && *parent != name
        {
            table.parents.insert(parent.clone());
        }
        table.columns.insert(
            row.try_get("attname")?,
            Column {
                sql_type: row.try_get("sql_type")?,
                required: row.try_get("attnotnull")?,
                default: row.try_get("default_value")?,
                target,
            },
        );
    }
    let keys = sqlx::query(
        "
        SELECT t.relname,i.indisprimary,array_agg(a.attname::text ORDER BY k.pos) AS columns,
               min(f.attname::text) AS flag
        FROM pg_index i JOIN pg_class t ON t.oid=i.indrelid
        CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY k(num,pos)
        JOIN pg_attribute a ON a.attrelid=t.oid AND a.attnum=k.num
        LEFT JOIN pg_attribute f ON f.attrelid=t.oid AND f.atttypid='boolean'::regtype
             AND f.attname=pg_get_expr(i.indpred,i.indrelid)
        WHERE t.relnamespace=current_schema::regnamespace AND t.relname=ANY($1)
          AND i.indisunique AND (i.indpred IS NULL OR f.attname IS NOT NULL OR
              pg_get_expr(i.indpred,i.indrelid)=format('(%I IS NOT NULL)',a.attname))
        GROUP BY t.relname,i.indexrelid,i.indisprimary ORDER BY i.indexrelid
    ",
    )
    .bind(names)
    .fetch_all(db)
    .await?;
    for row in keys {
        let name: String = row.try_get("relname")?;
        let primary: bool = row.try_get("indisprimary")?;
        let key: Vec<String> = row.try_get("columns")?;
        let Some(table) = tables.get_mut(&name) else {
            continue;
        };
        if primary {
            table.primary = key.clone();
        }
        if !key.iter().any(|k| k == "id") || (primary && supplied_id(&name)) {
            table.keys.push(Unique {
                columns: key,
                flag: row.try_get("flag")?,
            });
        }
    }
    for (name, table) in &mut tables {
        // These keys are part of the import contract only.
        let custom: &[&str] = match name.as_str() {
            "item_source" => &[
                "item_id",
                "site_location_id",
                "source_type",
                "vendor_id",
                "bom_id",
                "src_site_location_id",
                "effective_at",
            ],
            "sched_resource_capability" => &["resource_id", "capability_id", "effective_at"],
            "shift_calendar_window" | "shift_calendar_exception" => {
                // Only an identical member survives a set replacement.
                table.keys.clear();
                table.keys.push(Unique {
                    flag: None,
                    columns: table
                        .columns
                        .keys()
                        .filter(|c| *c != "id")
                        .cloned()
                        .collect(),
                });
                continue;
            }
            _ => &[],
        };
        if !custom.is_empty() {
            table.keys.push(Unique {
                columns: custom.iter().map(|s| s.to_string()).collect(),
                flag: None,
            });
        }
        table.keys.sort_by_key(|k| {
            (
                k.flag.is_some(),
                !k.columns.iter().any(|c| c == "number" || c == "code"),
            )
        });
    }
    Ok(tables)
}
