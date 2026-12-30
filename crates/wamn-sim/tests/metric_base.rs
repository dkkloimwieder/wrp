//! Metrics of a stored run beside a base in the same run: values, null rules, faults and limits.

#![expect(clippy::expect_used, reason = "a failed step stops the test")]

#[path = "common/chart_run.rs"]
#[expect(dead_code, reason = "tests/metric.rs also uses the other records")]
mod chart_run;

use chart_run::{ChartRun, TestResult, store};
use mrp_core::fixture::day;
use serde_json::{Value, json};
use sim_core::report::report;
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use wamn_sim::metric::{
    DifferenceType, Dimension, METRICS, MetricRequest, MetricUnit, list_metrics, read_metrics,
};

fn words(text: &str) -> Vec<String> {
    let words = text.split(',').filter(|word| !word.is_empty());
    words.map(str::to_owned).collect()
}

/// A request for one shown policy with the other one as its base.
fn request(metrics: &str, by: &str, statistics: &str, shown: u32, base: u32) -> MetricRequest {
    let mut request = MetricRequest {
        metrics: words(metrics),
        by: words(by),
        statistics: (!statistics.is_empty()).then(|| words(statistics)),
        base_policy: Some(base),
        limit: 1_000,
        ..MetricRequest::default()
    };
    request.filters.policy = Some([shown].into());
    request
}

fn of_statistics(mut request: MetricRequest) -> MetricRequest {
    request.difference = Some(DifferenceType::OfStatistics);
    request
}

async fn read(pool: &PgPool, run: Uuid, request: &MetricRequest) -> TestResult<Value> {
    Ok(json!(read_metrics(pool, run, request).await?))
}

/// Returns the four parts of one metric in a row.
fn parts(row: &Value, metric: &str) -> [Value; 4] {
    ["values", "base", "difference", "percent"].map(|part| row[part][metric].clone())
}

/// Changes the stored rows of a finished run.
async fn change(pool: &PgPool, table: &str, sql: &str) -> TestResult {
    let sql = format!(
        "ALTER TABLE {table} DISABLE TRIGGER USER; {sql}; ALTER TABLE {table} ENABLE TRIGGER USER"
    );
    sqlx::raw_sql(AssertSqlSafe(sql)).execute(pool).await?;
    Ok(())
}

async fn faults(pool: &PgPool, run: Uuid, request: &MetricRequest) -> Value {
    let error = read_metrics(pool, run, request).await.expect_err("a fault");
    assert!(error.is_invalid_metric_request(), "{error}");
    json!(error.metric_faults())
}

#[sqlx::test(migrations = "../../migrations")]
async fn both_types_of_difference_have_their_own_numbers(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    change(
        &pool,
        "sim_daily",
        "UPDATE sim_daily SET stock_value = CASE policy_number
             WHEN 2 THEN '{410000,420000,430000,440000,450000}'::numeric[]
             ELSE '{430000,410000,420000,420000,440000}' END",
    )
    .await?;
    let statistics = "mean,min,p10,p25,p90,max,count";
    let mut stock = request("stock_value", "day", statistics, 2, 1);
    stock.limit = 1;
    let answer = read(&pool, run, &stock).await?;
    assert_eq!(answer["total"], 3);
    assert_eq!(
        answer["base"],
        json!({"policy": {"value": 1, "label": "base"}, "condition": null,
               "difference": "by_trial", "trials": 5})
    );
    assert_eq!(
        answer["metrics"],
        json!([{"key": "stock_value", "label": "Stock value", "unit": "money", "better": "lower",
                "date_basis": "calendar_day", "difference_unit": "money"}])
    );
    let shown = json!({"mean": "430000", "min": "410000", "p10": "410000", "p25": "420000",
                       "p90": "450000", "max": "450000", "count": 5});
    let base = json!({"mean": "424000", "min": "410000", "p10": "410000", "p25": "420000",
                      "p90": "440000", "max": "440000", "count": 5});
    assert_eq!(answer["rows"][0]["by"], json!({"day": day(0)}));
    assert_eq!(
        parts(&answer["rows"][0], "stock_value"),
        [
            shown.clone(),
            base.clone(),
            // -20000, 10000, 10000, 20000 and 10000.
            json!({"mean": "6000", "min": "-20000", "p10": "-20000", "p25": "10000",
                   "p90": "20000", "max": "20000", "count": 5}),
            json!({"mean": "1.415094", "min": "-4.716981", "p10": "-4.716981", "p25": "2.358491",
                   "p90": "4.716981", "max": "4.716981"}),
        ]
    );
    let answer = read(&pool, run, &of_statistics(stock.clone())).await?;
    assert_eq!(answer["base"]["difference"], "of_statistics");
    assert_eq!(
        parts(&answer["rows"][0], "stock_value"),
        [
            shown,
            base,
            json!({"mean": "6000", "min": "0", "p10": "0", "p25": "0", "p90": "10000",
                   "max": "10000"}),
            json!({"mean": "1.415094", "min": "0", "p10": "0", "p25": "0", "p90": "2.272727",
                   "max": "2.272727"}),
        ]
    );

    // A filter for trials applies to both sides.
    stock.filters.trial = Some([1, 2].into());
    let answer = read(&pool, run, &stock).await?;
    assert_eq!(answer["base"]["trials"], 2);
    assert_eq!(
        answer["rows"][0]["difference"]["stock_value"]["mean"],
        "-5000"
    );
    // A row of a trial has only the difference of this trial.
    let trials = request("stock_value", "day,trial", "", 2, 1);
    let answer = read(&pool, run, &trials).await?;
    assert_eq!(answer["total"], 15);
    assert_eq!(
        parts(&answer["rows"][0], "stock_value"),
        [
            json!({"value": "410000"}),
            json!({"value": "430000"}),
            json!({"value": "-20000"}),
            json!({"value": "-4.651163"}),
        ]
    );
    // Without a base, a row and the answer have none of the new values.
    let mut plain = trials;
    plain.base_policy = None;
    let answer = read(&pool, run, &plain).await?;
    assert_eq!(answer["base"], Value::Null);
    assert_eq!(answer["metrics"][0]["difference_unit"], Value::Null);
    let keys = answer["rows"][0].as_object().ok_or("row")?.keys();
    assert_eq!(keys.collect::<Vec<_>>(), ["by", "values"]);
    Ok(())
}

