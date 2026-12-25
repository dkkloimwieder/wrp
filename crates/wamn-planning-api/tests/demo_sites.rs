//! Demo catalog with a second site and transfers in both directions.
mod common;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const BOM: &str = include_str!("../demo/bom.csv");
const ITEMS: &str = include_str!("../demo/item.csv");
const FIRST: &str = "D10-SITE";
const SECOND: &str = "D10-SITE-2";

async fn call(pool: &PgPool, method: &str, path: &str, body: &[u8], status: u16) -> Result<String> {
    let media = if method == "GET" {
        ""
    } else {
        "application/json"
    };
    let response = common::request(pool, method, path, media, body).await?;
    assert_eq!(
        response.status,
        status,
        "{path} {}",
        response.body.chars().take(800).collect::<String>()
    );
    assert_eq!(response.content_type, "application/json");
    Ok(response.body)
}

async fn catalog(pool: &PgPool, query: &str) -> Result<String> {
    call(pool, "GET", &format!("/api/demo/catalog{query}"), b"", 200).await
}

async fn post(pool: &PgPool, path: &str, body: &Value) -> Result<Value> {
    let body = call(pool, "POST", path, &serde_json::to_vec(body)?, 200).await?;
    Ok(serde_json::from_str(&body)?)
}

fn rows<'a>(data: &'a Value, table: &str) -> Result<&'a [Value]> {
    Ok(data[table]
        .as_array()
        .with_context(|| format!("Missing {table}"))?)
}

/// Every fifth shared assembly with purchased parts only.
fn made_at_second() -> Result<BTreeSet<String>> {
    let mut simple = Vec::new();
    for row in csv::Reader::from_reader(ITEMS.as_bytes()).records() {
        let row = row?;
        if &row[2] == "shared" && &row[3] == "1" {
            simple.push(row[0].to_owned());
        }
    }
    assert_eq!(simple.len(), 500);
    Ok(simple.into_iter().skip(4).step_by(5).collect())
}

