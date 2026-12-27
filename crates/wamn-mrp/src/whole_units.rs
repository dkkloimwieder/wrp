//! Quantities of items whose unit type has whole units.
//!
//! `QUANTITIES` lists every stored column with a quantity of an item. The import,
//! the edits of the catalog, the postings and the firming of a planned order use it
//! to refuse fractions. A new column with such a quantity belongs in this list.
//!
//! The check converts to the base unit first, so half a dozen is six whole units.

use std::fmt;

use sqlx::{AssertSqlSafe, FromRow, PgConnection};
use uuid::Uuid;

use crate::{Error, error};

/// Longest list of quantities in one message.
const NAMED: usize = 10;

/// A stored quantity that is no whole number in the base unit of its item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fraction {
    /// Table of the quantity.
    pub table: &'static str,
    /// Column of the quantity.
    pub column: &'static str,
    /// Business number of the record.
    pub record: String,
    /// Number of the item.
    pub item: String,
    /// The quantity as it is stored.
    pub quantity: String,
    /// Code of the unit of the stored quantity.
    pub unit: String,
    /// The quantity in the base unit of the item.
    pub base_quantity: String,
    /// Code of the base unit.
    pub base_unit: String,
    /// Whether a plan or an action still reads the row.
    pub counts: bool,
    /// The row itself, then the rows that decide about the quantity.
    pub links: Vec<Link>,
}

/// A row that can make a quantity a fraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Table of the row.
    pub table: &'static str,
    /// ID of the row. A planning policy has the IDs of its item and site, separated by a slash.
    pub id: String,
    /// Import field of the row that decides about the quantity.
    pub field: &'static str,
    /// Whether a change of this row must check the quantity even if nothing reads it.
    pub always: bool,
}

impl fmt::Display for Fraction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&refusal(
            &self.record,
            &self.item,
            (&self.quantity, &self.unit),
            (&self.base_quantity, &self.base_unit),
        ))
    }
}

/// Explains why a quantity of a whole item is refused. Each quantity has its unit.
pub(crate) fn refusal(
    record: &str,
    item: &str,
    stored: (&str, &str),
    base: (&str, &str),
) -> String {
    let (quantity, unit) = stored;
    let converted = if stored.0 == base.0 {
        String::new()
    } else {
        format!(", which is {} {}", base.0, base.1)
    };
    format!("{record} has {quantity} {unit}{converted}, but item {item} has whole units.")
}

/// Names the first quantities with fractions and gives their number.
pub fn describe(fractions: &[&Fraction]) -> String {
    let mut names: Vec<_> = fractions
        .iter()
        .take(NAMED)
        .map(|f| format!("{} ({} {} {})", f.record, f.column, f.quantity, f.unit))
        .collect();
    if fractions.len() > NAMED {
        names.push(format!("{} more", fractions.len() - NAMED));
    }
    let last = names.pop().unwrap_or_default();
    let names = if names.is_empty() {
        last
    } else {
        format!("{} and {last}", names.join(", "))
    };
    if fractions.len() == 1 {
        format!(
            "1 stored quantity of an item with whole units has a fraction: {names}. \
             Correct it first."
        )
    } else {
        format!(
            "{} stored quantities of items with whole units have fractions: {names}. \
             Correct them first.",
            fractions.len()
        )
    }
}

struct Parent {
    table: &'static str,
    /// SQL expression of the ID.
    id: &'static str,
    field: &'static str,
    always: bool,
}

/// Columns of one table that share their item, their unit and the condition to count.
///
/// The SQL can use q for the table, the names in `joins`, and i for the item.
struct Quantities {
    table: &'static str,
    columns: &'static [&'static str],
    joins: &'static str,
    item: &'static str,
    /// SQL expression of the unit ID, or none for a quantity in the base unit.
    unit: Option<&'static str>,
    record: &'static str,
    id: &'static str,
    parents: &'static [Parent],
    /// SQL condition for a row that a plan or an action still reads.
    counts: &'static str,
}

