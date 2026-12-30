//! Metrics of a stored run: the registry, the values, the texts and the faults.
//! The grouping tests cover monthly stock and sales by item, site, order and line.

#[path = "common/chart_run.rs"]
mod chart_run;

use std::collections::BTreeSet;

use chart_run::{ChartRun, TestResult, begin, store};
use mrp_core::ExtKey;
use mrp_core::fixture::day;
use serde_json::{Value, json};
use sim_core::result::work_center_hours;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::metric::{
    DEFAULT_METRIC_LIMIT, Dimension, LateClass, METRICS, MetricFilters, MetricRequest,
    list_metrics, read_metrics,
};
use wamn_sim::{Counters, Error};

fn words(text: &str) -> Vec<String> {
    let words = text.split(',').filter(|word| !word.is_empty());
    words.map(str::to_owned).collect()
}

/// A request for metrics by dimensions. Without statistics it has the mean.
fn request(metrics: &str, by: &str, statistics: &str) -> MetricRequest {
    MetricRequest {
        metrics: words(metrics),
        by: words(by),
        statistics: (!statistics.is_empty()).then(|| words(statistics)),
        limit: DEFAULT_METRIC_LIMIT,
        ..MetricRequest::default()
    }
}

/// Selects the first policy.
fn first(mut request: MetricRequest) -> MetricRequest {
    request.filters.policy = Some([1].into());
    request
}

async fn read(pool: &PgPool, run: Uuid, request: &MetricRequest) -> Result<Value, Error> {
    Ok(json!(read_metrics(pool, run, request).await?))
}

/// Returns the values of one metric with the keys of their rows.
fn values(answer: &Value, metric: &str) -> Vec<Value> {
    let rows = answer["rows"].as_array().cloned().unwrap_or_default();
    let rows = rows.into_iter();
    rows.map(|row| json!([row["by"], row["values"][metric]]))
        .collect()
}

#[test]
fn every_key_of_the_registry_is_different_and_can_be_sent() {
    let mut keys = BTreeSet::new();
    for metric in METRICS {
        assert!(keys.insert(metric.key), "{}", metric.key);
        assert!(!metric.key.contains([',', '.', '-']), "{}", metric.key);
        assert!(metric.description.ends_with('.'), "{}", metric.key);
        let dimensions = metric.dimensions();
        assert!(
            metric
                .required(true)
                .iter()
                .all(|row| dimensions.contains(row))
        );
        let dated = [Dimension::Day, Dimension::Week];
        let dated = dated.iter().any(|row| dimensions.contains(row));
        assert_eq!(metric.date_basis().is_some(), dated, "{}", metric.key);
        for text in [metric.label, metric.description] {
            let text = text.to_lowercase();
            assert!(!text.contains("standard"), "{text}");
        }
    }
    assert_eq!(METRICS.len(), 59);
}

