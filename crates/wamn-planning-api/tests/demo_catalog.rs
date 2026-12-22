mod common;

use anyhow::{Context, Result};
use chrono::{Months, NaiveDate};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[path = "../examples/make_demo_catalog.rs"]
mod generator;

const ITEMS: &str = include_str!("../demo/item.csv");
const BOM: &str = include_str!("../demo/bom.csv");

#[test]
fn generator_reproduces_files() -> Result<()> {
    let (items, bom) = generator::generate()?;
    assert!(items == ITEMS, "item.csv differs");
    assert!(bom == BOM, "bom.csv differs");
    Ok(())
}

#[test]
fn each_operation_takes_the_expected_time_per_unit() -> Result<()> {
    let mut categories = BTreeMap::new();
    for row in csv::Reader::from_reader(ITEMS.as_bytes()).records() {
        let row = row?;
        categories.insert(row[0].to_owned(), row[2].to_owned());
    }
    let mut rates = BTreeMap::<_, BTreeSet<_>>::new();
    for row in csv::Reader::from_reader(BOM.as_bytes()).records() {
        let row = row?;
        assert_eq!(&row[3], "1800", "{} operation {}", &row[0], &row[1]);
        rates
            .entry(categories[&row[0]].as_str())
            .or_default()
            .insert(row[4].parse::<Decimal>()?);
    }
    for (category, min, max) in [
        ("shared", 1, 5),
        ("subassembly", 15, 60),
        ("finished", 30, 180),
    ] {
        let rates = &rates[category];
        let fastest = rates.last().context("Missing run rate")?;
        let seconds = |rate| {
            Decimal::from(3600)
                .checked_div(rate)
                .context("Invalid rate")
        };
        assert_eq!(seconds(*fastest)?, Decimal::from(min * 60), "{category}");
        // Scheduling cuts rates to six decimal places and rounds time up to seconds.
        let mut scheduled = BTreeSet::new();
        for rate in rates {
            scheduled.insert(seconds(rate.trunc_with_scale(6))?.ceil());
        }
        assert_eq!(
            scheduled.last(),
            Some(&Decimal::from(max * 60)),
            "{category}"
        );
        assert!(scheduled.len() > 2, "No intermediate time for {category}");
    }
    Ok(())
}

#[derive(Default)]
struct Item {
    category: String,
    depth: u32,
    days: u32,
    stock: u32,
    children: BTreeMap<String, u32>,
    operations: BTreeMap<u32, (String, Decimal, Decimal)>,
}

// Return depth, total units below this item and the longest path in working days.
fn explode(
    items: &BTreeMap<String, Item>,
    key: &str,
    path: &mut BTreeSet<String>,
) -> (u32, u32, u32) {
    assert!(path.insert(key.into()), "cycle at {key}");
    let item = &items[key];
    let mut depth = 0;
    let mut units = 0;
    let mut longest = 0;
    for (child, qty) in &item.children {
        let (levels, count, days) = explode(items, child, path);
        depth = depth.max(levels + 1);
        units += qty * (1 + count);
        longest = longest.max(days);
    }
    path.remove(key);
    (depth, units, longest + item.days)
}

