mod common;

use common::planning::Policy;
use common::{Fixture, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::{ActionType, OrderType, PlanningResult, plan};
use sqlx::PgPool;
use wamn_mrp::{ExtractOptions, extract};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const MON_FRI: i16 = 0b001_0001;
const MON_TUE: i16 = 0b000_0011;

async fn receiving(pool: &PgPool, mask: i16) -> sqlx::Result<Fixture> {
    let f = Fixture::new(pool.clone()).await?;
    sqlx::query("UPDATE calendar SET workday_mask = $1 WHERE id = $2")
        .bind(mask)
        .bind(f.site.calendar)
        .execute(pool)
        .await?;
    Ok(f)
}

// Every demand in these fixtures contributes to a release by Day 7. Compare
// the entire ledger, including derived requirements, pegs and action messages.
async fn compare_plans(pool: &PgPool, last_need: i32) -> TestResult<PlanningResult> {
    let mut options = ExtractOptions::new(snapshot_at());
    options.display_horizon_days = 7;
    let normal = extract(pool, &options).await?.snapshot;
    options.display_horizon_days = 365;
    let long = extract(pool, &options).await?.snapshot;
    let expected = plan(&long)?;
    assert!(
        expected
            .planned_orders
            .iter()
            .any(|order| order.release_date == normal.display_horizon_date)
    );
    assert!(
        normal.calc_horizon_date >= day(last_need),
        "calculation horizon {} excludes demand on {}",
        normal.calc_horizon_date,
        day(last_need)
    );
    let result = plan(&normal)?;
    assert_eq!(result, expected);
    Ok(result)
}

#[sqlx::test(migrations = "../../migrations")]
async fn poq_includes_next_day_demand_across_the_display_boundary(pool: PgPool) -> TestResult {
    let f = receiving(&pool, 127).await?;
    let item = f.item("gear").await?;
    f.buy(item, 0).await?;
    sqlx::query(
        "UPDATE item_planning_policy SET lot_sizing_rule = 'poq', period_order_days = 2
         WHERE item_id = $1",
    )
    .bind(item)
    .execute(&pool)
    .await?;
    let so = f.sales_order("so").await?;
    f.sales_line(so, 1, item, 8, 0, 1).await?;
    f.sales_line(so, 2, item, 6, 0, 2).await?;

    let mut options = ExtractOptions::new(snapshot_at());
    options.display_horizon_days = 1;
    let short = extract(&pool, &options).await?.snapshot;
    options.display_horizon_days = 2;
    let long = extract(&pool, &options).await?.snapshot;
    let expected = plan(&long)?;
    assert_eq!(expected.planned_orders.len(), 1);
    assert_eq!(expected.planned_orders[0].release_date, day(1));
    assert_eq!(expected.planned_orders[0].quantity, 14.into());
    let result = plan(&short)?;
    assert_eq!(
        result.planned_orders[0].quantity,
        expected.planned_orders[0].quantity
    );
    assert_eq!(result, expected);
    assert_eq!(short.calc_horizon_date, day(2));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn component_poq_window_includes_the_parent_poq_lot(pool: PgPool) -> TestResult {
    let f = receiving(&pool, 127).await?;
    let parent = f.item("assembly").await?;
    let part = f.item("part").await?;
    let bom = f.bom("assembly", parent).await?;
    f.component(bom, 1, part, 1, 0).await?;
    f.make(parent, bom, 1).await?;
    f.buy(part, 1).await?;
    sqlx::query("UPDATE item_planning_policy SET lot_sizing_rule = 'poq', period_order_days = 2")
        .execute(&pool)
        .await?;
    let so = f.sales_order("so").await?;
    f.sales_line(so, 1, part, 8, 0, 2).await?;
    f.sales_line(so, 2, parent, 6, 0, 4).await?;
    f.sales_line(so, 3, parent, 1, 0, 5).await?;

    // The D1 purchase covers D2 and D3. The D3 make consumes seven parts
    // because its own POQ window covers customer demand on D4 and D5.
    let mut options = ExtractOptions::new(snapshot_at());
    options.display_horizon_days = 1;
    let snapshot = extract(&pool, &options).await?.snapshot;
    let result = plan(&snapshot)?;
    let purchase = result
        .planned_orders
        .iter()
        .find(|o| o.order_type == OrderType::Purchase)
        .ok_or("missing component purchase")?;
    assert_eq!(purchase.release_date, day(1));
    assert_eq!(purchase.quantity, 15.into());
    assert_eq!(snapshot.calc_horizon_date, day(5));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn vendor_finishes_friday_and_receiving_waits_until_monday(pool: PgPool) -> TestResult {
    let mut f = receiving(&pool, MON_TUE).await?;
    let vendor = f.calendar("vendor", MON_FRI).await?;
    f.vendor = f.vendor("supplier", Some(vendor)).await?;
    sqlx::query(
        "INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
                 VALUES ($1, $2, false)",
    )
    .bind(vendor)
    .bind(day(14))
    .execute(&pool)
    .await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    let so = f.sales_order("so").await?;
    // The Day 0 shortage also exercises the comparison of past-due actions.
    f.sales_line(so, 1, item, 1, 0, 0).await?;
    f.sales_line(so, 2, item, 5, 0, 14).await?;
    let result = compare_plans(&pool, 14).await?;
    assert!(!result.actions.is_empty());
    let order = result
        .planned_orders
        .iter()
        .find(|o| o.release_date == day(7))
        .ok_or("missing Monday release")?;
    assert_eq!(order.receipt_date, day(14));
    assert_eq!(order.quantity, 5.into());

    // A Friday release would miss even Sunday's demand. The vendor is
    // closed on Day 14 and its next completion cannot be received until Day 21.
    f.sales_line(so, 3, item, 2, 0, 20).await?;
    let later = compare_plans(&pool, 20).await?;
    assert_eq!(
        later
            .planned_orders
            .iter()
            .filter(|o| o.release_date == day(7))
            .count(),
        2
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn zero_day_transfer_waits_for_shared_friday_then_processes_on_tuesday(
    pool: PgPool,
) -> TestResult {
    // The origin opens Monday and Friday, the destination Tuesday and Friday.
    let transfer = transfer_plan(&pool, MON_FRI, 0b001_0010, 1, 0).await?;
    assert_eq!(transfer.release_date, day(11));
    assert_eq!(transfer.receipt_date, day(11));
    assert_eq!(transfer.available_date, day(15));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn weekend_transit_follows_origin_procurement_and_precedes_processing(
    pool: PgPool,
) -> TestResult {
    let transfer = transfer_plan(&pool, 31, MON_TUE, 4, 2).await?;
    assert_eq!(transfer.release_date, day(11));
    assert_eq!(transfer.receipt_date, day(14));
    assert_eq!(transfer.available_date, day(15));
    Ok(())
}

async fn transfer_plan(
    pool: &PgPool,
    origin_mask: i16,
    destination_mask: i16,
    buy_days: i32,
    transit_days: i32,
) -> TestResult<mrp_core::PlannedOrder> {
    let dest = receiving(pool, destination_mask).await?;
    let item = dest.item("gear").await?;
    let mut src = dest.clone();
    src.site = dest
        .site("origin", dest.site.subsidiary, origin_mask)
        .await?;
    src.policy(item, Policy::default()).await?;
    src.buy(item, buy_days).await?;
    dest.policy(
        item,
        Policy {
            gr_processing_days: 1,
            ..Policy::default()
        },
    )
    .await?;
    dest.transfer(item, src.site.id, transit_days).await?;
    let so = dest.sales_order("so").await?;
    dest.sales_line(so, 1, item, 5, 0, 15).await?;
    compare_plans(pool, 15)
        .await?
        .planned_orders
        .into_iter()
        .find(|o| o.order_type == OrderType::Transfer)
        .ok_or_else(|| "missing transfer".into())
}

#[sqlx::test(migrations = "../../migrations")]
async fn weekend_demand_after_friday_completion_still_needs_monday_release(
    pool: PgPool,
) -> TestResult {
    let f = receiving(&pool, 31).await?;
    let item = f.item("assembly").await?;
    let part = f.item("motor").await?;
    let bom = f.bom("assembly", item).await?;
    f.component(bom, 1, part, 1, 0).await?;
    f.make(item, bom, 3).await?;
    f.buy(part, 1).await?;
    let so = f.sales_order("so").await?;
    f.sales_line(so, 1, item, 5, 0, 13).await?;
    let result = compare_plans(&pool, 13).await?;
    assert_eq!(result.planned_orders.len(), 2);
    Ok(())
}

async fn monday_dispatch(dest: &Fixture) -> sqlx::Result<uuid::Uuid> {
    let item = dest.item("gear").await?;
    let mut src = dest.clone();
    src.site = dest.site("origin", dest.site.subsidiary, 1).await?;
    src.policy(item, Policy::default()).await?;
    src.buy(item, 0).await?;
    dest.transfer(item, src.site.id, 0).await?;
    let so = dest.sales_order("so").await?;
    dest.sales_line(so, 1, item, 5, 0, 7).await?;
    Ok(item)
}

#[sqlx::test(migrations = "../../migrations")]
async fn engineering_hold_skips_a_transfer_with_no_common_day(pool: PgPool) -> TestResult {
    let dest = receiving(&pool, 2).await?;
    let item = monday_dispatch(&dest).await?;
    dest.policy(
        item,
        Policy {
            requires_engineering_def: true,
            ..Policy::default()
        },
    )
    .await?;
    let snapshot = extract(&pool, &ExtractOptions::new(snapshot_at()))
        .await?
        .snapshot;
    let result = plan(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].action_type, ActionType::EngineeringHold);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn planning_method_none_skips_a_transfer_with_no_common_day(pool: PgPool) -> TestResult {
    let dest = receiving(&pool, 2).await?;
    let item = monday_dispatch(&dest).await?;
    sqlx::query("UPDATE item_planning_policy SET planning_method = 'none' WHERE item_id = $1 AND site_location_id = $2")
        .bind(item)
        .bind(dest.site.id)
        .execute(&pool)
        .await?;
    let snapshot = extract(&pool, &ExtractOptions::new(snapshot_at()))
        .await?
        .snapshot;
    let result = plan(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].action_type, ActionType::Shortage);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn phantom_passes_component_dates_to_parent_without_lead_or_processing(
    pool: PgPool,
) -> TestResult {
    let f = receiving(&pool, 127).await?;
    let parent = f.item("assembly").await?;
    let kit = f.item("kit").await?;
    let part = f.item("part").await?;
    let assembly = f.bom("assembly", parent).await?;
    f.component(assembly, 1, kit, 1, 0).await?;
    f.make(parent, assembly, 2).await?;
    let bom = f.bom("kit", kit).await?;
    f.component(bom, 1, part, 1, 0).await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            gr_processing_days: 4,
            ..Policy::default()
        },
    )
    .await?;
    f.make(kit, bom, 5).await?;
    f.buy(part, 1).await?;
    let mut options = ExtractOptions::new(snapshot_at());
    options.display_horizon_days = 7;
    let snapshot = extract(&pool, &options).await?.snapshot;
    assert_eq!(snapshot.calc_horizon_date, day(10));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn next_dispatch_outside_search_window_keeps_boundary_transfer(pool: PgPool) -> TestResult {
    let dest = receiving(&pool, 2).await?;
    monday_dispatch(&dest).await?;
    sqlx::query(
        "INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
         VALUES ($1, $2, true), ($1, $3, true)",
    )
    .bind(dest.site.calendar)
    .bind(day(7))
    .bind(day(385))
    .execute(&pool)
    .await?;
    // Both sourcing agreements cover the next dispatch, but have finite terms.
    sqlx::query("UPDATE item_source SET expiration_at = $1")
        .bind(common::at(400))
        .execute(&pool)
        .await?;
    let result = compare_plans(&pool, 7).await?;
    let transfer = result
        .planned_orders
        .iter()
        .find(|o| o.order_type == OrderType::Transfer)
        .ok_or("missing transfer")?;
    assert_eq!(transfer.release_date, day(7));
    assert_eq!(transfer.receipt_date, day(7));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn source_valid_on_the_need_date_can_expire_before_fenced_release(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    let source = f.buy(item, 2).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 3)
        .await?;
    sqlx::query("UPDATE item_planning_policy SET planning_time_fence_days = 8 WHERE item_id = $1")
        .bind(item)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_source SET expiration_at = $2 WHERE id = $1")
        .bind(source)
        .bind(common::at(7))
        .execute(&pool)
        .await?;
    let mut opts = ExtractOptions::new(snapshot_at());
    opts.display_horizon_days = 5;
    let snapshot = extract(&pool, &opts).await?.snapshot;
    assert_eq!(snapshot.calc_horizon_date, day(10));
    let result = plan(&snapshot)?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.item_source_id.0, source.to_string());
    assert_eq!(order.release_date, day(8));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn longer_source_starting_at_the_first_horizon_extends_it(pool: PgPool) -> TestResult {
    let f = receiving(&pool, 127).await?;
    let item = f.item("gear").await?;
    let first = f.buy(item, 3).await?;
    let next = f.buy(item, 6).await?;
    sqlx::query("UPDATE item_source SET expiration_at = $2 WHERE id = $1")
        .bind(first)
        .bind(common::at(9))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_source SET effective_at = $2 WHERE id = $1")
        .bind(next)
        .bind(common::at(10))
        .execute(&pool)
        .await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 1, 0, 13)
        .await?;

    let mut options = ExtractOptions::new(snapshot_at());
    options.display_horizon_days = 7;
    let snapshot = extract(&pool, &options).await?.snapshot;
    assert_eq!(snapshot.calc_horizon_date, day(13));
    let result = plan(&snapshot)?;
    assert_eq!(result.planned_orders[0].release_date, day(7));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn purchase_lead_does_not_follow_a_later_make_sources_components(pool: PgPool) -> TestResult {
    let f = receiving(&pool, 127).await?;
    let pump = f.item("pump").await?;
    let gear = f.item("gear").await?;
    let buy = f.buy(pump, 10).await?;
    let bom = f.bom("pump", pump).await?;
    f.component(bom, 1, gear, 1, 0).await?;
    let make = f.make(pump, bom, 1).await?;
    f.buy(gear, 10).await?;
    sqlx::query("UPDATE item_source SET expiration_at = $2 WHERE id = $1")
        .bind(buy)
        .bind(common::at(7))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_source SET effective_at = $2, expiration_at = $3 WHERE id = $1")
        .bind(make)
        .bind(common::at(8))
        .bind(common::at(18))
        .execute(&pool)
        .await?;
    let mut options = ExtractOptions::new(snapshot_at());
    options.display_horizon_days = 7;
    let s = extract(&pool, &options).await?.snapshot;
    assert_eq!(s.calc_horizon_date, day(18));
    plan(&s)?;
    Ok(())
}