/// The purchased parts of the assemblies made at the second site.
fn bought_at_second(made: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    let mut parts = BTreeSet::new();
    for row in csv::Reader::from_reader(BOM.as_bytes()).records() {
        let row = row?;
        if made.contains(&row[0]) {
            assert!(row[5].starts_with("D10-P"), "{row:?}");
            parts.insert(row[5].to_owned());
        }
    }
    Ok(parts)
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_site_leaves_the_catalog_unchanged(pool: PgPool) -> Result<()> {
    let body = catalog(&pool, "").await?;
    // The costs and the whole units came later. Without them, the answer is still the same.
    let mut data: Value = serde_json::from_str(&body)?;
    for (table, fields) in [
        ("item", &["unit_cost"][..]),
        ("item_source", &["standard_lot_qty"]),
        ("work_center", &["labor_rate", "overhead_rate"]),
        ("unit_of_measure_type", &["whole_units"]),
    ] {
        for row in data[table].as_array_mut().context("rows")? {
            let row = row.as_object_mut().context("row")?;
            row.retain(|field, _| !fields.contains(&field.as_str()));
        }
    }
    let before = data.to_string();
    let digest: String = sqlx::query_scalar("SELECT encode(sha256($1),'hex')")
        .bind(before.as_bytes())
        .fetch_one(&pool)
        .await?;
    // Digest of the answer before the sites parameter existed.
    assert_eq!(
        (before.len(), digest.as_str()),
        (
            12_400_252,
            "94e0fc892861b2f57523763d1ff4094c176652098d5783f041bf9d928a4ae49c"
        ),
        "The catalog for one site changed"
    );
    assert!(catalog(&pool, "?sites=1").await? == body);
    let ten = catalog(&pool, "?max_order_factor=10").await?;
    assert!(catalog(&pool, "?sites=1&max_order_factor=10").await? == ten);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_sites_return_422(pool: PgPool) -> Result<()> {
    for value in ["0", "3", "-1", "text", "2.0", "", "1&sites=2"] {
        let path = format!("/api/demo/catalog?sites={value}");
        let error: Value = serde_json::from_str(&call(&pool, "GET", &path, b"", 422).await?)?;
        assert_eq!(error["code"], "invalid_data", "{path}");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|m| m.contains("sites")),
            "{path} {error}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn second_site_has_the_same_shifts_and_its_own_stations(pool: PgPool) -> Result<()> {
    let data: Value = serde_json::from_str(&catalog(&pool, "?sites=2").await?)?;
    let calendars: Vec<_> = rows(&data, "location_calendar")?
        .iter()
        .map(|r| (r["site_location"].as_str(), &r["calendar"]))
        .collect();
    assert_eq!(
        calendars.iter().map(|c| c.0).collect::<Vec<_>>(),
        [Some(FIRST), Some(SECOND)]
    );
    assert_eq!(calendars[0].1, calendars[1].1);

    let mut codes = BTreeSet::new();
    for site in [FIRST, SECOND] {
        let here = |table: &str| -> Result<Vec<&Value>> {
            Ok(rows(&data, table)?
                .iter()
                .filter(|r| r["site_location"] == site)
                .collect())
        };
        let centers = here("work_center")?;
        assert_eq!(centers.len(), 10, "{site}");
        for center in centers {
            let key = json!({"site_location":site,"number":center["number"]});
            let shifts: Vec<_> = rows(&data, "work_center_shift_calendar")?
                .iter()
                .filter(|r| r["work_center"] == key)
                .map(|r| &r["shift_calendar"])
                .collect();
            assert_eq!(shifts, ["D10-SHIFTS"], "{key}");
            let groups: Vec<_> = here("sched_resource_group")?
                .into_iter()
                .filter(|r| r["work_center"] == key)
                .collect();
            assert_eq!(groups.len(), 1, "{key}");
            let group = json!({"site_location":site,"code":groups[0]["code"]});
            let stations = rows(&data, "sched_resource_group_member")?
                .iter()
                .filter(|r| r["group"] == group && r["resource"]["site_location"] == site)
                .count();
            assert_eq!(stations, 3, "{key}");
            assert!(
                codes.insert(center["number"].to_string()),
                "Repeated number in {key}"
            );
        }
        let resources = here("sched_resource")?;
        assert_eq!(resources.len(), 30, "{site}");
        for resource in resources {
            assert_eq!(resource["shift_calendar"], "D10-SHIFTS");
            assert!(
                codes.insert(resource["code"].to_string()),
                "Repeated {resource}"
            );
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_sites_split_production_and_transfer_both_ways(pool: PgPool) -> Result<()> {
    let one: Value = serde_json::from_str(&catalog(&pool, "?max_order_factor=5").await?)?;
    let two: Value = serde_json::from_str(&catalog(&pool, "?sites=2&max_order_factor=5").await?)?;
    for table in [
        "item",
        "inventory",
        "vendor",
        "customer",
        "calendar",
        "shift_calendar",
        "shift_calendar_window",
        "bom",
        "bom_item",
        "bom_operation_line",
    ] {
        assert!(one[table] == two[table], "{table} changed");
    }
    let made = made_at_second()?;
    let bought = bought_at_second(&made)?;
    let finished: BTreeSet<String> = rows(&one, "item")?
        .iter()
        .filter_map(|r| r["number"].as_str())
        .filter(|n| n.starts_with("D10-F"))
        .map(str::to_owned)
        .collect();
    assert_eq!((made.len(), finished.len()), (100, 400));

    // Move each expected row by hand. Nothing else may differ.
    let mut sources = Vec::new();
    let mut policies = Vec::new();
    for row in rows(&one, "item_source")? {
        let number = row["item"].as_str().context("item")?;
        let mut other = row.clone();
        other["site_location"] = json!(SECOND);
        let transfer = |to: &str, from: &str, days: u32| {
            json!({"item":number,"site_location":to,"source_type":"transfer",
                   "src_site_location":from,"lead_time_days":days})
        };
        if made.contains(number) {
            sources.extend([other, transfer(FIRST, SECOND, 3)]);
        } else {
            sources.push(row.clone());
            if bought.contains(number) {
                sources.push(other);
            } else if finished.contains(number) {
                sources.push(transfer(SECOND, FIRST, 5));
            }
        }
    }
    for row in rows(&one, "item_planning_policy")? {
        policies.push(row.clone());
        let number = row["item"].as_str().context("item")?;
        if [&made, &bought, &finished]
            .iter()
            .any(|s| s.contains(number))
        {
            let mut other = row.clone();
            other["site_location"] = json!(SECOND);
            policies.push(other);
        }
    }
    for (table, mut expected) in [("item_source", sources), ("item_planning_policy", policies)] {
        let mut actual = rows(&two, table)?.to_vec();
        for list in [&mut expected, &mut actual] {
            list.sort_by_cached_key(Value::to_string);
        }
        assert_eq!(actual.len(), expected.len(), "{table}");
        for (actual, expected) in actual.iter().zip(&expected) {
            assert_eq!(actual, expected, "{table}");
        }
    }

    let center_names = |data: &Value| -> Result<BTreeMap<String, Value>> {
        rows(data, "work_center")?
            .iter()
            .map(|r| {
                let key = json!({"site_location":r["site_location"],"number":r["number"]});
                Ok((key.to_string(), r["name"].clone()))
            })
            .collect()
    };
    let (old_names, new_names) = (center_names(&one)?, center_names(&two)?);
    let mut moved = BTreeSet::new();
    for table in ["bom_site", "bom_revision"] {
        let (old, new) = (rows(&one, table)?, rows(&two, table)?);
        assert_eq!(old.len(), new.len(), "{table}");
        for (old, new) in old.iter().zip(new) {
            let bom = old["bom"].as_str().context("bom")?;
            let number = bom.strip_suffix("-B").context("BOM number")?;
            let mut expected = old.clone();
            if made.contains(number) {
                expected["site_location"] = json!(SECOND);
                moved.insert(format!("{number}-REV"));
            }
            assert_eq!(new, &expected);
        }
    }
    let (old, new) = (rows(&one, "bom_operation")?, rows(&two, "bom_operation")?);
    assert_eq!(old.len(), new.len());
    for (old, new) in old.iter().zip(new) {
        let mut expected = old.clone();
        if moved.contains(old["bom_revision"].as_str().context("revision")?) {
            assert_eq!(new["work_center"]["site_location"], SECOND);
            assert_eq!(
                old_names[&old["work_center"].to_string()],
                new_names[&new["work_center"].to_string()],
                "The same step runs at both sites"
            );
            expected["work_center"] = new["work_center"].clone();
        }
        assert_eq!(new, &expected);
    }
    Ok(())
}

async fn published(pool: &PgPool, path: &str, body: &Value) -> Result<Uuid> {
    let run = post(pool, path, body).await?;
    assert_eq!(run["status"], "published", "{run}");
    Ok(run["run_id"].as_str().context("run_id")?.parse()?)
}

#[derive(Debug, PartialEq, sqlx::FromRow)]
struct Step {
    item: String,
    site: String,
    order_type: String,
    origin: Option<String>,
}

fn step(item: &str, site: &str, order_type: &str, origin: Option<&str>) -> Step {
    Step {
        item: item.into(),
        site: site.into(),
        order_type: order_type.into(),
        origin: origin.map(Into::into),
    }
}

/// Follows the pegs from one sales line down to its purchases.
async fn plan_chain(pool: &PgPool, run: Uuid, line: &str) -> Result<Vec<Step>> {
    Ok(sqlx::query_as(
        "WITH RECURSIVE links AS (
             SELECT r.demand_planned_order_id AS parent, r.demand_sales_order_line_id AS sale,
                    s.planned_order_id AS child
             FROM mrp_requirement r
             JOIN mrp_pegging p ON (p.mrp_run_id,p.requirement_id)=(r.mrp_run_id,r.id)
             JOIN mrp_supply s ON (s.mrp_run_id,s.id)=(p.mrp_run_id,p.supply_id)
             WHERE r.mrp_run_id=$1 AND s.planned_order_id IS NOT NULL
         ), chain AS (
             SELECT child FROM links JOIN sales_order_line l ON l.id=sale WHERE l.number=$2
             UNION
             SELECT links.child FROM links JOIN chain ON links.parent=chain.child
         )
         SELECT DISTINCT i.number AS item, l.number AS site, o.order_type, f.number AS origin
         FROM chain JOIN mrp_planned_order o ON o.id=chain.child
         JOIN item i ON i.id=o.item_id JOIN location l ON l.id=o.site_location_id
         LEFT JOIN location f ON f.id=o.src_site_location_id",
    )
    .bind(run)
    .bind(line)
    .fetch_all(pool)
    .await?)
}

/// One assigned supply with its place in the schedule.
#[derive(Debug, sqlx::FromRow)]
struct Trip {
    /// Planned order that waits for the goods. None for the sales line.
    parent: Option<Uuid>,
    child: Uuid,
    #[sqlx(flatten)]
    step: Step,
    /// Dispatch or first start. A purchase has none.
    starts_at: Option<DateTime<Utc>>,
    /// End of the last step, or the end of goods processing.
    usable_at: DateTime<Utc>,
    /// Dispatch or start of the step that uses the goods, or the end of the need date.
    needed_at: DateTime<Utc>,
}

/// Reads the supplies below one sales line with the dates of the schedule.
///
/// A purchase is outside the schedule and keeps its date from MRP.
async fn scheduled_chain(pool: &PgPool, schedule: Uuid, line: &str) -> Result<Vec<Trip>> {
    Ok(sqlx::query_as(
        "WITH RECURSIVE run AS (
             SELECT id, mrp_run_id, planning_timezone AS zone FROM sched_run WHERE id=$1
         ), links AS (
             SELECT r.demand_planned_order_id AS parent, r.demand_sales_order_line_id AS sale,
                    r.need_date, b.bom_operation_id AS operation, s.planned_order_id AS child
             FROM run JOIN mrp_requirement r ON r.mrp_run_id=run.mrp_run_id
             JOIN mrp_pegging p ON (p.mrp_run_id,p.requirement_id)=(r.mrp_run_id,r.id)
             JOIN mrp_supply s ON (s.mrp_run_id,s.id)=(p.mrp_run_id,p.supply_id)
             LEFT JOIN bom_operation_line b ON b.id=r.bom_operation_line_id
             WHERE s.planned_order_id IS NOT NULL
         ), chain AS (
             SELECT links.* FROM links JOIN sales_order_line l ON l.id=sale WHERE l.number=$2
             UNION
             SELECT links.* FROM links JOIN chain ON links.parent=chain.child
         ), steps AS (
             SELECT o.planned_order_id AS id, s.bom_operation_id AS operation,
                    s.scheduled_start_at AS starts_at, s.scheduled_end_at AS ends_at
             FROM run JOIN sched_order o ON o.sched_run_id=run.id
             JOIN sched_operation_schedule s ON (s.sched_run_id,s.sched_order_id)=(o.sched_run_id,o.id)
             UNION ALL
             SELECT t.planned_order_id, NULL, t.dispatch_at, t.available_at
             FROM run JOIN sched_transfer t ON t.sched_run_id=run.id
         )
         SELECT c.parent, c.child, i.number AS item, l.number AS site, o.order_type, f.number AS origin,
                own.starts_at,
                CASE WHEN o.order_type='purchase' THEN o.available_date::timestamp AT TIME ZONE run.zone
                     ELSE own.ends_at END AS usable_at,
                CASE WHEN c.parent IS NULL THEN (c.need_date+1)::timestamp AT TIME ZONE run.zone
                     ELSE (SELECT s.starts_at FROM steps s
                           WHERE s.id=c.parent AND s.operation IS NOT DISTINCT FROM c.operation) END AS needed_at
         FROM chain c CROSS JOIN run JOIN mrp_planned_order o ON o.id=c.child
         JOIN item i ON i.id=o.item_id JOIN location l ON l.id=o.site_location_id
         LEFT JOIN location f ON f.id=o.src_site_location_id
         LEFT JOIN LATERAL (SELECT min(s.starts_at) AS starts_at, max(s.ends_at) AS ends_at
                            FROM steps s WHERE s.id=c.child) own ON true",
    )
    .bind(schedule)
    .bind(line)
    .fetch_all(pool)
    .await?)
}

fn demand(site: &str, prefix: &str) -> Value {
    json!({"site":site,"start_date":"2026-07-04","orders":60,"items":30,"min_qty":1,"max_qty":10,
           "sales_days":60,"days_per_level":3,"forecast_weeks":2,"seed":1,"prefix":prefix})
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_sites_import_sell_plan_and_schedule(pool: PgPool) -> Result<()> {
    // Site one offers the same sales with one site and with two.
    let one: Value = serde_json::from_str(&catalog(&pool, "").await?)?;
    post(&pool, "/api/import", &one).await?;
    let body = serde_json::to_vec(&demand(FIRST, "ONE"))?;
    let before = call(&pool, "POST", "/api/demo/demand", &body, 200).await?;
    sqlx::query("TRUNCATE item, location, bom CASCADE")
        .execute(&pool)
        .await?;

    let two: Value = serde_json::from_str(&catalog(&pool, "?sites=2").await?)?;
    post(&pool, "/api/import", &two).await?;
    let again = post(&pool, "/api/import", &two).await?;
    for (table, count) in again.as_object().context("counts")? {
        assert_eq!(count["inserted"], 0, "{table}");
        assert_eq!(count["updated"], 0, "{table}");
    }
    let sales = call(&pool, "POST", "/api/demo/demand", &body, 200).await?;
    assert!(sales == before, "Demand at {FIRST} changed");
    call(&pool, "POST", "/api/import", sales.as_bytes(), 200).await?;

    let sales = post(&pool, "/api/demo/demand", &demand(SECOND, "TWO")).await?;
    let made = made_at_second()?;
    let sold: BTreeSet<&str> = rows(&sales, "sales_order_line")?
        .iter()
        .filter_map(|r| r["item"].as_str())
        .collect();
    assert_eq!(sold.len(), 30);
    assert!(sold.iter().any(|n| n.starts_with("D10-F")));
    assert!(
        sold.iter()
            .all(|&n| n.starts_with("D10-F") || made.contains(n)),
        "{sold:?}"
    );
    post(&pool, "/api/import", &sales).await?;

    // D10-F02-04 uses D10-S004, which site two makes.
    let sale = json!({
        "sales_order":[{"number":"CHAIN","subsidiary":"D10-SUB","type":"standard","status":"open",
            "customer":"D10-C00","site_location":SECOND}],
        "sales_order_line":[{"sales_order":"CHAIN","line_number":1,"number":"CHAIN-1",
            "status":"open","item":"D10-F02-04","demand_pool":"COMMON","ordered_quantity":"10",
            "uom":"D10-EA","promised_at":"2026-12-15T15:00:00Z"}]
    });
    post(&pool, "/api/import", &sale).await?;

    let mut run = json!({"snapshot_at":"2026-01-05T08:00:00Z","horizon_days":400,
                         "plan_capacity":true});
    let mrp = published(&pool, "/api/mrp/run", &run).await?;
    let path = [
        step("D10-F02-04", SECOND, "transfer", Some(FIRST)),
        step("D10-F02-04", FIRST, "work", None),
        step("D10-S004", FIRST, "transfer", Some(SECOND)),
        step("D10-S004", SECOND, "work", None),
        step("D10-P0028", SECOND, "purchase", None),
    ];
    let chain = plan_chain(&pool, mrp, "CHAIN-1").await?;
    for expected in &path {
        assert!(chain.contains(expected), "{expected:?} in {chain:?}");
    }
    let uncovered: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_requirement WHERE mrp_run_id=$1 AND uncovered_qty>0",
    )
    .bind(mrp)
    .fetch_one(&pool)
    .await?;
    assert_eq!(uncovered, 0);
    let loaded: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT l.number FROM mrp_capacity_load c
         JOIN work_center w ON w.id=c.work_center_id JOIN location l ON l.id=w.site_location_id
         WHERE c.mrp_run_id=$1 ORDER BY 1",
    )
    .bind(mrp)
    .fetch_all(&pool)
    .await?;
    assert_eq!(loaded, [FIRST, SECOND]);

    let fields = run.as_object_mut().context("run")?;
    fields.remove("plan_capacity");
    fields.insert("mrp_run_id".into(), json!(mrp.to_string()));
    fields.insert("fail_fast".into(), json!(true));
    let schedule = published(&pool, "/api/scheduling/run", &run).await?;
    let sites: Vec<(String, i64)> = sqlx::query_as(
        "SELECT l.number, count(*) FROM sched_operation_schedule s
         JOIN sched_order o ON (o.sched_run_id,o.id)=(s.sched_run_id,s.sched_order_id)
         JOIN location l ON l.id=o.site_location_id
         WHERE s.sched_run_id=$1 AND s.status='scheduled' GROUP BY 1 ORDER BY 1",
    )
    .bind(schedule)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        sites.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(),
        [FIRST, SECOND]
    );
    let url = format!("/api/scheduling/summary?run={schedule}");
    let summary: Value = serde_json::from_str(&call(&pool, "GET", &url, b"", 200).await?)?;
    assert_eq!(summary["mrp_run_id"], mrp.to_string());
    assert_eq!(summary["orders"]["unscheduled"], 0, "{summary}");
    // The generator gives each site 60 lines and the chain adds one.
    assert_eq!(summary["sales_lines"]["total"], 121, "{summary}");
    assert_eq!(summary["sales_lines"]["unscheduled"], 0, "{summary}");
    assert_eq!(summary["transfers"]["unscheduled"], 0, "{summary}");
    // No order is firm, so each direct supply is a planned order.
    let moved: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM sched_transfer WHERE sched_run_id=$1),
                count(DISTINCT r.demand_sales_order_line_id)
         FROM sched_transfer t JOIN mrp_supply s ON s.planned_order_id=t.planned_order_id
         JOIN mrp_pegging p ON (p.mrp_run_id,p.supply_id)=(s.mrp_run_id,s.id)
         JOIN mrp_requirement r ON (r.mrp_run_id,r.id)=(p.mrp_run_id,p.requirement_id)
         WHERE t.sched_run_id=$1",
    )
    .bind(schedule)
    .fetch_one(&pool)
    .await?;
    assert!(moved.1 > 1, "{moved:?}");
    assert_eq!(summary["transfers"]["total"], moved.0, "{summary}");
    assert_eq!(summary["sales_lines"]["transferred"], moved.1, "{summary}");

    // Follow the sale back to the purchase with the dates of the schedule.
    let trips = scheduled_chain(&pool, schedule, "CHAIN-1").await?;
    for trip in &trips {
        // The sale also gets its goods before the end of its need date.
        assert!(trip.usable_at <= trip.needed_at, "{trip:?}");
    }
    let mut parents = BTreeSet::from([None]);
    for expected in path {
        let found: Vec<&Trip> = trips
            .iter()
            .filter(|t| parents.contains(&t.parent) && t.step == expected)
            .collect();
        assert!(!found.is_empty(), "{expected:?} in {trips:?}");
        for trip in &found {
            let days = match (expected.order_type.as_str(), expected.site.as_str()) {
                ("transfer", SECOND) => 5,
                ("transfer", _) => 3,
                _ => 0,
            };
            let starts_at = trip.starts_at.unwrap_or(trip.usable_at);
            assert!(
                trip.usable_at >= starts_at + Duration::days(days),
                "{trip:?}"
            );
        }
        parents = found.iter().map(|t| Some(t.child)).collect();
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn demand_without_a_source_at_the_site_still_fails(pool: PgPool) -> Result<()> {
    let two: Value = serde_json::from_str(&catalog(&pool, "?sites=2").await?)?;
    post(&pool, "/api/import", &two).await?;
    let due = "2026-12-15T15:00:00Z";
    let sale = json!({
        "sales_order":[{"number":"LOST","subsidiary":"D10-SUB","type":"standard","status":"open",
            "customer":"D10-C00","site_location":SECOND}],
        "sales_order_line":[{"sales_order":"LOST","line_number":1,"number":"LOST-1",
            "status":"open","item":"D10-A0001","demand_pool":"COMMON","ordered_quantity":"1",
            "uom":"D10-EA","promised_at":due}]
    });
    post(&pool, "/api/import", &sale).await?;
    let run = json!({"snapshot_at":"2026-01-05T08:00:00Z","horizon_days":400});
    let body = serde_json::to_vec(&run)?;
    let error: Value =
        serde_json::from_str(&call(&pool, "POST", "/api/mrp/run", &body, 422).await?)?;
    assert_eq!(error["code"], "invalid_data");
    let message = error["message"].as_str().context("message")?;
    assert!(message.contains("missing planning policy"), "{message}");
    Ok(())
}
