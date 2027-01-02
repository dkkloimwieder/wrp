//! The rows of a data set: omitted values, own checks and the texts of their faults.
//!
//! The import code checks everything that a live import checks too. This file has the rest:
//! the values that a set can omit, the faults that only a foreign key or a run would find,
//! and the numbers of the list.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::PgConnection;
use uuid::Uuid;
use wamn_import::{Row, RowError};

use crate::Error;

/// Tables that a data set can have.
///
/// The position of a table is a part of the ID of its rows. Add a new one only at the end.
pub(crate) const TABLES: [&str; 13] = [
    "sales_order",
    "sales_order_line",
    "sales_order_line_release",
    "demand_forecast",
    "purchase_order",
    "purchase_order_line",
    "purchase_order_line_release",
    "inventory",
    "transfer_order",
    "transfer_order_line",
    "work_order",
    "work_order_operation",
    "work_order_operation_line",
];

/// Field of a work order from a CSV file. The import does not have it.
pub const OPERATIONS: &str = "operations";

const NEGATIVE: &str = "The quantity is below 0.";
const MISSING: &str = "Missing required field.";

/// Fields with a quantity. The import finds a number below zero only by a slow search.
const QUANTITIES: [&str; 10] = [
    "ordered_quantity",
    "fulfilled_quantity",
    "received_quantity",
    "quantity",
    "start_qty",
    "built_quantity",
    "scrapped_quantity",
    "expected_quantity",
    "consumed_quantity",
    "quantity_per_unit",
];

/// Fields with a time. A date alone means the begin of this day in the planning time zone.
const TIMES: [&str; 12] = [
    "firmed_at",
    "promised_at",
    "requested_at",
    "scheduled_at",
    "window_end_at",
    "issued_at",
    "closed_at",
    "dispatch_at",
    "delivery_at",
    "required_completion_at",
    "planned_start_at",
    "planned_end_at",
];

/// Fields of the stock that name records which a data set does not have.
const FOREIGN: [&str; 5] = [
    "id",
    "composite",
    "parent_inventory",
    "bom_revision",
    "work_order_operation",
];

/// Header, lines, releases and the field of the shipped or received units.
const LINES: [(&str, &str, &str, &str); 2] = [
    (
        "sales_order",
        "sales_order_line",
        "sales_order_line_release",
        "fulfilled_quantity",
    ),
    (
        "purchase_order",
        "purchase_order_line",
        "purchase_order_line_release",
        "received_quantity",
    ),
];

/// The other tables with lines, and the table that each line belongs to.
const PARENTS: [(&str, &str); 3] = [
    ("transfer_order", "transfer_order_line"),
    ("work_order", "work_order_operation"),
    ("work_order_operation", "work_order_operation_line"),
];

/// Returns the table of the header of a line.
fn header_of(table: &str) -> Option<&'static str> {
    let lines = LINES.into_iter().map(|(header, line, ..)| (header, line));
    let mut pairs = lines.chain(PARENTS);
    pairs.find_map(|(header, line)| (line == table).then_some(header))
}

/// A fault of the rows of a data set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RowFault {
    /// Table of the first row with this fault.
    pub table: String,
    /// Position of this row in its table, from zero.
    pub row: usize,
    /// Field with the wrong value.
    pub field: String,
    /// The value, if the row has one.
    pub value: Option<String>,
    /// Number of rows with the same fault.
    pub count: usize,
    /// What is wrong.
    pub message: String,
}

/// The numbers of a data set at its upload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    /// Whether a sales line is open, so that the set can give the orders of a run.
    pub has_orders: bool,
    /// Whether a row of stock is usable, so that the set can give the stock of a run.
    pub has_stock: bool,
    /// Rows of sales orders.
    pub sales_orders: usize,
    /// Rows of sales lines.
    pub sales_lines: usize,
    /// Rows of forecasts.
    pub forecast_rows: usize,
    /// Rows of purchase lines.
    pub purchase_lines: usize,
    /// Rows of stock.
    pub stock_rows: usize,
    /// Rows of transfer lines.
    #[serde(default)]
    pub transfer_lines: usize,
    /// Rows of work orders.
    #[serde(default)]
    pub work_orders: usize,
    /// Different items.
    pub items: usize,
    /// Different sites.
    pub sites: usize,
    /// First date of an open sale.
    pub first_need_date: Option<NaiveDate>,
    /// Last date of an open sale.
    pub last_need_date: Option<NaiveDate>,
    /// Scenarios of the forecasts.
    pub scenarios: BTreeSet<String>,
    /// Number of rows that change no plan, for each table that has some.
    pub rows_without_effect: BTreeMap<String, usize>,
}