const fn line(table: &'static str, id: &'static str, field: &'static str) -> Parent {
    Parent {
        table,
        id,
        field,
        always: true,
    }
}

// A row that many quantities depend on.
const fn wide(table: &'static str, id: &'static str, field: &'static str) -> Parent {
    Parent {
        table,
        id,
        field,
        always: false,
    }
}

// The status of a document only decides whether something still reads its lines.
const fn document(table: &'static str, id: &'static str) -> Parent {
    wide(table, id, "status")
}

/// Every quantity depends on these rows.
const COMMON: [Parent; 3] = [
    wide("unit_of_measure", "u.id", "conversion_rate"),
    wide("item", "i.id", "uom_type"),
    wide("unit_of_measure_type", "y.id", "whole_units"),
];

const OPEN_LINE: &str =
    "ls.code NOT IN ('closed', 'cancelled') AND hs.code NOT IN ('closed', 'cancelled')";
const WORK_ORDER: &str = "ws.code NOT IN ('closed', 'cancelled')";

const QUANTITIES: &[Quantities] = &[
    Quantities {
        table: "item_planning_policy",
        columns: &[
            "fixed_order_qty",
            "safety_stock_qty",
            "reorder_point_qty",
            "max_stock_qty",
        ],
        joins: "JOIN location site ON site.id = q.site_location_id",
        item: "q.item_id",
        unit: None,
        record: "i.number || ' at ' || site.number",
        id: "q.item_id || '/' || q.site_location_id",
        parents: &[],
        counts: "true",
    },
    Quantities {
        table: "item_source",
        columns: &[
            "min_order_qty",
            "max_order_qty",
            "order_multiple",
            "standard_lot_qty",
        ],
        joins: "JOIN location site ON site.id = q.site_location_id",
        item: "q.item_id",
        unit: None,
        record: "i.number || ' at ' || site.number",
        id: "q.id",
        parents: &[],
        counts: "true",
    },
    Quantities {
        table: "purchase_order_line",
        columns: &["ordered_quantity", "received_quantity"],
        joins: "JOIN purchase_order_line_status ls ON ls.id = q.status_id
                JOIN purchase_order h ON h.id = q.purchase_order_id
                JOIN purchase_order_status hs ON hs.id = h.status_id",
        item: "q.item_id",
        unit: Some("q.uom_id"),
        record: "q.number",
        id: "q.id",
        parents: &[document("purchase_order", "h.id")],
        counts: OPEN_LINE,
    },
    Quantities {
        table: "purchase_order_line_release",
        columns: &["quantity"],
        joins: "JOIN purchase_order_line l ON l.id = q.purchase_order_line_id
                JOIN purchase_order_line_status ls ON ls.id = l.status_id
                JOIN purchase_order h ON h.id = l.purchase_order_id
                JOIN purchase_order_status hs ON hs.id = h.status_id
                JOIN purchase_order_line_release_status s ON s.id = q.status_id",
        item: "l.item_id",
        unit: Some("l.uom_id"),
        record: "q.number",
        id: "q.id",
        parents: &[
            line("purchase_order_line", "l.id", "uom"),
            document("purchase_order", "h.id"),
        ],
        // A plan also reads closed releases of an open line.
        counts: "s.code <> 'cancelled'
                 AND ls.code NOT IN ('closed', 'cancelled') AND hs.code NOT IN ('closed', 'cancelled')",
    },
    Quantities {
        table: "receipt_line",
        columns: &["received_quantity"],
        joins: "LEFT JOIN purchase_order_line l ON l.id = q.purchase_order_line_id
                LEFT JOIN purchase_order_line_status ls ON ls.id = l.status_id
                LEFT JOIN purchase_order h ON h.id = l.purchase_order_id
                LEFT JOIN purchase_order_status hs ON hs.id = h.status_id
                LEFT JOIN transfer_order_line t ON t.id = q.transfer_order_line_id
                JOIN receipt_line_status s ON s.id = q.status_id
                JOIN receipt r ON r.id = q.receipt_id
                JOIN receipt_status rs ON rs.id = r.status_id",
        item: "coalesce(l.item_id, t.item_id)",
        unit: Some("q.uom_id"),
        record: "q.number",
        id: "q.id",
        parents: &[
            line("purchase_order_line", "l.id", "item"),
            line("transfer_order_line", "t.id", "item"),
            document("receipt", "r.id"),
            document("purchase_order", "h.id"),
        ],
        // Somebody can still post a draft. Nothing reads the receipts of a transfer.
        counts: "s.code <> 'cancelled' AND rs.code <> 'cancelled'
                 AND ls.code NOT IN ('closed', 'cancelled') AND hs.code NOT IN ('closed', 'cancelled')",
    },
    Quantities {
        table: "sales_order_line",
        columns: &["ordered_quantity"],
        joins: "JOIN sales_order_line_status ls ON ls.id = q.status_id
                JOIN sales_order h ON h.id = q.sales_order_id
                JOIN sales_order_status hs ON hs.id = h.status_id",
        item: "q.item_id",
        unit: Some("q.uom_id"),
        record: "q.number",
        id: "q.id",
        parents: &[document("sales_order", "h.id")],
        counts: OPEN_LINE,
    },
    Quantities {
        table: "sales_order_line",
        columns: &["fulfilled_quantity"],
        joins: "",
        item: "q.item_id",
        unit: Some("q.uom_id"),
        record: "q.number",
        id: "q.id",
        parents: &[],
        // Shipped units use up the forecast, also after the line is closed.
        counts: "true",
    },
    Quantities {
        table: "sales_order_line_release",
        columns: &["quantity"],
        joins: "JOIN sales_order_line l ON l.id = q.sales_order_line_id
                JOIN sales_order_line_status ls ON ls.id = l.status_id
                JOIN sales_order h ON h.id = l.sales_order_id
                JOIN sales_order_status hs ON hs.id = h.status_id
                JOIN sales_order_line_release_status s ON s.id = q.status_id",
        item: "l.item_id",
        unit: Some("l.uom_id"),
        record: "q.number",
        id: "q.id",
        parents: &[
            line("sales_order_line", "l.id", "uom"),
            document("sales_order", "h.id"),
        ],
        counts: "s.code <> 'cancelled' AND (l.fulfilled_quantity > 0
                 OR (ls.code NOT IN ('closed', 'cancelled') AND hs.code NOT IN ('closed', 'cancelled')))",
    },
    Quantities {
        table: "transfer_order_line",
        columns: &["quantity", "fulfilled_quantity", "received_quantity"],
        joins: "JOIN transfer_order_line_status ls ON ls.id = q.status_id
                JOIN transfer_order h ON h.id = q.transfer_order_id
                JOIN transfer_order_status hs ON hs.id = h.status_id",
        item: "q.item_id",
        unit: Some("q.uom_id"),
        record: "q.number",
        id: "q.id",
        parents: &[document("transfer_order", "h.id")],
        counts: OPEN_LINE,
    },
    Quantities {
        table: "work_order",
        columns: &[
            "quantity",
            "start_qty",
            "built_quantity",
            "scrapped_quantity",
        ],
        joins: "JOIN work_order_status ws ON ws.id = q.status_id",
        item: "q.item_id",
        unit: Some("q.uom_id"),
        record: "q.number",
        id: "q.id",
        parents: &[],
        counts: WORK_ORDER,
    },
    Quantities {
        table: "work_order_operation",
        columns: &["quantity"],
        joins: "JOIN work_order w ON w.id = q.work_order_id
                JOIN work_order_status ws ON ws.id = w.status_id",
        item: "w.item_id",
        unit: Some("coalesce(q.uom_id, w.uom_id)"),
        record: "q.number",
        id: "q.id",
        parents: &[document("work_order", "w.id")],
        counts: WORK_ORDER,
    },
    Quantities {
        table: "work_order_operation",
        columns: &["scrapped_quantity"],
        joins: "JOIN work_order w ON w.id = q.work_order_id
                JOIN work_order_status ws ON ws.id = w.status_id",
        item: "w.item_id",
        // The scrap has the unit of the order, also if the operation has its own unit.
        unit: Some("w.uom_id"),
        record: "q.number",
        id: "q.id",
        parents: &[document("work_order", "w.id")],
        counts: WORK_ORDER,
    },
    Quantities {
        table: "work_order_operation_line",
        columns: &["consumed_quantity"],
        joins: "JOIN work_order_operation o ON o.id = q.work_order_operation_id
                JOIN work_order w ON w.id = o.work_order_id
                JOIN work_order_status ws ON ws.id = w.status_id",
        item: "q.item_id",
        unit: Some("q.uom_id"),
        record: "q.number",
        id: "q.id",
        parents: &[document("work_order", "w.id")],
        counts: WORK_ORDER,
    },
    Quantities {
        table: "production_execution_operation",
        columns: &["completed_quantity"],
        joins: "JOIN work_order_operation o ON o.id = q.work_order_operation_id
                JOIN work_order w ON w.id = o.work_order_id
                JOIN work_order_status ws ON ws.id = w.status_id",
        item: "w.item_id",
        unit: Some("coalesce(q.uom_id, o.uom_id, w.uom_id)"),
        record: "q.number",
        id: "q.id",
        parents: &[
            line("work_order_operation", "o.id", "uom"),
            document("work_order", "w.id"),
        ],
        counts: WORK_ORDER,
    },
    Quantities {
        table: "inventory",
        columns: &["quantity"],
        joins: "JOIN inventory_status s ON s.id = q.status_id",
        item: "q.item_id",
        unit: Some("q.uom_id"),
        record: "q.id",
        id: "q.id",
        parents: &[],
        counts: "s.code NOT IN ('consumed', 'fulfilled')",
    },
    Quantities {
        table: "allocation_line",
        columns: &["quantity", "consumed_quantity"],
        joins: "JOIN allocation_line_status s ON s.id = q.status_id
                JOIN allocation h ON h.id = q.allocation_id
                JOIN allocation_status hs ON hs.id = h.status_id",
        item: "q.item_id",
        unit: Some("q.uom_id"),
        record: "q.number",
        id: "q.id",
        parents: &[document("allocation", "h.id")],
        counts: "s.active AND hs.code = 'active'",
    },
    Quantities {
        table: "demand_forecast",
        columns: &["quantity"],
        joins: "JOIN location site ON site.id = q.site_location_id",
        item: "q.item_id",
        unit: Some("q.uom_id"),
        record: "'Forecast ' || i.number || ' at ' || site.number
                 || ' for ' || to_char(q.bucket_date, 'YYYY-MM-DD')
                 || CASE WHEN q.scenario = 'baseline' THEN '' ELSE ', scenario ' || q.scenario END",
        id: "q.id",
        parents: &[],
        counts: "true",
    },
    FIRM_ORDER,
    FIRM_LINE,
];

