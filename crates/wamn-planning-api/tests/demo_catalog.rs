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
    max_order_qty: u32,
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
                        max_order_qty: r[8].parse()?,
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
        let lot = item.max_order_qty.min(if shared { 100 } else { 10 });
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
        assert_eq!(item.days, 1, "{key}");
    }
    // Longest path for each 20-level product, in product number order.
    assert_eq!(
        paths,
        [
            73, 77, 78, 76, 80, 75, 78, 80, 73, 75, 79, 79, 76, 78, 78, 78, 79, 78, 78, 75
        ]
    );
    eprintln!("largest {largest}, working days {paths:?}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_work_center_has_three_resources(pool: PgPool) -> Result<()> {
    let catalog = common::request(&pool, "GET", "/api/demo/catalog", "", b"").await?;
    assert_eq!(catalog.status, 200);
    let data: Value = serde_json::from_str(&catalog.body)?;
    let groups = data["sched_resource_group"]
        .as_array()
        .context("Missing groups")?;
    let members = data["sched_resource_group_member"]
        .as_array()
        .context("Missing members")?;
    assert_eq!(groups.len(), 10);
    for group in groups {
        let resources: BTreeSet<_> = members
            .iter()
            .filter(|row| row["group"]["code"] == group["code"])
            .map(|row| {
                row["resource"]["code"]
                    .as_str()
                    .context("Missing resource code")
            })
            .collect::<Result<_>>()?;
        assert_eq!(resources.len(), 3, "{}", group["work_center"]);
    }
    assert_eq!(
        data["sched_resource"]
            .as_array()
            .context("Missing resources")?
            .len(),
        30
    );
    Ok(())
}