/// Returns the ID of a row. The same row of a set has the same ID in each run.
fn row_id(set: Uuid, table: usize, row: usize) -> Uuid {
    // The limits of a set are far below the 32 bits of the row and the 8 bits of the table.
    let place = (table as u128) << 32 | row as u128;
    Uuid::from_u128(set.as_u128() >> 40 << 40 | place)
}

/// Returns the table and the position of a row of this set.
pub(super) fn place(set: Uuid, id: Uuid) -> Option<(&'static str, usize)> {
    let (set, id) = (set.as_u128(), id.as_u128());
    let table = usize::try_from(id >> 32 & 0xff).ok()?;
    let row = usize::try_from(id & 0xffff_ffff).ok()?;
    (set >> 40 == id >> 40).then_some((*TABLES.get(table)?, row))
}

/// An item of the catalog.
#[derive(sqlx::FromRow)]
struct Item {
    number: String,
    unit: Option<String>,
    has_stock: bool,
    unit_type: Uuid,
    whole_units: bool,
}

/// The records of the catalog that the rows name.
pub(super) struct Known {
    timezone: String,
    pool: String,
    /// Subsidiary of each site.
    sites: HashMap<String, String>,
    items: HashMap<String, Item>,
    unit_types: HashMap<String, Uuid>,
    /// Items and sites with a planning policy.
    planned: HashSet<(String, String)>,
    /// Items and sites with an active source.
    sourced: HashSet<(String, String)>,
    /// Items and sites with an active make source whose BOM has an operation.
    made: HashSet<(String, String)>,
    /// Item, origin and destination of each active transfer source.
    lanes: HashSet<(String, String, String)>,
    /// Sites and places in them whose stock MRP does not count.
    closed_places: HashSet<(String, String)>,
}

impl Known {
    pub(super) async fn read(db: &mut PgConnection) -> Result<Self, Error> {
        let (timezone, pool) = sqlx::query_as(
            "SELECT s.timezone, p.number FROM system_setting s, demand_pool p
             WHERE s.singleton_key AND p.is_default",
        )
        .fetch_one(&mut *db)
        .await?;
        let sites: Vec<(String, String)> = sqlx::query_as(
            "SELECT l.number, s.number FROM location l JOIN subsidiary s ON s.id = l.subsidiary_id
             WHERE l.site",
        )
        .fetch_all(&mut *db)
        .await?;
        let items: Vec<Item> = sqlx::query_as(
            "SELECT i.number, u.code AS unit, i.has_stock_uom AS has_stock, i.uom_type_id AS unit_type,
                    y.whole_units
             FROM item i JOIN unit_of_measure_type y ON y.id = i.uom_type_id LEFT JOIN unit_of_measure u ON u.id = i.stock_uom_id",
        )
        .fetch_all(&mut *db)
        .await?;
        let units: Vec<(String, Uuid)> =
            sqlx::query_as("SELECT code, uom_type_id FROM unit_of_measure")
                .fetch_all(&mut *db)
                .await?;
        let planned: Vec<(String, String)> = sqlx::query_as(
            "SELECT i.number, l.number FROM item_planning_policy p JOIN item i ON i.id = p.item_id
             JOIN location l ON l.id = p.site_location_id",
        )
        .fetch_all(&mut *db)
        .await?;
        let sourced: Vec<(String, String)> = sqlx::query_as(
            "SELECT DISTINCT i.number, l.number FROM item_source s JOIN item i ON i.id = s.item_id
             JOIN location l ON l.id = s.site_location_id WHERE s.active",
        )
        .fetch_all(&mut *db)
        .await?;
        let made: Vec<(String, String)> = sqlx::query_as(
            "SELECT DISTINCT i.number, l.number FROM item_source s JOIN item i ON i.id = s.item_id
             JOIN location l ON l.id = s.site_location_id
             WHERE s.active AND s.source_type = 'make' AND EXISTS (
                 SELECT FROM bom_revision r JOIN bom_operation o ON o.bom_revision_id = r.id
                 JOIN bom_operation_status c ON c.id = o.status_id AND c.code = 'active'
                 WHERE r.bom_id = s.bom_id AND r.site_location_id = s.site_location_id
                   AND (s.bom_revision_id IS NULL OR r.id = s.bom_revision_id))",
        )
        .fetch_all(&mut *db)
        .await?;
        let lanes: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT DISTINCT i.number, o.number, l.number FROM item_source s
             JOIN item i ON i.id = s.item_id JOIN location l ON l.id = s.site_location_id
             JOIN location o ON o.id = s.src_site_location_id
             WHERE s.active AND s.source_type = 'transfer'",
        )
        .fetch_all(&mut *db)
        .await?;
        let closed: Vec<(String, String)> = sqlx::query_as(
            "SELECT s.number, l.number FROM location l JOIN location s ON s.id = l.site_location_id
             JOIN location_type t ON t.id = l.type_id WHERE NOT t.nettable",
        )
        .fetch_all(db)
        .await?;
        Ok(Self {
            timezone,
            pool,
            sites: sites.into_iter().collect(),
            items: items
                .into_iter()
                .map(|item| (item.number.clone(), item))
                .collect(),
            unit_types: units.into_iter().collect(),
            planned: planned.into_iter().collect(),
            sourced: sourced.into_iter().collect(),
            made: made.into_iter().collect(),
            lanes: lanes.into_iter().collect(),
            closed_places: closed.into_iter().collect(),
        })
    }
}