const FIRM_ORDER: Quantities = Quantities {
    table: "mrp_firm_planned_order",
    columns: &["quantity", "start_qty"],
    joins: "",
    item: "q.item_id",
    unit: None,
    record: "'Firm planned order ' || q.id",
    id: "q.id",
    parents: &[],
    counts: "q.status = 'firmed'",
};

const FIRM_LINE: Quantities = Quantities {
    table: "mrp_firm_planned_order_line",
    columns: &["quantity"],
    joins: "JOIN mrp_firm_planned_order c ON c.id = q.firm_planned_order_id",
    item: "q.item_id",
    unit: None,
    record: "'Line ' || q.line_number || ' of firm planned order ' || c.id",
    id: "q.id",
    parents: &[],
    counts: "c.status = 'firmed'",
};

impl Quantities {
    /// The rows that decide about the quantity, from the nearest to the unit type.
    fn parents(&self) -> impl Iterator<Item = &Parent> {
        self.parents.iter().chain(&COMMON)
    }

    fn concerns(&self, tables: &[&str]) -> bool {
        tables.contains(&self.table) || self.parents().any(|p| tables.contains(&p.table))
    }

    fn select(&self, index: usize, filter: &str) -> String {
        let Self {
            table,
            columns,
            joins,
            item,
            record,
            id,
            counts,
            ..
        } = self;
        let values: Vec<_> = columns
            .iter()
            .enumerate()
            .map(|(position, column)| format!("({position}, q.{column})"))
            .collect();
        let values = values.join(", ");
        // A unit of another type stops each plan with its own message.
        let unit = match self.unit {
            Some(unit) => {
                format!("JOIN unit_of_measure u ON u.id = {unit} AND u.uom_type_id = y.id")
            }
            None => "LEFT JOIN unit_of_measure u ON u.uom_type_id = y.id AND u.base".into(),
        };
        let links: Vec<_> = self
            .parents()
            .map(|parent| format!("({})::text", parent.id))
            .collect();
        let links = links.join(", ");
        format!(
            "SELECT {index} AS entry, amount.position, ({record})::text COLLATE \"C\" AS record,
                    i.number AS item, amount.value AS quantity, u.code AS unit,
                    amount.value * coalesce(u.conversion_rate, 1) AS base_quantity, b.code AS base_unit,
                    coalesce({counts}, false) AS counts, ({id})::text AS id, ARRAY[{links}] AS links
             FROM {table} q {joins}
             JOIN item i ON i.id = {item}
             JOIN unit_of_measure_type y ON y.id = i.uom_type_id AND y.whole_units
             {unit}
             LEFT JOIN unit_of_measure b ON b.uom_type_id = y.id AND b.base
             CROSS JOIN LATERAL (VALUES {values}) amount(position, value)
             WHERE mod(amount.value * coalesce(u.conversion_rate, 1), 1) <> 0 AND {filter}"
        )
    }
}

