//! Data sets from CSV files. Each file becomes rows in the form of the import.

use std::collections::{BTreeMap, HashMap};

use axum::http::StatusCode;
use csv::StringRecord;
use serde_json::{Map, Value, json};
use wamn_sim::{MAX_ROWS, OPERATIONS, RowFault};

use super::FAULTS;
use crate::{Error, forecast_csv::for_each_record};

type Row = Map<String, Value>;

/// One of the files with its columns and its tables.
struct File {
    name: &'static str,
    required: &'static [&'static str],
    optional: &'static [&'static str],
    table: &'static str,
    /// Table of the orders with the columns that each line of an order repeats.
    header: Option<(&'static str, &'static [&'static str])>,
}

const FILES: [File; 6] = [
    File {
        name: "sales",
        required: &[
            "sales_order",
            "line_number",
            "customer",
            "site_location",
            "item",
            "ordered_quantity",
            "promised_at",
        ],
        optional: &[
            "uom",
            "fulfilled_quantity",
            "requested_at",
            "firmed_at",
            "status",
        ],
        table: "sales_order_line",
        header: Some(("sales_order", &["customer", "site_location"])),
    },
    File {
        name: "forecasts",
        required: &["item", "site_location", "bucket_date", "quantity"],
        optional: &["uom", "scenario"],
        table: "demand_forecast",
        header: None,
    },
    File {
        name: "purchases",
        required: &[
            "purchase_order",
            "line_number",
            "vendor",
            "site_location",
            "item",
            "ordered_quantity",
            "promised_at",
        ],
        optional: &["uom", "received_quantity", "requested_at", "status"],
        table: "purchase_order_line",
        header: Some(("purchase_order", &["vendor", "site_location"])),
    },
    File {
        name: "transfers",
        required: &[
            "transfer_order",
            "line_number",
            "src_site_location",
            "dst_site_location",
            "item",
            "quantity",
            "dispatch_at",
            "delivery_at",
        ],
        optional: &["uom", "fulfilled_quantity", "received_quantity", "status"],
        table: "transfer_order_line",
        header: Some((
            "transfer_order",
            &[
                "src_site_location",
                "dst_site_location",
                "dispatch_at",
                "delivery_at",
            ],
        )),
    },
    File {
        name: "work_orders",
        required: &[
            "work_order",
            "site_location",
            "item",
            "quantity",
            "required_completion_at",
        ],
        optional: &[
            "uom",
            "built_quantity",
            "scrapped_quantity",
            "planned_start_at",
            "status",
        ],
        table: "work_order",
        header: None,
    },
    File {
        name: "stock",
        required: &["item", "site_location", "quantity"],
        optional: &["uom", "status"],
        table: "inventory",
        header: None,
    },
];

/// The rows of all files with the way back to their lines.
#[derive(Default)]
pub(super) struct Rows {
    pub(super) document: Map<String, Value>,
    /// Line in the file of each row, by table.
    lines: BTreeMap<&'static str, Vec<usize>>,
    /// The first faults that have no row of a table, at most [FAULTS].
    pub(super) faults: Vec<Value>,
    /// Number of all these faults.
    pub(super) faults_total: usize,
    /// Lines of all files with a value, without the headers.
    count: usize,
}

/// Reads the files of an upload by their names.
pub(super) fn read(files: &BTreeMap<String, String>) -> Result<Rows, Error> {
    let mut rows = Rows::default();
    for (name, text) in files {
        match FILES.iter().find(|file| file.name == name) {
            Some(file) => rows.add(file, text)?,
            None => {
                let message = "Use sales, forecasts, purchases, transfers, work_orders or stock.";
                rows.fault(name, None, "", None, message);
            }
        }
    }
    Ok(rows)
}

impl Rows {
    fn fault(
        &mut self,
        file: &str,
        line: Option<usize>,
        field: &str,
        value: Option<&str>,
        message: &str,
    ) {
        self.faults_total += 1;
        // A wrong file can have a fault in each line.
        if self.faults.len() >= FAULTS {
            return;
        }
        self.faults.push(json!({
            "file": file, "line": line, "table": null, "row": null, "field": field,
            "value": value, "count": 1, "message": message
        }));
    }

    fn add(&mut self, file: &File, text: &str) -> Result<(), Error> {
        // Absent before the header.
        let mut header: Option<(Vec<String>, bool)> = None;
        let mut orders = HashMap::new();
        for_each_record(text, |line, record| {
            let Some((header, has_columns)) = &header else {
                let names: Vec<_> = record.iter().map(|name| name.trim().to_owned()).collect();
                let has_columns = self.has_columns(file, line, &names);
                header = Some((names, has_columns));
                return Ok(());
            };
            // A spreadsheet can write empty lines after the last row.
            if !has_columns || record.iter().all(|cell| cell.trim().is_empty()) {
                return Ok(());
            }
            self.count += 1;
            if self.count > MAX_ROWS {
                return Err(Error::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("The data set has more than {MAX_ROWS} rows. This is the limit."),
                ));
            }
            if record.iter().any(|cell| cell.contains('\u{fffd}')) {
                let message = "This line is not UTF-8. Save the file as UTF-8.";
                self.fault(file.name, Some(line), "", None, message);
                return Ok(());
            }
            if record.len() != header.len() {
                let message = format!(
                    "The line has {} columns, but the header has {}.",
                    record.len(),
                    header.len()
                );
                self.fault(file.name, Some(line), "", None, &message);
                return Ok(());
            }
            let mut row = cells(header, record);
            if let Some((table, fields)) = file.header {
                self.add_order(file, line, (table, fields), &mut row, &mut orders);
            } else if file.table == "inventory" {
                // The table can also name a place in the site.
                if let Some(site) = row.remove("site_location") {
                    row.insert("location".to_owned(), site);
                }
            } else if file.table == "work_order" {
                if let Some(number) = row.remove("work_order") {
                    row.insert("number".to_owned(), number);
                }
                // A run takes them from the BOM of its start, so a later BOM is no problem.
                row.insert(OPERATIONS.to_owned(), "bom".into());
            }
            self.push(file.table, line, row);
            Ok(())
        })?;
        if header.is_none() {
            self.fault(file.name, None, "", None, "The file has no header.");
        }
        Ok(())
    }

    fn has_columns(&mut self, file: &File, line: usize, header: &[String]) -> bool {
        if let [only] = header
            && only.contains([';', '\t'])
        {
            let message = "Use a comma between the columns.";
            self.fault(file.name, Some(line), "", None, message);
            return false;
        }
        let before = self.faults_total;
        for (index, name) in header.iter().map(String::as_str).enumerate() {
            if !file.required.contains(&name) && !file.optional.contains(&name) {
                self.fault(file.name, Some(line), name, None, "Unknown column.");
            } else if header[..index].iter().any(|other| other == name) {
                self.fault(file.name, Some(line), name, None, "Repeated column.");
            }
        }
        for name in file.required {
            if !header.iter().any(|column| column == name) {
                self.fault(file.name, Some(line), name, None, "Missing column.");
            }
        }
        self.faults_total == before
    }

    /// Moves the columns of the order from its line to a row of the order.
    fn add_order(
        &mut self,
        file: &File,
        line: usize,
        (table, fields): (&'static str, &[&str]),
        row: &mut Row,
        orders: &mut HashMap<String, (usize, Row)>,
    ) {
        let order: Row = fields
            .iter()
            .filter_map(|field| row.remove_entry(*field))
            .collect();
        // The import reports a line without an order.
        let Some(number) = row.get(table).and_then(Value::as_str) else {
            return;
        };
        let Some((first, known)) = orders.get(number) else {
            orders.insert(number.to_owned(), (line, order.clone()));
            let mut order = order;
            order.insert("number".to_owned(), number.into());
            self.push(table, line, order);
            return;
        };
        let message = format!("Differs from line {first} of the same order.");
        for field in fields.iter().copied() {
            let value = order.get(field);
            if value != known.get(field) {
                let value = value.and_then(Value::as_str);
                self.fault(file.name, Some(line), field, value, &message);
            }
        }
    }

    fn push(&mut self, table: &'static str, line: usize, row: Row) {
        let rows = self
            .document
            .entry(table)
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(rows) = rows {
            rows.push(Value::Object(row));
        }
        self.lines.entry(table).or_default().push(line);
    }

    /// Names the file, the line and the column of a wrong row.
    pub(super) fn describe(&self, fault: &RowFault) -> Value {
        let mut described = json!(fault);
        let table = fault.table.as_str();
        let of_table = |file: &&File| {
            file.table == table || file.header.is_some_and(|(header, _)| header == table)
        };
        let file = FILES.iter().find(of_table);
        let line = self.lines.get(table).and_then(|lines| lines.get(fault.row));
        described["file"] = json!(file.map(|file| file.name));
        described["line"] = json!(line);
        match fault.field.as_str() {
            "location" => described["field"] = json!("site_location"),
            "number" => described["field"] = json!(table.trim_end_matches("_line")),
            _ => {}
        }
        described
    }
}

/// Returns the cells of a line by column, without the empty ones.
fn cells(header: &[String], record: &StringRecord) -> Row {
    let cells = header.iter().zip(record.iter().map(str::trim));
    let cells = cells.filter(|(_, cell)| !cell.is_empty());
    cells
        .map(|(name, cell)| {
            let value = match cell.parse::<i32>() {
                Ok(number) if name == "line_number" => json!(number),
                _ => json!(cell),
            };
            (name.clone(), value)
        })
        .collect()
}
