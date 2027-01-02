//! Fixed demo data for the import endpoint.
use axum::{
    Json,
    extract::Query,
    http::{StatusCode, Uri},
};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

use crate::{actions::decimal_string, error::Error};

const SITE: &str = "D10-SITE";
const SECOND_SITE: &str = "D10-SITE-2";
// Elapsed days in transit to each site.
const DAYS_TO_SITE: u32 = 3;
const DAYS_TO_SECOND_SITE: u32 = 5;
// Labor and overhead for one hour at each site.
const SITE_RATES: [&str; 2] = ["30", "50"];
const SECOND_SITE_RATES: [&str; 2] = ["27", "46"];
const UNIT: &str = "D10-EA";
const FAMILY: &str = "D10-COUNT";
const CALENDAR: &str = "D10-WEEK";
const SHIFT: &str = "D10-SHIFTS";

#[derive(Deserialize)]
struct Parameters {
    items: Option<usize>,
    max_order_factor: Option<u32>,
    sites: Option<u32>,
    operation_yield_pct: Option<String>,
    component_yield_pct: Option<String>,
    #[serde(default)]
    vendors: Vendors,
}

/// How the vendors differ.
#[derive(Clone, Copy, Default, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Vendors {
    /// All vendors are alike, and each part has one of them.
    #[default]
    Equal,
    /// The vendors have the four profiles, and every third part has two of them.
    Varied,
}

/// Invented values of a vendor.
struct Profile {
    /// Price in percent of the unit cost of the item.
    price_pct: u32,
    half_lead_time: bool,
    on_time_pct: u32,
    days_late: [u32; 3],
}

/// The profiles normal, cheap, reliable and fast. The vendors take them in turn.
const PROFILES: [Profile; 4] = [
    Profile {
        price_pct: 100,
        half_lead_time: false,
        on_time_pct: 90,
        days_late: [1, 3, 10],
    },
    Profile {
        price_pct: 92,
        half_lead_time: false,
        on_time_pct: 70,
        days_late: [3, 7, 25],
    },
    Profile {
        price_pct: 106,
        half_lead_time: false,
        on_time_pct: 98,
        days_late: [1, 1, 3],
    },
    Profile {
        price_pct: 112,
        half_lead_time: true,
        on_time_pct: 95,
        days_late: [1, 2, 5],
    },
];
const VENDORS: usize = 20;

fn vendor_number(vendor: usize) -> String {
    format!("D10-V{vendor:02}")
}

/// Finds the position of a vendor, which decides its profile.
fn vendor_position(number: &str) -> Result<usize, Error> {
    let found = (0..VENDORS).find(|vendor| vendor_number(*vendor) == number);
    found.ok_or_else(|| Error::from_source("Demo vendor is unknown."))
}

/// Gives a purchase source the vendor, the lead time and the price of a profile.
fn vary(source: &mut Value, item: &Item, vendor: usize) -> Result<(), Error> {
    let profile = &PROFILES[vendor % PROFILES.len()];
    source["vendor"] = json!(vendor_number(vendor));
    if profile.half_lead_time {
        source["lead_time_days"] = json!(item.lead_time_days.div_ceil(2));
    }
    if profile.price_pct != 100 {
        let cost = item.unit_cost.as_deref().and_then(decimal_string);
        let cost = cost.ok_or_else(|| Error::from_source("Demo part has no unit cost."))?;
        let price = cost * Decimal::new(profile.price_pct.into(), 2);
        let price = price.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
        source["unit_cost"] = json!(price.to_string());
    }
    Ok(())
}

/// Percentages for the simulation, each absent for its default value.
struct Losses {
    operation_yield_pct: Option<Decimal>,
    component_yield_pct: Option<Decimal>,
}

