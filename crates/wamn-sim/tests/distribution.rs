//! The distribution of a metric of a stored run: classes, shares, weeks, a base and faults.
//! The late line counts include lines that ship on time or stay open.

#[path = "common/chart_run.rs"]
#[expect(dead_code, reason = "tests/metric.rs also uses the other records")]
mod chart_run;

use chart_run::{TestResult, store};
use mrp_core::fixture::day;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use wamn_sim::metric::{
    ClassLimits, Dimension, DistributionForm, DistributionRequest, LateClass, MetricRequest,
    read_distribution, read_metrics,
};

fn words(text: &str) -> Vec<String> {
    let words = text.split(',').filter(|word| !word.is_empty());
    words.map(str::to_owned).collect()
}

fn request(metric: &str, count_by: &str, by: &str) -> DistributionRequest {
    DistributionRequest {
        metric: metric.to_owned(),
        count_by: words(count_by),
        by: words(by),
        ..DistributionRequest::default()
    }
}

/// A request for one policy.
fn of_policy(metric: &str, count_by: &str, policy: u32) -> DistributionRequest {
    let mut request = request(metric, count_by, "");
    request.filters.policy = Some([policy].into());
    request
}

/// Sends the limits of an answer again.
fn limits(answer: &Value) -> Option<ClassLimits> {
    let words: Vec<_> = answer["limits"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let numbers = words.iter().filter_map(|word| word.parse().ok()).collect();
    let open = |word: Option<&&str>| word == Some(&"open");
    ClassLimits::new(numbers, open(words.first()), open(words.last()))
}

async fn read(pool: &PgPool, run: Uuid, request: &DistributionRequest) -> TestResult<Value> {
    Ok(json!(read_distribution(pool, run, request).await?))
}

async fn change(pool: &PgPool, table: &str, sql: &str) -> TestResult {
    let sql = format!(
        "ALTER TABLE {table} DISABLE TRIGGER USER; {sql}; ALTER TABLE {table} ENABLE TRIGGER USER"
    );
    sqlx::raw_sql(AssertSqlSafe(sql)).execute(pool).await?;
    Ok(())
}

fn share(mean: &str, p10: &str, p90: &str) -> Value {
    json!({"mean": mean, "p10": p10, "p90": p90})
}

/// Returns one field of each class of a row.
fn classes(answer: &Value, row: usize, field: &str) -> Vec<Value> {
    let classes = answer["rows"][row]["classes"]
        .as_array()
        .into_iter()
        .flatten();
    classes.map(|class| class[field].clone()).collect()
}

fn labels(answer: &Value) -> Vec<&str> {
    let classes = answer["classes"].as_array().into_iter().flatten();
    classes
        .filter_map(|class| class["label"].as_str())
        .collect()
}

/// Ten equal days. Trial 1 has 1, 4, 3 and 2 days in the four classes and trial 2 has 0, 2,
/// 4 and 4. Policy 2 has five days in the second class and five in the last one.
async fn ten_days(pool: &PgPool) -> TestResult {
    let first = day(0);
    let sql = format!(
        "CREATE TEMP TABLE first_day AS SELECT * FROM sim_daily WHERE day = '{first}';
         DELETE FROM sim_daily;
         INSERT INTO sim_daily
             SELECT (jsonb_populate_record(f, jsonb_build_object('day', f.day + n, 'stock_value',
                 CASE f.policy_number WHEN 1 THEN jsonb_build_array(
                     CASE WHEN n < 1 THEN 390000 WHEN n < 5 THEN 410000
                          WHEN n < 8 THEN 460000 ELSE 510000 END,
                     CASE WHEN n < 2 THEN 410000 WHEN n < 6 THEN 460000 ELSE 500001 END, 1, 1, 1)
                 ELSE to_jsonb(array_fill(CASE WHEN n < 5 THEN 410000 ELSE 510000 END, ARRAY[5]))
                 END))).*
             FROM first_day f, generate_series(0, 9) n;
         DROP TABLE first_day"
    );
    change(pool, "sim_daily", &sql).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_day_has_its_class_in_each_trial(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    ten_days(&pool).await?;
    let mut stock = of_policy("stock_value", "day", 1);
    stock.filters.trial = Some([1, 2].into());
    stock.limits = ClassLimits::new(
        [400_000, 450_000, 500_000].map(Decimal::from).into(),
        false,
        false,
    );
    stock.target = Some(500_000.into());
    let answer = read(&pool, run, &stock).await?;
    assert_eq!(
        labels(&answer),
        [
            "below 400000",
            "400000 to 450000",
            "450000 to 500000",
            "500000 or more"
        ]
    );
    assert_eq!(
        answer["limits"],
        json!(["open", "400000", "450000", "500000", "open"])
    );
    let row = &answer["rows"][0];
    assert_eq!((&row["trials"], &row["units"]), (&json!(2), &json!("10")));
    assert_eq!(classes(&answer, 0, "units"), ["0.5", "3", "3.5", "3"]);
    assert_eq!(
        classes(&answer, 0, "share"),
        [
            share("5", "0", "10"),
            share("30", "20", "40"),
            share("35", "30", "40"),
            share("30", "20", "40")
        ]
    );
    assert_eq!(
        classes(&answer, 0, "at_or_above"),
        [
            share("100", "100", "100"),
            share("95", "90", "100"),
            share("65", "50", "80"),
            share("30", "20", "40")
        ]
    );
    assert_eq!(
        row["target"],
        json!({"value": "500000", "beyond": "above", "above": share("30", "20", "40"),
               "below": share("70", "60", "80")})
    );

    // The base has half of its days in the last class. The shares differ by -30 and -10 points.
    stock.base_policy = Some(2);
    let answer = read(&pool, run, &stock).await?;
    assert_eq!(answer["form"], "shares");
    let last = &answer["rows"][0]["classes"][3];
    assert_eq!(last["share"], share("30", "20", "40"));
    assert_eq!(last["base_share"], share("50", "50", "50"));
    assert_eq!(last["difference"], share("-20", "-30", "-10"));
    assert_eq!(last["difference_at_or_above"], last["difference"]);
    let target = &answer["rows"][0]["target"];
    assert_eq!(target["difference_above"], share("-20", "-30", "-10"));

    // Trial 1 has 6 equal days, and all others are lower. Trial 2 has 2 equal and 3 higher ones.
    stock.form = Some(DistributionForm::Differences);
    stock.limits = None;
    stock.target = Some(Decimal::ZERO);
    let answer = read(&pool, run, &stock).await?;
    let own = json!({"from": "0", "to": "0", "label": "0"});
    let classes_of = answer["classes"].as_array().ok_or("classes")?;
    let zero = classes_of
        .iter()
        .find(|class| class["label"] == "0")
        .ok_or("zero")?;
    assert_eq!((&zero["from"], &zero["to"]), (&own["from"], &own["to"]));
    let row = &answer["rows"][0];
    let place = classes_of
        .iter()
        .position(|class| class == zero)
        .ok_or("place")?;
    assert_eq!(row["classes"][place]["share"], share("40", "20", "60"));
    assert_eq!(row["target"]["above"], share("15", "0", "30"));
    assert_eq!(row["units_without_base"], "0");
    let mut again = stock.clone();
    again.limits = limits(&answer);
    assert_eq!(read(&pool, run, &again).await?["rows"], answer["rows"]);

    // A base without results has no share, and there is no difference to it.
    change(
        &pool,
        "sim_case",
        "UPDATE sim_case SET status = 'failed', error_message = 'no lot' WHERE policy_number = 2",
    )
    .await?;
    let answer = read(&pool, run, &stock).await?;
    assert_eq!(
        (&answer["rows"][0]["trials"], &answer["rows"][0]["units"]),
        (&json!(0), &json!("0"))
    );
    assert_eq!(answer["failed"][0]["side"], "base");
    stock.form = None;
    let answer = read(&pool, run, &stock).await?;
    assert_eq!(answer["rows"][0]["trials"], 2);
    for field in ["base_share", "difference"] {
        assert!(
            classes(&answer, 0, field).iter().all(Value::is_null),
            "{field}"
        );
    }
    Ok(())
}

// The second day has only half of the counted time of the others.
#[sqlx::test(migrations = "../../migrations")]
async fn a_day_counts_with_its_length(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let mut stock = of_policy("stock_value", "day", 1);
    // Trial 1 has 10, 20 and 5.
    stock.filters.trial = Some([1].into());
    stock.target = Some(15.into());
    let answer = read(&pool, run, &stock).await?;
    assert_eq!(
        answer["rows"][0]["target"]["above"],
        share("20", "20", "20")
    );
    assert_eq!(answer["rows"][0]["units"], "3");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_limits_do_not_move_and_can_be_sent_again(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let run = chart.run;
    for (metric, unit) in [
        ("lines_late", "item"),
        ("average_days_late_all", "item"),
        ("late_value_days", "line"),
        ("stock_value", "trial"),
        ("stock_value", "week"),
    ] {
        let both = read(&pool, run, &request(metric, unit, "policy")).await?;
        assert_eq!(both["rows"].as_array().map(Vec::len), Some(2), "{metric}");
        let mut one = of_policy(metric, unit, 1);
        one.filters.trial = Some([1, 2].into());
        let one = read(&pool, run, &one).await?;
        assert_eq!(one["limits"], both["limits"], "{metric} {unit}");
        let mut again = request(metric, unit, "policy");
        again.limits = limits(&both);
        assert!(again.limits.is_some(), "{metric} {unit}");
        let again = read(&pool, run, &again).await?;
        assert_eq!(
            (&again["classes"], &again["rows"]),
            (&both["classes"], &both["rows"])
        );
        // Every unit is in one class.
        for row in 0..2 {
            let shares = classes(&both, row, "share");
            let means = shares.iter().filter_map(|share| share["mean"].as_str());
            let sum: Decimal = means.filter_map(|mean| mean.parse::<Decimal>().ok()).sum();
            let trials = &both["rows"][row]["trials"];
            let all = (sum - Decimal::ONE_HUNDRED).abs() < Decimal::new(1, 4);
            assert!(all || *trials == 0, "{metric} {unit} {sum}");
        }
    }
    let answer = read(&pool, run, &request("stock_value", "trial", "policy")).await?;
    // The trials have 1 to 5 and 11 to 15.
    assert_eq!(
        answer["limits"],
        json!(["0", "2", "4", "6", "8", "10", "12", "14", "16"])
    );
    assert_eq!(
        classes(&answer, 0, "share")[1],
        json!({"mean": "40", "p10": null, "p90": null})
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lines_have_the_classes_of_the_days_late(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let run = chart.run;
    let mut late = of_policy("days_past_need", "line", 1);
    late.target = Some(3.into());
    let answer = read(&pool, run, &late).await?;
    assert_eq!(
        (&answer["limits"], &answer["whole_numbers"]),
        (&Value::Null, &json!(true))
    );
    let mut same = MetricRequest {
        metrics: words("lines_due"),
        by: words("late_class"),
        limit: 100,
        ..MetricRequest::default()
    };
    same.filters.policy = Some([1].into());
    let expected = json!(read_metrics(&pool, run, &same).await?);
    let classes = answer["classes"].as_array().into_iter().flatten();
    for (place, class) in classes.enumerate() {
        let mut rows = expected["rows"].as_array().into_iter().flatten();
        let row = rows.find(|row| row["by"]["late_class"] == class["key"]);
        let mean = row.map_or(json!("0"), |row| row["values"]["lines_due"]["mean"].clone());
        assert_eq!(
            answer["rows"][0]["classes"][place]["units"], mean,
            "{class}"
        );
    }
    // Lines above 3 days or not shipped in the five trials: 0, 0, 1, 2 and 2 of 3.
    assert_eq!(
        answer["rows"][0]["target"]["above"],
        share("33.333333", "0", "66.666667")
    );
    // The base has every line on time.
    late.base_policy = Some(2);
    late.form = Some(DistributionForm::Differences);
    let answer = read(&pool, run, &late).await?;
    let units: Vec<_> = answer["rows"][0]["classes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|class| class["units"] != "0")
        .map(|class| (class["key"].clone(), class["units"].clone()))
        .collect();
    assert_eq!(
        units,
        [
            ("same", "1.4"),
            ("later_1", "0.2"),
            ("later_2-3", "0.4"),
            ("later_8", "0.4"),
            ("only_base", "0.6")
        ]
        .map(|(key, units)| (json!(key), json!(units)))
    );
    assert_eq!(answer["rows"][0]["classes"][0]["at_or_above"], Value::Null);
    Ok(())
}

// Both weeks of the run have fewer than 7 days.
#[sqlx::test(migrations = "../../migrations")]
async fn a_sum_leaves_out_a_week_that_is_not_complete(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let answer = read(&pool, run, &of_policy("lines_due", "week", 1)).await?;
    let row = json!({"by": {}, "trials": 0, "units": "0", "left_out_weeks": 2, "classes": [],
                     "target": null});
    assert_eq!(
        (&answer["limits"], &answer["rows"]),
        (&json!([]), &json!([row]))
    );
    ten_days(&pool).await?;
    let answer = read(&pool, run, &of_policy("lines_due", "week", 1)).await?;
    // The first week is complete now and has two lines.
    let row = &answer["rows"][0];
    assert_eq!(
        (&row["units"], &row["left_out_weeks"]),
        (&json!("1"), &json!(1))
    );
    assert_eq!(
        (labels(&answer), &answer["limits"]),
        (vec!["2"], &json!(["2", "2"]))
    );
    // An average over time needs no complete week.
    let answer = read(&pool, run, &of_policy("stock_value", "week", 2)).await?;
    assert_eq!(answer["rows"][0]["units"], "2");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn late_lines_count_zeros_and_ones_by_line_and_item(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let lines = read(&pool, chart.run, &of_policy("lines_late", "line", 1)).await?;
    // In five trials the first gear line ships late three times and the axle twice.
    assert_eq!(labels(&lines), ["0", "1"]);
    assert_eq!(classes(&lines, 0, "units"), ["2", "1"]);

    let groups = request("lines_late", "item", "policy,site,customer");
    let items = read(&pool, chart.run, &groups).await?;
    assert_eq!(labels(&items), ["0", "1"]);
    assert_eq!(items["rows"].as_array().map(Vec::len), Some(2));
    for (row, policy) in [1, 2].into_iter().enumerate() {
        assert_eq!(
            items["rows"][row]["by"],
            json!({
                "policy": policy, "site": chart.sites[0].to_string(), "customer": chart.customer.to_string()
            })
        );
    }
    // Only one gear line can be late. Policy 2 ships both items on time.
    assert_eq!(classes(&items, 0, "units"), ["1", "1"]);
    assert_eq!(classes(&items, 1, "units"), ["2", "0"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_impossible_distribution_names_the_reason(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let mut both = of_policy("lines_late", "item", 1);
    both.classes = Some(5);
    both.limits = ClassLimits::new(vec![Decimal::new(5, 1)], false, false);
    let mut fixed = of_policy("days_past_need", "line", 1);
    fixed.classes = Some(5);
    let mut form = of_policy("stock_value", "day", 1);
    form.form = Some(DistributionForm::Shares);
    for (request, expected) in [
        (
            of_policy("stock_value", "", 1),
            vec![("missing_parameter", "count_by")],
        ),
        (
            of_policy("cost", "day", 1),
            vec![("unknown_metric", "metric")],
        ),
        (
            of_policy("item_supply_cost", "trial", 1),
            vec![("unsupported_count", "metric")],
        ),
        (
            of_policy("lines_late", "vendor", 1),
            vec![("unsupported_count", "count_by")],
        ),
        (
            request("stock_value", "day", ""),
            vec![("missing_dimension", "policy")],
        ),
        (
            request("stock_value", "day", "policy,day"),
            vec![("unsupported_dimension", "by")],
        ),
        (
            request("stock_value", "day", "policy,trial"),
            vec![("unsupported_dimension", "by")],
        ),
        (
            request(
                "lines_late",
                "item",
                "policy,condition,site,customer,order,line,day",
            ),
            vec![("too_many", "by")],
        ),
        (
            both,
            vec![
                ("unsupported_classes", "limits"),
                ("unsupported_classes", "limits"),
            ],
        ),
        (fixed, vec![("unsupported_classes", "classes")]),
        (form, vec![("missing_base", "form")]),
    ] {
        let Err(error) = read_distribution(&pool, run, &request).await else {
            return Err(format!("{request:?} has an answer").into());
        };
        let faults = json!(error.metric_faults());
        let faults = faults.as_array().into_iter().flatten();
        let found: Vec<_> = faults
            .map(|row| (row["code"].clone(), row["field"].clone()))
            .collect();
        let expected: Vec<_> = expected.iter().map(|(a, b)| (json!(a), json!(b))).collect();
        assert_eq!(found, expected, "{request:?}");
    }
    // Hours of work centers have two dimensions of their counted unit.
    let centers = read(&pool, run, &of_policy("run_hours", "work_center,week", 1)).await?;
    assert_eq!(centers["count_by"], json!(["work_center", "week"]));
    let item = {
        let mut stock = of_policy("item_stock_value", "day", 1);
        let id = store_item(&pool).await?;
        stock.filters.ids.insert(Dimension::Item, [id].into());
        read(&pool, run, &stock).await?
    };
    assert_eq!(item["rows"][0]["units"], "8");
    Ok(())
}

async fn store_item(pool: &PgPool) -> TestResult<Uuid> {
    let id = sqlx::query_scalar("SELECT item_id FROM sim_item_daily LIMIT 1");
    Ok(id.fetch_one(pool).await?)
}

// A run with many trials stores its lines and items, but no values by day.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_without_values_by_day_keeps_its_weeks(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let sql = format!(
        "UPDATE sim_run SET settings = settings || jsonb_build_object('start_date', '{}',
             'warm_up_days', 1, 'days', 10, 'timezone', 'America/New_York')",
        day(-1)
    );
    change(&pool, "sim_run", &sql).await?;
    change(&pool, "sim_daily", "DELETE FROM sim_daily").await?;
    let answer = read(&pool, chart.run, &of_policy("lines_due", "week", 1)).await?;
    let row = &answer["rows"][0];
    // The first week is complete. The second one has only 3 counted days.
    assert_eq!(
        (&row["trials"], &row["units"], &row["left_out_weeks"]),
        (&json!(5), &json!("1"), &json!(1))
    );
    let mut stock = of_policy("item_stock_quantity", "week", 1);
    let item = [chart.items[0]].into();
    stock.filters.ids.insert(Dimension::Item, item);
    stock.filters.trial = Some([1].into());
    // The first week has 11 units on average and the second one 5.
    stock.target = Some(8.into());
    let answer = read(&pool, chart.run, &stock).await?;
    let above = &answer["rows"][0]["target"]["above"];
    assert_eq!(*above, share("70", "70", "70"));
    Ok(())
}

// Both items have due lines. Only one of them has a line that is 8 to 14 days late, in trial 4.
#[sqlx::test(migrations = "../../migrations")]
async fn an_item_without_a_line_of_the_class_is_a_unit_with_zero(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let mut late = request("lines_due", "item", "policy");
    late.filters.late_class = Some([LateClass::UpTo14].into());
    let answer = read(&pool, run, &late).await?;
    assert_eq!(labels(&answer), ["0", "1"]);
    for (row, expected) in [["1.8", "0.2"], ["2", "0"]].iter().enumerate() {
        let of_row = &answer["rows"][row];
        assert_eq!(
            (&of_row["trials"], &of_row["units"]),
            (&json!(5), &json!("2"))
        );
        assert_eq!(classes(&answer, row, "units"), *expected);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_page_counts_shown_cases_and_automatic_limits_count_hidden_cases(
    pool: PgPool,
) -> TestResult {
    let run = store(&pool, true).await?.run;
    let mut page = MetricRequest {
        metrics: words("lines_due"),
        by: words("policy,line,trial"),
        limit: 1,
        ..MetricRequest::default()
    };
    let mut distribution = of_policy("lines_due", "item", 1);
    distribution.filters.trial = Some([1].into());
    assert_eq!(read_metrics(&pool, run, &page).await?.total, 30);
    let small = read(&pool, run, &distribution).await?;
    // Six lines × 700 copies × 1,000 trials. Keep only the original five values.
    sqlx::raw_sql("ALTER TABLE sim_run DISABLE TRIGGER USER;
        UPDATE sim_run SET trials_total = 2000;
        ALTER TABLE sim_line_result RENAME TO original_lines;
        CREATE VIEW sim_line_result AS SELECT l.* FROM original_lines l CROSS JOIN generate_series(1,700)")
        .execute(&pool).await?;
    let metric = read_metrics(&pool, run, &page)
        .await
        .err()
        .ok_or("large page")?;
    let classes = read_distribution(&pool, run, &distribution)
        .await
        .err()
        .ok_or("large pool")?;
    for error in [metric, classes] {
        assert_eq!(json!(error.metric_faults())[0]["code"], "too_many_rows");
        assert!(error.metric_faults()[0].message.contains("4200000"));
    }
    page.filters.trial = Some([1].into());
    assert_eq!(read_metrics(&pool, run, &page).await?.total, 6);
    distribution.limits = limits(&small);
    read(&pool, run, &distribution).await?;
    Ok(())
}