/// Lists each checked table and column.
pub fn columns() -> impl Iterator<Item = (&'static str, &'static str)> {
    QUANTITIES
        .iter()
        .flat_map(|entry| entry.columns.iter().map(|&column| (entry.table, column)))
}

/// Finds the stored quantities with fractions of items that have whole units.
///
/// With `tables`, the search covers these tables and all quantities that depend on
/// their rows. A line of an order depends on its order, its unit and its item.
///
/// # Errors
///
/// Returns database failures only.
pub async fn fractions(
    db: &mut PgConnection,
    tables: Option<&[&str]>,
) -> Result<Vec<Fraction>, Error> {
    let entries = QUANTITIES
        .iter()
        .filter(|entry| tables.is_none_or(|tables| entry.concerns(tables)))
        .map(|entry| (entry, "true"));
    find(db, entries.collect(), None).await
}

/// Locks the unit types of these items and the items until the transaction ends.
///
/// A change to whole units and a new unit type of an item then wait, and they count what
/// this transaction wrote. An import writes the types before the items, so the types come
/// first here too. The locks of each table have the order of the IDs.
pub(crate) async fn lock_types(db: &mut PgConnection, items: &[Uuid]) -> Result<(), Error> {
    let locked: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM unit_of_measure_type
         WHERE id IN (SELECT uom_type_id FROM item WHERE id = ANY($1))
         ORDER BY id FOR SHARE",
    )
    .bind(items)
    .fetch_all(&mut *db)
    .await?;
    let types: Vec<Uuid> =
        sqlx::query_scalar("SELECT uom_type_id FROM item WHERE id = ANY($1) ORDER BY id FOR SHARE")
            .bind(items)
            .fetch_all(&mut *db)
            .await?;
    // Before the second lock, an import can give an item another type.
    if types.iter().any(|id| !locked.contains(id)) {
        sqlx::query("SELECT FROM unit_of_measure_type WHERE id = ANY($1) ORDER BY id FOR SHARE")
            .bind(types)
            .execute(db)
            .await?;
    }
    Ok(())
}