// If every line is on time, the trial has no average, but in a difference it counts as 0 days.
#[sqlx::test(migrations = "../../migrations")]
async fn a_trial_with_all_lines_on_time_counts_as_zero_days(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    change(
        &pool,
        "sim_line_result",
        "UPDATE sim_line_result SET open_days = '{NULL,NULL,NULL,NULL,NULL}',
             days_late = CASE policy_number WHEN 2 THEN '{0,2,3,0,0}'::smallint[]
                                            ELSE '{4,0,5,0,0}' END",
    )
    .await?;
    let mut late = request("average_days_late", "line", "mean,count", 2, 1);
    late.filters.trial = Some([1, 2, 3].into());
    late.limit = 1;
    let answer = read(&pool, chart.run, &late).await?;
    let (shown, base) = (
        json!({"mean": "2.5", "count": 2}),
        json!({"mean": "4.5", "count": 2}),
    );
    // -4, 2 and -2. The mean of the base with its 0 is 3.
    assert_eq!(
        parts(&answer["rows"][0], "average_days_late"),
        [
            shown.clone(),
            base.clone(),
            json!({"mean": "-1.333333", "count": 3}),
            json!({"mean": "-44.444444"}),
        ]
    );
    let answer = read(&pool, chart.run, &of_statistics(late.clone())).await?;
    assert_eq!(
        parts(&answer["rows"][0], "average_days_late"),
        [
            shown,
            base,
            json!({"mean": "-2"}),
            json!({"mean": "-44.444444"}),
        ]
    );
    late.by = words("line,trial");
    late.statistics = None;
    late.limit = 3;
    let answer = read(&pool, chart.run, &late).await?;
    let rows = answer["rows"].as_array().ok_or("rows")?;
    let of_trials = rows.iter().map(|row| parts(row, "average_days_late"));
    let value = |value: Option<&str>| json!({ "value": value });
    assert_eq!(
        of_trials.collect::<Vec<_>>(),
        [
            [
                value(None),
                value(Some("4")),
                value(Some("-4")),
                value(Some("-100"))
            ],
            [value(Some("2")), value(None), value(Some("2")), value(None)],
            [
                value(Some("3")),
                value(Some("5")),
                value(Some("-2")),
                value(Some("-40"))
            ],
        ]
    );
    // The totals of the run have the same rule. Both policies have all lines on time in it.
    let answer = read(
        &pool,
        chart.run,
        &request("average_days_late", "policy", "mean,count", 2, 1),
    )
    .await?;
    assert_eq!(
        parts(&answer["rows"][0], "average_days_late"),
        [
            json!({"mean": null, "count": 0}),
            json!({"mean": null, "count": 0}),
            json!({"mean": "0", "count": 5}),
            json!({"mean": null}),
        ]
    );
    // Without a due line there is nothing to compare.
    change(
        &pool,
        "sim_result",
        "UPDATE sim_result SET lines_due = 0, lines_on_time = 0",
    )
    .await?;
    let answer = read(
        &pool,
        chart.run,
        &request("average_days_late,lines_due", "policy", "mean", 2, 1),
    )
    .await?;
    let difference = &answer["rows"][0]["difference"];
    assert_eq!(
        *difference,
        json!({"average_days_late": {"mean": null}, "lines_due": {"mean": "0"}})
    );
    Ok(())
}

