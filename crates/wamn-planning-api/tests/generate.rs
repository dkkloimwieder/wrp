//! The generated orders and stock of a simulation with a catalog from the database.

mod common;

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use chrono::{Days, NaiveDate};
use mrp_core::NodeKey;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::PgPool;
use wamn_mrp::{ExtractOptions, extract_on};
use wamn_sim::generate::catalog::{self, Catalog};
use wamn_sim::generate::load::{CenterLoad, LoadLine, of_lines};
use wamn_sim::generate::orders::{self, SalesDates, SalesLine};
use wamn_sim::generate::profile::DemandProfile;
use wamn_sim::generate::{
    DemandFault, LoadSettings, OrderSettings, Peak, Quantity, StockSettings, stock,
};

async fn call(pool: &PgPool, method: &str, path: &str, body: &str) -> Result<Value> {
    let media = if body.is_empty() {
        ""
    } else {
        "application/json"
    };
    let reply = common::request(pool, method, path, media, body.as_bytes()).await?;
    let start: String = reply.body.chars().take(500).collect();
    assert_eq!(reply.status, 200, "{path} {start}");
    assert_eq!(reply.content_type, "application/json");
    Ok(serde_json::from_str(&reply.body)?)
}

async fn import(pool: &PgPool, data: &Value) -> Result<()> {
    call(pool, "POST", "/api/import", &data.to_string()).await?;
    Ok(())
}

fn date(text: &str) -> Result<NaiveDate> {
    Ok(text.parse()?)
}

/// A run with a warm-up of 120 days, 90 counted days and generated stock.
fn dates() -> Result<SalesDates> {
    let start = date("2026-01-05")?;
    let dates = SalesDates::new(
        start,
        0,
        start + Days::new(120),
        90,
        start + Days::new(120 + 90 + 90 + 180 + 120),
    );
    dates.map_err(|fault| anyhow::anyhow!("{fault:?}"))
}

fn node(catalog: &Catalog, line: &SalesLine) -> NodeKey {
    let site = &catalog.sites[line.site];
    NodeKey {
        item_id: site.items[line.item].id.clone(),
        site_location_id: site.id.clone(),
    }
}

/// Load of the lines that are due in the 90 days of the main part.
fn load(
    factory: &wamn_sim::generate::factory::Factory,
    catalog: &Catalog,
    lines: &[SalesLine],
    main: NaiveDate,
) -> Result<Vec<CenterLoad>> {
    let mut found = Vec::new();
    for line in lines {
        let day = (line.date - main).num_days();
        if (0..90).contains(&day) {
            found.push(LoadLine {
                node: node(catalog, line),
                day: u32::try_from(day)?,
                quantity: line.base_quantity,
            });
        }
    }
    of_lines(factory, &found, 90).map_err(|fault| anyhow::anyhow!("{fault:?}"))
}

