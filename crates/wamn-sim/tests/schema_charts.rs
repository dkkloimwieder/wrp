//! The tables for charts: arrays of trials, their rules and the guards of finished runs.

#![expect(clippy::expect_used, reason = "a failed step stops the test")]

mod common;

use std::sync::Arc;

use chrono::NaiveDate;
use common::{Keys, TestResult, keys, new_run, result, result_rows, trial};
use mrp_core::{ExtKey, PoolNodeKey};
use rust_decimal::Decimal;
use sched_core::SchedTime;
use serde_json::{Value, json};
use sim_core::charts::{
    CenterRow, Charts, DayRow, LineResult, LineRow, SalesLineOwner, SiteDayRow, StockRow, VendorRow,
};
use sim_core::fixture::date;
use sim_core::ids::{JobId, SupplyKey};
use sim_core::late_days::{
    LateKey, LateLine, LateLineRow, LateReason, LateReasonRow, LateRest, LateStep, ReasonDays,
    StepType,
};
use sim_core::result::SimulationResult;
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use wamn_sim::{Counters, admit};

const DONE: Counters = Counters {
    trials: 4,
    replans: 40,
    skipped_replans: 0,
    only_schedules: 0,
    open_replans: None,
};

const TABLES: [&str; 10] = [
    "sim_result",
    "sim_item_cost",
    "sim_daily",
    "sim_site_daily",
    "sim_line_result",
    "sim_item_daily",
    "sim_center_daily",
    "sim_late_reason",
    "sim_late_line",
    "sim_vendor_result",
];

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

/// Two trials with another number in each column.
fn day(policy_number: u32) -> DayRow {
    let values = |first: i64| vec![Decimal::new(first, 1), Decimal::new(12_345_675 + first, 7)];
    DayRow {
        policy_number,
        condition_number: 1,
        day: date(0),
        seconds: 82_800,
        purchased_value: values(1),
        assembly_value: values(2),
        finished_value: values(3),
        stock_value: values(4),
        wip_value: values(5),
        transit_value: values(6),
        processing_value: values(7),
        open_late_lines: vec![8, 9],
    }
}

fn site_day(keys: Keys, policy_number: u32) -> SiteDayRow {
    let day = day(policy_number);
    SiteDayRow {
        policy_number,
        condition_number: 1,
        site_location_id: key(keys.site),
        day: day.day,
        seconds: day.seconds,
        stock_value: day.purchased_value,
        output_standard_cost: day.assembly_value,
        job_cost_at_standard: day.finished_value,
        cause_scrap: day.stock_value,
        shipped_value: day.wip_value,
    }
}

fn line(keys: Keys, policy_number: u32, results: Vec<LineResult>) -> LineRow {
    LineRow {
        policy_number,
        condition_number: 1,
        // No sales order has these keys.
        sales_order_line_id: key(Uuid::now_v7()),
        owner: SalesLineOwner {
            sales_order_id: key(Uuid::from_u128(1)),
            customer_id: key(Uuid::from_u128(2)),
            numbers: None,
        },
        item_id: key(keys.item),
        site_location_id: key(keys.site),
        need_date: date(3),
        quantity: 4.into(),
        // The item of the first policy has no source.
        standard_cost: (policy_number > 1).then(|| Decimal::ONE / Decimal::from(3)),
        results,
    }
}

fn late_reason(keys: Keys, policy_number: u32) -> LateReasonRow {
    LateReasonRow {
        policy_number,
        condition_number: 1,
        key: LateKey {
            reason: LateReason::StartedTooLate,
            item_id: Some(key(keys.item)),
            site_location_id: Some(key(keys.site)),
            vendor_id: None,
            origin_site_location_id: None,
            work_center_id: None,
        },
        late_days: Decimal::new(2_142_857, 6),
        late_lines: 3,
        trials: 2,
    }
}