#[derive(Deserialize)]
struct Item {
    number: String,
    name: String,
    levels: u32,
    lead_time_days: u32,
    vendor: Option<String>,
    period_order_days: Option<u32>,
    stock_qty: u32,
    max_order_qty: u32,
    // Only purchased items have a value.
    unit_cost: Option<String>,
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

fn read<T: DeserializeOwned>(text: &str) -> Result<Vec<T>, Error> {
    csv::Reader::from_reader(text.as_bytes())
        .deserialize()
        .collect::<Result<_, _>>()
        .map_err(Error::from_source)
}

/// Gives each site its own work center and station codes.
fn local_code(site: &str, code: &str) -> String {
    if site == SECOND_SITE {
        code.replacen("D10-", "D10-2-", 1)
    } else {
        code.into()
    }
}

/// Refuses a yield that leaves the largest order of an item without a whole good unit.
///
/// No MRP run can plan such an item. `least` is the smallest maximum order of a made item.
fn check_yield(percent: Decimal, least: u32, factor: u32) -> Result<(), Error> {
    let started = Decimal::from(least) * Decimal::from(factor);
    // The smallest lot in the demo goes through two operations.
    let enough = |pct| mrp_core::qty::combined_yield(pct, pct) * started >= Decimal::ONE_HUNDRED;
    if enough(percent) {
        return Ok(());
    }
    let mut low = 1;
    let mut high = 100_000_000;
    while low < high {
        let middle = (low + high) / 2;
        if enough(Decimal::new(middle, 6)) {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    let limit = Decimal::new(low, 6).normalize();
    Err(Error::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "operation_yield_pct must be at least {limit} with max_order_factor {factor}. \
             Below it, the largest order of an item has no whole good unit."
        ),
    ))
}

/// Fewest items of a catalog. The largest product needs more than 200 items, the smallest one 4.
const LEAST_ITEMS: usize = 50;
const ALL_ITEMS: usize = 10_000;
/// Distance between two chosen products in the list of the 400 products.
///
/// The list has 20 products for each number of levels, in ascending order. This number has no
/// common factor with 400, so the steps meet every product, first a flat one, then a deep one.
const PRODUCT_STEP: usize = 247;

/// Chooses whole products with all their parts, and at most this number of items.
///
/// A product that does not fit any more is left out, and a smaller one can take its place.
fn choose(items: &[Item], lines: &[Line], most: usize) -> BTreeSet<String> {
    let mut parts = BTreeMap::<&str, Vec<&str>>::new();
    for line in lines {
        parts.entry(&line.parent).or_default().push(&line.component);
    }
    let products = items.iter().map(|item| item.number.as_str());
    let products: Vec<_> = products.filter(|n| n.starts_with("D10-F")).collect();
    let mut chosen = BTreeSet::new();
    for step in 0..products.len() {
        let mut open = vec![products[step * PRODUCT_STEP % products.len()]];
        let mut added = BTreeSet::new();
        while let Some(number) = open.pop() {
            if !chosen.contains(number) && added.insert(number) {
                open.extend(parts.get(number).into_iter().flatten());
            }
        }
        if chosen.len() + added.len() <= most {
            chosen.extend(added);
        }
    }
    chosen.into_iter().map(str::to_owned).collect()
}

/// Builds the import document from the embedded CSV files.
///
/// With fewer than all items, only whole products are in it. Vendors and work centers that
/// nothing uses are left out.
///
/// With two sites, the second site makes every fifth shared assembly that has
/// only purchased parts, and at least one. The first site makes everything else.
fn document(
    count: usize,
    max_order_factor: u32,
    two_sites: bool,
    losses: &Losses,
    vendors: Vendors,
) -> Result<Value, Error> {
    let mut items: Vec<Item> = read(include_str!("../demo/item.csv"))?;
    let mut lines: Vec<Line> = read(include_str!("../demo/bom.csv"))?;
    let made = items.iter().filter(|item| item.vendor.is_none());
    if let (Some(percent), Some(least)) = (
        losses.operation_yield_pct,
        made.map(|i| i.max_order_qty).min(),
    ) {
        check_yield(percent, least, max_order_factor)?;
    }
    // The complete list decides, so a part has the same sources in each catalog.
    let parts = items.iter().filter(|item| item.vendor.is_some());
    let parts = parts.step_by(3).filter(|_| vendors == Vendors::Varied);
    let mut second_vendors = BTreeMap::new();
    for item in parts {
        let first = vendor_position(item.vendor.as_deref().unwrap_or_default())?;
        second_vendors.insert(item.number.clone(), (first + 1) % VENDORS);
    }
    if count < items.len() {
        let chosen = choose(&items, &lines, count);
        items.retain(|item| chosen.contains(&item.number));
        lines.retain(|line| chosen.contains(&line.parent));
    }
    let sites: &[&str] = if two_sites {
        &[SITE, SECOND_SITE]
    } else {
        &[SITE]
    };
    // The first site has no stock of these items, so its first need starts a transfer.
    let simple = items.iter();
    let simple = simple.filter(|item| item.number.starts_with("D10-S") && item.levels == 1);
    let simple: Vec<_> = simple.filter(|_| two_sites).collect();
    let moved: BTreeSet<String> = simple
        .iter()
        .skip(simple.len().saturating_sub(1).min(4))
        .step_by(5)
        .map(|item| item.number.clone())
        .collect();
    let moved_parts: BTreeSet<String> = lines
        .iter()
        .filter(|line| moved.contains(&line.parent))
        .map(|line| line.component.clone())
        .collect();
    let home = |number: &str| {
        if moved.contains(number) {
            SECOND_SITE
        } else {
            SITE
        }
    };
    let used_vendors = items.iter().flat_map(|item| {
        let second = second_vendors.get(&item.number).copied();
        item.vendor
            .clone()
            .into_iter()
            .chain(second.map(vendor_number))
    });
    let used_vendors: BTreeSet<String> = used_vendors.collect();
    let used_centers: BTreeSet<_> = lines
        .iter()
        .map(|line| (home(&line.parent), line.work_center.clone()))
        .collect();

    let mut tables = BTreeMap::<&str, Vec<Value>>::new();
    let mut add = |table: &'static str, row: Value| {
        tables.entry(table).or_default().push(row);
    };
    add(
        "subsidiary",
        json!({"number":"D10-SUB","name":"Demo manufacturing","status":"active"}),
    );
    let stock = json!({"site_location":SITE,"number":"D10-STOCK"});
    for site in sites {
        add(
            "location",
            json!({"number":site,"subsidiary":"D10-SUB","site":true,"site_location":site,"type":"site","status":"active"}),
        );
        add(
            "location",
            json!({"number":stock["number"],"subsidiary":"D10-SUB","site_location":site,"parent_location":{"site_location":site,"number":site},"type":"bin","status":"active"}),
        );
    }
    add(
        "unit_of_measure_type",
        json!({"code":FAMILY,"name":"Count","whole_units":true}),
    );
    add(
        "unit_of_measure",
        json!({"code":UNIT,"name":"Each","symbol":"ea","base":true,"conversion_rate":"1","uom_type":FAMILY}),
    );
    add(
        "calendar",
        json!({"code":CALENDAR,"name":"Weekdays","workday_mask":31}),
    );
    for site in sites {
        add(
            "location_calendar",
            json!({"site_location":site,"calendar":CALENDAR}),
        );
    }
    for i in 0..VENDORS {
        let vendor = vendor_number(i);
        if used_vendors.contains(&vendor) {
            if vendors == Vendors::Varied {
                let profile = &PROFILES[i % PROFILES.len()];
                let [low, likely, high] = profile.days_late.map(|days| days.to_string());
                add(
                    "vendor_performance",
                    json!({"vendor":vendor,"on_time_pct":profile.on_time_pct.to_string(),
                           "days_late_low":low,"days_late_likely":likely,"days_late_high":high}),
                );
            }
            add(
                "vendor",
                json!({"number":vendor,"name":format!("Vendor {i}"),"type":"standard","status":"active"}),
            );
            add(
                "vendor_calendar",
                json!({"vendor":vendor,"calendar":CALENDAR}),
            );
        }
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
    for &site in sites {
        let [labor_rate, overhead_rate] = if site == SECOND_SITE {
            SECOND_SITE_RATES
        } else {
            SITE_RATES
        };
        for (i, name) in [
            "Cutting", "Turning", "Milling", "Drilling", "Welding", "Grinding", "Painting",
            "Assembly", "Testing", "Packing",
        ]
        .iter()
        .enumerate()
        {
            let number = format!("D10-W{i}");
            if !used_centers.contains(&(site, number.clone())) {
                continue;
            }
            let number = local_code(site, &number);
            let center = json!({"site_location":site,"number":number});
            let group = local_code(site, &format!("D10-G{i}"));
            add(
                "work_center",
                json!({"site_location":site,"number":number,"name":name,"type":"standard","status":"active",
                       "labor_rate":labor_rate,"overhead_rate":overhead_rate}),
            );
            add(
                "work_center_shift_calendar",
                json!({"work_center":center,"shift_calendar":SHIFT}),
            );
            add(
                "sched_resource_group",
                json!({"site_location":site,"code":group,"name":name,"work_center":center}),
            );
            for j in 1..=3 {
                let code = local_code(site, &format!("D10-R{i}-{j:02}"));
                add(
                    "sched_resource",
                    json!({"site_location":site,"code":code,"name":format!("{name} {j}"),"resource_type":"other","shift_calendar":SHIFT}),
                );
                add(
                    "sched_resource_group_member",
                    json!({"group":{"site_location":site,"code":group},"resource":{"site_location":site,"code":code}}),
                );
            }
        }
    }
    for item in items {
        let number = &item.number;
        let made_at = home(number);
        // Every product also sells at the second site.
        let at_second_site = two_sites
            && (made_at == SECOND_SITE
                || moved_parts.contains(number)
                || number.starts_with("D10-F"));
        let mut row = json!({
            "number":number,"name":item.name,"type":"inventory","status":"active",
            "uom_type":FAMILY,"stock_uom":UNIT,"purchase_uom":UNIT,"sales_uom":UNIT,"consumption_uom":UNIT
        });
        if let Some(cost) = &item.unit_cost {
            row["unit_cost"] = json!(cost);
        }
        add("item", row);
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
        if at_second_site {
            let mut second = policy.clone();
            second["site_location"] = json!(SECOND_SITE);
            add("item_planning_policy", second);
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
            "item":number,"site_location":made_at,"lead_time_days":item.lead_time_days,
            "max_order_qty":max_order_qty.to_string()
        });
        if let Some(vendor) = &item.vendor {
            source["source_type"] = json!("buy");
            source["vendor"] = json!(vendor);
            let mut others = Vec::new();
            if let Some(second) = second_vendors.get(&item.number) {
                let mut other = source.clone();
                other["priority"] = json!(2);
                vary(&mut other, &item, *second)?;
                others.push(other);
            }
            if vendors == Vendors::Varied {
                vary(&mut source, &item, vendor_position(vendor)?)?;
            }
            for row in std::iter::once(&source)
                .chain(&others)
                .filter(|_| at_second_site)
            {
                let mut second = row.clone();
                second["site_location"] = json!(SECOND_SITE);
                add("item_source", second);
            }
            add("item_source", source);
            for other in others {
                add("item_source", other);
            }
        } else {
            let bom = format!("{number}-B");
            source["source_type"] = json!("make");
            source["bom"] = json!(bom);
            // A normal lot fills two shifts. The factor changes only the limit.
            source["standard_lot_qty"] = json!(item.max_order_qty.to_string());

            add(
                "bom",
                json!({"number":bom,"type":"standard","status":"active"}),
            );
            add("bom_item", json!({"bom":bom,"item":number}));
            add("bom_site", json!({"bom":bom,"site_location":made_at}));
            add(
                "bom_revision",
                json!({"bom":bom,"site_location":made_at,"revision":"1","number":format!("{number}-REV"),"status":"active"}),
            );
            if at_second_site {
                let (to, days) = if made_at == SITE {
                    (SECOND_SITE, DAYS_TO_SECOND_SITE)
                } else {
                    (SITE, DAYS_TO_SITE)
                };
                add(
                    "item_source",
                    json!({"item":number,"site_location":to,"source_type":"transfer","src_site_location":made_at,"lead_time_days":days}),
                );
            }
            add("item_source", source);
        }
    }
    // The generator groups components by parent and operation.
    let mut previous = String::new();
    let mut line = 0;
    for r in lines {
        let op = format!("{}-OP{}", r.parent, r.operation);
        if op != previous {
            let site = home(&r.parent);
            let mut operation = json!({
                "number":op,"bom_revision":format!("{}-REV",r.parent),"line_number":r.operation,
                "work_center":{"site_location":site,"number":local_code(site, &r.work_center)},
                "type":"standard","status":"active","setup_time":r.setup_time,"run_rate":r.run_rate
            });
            if let Some(pct) = losses.operation_yield_pct {
                operation["operation_yield_pct"] = json!(pct.to_string());
            }
            add("bom_operation", operation);
            previous = op.clone();
            line = 0;
        }
        line += 10;
        let mut input = json!({
            "number":format!("{op}-{line}"),"bom_operation":op,"line_number":line,
            "type":"input","status":"active","requirement":"material",
            "item":r.component,"quantity_per_unit":r.quantity,"uom":UNIT
        });
        if let Some(rate) = losses.component_yield_pct {
            input["component_yield_pct"] = json!(rate.to_string());
        }
        add("bom_operation_line", input);
    }
    Ok(Value::Object(
        tables
            .into_iter()
            .map(|(table, rows)| (table.into(), Value::Array(rows)))
            .collect(),
    ))
}