/// The real lines of the demo catalog load the busiest work center near the target.
#[sqlx::test(migrations = "../../migrations")]
async fn the_demo_catalog_gets_the_load_of_the_settings(pool: PgPool) -> Result<()> {
    import(
        &pool,
        &call(&pool, "GET", "/api/demo/catalog?sites=2", "").await?,
    )
    .await?;
    let dates = dates()?;
    let mut db = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let start = date("2026-01-05")?;
    let all = catalog::read(&mut db, None, start, dates.range()).await?;
    let numbers: Vec<_> = all.sites.iter().map(|site| site.number.as_str()).collect();
    assert_eq!(numbers, ["D10-SITE", "D10-SITE-2"]);
    let mut one = all.clone();
    one.sites.truncate(1);
    let factory = catalog::factory(&mut db, "UTC", start, start + Days::new(210)).await?;
    let options = ExtractOptions {
        plan_capacity: Some(false),
        ..ExtractOptions::new("2026-01-05T00:00:00Z".parse()?)
    };
    let snapshot = extract_on(&mut db, &options).await?.snapshot;
    let top = Some((160, 42));
    // The last row has the numbers of the preset for a top, and both sites sell.
    for (catalog, count, items, percent, peak) in [
        (&one, 500, 500, 80, None),
        (&one, 500, 499, 80, None),
        (&all, 500, 499, 80, None),
        (&one, 500, 500, 70, top),
        (&all, 250, 250, 70, top),
    ] {
        let peak = peak.map(|(percent, length_days)| Peak {
            percent,
            day: 45,
            length_days,
        });
        let settings = OrderSettings {
            orders: count,
            lines_per_order: 1,
            items,
            min_levels: 1,
            sales_days: 90,
            quantity: Quantity::Load(LoadSettings {
                load_percent: percent,
                peak,
                variation_percent: 20,
                top_items_percent: 60,
            }),
            seed: 1,
        };
        let profile = DemandProfile::from_settings(catalog, Some(&factory), &settings, &dates, 210);
        let profile = profile.map_err(|fault| anyhow::anyhow!("{fault:?}"))?;
        let lines = orders::generate(catalog, &profile, &settings, &dates);
        let lines = lines.map_err(|fault| anyhow::anyhow!("{fault:?}"))?;
        let centers = load(&factory, catalog, &lines, dates.main())?;
        assert_eq!(centers.len(), 20);
        let busiest = centers[0].load_pct.context("open hours")?;
        assert!((busiest - Decimal::from(percent)).abs() <= Decimal::from(3));

        let settings = StockSettings {
            cover_lead_time: true,
            min_cover_days: 2,
            max_cover_days: 10,
            min_stock_percent: 100,
            max_stock_percent: 100,
            empty_items_percent: 0,
            seed: 1,
        };
        let stock = stock::generate(&factory, &snapshot, &profile, &settings);
        let stock = stock.map_err(|fault| anyhow::anyhow!("{fault:?}"))?;
        assert!(stock.rows.iter().all(|row| row.units.is_integer()));
        assert_eq!((stock.not_planned, stock.other_pool), (0, 0));
        // The purchases of the demo catalog take 10 to 60 working days.
        assert!(stock.longest_lead_days >= 60);
    }
    Ok(())
}

/// The first site makes the items of both. So one unit for each of the 1,000 lines loads its
/// busiest work center with 71.1 percent already.
#[sqlx::test(migrations = "../../migrations")]
async fn too_many_orders_for_a_low_load_name_the_work_center(pool: PgPool) -> Result<()> {
    import(
        &pool,
        &call(&pool, "GET", "/api/demo/catalog?sites=2", "").await?,
    )
    .await?;
    let dates = dates()?;
    let start = date("2026-01-05")?;
    let mut db = pool.acquire().await?;
    let all = catalog::read(&mut db, None, start, dates.range()).await?;
    let factory = catalog::factory(&mut db, "UTC", start, start + Days::new(210)).await?;
    let settings = OrderSettings {
        orders: 500,
        lines_per_order: 1,
        items: 500,
        min_levels: 1,
        sales_days: 90,
        quantity: Quantity::Load(LoadSettings {
            load_percent: 70,
            peak: None,
            variation_percent: 20,
            top_items_percent: 60,
        }),
        seed: 1,
    };
    let fault = DemandProfile::from_settings(&all, Some(&factory), &settings, &dates, 210);
    let expected = DemandFault::LoadTooLow {
        work_center: "D10-W8".into(),
        site: "D10-SITE".into(),
        percent: "71.1".parse()?,
    };
    assert_eq!(fault.err(), Some(expected));
    Ok(())
}