/// A text of a time with its instant, if it is a date, and with its day in the planning zone.
type Times = HashMap<String, (Option<String>, Option<NaiveDate>)>;

/// Reads each different time of a document with PostgreSQL, which knows the time zone.
pub(super) async fn times(
    db: &mut PgConnection,
    document: &Map<String, Value>,
    known: &Known,
) -> Result<Times, Error> {
    let rows = document.values().filter_map(Value::as_array).flatten();
    let texts = rows.flat_map(|row| TIMES.iter().filter_map(|field| row.get(*field)?.as_str()));
    let texts: BTreeSet<_> = texts.collect();
    let texts: Vec<_> = texts.into_iter().collect();
    let rows: Vec<(String, Option<String>, Option<NaiveDate>)> = sqlx::query_as(concat!(
        "SELECT v, CASE WHEN is_date THEN to_char(", wamn_mrp::day_start_sql!("v::date", "$2"), "
                       AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') END,
                CASE WHEN is_date THEN v::date
                     WHEN is_time THEN (v::timestamptz AT TIME ZONE $2)::date END
         FROM (SELECT v, v ~ '^[0-9]{4}-[0-9]{2}-[0-9]{2}$' AND pg_input_is_valid(v, 'date') AS is_date,
                      v ~ '^[0-9]{4}-[0-9]{2}-[0-9]{2}[T ]' AND pg_input_is_valid(v, 'timestamptz') AS is_time
               FROM unnest($1::text[]) v) t"),
    )
    .bind(texts)
    .bind(&known.timezone)
    .fetch_all(db)
    .await?;
    let rows = rows.into_iter();
    Ok(rows.map(|(text, at, day)| (text, (at, day))).collect())
}

/// Lost units of work orders by their ID.
pub(crate) type FromBom = BTreeMap<Uuid, Decimal>;

/// A document in the form of the import, with the way back to its original rows.
pub(super) struct Completed {
    pub(super) document: Map<String, Value>,
    pub(super) summary: Summary,
    /// Lost units of each open work order with the operations of the BOM, in its own unit.
    pub(super) from_bom: FromBom,
    set: Uuid,
    /// Position in the original table of each row that the import gets.
    origins: BTreeMap<String, Vec<usize>>,
    /// Faults with positions in the original tables.
    faults: Vec<RowError>,
}

fn text<'a>(row: &'a Row, field: &str) -> Option<&'a str> {
    row.get(field).and_then(Value::as_str)
}

fn number(row: &Row, field: &str) -> Option<Decimal> {
    match row.get(field)? {
        Value::String(text) => text.trim().parse().ok(),
        Value::Number(number) => number.to_string().parse().ok(),
        _ => None,
    }
}

fn is_given(row: &Row, field: &str) -> bool {
    row.get(field).is_some_and(|value| !value.is_null())
}

/// Whether a work order gets the operations and the parts of the BOM when a run reads it.
fn is_from_bom(table: &str, row: &Row) -> bool {
    table == "work_order" && text(row, OPERATIONS) == Some("bom")
}

fn is_open(row: &Row) -> bool {
    text(row, "status").is_none_or(|status| status == "open")
}

/// Whether the row only closes an order of the database, as the demo demand does it.
fn only_closes(row: &Row) -> bool {
    let status = text(row, "status").unwrap_or_default();
    // The import reports a word that is no status.
    ["draft", "closed", "cancelled"].contains(&status)
        && row
            .keys()
            .all(|field| field == "number" || field == "status")
}

/// Returns the number of an order line, also of one that leaves it out.
fn line_number(row: &Row, header: &str) -> Option<String> {
    if let Some(number) = text(row, "number") {
        return Some(number.to_owned());
    }
    let line = row.get("line_number")?.as_i64()?;
    Some(format!("{}-{line}", text(row, header)?))
}

/// Names a row for a message.
pub(super) fn describe(table: &str, row: &Row) -> String {
    let number = match header_of(table) {
        Some(header) => line_number(row, header),
        None => text(row, "number").map(str::to_owned),
    };
    let field = |name| text(row, name).unwrap_or_default();
    number.unwrap_or_else(|| {
        let (item, site, date) = (field("item"), field("site_location"), field("bucket_date"));
        format!("{item} at {site} on {date}")
    })
}

