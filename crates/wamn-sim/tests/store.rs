//! Stored rows, reads and the printed table.

mod common;

use common::{TestResult, keys, millionths, new_run, result, result_rows, trial};
use mrp_core::ExtKey;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::report::report;
use sim_core::result::TrialValues;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{
    Counters, ListOptions, RunSort, RunStatus, admit, format_run, list_runs, read_record, read_run,
};

const DONE: Counters = Counters {
    trials: 4,
    replans: 40,
    skipped_replans: 0,
    only_schedules: 0,
    open_replans: None,
};

#[sqlx::test(migrations = "../../migrations")]
async fn a_finished_run_reads_back_every_value(pool: PgPool) -> TestResult {
    let expected = result(keys(&pool).await?);
    let mut run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    run.finish(&expected, DONE).await?;

    let stored = read_run(&pool, id).await?;
    assert_eq!(stored.results.as_ref(), Some(&expected.cases));
    let record = &stored.record;
    let mut expected_settings = new_run().settings;
    expected_settings["sales_date"] = json!("promised");
    assert_eq!(record.settings, expected_settings);
    assert_eq!(record.status, RunStatus::Completed);
    assert_eq!((record.trials_done, record.trials_total), (4, 4));
    assert_eq!((record.replans_done, record.replans_total), (40, 40));
    assert!(record.completed_at >= Some(record.started_at));
    assert_eq!(record.error_message, None);
    assert_eq!(record.engine_version, env!("CARGO_PKG_VERSION"));

    // Run cost 50 / 4 = 12.5 against a standard cost of 10.
    type Cost = (
        i32,
        String,
        Decimal,
        Option<Decimal>,
        Option<Decimal>,
        Decimal,
        Decimal,
    );
    let costs: Vec<Cost> = sqlx::query_as(
        "SELECT policy_number, policy_name, units, run_cost, cost_difference, cause_lot_size, cause_parts_cost
         FROM sim_item_cost JOIN item ON item.id = item_id
         JOIN location ON location.id = sim_item_cost.site_location_id
         ORDER BY policy_number",
    )
    .fetch_all(&pool)
    .await?;
    let (one, six) = (millionths(1), millionths(6));
    let cost = Some(Decimal::new(125, 1));
    let more = Some(Decimal::new(25, 1));
    assert_eq!(
        costs,
        [
            (1, "base".into(), 4.into(), cost, more, one, six),
            (2, "combine 30".into(), 0.into(), None, None, one, six),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_from_before_a_value_does_not_have_it(pool: PgPool) -> TestResult {
    let mut expected = result(keys(&pool).await?);
    // The second policy stands for an old run.
    for trial in expected.cases[1].outcome.as_mut().expect("values") {
        trial.scrapped_value = None;
        trial.reduced_orders = None;
        trial.stop_open_hours = None;
        trial.work_centers[0].stop_open_hours = None;
    }
    let mut run = admit(&pool, &new_run()).await?;
    run.finish(&expected, DONE).await?;
    let stored = read_run(&pool, run.run_id()).await?;
    assert_eq!(stored.results.as_ref(), Some(&expected.cases));
    let text = format_run(&stored);
    let lines: Vec<_> = text
        .lines()
        .skip_while(|line| *line != "Lost units")
        .skip(1)
        .take(3)
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(
        lines,
        [
            "policy scrapped reduced orders",
            "base 1.00 (1.00 / 1.00 / 1.00) 28 (28 / 28 / 28)",
            "combine 30 - -"
        ],
        "{text}"
    );
    for change in [
        "scrapped_value = -0.000001",
        "reduced_orders = -1",
        "stop_open_hours = -0.000001",
    ] {
        let sql =
            format!("ALTER TABLE sim_result DISABLE TRIGGER USER; UPDATE sim_result SET {change}");
        let refused = sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(&pool).await;
        assert!(refused.is_err(), "{change}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_report_of_stored_rows_equals_the_report_of_the_result(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    // Seven places on both sides of zero. The column rounds as the report does.
    let odd = |value| TrialValues {
        setup_hours: Decimal::new(value, 7),
        cause_scrap: Decimal::new(-value, 7),
        ..trial(keys, 3)
    };
    let mut result = result(keys);
    result.item_costs.clear();
    for case in &mut result.cases {
        case.outcome = Ok(vec![odd(12_345_675), odd(12_345_665)]);
    }
    let mut run = admit(&pool, &new_run()).await?;
    run.finish(&result, DONE).await?;
    let stored = read_run(&pool, run.run_id()).await?;
    let cases = stored.results.ok_or("no results")?;
    assert_eq!(report(&cases), report(&result.cases));
    assert_eq!(cases[0].trials()[0].setup_hours, millionths(1_234_568));
    assert_eq!(cases[0].trials()[0].cause_scrap, millionths(-1_234_568));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn hours_of_a_work_center_are_stored_with_six_places(pool: PgPool) -> TestResult {
    let mut result = result(keys(&pool).await?);
    let third = Decimal::ONE / Decimal::from(3);
    let hours = &mut result.cases[0].outcome.as_mut().expect("values")[0].work_centers[0];
    (hours.setup_hours, hours.load_pct) = (third, Some(third));
    hours.run_hours = Decimal::new(6500, 2);
    let mut run = admit(&pool, &new_run()).await?;
    run.finish(&result, DONE).await?;
    let stored: String = sqlx::query_scalar(
        "SELECT work_centers::text FROM sim_result WHERE policy_number = 1 AND trial = 1",
    )
    .fetch_one(&pool)
    .await?;
    let stored: Value = serde_json::from_str(&stored)?;
    assert_eq!(stored[0]["setup_hours"], "0.333333");
    assert_eq!(stored[0]["load_pct"], "0.333333");
    assert_eq!(stored[0]["run_hours"], "65");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn many_item_costs_need_several_inserts(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let items: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO item (number, name, uom_type_id, stock_uom_id, type_id, status_id)
         SELECT 'many-' || n, 'many', uom_type_id, stock_uom_id, type_id, status_id
         FROM item CROSS JOIN generate_series(1, 5001) n WHERE id = $1 RETURNING id",
    )
    .bind(keys.item)
    .fetch_all(&pool)
    .await?;
    let mut result = result(keys);
    let template = result.item_costs[0].clone();
    result.item_costs = items
        .iter()
        .map(|item| {
            let mut cost = template.clone();
            cost.item_id = ExtKey(item.to_string());
            cost
        })
        .collect();
    let mut run = admit(&pool, &new_run()).await?;
    run.finish(&result, DONE).await?;
    assert_eq!(result_rows(&pool).await?, (4, 5001));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_list_has_pages_an_order_and_a_state_filter(pool: PgPool) -> TestResult {
    let all = ListOptions {
        status: None,
        sort: RunSort::StartedAt,
        descending: true,
        limit: 10,
        offset: 0,
    };
    assert_eq!(list_runs(&pool, &all).await?.total, 0);
    let mut failed = Vec::new();
    for message in ["no stock", "no route"] {
        let mut run = admit(&pool, &new_run()).await?;
        run.fail(message, Counters::default()).await?;
        failed.push(run.run_id());
    }
    let last = admit(&pool, &new_run()).await?;
    let running = last.run_id();
    let read = async |options: ListOptions| {
        let list = list_runs(&pool, &options).await?;
        let ids: Vec<_> = list.runs.iter().map(|run| run.id).collect();
        Ok::<_, wamn_sim::Error>((list.total, ids))
    };
    assert_eq!(read(all).await?, (3, vec![running, failed[1], failed[0]]));
    let page = |descending, limit, offset, status| ListOptions {
        status,
        sort: RunSort::StartedAt,
        descending,
        limit,
        offset,
    };
    assert_eq!(
        read(page(false, 2, 1, None)).await?,
        (3, vec![failed[1], running])
    );
    assert_eq!(read(page(true, 2, 3, None)).await?, (3, vec![]));
    assert_eq!(
        read(page(true, 1, 0, Some(RunStatus::Failed))).await?,
        (2, vec![failed[1]])
    );
    assert_eq!(
        read(page(true, 5, 0, Some(RunStatus::Completed))).await?,
        (0, vec![])
    );
    // The newest run comes first inside each state, for both directions.
    for (descending, ids) in [
        (false, [failed[1], failed[0], running]),
        (true, [running, failed[1], failed[0]]),
    ] {
        let by_state = ListOptions {
            sort: RunSort::Status,
            descending,
            ..all
        };
        assert_eq!(read(by_state).await?, (3, ids.to_vec()));
    }
    let list = list_runs(&pool, &all).await?;
    let record = &list.runs[1];
    assert_eq!(record.error_message.as_deref(), Some("no route"));
    assert_eq!((record.note(), record.seed()), (Some("invented"), Some(7)));
    assert_eq!(record.policy_names(), ["base", "combine 30"]);

    let stored = read_run(&pool, running).await?;
    assert_eq!(stored.results, None);
    let missing = read_run(&pool, Uuid::nil()).await;
    assert!(missing.is_err_and(|error| error.is_unknown_run()));
    assert_eq!(read_record(&pool, running).await?, stored.record);
    let missing = read_record(&pool, Uuid::nil()).await;
    assert!(missing.is_err_and(|error| error.is_unknown_run()));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_shows_what_its_policies_change(pool: PgPool) -> TestResult {
    let policy = |name: &str, combine_days: Value, max_days_early: i32| {
        json!({"name": name, "combine_days": combine_days, "max_days_early": max_days_early,
               "replan_days": 1})
    };
    let mut new = new_run();
    new.settings = json!({"policies": [
        policy("base", json!(7), 0),
        policy("item", json!("item"), 0),
        policy("same", json!(7), 0),
        policy("both", json!(30), -1),
    ]});
    let run = admit(&pool, &new).await?;
    let record = read_run(&pool, run.run_id()).await?.record;
    assert_eq!(
        json!(record.policy_changes()),
        json!([{}, {"combine_days": "item"}, {}, {"combine_days": 30, "max_days_early": -1}])
    );
    assert_eq!(
        json!(record.varied()),
        json!(["combine_days", "max_days_early"])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn equal_decimals_with_other_places_are_not_a_change(pool: PgPool) -> TestResult {
    let policy = |name: &str, limit: Value| json!({"name": name, "capacity_limit_pct": limit});
    let mut new = new_run();
    new.settings = json!({"policies": [
        policy("base", json!("90.0")),
        policy("same", json!("90")),
        policy("other", json!("90.5")),
        policy("off", Value::Null),
    ]});
    let run = admit(&pool, &new).await?;
    let mut record = read_run(&pool, run.run_id()).await?.record;
    assert_eq!(
        json!(record.policy_changes()),
        json!([{}, {}, {"capacity_limit_pct": "90.5"}, {"capacity_limit_pct": null}])
    );
    let policies = record.settings["policies"].as_array_mut();
    policies.ok_or("no policies")?.truncate(2);
    assert!(record.varied().is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_table_has_one_line_for_each_policy(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut run = admit(&pool, &new_run()).await?;
    let running = format_run(&read_run(&pool, run.run_id()).await?);
    assert_eq!(
        running,
        format!(
            "Simulation run {}  status running  trials 0 of 4  schedules 0 of 40\n\
             Orders: live\nStock: live\n",
            run.run_id()
        )
    );
    let warnings = vec!["The source ends".to_owned(), "No hours booked".to_owned()];
    run.start_calculation(&warnings.into()).await?;
    run.finish(&result(keys), DONE).await?;
    let stored = read_run(&pool, run.run_id()).await?;
    let text = format_run(&stored);
    let warnings: Vec<_> = text.lines().skip(3).take(3).collect();
    assert_eq!(
        warnings[..2],
        ["Warning: The source ends", "Warning: No hours booked"]
    );
    assert!(warnings[2].starts_with("Values: mean"), "{text}");
    // Missed lines 10 and 1: mean 5.5, ranks 1, 1 and 10.
    let sales = "
Sales lines
policy                          due             on time           missed      shipped late    not shipped
base        100 (100 / 100 / 100)  94.5 (90 / 90 / 99)  5.5 (1 / 1 / 10)  4.5 (0 / 0 / 9)  1 (1 / 1 / 1)
combine 30  100 (100 / 100 / 100)      97 (95 / 95 / 99)       3 (1 / 1 / 5)    2 (0 / 0 / 4)  1 (1 / 1 / 1)
";
    let words = |text: &str| {
        text.lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(words(&text).contains(&words(sales)), "{text}");
    let compared = "
Trials better / equal / worse than policy base
policy missed lines lines on time not shipped average days late stock value setup hours
combine 30 1 / 1 / 0 1 / 1 / 0 0 / 2 / 0 0 / 1 / 1 0 / 2 / 0 0 / 2 / 0

Mean difference (10 % / 90 %) from policy base
policy missed lines lines on time not shipped average days late stock value setup hours
combine 30 -2.5 (-5 / 0) 2.5 (0 / 5) 0 (0 / 0) 0.2 (0 / 0.4) 0 (0 / 0) 0 (0 / 0)";
    assert!(words(&text).ends_with(compared), "{text}");
    // The columns are aligned: all lines of a group have the same length.
    let group: Vec<_> = text
        .lines()
        .skip_while(|line| *line != "Hours")
        .skip(1)
        .take(3)
        .map(|line| line.chars().count())
        .collect();
    assert_eq!(group, [group[0]; 3], "{text}");

    let mut single = stored;
    for case in single.results.iter_mut().flatten() {
        case.outcome.as_mut().expect("values").truncate(1);
    }
    let text = format_run(&single);
    assert!(words(&text).contains("\nbase 100 90 10 9 1\n"), "{text}");
    assert!(!text.contains('(') && !text.contains("better"), "{text}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_schema_refuses_contradictory_rows(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut run = admit(&pool, &new_run()).await?;
    run.finish(&result(keys), DONE).await?;
    // The guards against a change of a finished run would answer before the rules.
    for table in ["sim_run", "sim_result", "sim_item_cost"] {
        let sql = format!("ALTER TABLE {table} DISABLE TRIGGER USER");
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&pool).await?;
    }
    for change in [
        "sim_result SET lines_on_time = lines_on_time + 1",
        "sim_result SET lines_due = 0, lines_on_time = -lines_late - 1",
        "sim_result SET average_age_not_shipped = NULL",
        "sim_result SET trial = 0",
        "sim_item_cost SET run_cost = NULL WHERE units > 0",
        "sim_item_cost SET units = -1 WHERE units > 0",
        "sim_run SET status = 'running'",
        "sim_run SET status = 'failed'",
        "sim_run SET status = 'other'",
        "sim_run SET trials_done = 5",
        "sim_run SET replans_done = 41",
        "sim_run SET settings = '[]'",
        "sim_run SET warnings = '{}'",
    ] {
        let error = sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE {change}")))
            .execute(&pool)
            .await
            .expect_err(change);
        let code = error.as_database_error().and_then(|db| db.code());
        assert_eq!(code.as_deref(), Some("23514"), "{change}");
    }
    // A run takes its results with it.
    sqlx::query("DELETE FROM sim_run").execute(&pool).await?;
    assert_eq!(result_rows(&pool).await?, (0, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn report_checks_the_trial_count_before_loading_values(pool: PgPool) -> TestResult {
    let expected = result(keys(&pool).await?);
    let mut run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    run.finish(&expected, DONE).await?;
    assert_eq!(read_run(&pool, id).await?.results, Some(expected.cases));
    // The view has only IDs. A read of the values would fail.
    sqlx::raw_sql("ALTER TABLE sim_result RENAME TO original_results;
        CREATE VIEW sim_result AS SELECT id AS sim_run_id FROM sim_run CROSS JOIN generate_series(1,500001)")
        .execute(&pool).await?;
    let error = read_run(&pool, id).await.err().ok_or("large report")?;
    assert_eq!(json!(error.metric_faults())[0]["code"], "too_many_rows");
    Ok(())
}
