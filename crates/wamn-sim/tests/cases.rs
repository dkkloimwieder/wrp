//! Policies in several conditions: what a run stores, shows and protects.

mod common;
#[path = "common/matrix.rs"]
mod matrix;

use std::collections::{BTreeMap, BTreeSet};

use chrono::TimeDelta;
use common::{TestResult, keys, new_run, result, result_rows};
use matrix::{matrix_result, matrix_run};
use rust_decimal::Decimal;
use serde_json::json;
use sim_core::item_check::ItemCheckRow;
use sqlx::{AssertSqlSafe, PgPool};
use wamn_sim::{
    Counters, ItemCheckRequest, ListOptions, RunSort, RunStatus, StartFacts, admit, format_run,
    list_runs, read_center_check, read_item_check, read_record, read_run,
};

const DONE: Counters = Counters {
    trials: 8,
    replans: 80,
    skipped_replans: 0,
    only_schedules: 0,
    open_replans: None,
};

const PATH: &str = "item_settings.safety_stock_days";

/// Runs a statement and returns the number of its rows or the code of its error.
async fn change(pool: &PgPool, sql: &str) -> Result<u64, String> {
    let done = sqlx::query(AssertSqlSafe(sql)).execute(pool).await;
    done.map(|done| done.rows_affected()).map_err(|error| {
        let code = error.as_database_error().and_then(|db| db.code());
        code.map_or_else(|| error.to_string(), String::from)
    })
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_case_keeps_the_results_of_the_others(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut run = admit(&pool, &matrix_run()).await?;
    let expected = matrix_result(result(keys));
    run.finish(&expected, DONE).await?;
    let stored = read_run(&pool, run.run_id()).await?;
    assert_eq!(stored.record.status, RunStatus::Completed);
    assert_eq!(stored.record.failed_cases, 1);
    let mut cases = expected.cases.clone();
    // A person knows the number of the item, not its key.
    let message = "trial 3, plan of 2026-01-06: no lot for test-gear\n   0: frame";
    cases[3].outcome = Err(message.into());
    assert_eq!(stored.results.as_ref(), Some(&cases));
    assert_eq!(result_rows(&pool).await?, (6, 3));

    let options = ListOptions {
        status: None,
        sort: RunSort::StartedAt,
        descending: true,
        limit: 10,
        offset: 0,
    };
    let list = list_runs(&pool, &options).await?;
    assert_eq!(list.runs[0].failed_cases, 1);

    for table in ["sim_item_cost", "sim_result"] {
        let sql = format!(
            "SELECT DISTINCT policy_number, condition_number, condition_name FROM {table}
             ORDER BY 1, 2"
        );
        let rows: Vec<(i32, i32, String)> =
            sqlx::query_as(AssertSqlSafe(sql)).fetch_all(&pool).await?;
        let row = |policy, condition, name: &str| (policy, condition, name.to_owned());
        let expected = [row(1, 1, "today"), row(1, 2, "slow"), row(2, 1, "today")];
        assert_eq!(rows, expected, "{table}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_policy_has_no_recorded_items_to_check(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut result = matrix_result(result(keys));
    let cost = result.item_costs[0].clone();
    result.charts.item_checks.push(ItemCheckRow {
        policy_number: 1,
        condition_number: 1,
        item_id: cost.item_id,
        site_location_id: cost.site_location_id,
        made: true,
        standard_cost: Decimal::ONE,
        stock_qty: Decimal::ONE,
        untouched_qty: Decimal::ZERO,
        waiting_days: 0,
        orders: 10,
        order_qty: Decimal::TEN,
        setup_seconds: 0,
        setup_cost: Decimal::ZERO,
        late_deliveries: 0,
        delaying_deliveries: 0,
        planned_qty: Decimal::ZERO,
        changed_qty: Decimal::ZERO,
        daily_demand: Decimal::ZERO,
        late_days_p90: 0,
        delivery_days_late_p90: 0,
    });
    let mut run = admit(&pool, &matrix_run()).await?;
    run.finish(&result, DONE).await?;
    // Only the second policy fails, and only in the second condition.
    for (policy, condition, recorded) in [(1, 1, true), (2, 1, true), (2, 2, false)] {
        let request = ItemCheckRequest {
            policy,
            condition,
            limit: 10,
            ..ItemCheckRequest::default()
        };
        let items = read_item_check(&pool, run.run_id(), &request).await?;
        assert_eq!(items["recorded"], recorded, "{policy} {condition}");
        let centers = read_center_check(&pool, run.run_id(), (policy, condition)).await?;
        assert_eq!(centers["recorded"], recorded, "{policy} {condition}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_null_character_in_a_message_loses_no_results(pool: PgPool) -> TestResult {
    let mut run = admit(&pool, &matrix_run()).await?;
    let mut result = matrix_result(result(keys(&pool).await?));
    result.cases[3].outcome = Err("no lot\0for the job".into());
    run.finish(&result, DONE).await?;
    let stored = read_run(&pool, run.run_id()).await?;
    let cases = stored.results.ok_or("results")?;
    assert_eq!(cases[3].outcome, Err("no lot\u{fffd}for the job".into()));
    assert_eq!(result_rows(&pool).await?, (6, 3));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_result_with_other_conditions_is_refused(pool: PgPool) -> TestResult {
    let good = matrix_result(result(keys(&pool).await?));
    let mut exchanged = good.clone();
    exchanged.cases.swap(0, 1);
    let mut missing = good.clone();
    missing.cases.pop();
    let mut short = good.clone();
    short.cases[1].outcome.as_mut().expect("values").pop();
    for wrong in [exchanged, missing, short] {
        let mut run = admit(&pool, &matrix_run()).await?;
        let error = run.finish(&wrong, DONE).await.expect_err("another extent");
        assert!(error.is_invalid_result(), "{error}");
        assert_eq!(result_rows(&pool).await?, (0, 0));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_record_tells_the_conditions_and_their_differences(pool: PgPool) -> TestResult {
    let mut new = matrix_run();
    new.settings["generated_from"] = json!({"left_out": 2, "vary": []});
    let mut run = admit(&pool, &new).await?;
    let record = read_record(&pool, run.run_id()).await?;
    let conditions = record.conditions();
    let names: Vec<_> = conditions.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(names, ["today", "slow"]);
    assert!(conditions[0].settings.is_empty());
    assert_eq!(conditions[1].event_variants["run_time_pct"], 1);
    let slow = json!({"percent": "20"});
    let expected = BTreeMap::from([("supplier_lead_time_days".to_owned(), slow)]);
    assert_eq!(record.condition_changes(), [BTreeMap::new(), expected]);
    let varied = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
    let expected: BTreeSet<String> = varied(&["supplier_lead_time_days"]);
    assert_eq!(record.varied_conditions(), expected);
    assert_eq!(record.varied(), varied(&[PATH]));
    assert_eq!(record.left_out(), 2);
    run.fail("stop", Counters::default()).await?;

    // Two variants of an event make two conditions of the same entry.
    let mut new = matrix_run();
    new.settings["conditions"] = json!([{"name": "today"}]);
    let row = |name: &str, variant: u32| json!({"name": name, "condition": 1, "event_variants": {"run_time_pct": variant}});
    new.settings["condition_matrix"] = json!([row("a", 1), row("b", 2)]);
    let run = admit(&pool, &new).await?;
    let record = read_record(&pool, run.run_id()).await?;
    let expected: BTreeSet<String> = varied(&["event_variants.run_time_pct"]);
    assert_eq!(record.varied_conditions(), expected);
    assert_eq!(
        record.condition_changes(),
        [BTreeMap::new(), BTreeMap::new()]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_from_before_the_cases_has_one_condition(pool: PgPool) -> TestResult {
    let expected = result(keys(&pool).await?);
    let mut run = admit(&pool, &new_run()).await?;
    run.finish(&expected, Counters::default()).await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_case DISABLE TRIGGER USER; DELETE FROM sim_case;
         ALTER TABLE sim_case ENABLE TRIGGER USER",
    )
    .execute(&pool)
    .await?;
    let stored = read_run(&pool, run.run_id()).await?;
    assert_eq!(stored.results, Some(expected.cases));
    assert_eq!(stored.record.conditions().len(), 1);
    assert_eq!(stored.record.conditions()[0].name, "stored data");
    assert!(stored.record.varied_conditions().is_empty());
    assert_eq!(stored.record.left_out(), 0);
    assert_eq!(stored.record.failed_cases, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_case_is_written_once_and_only_for_a_running_run(pool: PgPool) -> TestResult {
    let mut run = admit(&pool, &matrix_run()).await?;
    let id = run.run_id();
    let insert = |policy: u32, rest: &str| {
        format!("INSERT INTO sim_case SELECT id, {policy}, {rest} FROM sim_run")
    };
    for wrong in [
        "1, 'failed', NULL, '[]'",
        "1, 'completed', 'x', '[]'",
        "1, 'stopped', NULL, '[]'",
        "1, 'completed', NULL, '{}'",
        "0, 'completed', NULL, '[]'",
    ] {
        assert_eq!(
            change(&pool, &insert(8, wrong)).await,
            Err("23514".into()),
            "{wrong}"
        );
    }
    let good = "1, 'completed', NULL, '[]'";
    assert_eq!(change(&pool, &insert(8, good)).await, Ok(1));
    let refused = [
        "UPDATE sim_case SET item_changes = '[1]'",
        "DELETE FROM sim_case",
    ];
    for sql in refused {
        assert_eq!(change(&pool, sql).await, Err("SM001".into()), "{sql}");
    }
    run.finish(&matrix_result(result(keys(&pool).await?)), DONE)
        .await?;
    for sql in refused
        .map(str::to_owned)
        .into_iter()
        .chain([insert(9, good)])
    {
        assert_eq!(change(&pool, &sql).await, Err("SM001".into()), "{sql}");
    }
    assert_eq!(change(&pool, "DELETE FROM sim_run").await, Ok(1));
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM sim_case WHERE sim_run_id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(left, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_a_running_run_takes_its_speed_and_its_start_data(pool: PgPool) -> TestResult {
    let mut run = admit(&pool, &new_run()).await?;
    let changes = [
        "calculation_started_at = now()",
        "seconds_per_replan = 0.25",
        r#"start_data = '{"stock": "a"}'"#,
    ];
    for assignment in changes {
        let sql = format!("UPDATE sim_run SET {assignment}");
        assert_eq!(change(&pool, &sql).await, Ok(1), "{assignment}");
    }
    let record = read_record(&pool, run.run_id()).await?;
    assert!(record.calculation_started_at.is_some());
    assert_eq!(record.seconds_per_replan, Some(Decimal::new(25, 2)));
    assert_eq!(record.start_data, Some(json!({"stock": "a"})));
    for wrong in ["seconds_per_replan = 0", "start_data = '[]'"] {
        let sql = format!("UPDATE sim_run SET {wrong}");
        assert!(change(&pool, &sql).await.is_err(), "{wrong}");
    }
    run.finish(&result(keys(&pool).await?), Counters::default())
        .await?;
    // The same value is not a change.
    let others = [
        "calculation_started_at = NULL",
        "seconds_per_replan = 7",
        "start_data = '{}'",
    ];
    for assignment in others {
        let sql = format!("UPDATE sim_run SET {assignment}");
        assert!(change(&pool, &sql).await.is_err(), "{assignment}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_speed_counts_from_the_end_of_the_start_data(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut run = admit(&pool, &new_run()).await?;
    let before = read_record(&pool, run.run_id()).await?;
    assert_eq!(
        (before.calculation_started_at, before.start_data),
        (None, None)
    );
    let facts = StartFacts {
        warnings: vec!["The source ends".into()],
        start_data: Some(json!({"stock": "a"})),
    };
    // The read of the start data takes much longer than the calculation.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!run.start_calculation(&facts).await?);
    let during = read_record(&pool, run.run_id()).await?;
    assert!(during.calculation_started_at > Some(during.started_at));
    assert_eq!(during.start_data, facts.start_data);
    assert_eq!(during.warnings, Some(facts.warnings));
    assert_eq!(during.seconds_per_replan, None);
    // The speed until now is there before the end, without the plans that nobody made.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let early = Counters {
        trials: 1,
        replans: 10,
        skipped_replans: 8,
        only_schedules: 0,
        open_replans: Some(6),
    };
    run.save_progress(early).await?;
    let stored = read_record(&pool, run.run_id()).await?;
    assert_eq!(stored.open_replans, Some(6));
    let each = stored.seconds_per_replan;
    assert!(each >= Some(Decimal::new(25, 3)), "{each:?}");
    let done = Counters {
        trials: 4,
        replans: 40,
        skipped_replans: 0,
        only_schedules: 0,
        open_replans: None,
    };
    run.finish(&result(keys), done).await?;
    let after = read_record(&pool, run.run_id()).await?;
    assert_eq!(after.open_replans, None);
    let read = after.calculation_started_at.ok_or("start")? - after.started_at;
    let total = after.seconds_per_replan.ok_or("speed")? * Decimal::from(40);
    assert!(total > Decimal::ZERO);
    assert!(total < Decimal::new(read.num_milliseconds(), 3), "{total}");

    // Nobody calculated the skipped replans, so they have no part in the speed.
    for (skipped_replans, known) in [(38, true), (40, false)] {
        let mut run = admit(&pool, &new_run()).await?;
        run.start_calculation(&StartFacts::from(Vec::new())).await?;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let done = Counters {
            skipped_replans,
            ..done
        };
        run.finish(&result(keys), done).await?;
        let end = read_record(&pool, run.run_id()).await?;
        assert_eq!(
            (end.replans_done, end.seconds_per_replan.is_some()),
            (40, known)
        );
        if let Some(each) = end.seconds_per_replan {
            // Two replans need the 50 milliseconds.
            assert!(each >= Decimal::new(25, 3), "{each}");
        }
    }

    // Nine of the ten schedules had no MRP run, so they are 1 + 9 * 0.4 = 4.6 units.
    let mut run = admit(&pool, &new_run()).await?;
    run.start_calculation(&StartFacts::from(Vec::new())).await?;
    tokio::time::sleep(std::time::Duration::from_millis(460)).await;
    let mixed = Counters {
        replans: 10,
        only_schedules: 9,
        ..done
    };
    run.finish(&result(keys), mixed).await?;
    let each = read_record(&pool, run.run_id()).await?.seconds_per_replan;
    let each = each.ok_or("speed")?;
    assert!(each >= Decimal::new(100, 3), "{each}");

    // Without a replan or without results, nobody knows a speed.
    let mut run = admit(&pool, &new_run()).await?;
    run.start_calculation(&StartFacts::from(Vec::new())).await?;
    run.finish(&result(keys), Counters::default()).await?;
    assert_eq!(
        read_record(&pool, run.run_id()).await?.seconds_per_replan,
        None
    );
    let mut run = admit(&pool, &new_run()).await?;
    run.start_calculation(&StartFacts::from(Vec::new())).await?;
    run.fail("no lot", done).await?;
    assert_eq!(
        read_record(&pool, run.run_id()).await?.seconds_per_replan,
        None
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_rest_time_needs_a_run_that_makes_progress(pool: PgPool) -> TestResult {
    let mut run = admit(&pool, &matrix_run()).await?;
    run.start_calculation(&StartFacts::from(Vec::new())).await?;
    let mut record = read_record(&pool, run.run_id()).await?;
    let started = record.calculation_started_at.ok_or("start")?;
    let now = started + TimeDelta::seconds(10);
    record.settings["threads"] = json!(4);
    record.heartbeat_at = now;
    // Four of the eight trials ended, one for each thread.
    record.trials_done = 4;
    record.open_replans = Some(20);
    record.seconds_per_replan = Some(Decimal::new(5, 1));
    assert_eq!(record.remaining_seconds(now), Some(10));
    // A part of a second counts as a whole one, so an open replan never gives 0.
    let mut last = record.clone();
    last.open_replans = Some(1);
    last.seconds_per_replan = Some(Decimal::new(1, 9));
    assert_eq!(last.remaining_seconds(now), Some(1));
    // With fewer trials than threads, all of them must end.
    let mut few = record.clone();
    few.settings["threads"] = json!(9);
    few.trials_done = 7;
    assert_eq!(few.remaining_seconds(now), None);
    (few.trials_done, few.open_replans) = (8, Some(0));
    assert_eq!(few.remaining_seconds(now), Some(0));

    // A trial can end without all of its possible plans. Before the threads ended one
    // each, nobody knows how many the others leave out.
    let mut early = record.clone();
    early.trials_done = 3;
    let mut skipped = record.clone();
    skipped.seconds_per_replan = None;
    let mut canceled = record.clone();
    canceled.cancel_requested_at = Some(now);
    let mut ended = record.clone();
    ended.status = RunStatus::Completed;
    let mut reading = record.clone();
    reading.open_replans = None;
    for other in [early, skipped, canceled, ended, reading] {
        assert_eq!(other.remaining_seconds(now), None, "{other:?}");
    }
    let quiet = |seconds| record.remaining_seconds(now + TimeDelta::seconds(seconds));
    assert_eq!((quiet(60), quiet(61)), (Some(10), None));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_command_shows_conditions_failures_and_changed_items(pool: PgPool) -> TestResult {
    let mut run = admit(&pool, &matrix_run()).await?;
    run.finish(&matrix_result(result(keys(&pool).await?)), DONE)
        .await?;
    let text = format_run(&read_run(&pool, run.run_id()).await?);
    let lines: Vec<String> = text
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    for expected in [
        "Failed: more stock / slow: trial 3, plan of 2026-01-06: no lot for test-gear",
        "Changed item settings",
        "more stock / today Safety stock in days purchased items 3 2 0 0 18.4",
        "Trials better / equal / worse than policy base in the same condition",
        "more stock / today 1 / 1 / 0 1 / 1 / 0 0 / 2 / 0 0 / 1 / 1 0 / 2 / 0 0 / 2 / 0",
        "Mean difference (10 % / 90 %) from policy base in the same condition",
    ] {
        assert!(
            lines.iter().any(|line| line == expected),
            "{expected}\n{text}"
        );
    }
    assert!(lines.iter().any(|line| line.starts_with("base / slow 100")));
    // The stack of the failure stays in the database.
    assert!(!text.contains("frame"), "{text}");
    Ok(())
}
