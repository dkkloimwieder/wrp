//! Unfirming of firm planned orders and a new firming of the same planned orders.

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::planning::Policy;
use common::{Fixture, at, snapshot_at};
use mrp_core::{DemandRef, ExtKey, plan};
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgPool};
use tokio::time::timeout;
use uuid::Uuid;
use wamn_mrp::persist::load_run;
use wamn_mrp::test_util::{PublishOutcome, admit, extract_for_run, fail, persist, publish};
use wamn_mrp::{
    ExtractOptions, Refusal, RefusalReason, RunOptions, RunStatus, RunType, UndoResult, Undone,
    convert_firm_planned_order, firm_planned_order, run, unfirm_planned_orders,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const WAIT: Duration = Duration::from_secs(10);

fn options(day: i32) -> RunOptions {
    RunOptions {
        extract: ExtractOptions::new(at(day)),
        run_type: RunType::Authoritative,
        snapshot_uri: None,
    }
}

async fn published(pool: &PgPool) -> TestResult<Uuid> {
    let outcome = run(pool, &options(0)).await?;
    assert_eq!(outcome.status, RunStatus::Published);
    Ok(outcome.run_id)
}

struct Plant {
    pump: Uuid,
    motor: Uuid,
}

/// The factory buys motors and makes pumps, and the depot gets the pumps by transfer.
async fn plant(pool: &PgPool) -> TestResult<Plant> {
    let factory = Fixture::new(pool.clone()).await?;
    let pump = factory.item("pump").await?;
    let motor = factory.item("motor").await?;
    factory.buy(motor, 1).await?;
    let bom = factory.bom("pump-bom", pump).await?;
    factory.component(bom, 1, motor, 2, 0).await?;
    let make = factory.make(pump, bom, 3).await?;
    let mut depot = factory.clone();
    depot.site = factory.site("depot", factory.site.subsidiary, 127).await?;
    depot.policy(pump, Policy::default()).await?;
    depot.transfer(pump, factory.site.id, 2).await?;
    let sale = depot.sales_order("sale").await?;
    depot.sales_line(sale, 1, pump, 10, 0, 12).await?;
    depot.sales_line(sale, 2, pump, 7, 0, 20).await?;
    // Lots of six need more than one day at the work center.
    sqlx::query("UPDATE item_source SET max_order_qty = 6 WHERE id = $1")
        .bind(make)
        .execute(pool)
        .await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(), 'day', 'Day');
         INSERT INTO work_center_shift_calendar
             SELECT w.id, c.id FROM work_center w CROSS JOIN shift_calendar c;
         INSERT INTO shift_calendar_window
             SELECT uuidv7(), id, d, '08:00', '16:00', NULL
             FROM shift_calendar CROSS JOIN generate_series(0, 6) d;
         UPDATE bom_operation SET run_rate = 0.5, setup_time = 0.25;",
    )
    .execute(pool)
    .await?;
    Ok(Plant { pump, motor })
}

async fn plan_capacity(pool: &PgPool, on: bool) -> sqlx::Result<()> {
    sqlx::query("UPDATE system_setting SET plan_capacity = $1")
        .bind(on)
        .execute(pool)
        .await?;
    Ok(())
}

async fn planned_orders(pool: &PgPool, run: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 ORDER BY id")
        .bind(run)
        .fetch_all(pool)
        .await
}

async fn planned_order(pool: &PgPool, run: Uuid, order_type: &str) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type = $2
         ORDER BY available_date, id LIMIT 1",
    )
    .bind(run)
    .bind(order_type)
    .fetch_one(pool)
    .await
}

/// Firms one planned order and returns the ID of the firm order.
async fn firm(pool: &PgPool, planned_order: Uuid) -> TestResult<Uuid> {
    let order = firm_planned_order(pool, planned_order).await?;
    assert!(order.created);
    assert_eq!(order.status, "firmed");
    Ok(order.id)
}

/// The orders, needs and hours of a run without the IDs of this run.
async fn plan_values(pool: &PgPool, run: Uuid) -> sqlx::Result<Vec<Vec<Value>>> {
    let mut tables = Vec::new();
    for sql in [
        "SELECT (to_jsonb(o) - '{id,mrp_run_id}'::text[]) || jsonb_build_object('hours', (
             SELECT jsonb_agg(to_jsonb(l) - '{mrp_run_id,planned_order_id}'::text[] ORDER BY load_date)
             FROM mrp_planned_order_load l
             WHERE l.mrp_run_id = o.mrp_run_id AND l.planned_order_id = o.id)) AS value
         FROM mrp_planned_order o WHERE mrp_run_id = $1 ORDER BY value",
        "SELECT to_jsonb(r) - '{id,mrp_run_id,demand_planned_order_id,enables_supply_id,
                                parent_requirement_id}'::text[] AS value
         FROM mrp_requirement r WHERE mrp_run_id = $1 ORDER BY value",
    ] {
        tables.push(sqlx::query_scalar(sql).bind(run).fetch_all(pool).await?);
    }
    Ok(tables)
}