fn rows<'a>(document: &'a Map<String, Value>, table: &str) -> impl Iterator<Item = &'a Row> {
    let rows = document.get(table).and_then(Value::as_array);
    rows.into_iter().flatten().filter_map(Value::as_object)
}

/// The catalog and the facts of all rows that the check of one row needs.
struct Checker<'a> {
    known: &'a Known,
    times: &'a Times,
    /// Site of each open order, by table and number.
    sites: HashMap<(&'a str, &'a str), &'a str>,
    /// Origin of each transfer order.
    origins: HashMap<&'a str, &'a str>,
    /// Orders with a line, by table and number.
    with_lines: HashSet<(&'a str, &'a str)>,
    /// Lines with a release, by table and number.
    released: HashSet<(&'a str, &'a str)>,
    /// Sales lines with units to ship.
    open_sales: HashSet<String>,
    has_forecasts: bool,
}

impl<'a> Checker<'a> {
    fn new(document: &'a Map<String, Value>, known: &'a Known, times: &'a Times) -> Self {
        let mut checker = Self {
            known,
            times,
            sites: HashMap::new(),
            origins: HashMap::new(),
            with_lines: HashSet::new(),
            released: HashSet::new(),
            open_sales: HashSet::new(),
            has_forecasts: rows(document, "demand_forecast").next().is_some(),
        };
        for (header, table, releases, _) in LINES {
            for row in rows(document, header).filter(|row| is_open(row)) {
                let site = text(row, "number").zip(text(row, "site_location"));
                checker
                    .sites
                    .extend(site.map(|(order, site)| ((header, order), site)));
            }
            let orders = rows(document, table).filter_map(|row| text(row, header));
            checker
                .with_lines
                .extend(orders.map(|order| (header, order)));
            let lines = rows(document, releases).filter_map(|row| text(row, table));
            checker.released.extend(lines.map(|line| (table, line)));
        }
        for (header, place) in [
            ("transfer_order", "dst_site_location"),
            ("work_order", "site_location"),
        ] {
            for row in rows(document, header).filter(|row| is_open(row)) {
                let site = text(row, "number").zip(text(row, place));
                let site = site.map(|(order, site)| ((header, order), site));
                checker.sites.extend(site);
            }
        }
        let trips = rows(document, "transfer_order");
        let trips = trips.filter_map(|row| text(row, "number").zip(text(row, "src_site_location")));
        checker.origins.extend(trips);
        for (header, table) in PARENTS {
            let orders = rows(document, table).filter_map(|row| text(row, header));
            let orders = orders.map(|order| (header, order));
            checker.with_lines.extend(orders);
        }
        let open = rows(document, "sales_order_line")
            .filter(|row| checker.is_open_line("sales_order", "fulfilled_quantity", row));
        checker.open_sales = open
            .filter_map(|row| line_number(row, "sales_order"))
            .collect();
        checker
    }

    fn is_released(&self, table: &str, header: &str, row: &Row) -> bool {
        line_number(row, header).is_some_and(|line| self.released.contains(&(table, &*line)))
    }

