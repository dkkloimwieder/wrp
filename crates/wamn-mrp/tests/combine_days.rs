//! The setting that combines the needs of made items (section 5, rows 253 through 257).

mod common;

use anyhow::{Context, Result};
use chrono::NaiveDate;
use common::planning::Policy;
use common::{Fixture, at, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::{ItemPlanningPolicy, LotSizingRule, PlanningResult, PlanningSnapshot, plan};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::extract::catalog_faults;
use wamn_mrp::persist::load_run;
use wamn_mrp::{
    CombineDays, ExtractOptions, RunOptions, RunOutcome, RunType, extract, run, snapshot_file,
};

fn options(combine_days: Option<CombineDays>) -> RunOptions {
    RunOptions {
        run_type: RunType::Simulation,
        extract: ExtractOptions {
            combine_days,
            ..ExtractOptions::new(snapshot_at())
        },
        snapshot_uri: None,
    }
}

async fn planned(
    pool: &PgPool,
    combine_days: Option<CombineDays>,
) -> Result<(RunOutcome, PlanningResult)> {
    let outcome = run(pool, &options(combine_days)).await?;
    let result = load_run(pool, outcome.run_id).await?;
    Ok((outcome, result))
}

async fn snapshot(pool: &PgPool, combine_days: Option<CombineDays>) -> Result<PlanningSnapshot> {
    Ok(extract(pool, &options(combine_days).extract)
        .await?
        .snapshot)
}

/// Returns the available date and quantity of each lot in a stable order.
fn lots(result: &PlanningResult, item: Uuid) -> Vec<(NaiveDate, Decimal)> {
    let mut lots: Vec<_> = result
        .planned_orders
        .iter()
        .filter(|order| order.node.item_id.0 == item.to_string())
        .map(|order| (order.available_date, order.quantity))
        .collect();
    lots.sort_unstable();
    lots
}

fn two_lots() -> Vec<(NaiveDate, Decimal)> {
    vec![(day(1), 2.into()), (day(5), 3.into())]
}

fn one_lot() -> Vec<(NaiveDate, Decimal)> {
    vec![(day(1), 5.into())]
}

/// Sells 2 units on day 1 and 3 units on day 5.
async fn sell(f: &Fixture, item: Uuid) -> Result<()> {
    let order = f.sales_order(&format!("sale-{item}")).await?;
    f.sales_line(order, 1, item, 2, 0, 1).await?;
    f.sales_line(order, 2, item, 3, 0, 5).await?;
    Ok(())
}

async fn made(f: &Fixture, label: &str) -> Result<Uuid> {
    let item = f.item(label).await?;
    let bom = f.bom(label, item).await?;
    f.make(item, bom, 1).await?;
    Ok(item)
}

async fn weekly(pool: &PgPool, item: Uuid) -> Result<()> {
    sqlx::query(
        "UPDATE item_planning_policy SET lot_sizing_rule = 'poq', period_order_days = 7
         WHERE item_id = $1",
    )
    .bind(item)
    .execute(pool)
    .await?;
    Ok(())
}

async fn set(pool: &PgPool, days: Option<i32>) -> Result<()> {
    sqlx::query("UPDATE system_setting SET combine_days = $1")
        .bind(days)
        .execute(pool)
        .await?;
    Ok(())
}

async fn stored(pool: &PgPool, run: Uuid) -> Result<Option<i32>> {
    Ok(
        sqlx::query_scalar("SELECT combine_days FROM mrp_run WHERE id = $1")
            .bind(run)
            .fetch_one(pool)
            .await?,
    )
}

fn policy(snapshot: &PlanningSnapshot, item: Uuid) -> Result<&ItemPlanningPolicy> {
    snapshot
        .policies
        .iter()
        .find(|p| p.item_id.0 == item.to_string())
        .context("Missing policy")
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_253_days_split_or_combine_the_needs_of_a_made_item(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = made(&f, "gear").await?;
    sell(&f, gear).await?;
    for (days, expected) in [(1, two_lots()), (7, one_lot())] {
        let (outcome, result) = planned(&pool, Some(CombineDays::Days(days))).await?;
        assert_eq!(lots(&result, gear), expected, "{days} days");
        assert_eq!(outcome.combine_days, Some(days));
        assert_eq!(
            stored(&pool, outcome.run_id).await?,
            Some(i32::try_from(days)?)
        );
    }
    let kept: i32 =
        sqlx::query_scalar("SELECT combine_days FROM item_planning_policy WHERE item_id = $1")
            .bind(gear)
            .fetch_one(&pool)
            .await?;
    assert_eq!(kept, 1);

    // The largest order quantity still splits the combined lot.
    sqlx::query("UPDATE item_source SET max_order_qty = 2")
        .execute(&pool)
        .await?;
    let (_, result) = planned(&pool, Some(CombineDays::Days(7))).await?;
    let quantities: Vec<_> = lots(&result, gear).into_iter().map(|lot| lot.1).collect();
    assert_eq!(quantities, [2, 1, 2].map(Decimal::from));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_254_days_replace_the_order_period_of_a_made_item(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = made(&f, "gear").await?;
    weekly(&pool, gear).await?;
    sell(&f, gear).await?;
    let (_, result) = planned(&pool, None).await?;
    assert_eq!(lots(&result, gear), one_lot());
    let (_, result) = planned(&pool, Some(CombineDays::Days(1))).await?;
    assert_eq!(lots(&result, gear), two_lots());

    let used = snapshot(&pool, Some(CombineDays::Days(1))).await?;
    let used = policy(&used, gear)?;
    assert_eq!(used.lot_sizing_rule, LotSizingRule::L4l);
    assert_eq!((used.combine_days, used.period_order_days), (1, None));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_255_items_with_another_source_keep_their_orders(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let bought = f.item("bought").await?;
    f.buy(bought, 1).await?;
    let both = made(&f, "both").await?;
    f.buy(both, 1).await?;
    let moved = f.item("moved").await?;
    let origin = f.site("origin", f.site.subsidiary, 127).await?;
    f.transfer(moved, origin.id, 1).await?;
    let mut remote = f.clone();
    remote.site = origin;
    remote.policy(moved, Policy::default()).await?;
    remote.buy(moved, 0).await?;
    for item in [bought, both, moved] {
        weekly(&pool, item).await?;
        sell(&f, item).await?;
    }
    let (_, before) = planned(&pool, None).await?;
    let (_, after) = planned(&pool, Some(CombineDays::Days(1))).await?;
    for item in [bought, both] {
        assert_eq!(lots(&before, item), one_lot());
        assert_eq!(lots(&after, item), one_lot());
    }
    assert_eq!(lots(&after, moved), lots(&before, moved));
    assert_eq!(
        snapshot(&pool, Some(CombineDays::Days(1))).await?,
        snapshot(&pool, None).await?
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_256_a_run_can_return_to_the_item_settings(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = made(&f, "gear").await?;
    sell(&f, gear).await?;
    let own = snapshot(&pool, None).await?;

    set(&pool, Some(7)).await?;
    let (outcome, result) = planned(&pool, None).await?;
    assert_eq!(lots(&result, gear), one_lot());
    assert_eq!(outcome.combine_days, Some(7));
    assert_eq!(stored(&pool, outcome.run_id).await?, Some(7));

    let (outcome, result) = planned(&pool, Some(CombineDays::Item)).await?;
    assert_eq!(lots(&result, gear), two_lots());
    assert_eq!(outcome.combine_days, None);
    assert_eq!(stored(&pool, outcome.run_id).await?, None);
    let item = snapshot(&pool, Some(CombineDays::Item)).await?;
    assert_eq!(item, own);
    assert_eq!(plan(&item)?, plan(&own)?);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_257_an_empty_setting_keeps_the_stored_policies(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = made(&f, "gear").await?;
    let plate = made(&f, "plate").await?;
    weekly(&pool, plate).await?;
    for item in [gear, plate] {
        sell(&f, item).await?;
    }
    let extracted = extract(&pool, &options(None).extract).await?;
    assert_eq!(extracted.combine_days, None);
    let own = policy(&extracted.snapshot, gear)?;
    assert_eq!(own.lot_sizing_rule, LotSizingRule::L4l);
    assert_eq!((own.combine_days, own.period_order_days), (1, None));
    let own = policy(&extracted.snapshot, plate)?;
    assert_eq!(own.lot_sizing_rule, LotSizingRule::Poq);
    assert_eq!((own.combine_days, own.period_order_days), (1, Some(7)));

    // A snapshot file only names the setting if the run used one.
    let mut bytes = Vec::new();
    snapshot_file::write(&mut bytes, &extracted)?;
    let document: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert!(document.get("combine_days").is_none());
    let used = extract(&pool, &options(Some(CombineDays::Days(1))).extract).await?;
    let mut bytes = Vec::new();
    snapshot_file::write(&mut bytes, &used)?;
    assert_eq!(snapshot_file::read(bytes.as_slice())?, used);

    let (outcome, result) = planned(&pool, None).await?;
    assert_eq!(lots(&result, gear), two_lots());
    assert_eq!(lots(&result, plate), one_lot());
    assert_eq!(stored(&pool, outcome.run_id).await?, None);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_active_sources_decide_whether_an_item_is_made(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = made(&f, "gear").await?;
    weekly(&pool, gear).await?;
    sell(&f, gear).await?;
    let buy = f.buy(gear, 1).await?;
    let update = "UPDATE item_source SET effective_at = $2, expiration_at = $3 WHERE id = $1";
    // The dates of the active purchase source do not matter.
    for (from, to) in [(None, Some(at(-5))), (Some(at(900)), None)] {
        sqlx::query(update)
            .bind(buy)
            .bind(from)
            .bind(to)
            .execute(&pool)
            .await?;
        let (_, result) = planned(&pool, Some(CombineDays::Days(1))).await?;
        assert_eq!(lots(&result, gear), one_lot());
    }

    // Extraction still loads this inactive source for its firm planned order.
    sqlx::query(update)
        .bind(buy)
        .bind(None::<chrono::DateTime<chrono::Utc>>)
        .bind(None::<chrono::DateTime<chrono::Utc>>)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_source SET priority = 5 WHERE source_type = 'make'")
        .execute(&pool)
        .await?;
    let other = f.sales_order("other").await?;
    f.sales_line(other, 1, gear, 4, 0, 300).await?;
    let mut authoritative = options(None);
    authoritative.run_type = RunType::Authoritative;
    authoritative.extract.display_horizon_days = 365;
    let outcome = run(&pool, &authoritative).await?;
    let order: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order
         WHERE mrp_run_id = $1 AND order_type = 'purchase' AND available_date = $2",
    )
    .bind(outcome.run_id)
    .bind(day(300))
    .fetch_one(&pool)
    .await?;
    wamn_mrp::firm_planned_order(&pool, order).await?;
    sqlx::query("UPDATE item_source SET active = false WHERE id = $1")
        .bind(buy)
        .execute(&pool)
        .await?;
    let used = snapshot(&pool, Some(CombineDays::Days(1))).await?;
    assert_eq!(used.sources.len(), 2);
    assert_eq!(policy(&used, gear)?.lot_sizing_rule, LotSizingRule::L4l);
    let (_, result) = planned(&pool, Some(CombineDays::Days(1))).await?;
    // Empty tolerance counts the four firm units from day one.
    assert_eq!(lots(&result, gear), vec![(day(5), 1.into())]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn excluded_items_keep_their_own_policy(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let phantom = made(&f, "phantom").await?;
    let waiting = made(&f, "waiting").await?;
    let flags = |phantom| Policy {
        phantom,
        requires_engineering_def: !phantom,
        ..Policy::default()
    };
    f.policy(phantom, flags(true)).await?;
    f.policy(waiting, flags(false)).await?;
    for label in ["fixed", "manual", "reorder"] {
        let item = made(&f, label).await?;
        let change = match label {
            "fixed" => "lot_sizing_rule = 'foq', fixed_order_qty = 4",
            "manual" => "planning_method = 'none'",
            _ => {
                "planning_method = 'rop', lot_sizing_rule = 'foq', fixed_order_qty = 4,
                 reorder_point_qty = 1"
            }
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE item_planning_policy SET {change} WHERE item_id = $1"
        )))
        .bind(item)
        .execute(&pool)
        .await?;
    }
    f.item("without a source").await?;
    let own = snapshot(&pool, None).await?;
    assert_eq!(own.policies.len(), 6);
    let used = snapshot(&pool, Some(CombineDays::Days(30))).await?;
    assert_eq!(used, own);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn zero_days_still_net_each_day(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = made(&f, "gear").await?;
    let order = f.sales_order("sale").await?;
    f.sales_line(order, 1, gear, 2, 0, 3).await?;
    f.sales_line(order, 2, gear, 3, 0, 3).await?;
    for (days, count) in [(0, 1), (1, 1)] {
        let (_, result) = planned(&pool, Some(CombineDays::Days(days))).await?;
        assert_eq!(lots(&result, gear).len(), count, "{days} days");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn days_set_the_calculation_horizon(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = made(&f, "gear").await?;
    sqlx::query("UPDATE item_source SET lead_time_days = 0")
        .execute(&pool)
        .await?;
    let order = f.sales_order("sale").await?;
    f.sales_line(order, 1, gear, 1, 0, 7).await?;
    f.sales_line(order, 2, gear, 2, 0, 9).await?;
    let mut extraction = options(Some(CombineDays::Days(3))).extract;
    extraction.display_horizon_days = 7;
    let combined = extract(&pool, &extraction).await?.snapshot;
    assert_eq!(combined.calc_horizon_date, day(9));
    let result = plan(&combined)?;
    assert_eq!(result.planned_orders.len(), 2);
    assert_eq!(result.planned_orders[0].quantity, 1.into());
    assert_eq!(result.planned_orders[1].quantity, 2.into());

    // The order period of the item no longer adds days.
    weekly(&pool, gear).await?;
    extraction.combine_days = Some(CombineDays::Days(1));
    let separate = extract(&pool, &extraction).await?.snapshot;
    assert_eq!(separate.calc_horizon_date, day(7));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn catalog_checks_use_the_setting(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    made(&f, "gear").await?;
    let mut db = pool.acquire().await?;
    assert!(catalog_faults(&mut db, at(0)).await?.faults.is_empty());
    set(&pool, Some(i32::MAX)).await?;
    let faults = catalog_faults(&mut db, at(0)).await?.faults;
    assert_eq!(faults.len(), 1);
    assert!(faults[0].error.is_invalid_horizon());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_runs_keep_the_used_days(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    made(&f, "gear").await?;
    let too_large = Some(CombineDays::Days(u32::MAX));
    let error = run(&pool, &options(too_large)).await.err();
    assert!(error.is_some_and(|e| e.is_invalid_horizon()));
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM mrp_run")
        .fetch_one(&pool)
        .await?;
    assert_eq!(runs, 0);

    set(&pool, Some(14)).await?;
    sqlx::query("DELETE FROM location_calendar")
        .execute(&pool)
        .await?;
    let error = run(&pool, &options(None)).await.err();
    assert!(error.is_some_and(|e| e.is_missing_calendar()));
    let failed: (String, Option<i32>) = sqlx::query_as("SELECT status, combine_days FROM mrp_run")
        .fetch_one(&pool)
        .await?;
    assert_eq!(failed, ("failed".into(), Some(14)));
    Ok(())
}