/// A firm order with its lines and hours, but without its status.
async fn frozen(pool: &PgPool, id: Uuid) -> sqlx::Result<Value> {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
             'order', to_jsonb(f) - 'status',
             'lines', (SELECT jsonb_agg(to_jsonb(l) ORDER BY line_number)
                       FROM mrp_firm_planned_order_line l WHERE firm_planned_order_id = f.id),
             'hours', (SELECT jsonb_agg(to_jsonb(h) ORDER BY load_date)
                       FROM mrp_firm_planned_order_load h WHERE firm_planned_order_id = f.id))
         FROM mrp_firm_planned_order f WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

async fn status(pool: &PgPool, id: Uuid) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT status FROM mrp_firm_planned_order WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
}

async fn firming_seq(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT last_firming_seq FROM mrp_planning_control")
        .fetch_one(pool)
        .await
}

fn undone(id: Uuid, result: UndoResult) -> Undone {
    Undone {
        firm_planned_order_id: id,
        result,
    }
}

// Test 1 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn after_all_orders_are_unfirmed_the_first_plan_comes_back(pool: PgPool) -> TestResult {
    plant(&pool).await?;
    for capacity in [false, true] {
        plan_capacity(&pool, capacity).await?;
        let first = published(&pool).await?;
        let before = plan_values(&pool, first).await?;
        assert_eq!(
            before[0].iter().any(|order| !order["hours"].is_null()),
            capacity
        );
        for order_type in ["purchase", "work", "transfer"] {
            assert!(before[0].iter().any(|o| o["order_type"] == order_type));
        }
        let mut firmed = Vec::new();
        for order in planned_orders(&pool, first).await? {
            firmed.push(firm(&pool, order).await?);
        }
        let with_firm = published(&pool).await?;
        assert!(planned_orders(&pool, with_firm).await?.is_empty());

        let results = unfirm_planned_orders(&pool, &firmed).await?;
        assert_eq!(results.len(), firmed.len());
        assert!(results.iter().all(|r| r.result == UndoResult::Done));
        let second = published(&pool).await?;
        assert_eq!(plan_values(&pool, second).await?, before);
    }
    Ok(())
}

// Test 19 of the design, for firm orders only.
#[sqlx::test(migrations = "../../migrations")]
async fn random_firming_and_unfirming_leave_nothing_behind(pool: PgPool) -> TestResult {
    plant(&pool).await?;
    plan_capacity(&pool, true).await?;
    let mut current = published(&pool).await?;
    let before = plan_values(&pool, current).await?;
    let mut state: u32 = 7;
    let mut coin = move || {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (state >> 16).is_multiple_of(2)
    };
    let mut all = BTreeSet::new();
    for _ in 0..6 {
        for order in planned_orders(&pool, current).await? {
            if coin() {
                all.insert(firm_planned_order(&pool, order).await?.id);
            }
        }
        let some: Vec<Uuid> = all.iter().copied().filter(|_| coin()).collect();
        unfirm_planned_orders(&pool, &some).await?;
        for &id in &some {
            assert_eq!(status(&pool, id).await?, "cancelled");
        }
        current = published(&pool).await?;
    }
    assert!(all.len() > 5);
    let all: Vec<Uuid> = all.into_iter().collect();
    unfirm_planned_orders(&pool, &all).await?;
    current = published(&pool).await?;
    assert_eq!(plan_values(&pool, current).await?, before);
    Ok(())
}