#[test]
fn catalog_structure_and_lead_times() -> Result<()> {
    let mut items = BTreeMap::new();
    let mut counts = BTreeMap::new();
    let mut stocked = BTreeMap::new();
    let mut finished = [0; 20];
    let mut shared = [0; 3];
    for row in csv::Reader::from_reader(ITEMS.as_bytes()).records() {
        let r = row?;
        let category = &r[2];
        let depth = r[3].parse::<u32>()?;
        *counts.entry(category.to_owned()).or_insert(0) += 1;
        let stock = r[7].parse()?;
        if stock > 0 {
            *stocked.entry((category.to_owned(), stock)).or_insert(0) += 1;
        }
        match category {
            "finished" => finished[usize::try_from(depth)? - 1] += 1,
            "shared" => shared[usize::try_from(depth)? - 1] += 1,
            _ => (),
        }
        assert!(
            items
                .insert(
                    r[0].to_owned(),
                    Item {
                        category: category.into(),
                        depth,
                        days: r[4].parse()?,
                        stock,
                        ..Item::default()
                    }
                )
                .is_none()
        );
    }
    assert_eq!(items.len(), 10000);
    assert_eq!(finished, [20; 20]);
    assert_eq!(shared, [500, 200, 100]);
    assert_eq!(counts["subassembly"], 3800);
    assert_eq!(counts["shared"], 800);
    assert_eq!(counts["purchased"], 5000);
    assert_eq!(
        stocked,
        BTreeMap::from([
            (("subassembly".into(), 5), 760),
            (("shared".into(), 100), 160),
            (("purchased".into(), 200), 1250),
        ])
    );
    let mut uses = BTreeMap::new();
    for row in csv::Reader::from_reader(BOM.as_bytes()).records() {
        let r = row?;
        let child = &items[&r[5]];
        let qty = r[6].parse()?;
        assert!(
            (1..=match child.category.as_str() {
                "purchased" => 4,
                "shared" => 2,
                "subassembly" => 1,
                _ => 0,
            })
                .contains(&qty)
        );
        *uses.entry(r[5].to_owned()).or_insert(0) += 1;
        let parent = items
            .get_mut(&r[0])
            .ok_or_else(|| anyhow::anyhow!("unknown parent"))?;
        assert!(parent.children.insert(r[5].to_owned(), qty).is_none());
        let timing = (r[2].into(), r[3].parse()?, r[4].parse()?);
        if let Some(old) = parent.operations.insert(r[1].parse()?, timing.clone()) {
            assert_eq!(old, timing);
        }
    }
    let mut largest = 0;
    let mut paths = Vec::new();
    for (key, item) in &items {
        let (depth, units, days) = explode(&items, key, &mut BTreeSet::new());
        assert_eq!(depth, item.depth, "{key}");
        match item.category.as_str() {
            "finished" => {
                largest = largest.max(units);
                assert!(units <= 1000, "{key} needs {units}");
                if depth == 20 {
                    paths.push(days);
                    assert!((75..=120).contains(&days), "{key} takes {days} days");
                    let mut link = Some(item);
                    while let Some(i) = link {
                        assert_eq!(i.stock, 0);
                        link = i
                            .children
                            .keys()
                            .map(|k| &items[k])
                            .find(|c| c.category == "subassembly");
                    }
                }
            }
            "subassembly" => assert_eq!(uses[key], 1),
            "shared" => assert!(uses[key] >= 3),
            "purchased" => {
                assert!(uses[key] >= 2 && (10..=60).contains(&item.days));
                assert_eq!(depth, 0);
                continue;
            }
            _ => anyhow::bail!("unknown category"),
        }
        let count = |category: &str| {
            item.children
                .keys()
                .filter(|k| items[*k].category == category)
                .count()
        };
        let shared = item.category == "shared";
        assert_eq!(count("shared"), usize::from(depth > 1));
        assert_eq!(count("subassembly"), usize::from(depth > 1 && !shared));
        assert!(if shared {
            count("purchased") == 3
        } else {
            (2..=4).contains(&count("purchased"))
        });
        assert!((1..=2).contains(&item.operations.len()));
        let lot = if shared { 100 } else { 10 };
        let mut seconds = Decimal::ZERO;
        for (_, setup, rate) in item.operations.values() {
            let run = Decimal::from(lot * 3600)
                .checked_div(*rate)
                .with_context(|| format!("Invalid rate for {key}"))?;
            seconds = seconds
                .checked_add(*setup)
                .and_then(|total| total.checked_add(run))
                .context("Operation time overflow")?;
        }
        let days = seconds
            .checked_div(Decimal::from(16 * 3600))
            .context("Lead time overflow")?;
        assert_eq!(Decimal::from(item.days), days.ceil(), "{key}");
        let max_days = if item.category == "finished" { 4 } else { 2 };
        assert!((1..=max_days).contains(&item.days), "{key}");
    }
    eprintln!("largest {largest}, working days {paths:?}");
    Ok(())
}

