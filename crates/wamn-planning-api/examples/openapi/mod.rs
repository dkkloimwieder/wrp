//! Build the document outside the service. Share the import and read table lists.

mod calls;
mod clear;
mod item_check;
mod metric;
#[path = "../../src/readable.rs"]
mod readable;
#[path = "../../src/import/records.rs"]
mod records;
mod simulation;
#[path = "../../src/tables.rs"]
mod tables;

use std::collections::BTreeMap;

use anyhow::{Result, bail, ensure};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Row};
use wamn_import::catalog;

type Properties = Map<String, Value>;
type ColumnTypes = BTreeMap<String, String>;
type TableColumns = BTreeMap<&'static str, ColumnTypes>;

fn reference(name: &str) -> Value {
    json!({"$ref":format!("#/components/schemas/{name}")})
}

fn array(items: Value) -> Value {
    json!({"type":"array","items":items})
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

fn complete(properties: Value) -> Value {
    let Value::Object(fields) = &properties else {
        unreachable!("Object properties must be a map")
    };
    let required: Vec<_> = fields.keys().cloned().collect();
    let mut schema = object(properties, &[]);
    schema["required"] = json!(required);
    schema
}

fn nullable(mut schema: Value) -> Value {
    let types = &mut schema["type"];
    if !types.is_array() {
        *types = json!([types]);
    }
    if let Some(list) = types.as_array_mut() {
        list.push(json!("null"));
    }
    if let Some(list) = schema.get_mut("enum").and_then(Value::as_array_mut) {
        list.push(Value::Null);
    }
    schema
}

fn column(field: &str, ty: &str) -> Result<Value> {
    Ok(match ty {
        "text" => json!({"type":"string"}),
        "boolean" => json!({"type":"boolean"}),
        "smallint" | "integer" | "bigint" => json!({"type":"integer"}),
        "uuid" => json!({"type":"string","format":"uuid"}),
        "date" => json!({"type":"string","format":"date"}),
        "timestamp with time zone" => json!({"type":"string","format":"date-time"}),
        "time without time zone" => {
            json!({"type":"string","description":"Local time without an offset."})
        }
        "numeric" => {
            json!({"type":"string","description":"Decimal without trailing fractional zeros."})
        }
        "jsonb" if field == "route_yields" => json!({
            "type":"object",
            "description":"Frozen operation and input percentages in route order. Component settings use their BOM line IDs. Missing percentages mean 100.",
            "properties":{
                "stock":{"type":"string"},
                "ids":{"type":"array","items":{"type":"string","format":"uuid"}},
                "steps":{"type":"array","items":{"type":"string"}},
                "inputs":{"type":"array","items":{"type":"string"}}
            },
            "additionalProperties":{
                "type":"object",
                "properties":{
                    "numerator":{"type":"string"},
                    "denominator":{"type":"string"},
                    "operation":{"type":["string","null"]},
                    "stock":{"type":["string","null"]},
                    "pct":{"type":"string"},
                    "variable":{"type":"boolean"},
                    "rate":{"type":"string"},
                    "conversion":{"type":"string"}
                }
            }
        }),
        "jsonb" => array(reference("SimulationWorkCenterHours")),
        _ => bail!("Unknown read column type {ty}."),
    })
}

/// Explains columns whose meaning the name does not give.
fn notes(table: &str) -> &'static [(&'static str, &'static str)] {
    match table {
        "mrp_planned_order" | "mrp_firm_planned_order" => &[
            (
                "mrp_start_date",
                "Original start date in MRP. The schedule can move the actual start.",
            ),
            (
                "mrp_due_date",
                "Date of the need covered by the order. A later finish does not change this date.",
            ),
        ],
        "sched_transfer" => &[
            (
                "qty",
                "Quantity that still awaits dispatch, in the base unit of the item.",
            ),
            (
                "planned_dispatch_at",
                "Dispatch in the MRP plan or on the transfer order. Null if the goods can leave at once.",
            ),
            (
                "due_at",
                "Start of the receipt date, or the delivery time of the transfer order. Without a delivery time, the end of the horizon.",
            ),
            (
                "arrival_at",
                "Arrival at the destination before goods processing.",
            ),
            (
                "available_at",
                "Arrival plus goods processing at the destination. Null for a scheduled transfer only if the destination has no later working day.",
            ),
            (
                "late_s",
                "Seconds from the due time to a later arrival, otherwise zero.",
            ),
            (
                "supplying_operation_schedule_id",
                "Link for display only. The scheduled operation that supplies the transfer and finishes last, or null.",
            ),
            (
                "receiving_operation_schedule_id",
                "Link for display only. The scheduled operation that uses the goods and starts first, or null.",
            ),
        ],
        "sched_run" => &[
            (
                "explained",
                "Whether the run has an explanation. Read this first. If it is false, sched_start_reason, sched_gap, sched_center_day, sched_sale, sched_holder and sched_holder_sale have no rows for the run, and that does not mean zero.",
            ),
            (
                "part_holders",
                "Number of parts with a value above zero, also those beyond the 2,000 rows of sched_holder. Null without an explanation.",
            ),
            (
                "order_holders",
                "Number of orders with a value above zero. Null without an explanation.",
            ),
            (
                "operation_holders",
                "Number of operations with a value above zero. Null without an explanation.",
            ),
            (
                "transfer_holders",
                "Number of transfers with a value above zero. Null without an explanation.",
            ),
            (
                "work_center_holders",
                "Number of work centers, also those with the value zero. Null without an explanation.",
            ),
            (
                "saved_stopped",
                "Whether the limit of 2,000,000 new times stopped the calculation of the saved values. If it is true, some parts and orders that have a place for saved values have null there. Null without an explanation and for a run before migration 0022.",
            ),
        ],
        "sched_start_reason" => &[
            ("id", "ID of the operation schedule or of the transfer."),
            (
                "reason",
                "The last condition of the start. For equal times the first of part, transfer, supplying_order, previous_operation, release_date and schedule_start wins. station: the work was ready, but its station had other work. Work without a place has the status_reason of the schedule. Work with invalid data has no row here. Its status_reason in sched_operation_schedule or sched_transfer is invalid_data. A closed day never changes the reason, so the reason of a transfer can differ from its status_reason.",
            ),
            (
                "holder_item_id",
                "The part that held the work, at the site of the work.",
            ),
            (
                "holder_order_id",
                "Only for an order with invalid data. A scheduled order holds work with one of its operations.",
            ),
            (
                "ready_at",
                "Latest time of all conditions except the station. Null without a place.",
            ),
            (
                "first_start_at",
                "Start on the same station without other work. Null for a transfer or without a place.",
            ),
            (
                "wait_s",
                "Open seconds of the station from first_start_at to the start. Closed time does not count.",
            ),
            (
                "improved_start_at",
                "Start without the last condition. The order of the work on the station stays. Null for a transfer, an operation without work or without a place.",
            ),
            (
                "gain_s",
                "Open seconds of the station from improved_start_at to the start. Zero if another condition has the same time.",
            ),
            (
                "holder_due_later",
                "Whether the station did the work of an order with a later due time first. An order without a due time counts as later than each dated one. With the rules critical_ratio and latest_start this is normal, because a job with more work left can go first. The rule is in sched_run.priority_policy. Null for a transfer or without a place.",
            ),
            (
                "late_sale",
                "Whether the work is on the path of a late sale.",
            ),
        ],
        "sched_gap" => &[
            ("start_at", "First open second of the gap."),
            (
                "end_at",
                "Start of the next operation or of the next gap, or the end of the horizon. A gap can include closed nights.",
            ),
            ("open_s", "Open seconds of the station in the gap."),
            (
                "reason",
                "What the next operation waited for. does_not_fit: it was ready, but did not fit before the closing time. For the other reasons, its row in sched_start_reason has the holder.",
            ),
            (
                "before_late_sale",
                "Whether the next operation is on the path of a late sale.",
            ),
        ],
        "sched_center_day" => &[
            (
                "group_id",
                "The work center, if it is a group. A station of several groups counts in each one, so never add work centers.",
            ),
            (
                "resource_id",
                "The work center, if it is one station outside of all groups or with an operation that names it.",
            ),
            (
                "open_s",
                "Open seconds of all stations. It is the sum of setup_s, run_s, held_s and the seven gaps.",
            ),
            (
                "held_s",
                "Open seconds between setup and run in which an operation held a station and did nothing.",
            ),
            (
                "wait_s",
                "Open seconds of this day in which operations waited for their station.",
            ),
            (
                "late_sales",
                "Late sales with a wait on their path that began here on this day. Never add days, because one sale can count on several days.",
            ),
            ("late_days", "Days late of these sales."),
        ],
        "sched_sale" => &[
            (
                "need_date",
                "Need date of the supply that decides the end. Releases have their own dates.",
            ),
            (
                "usable_at",
                "When the last direct production ends or the last transfer is usable, as in the summary. Null without a date.",
            ),
            (
                "late_s",
                "Seconds from midnight at the end of the need date, zero if on time. Null without a date.",
            ),
            ("late_days", "The same delay in days, rounded up."),
            (
                "reason",
                "Why the sale has no date. invalid_data: its supply has invalid data. not_in_schedule: the schedule does not contain its production, for example because the last operation runs now.",
            ),
            (
                "last_operation_id",
                "First step of the path, if it is an operation. It decides the end or has no place.",
            ),
            (
                "last_transfer_id",
                "First step of the path, if it is a transfer.",
            ),
            (
                "last_order_id",
                "First step of the path, if it is an order with invalid data.",
            ),
        ],
        "sched_holder" => &[
            (
                "holder_type",
                "Each type has at most 2,000 rows, those with the most sales without a date first. Half of the places are for the most sales without a date and half for the most days late. Free places of one half go to the other one. sched_run has the number of all holders. Values of two holders overlap, so never add them.",
            ),
            ("item_id", "The part, with site_location_id."),
            (
                "group_id",
                "The work center, or the one at which the operation runs.",
            ),
            (
                "late_sales",
                "Late sales with the holder on their path. For a work center, late sales whose path waits at one of its stations at least one time.",
            ),
            (
                "late_sales_own",
                "The part of late_sales with the holder before the first wait for a station. The other columns that end with _own follow the same rule. Null for a work center.",
            ),
            (
                "late_sales_other",
                "late_sales minus late_sales_own. Null for a work center.",
            ),
            (
                "unscheduled_sales",
                "Sales without a date with the holder on their path. They have no late days. Null for a work center.",
            ),
            (
                "gap_s",
                "Open seconds of the gaps whose next operation waits directly for this holder. Null for a work center.",
            ),
            (
                "gap_path_s",
                "Open seconds of the gaps whose next operation has the holder on its path. For a work center, only gaps at stations outside of it, before work with a wait at the center on its path.",
            ),
            (
                "gap_late_s",
                "The seconds of gap_path_s before operations on the path of a late sale.",
            ),
            (
                "saved_s_own",
                "Seconds late that disappear without the holder, for the sales of late_s_own. The station and the order of all other work stay, so only a new schedule proves the effect. Up to 100 parts and 100 orders have the four saved values: 50 with the most sales without a date and 50 with the most days late. Free places of one half go to the other one. Null means not calculated, zero means that nothing is saved.",
            ),
            ("saved_s_other", "The same for the sales of late_s_other."),
            (
                "saved_days_own",
                "Days late before minus days late after, each rounded up, for the sales of late_days_own.",
            ),
            (
                "saved_days_other",
                "The same for the sales of late_days_other.",
            ),
        ],
        "sched_holder_sale" => &[
            (
                "holder_id",
                "ID in sched_holder. Only the parts and orders with saved values have rows, up to 100 of each type.",
            ),
            (
                "own",
                "Whether the holder is on the path of the sale before the first wait for a station.",
            ),
            (
                "late_s",
                "Seconds late of the sale. Null for a sale without a date.",
            ),
            (
                "saved_s",
                "Seconds late that disappear without the holder. Null for a sale without a date or without a calculation.",
            ),
            ("customer_id", "Customer of the sale, for filters."),
            ("need_date", "Need date of the sale, for filters."),
        ],
        "sim_result" => &[
            ("condition_number", CONDITION),
            (
                "work_centers",
                "Hours of each work center in this trial, also of one without work.",
            ),
            (
                "job_cost_at_standard",
                "Minus output_standard_cost this is the sum of cause_lot_size, cause_run_time, cause_material, cause_scrap and cause_source.",
            ),
            (
                "loss_value",
                "Run cost of the jobs without good units. It is already part of job_cost_at_standard.",
            ),
            (
                "scrapped_value",
                "Parts at estimated cost and work of the lost units until their loss. The other values already have this cost. Null for a run from before this value.",
            ),
            (
                "reduced_orders",
                "Work orders and transfers whose quantity fell for the first time in the counted days. Null for a run from before this value.",
            ),
            (
                "stop_open_hours",
                "The part of the stop hours in the open hours of the stations. Null for a run from before this value.",
            ),
        ],
        "sim_item_cost" => &[
            ("condition_number", CONDITION),
            (
                "units",
                "Good units made, bought and transferred, over all trials.",
            ),
            ("standard_cost", "Estimated cost of one unit."),
            (
                "run_cost",
                "Cost of one unit in the simulation. Null if units is 0.",
            ),
            (
                "cost_difference",
                "run_cost minus standard_cost. Null if units is 0.",
            ),
            (
                "cause_parts_cost",
                "Total difference of the cost of the parts. Do not add it over items, because it repeats the differences of lower levels.",
            ),
        ],
        "sim_late_reason" => &[
            ("condition_number", CONDITION),
            (
                "row_number",
                "Number of the row in its policy and condition. It has no other meaning.",
            ),
            (
                "reason",
                "late_delivery: a purchase came after its first promised date. late_transfer: a transfer came after its first promised arrival. station_wait: ready work waited for its station or for its planned start. stop: a station stopped during the work. slow_work: setup and run took longer than planned. no_free_hours: MRP moved a lot because of missing hours. started_too_late: the first order of the path started too late.",
            ),
            (
                "item_id",
                "Item of a late_delivery, a late_transfer or a first order that started too late. Otherwise null.",
            ),
            (
                "vendor_id",
                "Vendor of a late_delivery. Null for the other reasons and for a purchase without a vendor.",
            ),
            (
                "origin_site_location_id",
                "Site that sent a late_transfer. Otherwise null.",
            ),
            (
                "work_center_id",
                "Work center of station_wait, stop, slow_work and no_free_hours. Otherwise null.",
            ),
            (
                "late_days",
                "Sum over all trials. The sum of all rows of a policy and condition is the sum of the days late and of the days of the open lines. Divide it by the trials of the run for the mean of a trial.",
            ),
            (
                "late_lines",
                "Late lines with this reason, over all trials. A line can have several reasons and counts again in each trial.",
            ),
            ("trials", "Trials with such a line."),
        ],
        "sim_late_line" => &[
            ("condition_number", CONDITION),
            (
                "trial",
                "The worst trial of the line: the one with the most late days. With equal days, one in which the line was not shipped comes first.",
            ),
            (
                "late_days",
                "Days from the need date to the shipment, or to the last day of the trial for a line that was not shipped.",
            ),
            (
                "shipped_at",
                "Time of the shipment. Null for a line that was not shipped.",
            ),
            (
                "steps",
                "The way from the first order to the sale. Each step has type (purchase, transfer, processing, wait or work), order_type, order_number, item_id, site_location_id, vendor_id, origin_site_location_id, work_center_id, start_at, end_at, normal_end_at and reasons. Each entry of reasons has reason and late_days. order_number is the number of the simulated order in its trial. normal_end_at is null for processing. An open step ends at the end of the trial.",
            ),
            (
                "rest",
                "The late days that no step has. Each entry has reason (no_free_hours or started_too_late), late_days, item_id, site_location_id and work_center_id. All late_days of steps and rest together are the late_days of the line.",
            ),
        ],
        "sched_exception_message" => &[(
            "sched_transfer_id",
            "The transfer that the message is about. The order, operation, resource and group are then null.",
        )],
        _ => &[],
    }
}