// Test 2 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn the_next_run_plans_the_need_of_an_unfirmed_order_once(pool: PgPool) -> TestResult {
    let p = plant(&pool).await?;
    let first = published(&pool).await?;
    let before = load_run(&pool, first).await?;
    let purchase = firm(&pool, planned_order(&pool, first, "purchase").await?).await?;
    let work = firm(&pool, planned_order(&pool, first, "work").await?).await?;
    unfirm_planned_orders(&pool, &[purchase, work]).await?;

    let next = published(&pool).await?;
    let after = load_run(&pool, next).await?;
    let quantity = |result: &mrp_core::PlanningResult, item: Uuid| -> Decimal {
        let item = ExtKey(item.to_string());
        result
            .planned_orders
            .iter()
            .filter(|o| o.node.item_id == item)
            .map(|o| o.quantity)
            .sum()
    };
    for (item, expected) in [(p.motor, 34), (p.pump, 34)] {
        // Each pump has a work order at the factory and a transfer to the depot.
        assert_eq!(quantity(&before, item), Decimal::from(expected));
        assert_eq!(quantity(&after, item), Decimal::from(expected));
    }
    let supplies: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_supply WHERE mrp_run_id = $1 AND firm_planned_order_id IS NOT NULL",
    )
    .bind(next)
    .fetch_one(&pool)
    .await?;
    assert_eq!(supplies, 0);
    assert!(
        !after
            .requirements
            .iter()
            .any(|r| matches!(r.demand, DemandRef::FirmPlannedOrderLine(_))),
        "the lines of an unfirmed order are no needs"
    );
    Ok(())
}

// Test 3 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_new_firming_uses_the_same_row_and_lines(pool: PgPool) -> TestResult {
    plant(&pool).await?;
    plan_capacity(&pool, true).await?;
    let run_id = published(&pool).await?;
    let mut seq = 0;
    for order_type in ["purchase", "work", "transfer"] {
        let planned = planned_order(&pool, run_id, order_type).await?;
        let first = firm_planned_order(&pool, planned).await?;
        let rows = frozen(&pool, first.id).await?;
        assert_eq!(rows["lines"].is_null(), order_type == "purchase");
        assert!(rows["hours"].is_null());
        assert_eq!(firming_seq(&pool).await?, seq + 1);

        unfirm_planned_orders(&pool, &[first.id]).await?;
        assert_eq!(status(&pool, first.id).await?, "cancelled");
        assert_eq!(frozen(&pool, first.id).await?, rows);
        assert_eq!(firming_seq(&pool).await?, seq + 2);

        let again = firm_planned_order(&pool, planned).await?;
        // The call reports the snapshot of the run and every value of the first firming.
        assert_eq!(again, first);
        assert!(again.created);
        assert_eq!(again.origin_snapshot_at, Some(snapshot_at()));
        assert_eq!(frozen(&pool, first.id).await?, rows);
        assert_eq!(firming_seq(&pool).await?, seq + 3);

        let retry = firm_planned_order(&pool, planned).await?;
        assert!(!retry.created);
        assert_eq!(retry.id, first.id);
        seq += 3;
        assert_eq!(firming_seq(&pool).await?, seq);
        assert!(convert_firm_planned_order(&pool, first.id).await?.created);
        seq += 1;
    }
    let orders: i64 = sqlx::query_scalar("SELECT count(*) FROM mrp_firm_planned_order")
        .fetch_one(&pool)
        .await?;
    assert_eq!(orders, 3);
    Ok(())
}

// Test 4 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn an_unfirmed_order_of_an_older_plan_stays_cancelled(pool: PgPool) -> TestResult {
    plant(&pool).await?;
    let first = published(&pool).await?;
    let old = planned_order(&pool, first, "purchase").await?;
    let old_firm = firm(&pool, old).await?;
    unfirm_planned_orders(&pool, &[old_firm]).await?;
    let second = published(&pool).await?;
    let error = firm_planned_order(&pool, old).await;
    assert!(
        error.as_ref().is_err_and(|e| e.is_stale_planned_order()),
        "{error:?}"
    );
    assert_eq!(status(&pool, old_firm).await?, "cancelled");
    assert_eq!(firming_seq(&pool).await?, 2);
    let new = planned_order(&pool, second, "purchase").await?;
    let new_firm = firm(&pool, new).await?;
    assert_ne!(new_firm, old_firm);

    // The firm order can be older than every stored run.
    let removed = Uuid::now_v7();
    sqlx::query(
        "UPDATE mrp_firm_planned_order SET origin_run_id = uuidv7(), origin_planned_order_id = $1
         WHERE id = $2",
    )
    .bind(removed)
    .bind(old_firm)
    .execute(&pool)
    .await?;
    let error = firm_planned_order(&pool, removed).await;
    assert!(
        error.as_ref().is_err_and(|e| e.is_unknown_order()),
        "{error:?}"
    );
    assert_eq!(status(&pool, old_firm).await?, "cancelled");
    Ok(())
}