async fn import(pool: &PgPool, body: &[u8]) -> Result<Value> {
    let response = common::request(pool, "POST", "/api/import", "application/json", body).await?;
    assert_eq!(response.status, 200, "{}", response.body);
    assert_eq!(response.content_type, "application/json");
    Ok(serde_json::from_str(&response.body)?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn importing_twice_changes_nothing_and_mrp_plans_all_twenty_levels(
    pool: PgPool,
) -> Result<()> {
    let catalog = common::request(&pool, "GET", "/api/demo/catalog", "", b"").await?;
    assert_eq!(catalog.status, 200);
    let first = import(&pool, catalog.body.as_bytes()).await?;
    assert_eq!(first["item"]["inserted"], 10000);
    let second = import(&pool, catalog.body.as_bytes()).await?;
    for table in first.as_object().context("Missing import counts")?.keys() {
        assert_eq!(second[table]["inserted"], 0, "{table}");
        assert_eq!(second[table]["updated"], 0, "{table}");
    }

    let on_time = plan_sale(&pool, "2027-01-05").await?;
    check_chain(&pool, on_time).await?;
    let short = plan_sale(&pool, "2026-02-05").await?;
    check_late_sale(&pool, short).await
}

async fn check_late_sale(pool: &PgPool, short: Uuid) -> Result<()> {
    let (due, projected, late): (NaiveDate, NaiveDate, bool) = sqlx::query_as(
        "SELECT r.need_date, o.projected_available_date, p.late
         FROM mrp_requirement r
         JOIN mrp_pegging p ON (p.mrp_run_id,p.requirement_id)=(r.mrp_run_id,r.id)
         JOIN mrp_supply s ON (s.mrp_run_id,s.id)=(p.mrp_run_id,p.supply_id)
         JOIN mrp_planned_order o ON (o.mrp_run_id,o.id)=(s.mrp_run_id,s.planned_order_id)
         WHERE r.mrp_run_id=$1 AND r.demand_sales_order_line_id IS NOT NULL",
    )
    .bind(short)
    .fetch_one(pool)
    .await?;
    assert_eq!(due, "2026-02-05".parse::<NaiveDate>()?);
    assert!(projected > due, "Projected {projected}, due {due}");
    assert!(late, "MRP should mark the sale late");
    let messages: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_action_message a JOIN item i ON i.id=a.item_id
         WHERE a.mrp_run_id=$1 AND i.number=$2 AND a.action_type='late_component'",
    )
    .bind(short)
    .bind(PRODUCT)
    .fetch_one(pool)
    .await?;
    assert_eq!(messages, 1, "Missing late component message for {PRODUCT}");
    Ok(())
}

const PRODUCT: &str = "D10-F20-00";

async fn plan_sale(pool: &PgPool, date: &str) -> Result<Uuid> {
    let snapshot = "2026-01-05T00:00:00Z";
    let due = format!("{date}T15:00:00Z");
    let sale = json!({
        "sales_order": [{
            "number":"D10-SO1","subsidiary":"D10-SUB","type":"standard","status":"open",
            "customer":"D10-C00","site_location":"D10-SITE","issued_at":snapshot
        }],
        "sales_order_line": [{
            "sales_order":"D10-SO1","line_number":1,"number":"D10-SO1-1","status":"open",
            "item":PRODUCT,"demand_pool":"COMMON","ordered_quantity":"10","uom":"D10-EA",
            "requested_at":due,"promised_at":due
        }]
    });
    import(pool, &serde_json::to_vec(&sale)?).await?;
    let mut extract = wamn_mrp::ExtractOptions::new(snapshot.parse()?);
    extract.display_horizon_days = 400;
    let options = wamn_mrp::RunOptions {
        extract,
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    Ok(wamn_mrp::run(pool, &options).await?.run_id)
}

async fn check_chain(pool: &PgPool, run: Uuid) -> Result<()> {
    let mut children = BTreeMap::new();
    for row in csv::Reader::from_reader(BOM.as_bytes()).records() {
        let row = row?;
        if row[5].starts_with("D10-A") {
            children.insert(row[0].to_owned(), row[5].to_owned());
        }
    }
    #[derive(sqlx::FromRow)]
    struct WorkOrder {
        number: String,
        release_date: NaiveDate,
        available_date: NaiveDate,
        quantity: Decimal,
        projected_available_date: Option<NaiveDate>,
        past_due: bool,
    }
    let orders: Vec<WorkOrder> = sqlx::query_as(
        "SELECT i.number, o.release_date, o.available_date, o.quantity,
                o.projected_available_date, o.past_due
         FROM mrp_planned_order o JOIN item i ON i.id=o.item_id
         WHERE o.mrp_run_id=$1 AND o.order_type='work'",
    )
    .bind(run)
    .fetch_all(pool)
    .await?;
    let order = |item: &str| {
        let matches: Vec<_> = orders.iter().filter(|o| o.number == item).collect();
        assert_eq!(matches.len(), 1, "Expected one work order for {item}");
        matches[0]
    };
    let mut item = PRODUCT;
    let mut deadline = "2027-01-05".parse::<NaiveDate>()?;
    for level in (1..=20).rev() {
        let work = order(item);
        assert_eq!(work.quantity, Decimal::TEN, "{item}");
        assert_eq!(
            work.projected_available_date,
            Some(work.available_date),
            "{item}"
        );
        assert!(!work.past_due, "{item} is past due");
        let available = work.available_date;
        assert!(
            available <= deadline,
            "{item} available {available}, needed {deadline}"
        );
        if level > 1 {
            item = children
                .get(item)
                .with_context(|| format!("Missing child for {item}"))?;
            deadline = work.release_date;
        } else {
            assert!(!children.contains_key(item), "The chain exceeds 20 levels");
        }
    }
    let late: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mrp_pegging WHERE mrp_run_id=$1 AND late")
            .bind(run)
            .fetch_one(pool)
            .await?;
    assert_eq!(late, 0);
    let first: NaiveDate = sqlx::query_scalar(
        "SELECT min(release_date) FROM mrp_planned_order WHERE mrp_run_id=$1 AND order_type='purchase'",
    ).bind(run).fetch_one(pool).await?;
    let finished = order(PRODUCT).available_date;
    assert!(
        (first + Months::new(3)..=first + Months::new(6)).contains(&finished),
        "First purchase {first}, finished {finished}"
    );
    Ok(())
}