async fn read_row(db: &mut PgConnection, name: &str) -> Result<(Value, ColumnTypes)> {
    let columns = sqlx::query(
        "SELECT a.attname, a.atttypid::regtype::text AS ty, a.attnotnull,
                pg_get_expr(c.conbin,c.conrelid) AS rule
         FROM pg_attribute a
         LEFT JOIN pg_constraint c ON c.conrelid=a.attrelid AND c.contype='c'
             AND c.conkey=ARRAY[a.attnum]
         WHERE a.attrelid=$1::regclass AND a.attnum>0 AND NOT a.attisdropped
         ORDER BY a.attnum",
    )
    .bind(name)
    .fetch_all(db)
    .await?;
    let mut fields = Properties::new();
    let mut types = ColumnTypes::new();
    for row in columns {
        let field: String = row.try_get("attname")?;
        let ty: &str = row.try_get("ty")?;
        types.insert(field.clone(), ty.to_owned());
        let schema = fields.entry(&field).or_insert(column(&field, ty)?);
        // PostgreSQL rewrites a simple IN list as equality with ANY.
        if let Some(rule) = row.try_get::<Option<String>, _>("rule")?
            && let Some(values) = rule
                .strip_prefix(&format!("({field} = ANY (ARRAY['"))
                .and_then(|s| s.strip_suffix("'::text]))"))
        {
            let choices: Vec<_> = values.split("'::text, '").collect();
            schema["enum"] = json!(choices);
        }
        if !row.try_get::<bool, _>("attnotnull")? && schema["type"].is_string() {
            *schema = nullable(schema.take());
        }
    }
    ensure!(!fields.is_empty(), "Missing columns for {name}.");
    if tables::mrp_load(name) {
        for label in ["work_center.number", "work_center.name"] {
            fields.insert(label.into(), column(label, "text")?);
        }
    }
    for &(field, text) in notes(name) {
        fields[field]["description"] = json!(text);
    }
    Ok((complete(Value::Object(fields)), types))
}