/// Refuses a firm order if it or one of its lines has a fraction of a whole unit.
///
/// Locks the unit types first. The status of the order has no effect, so the caller
/// can also check an order before it becomes firm again.
///
/// # Errors
///
/// Returns [a fractional plan](Error::is_fractional_plan) or a database failure.
pub(crate) async fn check_firm_orders(db: &mut PgConnection, ids: &[Uuid]) -> Result<(), Error> {
    let items = sqlx::query_scalar(
        "SELECT item_id FROM mrp_firm_planned_order WHERE id=ANY($1)
         UNION SELECT item_id FROM mrp_firm_planned_order_line WHERE firm_planned_order_id=ANY($1)",
    )
    .bind(ids)
    .fetch_all(&mut *db)
    .await?;
    lock_types(db, &items).await?;
    let entries = vec![
        (&FIRM_ORDER, "q.id = ANY($1)"),
        (&FIRM_LINE, "q.firm_planned_order_id = ANY($1)"),
    ];
    if let Some(found) = find(db, entries, Some(ids)).await?.first() {
        let planned_order = sqlx::query_scalar(
            "SELECT origin_planned_order_id FROM mrp_firm_planned_order
             WHERE id=$1::text::uuid OR id=(SELECT firm_planned_order_id
                 FROM mrp_firm_planned_order_line WHERE id=$1::text::uuid)",
        )
        .bind(&found.links[0].id)
        .fetch_one(db)
        .await?;
        return Err(error::fractional_plan(planned_order, found));
    }
    Ok(())
}