/// The main part of a run with two quantities has the orders of the demo endpoint.
#[sqlx::test(migrations = "../../migrations")]
async fn a_range_of_quantities_gives_the_orders_of_the_demo_endpoint(pool: PgPool) -> Result<()> {
    let mut data: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    data["calendar"][0]["workday_mask"] = json!(31);
    let mut customer = data["customer"][0].clone();
    customer["number"] = json!("SECOND");
    let customers = data["customer"].as_array_mut().context("customers")?;
    customers.push(customer);
    import(&pool, &data).await?;
    let dates = dates()?;
    let body = json!({"site":"PLANT","start_date":dates.main(),"sales_days":90,"orders":40,
        "items":2,"lines_per_order":2,"min_qty":1,"max_qty":10,"forecast_weeks":0,"seed":5,
        "prefix":"SIM-PLANT"});
    let answer = call(&pool, "POST", "/api/demo/demand", &body.to_string()).await?;

    let mut db = pool.acquire().await?;
    let site = Some("PLANT");
    let catalog = catalog::read(&mut db, site, date("2026-01-05")?, dates.range()).await?;
    let settings = OrderSettings {
        orders: 40,
        lines_per_order: 2,
        items: 2,
        min_levels: 1,
        sales_days: 90,
        quantity: Quantity::Range { min: 1, max: 10 },
        seed: 5,
    };
    let profile = DemandProfile::from_settings(&catalog, None, &settings, &dates, 210);
    let profile = profile.map_err(|fault| anyhow::anyhow!("{fault:?}"))?;
    let lines = orders::generate(&catalog, &profile, &settings, &dates);
    let lines = lines.map_err(|fault| anyhow::anyhow!("{fault:?}"))?;
    let end = dates.main() + Days::new(90);
    let main = lines
        .iter()
        .filter(|line| line.date >= dates.main() && line.date < end);
    let found = main.map(|line| {
        let site = &catalog.sites[line.site];
        json!({
            "order": line.order, "line": line.line, "item": site.items[line.item].number,
            "customer": catalog.customers[line.customer].number,
            "date": line.date, "quantity": line.quantity.to_string()
        })
    });
    let orders = answer["sales_order"].as_array().context("orders")?;
    let expected = answer["sales_order_line"].as_array().context("lines")?;
    let expected = expected.iter().map(|line| {
        let order = orders
            .iter()
            .find(|row| row["number"] == line["sales_order"]);
        let date = line["promised_at"].as_str().and_then(|text| text.get(..10));
        json!({
            "order": line["sales_order"], "line": line["line_number"], "item": line["item"],
            "customer": order.map(|row| &row["customer"]),
            "date": date, "quantity": line["ordered_quantity"]
        })
    });
    assert_eq!(found.collect::<Vec<_>>(), expected.collect::<Vec<_>>());
    Ok(())
}

/// The generator draws whole sales units, so half a piece would make an order that MRP refuses.
#[sqlx::test(migrations = "../../migrations")]
async fn an_item_with_whole_units_needs_a_whole_sales_unit(pool: PgPool) -> Result<()> {
    import(
        &pool,
        &serde_json::from_str(include_str!("../../../examples/demo.json"))?,
    )
    .await?;
    let sold = async |rate: &str, whole: bool| {
        let mut db = pool.begin().await?;
        sqlx::query("UPDATE unit_of_measure_type SET whole_units = $1")
            .bind(whole)
            .execute(&mut *db)
            .await?;
        sqlx::query(
            "WITH unit AS (
                INSERT INTO unit_of_measure (id, uom_type_id, code, name, base, conversion_rate)
                SELECT gen_random_uuid(), uom_type_id, 'PACK', 'Pack', false, $1::numeric
                FROM item WHERE number = 'PUMP' RETURNING id
             ) UPDATE item SET sales_uom_id = unit.id FROM unit WHERE number = 'PUMP'",
        )
        .bind(rate)
        .execute(&mut *db)
        .await?;
        let start = date("2026-01-05")?;
        let catalog = catalog::read(&mut db, Some("PLANT"), start, (start, 7)).await?;
        let items = catalog.sites[0]
            .items
            .iter()
            .map(|item| item.number.clone());
        anyhow::Ok(items.collect::<BTreeSet<_>>())
    };
    let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(sold("0.5", true).await?, names(&["ROTOR"]));
    assert_eq!(sold("0.5", false).await?, names(&["PUMP", "ROTOR"]));
    assert_eq!(sold("12", true).await?, names(&["PUMP", "ROTOR"]));
    Ok(())
}