fn business_key(target: &str, column: &str, table: &catalog::Table) -> Value {
    let text = json!({"type":"string"});
    match target {
        "location" if column.ends_with("site_location_id") => {
            json!({"type":"string","description":"Site number."})
        }
        "location" | "work_center" => {
            let mut key = complete(json!({"site_location":text,"number":text}));
            if target == "location" {
                key["type"] = json!(["string", "object"]);
                key["description"] = json!("Use a site number or a location within a site.");
            }
            key
        }
        "sched_resource" | "sched_resource_group" => {
            complete(json!({"site_location":text,"code":text}))
        }
        "sched_bom_operation_resource_req" | "sched_work_order_operation_resource_req" => {
            let operation = if target.starts_with("sched_bom") {
                "bom_operation"
            } else {
                "work_order_operation"
            };
            complete(json!({(operation):text,"line_number":{"type":"integer"}}))
        }
        "lot" | "inventory" => {
            json!({"type":"string","description":format!("ID of the {target} row.")})
        }
        _ => {
            let key = &table.keys[0].columns[0];
            json!({"type":"string","description":format!("Use {target}.{key}.")})
        }
    }
}

fn import_key(table: &catalog::Table, key: &catalog::Unique) -> Value {
    let mut required: Vec<_> = key.columns.iter().map(|c| table.field(c)).collect();
    let mut choice = json!({});
    if let Some(flag) = &key.flag {
        // The importer can find an existing site by number alone.
        if flag != "site" && !key.columns.contains(flag) {
            required.push(flag);
        }
        choice["properties"][flag] = json!({"const":true});
    }
    if let [column] = key.columns.as_slice()
        && !table.columns[column].required
    {
        choice["properties"][table.field(column)] = json!({"not":{"type":"null"}});
    }
    choice["required"] = json!(required);
    choice
}