#[derive(FromRow)]
struct Row {
    entry: i32,
    position: i32,
    record: String,
    item: String,
    quantity: String,
    unit: Option<String>,
    base_quantity: String,
    base_unit: Option<String>,
    counts: bool,
    id: String,
    links: Vec<Option<String>>,
}

// One statement reads all tables. A conversion moves a quantity from one table to
// another, so two statements could miss it.
async fn find(
    db: &mut PgConnection,
    entries: Vec<(&Quantities, &str)>,
    id: Option<&[Uuid]>,
) -> Result<Vec<Fraction>, Error> {
    let whole: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT FROM unit_of_measure_type WHERE whole_units)")
            .fetch_one(&mut *db)
            .await?;
    if !whole || entries.is_empty() {
        return Ok(Vec::new());
    }
    let parts: Vec<_> = entries
        .iter()
        .enumerate()
        .map(|(index, (entry, filter))| entry.select(index, filter))
        .collect();
    // Text keeps values that no Decimal can hold.
    let sql = format!(
        "SELECT entry, position, record, item, trim_scale(quantity)::text AS quantity, unit,
                trim_scale(base_quantity)::text AS base_quantity, base_unit, counts, id, links
         FROM ({}) found ORDER BY entry, record, position, id",
        parts.join(" UNION ALL ")
    );
    let mut query = sqlx::query_as::<_, Row>(AssertSqlSafe(sql));
    if let Some(id) = id {
        query = query.bind(id);
    }
    let rows = query.fetch_all(db).await?;
    Ok(rows
        .into_iter()
        .map(|row| fraction(&entries, row))
        .collect())
}

fn fraction(entries: &[(&Quantities, &str)], row: Row) -> Fraction {
    let position = |value: i32| match usize::try_from(value) {
        Ok(position) => position,
        Err(_) => unreachable!("the statement counts from 0 but returned {value}"),
    };
    let entry = entries[position(row.entry)].0;
    let column = entry.columns[position(row.position)];
    let own = Link {
        table: entry.table,
        id: row.id,
        field: column,
        always: true,
    };
    let others = entry.parents().zip(row.links).filter_map(|(parent, id)| {
        Some(Link {
            table: parent.table,
            id: id?,
            field: parent.field,
            always: parent.always,
        })
    });
    let base = || "base units".to_owned();
    Fraction {
        table: entry.table,
        column,
        record: row.record,
        item: row.item,
        quantity: row.quantity,
        unit: row.unit.unwrap_or_else(base),
        base_quantity: row.base_quantity,
        base_unit: row.base_unit.unwrap_or_else(base),
        counts: row.counts,
        links: std::iter::once(own).chain(others).collect(),
    }
}
