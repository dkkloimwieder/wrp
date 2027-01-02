//! Units started and good units from the source to the converted work order.
mod common;

use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result};
use common::{Fixture, at};
use mrp_core::{
    ActionType, CapacityInput, ExtKey, PlanningSnapshot,
    fixture::{day, normalize},
    plan,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::{
    ExtractOptions, RunOptions, RunType, convert_firm_planned_order, extract, firm_planned_order,
    run,
};

fn qty(text: &str) -> Decimal {
    text.parse()
        .unwrap_or_else(|_| unreachable!("fixture quantity must be a decimal"))
}

fn options() -> ExtractOptions {
    ExtractOptions {
        plan_capacity: Some(true),
        ..ExtractOptions::new(at(0))
    }
}

/// A gear with two blanks, 80 percent yield, one hour of setup and ten units per hour.
async fn gear(pool: &PgPool) -> Result<(Fixture, Uuid, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = f.item("gear").await?;
    let blank = f.item("blank").await?;
    let bom = f.bom("route", gear).await?;
    f.component(bom, 1, blank, 2, 100).await?;
    f.make(gear, bom, 2).await?;
    f.buy(blank, 0).await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(),'day','Day');
         INSERT INTO work_center_shift_calendar
         SELECT w.id,c.id FROM work_center w CROSS JOIN shift_calendar c;
         INSERT INTO shift_calendar_window SELECT uuidv7(),id,d,'06:00','14:00',NULL
         FROM shift_calendar CROSS JOIN generate_series(0,6) d;
         UPDATE bom_operation SET run_rate=10,setup_time=3600;
         UPDATE bom_operation SET operation_yield_pct=80;",
    )
    .execute(pool)
    .await?;
    Ok((f, gear, blank))
}

async fn publish(pool: &PgPool) -> Result<Uuid> {
    let opts = RunOptions {
        run_type: RunType::Authoritative,
        extract: options(),
        snapshot_uri: None,
    };
    Ok(run(pool, &opts).await?.run_id)
}

async fn snapshot(pool: &PgPool) -> Result<PlanningSnapshot> {
    Ok(extract(pool, &options()).await?.snapshot)
}

async fn capacity(pool: &PgPool) -> Result<CapacityInput> {
    snapshot(pool).await?.capacity.context("missing capacity")
}

/// Sell 100 gears and firm the resulting lot.
async fn firm_gears(pool: &PgPool) -> Result<Uuid> {
    let (f, gear, _) = gear(pool).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, gear, 100, 0, 10).await?;
    let first = publish(pool).await?;
    let (id, good, start): (Uuid, Decimal, Decimal) = sqlx::query_as(
        "SELECT id,quantity,start_qty FROM mrp_planned_order WHERE mrp_run_id=$1 AND order_type='work'",
    )
    .bind(first)
    .fetch_one(pool)
    .await?;
    assert_eq!((good, start), (100.into(), 125.into()));
    let booked: i64 = sqlx::query_scalar("SELECT sum(load_s)::bigint FROM mrp_planned_order_load")
        .fetch_one(pool)
        .await?;
    assert_eq!(booked, 3600 + 125 * 360);
    let firm = firm_planned_order(pool, id).await?;
    assert_eq!((firm.quantity, firm.start_qty), (100.into(), 125.into()));
    Ok(firm.id)
}