    /// Returns the site of a row, if the document names it.
    fn site(&self, table: &str, row: &'a Row) -> Option<&'a str> {
        match table {
            "inventory" => match row.get("location")? {
                Value::String(site) => Some(site),
                place => place.get("site_location")?.as_str(),
            },
            "demand_forecast" | "work_order" => text(row, "site_location"),
            _ => {
                let header = header_of(table)?;
                self.sites.get(&(header, text(row, header)?)).copied()
            }
        }
    }

    /// Whether an order line has open units.
    fn is_open_line(&self, header: &str, done: &str, row: &Row) -> bool {
        let order = text(row, header).unwrap_or_default();
        let shipped = number(row, done).unwrap_or_default();
        is_open(row)
            && self.sites.contains_key(&(header, order))
            && number(row, "ordered_quantity").is_none_or(|ordered| ordered > shipped)
    }

    /// Whether the row is an open sale: a line with units to ship, or a release of it.
    fn is_open_sale(&self, table: &str, row: &Row) -> bool {
        let line = match table {
            "sales_order_line" => line_number(row, "sales_order"),
            "sales_order_line_release" => text(row, "sales_order_line").map(str::to_owned),
            _ => None,
        };
        is_open(row) && line.is_some_and(|line| self.open_sales.contains(&line))
    }

    /// Whether a plan of a run can read the row.
    fn has_effect(&self, table: &str, row: &Row) -> bool {
        let positive = |field| number(row, field).is_some_and(|units| units > Decimal::ZERO);
        if let Some((header, _, _, done)) = LINES.into_iter().find(|(_, line, ..)| *line == table) {
            // Shipped units use up a forecast, also after the line is closed.
            return self.is_open_line(header, done, row)
                || (header == "sales_order" && self.has_forecasts && positive(done));
        }
        match table {
            "demand_forecast" => {
                positive("quantity")
                    && text(row, "demand_pool").is_none_or(|pool| pool == self.known.pool)
            }
            "inventory" => {
                let closed = row
                    .get("location")
                    .and_then(Value::as_object)
                    .and_then(|place| {
                        let place = (text(place, "site_location")?, text(place, "number")?);
                        let place = (place.0.to_owned(), place.1.to_owned());
                        Some(self.known.closed_places.contains(&place))
                    });
                positive("quantity")
                    && text(row, "status").is_none_or(|status| status == "active")
                    && closed != Some(true)
            }
            "transfer_order_line" => {
                let order = text(row, "transfer_order").unwrap_or_default();
                let received = number(row, "received_quantity").unwrap_or_default();
                is_open(row)
                    && self.sites.contains_key(&("transfer_order", order))
                    && number(row, "quantity").is_none_or(|units| units > received)
            }
            "work_order" => {
                let built = number(row, "built_quantity").unwrap_or_default();
                is_open(row) && number(row, "quantity").is_none_or(|units| units > built)
            }
            // A finished operation counts too, because the order goes on after it.
            "work_order_operation" | "work_order_operation_line" => true,
            // A closed release takes a part of the shipped units.
            "sales_order_line_release" | "purchase_order_line_release" => {
                is_open(row) || text(row, "status") == Some("closed")
            }
            header => {
                let order = text(row, "number").unwrap_or_default();
                is_open(row) && self.with_lines.contains(&(header, order))
            }
        }
    }

    /// Returns the faults that the import does not find, or only by a slow search.
    fn faults(&self, table: &str, row: &Row) -> Vec<(&'static str, String)> {
        let mut faults = Vec::new();
        for field in QUANTITIES {
            if number(row, field).is_some_and(|units| units < Decimal::ZERO) {
                faults.push((field, NEGATIVE.to_owned()));
            }
        }
        for field in TIMES {
            if self.is_wrong_date(row, field) {
                faults.push((field, "Expected YYYY-MM-DD.".to_owned()));
            }
        }
        if table == "inventory" {
            for field in FOREIGN.into_iter().filter(|field| is_given(row, field)) {
                faults.push((field, "A data set cannot have this field.".to_owned()));
            }
            if is_given(row, "lot") {
                let message = "A data set has no lots. Leave out this field.";
                faults.push(("lot", message.to_owned()));
            }
            if text(row, "type").is_some_and(|name| name != "stock") {
                let message = "A data set can have only the type stock.";
                faults.push(("type", message.to_owned()));
            }
        }
        if let (Some(site), Some(own)) = (text(row, "site_location"), text(row, "subsidiary"))
            && self.known.sites.get(site).is_some_and(|known| known != own)
        {
            let message = format!("The subsidiary {own} is not the one of site {site}.");
            faults.push(("subsidiary", message));
        }
        let line = LINES.into_iter().find(|(_, line, ..)| *line == table);
        if let Some((header, ..)) = line
            && is_open(row)
            && !self.is_released(table, header, row)
        {
            if !is_given(row, "promised_at") && !is_given(row, "requested_at") {
                faults.push((
                    "promised_at",
                    "Give promised_at or requested_at.".to_owned(),
                ));
            }
            if !is_given(row, "ordered_quantity") {
                faults.push(("ordered_quantity", "Give ordered_quantity.".to_owned()));
            }
        }
        if is_from_bom(table, row) && is_given(row, "scrapped_quantity") {
            // The import does not see this field.
            let item = text(row, "item").and_then(|item| self.known.items.get(item));
            let is_whole = item.is_some_and(|item| {
                let unit = text(row, "uom").or(item.unit.as_deref());
                item.whole_units && unit == item.unit.as_deref()
            });
            let message = match number(row, "scrapped_quantity") {
                None => Some("Expected a finite number that fits numeric(18,6)."),
                Some(units) if is_whole && !units.fract().is_zero() => {
                    Some("The item has whole units. Give a whole number.")
                }
                Some(_) => None,
            };
            faults.extend(message.map(|text| ("scrapped_quantity", text.to_owned())));
        }
        let received = number(row, "received_quantity").unwrap_or_default();
        if table == "transfer_order_line"
            && received > number(row, "fulfilled_quantity").unwrap_or_default()
        {
            let message = "More units arrived than left. Give the units that left in \
                           fulfilled_quantity.";
            faults.push(("received_quantity", message.to_owned()));
        }
        let dates: &[_] = match table {
            "transfer_order" => &["delivery_at"],
            "work_order" => &["required_completion_at", "planned_end_at"],
            _ => &[],
        };
        if is_open(row)
            && let Some(first) = dates.first()
            && !dates.iter().any(|field| is_given(row, field))
        {
            faults.push((first, format!("Give {}.", dates.join(" or "))));
        }
        faults.extend(self.item_fault(table, row));
        faults
    }

    // The start of a run names only ten items without a source, and a stored set cannot
    // change. So the user learns all of them here.
    fn item_fault(&self, table: &str, row: &Row) -> Option<(&'static str, String)> {
        let item = self.known.items.get(text(row, "item")?)?;
        let name = &item.number;
        if table == "inventory" && !item.has_stock {
            return Some(("item", format!("Item {name} has no stock.")));
        }
        if let Some(unit) = text(row, "uom")
            && self
                .known
                .unit_types
                .get(unit)
                .is_some_and(|known| *known != item.unit_type)
        {
            return Some((
                "uom",
                format!("The unit {unit} does not fit the item {name}."),
            ));
        }
        let site = self
            .site(table, row)
            .filter(|site| self.known.sites.contains_key(*site))?;
        if !self.has_effect(table, row) {
            return None;
        }
        let place = (name.clone(), site.to_owned());
        let message = if !self.known.sourced.contains(&place) {
            format!("Item {name} has no source at site {site}. Add a source or remove the row.")
        } else if !self.known.planned.contains(&place) {
            format!("Item {name} has no planning policy at site {site}.")
        } else if is_from_bom(table, row) && !self.known.made.contains(&place) {
            format!("Item {name} has no make source with operations at site {site}.")
        } else {
            let origin = self.missing_origin(table, row, &place)?;
            format!("Item {name} has no transfer source from site {origin} to site {site}.")
        };
        Some(("item", message))
    }

    // The origin of a transfer line without a transfer source.
    fn missing_origin(&self, table: &str, row: &Row, place: &(String, String)) -> Option<&str> {
        if table != "transfer_order_line" {
            return None;
        }
        let origin = *self.origins.get(text(row, "transfer_order")?)?;
        // The import reports an unknown site.
        self.known.sites.get(origin)?;
        let lane = (place.0.clone(), origin.to_owned(), place.1.clone());
        (!self.known.lanes.contains(&lane)).then_some(origin)
    }

    fn is_wrong_date(&self, row: &Row, field: &str) -> bool {
        text(row, field).is_some_and(|text| {
            text.len() == "2026-01-31".len()
                && self.times.get(text).is_none_or(|(at, _)| at.is_none())
        })
    }

    /// Returns the row with the values that a data set can omit.
    fn fill(&self, table: &str, row: &Row) -> Row {
        let mut filled = row.clone();
        if table == "inventory" {
            for field in FOREIGN.iter().chain(&["lot"]) {
                filled.remove(*field);
            }
        }
        if is_from_bom(table, row) {
            filled.remove(OPERATIONS);
            filled.remove("scrapped_quantity");
        }
        if table == "transfer_order_line" {
            // A larger number has a fault of its own.
            let left = number(row, "fulfilled_quantity").unwrap_or_default();
            if number(row, "received_quantity").is_some_and(|units| units > left) {
                filled.remove("received_quantity");
            }
        }
        // A wrong value has a fault of its own. The import then checks all others.
        for field in QUANTITIES {
            if number(row, field).is_some_and(|units| units < Decimal::ZERO) {
                filled.insert(field.into(), "0".into());
            }
        }
        for field in TIMES {
            if self.is_wrong_date(row, field) {
                filled.remove(field);
            } else if let Some((Some(at), _)) =
                text(row, field).and_then(|text| self.times.get(text))
            {
                filled.insert(field.into(), at.as_str().into());
            }
        }
        for field in filled_fields(table) {
            if is_given(row, field) {
                continue;
            }
            let value = match *field {
                "type" if table == "inventory" => Some("stock".to_owned()),
                "type" if table == "work_order_operation_line" => Some("input".to_owned()),
                "type" => Some("standard".to_owned()),
                "status" if table == "inventory" => Some("active".to_owned()),
                "status" => Some("open".to_owned()),
                "demand_pool" => Some(self.known.pool.clone()),
                "subsidiary" => {
                    let site = text(row, "site_location");
                    site.and_then(|site| self.known.sites.get(site)).cloned()
                }
                "uom" => {
                    let item = text(row, "item").and_then(|item| self.known.items.get(item));
                    item.and_then(|item| item.unit.clone())
                }
                "number" => match header_of(table) {
                    Some(header) => line_number(row, header),
                    None => LINES.iter().find_map(|(_, line, releases, _)| {
                        let number = row.get("release_number")?.as_i64()?;
                        let line = text(row, line).filter(|_| table == *releases)?;
                        Some(format!("{line}-{number}"))
                    }),
                },
                other => unreachable!("{other} is not a field that a data set can omit"),
            };
            filled.remove(*field);
            filled.extend(value.map(|value| ((*field).to_owned(), value.into())));
        }
        filled
    }
}

/// Fields that a row can omit and the import needs.
fn filled_fields(table: &str) -> &'static [&'static str] {
    match table {
        "sales_order" | "purchase_order" => &["type", "status", "subsidiary"],
        "transfer_order" => &["type", "status"],
        "work_order" => &["type", "status", "subsidiary", "uom", "demand_pool"],
        "work_order_operation" => &["type", "status", "number"],
        "work_order_operation_line" => &["type", "status", "number", "uom", "demand_pool"],
        "sales_order_line" | "purchase_order_line" | "transfer_order_line" => {
            &["status", "number", "uom", "demand_pool"]
        }
        "sales_order_line_release" | "purchase_order_line_release" => &["type", "status", "number"],
        "demand_forecast" => &["uom", "demand_pool"],
        "inventory" => &["type", "status", "uom", "demand_pool"],
        _ => &[],
    }
}