/// Reads the two percentages. A default value counts as absent, so it changes nothing.
fn losses(params: &Parameters) -> Result<Losses, Error> {
    let read = |field: &str, text: &Option<String>, rule: &str, valid: fn(Decimal) -> bool| {
        let Some(text) = text else {
            return Ok(None);
        };
        decimal_string(text)
            .filter(|&percent| valid(percent))
            .map(|percent| Some(percent.normalize()))
            .ok_or_else(|| {
                Error::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("{field} must be a decimal number {rule}"),
                )
            })
    };
    let operation_yield_pct = read(
        "operation_yield_pct",
        &params.operation_yield_pct,
        "above 0 and at most 100 with up to six decimal places.",
        |n| n > Decimal::ZERO && n <= Decimal::ONE_HUNDRED && n.normalize().scale() <= 6,
    )?;
    // The rate of a BOM line has six decimal places.
    let component_yield_pct = read(
        "component_yield_pct",
        &params.component_yield_pct,
        "above 0 and at most 100 with up to six decimal places.",
        |n| n > Decimal::ZERO && n <= Decimal::ONE_HUNDRED && n.normalize().scale() <= 6,
    )?;
    Ok(Losses {
        operation_yield_pct: operation_yield_pct.filter(|n| *n != Decimal::ONE_HUNDRED),
        component_yield_pct: component_yield_pct.filter(|n| *n != Decimal::ONE_HUNDRED),
    })
}

pub(crate) async fn get(uri: Uri) -> Result<Json<Value>, Error> {
    let invalid = || {
        Error::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Supply each parameter once: items as a whole number from 50 to 10000, max_order_factor as a whole number from 1 to 1000, sites as 1 or 2, operation_yield_pct and component_yield_pct as decimal numbers, vendors as equal or varied.",
        )
    };
    let Query(params) = Query::<Parameters>::try_from_uri(&uri).map_err(|_| invalid())?;
    let factor = params.max_order_factor.unwrap_or(1);
    if !(1..=1000).contains(&factor) {
        return Err(invalid());
    }
    let items = params.items.unwrap_or(ALL_ITEMS);
    if !(LEAST_ITEMS..=ALL_ITEMS).contains(&items) {
        return Err(invalid());
    }
    let two_sites = match params.sites.unwrap_or(1) {
        1 => false,
        2 => true,
        _ => return Err(invalid()),
    };
    document(items, factor, two_sites, &losses(&params)?, params.vendors).map(Json)
}