#[sqlx::test(migrations = "../../migrations")]
async fn statistics_come_from_the_value_of_each_trial(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    // (10 * 2 + 20) / 3 and so on, because the second day is half as long.
    let by_week = first(request(
        "stock_value",
        "week",
        "mean,min,p10,p25,p50,p75,p90,max,count",
    ));
    let answer = read(&pool, run, &by_week).await?;
    assert_eq!(
        values(&answer, "stock_value"),
        [
            // Number 2 of 5 values is the one at 25 percent, and number 4 the one at 75 percent.
            json!([{"week": day(0)}, {"mean": "26.666667", "min": "13.333333", "p10": "13.333333",
                                      "p25": "20", "p50": "26.666667", "p75": "33.333333",
                                      "p90": "40", "max": "40", "count": 5}]),
            json!([{"week": day(7)}, {"mean": "3", "min": "1", "p10": "1", "p25": "2", "p50": "3",
                                      "p75": "4", "p90": "5", "max": "5", "count": 5}]),
        ]
    );
    let mut some = by_week.clone();
    some.filters.trial = Some([2, 4, 9].into());
    some.filters.day.to = Some(day(0));
    let answer = read(&pool, run, &some).await?;
    let expected = json!({"mean": "30", "min": "20", "p10": "20", "p25": "20", "p50": "20",
                          "p75": "40", "p90": "40", "max": "40", "count": 2});
    assert_eq!(
        values(&answer, "stock_value"),
        [json!([{"week": day(0)}, expected])]
    );

    // The four columns together: 1 + 2 + 3 more than the stock.
    let all = first(request(
        "inventory_value,stock_value,open_late_lines",
        "day",
        "max",
    ));
    let answer = read(&pool, run, &all).await?;
    let days = |numbers: [&str; 3]| {
        let rows = [0, 1, 7].into_iter().zip(numbers);
        rows.map(|(offset, max)| json!([{"day": day(offset)}, {"max": max}]))
            .collect::<Vec<_>>()
    };
    assert_eq!(values(&answer, "inventory_value"), days(["56", "26", "11"]));
    assert_eq!(values(&answer, "stock_value"), days(["50", "20", "5"]));
    assert_eq!(values(&answer, "open_late_lines"), days(["2", "2", "2"]));

    let trials = first(request("stock_value", "trial,week", ""));
    let answer = read(&pool, run, &trials).await?;
    assert_eq!(
        (&answer["statistics"], &answer["total"]),
        (&json!(["value"]), &json!(10))
    );
    assert_eq!(
        values(&answer, "stock_value")[..2],
        [
            json!([{"trial": 1, "week": day(0)}, {"value": "13.333333"}]),
            json!([{"trial": 1, "week": day(7)}, {"value": "5"}]),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lines_are_counted_in_each_trial_and_each_class(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let [gear, axle] = chart.items;
    let classes = first(request("lines_due", "item,late_class", "mean,sum"));
    let answer = read(&pool, chart.run, &classes).await?;
    let cell = |item: Uuid, class: &str, mean: &str, sum: &str| json!([{"item": item.to_string(), "late_class": class}, {"mean": mean, "sum": sum}]);
    // An axle sorts before a gear.
    assert_eq!(
        values(&answer, "lines_due"),
        [
            cell(axle, "0", "0.2", "1"),
            cell(axle, "2-3", "0.2", "1"),
            cell(axle, "over_30", "0.2", "1"),
            cell(axle, "not_shipped", "0.4", "2"),
            cell(gear, "0", "1.2", "6"),
            cell(gear, "1", "0.2", "1"),
            cell(gear, "2-3", "0.2", "1"),
            cell(gear, "8-14", "0.2", "1"),
            cell(gear, "not_shipped", "0.2", "1"),
        ]
    );
    assert_eq!(
        answer["dimensions"][1]["members"].as_array().map(Vec::len),
        Some(8)
    );
    let mut late = classes.clone();
    late.filters.late_class = Some([LateClass::NotShipped, LateClass::Over30].into());
    late.by = words("trial");
    late.statistics = None;
    let answer = read(&pool, chart.run, &late).await?;
    assert_eq!(
        values(&answer, "lines_due"),
        [3, 4, 5].map(|trial| {
            let count = if trial == 5 { "2" } else { "1" };
            json!([{"trial": trial}, {"value": count}])
        })
    );

    let late = first(request(
        "average_days_late_all",
        "week",
        "mean,p50,p90,count",
    ));
    let late = read(&pool, chart.run, &late).await?;
    // The late lines have 1, 3 and 8 days, and the open line has 6.
    assert_eq!(
        late["rows"][0]["values"]["average_days_late_all"],
        json!({"mean": "4.5", "p50": "3", "p90": "8", "count": 4})
    );
    let metrics = "missed_lines,average_days_late,days_past_need,max_days_late";
    let weeks = first(request(metrics, "week", "mean,p50,p90,count"));
    let answer = read(&pool, chart.run, &weeks).await?;
    let first_week = &answer["rows"][0]["values"];
    // Without a late line there is no average, but the number of missed lines is 0.
    for (metric, expected) in [
        (
            "missed_lines",
            json!({"mean": "0.8", "p50": "1", "p90": "1", "count": 5}),
        ),
        (
            "average_days_late",
            json!({"mean": "4", "p50": "3", "p90": "8", "count": 3}),
        ),
        (
            "max_days_late",
            json!({"mean": "4", "p50": "3", "p90": "8", "count": 3}),
        ),
        // 0, 0.5, 1.5, 4 and 3 days. The open line has 6 days.
        (
            "days_past_need",
            json!({"mean": "1.8", "p50": "1.5", "p90": "4", "count": 5}),
        ),
    ] {
        assert_eq!(first_week[metric], expected, "{metric}");
    }
    let mut worst = first(request(
        "days_past_need,lines_not_shipped",
        "line",
        "mean,p90",
    ));
    worst.sort = words("-days_past_need.p90");
    worst.limit = 1;
    worst.offset = 1;
    let answer = read(&pool, chart.run, &worst).await?;
    assert_eq!(answer["total"], 3);
    assert_eq!(
        answer["rows"],
        json!([{"by": {"line": chart.lines[0].to_string()},
                "values": {"days_past_need": {"mean": "3.6", "p90": "8"},
                           "lines_not_shipped": {"mean": "0.2", "p90": "1"}}}])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_sources_share_the_rows_of_an_answer(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let mixed = first(request(
        "average_days_late,missed_lines,stock_value",
        "day",
        "mean,count",
    ));
    let answer = read(&pool, run, &mixed).await?;
    let basis: Vec<_> = answer["metrics"]
        .as_array()
        .ok_or("metrics")?
        .iter()
        .collect();
    let basis: Vec<_> = basis.iter().map(|metric| &metric["date_basis"]).collect();
    assert_eq!(basis, ["need_date", "need_date", "calendar_day"]);
    assert_eq!(answer["metrics"][2]["better"], "lower");
    let due = read(&pool, run, &first(request("lines_due", "policy", ""))).await?;
    assert_eq!(due["metrics"][0]["better"], Value::Null);
    // No line is due on the second day.
    assert_eq!(
        answer["rows"][1],
        json!({"by": {"day": day(1)}, "values": {
            "average_days_late": {"mean": null, "count": 0},
            "missed_lines": {"mean": "0", "count": 5},
            "stock_value": {"mean": "20", "count": 5}}})
    );
    // A missing value is the last one in both directions.
    for sort in ["average_days_late.mean", "-average_days_late.mean"] {
        let mut sorted = mixed.clone();
        sorted.sort = words(sort);
        let answer = read(&pool, run, &sorted).await?;
        assert_eq!(answer["rows"][2]["by"]["day"], json!(day(1)), "{sort}");
    }
    let mut trials = mixed.clone();
    trials.by = words("trial,day");
    trials.statistics = None;
    let answer = read(&pool, run, &trials).await?;
    assert_eq!(answer["total"], 15);
    assert_eq!(
        answer["rows"][1]["values"]["missed_lines"],
        json!({"value": "0"})
    );

    // Without another dimension, both values come from sim_result, as in the report.
    let policies = request(
        "stock_value,stock_value_peak,cause_scrap,missed_lines",
        "policy",
        "mean,max",
    );
    let answer = read(&pool, run, &policies).await?;
    assert_eq!(
        answer["rows"][1]["values"],
        json!({"stock_value": {"mean": "13", "max": "15"},
               "stock_value_peak": {"mean": "130", "max": "150"},
               "cause_scrap": {"mean": "-13", "max": "-11"},
               "missed_lines": {"mean": "0", "max": "0"}})
    );
    assert_eq!(answer["metrics"][1]["date_basis"], Value::Null);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_site_has_its_stock_and_the_costs_of_its_jobs(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let run = chart.run;
    let [here, there] = chart.sites.map(|id| id.to_string());
    let statistics = "mean,min,p25,p75,max,count";
    // Costs are sums over the days, so the week without a job has 0.
    let weeks = first(request("job_cost_difference", "week", statistics));
    let answer = read(&pool, run, &weeks).await?;
    assert_eq!(
        values(&answer, "job_cost_difference"),
        [
            // 12 - 2 + 1 in the first trial, then 0, 4, 0 and 9.
            json!([{"week": day(0)}, {"mean": "4.8", "min": "0", "p25": "0", "p75": "9",
                                      "max": "11", "count": 5}]),
            json!([{"week": day(7)}, {"mean": "0", "min": "0", "p25": "0", "p75": "0",
                                      "max": "0", "count": 5}]),
        ]
    );
    let sites = first(request(
        "job_cost_difference,output_standard_cost,job_cost_at_standard,cause_scrap",
        "site",
        "mean",
    ));
    let answer = read(&pool, run, &sites).await?;
    let means = |numbers: [&str; 4]| {
        let keys = &sites.metrics;
        let cells = keys.iter().zip(numbers);
        cells
            .map(|(key, mean)| (key.clone(), json!({"mean": mean})))
            .collect::<serde_json::Map<_, _>>()
    };
    assert_eq!(
        answer["rows"],
        json!([
            {"by": {"site": here}, "values": means(["3.8", "130", "133.8", "2"])},
            {"by": {"site": there}, "values": means(["1", "20", "21", "1"])},
        ])
    );
    let labels = answer["dimensions"][0]["members"].as_array();
    let labels: Vec<_> = labels.into_iter().flatten().map(|m| &m["label"]).collect();
    assert_eq!(labels, ["test-site", "test-west"]);

    // The stock is an average over the time. (6 * 2 + 15) / 3 = 9 and so on.
    let with = |request: MetricRequest, ids: &[Uuid]| {
        let mut request = first(request);
        let ids = ids.iter().copied().collect();
        request.filters.ids.insert(Dimension::Site, ids);
        request
    };
    let one = with(
        request("stock_value", "week", statistics),
        &chart.sites[..1],
    );
    let answer = read(&pool, run, &one).await?;
    assert_eq!(
        answer["rows"][0]["values"]["stock_value"],
        json!({"mean": "17", "min": "9", "p25": "13", "p75": "21", "max": "25", "count": 5})
    );
    // Several sites have a sum, and all of them have the stock of the day.
    for by in ["day", "week", "trial"] {
        let statistics = if by == "trial" { "" } else { statistics };
        let mut all = first(request("stock_value", by, statistics));
        all.filters.day.from = Some(day(0));
        let total = read(&pool, run, &all).await?;
        all = with(all, &chart.sites);
        assert_eq!(read(&pool, run, &all).await?["rows"], total["rows"], "{by}");
    }
    // The same request can use both tables of days.
    let mixed = first(request("cause_scrap,wip_value,missed_lines", "day", "max"));
    let answer = read(&pool, run, &mixed).await?;
    assert_eq!(
        answer["rows"][1]["values"],
        json!({"cause_scrap": {"max": "-1"}, "wip_value": {"max": "1"},
               "missed_lines": {"max": "0"}})
    );
    // No other average has a site.
    let site = faults(&pool, run, &first(request("wip_value", "site", ""))).await?;
    assert_eq!(site[0]["code"], "unsupported_dimension");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_with_too_many_sites_keeps_the_days(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    sqlx::raw_sql(
        "ALTER TABLE sim_site_daily DISABLE TRIGGER USER;
         DELETE FROM sim_site_daily",
    )
    .execute(&pool)
    .await?;
    let by_site = first(request("stock_value,cause_scrap", "site", ""));
    assert_eq!(
        json!(faults(&pool, run, &by_site).await?),
        json!([
            {"code": "not_recorded", "field": "by", "metric": "stock_value",
             "message": "This run has no values by site. Possible are policy, condition, trial, day, week.",
             "allowed": ["policy", "condition", "trial", "day", "week"]},
            {"code": "not_recorded", "field": "by", "metric": "cause_scrap",
             "message": "This run has no values by day and site. Possible are policy, condition, trial.",
             "allowed": ["policy", "condition", "trial"]},
        ])
    );
    let days = first(request("stock_value", "day", ""));
    assert_eq!(read(&pool, run, &days).await?["total"], 3);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_stock_of_an_item_adds_the_average_of_its_sites(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let mut stock = first(request("item_stock_quantity,item_stock_value", "trial", ""));
    stock
        .filters
        .ids
        .insert(Dimension::Item, [chart.items[0]].into());
    let answer = read(&pool, chart.run, &stock).await?;
    // (200 * 1 + 100 * 4) / 300 = 2 and (200 * 10 + 100 * 1) / 300 = 7. The costs are 2 and 3.
    assert_eq!(
        answer["rows"][0]["values"],
        json!({"item_stock_quantity": {"value": "9"}, "item_stock_value": {"value": "25"}})
    );
    assert_eq!(
        answer["rows"][1]["values"]["item_stock_quantity"],
        json!({"value": "9.666667"})
    );
    let item = json!([{"key": "item", "label": "Item", "type": "id", "members": [
        {"value": chart.items[0].to_string(), "label": "test-gear", "name": "test-gear",
         "details": {"unit": "test-units-each"}}]}]);
    assert_eq!(answer["filters"][1], item[0]);

    stock.by = words("week,site");
    let answer = read(&pool, chart.run, &stock).await?;
    let [site, west] = chart.sites.map(|id| id.to_string());
    assert_eq!(
        values(&answer, "item_stock_quantity"),
        [
            json!([{"week": day(0), "site": site}, {"mean": "3"}]),
            json!([{"week": day(0), "site": west}, {"mean": "10"}]),
            json!([{"week": day(7), "site": site}, {"mean": "4"}]),
            json!([{"week": day(7), "site": west}, {"mean": "1"}]),
        ]
    );
    // The first day has all units of its week. A date filter leaves the other days out.
    stock.by = words("day");
    let answer = read(&pool, chart.run, &stock).await?;
    let days = ["26", "0", "0", "0", "0", "0", "0", "5"]
        .into_iter()
        .zip(0..);
    let days = days.map(|(mean, offset)| json!([{"day": day(offset)}, {"mean": mean}]));
    let days: Vec<_> = days.collect();
    assert_eq!(values(&answer, "item_stock_quantity"), days);
    // 6 units of 2 and 20 units of 3.
    assert_eq!(
        answer["rows"][0]["values"]["item_stock_value"]["mean"],
        "72"
    );
    let mut some = stock.clone();
    some.filters.day.from = Some(day(6));
    let answer = read(&pool, chart.run, &some).await?;
    assert_eq!(values(&answer, "item_stock_quantity"), days[6..]);
    some.filters.week.list = Some([day(0)].into());
    let answer = read(&pool, chart.run, &some).await?;
    assert_eq!(values(&answer, "item_stock_quantity"), days[6..7]);
    // Two single days. The days between them are not in the answer.
    some = stock.clone();
    some.filters.day.list = Some([day(0), day(7)].into());
    let answer = read(&pool, chart.run, &some).await?;
    let both = [days[0].clone(), days[7].clone()];
    assert_eq!(values(&answer, "item_stock_quantity"), both);
    some.by = words("site");
    let answer = read(&pool, chart.run, &some).await?;
    // (100 * 6 + 100 * 4) / 200 and (100 * 20 + 100 * 1) / 200.
    let [site, west] = chart.sites.map(|id| id.to_string());
    let sites = [(site, "5"), (west, "10.5")];
    assert_eq!(
        values(&answer, "item_stock_quantity"),
        sites.map(|(site, mean)| json!([{"site": site}, {"mean": mean}]))
    );
    some.filters.day.list = Some([day(30)].into());
    assert_eq!(read(&pool, chart.run, &some).await?["total"], 0);
    // (100 * 26 + 50 * 0) / 150.
    some = stock.clone();
    some.by = words("policy");
    some.filters.day.to = Some(day(1));
    let answer = read(&pool, chart.run, &some).await?;
    let mean = &answer["rows"][0]["values"]["item_stock_quantity"]["mean"];
    assert_eq!(mean, "17.333333");
    stock.by = words("week,site");
    // This item has no stock history.
    stock
        .filters
        .ids
        .insert(Dimension::Item, [chart.items[1]].into());
    let answer = read(&pool, chart.run, &stock).await?;
    assert_eq!((&answer["total"], &answer["rows"]), (&json!(0), &json!([])));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_answer_with_too_many_daily_values_is_refused_before_the_read(
    pool: PgPool,
) -> TestResult {
    let chart = store(&pool, true).await?;
    let (run, items) = (chart.run, [chart.items[0]]);
    // Invented days until the year 2162. Two sites with five trials have 500,000 rows.
    let fill = async |days: i32| -> sqlx::Result<()> {
        let sql = format!(
            "ALTER TABLE sim_item_daily DISABLE TRIGGER USER;
             ALTER TABLE sim_center_daily DISABLE TRIGGER USER;
             UPDATE sim_item_daily SET seconds = array_fill(1, ARRAY[{days}]),
                 unit_seconds = array_fill(1, ARRAY[5 * {days}]),
                 empty_seconds = array_fill(0, ARRAY[5 * {days}]);
             UPDATE sim_center_daily SET open_seconds = array_fill(1, ARRAY[{days}]),
                 setup_seconds = array_fill(0, ARRAY[5 * {days}]),
                 run_seconds = array_fill(1, ARRAY[5 * {days}]),
                 standard_seconds = array_fill(1, ARRAY[5 * {days}]),
                 stop_seconds = array_fill(0, ARRAY[5 * {days}]),
                 stop_once_seconds = array_fill(0, ARRAY[5 * {days}])"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await?;
        Ok(())
    };
    let chart_of = |metric: &str, by: &str, item: bool| {
        let mut request = first(request(metric, by, ""));
        if item {
            request.filters.ids.insert(Dimension::Item, items.into());
        }
        request.limit = 1;
        request
    };
    fill(50_001).await?;
    let refused = json!([{
        "code": "too_many_rows", "field": "by", "metric": null, "allowed": null,
        "message": "The answer has 500010 rows. The limit is 500000. Select one policy, fewer \
                    days, fewer records or fewer dimensions."
    }]);
    let mut stock = chart_of("item_stock_quantity", "site,day,trial", true);
    let mut load = chart_of("load_pct", "work_center,day,trial", false);
    for request in [&mut stock, &mut load] {
        assert_eq!(json!(faults(&pool, run, request).await?), refused);
        request.base_policy = Some(1);
        assert_eq!(json!(faults(&pool, run, request).await?), refused);
        request.base_policy = None;
    }
    // Weeks, fewer days or one trial make the same request small enough.
    stock.by = words("site,week,trial");
    let weeks = read(&pool, run, &stock).await?;
    assert_eq!(weeks["total"], 71_430);
    load.filters.day.to = Some(day(49_999));
    assert_eq!(read(&pool, run, &load).await?["total"], 500_000);
    load.filters.day.to = None;
    load.filters.trial = Some([3].into());
    assert_eq!(read(&pool, run, &load).await?["total"], 100_002);
    Ok(())
}

/// Replaces the daily stock by the weekly rows that a run had before migration 0024.
async fn keep_only_weeks(pool: &PgPool, chart: &ChartRun) -> TestResult {
    // The run has ended, so the test turns the guards off.
    let guards = |state: &str| {
        format!(
            "ALTER TABLE sim_item_stock {state} TRIGGER USER;
             ALTER TABLE sim_item_daily {state} TRIGGER USER;"
        )
    };
    let mut db = pool.acquire().await?;
    let off = guards("DISABLE") + "DELETE FROM sim_item_daily;";
    sqlx::raw_sql(sqlx::AssertSqlSafe(off))
        .execute(&mut *db)
        .await?;
    sqlx::query(
        "INSERT INTO sim_item_stock
         SELECT $1, 1, 1, $2, site, week, seconds, cost, quantity, '{0,0,0,0,0}'
         FROM (VALUES ($3::uuid, $5::date, 200, 2, '{1,2,3,4,5}'::numeric[]),
                      ($3, $6, 100, 2, '{4,4,4,4,4}'),
                      ($4, $5, 200, 3, '{10,10,10,10,10}'),
                      ($4, $6, 100, 3, '{1,1,1,1,1}')) v(site, week, seconds, cost, quantity)",
    )
    .bind(chart.run)
    .bind(chart.items[0])
    .bind(chart.sites[0])
    .bind(chart.sites[1])
    .bind(day(0))
    .bind(day(7))
    .execute(&mut *db)
    .await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(guards("ENABLE")))
        .execute(&mut *db)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_old_run_keeps_its_stock_by_week(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let mut requests = Vec::new();
    for by in ["week,site", "item,week", "item,trial", "item,site,policy"] {
        let mut stock = first(request("item_stock_quantity,item_stock_value", by, ""));
        let item = [chart.items[0]].into();
        stock.filters.ids.insert(Dimension::Item, item);
        requests.push(stock);
    }
    let mut last = requests[0].clone();
    last.filters.week.from = Some(day(7));
    requests.push(last);
    let mut new = Vec::new();
    for stock in &requests {
        new.push(read(&pool, chart.run, stock).await?);
    }
    keep_only_weeks(&pool, &chart).await?;
    for (stock, new) in requests.iter().zip(&new) {
        let old = read(&pool, chart.run, stock).await?;
        assert!(old["total"].as_u64() > Some(0));
        assert_eq!(old, *new, "{:?}", stock.by);
    }

    let reason = "This old run has the stock of some items for each week and not for each day.";
    let possible = json!(["policy", "condition", "trial", "week", "item", "site"]);
    let list = json!(list_metrics(&pool, Some(chart.run)).await?);
    let metrics = list["metrics"].as_array().ok_or("metrics")?;
    let metric = metrics.iter().find(|row| row["key"] == "item_stock_value");
    let metric = metric.ok_or("item_stock_value")?;
    assert_eq!(
        json!([metric["dimensions"], metric["available"], metric["reason"]]),
        json!([possible, true, reason])
    );
    let days = first(request("item_stock_value", "item,day", ""));
    assert_eq!(
        json!(faults(&pool, chart.run, &days).await?),
        json!([{"code": "not_recorded", "field": "by", "metric": "item_stock_value",
                "message": format!(
                    "{reason} Possible are policy, condition, trial, week, item, site."
                ),
                "allowed": possible}])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_filter_selects_its_rows(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let none = Uuid::now_v7();
    let ids = |dimension, id: Uuid| MetricFilters {
        ids: [(dimension, [id].into())].into(),
        ..MetricFilters::default()
    };
    let dated = |change: fn(&mut MetricFilters)| {
        let mut filters = MetricFilters::default();
        change(&mut filters);
        filters
    };
    let cases = [
        ("all", MetricFilters::default(), "3"),
        ("item", ids(Dimension::Item, chart.items[0]), "2"),
        ("site", ids(Dimension::Site, chart.sites[0]), "3"),
        ("other site", ids(Dimension::Site, chart.sites[1]), "0"),
        ("customer", ids(Dimension::Customer, chart.customer), "3"),
        ("order", ids(Dimension::Order, chart.orders[1]), "1"),
        ("line", ids(Dimension::Line, chart.lines[1]), "1"),
        ("unknown line", ids(Dimension::Line, none), "0"),
        (
            "day",
            dated(|f| f.day.list = Some([day(0), day(3)].into())),
            "2",
        ),
        ("from", dated(|f| f.day.from = Some(day(1))), "1"),
        ("week", dated(|f| f.week.list = Some([day(7)].into())), "1"),
        ("last week", dated(|f| f.week.to = Some(day(0))), "2"),
    ];
    for (name, filters, expected) in cases {
        let mut lines = request("lines_due", "policy", "max");
        lines.filters = filters;
        lines.filters.policy = Some([1, 7].into());
        let answer = read(&pool, chart.run, &lines).await?;
        let found = &answer["rows"][0]["values"]["lines_due"]["max"];
        let expected = if expected == "0" {
            Value::Null
        } else {
            json!(expected)
        };
        assert_eq!(*found, expected, "{name}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn members_have_numbers_names_and_the_settings_of_a_policy(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let lines = first(request("lines_due", "line", ""));
    let answer = read(&pool, chart.run, &lines).await?;
    let member = &answer["dimensions"][0]["members"][1];
    assert_eq!(
        (&member["label"], &member["name"]),
        (&json!("test-first-2"), &Value::Null)
    );
    assert_eq!(
        member["details"],
        json!({"order": "test-first", "item": "test-gear", "item_name": "test-gear",
               "site": "test-site", "customer": "test-customer", "customer_name": "test-customer",
               "need_date": day(0), "quantity": "5", "unit": "test-units-each"})
    );
    let mut second = request("lines_due", "line", "");
    second.filters.policy = Some([2].into());
    let other = read(&pool, chart.run, &second).await?;
    assert_eq!(
        other["dimensions"][0]["members"][1]["details"]["quantity"],
        "50"
    );
    let policy = |number: u32, name: &str, combine_days: u32| {
        json!({"value": number, "label": name, "name": null, "details": {
            "replan_days": 1, "combine_days": combine_days, "capacity_limit_pct": "90",
            "plan_capacity": true}})
    };
    assert_eq!(
        answer["filters"],
        json!([{"key": "policy", "label": "Policy", "type": "number",
                "members": [policy(1, "base", 7)]}])
    );
    let policies = request("stock_value", "policy", "");
    let answer = read(&pool, chart.run, &policies).await?;
    let both = json!([policy(1, "base", 7), policy(2, "combine 30", 30)]);
    assert_eq!(answer["dimensions"][0]["members"], both);
    // Only the values of the page have a text.
    let mut page = first(request("lines_due", "order", ""));
    page.limit = 1;
    page.sort = words("-order");
    let answer = read(&pool, chart.run, &page).await?;
    assert_eq!(
        answer["dimensions"][0]["members"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        answer["dimensions"][0]["members"][0]["label"],
        "test-second"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_planner_can_delete_the_sales_data_after_a_run(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let deleted = [
        ("sales_order_line", chart.lines[0], Dimension::Line),
        ("sales_order_line", chart.lines[1], Dimension::Line),
        ("sales_order_line", chart.lines[2], Dimension::Line),
        ("sales_order", chart.orders[0], Dimension::Order),
        ("sales_order", chart.orders[1], Dimension::Order),
        ("customer", chart.customer, Dimension::Customer),
    ];
    for (table, id, dimension) in deleted {
        let lines = first(request("lines_due", dimension.key(), "sum"));
        let before = read(&pool, chart.run, &lines).await?;
        let sql = format!("DELETE FROM {table} WHERE id = $1");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .execute(&pool)
            .await?;
        let mut after = read(&pool, chart.run, &lines).await?;
        assert_eq!(before["total"], after["total"], "{table}");
        let members = after["dimensions"][0]["members"].as_array_mut();
        let member =
            members.and_then(|rows| rows.iter_mut().find(|row| row["value"] == id.to_string()));
        let member = member.ok_or("no member")?;
        assert_eq!(member["label"], id.to_string());
        assert_eq!(member["name"], Value::Null);
        if dimension == Dimension::Line {
            // The result still has the other facts.
            assert_eq!(
                member["details"]["need_date"].as_str().map(str::len),
                Some(10)
            );
            assert!(
                member["details"]["item"]
                    .as_str()
                    .is_some_and(|n| n.starts_with("test-"))
            );
        }
    }
    let by_customer = first(request("lines_due", "customer", "sum"));
    let answer = read(&pool, chart.run, &by_customer).await?;
    assert_eq!(answer["rows"][0]["values"]["lines_due"]["sum"], "15");
    Ok(())
}

/// Returns the code, the parameter, the metric and the message of each fault.
async fn faults(pool: &PgPool, run: Uuid, request: &MetricRequest) -> TestResult<Vec<Value>> {
    let answer = read_metrics(pool, run, request).await;
    let Err(error) = answer else {
        return Err(format!("no fault: {request:?}").into());
    };
    assert!(error.is_invalid_metric_request(), "{error}");
    let faults = error.metric_faults().iter().map(|fault| json!(fault));
    Ok(faults.collect())
}

#[sqlx::test(migrations = "../../migrations")]
async fn monthly_stock_and_four_sales_dimensions_use_the_stored_rows(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let stock = first(request("stock_value", "month", ""));
    let answer = read(&pool, chart.run, &stock).await?;
    // The daily means are 30, 20 and 3. The middle day lasts half as long.
    assert_eq!(
        values(&answer, "stock_value"),
        [json!([{"month": "2026-01-01"}, {"mean": "17.2"}])]
    );

    let sales = first(request("lines_due", "item,site,order,line", ""));
    let answer = read(&pool, chart.run, &sales).await?;
    let due = |item: usize, line: usize| {
        json!([{
            "item": chart.items[item].to_string(), "site": chart.sites[0].to_string(),
            "order": chart.orders[item].to_string(), "line": chart.lines[line].to_string()
        }, {"mean": "1"}])
    };
    // The axle sorts before the two gear lines.
    assert_eq!(
        values(&answer, "lines_due"),
        [due(1, 2), due(0, 0), due(0, 1)]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn all_faults_of_a_request_are_in_one_answer(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let two = request("stock_value", "item", "");
    assert_eq!(
        json!(faults(&pool, run, &two).await?),
        json!([
            {"code": "unsupported_dimension", "field": "by", "metric": "stock_value",
             "message": "Stock value has no dimension item. Possible are policy, condition, trial, day, week, site.",
             "allowed": ["policy", "condition", "trial", "day", "week", "site"]},
            {"code": "missing_dimension", "field": "policy", "metric": "stock_value",
             "message": "Add policy to by, or select one policy.", "allowed": null}
        ])
    );
    let mut sorted = first(request("stock_value", "day", "mean"));
    sorted.sort = words("-stock_value.p10");
    let mut filtered = first(request("stock_value", "day", ""));
    filtered.filters.late_class = Some([LateClass::OnTime].into());
    let mut several = request("stock_value", "day", "");
    several.filters.policy = Some([1, 2].into());
    let cases = [
        (
            request("", "", ""),
            vec![("missing_parameter", "metric"), ("missing_parameter", "by")],
        ),
        (
            first(request("cost", "day", "")),
            vec![("unknown_metric", "metric")],
        ),
        (
            first(request("stock_value", "quarter", "")),
            vec![("unknown_dimension", "by")],
        ),
        (
            first(request("stock_value", "day", "p95")),
            vec![("unknown_statistic", "stat")],
        ),
        (
            first(request(
                "stock_value,wip_value,transit_value,setup_hours,run_hours",
                "policy",
                "",
            )),
            vec![("too_many", "metric")],
        ),
        (
            first(request(
                "lines_due",
                "policy,condition,day,customer,item,site,order,line",
                "",
            )),
            vec![("too_many", "by")],
        ),
        (
            first(request("stock_value,stock_value", "day,day", "p10,p10")),
            vec![
                ("repeated_value", "metric"),
                ("repeated_value", "by"),
                ("repeated_value", "stat"),
            ],
        ),
        (
            first(request("stock_value", "day", "sum")),
            vec![("unsupported_statistic", "stat")],
        ),
        (
            first(request("lines_due", "trial", "mean")),
            vec![("statistic_of_one_trial", "stat")],
        ),
        (sorted, vec![("unsupported_sort", "sort")]),
        (filtered, vec![("unsupported_dimension", "late_class")]),
        (several, vec![("missing_dimension", "policy")]),
        (
            request("load_pct", "site", ""),
            vec![
                ("unsupported_dimension", "by"),
                ("missing_dimension", "policy"),
            ],
        ),
        (
            first(request("item_stock_value", "week", "")),
            vec![("missing_dimension", "item")],
        ),
    ];
    for (request, expected) in cases {
        let found = faults(&pool, run, &request).await?;
        let found: Vec<_> = found
            .iter()
            .map(|row| (&row["code"], &row["field"]))
            .collect();
        let expected: Vec<_> = expected.iter().map(|(a, b)| (json!(a), json!(b))).collect();
        let expected: Vec<_> = expected.iter().map(|(a, b)| (a, b)).collect();
        assert_eq!(found, expected, "{request:?}");
    }
    Ok(())
}

/// Gives each trial two work centers that share one station.
async fn add_work_centers(pool: &PgPool, run: Uuid) -> TestResult<[Uuid; 2]> {
    // The catalog does not need them, because a planner can delete a work center.
    let centers = [Uuid::now_v7(), Uuid::now_v7()];
    let mut db = pool.acquire().await?;
    sqlx::raw_sql("ALTER TABLE sim_result DISABLE TRIGGER USER")
        .execute(&mut *db)
        .await?;
    for trial in 1..=5_i64 {
        let hours = |id: Uuid, setup: i64| {
            let id = ExtKey(id.to_string());
            work_center_hours(id, setup.into(), 1.into(), trial.into(), 100.into())
        };
        let hours = json!([hours(centers[0], trial), hours(centers[1], 10 * trial)]);
        sqlx::query(
            "UPDATE sim_result SET work_centers = $3::text::jsonb, setup_hours = 11 * trial,
                    stop_hours = trial WHERE sim_run_id = $1 AND trial = $2",
        )
        .bind(run)
        .bind(trial)
        .bind(hours.to_string())
        .execute(&mut *db)
        .await?;
    }
    sqlx::raw_sql("ALTER TABLE sim_result ENABLE TRIGGER USER")
        .execute(&mut *db)
        .await?;
    Ok(centers)
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_shared_station_never_counts_twice(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let centers = add_work_centers(&pool, run).await?;
    let with = |mut request: MetricRequest, ids: &[Uuid]| {
        let ids = ids.iter().copied().collect();
        request.filters.ids.insert(Dimension::WorkCenter, ids);
        request
    };
    let total = read(&pool, run, &first(request("stop_hours", "policy", "max"))).await?;
    assert_eq!(total["rows"][0]["values"]["stop_hours"]["max"], "5");
    // The sum of both work centers is 10, but the station stopped for 5 hours.
    let both = with(first(request("stop_hours", "policy", "max")), &centers);
    assert_eq!(
        json!(faults(&pool, run, &both).await?),
        json!([{"code": "missing_dimension", "field": "work_center", "metric": "stop_hours",
                "message": "Add work_center to by, or select one work center.", "allowed": null}])
    );
    let one = with(both.clone(), &centers[1..]);
    let answer = read(&pool, run, &one).await?;
    assert_eq!(answer["rows"][0]["values"]["stop_hours"]["max"], "5");
    // The rows are from before the stops in open hours. They have no value and not 0.
    let old = first(request("stop_open_hours", "work_center", "mean,count"));
    let answer = read(&pool, run, &old).await?;
    for row in answer["rows"].as_array().ok_or("rows")? {
        let values = &row["values"]["stop_open_hours"];
        assert_eq!(values, &json!({"mean": null, "count": 0}));
    }
    assert_eq!(answer["total"], 2);
    let mut apart = both.clone();
    apart.by = words("policy,work_center");
    assert_eq!(read(&pool, run, &apart).await?["total"], 2);

    let list = json!(list_metrics(&pool, Some(run)).await?);
    for metric in list["metrics"].as_array().ok_or("metrics")? {
        let single = if ["stop_hours", "stop_open_hours"]
            .contains(&metric["key"].as_str().unwrap_or_default())
        {
            json!(["work_center"])
        } else {
            json!([])
        };
        assert_eq!(metric["single_value"], single, "{}", metric["key"]);
    }

    // Hours of work belong to one work center, so their sum is exact.
    let mut setup = with(first(request("setup_hours", "trial", "")), &centers);
    setup.filters.trial = Some([2, 4].into());
    let answer = read(&pool, run, &setup).await?;
    assert_eq!(
        values(&answer, "setup_hours"),
        [
            json!([{"trial": 2}, {"value": "22"}]),
            json!([{"trial": 4}, {"value": "44"}])
        ]
    );
    Ok(())
}

// A run can have 50,000 trials with the hours of 50 work centers in each of them.
#[sqlx::test(migrations = "../../migrations")]
async fn a_read_decodes_only_the_values_that_it_needs(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    add_work_centers(&pool, run).await?;
    // A list that no reader accepts shows which rows and columns the service reads.
    sqlx::raw_sql(
        "ALTER TABLE sim_result DISABLE TRIGGER USER;
         UPDATE sim_result SET work_centers = '[1]' WHERE policy_number = 2 OR trial = 5",
    )
    .execute(&pool)
    .await?;
    let stock = read(&pool, run, &request("stock_value", "policy", "max")).await?;
    assert_eq!(stock["rows"][1]["values"]["stock_value"]["max"], "15");
    let mut hours = first(request("setup_hours", "work_center", "max"));
    hours.filters.trial = Some([1, 2, 3, 4].into());
    let answer = read(&pool, run, &hours).await?;
    assert_eq!(answer["total"], 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_percent_comes_from_the_sums_of_the_hours(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let run = chart.run;
    let [first_center, second] = chart.centers.map(|id| id.to_string());
    let with = |mut request: MetricRequest, ids: &[Uuid]| {
        let ids = ids.iter().copied().collect();
        request.filters.ids.insert(Dimension::WorkCenter, ids);
        request
    };

    // The first day has 1 + 4 to 1 + 8 of 10 hours, and the second one 2 of 5.
    let one = with(
        first(request("load_pct,efficiency_pct", "day", "min,max,count")),
        &chart.centers[..1],
    );
    let answer = read(&pool, run, &one).await?;
    let null = json!({"min": null, "max": null, "count": 0});
    let mut load = vec![
        json!([{"day": day(0)}, {"min": "50", "max": "90", "count": 5}]),
        json!([{"day": day(1)}, {"min": "40", "max": "40", "count": 5}]),
    ];
    load.extend((2..7).map(|offset| json!([{"day": day(offset)}, (null.clone())])));
    // This day is open without work. The days before it are closed.
    load.push(json!([{"day": day(7)}, {"min": "0", "max": "0", "count": 5}]));
    assert_eq!(values(&answer, "load_pct"), load);
    let efficiency = values(&answer, "efficiency_pct");
    // 5 of 4 hours is fast, and 1 of 2 hours is slow. Without run hours nobody knows.
    assert_eq!(
        efficiency[..2],
        [
            json!([{"day": day(0)}, {"min": "62.5", "max": "125", "count": 5}]),
            json!([{"day": day(1)}, {"min": "50", "max": "50", "count": 5}]),
        ]
    );
    assert!(efficiency[2..].iter().all(|row| row[1] == null));

    // In the week, trial 1 has 1 + 4 + 2 of 15 hours. The average of both days is 45 percent.
    // Its efficiency is 6 of 6 hours.
    let metrics = "load_pct,efficiency_pct,standard_hours,stop_hours";
    let weeks = with(
        first(request(metrics, "week,trial", "")),
        &chart.centers[..1],
    );
    let answer = read(&pool, run, &weeks).await?;
    assert_eq!(
        answer["rows"][0]["values"],
        json!({"load_pct": {"value": "46.666667"}, "efficiency_pct": {"value": "100"},
               "standard_hours": {"value": "6"}, "stop_hours": {"value": "1"}})
    );

    // Both work centers: 7 + 10 of 35 hours, 16 of 16 hours. Their shared station stops once.
    let all = first(request(metrics, "week,trial", ""));
    let answer = read(&pool, run, &all).await?;
    assert_eq!(
        answer["rows"][0]["values"],
        json!({"load_pct": {"value": "48.571429"}, "efficiency_pct": {"value": "100"},
               "standard_hours": {"value": "16"}, "stop_hours": {"value": "1"}})
    );
    let mut each = first(request("stop_hours,run_hours", "work_center,day", "max"));
    each.filters.day.to = Some(day(0));
    let answer = read(&pool, run, &each).await?;
    let row = |center: &str, run: &str| {
        json!({"by": {"work_center": center, "day": day(0)},
               "values": {"stop_hours": {"max": "1"}, "run_hours": {"max": run}}})
    };
    assert_eq!(
        answer["rows"],
        json!([row(&first_center, "8"), row(&second, "10")])
    );
    // The new metrics always use the days, also for the complete run.
    let total = first(request("standard_hours,efficiency_pct", "policy", "max"));
    let answer = read(&pool, run, &total).await?;
    assert_eq!(
        answer["rows"][0]["values"],
        json!({"standard_hours": {"max": "16"}, "efficiency_pct": {"max": "100"}})
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_old_run_has_the_hours_of_its_work_centers_without_days(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let centers = add_work_centers(&pool, run).await?;
    let mut total = first(request("load_pct", "trial", ""));
    let expected = |answer: &Value| {
        // 11 hours of setup and 2 of run in 200 open hours for the first trial.
        assert_eq!(answer["rows"][0]["values"]["load_pct"]["value"], "6.5");
        assert_eq!(answer["total"], 5);
    };
    expected(&read(&pool, run, &total).await?);
    sqlx::raw_sql(
        "ALTER TABLE sim_center_daily DISABLE TRIGGER USER;
         DELETE FROM sim_center_daily",
    )
    .execute(&pool)
    .await?;
    expected(&read(&pool, run, &total).await?);
    total
        .filters
        .ids
        .insert(Dimension::WorkCenter, [centers[1]].into());
    let answer = read(&pool, run, &total).await?;
    assert_eq!(answer["rows"][0]["values"]["load_pct"]["value"], "11");

    let reason = "This run has no hours of work centers by day.";
    let days = first(request("load_pct,standard_hours", "day", ""));
    assert_eq!(
        json!(faults(&pool, run, &days).await?),
        json!([
            {"code": "not_recorded", "field": "by", "metric": "load_pct",
             "message": format!("{reason} Possible are policy, condition, trial, work_center."),
             "allowed": ["policy", "condition", "trial", "work_center"]},
            {"code": "not_recorded", "field": "by", "metric": "standard_hours",
             "message": reason, "allowed": []},
            {"code": "not_recorded", "field": "policy", "metric": "standard_hours",
             "message": reason, "allowed": []},
        ])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_without_charts_answers_by_policy_and_trial(pool: PgPool) -> TestResult {
    let run = store(&pool, false).await?.run;
    let list = json!(list_metrics(&pool, Some(run)).await?);
    let entry = |list: &Value, key: &str| {
        let metrics = list["metrics"].as_array().cloned().unwrap_or_default();
        let entry = metrics.into_iter().find(|metric| metric["key"] == key);
        let entry = entry.unwrap_or_default();
        json!([entry["dimensions"], entry["available"], entry["reason"]])
    };
    for (key, expected) in [
        (
            "stock_value",
            json!([
                ["policy", "condition", "trial"],
                true,
                "This run has no values by day."
            ]),
        ),
        (
            "lines_due",
            json!([
                ["policy", "condition", "trial"],
                true,
                "This run has no single sales lines."
            ]),
        ),
        (
            "job_cost_difference",
            json!([
                ["policy", "condition", "trial"],
                true,
                "This run has no values by day and site."
            ]),
        ),
        (
            "open_late_lines",
            json!([[], false, "This run has no values by day."]),
        ),
        (
            "item_stock_value",
            json!([[], false, "This run has no stock history of items."]),
        ),
        (
            "setup_hours",
            json!([
                ["policy", "condition", "trial", "work_center"],
                true,
                "This run has no hours of work centers by day."
            ]),
        ),
        (
            "efficiency_pct",
            json!([[], false, "This run has no hours of work centers by day."]),
        ),
        (
            "loss_value",
            json!([["policy", "condition", "trial"], true, null]),
        ),
    ] {
        assert_eq!(entry(&list, key), expected, "{key}");
    }
    let all = json!(list_metrics(&pool, None).await?);
    assert_eq!(
        entry(&all, "stock_value"),
        json!([
            ["policy", "condition", "trial", "day", "week", "site"],
            null,
            null
        ])
    );

    let balance = request("stock_value,missed_lines", "policy,trial", "");
    let answer = read(&pool, run, &balance).await?;
    assert_eq!(answer["total"], 10);
    assert_eq!(
        answer["rows"][9]["values"]["stock_value"],
        json!({"value": "15"})
    );
    let days = faults(&pool, run, &first(request("stock_value", "day", ""))).await?;
    assert_eq!(
        json!(days),
        json!([{"code": "not_recorded", "field": "by", "metric": "stock_value",
                "message": "This run has no values by day. Possible are policy, condition, trial.",
                "allowed": ["policy", "condition", "trial"]}])
    );
    let late = faults(&pool, run, &request("days_past_need", "policy", "")).await?;
    assert_eq!(late[0]["message"], "This run has no single sales lines.");
    // The same text for each dimension of by would repeat one fault.
    let stock = request("item_stock_quantity", "item,policy,week", "");
    assert_eq!(
        json!(faults(&pool, run, &stock).await?),
        json!([{"code": "not_recorded", "field": "by", "metric": "item_stock_quantity",
                "message": "This run has no stock history of items.", "allowed": []}])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_a_completed_run_has_values(pool: PgPool) -> TestResult {
    let lines = request("lines_due", "policy", "");
    let missing = read_metrics(&pool, Uuid::now_v7(), &lines).await;
    assert!(missing.is_err_and(|error| error.is_unknown_run()));
    let missing = list_metrics(&pool, Some(Uuid::now_v7())).await;
    assert!(missing.is_err_and(|error| error.is_unknown_run()));

    let mut run = begin(&pool).await?;
    for status in ["running", "failed"] {
        if status == "failed" {
            run.fail("no route", Counters::default()).await?;
        }
        let error = read_metrics(&pool, run.run_id(), &lines)
            .await
            .expect_err(status);
        assert!(error.is_run_without_results(), "{error}");
        let text = format!("The simulation has status '{status}'.");
        assert_eq!(error.to_string().lines().next(), Some(text.as_str()));
        let list = json!(list_metrics(&pool, Some(run.run_id())).await?);
        for metric in list["metrics"].as_array().ok_or("metrics")? {
            assert_eq!(metric["available"], false);
            assert_eq!(metric["reason"], text);
            assert_eq!(metric["dimensions"], json!([]));
        }
    }
    Ok(())
}

/// Gives the run a second condition, in which only the first policy has results.
async fn add_conditions(pool: &PgPool, run: Uuid) -> TestResult {
    let mut db = pool.acquire().await?;
    for table in [
        "sim_result",
        "sim_daily",
        "sim_site_daily",
        "sim_line_result",
        "sim_item_daily",
        "sim_center_daily",
        "sim_vendor_result",
    ] {
        let columns: String = sqlx::query_scalar(
            "SELECT string_agg(attname, ', ') FROM pg_attribute
             WHERE attrelid = $1::regclass AND attnum > 0 AND attname <> 'condition_number'",
        )
        .bind(table)
        .fetch_one(&mut *db)
        .await?;
        // The run has ended, so the test turns the guard off.
        let sql = format!(
            "ALTER TABLE {table} DISABLE TRIGGER USER;
             INSERT INTO {table} (condition_number, {columns})
                 SELECT 2, {columns} FROM {table} WHERE policy_number = 1;
             ALTER TABLE {table} ENABLE TRIGGER USER"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *db)
            .await?;
    }
    sqlx::raw_sql(
        "ALTER TABLE sim_case DISABLE TRIGGER USER;
         INSERT INTO sim_case
             SELECT id, 1, 2, 'completed', NULL, '[]'::jsonb FROM sim_run
             UNION ALL SELECT id, 2, 2, 'failed', E'trial 1: no lot\\n   0: frame', '[]' FROM sim_run;
         ALTER TABLE sim_case ENABLE TRIGGER USER;
         ALTER TABLE sim_run DISABLE TRIGGER USER",
    )
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "UPDATE sim_run SET trials_total = 20, settings = settings || $2::text::jsonb WHERE id = $1",
    )
    .bind(run)
    .bind(
        json!({
            "conditions": [
                {"name": "today"},
                {"name": "slow supplier", "supplier_lead_time_days": {"set": 9}}
            ],
            "condition_matrix": [
                {"name": "today", "condition": 1, "event_variants": {"run_time_pct": 1}},
                {"name": "slow supplier", "condition": 2, "event_variants": {"run_time_pct": 1}}
            ]
        })
        .to_string(),
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_of_today_has_one_condition(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let names: Vec<(i32, String)> = sqlx::query_as(
        "SELECT DISTINCT condition_number, condition_name FROM sim_result WHERE sim_run_id = $1",
    )
    .bind(run)
    .fetch_all(&pool)
    .await?;
    assert_eq!(names, [(1, "stored data".to_owned())]);
    let answer = read(&pool, run, &request("stock_value", "policy,condition", "")).await?;
    // A run without a matrix has the stored data and no variant of an event.
    let entry = json!({"value": 1, "label": "stored data", "name": null,
                       "details": {"event_variants": {}}});
    assert_eq!(answer["dimensions"][1]["members"], json!([entry]));
    assert_eq!(
        (&answer["total"], &answer["failed"]),
        (&json!(2), &json!([]))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_answer_never_mixes_two_conditions(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let run = chart.run;
    add_conditions(&pool, run).await?;
    let list = json!(list_metrics(&pool, Some(run)).await?);
    assert_eq!(
        list["metrics"][0]["required"],
        json!(["policy", "condition"])
    );
    let missing = faults(&pool, run, &request("stock_value", "policy", "")).await?;
    assert_eq!(
        json!(missing),
        json!([{"code": "missing_dimension", "field": "condition", "metric": "stock_value",
                "message": "Add condition to by, or select one condition.", "allowed": null}])
    );

    // The second policy has no rows in the second condition. Every source leaves it out.
    let cases = [(1, 1), (1, 2), (2, 1)];
    for (metric, dated) in [
        ("lines_due", false),
        ("lines_due", true),
        ("stock_value", true),
        ("job_cost_difference", true),
    ] {
        let mut both = request(metric, "policy,condition", "count");
        both.filters.day.from = dated.then(|| day(0));
        let answer = read(&pool, run, &both).await?;
        let rows = cases.map(
            |(policy, condition)| json!([{"policy": policy, "condition": condition}, {"count": 5}]),
        );
        assert_eq!(values(&answer, metric), rows, "{metric} {dated}");
        // The answer says that this is no zero.
        assert_eq!(
            answer["failed"],
            json!([{"policy": 2, "condition": 2, "side": "shown",
                    "error_message": "trial 1: no lot"}])
        );
    }
    let mut second = request("lines_due,stock_value", "policy,week", "");
    second.filters.condition = Some([2].into());
    let answer = read(&pool, run, &second).await?;
    assert_eq!(answer["total"], 2);
    let slow = json!({"value": 2, "label": "slow supplier", "name": null,
                      "details": {"supplier_lead_time_days": {"set": 9},
                                  "event_variants": {"run_time_pct": 1}}});
    assert_eq!(answer["filters"][0]["members"], json!([slow]));
    assert_eq!(answer["failed"].as_array().map(Vec::len), Some(1));
    second.filters.policy = Some([1].into());
    let answer = read(&pool, run, &second).await?;
    assert_eq!(answer["failed"], json!([]));
    second.filters.policy = None;
    // The facts of a line come from a case that has results.
    let mut line = request("lines_due", "line,policy", "");
    line.filters = second.filters.clone();
    let answer = read(&pool, run, &line).await?;
    assert_eq!(
        answer["dimensions"][0]["members"][0]["details"]["quantity"],
        "4"
    );

    let results = wamn_sim::read_run(&pool, run).await?.results;
    let results = results.ok_or("results")?;
    let trials = results.iter().map(|case| case.trials().len());
    assert_eq!(trials.collect::<Vec<_>>(), [5, 5, 5, 0]);
    assert!(results[3].outcome.is_err());
    Ok(())
}

/// Changes the rows of a table of a finished run.
async fn change(pool: &PgPool, table: &str, sql: &str) -> TestResult {
    let sql = format!(
        "ALTER TABLE {table} DISABLE TRIGGER USER; {sql}; ALTER TABLE {table} ENABLE TRIGGER USER"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_value_of_late_lines_comes_from_their_estimated_cost(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let [first, second, third] = chart.lines;
    // The lines have the values 100, 100 and 800. In policy 1 only the last one is late, by
    // 5 days. In policy 2 the first line has no cost and the second one never ships.
    let sql = format!(
        "UPDATE sim_line_result SET days_late = '{{0,0,0,0,0}}',
             open_days = '{{NULL,NULL,NULL,NULL,NULL}}',
             quantity = CASE sales_order_line_id WHEN '{third}' THEN 400 ELSE 50 END;
         UPDATE sim_line_result SET days_late = '{{5,5,5,5,5}}'
             WHERE policy_number = 1 AND sales_order_line_id = '{third}';
         UPDATE sim_line_result SET standard_cost = NULL
             WHERE policy_number = 2 AND sales_order_line_id = '{first}';
         UPDATE sim_line_result SET days_late = '{{NULL,NULL,NULL,NULL,NULL}}',
             open_days = '{{30,30,30,30,30}}'
             WHERE policy_number = 2 AND sales_order_line_id = '{second}'"
    );
    change(&pool, "sim_line_result", &sql).await?;
    let metrics = "value_on_time_pct,late_value_days,not_shipped_value";
    let answer = read(&pool, chart.run, &request(metrics, "policy", "")).await?;
    let row = |policy: u32, values: [Option<&str>; 3]| {
        let [on_time, days, open] = values.map(|value| json!({ "mean": value }));
        json!({"by": {"policy": policy}, "values": {"value_on_time_pct": on_time,
               "late_value_days": days, "not_shipped_value": open}})
    };
    assert_eq!(
        answer["rows"],
        json!([
            row(1, [Some("20"), Some("4000"), Some("0")]),
            row(2, [Some("88.888889"), Some("3000"), Some("100")]),
        ])
    );
    let without = |side: &str| json!({"side": side, "policy": 2, "condition": 1, "lines": 1});
    assert_eq!(answer["without_cost"], json!([without("shown")]));
    // A line without a cost has unknown values and not zero, also in a difference.
    let mut line = request(metrics, "line", "");
    line.filters.policy = Some([1].into());
    line.filters.ids.insert(Dimension::Line, [first].into());
    line.base_policy = Some(2);
    let answer = read(&pool, chart.run, &line).await?;
    let row = &answer["rows"][0];
    assert_eq!(row["values"]["value_on_time_pct"]["mean"], "100");
    for metric in words(metrics) {
        for part in ["base", "difference", "percent"] {
            assert_eq!(row[part][&metric]["mean"], Value::Null, "{metric} {part}");
        }
    }
    assert_eq!(answer["without_cost"], json!([without("base")]));
    // Another metric does not need the cost. A run without single lines has none of the three.
    let answer = read(&pool, chart.run, &request("lines_due", "policy", "")).await?;
    assert_eq!(
        (&answer["without_cost"], &answer["best"]),
        (&Value::Null, &Value::Null)
    );
    change(&pool, "sim_line_result", "DELETE FROM sim_line_result").await?;
    for fault in faults(&pool, chart.run, &request(metrics, "policy", "")).await? {
        assert_eq!(fault["code"], "not_recorded");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_total_has_the_range_of_its_mean(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    // The trials of policy 1 have 1 to 5 and those of policy 2 have 11 to 15.
    let mut range = first(request(
        "stock_value",
        "policy",
        "mean,mean_low,mean_high,count",
    ));
    range.base_policy = Some(2);
    let answer = read(&pool, run, &range).await?;
    let row = &answer["rows"][0];
    assert_eq!(
        row["values"]["stock_value"],
        json!({"mean": "3", "mean_low": "1.037367", "mean_high": "4.962633", "count": 5})
    );
    assert_eq!(
        row["difference"]["stock_value"],
        json!({"mean": "-10", "mean_low": "-10", "mean_high": "-10", "count": 5})
    );
    range.filters.trial = Some([1, 2, 3, 4].into());
    let answer = read(&pool, run, &range).await?;
    assert_eq!(
        answer["rows"][0]["values"]["stock_value"],
        json!({"mean": "2.5", "mean_low": null, "mean_high": null, "count": 4})
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_distance_to_the_best_policy_uses_the_means_of_a_condition(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    add_conditions(&pool, run).await?;
    let wanted = request("stock_value", "policy,condition", "mean,distance_to_best");
    // Policy 2 has no results in condition 2, so nobody knows its largest distance.
    let answer = read(&pool, run, &wanted).await?;
    assert_eq!(
        answer["best"][0]["largest"],
        json!([{"policy": 1, "distance": "0", "condition": 1},
               {"policy": 2, "distance": null, "condition": null}])
    );
    assert_eq!(answer["failed"].as_array().map(Vec::len), Some(1));

    // Policy 1 has the means 10 and 30, and policy 2 has 12 and 20.
    let columns: String = sqlx::query_scalar(
        "SELECT string_agg(attname, ', ') FROM pg_attribute
         WHERE attrelid = 'sim_result'::regclass AND attnum > 0
           AND attname NOT IN ('policy_number', 'policy_name')",
    )
    .fetch_one(&pool)
    .await?;
    let sql = format!(
        "INSERT INTO sim_result (policy_number, policy_name, {columns})
             SELECT 2, 'combine 30', {columns} FROM sim_result
             WHERE policy_number = 1 AND condition_number = 2;
         UPDATE sim_result SET stock_value_avg = CASE
             WHEN policy_number = 1 THEN 20 * condition_number - 10
             ELSE 8 * condition_number + 4 END"
    );
    change(&pool, "sim_result", &sql).await?;
    let done = "UPDATE sim_case SET status = 'completed', error_message = NULL";
    change(&pool, "sim_case", done).await?;
    let mut sorted = wanted.clone();
    sorted.sort = words("-stock_value.distance_to_best");
    let answer = read(&pool, run, &sorted).await?;
    let row = |policy: u32, condition: u32, mean: &str, distance: &str| {
        json!([{"policy": policy, "condition": condition},
               {"mean": mean, "distance_to_best": distance}])
    };
    assert_eq!(
        values(&answer, "stock_value"),
        [
            row(1, 2, "30", "10"),
            row(2, 1, "12", "2"),
            row(1, 1, "10", "0"),
            row(2, 2, "20", "0"),
        ]
    );
    assert_eq!(
        answer["best"],
        json!([{"metric": "stock_value", "policies": 2,
                "best": [{"condition": 1, "policy": 1, "mean": "10"},
                         {"condition": 2, "policy": 2, "mean": "20"}],
                "largest": [{"policy": 2, "distance": "2", "condition": 1},
                            {"policy": 1, "distance": "10", "condition": 2}]}])
    );

    for (metric, by, statistic, base) in [
        ("stock_value", "policy,condition,week", "mean_low", None),
        (
            "stock_value",
            "policy,condition,week",
            "distance_to_best",
            None,
        ),
        (
            "stock_value",
            "policy,condition",
            "distance_to_best",
            Some(1),
        ),
        // More run hours are neither better nor worse.
        ("run_hours", "policy,condition", "distance_to_best", None),
    ] {
        let mut wrong = request(metric, by, statistic);
        wrong.base_policy = base;
        let found = faults(&pool, run, &wrong).await?;
        assert_eq!(found.len(), 1, "{metric} {by} {statistic}");
        assert_eq!(found[0]["code"], "unsupported_statistic");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_policy_that_is_always_on_time_is_the_best_one(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let days_late = |filter: &str, days: u32| {
        format!(
            "UPDATE sim_result SET lines_on_time = 0, lines_late = 3, average_days_late = {days},
                 max_days_late = {days} WHERE {filter}"
        )
    };
    change(&pool, "sim_result", &days_late("policy_number = 2", 3)).await?;
    let metrics = "average_days_late,max_days_late,average_days_late_all";
    let wanted = request(metrics, "policy", "mean,distance_to_best");
    let largest = |policy: u32, distance: Option<&str>| json!({"policy": policy, "distance": distance, "condition": distance.map(|_| 1)});
    let check = async |mean: &str, distances: [Value; 2]| -> TestResult {
        let answer = read(&pool, run, &wanted).await?;
        let best = answer["best"].as_array().ok_or("best")?;
        assert_eq!(best.len(), 3);
        for row in best {
            let expected =
                json!([{"condition": 1, "policy": distances[0]["policy"], "mean": mean}]);
            assert_eq!(row["best"], expected, "{row}");
            assert_eq!(row["largest"], json!(distances), "{row}");
        }
        Ok(())
    };
    // Policy 1 has no average, because all its lines are on time.
    check("0", [largest(1, Some("0")), largest(2, Some("3"))]).await?;
    let answer = read(&pool, run, &wanted).await?;
    assert_eq!(
        answer["rows"][0]["values"]["average_days_late"],
        json!({"mean": null, "distance_to_best": "0"})
    );
    // One late trial does not make it worse than a policy that is late in each trial.
    let one = days_late("policy_number = 1 AND trial = 5", 5);
    change(&pool, "sim_result", &one).await?;
    check("1", [largest(1, Some("0")), largest(2, Some("2"))]).await?;
    // Without due lines nobody knows the days.
    let none = "UPDATE sim_result SET lines_due = 0, lines_on_time = 0, lines_late = 0,
                    average_days_late = NULL, max_days_late = NULL WHERE policy_number = 1";
    change(&pool, "sim_result", none).await?;
    check("3", [largest(2, Some("0")), largest(1, None)]).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn metric_pages_check_chart_sizes_before_reading_values(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    add_work_centers(&pool, run).await?;
    let requests = [
        ("stock_value", "day", 400_000),
        ("job_cost_difference", "site", 300_000),
        ("vendor_orders", "vendor", 40_000_000),
        ("setup_hours", "work_center", 40_000_000),
    ]
    .map(|(metric, by, limit)| (first(request(metric, by, "mean")), limit));
    for (query, _) in &requests {
        assert!(read_metrics(&pool, run, query).await?.total > 0);
    }
    // Simulate larger counts with the same small tables. The center entries cannot decode.
    sqlx::raw_sql("ALTER TABLE sim_run DISABLE TRIGGER USER;
        UPDATE sim_run SET trials_total = 2000;
        ALTER TABLE sim_result DISABLE TRIGGER USER;
        UPDATE sim_result SET work_centers = to_jsonb(array_fill(1,ARRAY[40001]));
        ALTER TABLE sim_daily RENAME TO original_days;
        CREATE VIEW sim_daily AS SELECT d.* FROM original_days d CROSS JOIN generate_series(1,134);
        ALTER TABLE sim_site_daily RENAME TO original_sites;
        CREATE VIEW sim_site_daily AS SELECT s.* FROM original_sites s CROSS JOIN generate_series(1,51);
        ALTER TABLE sim_vendor_result RENAME TO original_vendors;
        CREATE VIEW sim_vendor_result AS SELECT v.* FROM original_vendors v CROSS JOIN generate_series(1,40001)")
        .execute(&pool).await?;
    for (query, limit) in requests {
        let errors = faults(&pool, run, &query).await?;
        assert_eq!(errors[0]["code"], "too_many_rows");
        assert!(
            errors[0]["message"]
                .to_string()
                .contains(&format!("limit is {limit}."))
        );
    }
    Ok(())
}