/// Fills the omitted values of a document and checks what the import does not find.
pub(super) async fn complete(
    db: &mut PgConnection,
    set: Uuid,
    document: &Map<String, Value>,
    known: &Known,
    times: &Times,
) -> Result<Completed, Error> {
    let checker = Checker::new(document, known, times);
    let mut done = Completed {
        document: Map::new(),
        summary: Summary::default(),
        from_bom: FromBom::new(),
        set,
        origins: BTreeMap::new(),
        faults: Vec::new(),
    };
    let summary = &mut done.summary;
    let (mut items, mut sites) = (BTreeSet::new(), BTreeSet::new());
    let mut promised = Vec::new();
    let mut requested = Vec::new();
    let mut firm = Vec::new();
    for (table, value) in document {
        if !TABLES.contains(&&**table) {
            let message = format!("A data set cannot have the table {table} yet.");
            done.faults.push(RowError::new(table, 0, "", message));
            continue;
        }
        // The import reports a value that is no list and a row that is no object.
        let Value::Array(rows) = value else {
            done.document.insert(table.clone(), value.clone());
            continue;
        };
        let mut filled = Vec::with_capacity(rows.len());
        let mut origins = Vec::with_capacity(rows.len());
        for (index, value) in rows.iter().enumerate() {
            let Value::Object(row) = value else {
                filled.push(value.clone());
                origins.push(index);
                continue;
            };
            items.extend(text(row, "item"));
            sites.extend(text(row, "site_location").or_else(|| checker.site(table, row)));
            if checker.is_open_sale(table, row) {
                summary.has_orders = true;
                // Use the original date even when the planning zone skipped that day.
                let day = |field| times.get(text(row, field)?)?.1;
                let scheduled = day("scheduled_at");
                promised.push(scheduled.or_else(|| day("promised_at")));
                requested.push(scheduled.or_else(|| day("requested_at")));
                firm.push(is_given(row, "firmed_at"));
            }
            if checker.has_effect(table, row) {
                match table.as_str() {
                    "demand_forecast" => {
                        let scenario = text(row, "scenario").unwrap_or("baseline");
                        summary.scenarios.insert(scenario.to_owned());
                    }
                    "inventory" => summary.has_stock = true,
                    _ => {}
                }
            } else {
                *summary
                    .rows_without_effect
                    .entry(table.clone())
                    .or_default() += 1;
            }
            if only_closes(row) {
                continue;
            }
            let faults = checker.faults(table, row).into_iter();
            done.faults
                .extend(faults.map(|(field, message)| RowError::new(table, index, field, message)));
            if is_from_bom(table, row)
                && let Some(place) = TABLES.iter().position(|known| known == table)
            {
                let lost = number(row, "scrapped_quantity").unwrap_or_default();
                done.from_bom.insert(row_id(set, place, index), lost);
            }
            filled.push(Value::Object(checker.fill(table, row)));
            origins.push(index);
        }
        done.document.insert(table.clone(), Value::Array(filled));
        done.origins.insert(table.clone(), origins);
    }
    let count = |table| rows(document, table).count();
    summary.sales_orders = count("sales_order");
    summary.sales_lines = count("sales_order_line");
    summary.forecast_rows = count("demand_forecast");
    summary.purchase_lines = count("purchase_order_line");
    summary.stock_rows = count("inventory");
    summary.transfer_lines = count("transfer_order_line");
    summary.work_orders = count("work_order");
    (summary.items, summary.sites) = (items.len(), sites.len());
    (summary.first_need_date, summary.last_need_date) = sqlx::query_as(
        "SELECT min(day), max(day) FROM (
             SELECT sales_line_date(sales_date, p, r, CASE WHEN firm THEN now() END) AS day
             FROM system_setting, unnest($1::date[], $2::date[], $3::bool[]) d(p,r,firm)
             WHERE singleton_key
         ) sales",
    )
    .bind(promised)
    .bind(requested)
    .bind(firm)
    .fetch_one(db)
    .await?;
    Ok(done)
}