const CONDITION: &str = "Number of the condition from 1. A condition is one entry of the world outside of the policies with one variant of each random event. Each policy runs in each condition. A run without a list of conditions and without several variants of an event has only number 1.";
const YIELD: &str = "Good units per 100 units started, as a decimal string above 0 and at most 100. Up to six decimal places. Use 100 for phantom items.";

fn import_row(name: &str, tables: &BTreeMap<String, catalog::Table>, read: &Value) -> Value {
    let table = &tables[name];
    let mut fields = Properties::new();
    let mut required = Vec::new();
    for (column, col) in &table.columns {
        if column == "id" && !catalog::supplied_id(name) {
            continue;
        }
        let field = table.field(column);
        let mut schema = if let Some(target) = &col.target {
            business_key(target, column, &tables[target])
        } else if col.sql_type.starts_with("numeric") {
            json!({"type":["string","number"],"description":"Use a decimal string to preserve precision."})
        } else {
            read["properties"][column].clone()
        };
        if !col.required && (col.target.is_some() || col.sql_type.starts_with("numeric")) {
            schema = nullable(schema);
        }
        let implied = matches!(
            (name, field),
            ("location" | "sched_resource_group_member", "site_location")
                | ("demand_forecast", "scenario")
        );
        if (name, field) == ("work_order", "start_qty") {
            schema["description"] = json!(
                "Units started, including planned scrap. Use a decimal string to preserve precision. A new row without this field starts quantity units. For an existing row, it follows a new quantity while the two are equal."
            );
        } else if (name, field) == ("work_order", "scrapped_quantity") {
            schema["description"] = json!(
                "Units that the order lost until now, in the unit of the order. The number is the sum of the operations. Use a decimal string to preserve precision. A new row without this field gets 0. An existing row keeps its value."
            );
        } else if (name, field) == ("work_order_operation", "scrapped_quantity") {
            schema["description"] = json!(
                "Units that this operation lost, in the unit of the work order and not in the unit of the operation. Use a decimal string to preserve precision. A new row without this field gets 0. An existing row keeps its value."
            );
        } else if field == "variable_consumption" {
            schema["description"] =
                json!("Allow variable consumption in the simulation. Defaults to false.");
        } else if field == "component_yield_pct" {
            schema["description"] = json!(
                "Usable percentage of the component. Above 0 and at most 100 with up to six decimal places. Defaults to 100."
            );
        } else if field == "operation_yield_pct" {
            schema["description"] = json!(format!(
                "{YIELD} Use a decimal string to preserve precision. A new row without this field gets 100. An existing row keeps its value."
            ));
        } else if col.required && !implied {
            if table.keys.iter().all(|key| key.columns.contains(column)) {
                required.push(field);
            } else if col.default.is_none() {
                let note = schema["description"].as_str().unwrap_or_default();
                schema["description"] = json!(format!("{note} Required for a new row.").trim());
            }
        }
        fields.insert(field.into(), schema);
    }
    for (set, parent, _) in catalog::SETS {
        if name == parent {
            let mut members = array(reference(&format!("nested_{set}")));
            members["description"] = json!("Replace this set. An empty list clears it.");
            fields.insert(set.into(), members);
        }
    }
    let mut row = object(Value::Object(fields), &required);
    if table.keys.len() > 1 {
        row["anyOf"] = table
            .keys
            .iter()
            .map(|key| import_key(table, key))
            .collect();
    }
    let matching =
        "If you omit effective_at, the import matches only rows where effective_at is null.";
    match name {
        "item_source" => {
            row["description"] = json!(format!(
                "Each source_type requires a non-null reference (vendor for buy, bom for make, or src_site_location for transfer). {matching}"
            ))
        }
        "sched_resource_capability" => row["description"] = json!(matching),
        "demand_forecast" => row["properties"]["scenario"]["default"] = json!("baseline"),
        "shift_calendar_window" => {
            row["description"] =
                json!("Set exactly one of end_time and duration_s to a non-null value.")
        }
        _ => {}
    }
    row
}