fn late_line(keys: Keys, policy_number: u32) -> LateLineRow {
    let node = Arc::new(PoolNodeKey {
        item_id: key(keys.item),
        site_location_id: key(keys.site),
        demand_pool_id: ExtKey("common".into()),
    });
    let step = LateStep {
        step: StepType::Wait,
        order: SupplyKey::Job(JobId(7)),
        node: node.clone(),
        vendor_id: None,
        origin_site_location_id: None,
        operation: None,
        work_center_id: Some(key(keys.work_center)),
        start_at: Some(SchedTime(3_600)),
        end_at: SchedTime(129_600),
        normal_end_at: Some(SchedTime(3_600)),
        reasons: vec![ReasonDays {
            reason: LateReason::StationWait,
            micros: 857_143,
        }],
    };
    let rest = LateRest {
        days: ReasonDays {
            reason: LateReason::StartedTooLate,
            micros: 2_142_857,
        },
        node: Some(node),
        work_center_id: None,
    };
    LateLineRow {
        policy_number,
        condition_number: 1,
        trial: 2,
        line: LateLine {
            line: key(Uuid::from_u128(3)),
            late_days: 3,
            shipped_at: Some(SchedTime(5 * 86_400)),
            steps: vec![step],
            rest: vec![rest],
        },
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_late_line_has_its_steps_with_real_times(pool: PgPool) -> TestResult {
    let result = with_charts(&pool).await?;
    let step = result.charts.late_lines[0].line.steps[0].clone();
    let center = step.work_center_id.ok_or("work center")?.0;
    let (item, site) = (&step.node.item_id.0, &step.node.site_location_id.0);
    let mut new = new_run();
    new.settings["start_date"] = json!("2026-01-05");
    new.settings["timezone"] = json!("America/New_York");
    let mut run = admit(&pool, &new).await?;
    run.finish(&result, DONE).await?;
    let (trial, days, shipped_at, steps, rest): (i32, i32, String, Value, Value) = sqlx::query_as(
        "SELECT trial, late_days, to_json(shipped_at AT TIME ZONE 'UTC') #>> '{}', steps, rest
         FROM sim_late_line WHERE policy_number = 2",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!((trial, days, &*shipped_at), (2, 3, "2026-01-10T05:00:00"));
    assert_eq!(
        steps,
        json!([{
            "type": "wait", "order_type": "work_order", "order_number": 7,
            "item_id": item, "site_location_id": site, "vendor_id": null,
            "origin_site_location_id": null, "work_center_id": center,
            "start_at": "2026-01-05T06:00:00Z", "end_at": "2026-01-06T17:00:00Z",
            "normal_end_at": "2026-01-05T06:00:00Z",
            "reasons": [{"reason": "station_wait", "late_days": "0.857143"}]
        }])
    );
    assert_eq!(
        rest,
        json!([{
            "reason": "started_too_late", "late_days": "2.142857", "item_id": item,
            "site_location_id": site, "work_center_id": null
        }])
    );
    let sums: Vec<(i32, i32, String, Decimal, i32, i32)> = sqlx::query_as(
        "SELECT policy_number, row_number, reason, late_days, late_lines, trials
         FROM sim_late_reason ORDER BY 1",
    )
    .fetch_all(&pool)
    .await?;
    let sum = |number| {
        let days = Decimal::new(2_142_857, 6);
        (number, 1, "started_too_late".to_owned(), days, 3, 2)
    };
    assert_eq!(sums, [sum(1), sum(2)]);
    Ok(())
}

async fn with_charts(pool: &PgPool) -> sqlx::Result<SimulationResult> {
    let keys = keys(pool).await?;
    let vendor_id: Uuid = sqlx::query_scalar("SELECT id FROM vendor LIMIT 1")
        .fetch_one(pool)
        .await?;
    let results = vec![
        LineResult::Shipped { days_late: 3 },
        LineResult::NotShipped { open_days: 0 },
    ];
    let stock = |policy_number| StockRow {
        policy_number,
        condition_number: 1,
        item_id: key(keys.item),
        site_location_id: key(keys.site),
        first_day: date(0),
        // The second day has the change of the clock.
        seconds: vec![86_400, 82_800],
        standard_cost: Decimal::ONE / Decimal::from(3),
        unit_seconds: vec![
            Decimal::new(25, 1),
            Decimal::ZERO,
            4.into(),
            Decimal::new(1, 6),
        ],
        empty_seconds: vec![0, 86_400, 5, 0],
    };
    let center = |policy_number| CenterRow {
        policy_number,
        condition_number: 1,
        work_center_id: key(keys.work_center),
        first_day: date(0),
        open_seconds: vec![10, 20],
        setup_seconds: vec![1, 2, 3, 4],
        run_seconds: vec![5, 6, 7, 8],
        standard_seconds: vec![Decimal::new(95, 1), 10.into(), 11.into(), 12.into()],
        stop_seconds: vec![13, 14, 15, 16],
        stop_once_seconds: vec![17, 18, 19, 20],
    };
    let vendor = |policy_number| VendorRow {
        policy_number,
        condition_number: 1,
        vendor_id: key(vendor_id),
        sold_items: 3,
        orders: vec![4, 5],
        deliveries: vec![3, 4],
        on_time: vec![2, 4],
        late_days: vec![7, 0],
        purchase_value: vec![Decimal::new(12_345, 3), 6.into()],
        price_difference: vec![Decimal::ZERO, 1.into()],
        stock_value: vec![8.into(), 9.into()],
    };
    Ok(SimulationResult {
        charts: Charts {
            centers: vec![center(1), center(2)],
            days: vec![day(1), day(2)],
            site_days: vec![site_day(keys, 1), site_day(keys, 2)],
            lines: vec![line(keys, 1, results.clone()), line(keys, 2, results)],
            item_stock: vec![stock(1), stock(2)],
            item_checks: Vec::new(),
            center_weeks: Vec::new(),
            late_reasons: vec![late_reason(keys, 1), late_reason(keys, 2)],
            late_lines: vec![late_line(keys, 1), late_line(keys, 2)],
            vendors: vec![vendor(1), vendor(2)],
        },
        ..result(keys)
    })
}

async fn count(pool: &PgPool, table: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
        .fetch_one(pool)
        .await
}

/// Runs a statement that must fail and returns its error code.
async fn refused(pool: &PgPool, sql: &str) -> Option<String> {
    let answer = sqlx::query(AssertSqlSafe(sql)).execute(pool).await;
    let error = answer.expect_err(sql);
    let code = error.as_database_error()?.code()?;
    Some(code.into_owned())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_array_has_one_element_for_each_trial(pool: PgPool) -> TestResult {
    let result = with_charts(&pool).await?;
    let mut run = admit(&pool, &new_run()).await?;
    run.finish(&result, DONE).await?;

    let days: Vec<(i32, NaiveDate, i32, Vec<i32>)> = sqlx::query_as(
        "SELECT policy_number, day, seconds, open_late_lines FROM sim_daily ORDER BY 1",
    )
    .fetch_all(&pool)
    .await?;
    let expected = |number| (number, date(0), 82_800, vec![8, 9]);
    assert_eq!(days, [expected(1), expected(2)]);
    // 1.2345675 plus the number of the column in the seventh place, rounded half-up.
    let rounded = 1_234_568;
    for (number, table, column) in [
        (1, "sim_daily", "purchased_value"),
        (2, "sim_daily", "assembly_value"),
        (3, "sim_daily", "finished_value"),
        (4, "sim_daily", "stock_value"),
        (5, "sim_daily", "wip_value"),
        (6, "sim_daily", "transit_value"),
        (7, "sim_daily", "processing_value"),
        (1, "sim_site_daily", "stock_value"),
        (2, "sim_site_daily", "output_standard_cost"),
        (3, "sim_site_daily", "job_cost_at_standard"),
        (4, "sim_site_daily", "cause_scrap"),
        (5, "sim_site_daily", "shipped_value"),
    ] {
        let sql = format!("SELECT {column} FROM {table} WHERE policy_number = 1");
        let values: Vec<Decimal> = sqlx::query_scalar(AssertSqlSafe(sql))
            .fetch_one(&pool)
            .await?;
        assert_eq!(
            values,
            [Decimal::new(number, 1), Decimal::new(rounded, 6)],
            "{table} {column}"
        );
    }
    type Days = Vec<Option<i16>>;
    let lines: Vec<(Days, Days, Decimal)> =
        sqlx::query_as("SELECT days_late, open_days, quantity FROM sim_line_result")
            .fetch_all(&pool)
            .await?;
    let expected = (vec![Some(3), None], vec![None, Some(0)], 4.into());
    assert_eq!(lines, [expected.clone(), expected]);
    let costs: Vec<Option<Decimal>> =
        sqlx::query_scalar("SELECT standard_cost FROM sim_line_result ORDER BY policy_number")
            .fetch_all(&pool)
            .await?;
    let third = Decimal::ONE / Decimal::from(3);
    assert_eq!(costs, [None, Some(third)]);
    type Stock = (NaiveDate, Vec<i32>, Decimal, Vec<Decimal>, Vec<i32>);
    let stock: Stock = sqlx::query_as(
        "SELECT first_day, seconds, standard_cost, unit_seconds, empty_seconds
         FROM sim_item_daily WHERE policy_number = 2",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!((stock.0, stock.2), (date(0), third));
    assert_eq!(stock.1, [86_400, 82_800]);
    type Center = (
        Vec<i64>,
        Vec<i64>,
        Vec<i64>,
        Vec<Decimal>,
        Vec<i64>,
        Vec<i64>,
    );
    let center: Center = sqlx::query_as(
        "SELECT open_seconds, setup_seconds, run_seconds, standard_seconds, stop_seconds,
                stop_once_seconds
         FROM sim_center_daily WHERE policy_number = 2",
    )
    .fetch_one(&pool)
    .await?;
    let row = &result.charts.centers[1];
    assert_eq!(center.3, row.standard_seconds);
    let lists = [center.0, center.1, center.2, center.4, center.5];
    let expected = [
        vec![10, 20],
        vec![1, 2, 3, 4],
        vec![5, 6, 7, 8],
        vec![13, 14, 15, 16],
        vec![17, 18, 19, 20],
    ];
    assert_eq!(lists, expected);
    // Both trials of the first day come first. Nothing is rounded.
    assert_eq!(stock.3, result.charts.item_stock[1].unit_seconds);
    assert_eq!(stock.4, [0, 86_400, 5, 0]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_finished_run_keeps_its_results_until_it_is_deleted(pool: PgPool) -> TestResult {
    let result = with_charts(&pool).await?;
    let mut run = admit(&pool, &new_run()).await?;
    run.finish(&result, DONE).await?;
    let write_once = Some("SM001".to_owned());
    for table in TABLES {
        assert_eq!(
            count(&pool, table).await?,
            if table == "sim_result" { 4 } else { 2 }
        );
        let change = format!("UPDATE {table} SET policy_number = policy_number + 5");
        assert_eq!(refused(&pool, &change).await, write_once, "{change}");
        let delete = format!("DELETE FROM {table}");
        assert_eq!(refused(&pool, &delete).await, write_once, "{delete}");
        // Only a run in progress accepts rows.
        let columns: String = sqlx::query_scalar(
            "SELECT string_agg(attname, ', ' ORDER BY attnum) FROM pg_attribute
             WHERE attrelid = $1::regclass AND attnum > 1 AND attgenerated = '' AND NOT attisdropped
               AND attname <> 'policy_number'",
        )
        .bind(table)
        .fetch_one(&pool)
        .await?;
        let copy = format!(
            "INSERT INTO {table} (sim_run_id, policy_number, {columns})
             SELECT sim_run_id, policy_number + 5, {columns} FROM {table}"
        );
        assert_eq!(refused(&pool, &copy).await, write_once, "{copy}");
    }
    sqlx::query("DELETE FROM sim_run").execute(&pool).await?;
    assert_eq!(result_rows(&pool).await?, (0, 0));
    for table in TABLES {
        assert_eq!(count(&pool, table).await?, 0, "{table}");
    }
    Ok(())
}

// The settings have the names of the policies, and the state protects the results.
#[sqlx::test(migrations = "../../migrations")]
async fn nobody_can_change_a_finished_run(pool: PgPool) -> TestResult {
    let result = with_charts(&pool).await?;
    let mut run = admit(&pool, &new_run()).await?;
    let refuse = |change: &'static str| {
        let pool = pool.clone();
        async move {
            let sql = format!("UPDATE sim_run SET {change}");
            assert_eq!(
                refused(&pool, &sql).await,
                Some("SM002".to_owned()),
                "{sql}"
            );
        }
    };
    // A running run keeps what its start stored.
    refuse("settings = '{}'").await;
    refuse("trials_total = 5").await;
    run.finish(&result, DONE).await?;
    refuse("status = 'running', completed_at = NULL").await;
    refuse("status = 'failed', error_message = 'x'").await;
    refuse("settings = '{}'").await;
    refuse("trials_done = 1").await;
    refuse("warnings = '[]'").await;
    // An update without a change is no change of the run.
    sqlx::query("UPDATE sim_run SET status = status")
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM sim_run").execute(&pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn extra_days_are_a_number_or_absent(pool: PgPool) -> TestResult {
    let mut result = result(keys(&pool).await?);
    // The other trials have 0, as a run that ends with its counted days.
    result.cases[1].outcome.as_mut().unwrap()[0].extra_days = None;
    let mut run = admit(&pool, &new_run()).await?;
    run.finish(&result, DONE).await?;
    let days: Vec<Option<i32>> =
        sqlx::query_scalar("SELECT extra_days FROM sim_result ORDER BY policy_number, trial")
            .fetch_all(&pool)
            .await?;
    assert_eq!(days, [Some(0), Some(0), None, Some(0)]);
    sqlx::raw_sql("ALTER TABLE sim_result DISABLE TRIGGER USER")
        .execute(&pool)
        .await?;
    let sql = "UPDATE sim_result SET extra_days = -1";
    assert_eq!(refused(&pool, sql).await, Some("23514".to_owned()));
    Ok(())
}

// The request decides the end of the run, so nobody can withdraw it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_stored_request_to_cancel_stays(pool: PgPool) -> TestResult {
    let _run = admit(&pool, &new_run()).await?;
    sqlx::query("UPDATE sim_run SET cancel_requested_at = now()")
        .execute(&pool)
        .await?;
    for (change, code) in [
        ("cancel_requested_at = NULL", "SM002"),
        ("cancel_requested_at = now() + interval '1 day'", "SM002"),
        (
            "status = 'completed', completed_at = now(), cancel_requested_at = NULL",
            "SM002",
        ),
        (
            "status = 'failed', error_message = 'x', completed_at = now()",
            "23514",
        ),
    ] {
        let sql = format!("UPDATE sim_run SET {change}");
        assert_eq!(refused(&pool, &sql).await, Some(code.to_owned()), "{sql}");
    }
    sqlx::query("UPDATE sim_run SET status = 'canceled', completed_at = now()")
        .execute(&pool)
        .await?;
    let sql = "UPDATE sim_run SET cancel_requested_at = NULL";
    assert_eq!(refused(&pool, sql).await, Some("SM002".to_owned()));
    Ok(())
}

// Each document of an insert is in memory two times, here and in PostgreSQL.
#[sqlx::test(migrations = "../../migrations")]
async fn many_rows_with_one_trial_need_several_inserts(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut result = result(keys);
    for case in &mut result.cases {
        case.outcome.as_mut().expect("values").truncate(1);
    }
    let results = vec![LineResult::Shipped { days_late: 0 }];
    result.charts.lines = (0..12_000)
        .map(|_| line(keys, 1, results.clone()))
        .collect();
    sqlx::raw_sql(
        "CREATE TABLE insert_size (rows bigint);
         CREATE FUNCTION count_rows() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO insert_size SELECT count(*) FROM inserted;
             RETURN NULL;
         END $$;
         CREATE TRIGGER count_rows AFTER INSERT ON sim_line_result REFERENCING NEW TABLE AS inserted
         FOR EACH STATEMENT EXECUTE FUNCTION count_rows()",
    )
    .execute(&pool)
    .await?;
    let mut new = new_run();
    new.trials_total = 2;
    let mut run = admit(&pool, &new).await?;
    run.finish(&result, DONE).await?;
    let (rows, most): (i64, i64) =
        sqlx::query_as("SELECT sum(rows)::bigint, max(rows) FROM insert_size")
            .fetch_one(&pool)
            .await?;
    assert_eq!(rows, 12_000);
    // A row with one trial has about 500 bytes of JSON.
    assert!(most <= 10_000, "{most} rows in one insert");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn arrays_with_other_lengths_and_repeated_rows_are_refused(pool: PgPool) -> TestResult {
    let good = with_charts(&pool).await?;
    let mut run = admit(&pool, &new_run()).await?;
    let changes: [fn(&mut Charts); 19] = [
        |charts| charts.days[0].open_late_lines.push(1),
        |charts| charts.days[1].day = charts.days[0].day.succ_opt().unwrap_or_default(),
        |charts| charts.centers[0].policy_number = 2,
        |charts| charts.centers[0].work_center_id = ExtKey("W".into()),
        |charts| charts.centers[0].stop_seconds.push(1),
        |charts| charts.centers[0].open_seconds.push(1),
        |charts| charts.days[0].policy_number = 3,
        |charts| charts.lines[0].results.truncate(1),
        |charts| charts.lines[0].sales_order_line_id = ExtKey("first".into()),
        |charts| charts.item_stock[0].unit_seconds.clear(),
        |charts| charts.item_stock[0].seconds.clear(),
        |charts| charts.item_stock[0].seconds.push(1),
        |charts| charts.item_stock[0].seconds.truncate(1),
        |charts| charts.item_stock[0].policy_number = 2,
        |charts| charts.site_days[0].cause_scrap.push(Decimal::ONE),
        |charts| charts.site_days[0].site_location_id = ExtKey("here".into()),
        |charts| charts.site_days[0].policy_number = 2,
        |charts| charts.item_stock[0].empty_seconds.push(1),
        |charts| charts.item_stock[0].empty_seconds[0] = 86_401,
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut result = good.clone();
        change(&mut result.charts);
        let answer = run.finish(&result, DONE).await;
        // A policy can have another day. The second change breaks no rule of its own.
        if index == 1 {
            assert!(answer.is_ok(), "{answer:?}");
            run = loop {
                match admit(&pool, &new_run()).await {
                    Err(error) if error.is_run_in_progress() => {}
                    next => break next?,
                }
            };
        } else {
            assert!(
                answer.is_err_and(|error| error.is_invalid_result()),
                "{index}"
            );
        }
    }
    for (sql, code) in [
        ("sim_daily SET wip_value = '{}'", "23514"),
        ("sim_daily SET stock_value = NULL", "23502"),
        ("sim_site_daily SET shipped_value = '{1}'", "23514"),
        ("sim_site_daily SET stock_value = NULL", "23502"),
        ("sim_line_result SET open_days = '{1}'", "23514"),
        ("sim_item_daily SET seconds = '{}'", "23514"),
        ("sim_item_daily SET seconds = '{1,2,3}'", "23514"),
        ("sim_item_daily SET unit_seconds = '{}'", "23514"),
        ("sim_item_daily SET empty_seconds = '{1}'", "23514"),
        ("sim_center_daily SET open_seconds = '{1,2,3}'", "23514"),
        ("sim_center_daily SET run_seconds = '{}'", "23514"),
        ("sim_center_daily SET standard_seconds = '{1}'", "23514"),
        ("sim_late_reason SET reason = 'other'", "23514"),
        ("sim_late_reason SET item_id = NULL", "23514"),
        ("sim_late_reason SET late_lines = 1", "23514"),
        ("sim_late_line SET steps = '{}'", "23514"),
        ("sim_vendor_result SET on_time = '{1}'", "23514"),
    ] {
        let table = sql.split(' ').next().unwrap_or_default();
        let off = format!("ALTER TABLE {table} DISABLE TRIGGER {table}_write_guard");
        sqlx::query(AssertSqlSafe(off)).execute(&pool).await?;
        let code = Some(code.to_owned());
        assert_eq!(
            refused(&pool, &format!("UPDATE {sql}")).await,
            code,
            "{sql}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn many_trials_need_several_inserts(pool: PgPool) -> TestResult {
    const TRIALS: u32 = 1_000;
    let keys = keys(&pool).await?;
    let mut result = result(keys);
    for case in &mut result.cases {
        case.outcome = Ok((0..TRIALS).map(|_| trial(keys, 3)).collect());
    }
    let days = (0..TRIALS).map(|days| LineResult::Shipped {
        days_late: u16::try_from(days).unwrap_or_default(),
    });
    let days: Vec<_> = days.collect();
    result.charts.lines = (0..250).map(|_| line(keys, 1, days.clone())).collect();
    let mut new = new_run();
    new.trials_total = 2 * TRIALS;
    let mut run = admit(&pool, &new).await?;
    run.finish(&result, DONE).await?;
    let sum: Option<i64> = sqlx::query_scalar(
        "SELECT sum(days) FROM sim_line_result CROSS JOIN unnest(days_late) days",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(sum, Some(250 * 499_500));
    Ok(())
}