// The worst trial must not look like the best one.
#[sqlx::test(migrations = "../../migrations")]
async fn a_line_that_never_ships_has_no_days_late_to_compare(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    // Trial 1: open. Trial 2: only the line 1 of the item is open. Trial 3: on time.
    // Trial 4: one late and one open line. Trial 5: open in the base too.
    let [first, second, _] = chart.lines;
    let sql = format!(
        "UPDATE sim_line_result SET days_late = '{{4,5,6,4,NULL}}',
             open_days = '{{NULL,NULL,NULL,NULL,30}}' WHERE policy_number = 1;
         UPDATE sim_line_result SET days_late = '{{NULL,NULL,0,3,NULL}}',
             open_days = '{{30,30,NULL,NULL,30}}'
             WHERE policy_number = 2 AND sales_order_line_id = '{first}';
         UPDATE sim_line_result SET days_late = '{{NULL,0,0,NULL,NULL}}',
             open_days = '{{30,NULL,NULL,30,30}}'
             WHERE policy_number = 2 AND sales_order_line_id = '{second}'"
    );
    change(&pool, "sim_line_result", &sql).await?;
    let metrics = "average_days_late,max_days_late,days_past_need";
    let mut late = request(metrics, "item", "mean,count", 2, 1);
    late.filters
        .ids
        .insert(Dimension::Item, [chart.items[0]].into());
    let answer = read(&pool, chart.run, &late).await?;
    for metric in ["average_days_late", "max_days_late"] {
        assert_eq!(
            parts(&answer["rows"][0], metric),
            [
                json!({"mean": "3", "count": 1}),
                json!({"mean": "4.75", "count": 4}),
                // Only trials 3 and 4: 0 - 6 and 3 - 4 days.
                json!({"mean": "-3.5", "count": 2}),
                json!({"mean": "-70"}),
            ],
            "{metric}"
        );
    }
    // Every trial has this value. Shown 30, 15, 0, 16.5 and 30, the base 4, 5, 6, 4 and 30.
    assert_eq!(
        answer["rows"][0]["difference"]["days_past_need"],
        json!({"mean": "8.5", "count": 5})
    );
    late.by = words("item,trial");
    late.statistics = None;
    let answer = read(&pool, chart.run, &late).await?;
    let rows = answer["rows"].as_array().ok_or("rows")?.iter();
    let values = rows.map(|row| row["difference"]["average_days_late"]["value"].clone());
    assert_eq!(
        values.collect::<Vec<_>>(),
        [
            json!(null),
            json!(null),
            json!("-6"),
            json!("-1"),
            json!(null)
        ]
    );

    // The totals of the run have the same rule.
    change(
        &pool,
        "sim_result",
        "UPDATE sim_result SET lines_on_time = 0, lines_late = 3, average_days_late = 5,
             max_days_late = 5 WHERE policy_number = 1;
         UPDATE sim_result SET lines_on_time = 2, lines_not_shipped = 1,
             average_age_not_shipped = 30 WHERE policy_number = 2 AND trial > 1",
    )
    .await?;
    let metrics = "average_days_late,max_days_late";
    let answer = read(
        &pool,
        chart.run,
        &request(metrics, "policy", "mean,count", 2, 1),
    )
    .await?;
    for metric in ["average_days_late", "max_days_late"] {
        assert_eq!(
            answer["rows"][0]["difference"][metric],
            json!({"mean": "-5", "count": 1}),
            "{metric}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_group_of_one_side_has_zero_for_a_sum_and_null_for_an_average(
    pool: PgPool,
) -> TestResult {
    let chart = store(&pool, true).await?;
    let [gear, axle] = chart.items.map(|id| id.to_string());
    // Policy 1 has no axle, and policy 2 has no gear.
    let sql = format!(
        "DELETE FROM sim_line_result WHERE (policy_number, item_id) IN ((1, '{axle}'), (2, '{gear}'))"
    );
    change(&pool, "sim_line_result", &sql).await?;
    let items = request("lines_due", "item", "mean,sum,count", 2, 1);
    let answer = read(&pool, chart.run, &items).await?;
    let cell = |mean: &str, sum: &str| json!({"mean": mean, "sum": sum, "count": 5});
    let percent = |value: Option<&str>| json!({"mean": value, "sum": value});
    // An axle sorts before a gear.
    assert_eq!(answer["rows"][0]["by"]["item"], axle);
    assert_eq!(
        parts(&answer["rows"][0], "lines_due"),
        [
            cell("1", "5"),
            cell("0", "0"),
            cell("1", "5"),
            percent(None)
        ]
    );
    assert_eq!(answer["rows"][1]["by"]["item"], gear);
    assert_eq!(
        parts(&answer["rows"][1], "lines_due"),
        [
            cell("0", "0"),
            cell("2", "10"),
            cell("-2", "-10"),
            percent(Some("-100"))
        ]
    );
    let members = answer["dimensions"][0]["members"]
        .as_array()
        .ok_or("members")?;
    let labels: Vec<_> = members.iter().map(|member| &member["label"]).collect();
    assert_eq!(labels, ["test-axle", "test-gear"]);

    let days = request("days_past_need", "item", "mean,count", 2, 1);
    let none = json!({"mean": null, "count": 0});
    for request in [days.clone(), of_statistics(days)] {
        let answer = read(&pool, chart.run, &request).await?;
        let [axle, gear] = [0, 1].map(|row| parts(&answer["rows"][row], "days_past_need"));
        assert_eq!((&axle[0]["mean"], &axle[1]), (&json!("0"), &none));
        assert_eq!((&gear[0], &gear[1]["count"]), (&none, &json!(5)));
        for row in [axle, gear] {
            assert_eq!(
                (&row[2]["mean"], &row[3]["mean"]),
                (&Value::Null, &Value::Null)
            );
        }
    }

    // The costs of completed jobs are sums over the days. The stock is an average.
    let west = chart.sites[1];
    let sql = format!(
        "DELETE FROM sim_site_daily WHERE policy_number = 2 AND site_location_id = '{west}'"
    );
    change(&pool, "sim_site_daily", &sql).await?;
    let mut sites = request("job_cost_at_standard,stock_value", "site", "mean", 2, 1);
    sites.filters.ids.insert(Dimension::Site, [west].into());
    let answer = read(&pool, chart.run, &sites).await?;
    assert_eq!(
        answer["rows"][0]["difference"],
        json!({"job_cost_at_standard": {"mean": "-21"}, "stock_value": {"mean": null}})
    );
    assert_eq!(
        answer["rows"][0]["values"],
        json!({"job_cost_at_standard": {"mean": "0"}, "stock_value": {"mean": null}})
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lost_units_have_no_value_in_an_old_run_and_not_zero(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let metrics = "scrapped_value,reduced_orders";
    // The stored run has no values of the scrap, as a run from before them.
    let both = request(metrics, "policy", "mean,count", 2, 1);
    let none = json!({"mean": null, "count": 0});
    let answer = read(&pool, run, &both).await?;
    for metric in ["scrapped_value", "reduced_orders"] {
        let row = parts(&answer["rows"][0], metric);
        assert_eq!(
            row,
            [
                none.clone(),
                none.clone(),
                none.clone(),
                json!({"mean": null})
            ]
        );
    }
    change(
        &pool,
        "sim_result",
        "UPDATE sim_result SET scrapped_value = 10 * trial, reduced_orders = trial
         WHERE policy_number = 2",
    )
    .await?;
    let answer = read(&pool, run, &both).await?;
    let row = parts(&answer["rows"][0], "reduced_orders");
    assert_eq!(
        (&row[0]["mean"], &row[1]["mean"]),
        (&json!("3"), &Value::Null)
    );
    assert_eq!((&row[2], &row[3]["mean"]), (&none, &Value::Null));
    change(
        &pool,
        "sim_result",
        "UPDATE sim_result SET scrapped_value = 20 * trial, reduced_orders = trial + 1
         WHERE policy_number = 1",
    )
    .await?;
    let answer = read(&pool, run, &both).await?;
    let row = parts(&answer["rows"][0], "scrapped_value");
    assert_eq!(
        (&row[2]["mean"], &row[3]["mean"]),
        (&json!("-30"), &json!("-50"))
    );
    let row = parts(&answer["rows"][0], "reduced_orders");
    assert_eq!(
        (&row[2]["mean"], &row[3]["mean"]),
        (&json!("-1"), &json!("-25"))
    );

    let list = json!(list_metrics(&pool, Some(run)).await?);
    let entry = |key: &str| {
        let metrics = list["metrics"].as_array().cloned().unwrap_or_default();
        let entry = metrics.into_iter().find(|metric| metric["key"] == key);
        let entry = entry.unwrap_or_default();
        json!([entry["unit"], entry["better"], entry["dimensions"]])
    };
    let dimensions = ["policy", "condition", "trial"];
    assert_eq!(
        entry("scrapped_value"),
        json!(["money", "lower", dimensions])
    );
    assert_eq!(
        entry("reduced_orders"),
        json!(["count", "lower", dimensions])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn several_sources_and_the_base_itself_share_an_answer(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let mut both = request("missed_lines,stock_value", "policy,day", "mean", 1, 1);
    both.filters.policy = None;
    let answer = read(&pool, run, &both).await?;
    assert_eq!(answer["total"], 6);
    let differences = |answer: &Value| -> TestResult<Vec<Value>> {
        let rows = answer["rows"].as_array().ok_or("rows")?.iter();
        let row = |row: &Value| {
            let part = |part: &str, metric: &str| row[part][metric]["mean"].clone();
            json!([
                row["by"]["policy"],
                row["by"]["day"],
                part("difference", "missed_lines"),
                part("percent", "missed_lines"),
                part("difference", "stock_value"),
                part("percent", "stock_value"),
            ])
        };
        Ok(rows.map(row).collect())
    };
    // The base has the difference 0 to itself. No line is due on the second day.
    assert_eq!(
        differences(&answer)?,
        [
            json!([1, day(0), "0", "0", "0", "0"]),
            json!([1, day(1), "0", null, "0", "0"]),
            json!([1, day(7), "0", "0", "0", "0"]),
            json!([2, day(0), "-0.8", "-100", "70", "233.333333"]),
            json!([2, day(1), "0", null, "80", "400"]),
            json!([2, day(7), "-0.8", "-100", "97", "3233.333333"]),
        ]
    );
    // Rows sort by a difference or a percent value. A missing value is the last one.
    for (sort, first, last) in [
        (
            "-difference.stock_value.mean",
            json!([2, day(7)]),
            json!([1, day(7)]),
        ),
        (
            "percent.missed_lines.mean",
            json!([2, day(0)]),
            json!([2, day(1)]),
        ),
        (
            "-percent.missed_lines.mean",
            json!([1, day(0)]),
            json!([2, day(1)]),
        ),
    ] {
        both.sort = words(sort);
        let answer = read(&pool, run, &both).await?;
        let place = |row: &Value| json!([row["by"]["policy"], row["by"]["day"]]);
        assert_eq!(place(&answer["rows"][0]), first, "{sort}");
        assert_eq!(place(&answer["rows"][5]), last, "{sort}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_load_has_a_difference_in_points(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let centers = [Uuid::from_u128(1), Uuid::from_u128(2)];
    let sql = format!(
        "UPDATE sim_result SET work_centers = jsonb_build_array(
             jsonb_build_object('work_center_id', '{}', 'setup_hours', '0', 'run_hours', '0',
                 'stop_hours', '0', 'open_hours', '100',
                 'load_pct', CASE policy_number WHEN 1 THEN '80' ELSE '90' END),
             jsonb_build_object('work_center_id', '{}', 'setup_hours', '0', 'run_hours', '0',
                 'stop_hours', '0', 'open_hours', '0', 'load_pct', NULL))",
        centers[0], centers[1]
    );
    change(&pool, "sim_result", &sql).await?;
    let load = request("load_pct", "work_center", "mean", 2, 1);
    let answer = read(&pool, run, &load).await?;
    assert_eq!(answer["metrics"][0]["difference_unit"], "percent_points");
    assert_eq!(
        parts(&answer["rows"][0], "load_pct"),
        ["90", "80", "10", "12.5"].map(|mean| json!({"mean": mean}))
    );
    // This work center has no open hours.
    let none = json!({"mean": null});
    assert_eq!(
        parts(&answer["rows"][1], "load_pct"),
        [none.clone(), none.clone(), none.clone(), none]
    );
    Ok(())
}

/// Copies the results of the first policy to another case and adds a number to its stock.
async fn copy(pool: &PgPool, (policy, condition): (u32, u32), more: u32) -> TestResult {
    for table in ["sim_result", "sim_daily", "sim_line_result"] {
        let columns: String = sqlx::query_scalar(
            "SELECT string_agg(attname, ', ') FROM pg_attribute
             WHERE attrelid = $1::regclass AND attnum > 0
               AND attname NOT IN ('policy_number', 'condition_number')",
        )
        .bind(table)
        .fetch_one(pool)
        .await?;
        let sql = format!(
            "INSERT INTO {table} (policy_number, condition_number, {columns})
             SELECT {policy}, {condition}, {columns} FROM {table}
             WHERE policy_number = 1 AND condition_number = 1"
        );
        change(pool, table, &sql).await?;
    }
    let sql = format!(
        "UPDATE sim_daily SET stock_value = ARRAY(SELECT value + {more} FROM unnest(stock_value) value)
         WHERE policy_number = {policy} AND condition_number = {condition}"
    );
    change(pool, "sim_daily", &sql).await
}

/// Stores three policies in two conditions. The second policy fails in the second one.
async fn store_matrix(pool: &PgPool) -> TestResult<Uuid> {
    let run = store(pool, true).await?.run;
    copy(pool, (1, 2), 70).await?;
    copy(pool, (3, 1), 5).await?;
    copy(pool, (3, 2), 90).await?;
    let failed = "E'trial 3, plan of 2026-01-06: no lot\\n   0: frame'";
    let sql = format!(
        "DELETE FROM sim_case;
         INSERT INTO sim_case
             SELECT '{run}', policy, condition,
                    CASE WHEN (policy, condition) = (2, 2) THEN 'failed' ELSE 'completed' END,
                    CASE WHEN (policy, condition) = (2, 2) THEN {failed} END, '[]'
             FROM generate_series(1, 3) policy, generate_series(1, 2) condition"
    );
    change(pool, "sim_case", &sql).await?;
    let settings = json!({
        "policies": [{"name": "base"}, {"name": "combine 30"}, {"name": "Early start: 14"}],
        "conditions": [{"name": "today"}, {"name": "slow supplier"}],
        "condition_matrix": [
            {"name": "today", "condition": 1, "event_variants": {}},
            {"name": "slow supplier", "condition": 2, "event_variants": {}}
        ]
    });
    let sql = format!(
        "UPDATE sim_run SET trials_total = 30, settings = settings || '{settings}' WHERE id = '{run}'"
    );
    change(pool, "sim_run", &sql).await?;
    Ok(run)
}

/// Returns the keys and the mean stock value of each row, of its base and of the difference.
fn means(answer: &Value) -> Vec<Value> {
    let rows = answer["rows"].as_array().cloned().unwrap_or_default();
    let row = |row: &Value| {
        let mean = |part: &str| row[part]["stock_value"]["mean"].clone();
        json!([row["by"], mean("values"), mean("base"), mean("difference")])
    };
    rows.iter().map(row).collect()
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_base_can_be_another_condition(pool: PgPool) -> TestResult {
    let run = store_matrix(&pool).await?;
    // Policy 1 in the second condition against the same policy in the first one.
    let mut stock = request("stock_value", "day", "mean", 1, 1);
    stock.base_policy = None;
    stock.base_condition = Some(1);
    stock.filters.condition = Some([2].into());
    let answer = read(&pool, run, &stock).await?;
    assert_eq!(
        (&answer["base"]["policy"], &answer["base"]["condition"]),
        (&Value::Null, &json!({"value": 1, "label": "today"}))
    );
    assert_eq!(
        means(&answer)[0],
        json!([{"day": day(0)}, "100", "30", "70"])
    );

    // The effect of the condition on each policy, and one case as the base of all rows.
    let mut cases = request("stock_value", "policy,condition", "mean", 1, 1);
    cases.filters.policy = None;
    cases.filters.day.to = Some(day(0));
    cases.base_policy = None;
    cases.base_condition = Some(1);
    let by = |policy: u32, condition: u32| json!({"policy": policy, "condition": condition});
    assert_eq!(
        means(&read(&pool, run, &cases).await?),
        [
            json!([by(1, 1), "30", "30", "0"]),
            json!([by(1, 2), "100", "30", "70"]),
            json!([by(2, 1), "100", "100", "0"]),
            json!([by(3, 1), "35", "35", "0"]),
            json!([by(3, 2), "120", "35", "85"]),
        ]
    );
    cases.base_policy = Some(1);
    cases.base_condition = Some(2);
    let answer = read(&pool, run, &cases).await?;
    let differences = means(&answer).into_iter().map(|row| row[3].clone());
    assert_eq!(
        differences.collect::<Vec<_>>(),
        ["-70", "0", "0", "-65", "20"]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_case_takes_no_other_case_away(pool: PgPool) -> TestResult {
    let run = store_matrix(&pool).await?;
    let by = |policy: u32, condition: u32| json!({"policy": policy, "condition": condition});
    let failed = |side: &str| {
        // The stack after the first line is not for a user.
        json!({"policy": 2, "condition": 2, "side": side,
               "error_message": "trial 3, plan of 2026-01-06: no lot"})
    };
    // With only a policy, each row has its base in its own condition.
    let mut cases = request("stock_value", "policy,condition", "mean", 1, 1);
    cases.filters.policy = None;
    cases.filters.day.to = Some(day(0));
    let answer = read(&pool, run, &cases).await?;
    assert_eq!(
        means(&answer),
        [
            json!([by(1, 1), "30", "30", "0"]),
            json!([by(1, 2), "100", "100", "0"]),
            json!([by(2, 1), "100", "30", "70"]),
            json!([by(3, 1), "35", "30", "5"]),
            json!([by(3, 2), "120", "100", "20"]),
        ]
    );
    assert_eq!(answer["failed"], json!([failed("shown")]));

    // The base is missing only in the second condition. The rows of both policies stay.
    cases.metrics = words("stock_value,missed_lines");
    cases.base_policy = Some(2);
    cases.filters.policy = Some([1, 3].into());
    for descending in ["", "-"] {
        cases.sort = vec![format!("{descending}difference.missed_lines.mean")];
        let answer = read(&pool, run, &cases).await?;
        assert_eq!(answer["failed"], json!([failed("base")]));
        // A row without a difference is the last one in both directions.
        assert_eq!(
            means(&answer),
            [
                json!([by(1, 1), "30", "100", "-70"]),
                json!([by(3, 1), "35", "100", "-65"]),
                json!([by(1, 2), "100", null, null]),
                json!([by(3, 2), "120", null, null]),
            ]
        );
        for row in [2, 3] {
            for part in ["base", "difference", "percent"] {
                assert_eq!(answer["rows"][row][part], Value::Null, "{part}");
            }
            assert_eq!(answer["rows"][row]["values"]["missed_lines"]["mean"], "0.8");
        }
    }
    // The same case can miss on both sides.
    cases.filters.policy = None;
    let answer = read(&pool, run, &cases).await?;
    assert_eq!(answer["total"], 5);
    assert_eq!(answer["failed"], json!([failed("shown"), failed("base")]));
    // Without this condition, nothing is missing.
    cases.filters.condition = Some([1].into());
    let answer = read(&pool, run, &cases).await?;
    assert_eq!(
        (&answer["total"], &answer["failed"]),
        (&json!(3), &json!([]))
    );
    // A request for only the failed case has no rows and says why.
    cases.filters.policy = Some([2].into());
    cases.filters.condition = Some([2].into());
    let answer = read(&pool, run, &cases).await?;
    assert_eq!(
        (&answer["total"], &answer["failed"]),
        (&json!(0), &json!([failed("shown")]))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_base_that_is_not_possible_has_a_reason(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let good = request("stock_value", "day", "mean", 2, 1);
    let mut unknown = good.clone();
    unknown.base_policy = Some(7);
    unknown.base_condition = Some(2);
    assert_eq!(
        faults(&pool, run, &unknown).await,
        json!([
            {"code": "unknown_base", "field": "base_policy", "metric": null,
             "message": "The base has no policy 7.", "allowed": ["1", "2"]},
            {"code": "unknown_base", "field": "base_condition", "metric": null,
             "message": "The base has no condition 2.", "allowed": ["1"]},
        ])
    );
    let mut without = of_statistics(good.clone());
    without.base_policy = None;
    without.sort = words("-percent.stock_value.mean,difference.stock_value.mean");
    let message = "Select a base with base_policy or base_condition.";
    assert_eq!(
        faults(&pool, run, &without).await,
        json!([
            {"code": "missing_base", "field": "difference", "metric": null,
             "message": message, "allowed": null},
            {"code": "missing_base", "field": "sort", "metric": null,
             "message": message, "allowed": null},
        ])
    );
    let trials = of_statistics(request("stock_value", "trial", "", 2, 1));
    assert_eq!(
        faults(&pool, run, &trials).await,
        json!([{"code": "unsupported_difference", "field": "difference", "metric": null,
                "message": "Rows by trial have single values. Use by_trial, or remove trial from by.",
                "allowed": ["by_trial"]}])
    );
    // The answer does not have these values.
    for (difference, sort) in [
        (DifferenceType::OfStatistics, "difference.stock_value.count"),
        (DifferenceType::ByTrial, "percent.stock_value.count"),
        (DifferenceType::ByTrial, "difference.stock_value.p10"),
    ] {
        let mut sorted = good.clone();
        sorted.statistics = Some(words("mean,count"));
        sorted.difference = Some(difference);
        sorted.sort = words(sort);
        let found = faults(&pool, run, &sorted).await;
        assert_eq!(found[0]["code"], "unsupported_sort", "{sort}");
    }
    Ok(())
}

// Both types ask another question, but their mean is the same if every trial has a value.
#[sqlx::test(migrations = "../../migrations")]
async fn the_mean_is_equal_in_both_types(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let mut compared = 0;
    for metric in METRICS {
        let by = if metric.dimensions().contains(&Dimension::Week) {
            "week"
        } else {
            "policy"
        };
        let mut one = request(metric.key, by, "mean", 2, 1);
        for dimension in metric.required(false) {
            if dimension == Dimension::Item {
                one.filters.ids.insert(dimension, [chart.items[0]].into());
            } else if matches!(dimension, Dimension::WorkCenter | Dimension::Vendor) {
                one.by = words(&format!("policy,{}", dimension.key()));
            }
        }
        // A trial without a late line makes the two means different.
        if metric.unit == MetricUnit::Days
            || !metric.differences().contains(&DifferenceType::ByTrial)
        {
            continue;
        }
        let [by_trial, of_both] = [one.clone(), of_statistics(one)];
        let by_trial = read(&pool, chart.run, &by_trial).await?;
        let of_both = read(&pool, chart.run, &of_both).await?;
        let rows = by_trial["rows"].as_array().ok_or("rows")?.iter();
        for (one, other) in rows.zip(of_both["rows"].as_array().ok_or("rows")?) {
            assert_eq!(one["difference"], other["difference"], "{}", metric.key);
            compared += 1;
        }
    }
    assert!(compared > 40, "{compared}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_differences_agree_with_the_report(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    change(
        &pool,
        "sim_result",
        "UPDATE sim_result SET stock_value_avg = 14 WHERE policy_number = 1 AND trial > 2;
         UPDATE sim_result SET lines_on_time = 1, lines_not_shipped = 2, average_age_not_shipped = 1
             WHERE policy_number = 1 AND trial = 4",
    )
    .await?;
    let results = wamn_sim::read_run(&pool, run).await?.results;
    let reports = report(&results.ok_or("results")?);
    let outcome = reports[1].outcome.as_ref().ok().ok_or("statistics")?;
    let compared = outcome.compared_with_first.ok_or("comparison")?;
    for (metric, outcomes) in [
        ("missed_lines", compared.missed_lines),
        ("stock_value", compared.stock_value),
        ("setup_hours", compared.setup_hours),
    ] {
        let answer = read(&pool, run, &request(metric, "trial", "", 2, 1)).await?;
        let rows = answer["rows"].as_array().ok_or("rows")?.iter();
        let signs = rows.map(|row| match row["difference"][metric]["value"].as_str() {
            Some("0") => 0,
            Some(text) if text.starts_with('-') => -1,
            _ => 1,
        });
        let signs: Vec<i32> = signs.collect();
        let count = |sign: i32| u32::try_from(signs.iter().filter(|row| **row == sign).count());
        assert_eq!(
            (count(-1)?, count(0)?, count(1)?),
            (outcomes.better, outcomes.equal, outcomes.worse),
            "{metric}"
        );
    }
    assert_eq!(
        (compared.stock_value.better, compared.stock_value.equal),
        (1, 1)
    );
    assert_eq!(compared.missed_lines.better, 1);
    Ok(())
}

/// Replaces the lines of both policies by many lines with 100 trials.
async fn many_lines(pool: &PgPool, chart: &ChartRun, lines: u32) -> TestResult {
    let run = chart.run;
    let sql = format!(
        "CREATE TEMP TABLE line AS SELECT * FROM sim_line_result WHERE policy_number = 1 LIMIT 1;
         DELETE FROM sim_line_result;
         INSERT INTO sim_line_result (sim_run_id, policy_number, condition_number,
             sales_order_line_id, sales_order_id, customer_id, item_id, site_location_id,
             need_date, quantity, days_late, open_days)
         SELECT sim_run_id, policy, 1, md5(n::text)::uuid, sales_order_id, customer_id, item_id,
                site_location_id, need_date, quantity,
                array_fill((policy + n % 3)::smallint, ARRAY[100]),
                array_fill(NULL::smallint, ARRAY[100])
         FROM line, generate_series(1, 2) policy, generate_series(1, {lines}) n"
    );
    // A temporary table needs one session.
    let mut db = pool.acquire().await?;
    let sql = format!(
        "ALTER TABLE sim_line_result DISABLE TRIGGER USER; {sql};
         ALTER TABLE sim_line_result ENABLE TRIGGER USER;
         ALTER TABLE sim_run DISABLE TRIGGER USER;
         UPDATE sim_run SET trials_total = 200 WHERE id = '{run}'"
    );
    sqlx::raw_sql(AssertSqlSafe(sql)).execute(&mut *db).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_answer_with_a_base_has_at_most_500000_rows(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    many_lines(&pool, &chart, 5_000).await?;
    let mut lines = request("days_past_need", "line,trial", "", 2, 1);
    lines.limit = 1;
    let answer = read(&pool, chart.run, &lines).await?;
    assert_eq!(answer["total"], 500_000);
    assert_eq!(
        answer["rows"][0]["difference"]["days_past_need"]["value"],
        "1"
    );
    many_lines(&pool, &chart, 5_001).await?;
    assert_eq!(
        faults(&pool, chart.run, &lines).await,
        json!([{"code": "too_many_rows", "field": "by", "metric": null,
                "message": "The answer has more than 500000 rows. With a base this is the limit. \
                            Select one policy or fewer dimensions.",
                "allowed": null}])
    );
    // Without a base there is no such limit.
    lines.base_policy = None;
    let answer = read(&pool, chart.run, &lines).await?;
    assert_eq!(answer["total"], 500_100);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_line_shows_the_facts_of_the_shown_policy(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let lines = request("lines_due", "line", "mean", 2, 1);
    let quantity = |answer: &Value, place: usize| {
        answer["dimensions"][0]["members"][place]["details"]["quantity"].clone()
    };
    let answer = read(&pool, chart.run, &lines).await?;
    assert_eq!(quantity(&answer, 1), "50");
    // A line that only the base has shows the facts of the base.
    let sql = format!(
        "DELETE FROM sim_line_result WHERE policy_number = 2 AND sales_order_line_id = '{}'",
        chart.lines[1]
    );
    change(&pool, "sim_line_result", &sql).await?;
    let answer = read(&pool, chart.run, &lines).await?;
    assert_eq!(
        (quantity(&answer, 0), quantity(&answer, 1)),
        (json!("40"), json!("5"))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_cost_of_an_item_has_only_a_mean(pool: PgPool) -> TestResult {
    let chart = store(&pool, false).await?;
    let [gear, axle] = chart.items;
    let [site, west] = chart.sites;
    // Units, estimated cost and the six differences over 5 trials. The last one repeats
    // the differences of the parts. The second policy has no axle.
    let rows = [
        (1, gear, site, "10, 20, NULL::int, 5, 1, 2, 3, 4, 1000"),
        (1, gear, west, "5, 21, NULL::int, 0, 0, 0, 0, -10, 0"),
        (1, axle, site, "0, 8, NULL::int, 25, 0, 0, 0, 0, 0"),
        (2, gear, site, "10, 20, NULL::int, 40, 0, 0, 0, 0, 0"),
    ];
    for (policy, item, place, values) in rows {
        let sql = format!(
            "INSERT INTO sim_item_cost (sim_run_id, condition_name, policy_number, policy_name,
                 item_id, site_location_id, units, standard_cost, run_cost, cause_lot_size,
                 cause_run_time, cause_material, cause_scrap, cause_source, cause_parts_cost)
             SELECT '{}', 'stored data', {policy}, 'p', '{item}', '{place}', units, standard,
                    CASE WHEN units > 0 THEN 1 END, a, b, c, d, e, f
             FROM (VALUES ({values})) v(units, standard, unused, a, b, c, d, e, f)",
            chart.run
        );
        change(&pool, "sim_item_cost", &sql).await?;
    }
    let metrics = "item_supply_standard_cost,item_supply_cost,item_supply_cost_difference";
    let mut costs = of_statistics(request(metrics, "item", "mean", 1, 2));
    costs.sort = words("-difference.item_supply_cost_difference.mean");
    let answer = read(&pool, chart.run, &costs).await?;
    let means = |row: usize, part: &str| {
        let values = &answer["rows"][row][part];
        ["standard_cost", "cost", "cost_difference"]
            .map(|name| values[format!("item_supply_{name}")]["mean"].clone())
    };
    assert_eq!(answer["rows"][0]["by"]["item"], axle.to_string());
    // A job without a good unit has a cost, but no units. The base has no such row.
    assert_eq!(means(0, "values"), ["0", "5", "5"]);
    assert_eq!(means(0, "base"), ["0", "0", "0"]);
    assert_eq!(means(0, "difference"), ["0", "5", "5"]);
    assert_eq!(means(0, "percent"), [Value::Null, Value::Null, Value::Null]);
    // (200 + 105) / 5 = 61 and (15 - 10) / 5 = 1 against 40 and 8.
    assert_eq!(means(1, "values"), ["61", "62", "1"]);
    assert_eq!(means(1, "base"), ["40", "48", "8"]);
    assert_eq!(means(1, "difference"), ["21", "14", "-7"]);
    assert_eq!(means(1, "percent"), ["52.5", "29.166667", "-87.5"]);

    // A run from before the charts has these values too, also for one site.
    let mut one = request("item_supply_cost", "site", "", 1, 1);
    one.base_policy = None;
    one.filters.ids.insert(Dimension::Site, [west].into());
    let answer = read(&pool, chart.run, &one).await?;
    assert_eq!(answer["total"], 1);
    assert_eq!(
        answer["rows"][0]["values"],
        json!({"item_supply_cost": {"mean": "19"}})
    );

    let trials = request("item_supply_cost,missed_lines", "policy", "mean", 1, 2);
    assert_eq!(
        faults(&pool, chart.run, &trials).await[0],
        json!({"code": "not_comparable", "field": "difference", "metric": "item_supply_cost",
               "message": "Cost of the supplied units has only a mean over all trials.",
               "allowed": ["of_statistics"]})
    );
    let mut wrong = one;
    wrong.by = words("trial,week");
    wrong.statistics = Some(words("p90"));
    let found = faults(&pool, chart.run, &wrong).await;
    let codes = found.as_array().ok_or("faults")?.iter();
    let codes: Vec<_> = codes.map(|fault| &fault["code"]).collect();
    assert_eq!(codes, ["statistic_of_one_trial", "not_recorded"]);
    wrong.by = words("vendor,customer");
    wrong.statistics = None;
    let found = faults(&pool, chart.run, &wrong).await;
    assert_eq!(found[0]["code"], "unsupported_dimension");
    assert_eq!(found[1]["code"], "unsupported_dimension");
    let list = json!(list_metrics(&pool, Some(chart.run)).await?);
    let metrics = list["metrics"].as_array().ok_or("metrics")?;
    for metric in metrics {
        let key = metric["key"].as_str().ok_or("key")?;
        let types = if key.starts_with("item_supply") {
            assert_eq!(
                (
                    &metric["available"],
                    &metric["statistics"],
                    &metric["dimensions"]
                ),
                (
                    &json!(true),
                    &json!(["mean"]),
                    &json!(["policy", "condition", "item", "site"])
                )
            );
            json!(["of_statistics"])
        } else {
            json!(["by_trial", "of_statistics"])
        };
        assert_eq!(metric["differences"], types, "{key}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_list_has_both_types(pool: PgPool) -> TestResult {
    let list = json!(list_metrics(&pool, None).await?);
    assert_eq!(
        list["differences"],
        json!([{"key": "by_trial", "label": "Difference in each trial"},
               {"key": "of_statistics", "label": "Difference of the two values"}])
    );
    Ok(())
}