// Section 4.6 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_fraction_of_a_whole_unit_cannot_be_firmed_again(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, item, Decimal::new(407, 2), 0, 10)
        .await?;
    let planned = planned_order(&pool, published(&pool).await?, "purchase").await?;
    let id = firm(&pool, planned).await?;
    unfirm_planned_orders(&pool, &[id]).await?;
    for (whole, expected) in [(true, "cancelled"), (false, "firmed")] {
        sqlx::query("UPDATE unit_of_measure_type SET whole_units = $1")
            .bind(whole)
            .execute(&pool)
            .await?;
        let result = firm_planned_order(&pool, planned).await;
        assert_eq!(
            result.as_ref().is_err_and(|e| e.is_fractional_plan()),
            whole,
            "{result:?}"
        );
        assert_eq!(status(&pool, id).await?, expected);
        assert_eq!(firming_seq(&pool).await?, if whole { 2 } else { 3 });
    }
    Ok(())
}

// Tests 5 and 17 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn refused_orders_do_not_stop_the_others(pool: PgPool) -> TestResult {
    plant(&pool).await?;
    let run_id = published(&pool).await?;
    let mut refused = Vec::new();
    for (order_type, letters) in [("purchase", "PO"), ("work", "WO"), ("transfer", "TO")] {
        let id = firm(&pool, planned_order(&pool, run_id, order_type).await?).await?;
        convert_firm_planned_order(&pool, id).await?;
        let message =
            format!("Firm planned order {id} is converted to {order_type} order {letters}-{id}.");
        refused.push((id, RefusalReason::Converted, message));
    }
    let unknown = Uuid::now_v7();
    refused.push((
        unknown,
        RefusalReason::Unknown,
        format!("Unknown firm planned order {unknown}."),
    ));
    let mut open = Vec::new();
    for order in planned_orders(&pool, run_id).await? {
        let order = firm_planned_order(&pool, order).await?;
        if order.created {
            open.push(order.id);
        }
    }
    assert!(open.len() > 1);
    let mut expected: Vec<Undone> = refused
        .into_iter()
        .map(|(id, reason, message)| undone(id, UndoResult::Refused(Refusal { reason, message })))
        .chain(open.iter().map(|&id| undone(id, UndoResult::Done)))
        .collect();
    expected.sort_by_key(|r| r.firm_planned_order_id);
    let ids: Vec<Uuid> = expected
        .iter()
        .rev()
        .chain(&expected)
        .map(|r| r.firm_planned_order_id)
        .collect();

    // Each order counts once, and the answer has the order of the IDs.
    let seq = firming_seq(&pool).await?;
    assert_eq!(unfirm_planned_orders(&pool, &ids).await?, expected);
    assert_eq!(firming_seq(&pool).await?, seq + 1);
    for &id in &open {
        assert_eq!(status(&pool, id).await?, "cancelled");
    }

    // A second call changes nothing.
    for result in &mut expected {
        if result.result == UndoResult::Done {
            result.result = UndoResult::AlreadyDone;
        }
    }
    assert_eq!(unfirm_planned_orders(&pool, &ids).await?, expected);
    assert!(unfirm_planned_orders(&pool, &[]).await?.is_empty());
    assert_eq!(firming_seq(&pool).await?, seq + 1);
    let converted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_firm_planned_order WHERE status = 'converted'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(converted, 3);
    Ok(())
}

// Test 12 of the design. The API tests cover the schedule.
#[sqlx::test(migrations = "../../migrations")]
async fn a_stored_run_does_not_change(pool: PgPool) -> TestResult {
    plant(&pool).await?;
    let first = published(&pool).await?;
    let mut firmed = Vec::new();
    for order in planned_orders(&pool, first).await? {
        firmed.push(firm(&pool, order).await?);
    }
    let second = published(&pool).await?;
    let stored = async || -> TestResult<Vec<Value>> {
        let mut rows = Vec::new();
        for run_id in [first, second] {
            load_run(&pool, run_id).await?;
        }
        for table in [
            "mrp_run",
            "mrp_planned_order",
            "mrp_supply",
            "mrp_requirement",
            "mrp_pegging",
            "mrp_action_message",
        ] {
            let sql = format!("SELECT to_jsonb(t) FROM {table} t ORDER BY id");
            rows.extend(
                sqlx::query_scalar::<_, Value>(AssertSqlSafe(sql))
                    .fetch_all(&pool)
                    .await?,
            );
        }
        Ok(rows)
    };
    let before = stored().await?;
    unfirm_planned_orders(&pool, &firmed).await?;
    assert_eq!(stored().await?, before);
    Ok(())
}

