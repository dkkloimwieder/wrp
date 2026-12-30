//! Metrics of a simulation over HTTP: the examples of the interface, the list and the faults.
//! Stock distributions count both trials and items.

#[path = "../../wamn-sim/tests/common/chart_run.rs"]
#[expect(
    dead_code,
    reason = "the tests of the library also use the other records"
)]
mod chart_run;
mod common;

use anyhow::{Context, Result};
use chart_run::{TestResult, begin, store};
use mrp_core::fixture::day;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

async fn call(pool: &PgPool, path: &str, status: u16) -> Result<Value> {
    let reply = common::request(pool, "GET", path, "", b"").await?;
    assert_eq!(reply.status, status, "{path} {}", reply.body);
    assert_eq!(reply.content_type, "application/json");
    Ok(serde_json::from_str(&reply.body)?)
}

/// Reads metrics of a run with this query.
async fn read(pool: &PgPool, run: Uuid, query: &str) -> Result<Value> {
    call(pool, &format!("/api/simulation/{run}/metric?{query}"), 200).await
}

fn metric(key: &str, label: &str, unit: &str, basis: &str) -> Value {
    json!({"key": key, "label": label, "unit": unit, "better": "lower", "date_basis": basis,
           "difference_unit": null})
}

fn policy(number: u32, name: &str, combine_days: u32) -> Value {
    json!({"value": number, "label": name, "name": null, "details": {
        "replan_days": 1, "combine_days": combine_days, "capacity_limit_pct": "90",
        "plan_capacity": true}})
}