/// Build stable, two-space JSON from the same migrations as the service.
pub(super) async fn build(db: &mut PgConnection) -> Result<String> {
    let mut schemas = json!({});
    let mut columns = TableColumns::new();
    let tables = catalog::load(db).await?;
    let mut import = Properties::new();
    let mut counts = Properties::new();
    for (group, whole, results) in [
        ("Catalog", tables::CATALOG, &[][..]),
        ("Operations", tables::OPERATIONS, &[][..]),
        ("Mrp", tables::MRP, tables::MRP_RESULTS),
        (
            "Scheduling",
            tables::SCHEDULING_INPUTS,
            tables::SCHEDULING_RESULTS,
        ),
    ] {
        let mut fields = Properties::new();
        for &name in whole.iter().chain(results) {
            let (row, types) = read_row(db, name).await?;
            schemas[name] = row;
            columns.insert(name, types);
            let mut rows = array(reference(name));
            if results.contains(&name) {
                rows["description"] = json!("Rows for the selected run only.");
            }
            fields.insert(name.into(), rows);
            if !catalog::writable(name) {
                continue;
            }
            let key = format!("import_{name}");
            let mut row = import_row(name, &tables, &schemas[name]);
            let count = if let Some((_, _, parent)) =
                catalog::SETS.iter().find(|(set, _, _)| *set == name)
            {
                let mut nested = row.clone();
                if let Some(required) = nested["required"].as_array_mut() {
                    required.retain(|field| field != parent);
                }
                schemas[format!("nested_{name}")] = nested;
                let note = row["description"].as_str().unwrap_or_default();
                row["description"] = json!(
                    format!("Replace all members for each parent in these rows. {note}").trim()
                );
                "SetCount"
            } else {
                "Count"
            };
            schemas[&key] = row;
            import.insert(name.into(), array(reference(&key)));
            counts.insert(name.into(), reference(count));
        }
        schemas[group] = complete(Value::Object(fields));
    }
    for &name in tables::SCHEDULING_DETAILS
        .iter()
        .chain(tables::SIMULATION_RESULTS)
    {
        let (row, types) = read_row(db, name).await?;
        schemas[name] = row;
        columns.insert(name, types);
    }
    schemas["Import"] = object(Value::Object(import), &[]);
    schemas["ImportCounts"] = object(Value::Object(counts), &[]);
    let paths = calls::paths(&mut schemas, &columns);
    let doc = json!({
        "openapi":"3.1.0",
        "info":{"title":"WAMN Planning API","version":"0.1.0",
            "description":"Local use only. No login. Unknown paths return 404 (Error404). Unsupported methods return 405 (Error405). CSV exports stream the matching rows. JSON reads default to all columns in primary key order. Dates and timestamps can also contain infinity or -infinity. Finite JSON timestamps use UTC with six fractional digits."},
        "paths":paths,"components":{"schemas":schemas}
    });
    Ok(serde_json::to_string_pretty(&doc)? + "\n")
}