// Test 13 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn unfirming_after_the_extraction_makes_the_run_stale(pool: PgPool) -> TestResult {
    plant(&pool).await?;
    let first = published(&pool).await?;
    let id = firm(&pool, planned_order(&pool, first, "work").await?).await?;
    let mut candidate = admit(&pool, &options(1)).await?;
    let data = extract_for_run(&pool, &candidate).await?;
    unfirm_planned_orders(&pool, &[id]).await?;
    persist(&pool, &candidate, &plan(&data.snapshot)?).await?;
    let supplies: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_supply WHERE mrp_run_id = $1 AND firm_planned_order_id = $2",
    )
    .bind(candidate.run_id())
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(supplies, 1);
    assert_eq!(publish(&pool, &mut candidate).await?, PublishOutcome::Stale);
    Ok(())
}

// Test 13 of the design. The save of a run names orders and keeps its locks until its end.
#[sqlx::test(migrations = "../../migrations")]
async fn unfirming_neither_waits_for_the_save_of_a_run_nor_stops_it(pool: PgPool) -> TestResult {
    plant(&pool).await?;
    let first = published(&pool).await?;
    let mut ids = Vec::new();
    for order_type in ["purchase", "work", "transfer"] {
        ids.push(firm(&pool, planned_order(&pool, first, order_type).await?).await?);
    }
    let mut mrp = admit(&pool, &options(1)).await?;
    let schedule: Uuid = sqlx::query_scalar(
        "INSERT INTO sched_run
             (id, mrp_run_id, status, engine_version, planning_timezone, capacity_mode, direction,
              material_mode, priority_policy, snapshot_at, horizon_end_at)
         VALUES (uuidv7(), $1, 'running', 'test', 'UTC', 'finite', 'forward', 'off', 'due_date',
                 $2, $3)
         RETURNING id",
    )
    .bind(first)
    .bind(at(0))
    .bind(at(15))
    .fetch_one(&pool)
    .await?;
    let supply = "INSERT INTO mrp_supply (id, mrp_run_id, supply_type, firm_planned_order_id)
                  VALUES (uuidv7(), $1, 'firm_planned_order', $2)";
    let order = "INSERT INTO sched_order
                     (id, sched_run_id, firm_planned_order_id, durable_key, item_id,
                      site_location_id, qty, priority, due_at)
                 SELECT uuidv7(), $1, id, id::text, item_id, site_location_id, quantity, 1, now()
                 FROM mrp_firm_planned_order WHERE id = $2";
    let transfer = "INSERT INTO sched_transfer
                        (id, sched_run_id, firm_planned_order_id, durable_key, item_id,
                         src_site_location_id, dst_site_location_id, qty, due_at, status, status_reason)
                    SELECT uuidv7(), $1, id, id::text, item_id, src_site_location_id,
                           site_location_id, quantity, now(), 'unscheduled', 'test'
                    FROM mrp_firm_planned_order WHERE id = $2";
    let mut mrp_save = pool.begin().await?;
    let mut schedule_save = pool.begin().await?;
    // Each save starts with the last order. The unfirming starts with the first one.
    let written = sqlx::query(supply)
        .bind(mrp.run_id())
        .bind(ids[2])
        .execute(&mut *mrp_save);
    assert_eq!(written.await?.rows_affected(), 1);
    let written = sqlx::query(transfer)
        .bind(schedule)
        .bind(ids[2])
        .execute(&mut *schedule_save);
    assert_eq!(written.await?.rows_affected(), 1);

    let results = timeout(WAIT, unfirm_planned_orders(&pool, &ids)).await??;
    assert!(results.iter().all(|r| r.result == UndoResult::Done));

    for id in &ids[..2] {
        let written = sqlx::query(supply)
            .bind(mrp.run_id())
            .bind(id)
            .execute(&mut *mrp_save);
        assert_eq!(timeout(WAIT, written).await??.rows_affected(), 1);
    }
    let written = sqlx::query(order)
        .bind(schedule)
        .bind(ids[1])
        .execute(&mut *schedule_save);
    assert_eq!(timeout(WAIT, written).await??.rows_affected(), 1);
    mrp_save.commit().await?;
    schedule_save.commit().await?;
    fail(&pool, &mut mrp, "Test finished").await?;
    Ok(())
}

