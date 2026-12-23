//! Fixed demo data for the import endpoint.
use axum::{
    Json,
    extract::Query,
    http::{StatusCode, Uri},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

use crate::error::Error;

const SITE: &str = "D10-SITE";
const UNIT: &str = "D10-EA";
const FAMILY: &str = "D10-COUNT";
const CALENDAR: &str = "D10-WEEK";
const SHIFT: &str = "D10-SHIFTS";

#[derive(Deserialize)]
struct Parameters {
    max_order_factor: Option<u32>,
}

#[derive(Deserialize)]
struct Item {
    number: String,
    name: String,
    lead_time_days: u32,
    vendor: Option<String>,
    period_order_days: Option<u32>,
    stock_qty: u32,
    max_order_qty: u32,
}

#[derive(Deserialize)]
struct Line {
    parent: String,
    operation: u32,
    work_center: String,
    setup_time: String,
    run_rate: String,
    component: String,
    quantity: String,
}

/// Builds the import document from the embedded CSV files.
fn document(max_order_factor: u32) -> Result<Value, Error> {
    let mut tables = BTreeMap::<&str, Vec<Value>>::new();
    let mut add = |table, row| tables.entry(table).or_default().push(row);
    add(
        "subsidiary",
        json!({"number":"D10-SUB","name":"Demo manufacturing","status":"active"}),
    );
    add(
        "location",
        json!({"number":SITE,"subsidiary":"D10-SUB","site":true,"site_location":SITE,"type":"site","status":"active"}),
    );
    let stock = json!({"site_location":SITE,"number":"D10-STOCK"});
    add(
        "location",
        json!({"number":stock["number"],"subsidiary":"D10-SUB","site_location":SITE,"parent_location":{"site_location":SITE,"number":SITE},"type":"bin","status":"active"}),
    );
    add(
        "unit_of_measure_type",
        json!({"code":FAMILY,"name":"Count"}),
    );
    add(
        "unit_of_measure",
        json!({"code":UNIT,"name":"Each","symbol":"ea","base":true,"conversion_rate":"1","uom_type":FAMILY}),
    );
    add(
        "calendar",
        json!({"code":CALENDAR,"name":"Weekdays","workday_mask":31}),
    );
    add(
        "location_calendar",
        json!({"site_location":SITE,"calendar":CALENDAR}),
    );
    for i in 0..20 {
        let vendor = format!("D10-V{i:02}");
        add(
            "vendor",
            json!({"number":vendor,"name":format!("Vendor {i}"),"type":"standard","status":"active"}),
        );
        add(
            "vendor_calendar",
            json!({"vendor":vendor,"calendar":CALENDAR}),
        );
        add(
            "customer",
            json!({"number":format!("D10-C{i:02}"),"name":format!("Customer {i}"),"type":"standard","status":"active"}),
        );
    }
    add(
        "shift_calendar",
        json!({"code":SHIFT,"name":"Two weekday shifts"}),
    );
    for weekday in 0..5 {
        for (start, end) in [("06:00:00", "14:00:00"), ("14:00:00", "22:00:00")] {
            add(
                "shift_calendar_window",
                json!({"shift_calendar":SHIFT,"weekday":weekday,"start_time":start,"end_time":end}),
            );
        }
    }
    for (i, name) in [
        "Cutting", "Turning", "Milling", "Drilling", "Welding", "Grinding", "Painting", "Assembly",
        "Testing", "Packing",
    ]
    .iter()
    .enumerate()
    {
        let number = format!("D10-W{i}");
        let center = json!({"site_location":SITE,"number":number});
        let group = format!("D10-G{i}");
        add(
            "work_center",
            json!({"site_location":SITE,"number":number,"name":name,"type":"standard","status":"active"}),
        );
        add(
            "work_center_shift_calendar",
            json!({"work_center":center,"shift_calendar":SHIFT}),
        );
        add(
            "sched_resource_group",
            json!({"site_location":SITE,"code":group,"name":name,"work_center":center}),
        );
        for j in 1..=3 {
            let code = format!("D10-R{i}-{j:02}");
            add(
                "sched_resource",
                json!({"site_location":SITE,"code":code,"name":format!("{name} {j}"),"resource_type":"other","shift_calendar":SHIFT}),
            );
            add(
                "sched_resource_group_member",
                json!({"group":{"site_location":SITE,"code":group},"resource":{"site_location":SITE,"code":code}}),
            );
        }
    }
    for row in
        csv::Reader::from_reader(include_str!("../demo/item.csv").as_bytes()).deserialize::<Item>()
    {
        let item = row.map_err(Error::from_source)?;
        let number = item.number;
        add(
            "item",
            json!({
                "number":number,"name":item.name,"type":"inventory","status":"active",
                "uom_type":FAMILY,"stock_uom":UNIT,"purchase_uom":UNIT,"sales_uom":UNIT,"consumption_uom":UNIT
            }),
        );
        let mut policy = json!({
            "item":number,"site_location":SITE,"planning_method":"mrp",
            "lot_sizing_rule":if item.period_order_days.is_some() {"poq"}else{"l4l"},
            "period_order_days":item.period_order_days
        });
        if item.vendor.is_some()
            && let Some(days) = item.period_order_days
        {
            policy["reschedule_out_dampener_days"] = json!(days.saturating_sub(1));
        }
        add("item_planning_policy", policy);
        if item.stock_qty > 0 {
            add(
                "inventory",
                json!({
                    "id":format!("{number}-INV"),"item":number,"location":stock,"quantity":item.stock_qty.to_string(),
                    "demand_pool":"COMMON","uom":UNIT,"type":"stock","status":"active"
                }),
            );
        }
        let max_order_qty = item
            .max_order_qty
            .checked_mul(max_order_factor)
            .ok_or_else(|| Error::from_source("Demo maximum order quantity overflow."))?;
        let mut source = json!({
            "item":number,"site_location":SITE,"lead_time_days":item.lead_time_days,
            "max_order_qty":max_order_qty.to_string()
        });
        if let Some(vendor) = item.vendor {
            source["source_type"] = json!("buy");
            source["vendor"] = json!(vendor);
        } else {
            let bom = format!("{number}-B");
            source["source_type"] = json!("make");
            source["bom"] = json!(bom);
            add(
                "bom",
                json!({"number":bom,"type":"standard","status":"active"}),
            );
            add("bom_item", json!({"bom":bom,"item":number}));
            add("bom_site", json!({"bom":bom,"site_location":SITE}));
            add(
                "bom_revision",
                json!({"bom":bom,"site_location":SITE,"revision":"1","number":format!("{number}-REV"),"status":"active"}),
            );
        }
        add("item_source", source);
    }
    // The generator groups components by parent and operation.
    let mut previous = String::new();
    let mut line = 0;
    for row in
        csv::Reader::from_reader(include_str!("../demo/bom.csv").as_bytes()).deserialize::<Line>()
    {
        let r = row.map_err(Error::from_source)?;
        let op = format!("{}-OP{}", r.parent, r.operation);
        if op != previous {
            add(
                "bom_operation",
                json!({
                    "number":op,"bom_revision":format!("{}-REV",r.parent),"line_number":r.operation,
                    "work_center":{"site_location":SITE,"number":r.work_center},
                    "type":"standard","status":"active","setup_time":r.setup_time,"run_rate":r.run_rate
                }),
            );
            previous = op.clone();
            line = 0;
        }
        line += 10;
        add(
            "bom_operation_line",
            json!({
                "number":format!("{op}-{line}"),"bom_operation":op,"line_number":line,
                "type":"input","status":"active","requirement":"material",
                "item":r.component,"quantity_per_unit":r.quantity,"uom":UNIT
            }),
        );
    }
    Ok(Value::Object(
        tables
            .into_iter()
            .map(|(table, rows)| (table.into(), Value::Array(rows)))
            .collect(),
    ))
}

pub(crate) async fn get(uri: Uri) -> Result<Json<Value>, Error> {
    let invalid = || {
        Error::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Supply max_order_factor once as a whole number from 1 to 1000.",
        )
    };
    let Query(params) = Query::<Parameters>::try_from_uri(&uri).map_err(|_| invalid())?;
    let factor = params.max_order_factor.unwrap_or(1);
    if !(1..=1000).contains(&factor) {
        return Err(invalid());
    }
    document(factor).map(Json)
}