#[sqlx::test(migrations = "../../migrations")]
async fn firming_and_conversion_keep_both_quantities_and_the_booked_days(
    pool: PgPool,
) -> Result<()> {
    let firm = firm_gears(&pool).await?;
    // The released lot must not follow a later edit of its source.
    sqlx::query("UPDATE bom_operation SET operation_yield_pct=50")
        .execute(&pool)
        .await?;
    let before = capacity(&pool).await?;
    assert!(before.existing_orders.is_empty());
    let days: BTreeMap<_, i64> = before.stored_operations[0].days.clone();
    assert_eq!(days.values().sum::<i64>(), 3600 + 125 * 360);

    let job = convert_firm_planned_order(&pool, firm).await?.order_id;
    let row: (Decimal, Decimal, Decimal, Decimal) = sqlx::query_as(
        "SELECT w.quantity,w.start_qty,o.quantity,l.expected_quantity FROM work_order w
         JOIN work_order_operation o ON o.work_order_id=w.id
         JOIN work_order_operation_line l ON l.work_order_operation_id=o.id WHERE w.id=$1",
    )
    .bind(job)
    .fetch_one(&pool)
    .await?;
    assert_eq!(row, (100.into(), 125.into(), 125.into(), 250.into()));
    let after = capacity(&pool).await?;
    assert_eq!(after.stored_operations, before.stored_operations);
    assert!(after.existing_orders.is_empty());

    let supply = snapshot(&pool).await?.supplies.remove(0);
    assert_eq!(supply.remaining_qty, 100.into());
    assert_eq!(supply.start_qty, Some(125.into()));
    let rerun = publish(&pool).await?;
    let work: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_planned_order WHERE mrp_run_id=$1 AND order_type='work'",
    )
    .bind(rerun)
    .fetch_one(&pool)
    .await?;
    assert_eq!(work, 0);

    // An edit of the units started alone invalidates the bookings.
    sqlx::query("UPDATE work_order SET start_qty=130")
        .execute(&pool)
        .await?;
    let edited = capacity(&pool).await?;
    assert!(edited.stored_operations.is_empty());
    assert_eq!(edited.existing_orders.len(), 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn whole_units_stay_whole_from_the_plan_to_the_work_order(pool: PgPool) -> Result<()> {
    let (f, gear, _) = gear(&pool).await?;
    sqlx::raw_sql(
        "UPDATE unit_of_measure_type SET whole_units=true;
         UPDATE bom_operation SET operation_yield_pct=95;
         UPDATE bom_operation_line SET quantity_per_unit=0.5,component_yield_pct=98.039216;",
    )
    .execute(&pool)
    .await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, gear, 100, 0, 10).await?;
    let first = publish(&pool).await?;
    let orders: Vec<(String, Decimal, Decimal)> = sqlx::query_as(
        "SELECT order_type,start_qty,quantity FROM mrp_planned_order WHERE mrp_run_id=$1
         ORDER BY order_type DESC",
    )
    .bind(first)
    .fetch_all(&pool)
    .await?;
    // 106 starts at 95 percent give 100.7. They need 54.06 blanks.
    let expected = [
        ("work".to_owned(), 106.into(), 100.into()),
        ("purchase".to_owned(), 55.into(), 55.into()),
    ];
    assert_eq!(orders, expected);

    let planned: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id=$1 AND order_type='work'",
    )
    .bind(first)
    .fetch_one(&pool)
    .await?;
    let firm = firm_planned_order(&pool, planned).await?;
    convert_firm_planned_order(&pool, firm.id).await?;
    let open = snapshot(&pool).await?;
    assert_eq!(open.supplies[0].remaining_qty, 100.into());
    assert_eq!(open.supplies[0].start_qty, Some(106.into()));
    let part = open.demands.iter().find(|row| row.enables_supply.is_some());
    assert_eq!(part.context("missing part")?.quantity, 55.into());
    let result = plan(&open)?;
    assert!(result.actions.is_empty(), "{:?}", result.actions);
    assert_eq!(result.planned_orders.len(), 1);

    sqlx::query("UPDATE item_source SET max_order_qty=7.5 WHERE source_type='make'")
        .execute(&pool)
        .await?;
    let error = publish(&pool).await.err().context("a fraction must fail")?;
    assert!(
        error.to_string().contains("max_order_qty is 7.5"),
        "{error}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn hours_without_bookings_use_the_units_started(pool: PgPool) -> Result<()> {
    let firm = firm_gears(&pool).await?;
    sqlx::query("DELETE FROM mrp_firm_planned_order_load")
        .execute(&pool)
        .await?;
    let seconds = |input: CapacityInput| input.existing_orders[0].operations[0].remaining_s;
    assert_eq!(seconds(capacity(&pool).await?), 3600 + 125 * 360);
    convert_firm_planned_order(&pool, firm).await?;
    assert_eq!(seconds(capacity(&pool).await?), 3600 + 125 * 360);
    // An operation without its own quantity uses the header.
    sqlx::query("UPDATE work_order_operation SET quantity=NULL")
        .execute(&pool)
        .await?;
    assert_eq!(seconds(capacity(&pool).await?), 3600 + 125 * 360);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rounded_good_units_give_no_excess_after_conversion(pool: PgPool) -> Result<()> {
    let (f, gear, _) = gear(&pool).await?;
    sqlx::query("UPDATE bom_operation SET operation_yield_pct=95")
        .execute(&pool)
        .await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, gear, 10, 0, 10).await?;
    let first = publish(&pool).await?;
    let id: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id=$1 AND order_type='work'
         AND quantity=10.000001 AND start_qty=10.526316",
    )
    .bind(first)
    .fetch_one(&pool)
    .await?;
    let firm = firm_planned_order(&pool, id).await?.id;
    for convert in [false, true] {
        if convert {
            convert_firm_planned_order(&pool, firm).await?;
        }
        let result = plan(&snapshot(&pool).await?)?;
        assert!(
            !result.actions.iter().any(|m| matches!(
                m.action_type,
                ActionType::ExcessWithinHorizon | ActionType::DecreaseQty | ActionType::Cancel
            )),
            "{:?}",
            result.actions
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn built_units_count_as_processed_units(pool: PgPool) -> Result<()> {
    let (f, gear, _) = gear(&pool).await?;
    let job = f.work_order("job", gear, 80, 40, 0, 3).await?;
    sqlx::raw_sql(
        "UPDATE work_order SET start_qty=100;
         UPDATE work_order_operation SET run_rate=10, quantity=NULL",
    )
    .execute(&pool)
    .await?;
    let seconds = |input: CapacityInput| input.existing_orders[0].operations[0].remaining_s;
    // 40 good units are 50 of 100 processed units.
    assert_eq!(seconds(capacity(&pool).await?), 50 * 360);
    sqlx::raw_sql(
        "INSERT INTO production_execution (number,site_location_id)
         SELECT 'exec',site_location_id FROM work_order;
         INSERT INTO production_execution_operation
           (production_execution_id,line_number,number,work_order_operation_id,work_center_id,completed_quantity)
         SELECT e.id,1,'progress',o.id,o.work_center_id,60
         FROM production_execution e CROSS JOIN work_order_operation o",
    )
    .execute(&pool)
    .await?;
    // A report counts scrap too, so it needs no conversion.
    assert_eq!(seconds(capacity(&pool).await?), 40 * 360);

    // An order for zero units with its own operation quantity keeps its progress.
    sqlx::raw_sql(
        "DELETE FROM production_execution_operation;
         UPDATE work_order SET quantity=0,start_qty=0,built_quantity=3;
         UPDATE work_order_operation SET quantity=10",
    )
    .execute(&pool)
    .await?;
    assert_eq!(seconds(capacity(&pool).await?), 7 * 360);
    assert_eq!(
        job.id,
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM work_order")
            .fetch_one(&pool)
            .await?
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn undated_jobs_estimate_the_units_to_process(pool: PgPool) -> Result<()> {
    let (f, gear, blank) = gear(&pool).await?;
    let job = f.work_order("job", gear, 80, 40, 0, 3).await?;
    f.work_order_input(job, 1, blank, 5, 0, 100).await?;
    // One unit takes one hour, and a day has eight hours.
    sqlx::raw_sql(
        "UPDATE work_order SET planned_start_at=NULL,planned_end_at=NULL;
         UPDATE work_order_operation SET run_rate=1, quantity=NULL",
    )
    .execute(&pool)
    .await?;
    for (quantity, start, built, days) in [
        ("80", "80", "40", 5),
        ("80", "100", "40", 7), // 50 hours
        ("80", "100", "79", 1), // 1.25 hours
        ("80", "100", "90", 0), // overbuilt with an open input
        ("0", "0", "0", 0),
        ("0", "10", "2", 0),
    ] {
        sqlx::query("UPDATE work_order SET quantity=$1,start_qty=$2,built_quantity=$3")
            .bind(qty(quantity))
            .bind(qty(start))
            .bind(qty(built))
            .execute(&pool)
            .await?;
        let data = extract(&pool, &ExtractOptions::new(at(0))).await?;
        let supply = &data.snapshot.supplies[0];
        assert_eq!(
            supply.remaining_run_days,
            Some(days),
            "{quantity} of {start} with {built} built"
        );
    }
    // Reported operations do not shorten this estimate, as before planned yields.
    sqlx::raw_sql(
        "UPDATE work_order SET quantity=100,start_qty=100,built_quantity=0;
         INSERT INTO production_execution (number,site_location_id)
         SELECT 'exec',site_location_id FROM work_order;
         INSERT INTO production_execution_operation
           (production_execution_id,line_number,number,work_order_operation_id,work_center_id,completed_quantity)
         SELECT e.id,1,'progress',o.id,o.work_center_id,60
         FROM production_execution e CROSS JOIN work_order_operation o",
    )
    .execute(&pool)
    .await?;
    let data = extract(&pool, &ExtractOptions::new(at(0))).await?;
    assert_eq!(data.snapshot.supplies[0].remaining_run_days, Some(13));
    assert_eq!(data.snapshot.supplies[0].start_qty, None);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stored_results_equal_the_plan(pool: PgPool) -> Result<()> {
    let (f, gear, _) = gear(&pool).await?;
    sqlx::raw_sql(
        "UPDATE bom_operation SET operation_yield_pct=95; UPDATE item_source SET max_order_qty=33.333333 WHERE source_type='make'",
    )
    .execute(&pool)
    .await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, gear, 100, 0, 10).await?;
    let data = snapshot(&pool).await?;
    let source = data
        .sources
        .iter()
        .find(|s| s.item_yield() == 95.into())
        .context("source")?;
    assert_eq!(source.item_id, ExtKey(gear.to_string()));
    let expected = plan(&data)?;
    let stored = wamn_mrp::persist::load_run(&pool, publish(&pool).await?).await?;
    assert_eq!(normalize(&stored), normalize(&expected));
    assert_eq!(
        stored
            .planned_orders
            .iter()
            .filter(|o| o.start_qty > o.quantity)
            .count(),
        4
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_warning_for_later_demand_uses_the_units_started(pool: PgPool) -> Result<()> {
    let (f, gear, _) = gear(&pool).await?;
    let sale = f.sales_order("sale").await?;
    let mut opts = ExtractOptions::new(at(0));
    opts.display_horizon_days = 3;
    let horizon = extract(&pool, &opts).await?.snapshot.calc_horizon_date;
    // The need is ten days after the display horizon or later.
    let need = i32::try_from((horizon - day(0)).num_days())?.max(12) + 1;
    // The good units alone fill all days but one, so their release is on day 4.
    let hours = Decimal::from((need - 4) * 8);
    let good = (hours - Decimal::ONE) * Decimal::TEN;
    f.sales_line(sale, 1, gear, good, 0, need).await?;
    for (yield_pct, expected) in [(100, false), (80, true)] {
        sqlx::query("UPDATE bom_operation SET operation_yield_pct=$1")
            .bind(Decimal::from(yield_pct))
            .execute(&pool)
            .await?;
        let warnings = extract(&pool, &opts).await?.warnings;
        let found = warnings.iter().any(|w| w.contains("estimated release"));
        assert_eq!(found, expected, "{warnings:?}");
    }
    Ok(())
}

async fn rejects(pool: &PgPool, sql: &str, constraint: &str) {
    let result = sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(pool).await;
    let Err(error) = result else {
        unreachable!("the check must reject {sql}");
    };
    let found = error.as_database_error().and_then(|e| e.constraint());
    assert_eq!(found, Some(constraint), "{sql}: {error}");
}

#[sqlx::test(migrations = "../../migrations")]
async fn checks_limit_the_yield_and_the_units_started(pool: PgPool) -> Result<()> {
    let (f, gear, _) = gear(&pool).await?;
    f.work_order("job", gear, 10, 0, 0, 1).await?;
    for value in ["0", "-1", "100.01", "'NaN'", "95.1234567", "95.0000000"] {
        let sql = format!("UPDATE bom_operation SET operation_yield_pct={value}");
        rejects(&pool, &sql, "bom_operation_operation_yield_pct_check").await;
    }
    rejects(
        &pool,
        "UPDATE bom_operation_line SET component_yield_pct=0",
        "bom_operation_line_component_yield_pct_check",
    )
    .await;
    for value in ["9.999999", "'NaN'"] {
        let sql = format!("UPDATE work_order SET start_qty={value}");
        rejects(&pool, &sql, "work_order_start_qty_check").await;
    }
    Ok(())
}

// Run on a database with a finished run. An empty one would not meet the guard.
#[sqlx::test(migrations = false)]
async fn migration_fills_old_orders_and_keeps_the_guard(pool: PgPool) -> Result<()> {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../migrations");
    let mut files: Vec<_> = std::fs::read_dir(folder)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<_, _>>()?;
    files.sort();
    let split = files
        .iter()
        .position(|p| p.ends_with("0011_planned_yield.sql"))
        .context("migration 0011")?;
    for path in &files[..split] {
        let sql = std::fs::read_to_string(path)?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await?;
    }
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    sqlx::raw_sql(
        "INSERT INTO mrp_run (id,admission_seq,base_firming_seq,status,engine_version,snapshot_at,calc_horizon_date,simulation)
         VALUES (uuidv7(),0,0,'running','test','2026-01-05','2026-02-05',true)",
    )
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        "INSERT INTO mrp_planned_order (id,mrp_run_id,item_id,site_location_id,demand_pool_id,item_source_id,
             order_type,vendor_id,quantity,required_release_date,release_date,receipt_date,available_date,trigger_type)
         SELECT uuidv7(),r.id,s.item_id,s.site_location_id,default_demand_pool_id(),s.id,'purchase',s.vendor_id,
                7.25,'2026-01-05','2026-01-05','2026-01-06','2026-01-06','mrp_shortage'
         FROM item_source s CROSS JOIN mrp_run r;
         INSERT INTO mrp_firm_planned_order (id,origin_run_id,origin_planned_order_id,item_id,site_location_id,
             demand_pool_id,item_source_id,order_type,vendor_id,quantity,release_date,receipt_date,available_date)
         SELECT uuidv7(),mrp_run_id,id,item_id,site_location_id,demand_pool_id,item_source_id,order_type,vendor_id,
                quantity,release_date,receipt_date,available_date FROM mrp_planned_order;
         INSERT INTO work_order (number,subsidiary_id,type_id,status_id,site_location_id,item_id,quantity,uom_id)
         SELECT 'WO',l.subsidiary_id,t.id,s.id,l.id,i.id,3.5,i.stock_uom_id
         FROM item i CROSS JOIN work_order_type t CROSS JOIN work_order_status s
         JOIN location l ON l.id=(SELECT site_location_id FROM item_source)
         WHERE t.code='standard' AND s.code='open';
         UPDATE mrp_run SET status='completed',completed_at=now();",
    )
    .execute(&pool)
    .await?;
    const CHANGE: &str = "UPDATE mrp_planned_order SET past_due=true";
    let guarded = sqlx::query(CHANGE)
        .execute(&pool)
        .await
        .unwrap_err()
        .to_string();

    let sql = std::fs::read_to_string(&files[split])?;
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let filled: Vec<Decimal> = sqlx::query_scalar(
        "SELECT start_qty FROM mrp_planned_order UNION ALL
         SELECT start_qty FROM mrp_firm_planned_order UNION ALL SELECT start_qty FROM work_order",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(filled, ["7.25", "7.25", "3.5"].map(qty));
    let yields: Vec<Decimal> = sqlx::query_scalar("SELECT yield_pct FROM item_source")
        .fetch_all(&pool)
        .await?;
    assert_eq!(yields, [Decimal::ONE_HUNDRED]);
    let after = sqlx::query(CHANGE)
        .execute(&pool)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(after, guarded);
    Ok(())
}

async fn two_steps(pool: &PgPool, whole: bool) -> Result<()> {
    let (f, item, plate) = gear(pool).await?;
    let cover = f.item("cover").await?;
    f.buy(cover, 0).await?;
    sqlx::raw_sql("UPDATE bom_operation SET operation_yield_pct=95,setup_time=0;
        UPDATE bom_operation_line SET quantity_per_unit=1;
        INSERT INTO bom_operation(bom_revision_id,line_number,number,work_center_id,type_id,status_id,run_rate,operation_yield_pct)
        SELECT bom_revision_id,20,'bench',work_center_id,type_id,status_id,10,90 FROM bom_operation;
        INSERT INTO bom_operation_line(bom_operation_id,line_number,number,item_id,quantity_per_unit,uom_id,type_id,status_id,requirement_id,variable_consumption)
        SELECT o.id,1,'cover',i.id,1,l.uom_id,l.type_id,l.status_id,l.requirement_id,true
        FROM bom_operation o CROSS JOIN bom_operation_line l CROSS JOIN item i WHERE o.line_number=20 AND i.number='test-cover'").execute(pool).await?;
    if whole {
        sqlx::query("UPDATE unit_of_measure_type SET whole_units=true")
            .execute(pool)
            .await?;
    }
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, item, if whole { 10 } else { 171 }, 0, 12)
        .await?;
    if !whole {
        let result = plan(&snapshot(pool).await?)?;
        let order = result
            .planned_orders
            .iter()
            .find(|o| o.order_type == mrp_core::OrderType::Work)
            .context("gear")?;
        assert_eq!((order.start_qty, order.quantity), (200.into(), 171.into()));
        let mut hours = BTreeMap::new();
        for load in result.planned_order_loads {
            *hours.entry(load.bom_operation_id).or_insert(0) += load.load_s;
        }
        let mut seconds: Vec<_> = hours.into_values().collect();
        seconds.sort();
        assert_eq!(seconds, [68400, 72000]);
        assert!(
            result
                .requirements
                .iter()
                .any(|r| r.node.item_id.0 == cover.to_string() && r.required_qty == 190.into())
        );
    }
    sqlx::query("UPDATE bom_operation_line SET component_yield_pct=95 WHERE variable_consumption")
        .execute(pool)
        .await?;
    let run = publish(pool).await?;
    let (id,started,good):(Uuid,Decimal,Decimal)=sqlx::query_as("SELECT id,start_qty,quantity FROM mrp_planned_order WHERE mrp_run_id=$1 AND order_type='work'").bind(run).fetch_one(pool).await?;
    let expected = if whole { 12 } else { 200 };
    assert_eq!(
        (started, good),
        (expected.into(), if whole { 10.into() } else { 171.into() })
    );
    sqlx::raw_sql("UPDATE bom_operation SET operation_yield_pct=100; UPDATE bom_operation_line SET component_yield_pct=100,variable_consumption=false").execute(pool).await?;
    let firm = firm_planned_order(pool, id).await?;
    convert_firm_planned_order(pool, firm.id).await?;
    if !whole {
        let mut booked: Vec<i64> = capacity(pool)
            .await?
            .stored_operations
            .iter()
            .map(|s| s.days.values().sum())
            .collect();
        booked.sort();
        assert_eq!(booked, [68400, 72000]);
    }
    let copy:(Decimal,Decimal,bool)=sqlx::query_as("SELECT o.operation_yield_pct,l.component_yield_pct,l.variable_consumption FROM work_order_operation o JOIN work_order_operation_line l ON l.work_order_operation_id=o.id WHERE o.line_number=20").fetch_one(pool).await?;
    assert_eq!(copy, (90.into(), 95.into(), true));
    let open = snapshot(pool).await?;
    for part in [plate, cover] {
        assert!(
            open.demands
                .iter()
                .any(|d| d.node.item_id.0 == part.to_string() && d.quantity == expected.into())
        );
    }
    if !whole {
        sqlx::raw_sql("UPDATE work_order_operation SET status_id=(SELECT id FROM work_order_operation_status WHERE code='closed'),scrapped_quantity=8 WHERE line_number=10;
            UPDATE work_order SET scrapped_quantity=8").execute(pool).await?;
        let open = snapshot(pool).await?;
        assert!(
            open.demands
                .iter()
                .any(|d| d.node.item_id.0 == cover.to_string() && d.quantity == qty("202.105263"))
        );
        sqlx::raw_sql(
            "UPDATE work_order_operation SET scrapped_quantity=20 WHERE line_number=10;
            UPDATE work_order SET scrapped_quantity=20",
        )
        .execute(pool)
        .await?;
        let open = snapshot(pool).await?;
        assert_eq!(open.supplies[0].remaining_qty, Decimal::from(162));
        sqlx::raw_sql(
            "UPDATE work_order SET planned_start_at=NULL,planned_end_at=NULL;
            UPDATE work_order_operation SET run_rate=1 WHERE line_number=20",
        )
        .execute(pool)
        .await?;
        let open = snapshot(pool).await?;
        assert_eq!(open.supplies[0].remaining_run_days, Some(23));
        sqlx::query("UPDATE work_order SET built_quantity=81")
            .execute(pool)
            .await?;
        let work = capacity(pool).await?;
        assert_eq!(work.existing_orders[0].operations[0].remaining_s, 90 * 3600);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn m2_m3_m4_and_job_copies(pool: PgPool) -> Result<()> {
    two_steps(&pool, false).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn m5_whole_parts(pool: PgPool) -> Result<()> {
    two_steps(&pool, true).await
}

#[sqlx::test(migrations = false)]
async fn migration_refuses_old_losses_firmed_orders_and_runs(pool: PgPool) -> Result<()> {
    sqlx::raw_sql(
        "CREATE TABLE bom_operation_line(scrap_allowance_rate numeric);
        CREATE TABLE work_order_operation_line(scrap_allowance_rate numeric);
        CREATE TABLE item_source(yield_pct numeric);
        CREATE TABLE mrp_firm_planned_order(status text);
        CREATE TABLE sim_run(id int)",
    )
    .execute(&pool)
    .await?;
    for (sql, reason) in [
        (
            "INSERT INTO bom_operation_line VALUES (0.01)",
            "nonzero scrap",
        ),
        (
            "INSERT INTO work_order_operation_line VALUES (0.01)",
            "nonzero scrap",
        ),
        ("INSERT INTO item_source VALUES (90)", "source yield"),
        (
            "INSERT INTO mrp_firm_planned_order VALUES ('firmed')",
            "firmed orders lack saved operations",
        ),
        ("INSERT INTO sim_run VALUES (1)", "simulation runs"),
    ] {
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await?;
        let error = sqlx::raw_sql(include_str!(
            "../../../migrations/0047_operation_yields.sql"
        ))
        .execute(&mut *tx)
        .await
        .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        tx.rollback().await?;
    }
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO mrp_firm_planned_order VALUES ('converted'), ('cancelled')")
        .execute(&mut *tx)
        .await?;
    let (checks, _) = include_str!("../../../migrations/0047_operation_yields.sql")
        .split_once("ALTER TABLE item_source")
        .context("missing migration checks")?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(checks))
        .execute(&mut *tx)
        .await?;
    tx.rollback().await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn box_rounds_in_base_units(pool: PgPool) -> Result<()> {
    let (f, item, _) = gear(&pool).await?;
    f.work_order("box", item, 1, 0, 0, 3).await?;
    sqlx::query("UPDATE unit_of_measure SET conversion_rate=10 WHERE id=$1")
        .bind(f.case)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE work_order SET uom_id=$1")
        .bind(f.case)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE work_order_operation SET operation_yield_pct=33.333333")
        .execute(&pool)
        .await?;
    assert_eq!(
        snapshot(&pool).await?.supplies[0].remaining_qty,
        qty("3.333334")
    );
    Ok(())
}

async fn converted_part(pool: &PgPool, tiny: bool) -> Result<()> {
    let (f, item, part) = gear(pool).await?;
    sqlx::raw_sql(
        "UPDATE bom_operation SET operation_yield_pct=100;
 UPDATE bom_operation_line SET quantity_per_unit=1,component_yield_pct=80",
    )
    .execute(pool)
    .await?;
    if tiny {
        sqlx::query("UPDATE bom_operation_line SET quantity_per_unit=0.000001")
            .execute(pool)
            .await?;
    } else {
        sqlx::query("UPDATE item SET stock_uom_id=$1 WHERE id=$2")
            .bind(f.case)
            .bind(item)
            .execute(pool)
            .await?;
        sqlx::query("UPDATE unit_of_measure SET conversion_rate=3 WHERE id=$1")
            .bind(f.case)
            .execute(pool)
            .await?;
        sqlx::query("UPDATE unit_of_measure_type SET whole_units=true")
            .execute(pool)
            .await?;
    }
    let sale = f.sales_order("sale").await?;
    f.sales_line(
        sale,
        1,
        item,
        if tiny { qty("0.4") } else { Decimal::ONE },
        0,
        10,
    )
    .await?;
    publish(pool).await?;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE order_type='work'")
        .fetch_one(pool)
        .await?;
    let firm = firm_planned_order(pool, id).await?;
    convert_firm_planned_order(pool, firm.id).await?;
    let s = snapshot(pool).await?;
    let need = s
        .demands
        .iter()
        .find(|d| d.node.item_id.0 == part.to_string())
        .context("positive need lost")?;
    assert_eq!(
        need.quantity,
        if tiny { qty("0.000001") } else { Decimal::ONE }
    );
    Ok(())
}
#[sqlx::test(migrations = "../../migrations")]
async fn exact_third(pool: PgPool) -> Result<()> {
    converted_part(&pool, false).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn exact_micro(pool: PgPool) -> Result<()> {
    converted_part(&pool, true).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn changed_route_refuses_conversion(pool: PgPool) -> Result<()> {
    let id = firm_gears(&pool).await?;
    sqlx::query("INSERT INTO bom_operation(bom_revision_id,line_number,number,work_center_id,type_id,status_id,run_rate)
 SELECT bom_revision_id,1,'extra',work_center_id,type_id,status_id,10 FROM bom_operation").execute(&pool).await?;
    let err = convert_firm_planned_order(&pool, id).await.unwrap_err();
    assert!(err.to_string().contains("route"), "{err}");
    Ok(())
}

#[test]
fn lock_before_inspection() {
    let sql = include_str!("../../../migrations/0047_operation_yields.sql");
    let before = sql.split("IF EXISTS").next().unwrap_or_default();
    assert!(before.contains("LOCK TABLE"));
    for table in [
        "item_source",
        "bom_operation_line",
        "work_order_operation_line",
        "mrp_firm_planned_order",
        "sim_run",
    ] {
        assert!(before.contains(table));
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn phantom_belongs_to_bench(pool: PgPool) -> Result<()> {
    let (f, item, leaf) = gear(&pool).await?;
    let kit = f.item("kit").await?;
    let bom = f.bom("kit", kit).await?;
    f.make(kit, bom, 1).await?;
    f.policy(
        kit,
        common::planning::Policy {
            phantom: true,
            ..Default::default()
        },
    )
    .await?;
    f.component(bom, 1, leaf, 1, 100).await?;
    sqlx::query("UPDATE bom_operation SET run_rate=10,operation_yield_pct=95 WHERE id<>$1")
        .bind(bom.operation)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO bom_operation(bom_revision_id,line_number,number,work_center_id,type_id,status_id,run_rate,operation_yield_pct)
 SELECT bom_revision_id,20,'bench',work_center_id,type_id,status_id,10,90 FROM bom_operation WHERE id<>$1").bind(bom.operation).execute(&pool).await?;
    sqlx::query("UPDATE bom_operation_line SET item_id=$1,quantity_per_unit=1,bom_operation_id=(SELECT id FROM bom_operation WHERE number='bench') WHERE bom_operation_id<>$2").bind(kit).bind(bom.operation).execute(&pool).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, item, 171, 0, 10).await?;
    publish(&pool).await?;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE order_type='work'")
        .fetch_one(&pool)
        .await?;
    let firm = firm_planned_order(&pool, id).await?;
    convert_firm_planned_order(&pool, firm.id).await?;
    sqlx::raw_sql("UPDATE work_order_operation SET scrapped_quantity=20,status_id=(SELECT id FROM work_order_operation_status WHERE code='closed') WHERE line_number=10; UPDATE work_order SET scrapped_quantity=20").execute(&pool).await?;
    let open = snapshot(&pool).await?;
    assert!(
        open.demands
            .iter()
            .any(|d| d.node.item_id.0 == leaf.to_string() && d.quantity == 180.into())
    );
    Ok(())
}

async fn ordinary_parts(pool: &PgPool, third: bool) -> Result<()> {
    let (f, item, part) = gear(pool).await?;
    sqlx::raw_sql("UPDATE bom_operation SET operation_yield_pct=100;UPDATE bom_operation_line SET quantity_per_unit=1;
 INSERT INTO bom_operation(bom_revision_id,line_number,number,work_center_id,type_id,status_id,run_rate)
 SELECT bom_revision_id,5,'first',work_center_id,type_id,status_id,10 FROM bom_operation").execute(pool).await?;
    if third {
        sqlx::query("UPDATE item SET stock_uom_id=$1 WHERE id=$2")
            .bind(f.case)
            .bind(item)
            .execute(pool)
            .await?;
        sqlx::query("UPDATE unit_of_measure SET conversion_rate=3 WHERE id=$1")
            .bind(f.case)
            .execute(pool)
            .await?;
        sqlx::query("UPDATE unit_of_measure_type SET whole_units=true")
            .execute(pool)
            .await?;
    }
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, item, if third { 4 } else { 10 }, 0, 10)
        .await?;
    publish(pool).await?;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE order_type='work'")
        .fetch_one(pool)
        .await?;
    let firm = firm_planned_order(pool, id).await?;
    convert_firm_planned_order(pool, firm.id).await?;
    sqlx::raw_sql(if third{"UPDATE work_order_operation SET scrapped_quantity=1 WHERE line_number=5;UPDATE work_order SET scrapped_quantity=1,quantity=3"}else{"UPDATE work_order_operation_line SET expected_quantity=15,consumed_quantity=10"}).execute(pool).await?;
    let open = snapshot(pool).await?;
    let need = open
        .demands
        .iter()
        .find(|d| d.node.item_id.0 == part.to_string())
        .context("missing part")?;
    assert_eq!(need.quantity, Decimal::from(if third { 1 } else { 5 }));
    Ok(())
}
#[sqlx::test(migrations = "../../migrations")]
async fn ordinary_third(pool: PgPool) -> Result<()> {
    ordinary_parts(&pool, true).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn ordinary_manual_total(pool: PgPool) -> Result<()> {
    ordinary_parts(&pool, false).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn changed_part(pool: PgPool) -> Result<()> {
    let (f, item, part) = gear(&pool).await?;
    let other = f.item("replacement").await?;
    f.buy(other, 0).await?;
    sqlx::raw_sql("UPDATE bom_operation SET operation_yield_pct=100;UPDATE bom_operation_line SET quantity_per_unit=1,component_yield_pct=80").execute(&pool).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, item, 100, 0, 10).await?;
    publish(&pool).await?;
    let id = sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE order_type='work'")
        .fetch_one(&pool)
        .await?;
    let firm = firm_planned_order(&pool, id).await?;
    sqlx::query("UPDATE bom_operation_line SET item_id=$1")
        .bind(other)
        .execute(&pool)
        .await?;
    convert_firm_planned_order(&pool, firm.id).await?;
    assert_eq!(
        snapshot(&pool)
            .await?
            .demands
            .iter()
            .find(|d| d.node.item_id.0 == part.to_string())
            .context("part")?
            .quantity,
        Decimal::from(125)
    );
    Ok(())
}