// Test 18 of the design.
#[sqlx::test(migrations = "../../migrations")]
async fn a_database_error_undoes_the_complete_call(pool: PgPool) -> TestResult {
    plant(&pool).await?;
    let first = published(&pool).await?;
    let mut ids = Vec::new();
    for order in planned_orders(&pool, first).await? {
        ids.push(firm(&pool, order).await?);
    }
    let seq = firming_seq(&pool).await?;
    // The call changes this counter after all orders.
    sqlx::query(AssertSqlSafe(format!(
        "ALTER TABLE mrp_planning_control ADD CONSTRAINT stop CHECK (last_firming_seq <= {seq})"
    )))
    .execute(&pool)
    .await?;
    let error = unfirm_planned_orders(&pool, &ids).await;
    assert!(error.as_ref().is_err_and(|e| e.is_database()), "{error:?}");
    for &id in &ids {
        assert_eq!(status(&pool, id).await?, "firmed");
    }
    assert_eq!(firming_seq(&pool).await?, seq);
    sqlx::query("ALTER TABLE mrp_planning_control DROP CONSTRAINT stop")
        .execute(&pool)
        .await?;
    let results = unfirm_planned_orders(&pool, &ids).await?;
    assert!(results.iter().all(|r| r.result == UndoResult::Done));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn calls_at_the_same_time_give_one_result_for_each_order(pool: PgPool) -> TestResult {
    plant(&pool).await?;
    let first = published(&pool).await?;
    let mut ids = Vec::new();
    for order in planned_orders(&pool, first).await? {
        ids.push(firm(&pool, order).await?);
    }
    let seq = firming_seq(&pool).await?;
    let last = *ids.last().ok_or("no orders")?;
    let reversed: Vec<Uuid> = ids.iter().rev().copied().collect();
    let (a, b, converted) = timeout(WAIT, async {
        tokio::join!(
            unfirm_planned_orders(&pool, &ids),
            unfirm_planned_orders(&pool, &reversed),
            convert_firm_planned_order(&pool, last)
        )
    })
    .await?;
    let (a, b) = (a?, b?);
    let done = |results: &[Undone], id: Uuid| {
        results
            .iter()
            .any(|r| r.firm_planned_order_id == id && r.result == UndoResult::Done)
    };
    for &id in &ids {
        let times = usize::from(done(&a, id)) + usize::from(done(&b, id));
        if id == last && converted.is_ok() {
            assert_eq!(times, 0);
            assert_eq!(status(&pool, id).await?, "converted");
        } else {
            assert_eq!(times, 1);
            assert_eq!(status(&pool, id).await?, "cancelled");
        }
    }
    if let Err(error) = &converted {
        assert!(error.is_cancelled_firm_planned_order(), "{error}");
    }
    // The first unfirming and the conversion each count once.
    let changes = 1 + i64::from(converted.is_ok());
    assert_eq!(firming_seq(&pool).await?, seq + changes);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_keeps_the_mrp_dates_of_each_order_type(pool: PgPool) -> TestResult {
    plant(&pool).await?;
    sqlx::query("UPDATE system_setting SET open_order_tolerance_days=3, capacity_period_days=7, combine_start='first_need'").execute(&pool).await?;
    let run_id = published(&pool).await?;
    let settings:(i32,i32,String)=sqlx::query_as("SELECT open_order_tolerance_days,capacity_period_days,combine_start FROM mrp_run WHERE id=$1").bind(run_id).fetch_one(&pool).await?;
    assert_eq!(settings, (3, 7, "first_need".into()));
    let mut expected = Vec::new();
    for kind in ["purchase", "work", "transfer"] {
        let id = planned_order(&pool, run_id, kind).await?;
        let (start, due) =
            sqlx::query_as("SELECT mrp_start_date,mrp_due_date FROM mrp_planned_order WHERE id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await?;
        expected.push(mrp_core::MrpDates { start, due });
        let order = firm(&pool, id).await?;
        convert_firm_planned_order(&pool, order).await?;
    }
    let snapshot = wamn_mrp::extract(&pool, &options(0).extract)
        .await?
        .snapshot;
    assert_eq!(
        snapshot.netting,
        mrp_core::Netting::MrpDates {
            combine_start: mrp_core::CombineStart::FirstNeed
        }
    );
    assert_eq!(snapshot.supplies.len(), 3);
    for dates in expected {
        assert!(snapshot.supplies.iter().any(|s| s.mrp_dates == Some(dates)));
    }
    Ok(())
}