fn dimension(key: &str, label: &str, value_type: &str, members: &Value) -> Value {
    json!({"key": key, "label": label, "type": value_type, "members": members})
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_charts_of_the_interface_have_their_documented_form(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let run = chart.run;
    let both = json!([policy(1, "base", 7), policy(2, "combine 30", 30)]);
    let base = json!([dimension(
        "policy",
        "Policy",
        "number",
        &json!([policy(1, "base", 7)])
    )]);

    // 1. Stock value for each day and policy.
    let answer = read(
        &pool,
        run,
        "metric=stock_value&by=day,policy&stat=mean,p10,p90&limit=2",
    )
    .await?;
    let row = |number: u32, values: [&str; 3]| {
        let [mean, p10, p90] = values;
        json!({"by": {"day": day(0), "policy": number},
               "values": {"stock_value": {"mean": mean, "p10": p10, "p90": p90}}})
    };
    assert_eq!(
        answer,
        json!({
            "metrics": [metric("stock_value", "Stock value", "money", "calendar_day")],
            "statistics": ["mean", "p10", "p90"],
            "dimensions": [
                dimension("day", "Day", "date", &Value::Null),
                dimension("policy", "Policy", "number", &both)
            ],
            "filters": [],
            "base": null,
            "failed": [],
            "rows": [row(1, ["30", "10", "50"]), row(2, ["100", "100", "100"])],
            "total": 6
        })
    );

    // 2. Heat map of the class of days late by item.
    let query = "metric=lines_due&by=item,late_class&policy=1&stat=mean,sum";
    let answer = read(&pool, run, query).await?;
    assert_eq!((&answer["total"], &answer["filters"]), (&json!(9), &base));
    let [items, classes] = [0, 1].map(|place| &answer["dimensions"][place]["members"]);
    let labels = |members: &Value| -> Vec<Value> {
        let members = members.as_array().cloned().unwrap_or_default();
        members
            .iter()
            .map(|member| member["label"].clone())
            .collect()
    };
    assert_eq!(labels(items), ["test-axle", "test-gear"]);
    assert_eq!(items[0]["details"], json!({"unit": "test-units-each"}));
    assert_eq!(
        labels(classes),
        [
            "On time",
            "1 day",
            "2 to 3 days",
            "4 to 7 days",
            "8 to 14 days",
            "15 to 30 days",
            "More than 30 days",
            "Not shipped"
        ]
    );

    // 3. Heat map by need week.
    let query = format!(
        "metric=lines_due&by=week,late_class&policy=1&week_to={}",
        day(0)
    );
    let answer = read(&pool, run, &query).await?;
    assert_eq!(answer["total"], 5);
    let first = json!({"by": {"week": day(0), "late_class": "0"}, "values": {"lines_due": {"mean": "1.2"}}});
    assert_eq!(answer["rows"][0], first);
    assert_eq!(answer["filters"], base);

    // 4. Balance of stock value and missed lines by policy and trial.
    let answer = read(
        &pool,
        run,
        "metric=stock_value,missed_lines&by=policy,trial&limit=1",
    )
    .await?;
    assert_eq!(answer["statistics"], json!(["value"]));
    assert_eq!(
        answer["rows"],
        json!([{"by": {"policy": 1, "trial": 1},
                "values": {"stock_value": {"value": "1"}, "missed_lines": {"value": "0"}}}])
    );
    assert_eq!(
        answer["dimensions"][1],
        dimension("trial", "Trial", "number", &Value::Null)
    );

    // 5. Lateness of single sales lines, the worst first.
    let query = "metric=days_past_need,lines_not_shipped&by=line&policy=1&stat=mean,p90,max\
                 &sort=-days_past_need.p90&limit=1";
    let answer = read(&pool, run, query).await?;
    let worst = chart.lines[2].to_string();
    assert_eq!(
        answer["rows"][0],
        // 0, 2 and 40 days late, and two open lines with 0 days.
        json!({"by": {"line": worst}, "values": {
            "days_past_need": {"mean": "8.4", "p90": "40", "max": "40"},
            "lines_not_shipped": {"mean": "0.4", "p90": "1", "max": "1"}}})
    );
    let member = &answer["dimensions"][0]["members"][0];
    assert_eq!(
        (&member["value"], &member["label"]),
        (&json!(worst), &json!("test-second-1"))
    );
    assert_eq!(member["details"]["quantity"], "6");

    // 6. Stock quantity of one item over time.
    let query = format!(
        "metric=item_stock_quantity&by=week,policy&item={}&stat=mean,p10,p90&limit=1",
        chart.items[0]
    );
    let answer = read(&pool, run, &query).await?;
    assert_eq!(
        answer["rows"],
        json!([{"by": {"week": day(0), "policy": 1},
                "values": {"item_stock_quantity": {"mean": "13", "p10": "11", "p90": "15"}}}])
    );
    assert_eq!(answer["filters"][0]["members"][0]["label"], "test-gear");
    // The first day has all units of its week.
    let query = query.replace("week", "day");
    let answer = read(&pool, run, &query).await?;
    assert_eq!(answer["total"], 8);
    assert_eq!(
        answer["rows"],
        json!([{"by": {"day": day(0), "policy": 1},
                "values": {"item_stock_quantity": {"mean": "26", "p10": "22", "p90": "30"}}}])
    );

    // Load and efficiency of one work center for each week.
    let query = format!(
        "metric=load_pct,efficiency_pct&by=week,policy&work_center={}&stat=mean,p10,p90&limit=1",
        chart.centers[0]
    );
    let answer = read(&pool, run, &query).await?;
    assert_eq!(answer["total"], 2);
    // (1 + 4 + 2) of 15 hours to (1 + 8 + 2) of them, and 6 of 6 hours to 6 of 10.
    assert_eq!(
        answer["rows"],
        json!([{"by": {"week": day(0), "policy": 1}, "values": {
            "load_pct": {"mean": "60", "p10": "46.666667", "p90": "73.333333"},
            "efficiency_pct": {"mean": "77.476191", "p10": "60", "p90": "100"}}}])
    );

    // 7. Cost difference of the completed jobs over time and by site.
    let answer = read(
        &pool,
        run,
        "metric=job_cost_difference&by=week,site&policy=1&stat=min,p25,p75&limit=1",
    )
    .await?;
    assert_eq!(answer["statistics"], json!(["min", "p25", "p75"]));
    assert_eq!(
        answer["rows"],
        json!([{"by": {"week": day(0), "site": chart.sites[0].to_string()},
                "values": {"job_cost_difference": {"min": "-1", "p25": "-1", "p75": "8"}}}])
    );
    assert_eq!(
        answer["metrics"],
        json!([metric(
            "job_cost_difference",
            "Cost of completed jobs above the estimate",
            "money",
            "calendar_day"
        )])
    );

    // 8. Two meanings of a week in one answer.
    let answer = read(
        &pool,
        run,
        "metric=stock_value,missed_lines&by=week&policy=1&limit=1",
    )
    .await?;
    assert_eq!(
        answer["metrics"],
        json!([
            metric("stock_value", "Stock value", "money", "calendar_day"),
            metric("missed_lines", "Missed lines", "count", "need_date")
        ])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_base_has_the_documented_form(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let query = "metric=stock_value&by=day&policy=2&base_policy=1&stat=mean,p10,count&limit=1";
    let answer = read(&pool, run, query).await?;
    let mut stock = metric("stock_value", "Stock value", "money", "calendar_day");
    stock["difference_unit"] = json!("money");
    // The base has 10 to 50, and the shown policy always has 100.
    assert_eq!(
        answer,
        json!({
            "metrics": [stock],
            "statistics": ["mean", "p10", "count"],
            "dimensions": [dimension("day", "Day", "date", &Value::Null)],
            "filters": [dimension(
                "policy",
                "Policy",
                "number",
                &json!([policy(2, "combine 30", 30)])
            )],
            "base": {"policy": {"value": 1, "label": "base"}, "condition": null,
                     "difference": "by_trial", "trials": 5},
            "failed": [],
            "rows": [{
                "by": {"day": day(0)},
                "values": {"stock_value": {"mean": "100", "p10": "100", "count": 5}},
                "base": {"stock_value": {"mean": "30", "p10": "10", "count": 5}},
                "difference": {"stock_value": {"mean": "70", "p10": "50", "count": 5}},
                "percent": {"stock_value": {"mean": "233.333333", "p10": "166.666667"}}
            }],
            "total": 3
        })
    );
    let answer = read(&pool, run, &format!("{query}&difference=of_statistics")).await?;
    assert_eq!(answer["base"]["difference"], "of_statistics");
    assert_eq!(
        (
            &answer["rows"][0]["difference"],
            &answer["rows"][0]["percent"]
        ),
        (
            &json!({"stock_value": {"mean": "70", "p10": "90"}}),
            &json!({"stock_value": {"mean": "233.333333", "p10": "900"}})
        )
    );
    let path = format!("/api/simulation/{run}/metric?metric=stock_value&by=policy&base_policy=3");
    let answer = call(&pool, &path, 422).await?;
    assert_eq!(answer["errors"][0]["code"], "unknown_base");
    Ok(())
}

/// Returns all sets of one to three entries.
fn sets(keys: &[String]) -> Vec<Vec<&str>> {
    let mut sets = vec![Vec::new()];
    for key in keys {
        for index in 0..sets.len() {
            if sets[index].len() < 3 {
                let mut next = sets[index].clone();
                next.push(key.as_str());
                sets.push(next);
            }
        }
    }
    sets.retain(|set| !set.is_empty());
    sets
}

fn texts(value: &Value) -> Vec<String> {
    let texts = value.as_array().into_iter().flatten();
    texts.filter_map(Value::as_str).map(str::to_owned).collect()
}

#[sqlx::test(migrations = "../../migrations")]
async fn every_combination_that_the_list_allows_has_an_answer(pool: PgPool) -> TestResult {
    let chart = store(&pool, true).await?;
    let list = call(
        &pool,
        &format!("/api/simulation/metric?run={}", chart.run),
        200,
    )
    .await?;
    assert_eq!(
        (&list["max_metrics"], &list["max_dimensions"]),
        (&json!(4), &json!(3))
    );
    assert_eq!(
        list["dimensions"][3],
        json!({"key": "day", "label": "Day", "type": "date",
                                             "filters": ["day", "day_from", "day_to"]})
    );
    let metrics = list["metrics"].as_array().context("metrics")?;
    let stock = metrics.iter().find(|metric| metric["key"] == "stock_value");
    assert_eq!(
        *stock.context("stock_value")?,
        json!({"key": "stock_value", "label": "Stock value", "unit": "money",
               "description": "Average value of the usable stock at estimated cost.",
               "better": "lower", "date_basis": "calendar_day",
               "dimensions": ["policy", "condition", "trial", "day", "week", "site"],
               "required": ["policy"],
               "single_value": [],
               "statistics": ["mean", "min", "p10", "p25", "p50", "p75", "p90", "max", "count"],
               "total_statistics": ["mean_low", "mean_high", "distance_to_best"],
               "differences": ["by_trial", "of_statistics"],
               "count_by": ["day", "week", "trial"],
               "available": true, "reason": null})
    );
    // Metrics with the same rules go together, at most four of them.
    let mut groups: Vec<Vec<&Value>> = Vec::new();
    for metric in metrics {
        assert_eq!(
            (&metric["available"], &metric["reason"]),
            (&json!(true), &Value::Null)
        );
        let same = |group: &&mut Vec<&Value>| {
            let names = ["dimensions", "required", "statistics", "differences"];
            group.len() < 4 && names.iter().all(|name| group[0][name] == metric[name])
        };
        match groups.iter_mut().find(same) {
            Some(group) => group.push(metric),
            None => groups.push(vec![metric]),
        }
    }
    let router = wamn_planning_api::router(pool.clone());
    let mut count = 0;
    for group in groups {
        let keys: Vec<_> = group
            .iter()
            .filter_map(|metric| metric["key"].as_str())
            .collect();
        for by in sets(&texts(&group[0]["dimensions"])) {
            let mut query = format!("metric={}&by={}", keys.join(","), by.join(","));
            for required in texts(&group[0]["required"]) {
                if !by.contains(&required.as_str()) {
                    let value = match required.as_str() {
                        "policy" => "1".to_owned(),
                        "item" => chart.items[0].to_string(),
                        _ => Uuid::nil().to_string(),
                    };
                    query += &format!("&{required}={value}");
                }
            }
            if !by.contains(&"trial") {
                query += &format!("&stat={}", texts(&group[0]["statistics"]).join(","));
            }
            // Each possible request can also have a base. Single trials have only one type.
            let types = texts(&group[0]["differences"]);
            let types = types.iter().take(if by.contains(&"trial") { 1 } else { 2 });
            let bases = types.map(|key| format!("&base_policy=2&difference={key}"));
            for base in std::iter::once(String::new()).chain(bases) {
                let path = format!(
                    "/api/simulation/{}/metric?{query}&sort=-{}{base}",
                    chart.run, by[0]
                );
                let reply =
                    common::request_with_router(router.clone(), "GET", &path, "", b"").await?;
                assert_eq!(reply.status, 200, "{path} {}", reply.body);
                count += 1;
            }
        }
    }
    assert!(count > 1_000, "{count}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_request_with_wrong_text_is_a_bad_request(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let good = "metric=lines_due&by=policy";
    read(&pool, run, good).await?;
    for (query, name) in [
        ("limit=0", "limit"),
        ("limit=10001", "limit"),
        ("limit=%2B5", "limit"),
        ("offset=-1", "offset"),
        ("policy=0", "policy"),
        ("policy=", "policy"),
        ("trial=1,", "trial"),
        ("trial=x", "trial"),
        ("item=gear", "item"),
        ("day=2026-1-5", "day"),
        ("day_from=2026-01-05,2026-01-06", "day_from"),
        ("week=2026-02-30", "week"),
        // PostgreSQL has no date before the year -4712.
        ("day=-4800-01-01", "day"),
        ("day_from=-9999-01-01", "day_from"),
        ("day_to=0000-12-31", "day_to"),
        ("week_from=-4800-01-01", "week_from"),
        ("week_to=%2B10000-01-01", "week_to"),
        ("late_class=2", "late_class"),
        ("stat=", "stat"),
        ("sort=policy,", "sort"),
        ("group_by=policy", "group_by"),
        ("by=trial", "by"),
        ("base_policy=0", "base_policy"),
        ("base_policy=1,2", "base_policy"),
        ("base_condition=one", "base_condition"),
        ("base_policy=1&difference=both", "difference"),
    ] {
        let path = format!("/api/simulation/{run}/metric?{good}&{query}");
        let answer = call(&pool, &path, 400).await?;
        let message = format!("Invalid parameter {name}.");
        assert_eq!(
            answer,
            json!({"code": "bad_request", "message": message}),
            "{query}"
        );
    }
    for query in ["run=first", "run=", "policy=1"] {
        call(&pool, &format!("/api/simulation/metric?{query}"), 400).await?;
    }
    let answer = call(&pool, &format!("/api/simulation/first/metric?{good}"), 400).await?;
    assert_eq!(answer["message"], "Invalid run id.");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_impossible_request_names_every_fault(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let path = format!("/api/simulation/{run}/metric?metric=stock_value&by=item");
    let answer = call(&pool, &path, 422).await?;
    assert_eq!(
        answer,
        json!({"code": "invalid_data", "message": "The request has 2 errors.", "errors": [
            {"code": "unsupported_dimension", "field": "by", "metric": "stock_value",
             "message": "Stock value has no dimension item. Possible are policy, condition, trial, day, week, site.",
             "allowed": ["policy", "condition", "trial", "day", "week", "site"]},
            {"code": "missing_dimension", "field": "policy", "metric": "stock_value",
             "message": "Add policy to by, or select one policy.", "allowed": null}]})
    );
    let answer = call(&pool, &format!("/api/simulation/{run}/metric"), 422).await?;
    assert_eq!(answer["message"], "The request has 2 errors.");
    assert_eq!(answer["errors"][0]["code"], "missing_parameter");

    let missing = Uuid::now_v7();
    let good = "metric=lines_due&by=policy";
    let answer = call(
        &pool,
        &format!("/api/simulation/{missing}/metric?{good}"),
        404,
    )
    .await?;
    assert_eq!(
        answer,
        json!({"code": "not_found", "message": "Unknown run."})
    );
    call(&pool, &format!("/api/simulation/metric?run={missing}"), 404).await?;
    let running = begin(&pool).await?.run_id();
    let answer = call(
        &pool,
        &format!("/api/simulation/{running}/metric?{good}"),
        409,
    )
    .await?;
    let message = "The simulation has status 'running'.";
    assert_eq!(answer, json!({"code": "conflict", "message": message}));
    let list = call(&pool, &format!("/api/simulation/metric?run={running}"), 200).await?;
    assert_eq!(list["metrics"][0]["available"], false);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_distribution_has_the_documented_form(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let path = format!("/api/simulation/{run}/metric/distribution?metric=stock_value");
    // Policy 1 has the averages 1 to 5 in its trials.
    let good = "count_by=trial&policy=1&limits=0,3,3&target=2.5";
    let answer = call(&pool, &format!("{path}&{good}"), 200).await?;
    let share = |mean: &str| json!({"mean": mean, "p10": null, "p90": null});
    let class = |key: &str, units: &str, part: &str, above: &str| json!({"key": key, "units": units, "share": share(part), "at_or_above": share(above)});
    assert_eq!(
        answer,
        json!({
            "metric": metric("stock_value", "Stock value", "money", "calendar_day"),
            "count_by": ["trial"],
            "form": null,
            "base": null,
            "classes": [
                {"key": "1", "from": "0", "to": "3", "label": "0 to 3"},
                {"key": "2", "from": "3", "to": "3", "label": "3"},
                {"key": "3", "from": "3", "to": null, "label": "above 3"}
            ],
            "limits": ["0", "3", "3", "open"],
            "whole_numbers": false,
            "dimensions": [],
            "filters": [dimension("policy", "Policy", "number", &json!([policy(1, "base", 7)]))],
            "failed": [],
            "rows": [{
                "by": {}, "trials": 5, "units": "5", "left_out_weeks": 0,
                "classes": [
                    class("1", "2", "40", "100"),
                    class("2", "1", "20", "60"),
                    class("3", "2", "40", "40")
                ],
                "target": {"value": "2.5", "beyond": "above", "above": share("60"),
                           "below": share("40")}
            }]
        })
    );
    for (query, name) in [
        ("limits=3,2", "limits"),
        ("limits=3,3,3", "limits"),
        ("limits=1,open,2", "limits"),
        ("limits=open", "limits"),
        ("limits=%2B1", "limits"),
        ("classes=3", "classes"),
        ("classes=101", "classes"),
        ("target=1_000", "target"),
        ("form=both", "form"),
        ("stat=mean", "stat"),
        ("limit=5", "limit"),
    ] {
        let query = format!("{path}&count_by=trial&policy=1&{query}");
        let answer = call(&pool, &query, 400).await?;
        let message = format!("Invalid parameter {name}.");
        assert_eq!(answer, json!({"code": "bad_request", "message": message}));
    }
    let items = format!("{path}&count_by=item&policy=1");
    let answer = call(&pool, &items, 200).await?;
    assert_eq!(answer["count_by"], json!(["item"]));
    assert_eq!(answer["rows"][0]["units"], "1");
    // The two sites hold one item. For trial t its value is
    // (2 * (2t + 4) + 3 * (2 * 10 + 1)) / 3. Two trials fall below 27.
    let answer = call(&pool, &format!("{items}&limits=27"), 200).await?;
    let classes = &answer["rows"][0]["classes"];
    assert_eq!(classes[0]["share"]["mean"], "40");
    assert_eq!(classes[1]["share"]["mean"], "60");

    let answer = call(&pool, &format!("{path}&count_by=customer&policy=1"), 422).await?;
    assert_eq!(
        answer["errors"],
        json!([{"code": "unsupported_count", "field": "count_by", "metric": "stock_value",
                "message": "Stock value cannot be counted by customer. Possible are day, week, trial.",
                "allowed": ["day", "week", "trial"]}])
    );
    Ok(())
}