impl Completed {
    /// Returns the ID of a row that the import gets.
    pub(super) fn id(&self, table: &str, position: usize) -> Option<String> {
        let row = *self.origins.get(table)?.get(position)?;
        let place = TABLES.iter().position(|known| *known == table)?;
        Some(match table {
            "inventory" => format!("DS-{row}"),
            _ => row_id(self.set, place, row).to_string(),
        })
    }

    /// Joins the own faults with those of the import. Equal faults of several rows are one.
    pub(super) fn faults(
        &self,
        document: &Map<String, Value>,
        known: &Known,
        found: Vec<RowError>,
    ) -> Vec<RowFault> {
        let found = found.into_iter().filter_map(|mut error| {
            let origin = self
                .origins
                .get(&error.table)
                .and_then(|rows| rows.get(error.row));
            error.row = origin.copied().unwrap_or(error.row);
            let row = document
                .get(&error.table)?
                .get(error.row)
                .and_then(Value::as_object);
            match row {
                Some(row) => readable(error, row, known),
                None => Some(error),
            }
        });
        let mut errors: Vec<_> = self.faults.iter().cloned().chain(found).collect();
        errors.sort_by(|a, b| (&a.table, a.row).cmp(&(&b.table, b.row)));
        let mut faults: Vec<RowFault> = Vec::new();
        let mut places = HashMap::new();
        for error in errors {
            let row = document
                .get(&error.table)
                .and_then(|rows| rows.get(error.row));
            let value = row
                .and_then(|row| row.get(&error.field))
                .filter(|value| !value.is_null());
            let value = value.map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            });
            // Each credit line has its own number.
            let same = value.clone().filter(|_| error.message != NEGATIVE);
            let key = (
                error.table.clone(),
                error.field.clone(),
                same,
                error.message.clone(),
            );
            let place = *places.entry(key).or_insert(faults.len());
            if let Some(fault) = faults.get_mut(place) {
                fault.count += 1;
                continue;
            }
            faults.push(RowFault {
                table: error.table,
                row: error.row,
                field: error.field,
                value,
                count: 1,
                message: error.message,
            });
        }
        faults
    }
}