async fn import(pool: &PgPool, body: &[u8]) -> Result<Value> {
    let response = common::request(pool, "POST", "/api/import", "application/json", body).await?;
    assert_eq!(response.status, 200, "{}", response.body);
    assert_eq!(response.content_type, "application/json");
    Ok(serde_json::from_str(&response.body)?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_max_order_factors_return_422(pool: PgPool) -> Result<()> {
    for value in [
        "0",
        "1001",
        "-1",
        "text",
        "1.0",
        "1.5",
        "",
        "1&max_order_factor=2",
    ] {
        let path = format!("/api/demo/catalog?max_order_factor={value}");
        let response = common::request(&pool, "GET", &path, "", b"").await?;
        assert_eq!(response.status, 422, "{path}");
        assert_eq!(response.content_type, "application/json");
        let error: Value = serde_json::from_str(&response.body)?;
        assert_eq!(error["code"], "invalid_data");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|m| m.contains("max_order_factor"))
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn max_order_factor_accepts_both_bounds(pool: PgPool) -> Result<()> {
    let catalog = common::request(&pool, "GET", "/api/demo/catalog", "", b"").await?;
    assert_eq!(catalog.status, 200);
    let path = "/api/demo/catalog?max_order_factor=1";
    let one = common::request(&pool, "GET", path, "", b"").await?;
    assert!(
        one.body == catalog.body,
        "Factor 1 differs from the default"
    );
    let path = "/api/demo/catalog?max_order_factor=1000";
    let largest = common::request(&pool, "GET", path, "", b"").await?;
    assert_eq!(largest.status, 200);
    let mut expected: Value = serde_json::from_str(&catalog.body)?;
    for source in expected["item_source"]
        .as_array_mut()
        .context("Missing sources")?
    {
        let max = source["max_order_qty"]
            .as_str()
            .context("Missing maximum")?
            .parse::<u64>()?;
        let scaled = max.checked_mul(1000).context("Maximum overflow")?;
        source["max_order_qty"] = json!(scaled.to_string());
    }
    assert!(
        largest.body == serde_json::to_string(&expected)?,
        "Only maximums should change"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn reimport_with_max_order_factor_changes_only_source_maximums(pool: PgPool) -> Result<()> {
    let catalog = common::request(&pool, "GET", "/api/demo/catalog", "", b"").await?;
    let first = import(&pool, catalog.body.as_bytes()).await?;
    assert_eq!(first["item_source"]["inserted"], 10_000);
    const SOURCES: &str = "SELECT (to_jsonb(s) - 'max_order_qty')::text, max_order_qty FROM item_source s ORDER BY id";
    let before: Vec<(String, Decimal)> = sqlx::query_as(SOURCES).fetch_all(&pool).await?;

    let path = "/api/demo/catalog?max_order_factor=10";
    let ten = common::request(&pool, "GET", path, "", b"").await?;
    assert_eq!(ten.status, 200);
    let second = import(&pool, ten.body.as_bytes()).await?;
    for table in first.as_object().context("Missing import counts")?.keys() {
        assert_eq!(second[table]["inserted"], 0, "{table}");
        let updates = if table == "item_source" { 10_000 } else { 0 };
        assert_eq!(second[table]["updated"], updates, "{table}");
        if let Some(deleted) = second[table].get("deleted") {
            assert_eq!(deleted, 0, "{table}");
        }
    }
    let after: Vec<(String, Decimal)> = sqlx::query_as(SOURCES).fetch_all(&pool).await?;
    assert_eq!(after.len(), before.len());
    for ((source, max), (updated, new_max)) in before.into_iter().zip(after) {
        assert_eq!(source, updated);
        assert_eq!(Some(new_max), max.checked_mul(Decimal::TEN), "{source}");
    }
    Ok(())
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
    let pegs: Vec<(NaiveDate, NaiveDate, bool)> = sqlx::query_as(
        "SELECT r.need_date, o.projected_available_date, p.late
         FROM mrp_requirement r
         JOIN mrp_pegging p ON (p.mrp_run_id,p.requirement_id)=(r.mrp_run_id,r.id)
         JOIN mrp_supply s ON (s.mrp_run_id,s.id)=(p.mrp_run_id,p.supply_id)
         JOIN mrp_planned_order o ON (o.mrp_run_id,o.id)=(s.mrp_run_id,s.planned_order_id)
         WHERE r.mrp_run_id=$1 AND r.demand_sales_order_line_id IS NOT NULL",
    )
    .bind(short)
    .fetch_all(pool)
    .await?;
    assert_eq!(pegs.len(), 5, "Five lots of two cover the sale");
    for (due, projected, late) in pegs {
        assert_eq!(due, "2026-02-05".parse::<NaiveDate>()?);
        assert!(projected > due, "Projected {projected}, due {due}");
        assert!(late, "MRP should mark each lot late");
    }
    let messages: (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT a.supply_id)
         FROM mrp_action_message a JOIN item i ON i.id=a.item_id
         WHERE a.mrp_run_id=$1 AND i.number=$2 AND a.action_type='late_component'",
    )
    .bind(short)
    .bind(PRODUCT)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        messages,
        (5, 5),
        "Expected one late component message per lot of {PRODUCT}"
    );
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
        lots: Vec<Decimal>,
        projected_available_date: Option<NaiveDate>,
        past_due: bool,
    }
    let orders: Vec<WorkOrder> = sqlx::query_as(
        "SELECT i.number, o.release_date, o.available_date,
                array_agg(o.quantity ORDER BY o.quantity) AS lots,
                o.projected_available_date, o.past_due
         FROM mrp_planned_order o JOIN item i ON i.id=o.item_id
         WHERE o.mrp_run_id=$1 AND o.order_type='work'
         GROUP BY i.number, o.release_date, o.available_date, o.projected_available_date, o.past_due",
    )
    .bind(run)
    .fetch_all(pool)
    .await?;
    let order = |item: &str| {
        let matches: Vec<_> = orders.iter().filter(|o| o.number == item).collect();
        assert_eq!(matches.len(), 1, "Expected one set of dates for {item}");
        matches[0]
    };
    let mut item = PRODUCT;
    let mut deadline = "2027-01-05".parse::<NaiveDate>()?;
    for level in (1..=20).rev() {
        let work = order(item);
        let expected: &[u32] = match item {
            PRODUCT => &[2; 5],
            "D10-A3422" | "D10-A3434" => &[3, 7],
            "D10-A3429" | "D10-A3435" => &[1, 9],
            _ => &[10],
        };
        assert!(
            work.lots
                .iter()
                .copied()
                .eq(expected.iter().copied().map(Decimal::from)),
            "{item} has lots {:?}",
            work.lots
        );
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

#[test]
fn maximum_build_fills_two_shifts_to_the_next_practical_step() -> Result<()> {
    let mut operations = BTreeMap::<String, BTreeMap<String, (Decimal, Decimal)>>::new();
    for row in csv::Reader::from_reader(BOM.as_bytes()).records() {
        let r = row?;
        operations
            .entry(r[0].into())
            .or_default()
            .insert(r[1].into(), (r[3].parse()?, r[4].parse()?));
    }
    let capacity = Decimal::from(57_600);
    for row in csv::Reader::from_reader(ITEMS.as_bytes()).records() {
        let r = row?;
        if &r[2] == "purchased" {
            continue;
        }
        let key = &r[0];
        let max = r.get(8).context("Missing max_order_qty")?.parse::<u32>()?;
        let step = match max {
            1..=9 => 1,
            10..=99 => 5,
            _ => 50,
        };
        assert!(
            max > 0 && max.is_multiple_of(step),
            "{key} has maximum {max}"
        );
        for qty in [max, max + step] {
            let mut seconds = Decimal::ZERO;
            for &(setup, rate) in operations[key].values() {
                let run = Decimal::from(qty)
                    .checked_mul(Decimal::from(3600))
                    .and_then(|s| s.checked_div(rate))
                    .context("Invalid run time")?;
                seconds = seconds
                    .checked_add(setup)
                    .and_then(|s| s.checked_add(run))
                    .context("Time overflow")?;
            }
            assert_eq!(
                seconds <= capacity,
                qty == max,
                "{key} takes {seconds} seconds for {qty}"
            );
        }
        assert_eq!(&r[4], "1", "{key}");
    }
    Ok(())
}

#[test]
fn purchase_maximums_follow_the_largest_direct_parent_use() -> Result<()> {
    let mut limits = BTreeMap::new();
    let mut purchases = BTreeMap::new();
    for row in csv::Reader::from_reader(ITEMS.as_bytes()).records() {
        let r = row?;
        let max = r.get(8).context("Missing max_order_qty")?.parse::<u64>()?;
        limits.insert(r[0].to_owned(), max);
        if &r[2] == "purchased" {
            purchases.insert(r[0].to_owned(), 0);
        }
    }
    for row in csv::Reader::from_reader(BOM.as_bytes()).records() {
        let r = row?;
        if let Some(largest) = purchases.get_mut(&r[5]) {
            let used = limits[&r[0]]
                .checked_mul(r[6].parse()?)
                .context("Usage overflow")?;
            *largest = used.max(*largest);
        }
    }
    for (key, used) in purchases {
        let expected = used
            .checked_mul(10)
            .context("Purchase overflow")?
            .clamp(500, 5000)
            .next_multiple_of(100);
        assert_eq!(limits[&key], expected, "{key}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn planned_orders_respect_source_maximums(pool: PgPool) -> Result<()> {
    let catalog = common::request(&pool, "GET", "/api/demo/catalog", "", b"").await?;
    import(&pool, catalog.body.as_bytes()).await?;
    let run = plan_sale(&pool, "2027-01-05").await?;
    check_maximum_lead_times(&pool).await?;
    let (work, bought, invalid): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE o.order_type='work'),
                count(*) FILTER (WHERE o.order_type='purchase'),
                count(*) FILTER (WHERE s.max_order_qty IS NULL OR o.quantity > s.max_order_qty)
         FROM mrp_planned_order o JOIN item_source s ON s.id=o.item_source_id
         WHERE o.mrp_run_id=$1",
    )
    .bind(run)
    .fetch_one(&pool)
    .await?;
    assert!(work > 0 && bought > 0);
    assert_eq!(invalid, 0, "Orders with missing or exceeded maximums");
    let sources: BTreeMap<String, Decimal> = sqlx::query_as(
        "SELECT i.number, s.max_order_qty FROM item_source s JOIN item i ON i.id=s.item_id",
    )
    .fetch_all(&pool)
    .await?
    .into_iter()
    .collect();
    for row in csv::Reader::from_reader(ITEMS.as_bytes()).records() {
        let r = row?;
        assert_eq!(sources[&r[0]], r[8].parse::<Decimal>()?, "{}", &r[0]);
    }
    let dampened: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM item_planning_policy p
         JOIN item_source s USING (item_id, site_location_id)
         WHERE s.source_type='buy' AND p.lot_sizing_rule='poq'
           AND p.reschedule_out_dampener_days=p.period_order_days-1",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(dampened, 5000);
    Ok(())
}

async fn check_maximum_lead_times(pool: &PgPool) -> Result<()> {
    // Start on Monday so the next working day is Tuesday on every demo route.
    let options = wamn_mrp::ExtractOptions::new("2026-01-05T00:00:00Z".parse()?);
    let snapshot = wamn_mrp::extract(pool, &options).await?.snapshot;
    let calendars = mrp_core::schedule::CalendarIndex::new(&snapshot)?;
    let tuesday = "2026-01-06".parse::<NaiveDate>()?;
    let mut builds = 0;
    for source in &snapshot.sources {
        if source.source_type == mrp_core::SourceType::Make {
            let max = source.max_order_qty.context("Missing build maximum")?;
            assert!(source.lead_time_per_unit_days.is_some());
            let route = calendars.for_quantity(source, max)?;
            let dates = route.forward(snapshot.snapshot_date, 0)?;
            assert_eq!(dates.receipt_date, tuesday, "{:?}", source.id);
            builds += 1;
        }
    }
    assert_eq!(builds, 5000);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
#[ignore = "Release timing for 25,000 open work orders"]
async fn time_existing_work(pool: PgPool) -> Result<()> {
    let catalog = common::request(&pool, "GET", "/api/demo/catalog", "", b"").await?;
    import(&pool, catalog.body.as_bytes()).await?;
    sqlx::raw_sql(
        "WITH routes AS (
             SELECT s.site_location_id, s.item_id, s.bom_id, r.id AS bom_revision_id,
                    row_number() OVER (ORDER BY i.number) AS n, count(*) OVER () AS total,
                    i.stock_uom_id, l.subsidiary_id
             FROM item_source s JOIN item i ON i.id=s.item_id JOIN location l ON l.id=s.site_location_id
             JOIN bom_revision r ON r.bom_id=s.bom_id AND r.site_location_id=s.site_location_id
             WHERE s.source_type='make'
         )
         INSERT INTO work_order (number, subsidiary_id, site_location_id, item_id, uom_id,
             bom_id,bom_revision_id,quantity, start_qty,planned_start_at,planned_end_at,type_id,status_id)
         SELECT 'test-'||j,subsidiary_id,site_location_id,item_id,stock_uom_id,bom_id,bom_revision_id,
                10, 10,'2026-01-05',date '2026-01-06' + (j%120),
                (SELECT id FROM work_order_type WHERE code='standard'),
                (SELECT id FROM work_order_status WHERE code='open')
         FROM routes CROSS JOIN LATERAL generate_series(n::int,25000,total::int) j;
         INSERT INTO work_order_operation (work_order_id,line_number,number,bom_operation_id,work_center_id,
             setup_time,run_rate,quantity,uom_id,type_id,status_id)
         SELECT w.id,o.line_number,w.number||'-'||o.line_number,o.id,o.work_center_id,o.setup_time,o.run_rate,
                w.quantity,w.uom_id,(SELECT id FROM work_order_operation_type WHERE code='standard'),
                (SELECT id FROM work_order_operation_status WHERE code='open')
         FROM work_order w JOIN bom_operation o ON o.bom_revision_id=w.bom_revision_id;
         ANALYZE work_order; ANALYZE work_order_operation;"
    ).execute(&pool).await?;
    let ops: i64 = sqlx::query_scalar("SELECT count(*) FROM work_order_operation")
        .fetch_one(&pool)
        .await?;
    for on in [false, true] {
        let mut options = wamn_mrp::ExtractOptions::new("2026-01-05T00:00:00Z".parse()?);
        options.plan_capacity = Some(on);
        let start = std::time::Instant::now();
        let data = wamn_mrp::extract(&pool, &options).await?;
        eprintln!(
            "capacity {on}, {ops} operations, extraction {:?}",
            start.elapsed()
        );
        assert_eq!(data.snapshot.capacity.is_some(), on);
        if let Some(input) = data.snapshot.capacity {
            assert_eq!(input.existing_orders.len(), 25_000);
        }
    }
    Ok(())
}