/// Changes a fault of the import to what the user wrote. Nothing remains of a fault that only
/// follows from another one.
fn readable(mut error: RowError, row: &Row, known: &Known) -> Option<RowError> {
    let is_filled =
        filled_fields(&error.table).contains(&&*error.field) && !is_given(row, &error.field);
    if is_filled && error.message == MISSING {
        // The value behind it is wrong and has its own fault, except for an item without a unit.
        let item = text(row, "item").filter(|_| error.field == "uom")?;
        known.items.get(item)?;
        error.message = "This item has no stock unit. Give uom.".to_owned();
    }
    if error.message.starts_with("Unknown ") && error.message.ends_with("_status.") {
        let codes = match error.table.as_str() {
            "inventory" => "active, inspection or defective",
            "work_order_operation" => "open, closed, cancelled or bypassed",
            "work_order_operation_line" => "open, closed or cancelled",
            _ => "draft, open, closed or cancelled",
        };
        error.message = format!("Use {codes}.");
    }
    if is_filled
        && error.field == "number"
        && error.message == "Duplicate row."
        && let Some(header) = header_of(&error.table)
    {
        let line = row
            .get("line_number")
            .map(ToString::to_string)
            .unwrap_or_default();
        let order = text(row, header).unwrap_or_default();
        error.message = format!("Line {line} of {order} is there twice.");
        error.field = "line_number".to_owned();
    }
    Some(error)
}

#[sqlx::test(migrations = "../../migrations")]
async fn date_in_order_uses_first_midnight(
    mut db: sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> anyhow::Result<()> {
    let mut known = Known::read(&mut db).await?;
    known.timezone = "America/Havana".into();
    let doc = Map::from_iter([(
        "purchase_order".into(),
        serde_json::json!([{"issued_at": "2024-11-03"}]),
    )]);
    let found = times(&mut db, &doc, &known).await?;
    // The first midnight uses UTC minus four. The next uses UTC minus five.
    assert_eq!(
        found["2024-11-03"].0.as_deref(),
        Some("2024-11-03T04:00:00Z")
    );
    Ok(())
}
