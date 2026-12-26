//! Complete simulations over HTTP with the real planners.

#[path = "simulation/client.rs"]
mod client;
mod common;
#[path = "../../wamn-sim/tests/common/factory.rs"]
mod factory;

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_sim::{RunStatus, cancel_run, read_record};

use client::{RUN, call, get, post, service, stop, wait_for_end};
use factory::{DISPLAY, Factory, TestResult};

/// Two policies that differ in the days of combined needs, without extra days.
fn settings(days: u32, trials: u32) -> Value {
    json!({
        "start_date": "2026-01-05", "warm_up_days": 3, "days": days, "trials": trials,
        "max_extra_days": 0,
        "policies": [
            {"name": "base", "display_horizon_days": DISPLAY},
            {"name": "combine 20", "display_horizon_days": DISPLAY, "combine_days": 20}
        ]
    })
}

/// Ends the only source of the wire after the last day on which somebody needs it.
async fn end_wire_source(pool: &PgPool, factory: &Factory) -> sqlx::Result<()> {
    sqlx::query("UPDATE item_source SET expiration_at = '2026-02-20T00:00Z' WHERE item_id = $1")
        .bind(factory.wire)
        .execute(pool)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_answer_of_a_start_has_the_size_of_the_run(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let mut settings = settings(2, 1);
    settings["vary"] = json!([
        {"place": "policy", "setting": "max_days_early", "values": [0, 14, -1, 14]}
    ]);
    let started = call(&pool, "POST", RUN, &settings, 202).await?;
    assert_eq!(
        started,
        json!({"run_id": started["run_id"], "status": "running", "policies": 4, "conditions": 1,
               "left_out": 2, "days": 2, "warm_up_days": 3, "orders_from": "live",
               "stock_from": "live", "start_preset": null})
    );
    Ok(())
}

/// The choices of the start are in every answer, and a copy gives the same start.
#[sqlx::test(migrations = "../../migrations")]
async fn a_generated_start_is_in_every_answer(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let mut settings = settings(12, 1);
    settings["start_preset"] = json!("demo");
    settings["orders_from"] = json!("generated");
    settings["generated_orders"] = json!({"orders": 9});
    let checked = call(&pool, "POST", "/api/simulation/check", &settings, 200).await?;
    assert_eq!(checked["errors"], json!([]));
    assert_eq!(checked["orders"]["lines_due_in_counted_days"], 18);
    assert_eq!(checked["stock"]["from"], "generated");
    let started = call(&pool, "POST", RUN, &settings, 202).await?;
    let choices = |row: &Value| json!([row["orders_from"], row["stock_from"], row["start_preset"]]);
    let expected = json!(["generated", "generated", "demo"]);
    assert_eq!(choices(&started), expected);
    let id = started["run_id"].as_str().context("run_id")?;
    wait_for_end(&pool, id.parse()?).await?;
    let detail = get(&pool, &format!("/api/simulation/{id}")).await?;
    assert_eq!(detail["status"], "completed", "{}", detail["error_message"]);
    assert_eq!(choices(&detail), expected);
    assert_eq!(choices(&detail["settings"]), expected);
    assert_eq!(
        detail["start_from_default"],
        json!([
            "stock_from",
            "generated_orders.min_days",
            "generated_orders.sales_days"
        ])
    );
    assert_eq!(detail["settings"]["generated_orders"]["sales_days"], 12);
    assert_eq!(detail["settings"]["generated_orders"]["min_days"], 0);
    let list = get(&pool, "/api/simulation").await?;
    assert_eq!(choices(&list["simulations"][0]), expected);
    let copy = call(
        &pool,
        "POST",
        "/api/simulation/check",
        &detail["settings"],
        200,
    )
    .await?;
    assert_eq!(copy["orders"], checked["orders"]);
    assert_eq!(copy["stock"], checked["stock"]);

    let refused = json!({"start_date": "2026-01-05", "policies": [{"name": "a"}],
        "orders_from": "generated", "generated_orders": {"site": "nowhere"}});
    let refused = call(&pool, "POST", RUN, &refused, 422).await?;
    assert_eq!(
        refused["errors"],
        json!([{"code": "invalid_setting", "field": "generated_orders.site",
                "message": "is not the number of a site"}])
    );
    Ok(())
}

/// MRP can refuse a catalog whose costs are complete. The user then reads the reason.
#[sqlx::test(migrations = "../../migrations")]
async fn a_catalog_that_mrp_refuses_gives_a_failed_run_with_the_reason(pool: PgPool) -> TestResult {
    let factory = Factory::new(&pool, "UTC").await?;
    sqlx::query(
        "UPDATE item_source SET min_order_qty = 1, max_order_qty = 5, order_multiple = 7
         WHERE item_id = $1",
    )
    .bind(factory.bolt)
    .execute(&pool)
    .await?;
    let mut settings = settings(12, 1);
    settings["orders_from"] = json!("generated");
    settings["generated_orders"] = json!({"orders": 14, "load_percent": 50});
    let started = call(&pool, "POST", RUN, &settings, 202).await?;
    let id = started["run_id"].as_str().context("run_id")?;
    wait_for_end(&pool, id.parse()?).await?;
    let run = get(&pool, &format!("/api/simulation/{id}")).await?;
    assert_eq!(run["status"], "failed");
    let message = run["error_message"].as_str().context("message")?;
    let reason = "no positive lot satisfies the constraints of source test-bolt at test-site";
    assert!(message.contains(reason), "{message}");
    let checked = call(&pool, "POST", "/api/simulation/check", &settings, 200).await?;
    assert_eq!(checked["errors"][0]["message"], message);
    Ok(())
}

/// Test 28: the list has the fields of the start, their limits and the presets.
#[sqlx::test(migrations = "../../migrations")]
async fn the_settings_list_has_the_choices_of_the_start(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let list = get(&pool, "/api/simulation/setting").await?;
    let rows = list["settings"].as_array().context("settings")?;
    let of = |place: &str| rows.iter().filter(|row| row["place"] == place).count();
    let counts = ["run", "generated_orders", "generated_stock"].map(of);
    assert_eq!(counts, [3, 16, 7]);
    let site = rows
        .iter()
        .find(|row| row["key"] == "site")
        .context("site")?;
    assert_eq!(
        site["choices"],
        json!([{"value": "test-east", "label": "test-east"},
               {"value": "test-site", "label": "test-site"}])
    );
    let presets = list["presets"].as_array().context("presets")?;
    let policy = json!({"plan_capacity": true, "combine_days": 7});
    let shown = presets.iter().map(|row| {
        json!([
            row["value"],
            row["policy"],
            row["generated_orders"]["orders"],
            row["generated_stock"]["max_stock_percent"]
        ])
    });
    assert_eq!(
        shown.collect::<Vec<_>>(),
        [
            json!(["steady", policy, 500, 100]),
            json!(["seasonal", policy, 250, 100]),
            json!(["demo", policy, 50, 100])
        ]
    );
    // The values of a preset are a valid request, and a null follows the counted days.
    for preset in presets {
        let request = json!({"start_date": "2026-01-05", "days": 30, "warm_up_days": 0,
            "policies": [{"name": "a"}], "orders_from": "generated",
            "generated_orders": preset["generated_orders"],
            "generated_stock": preset["generated_stock"]});
        let read = wamn_sim::parse_settings(&request)?.run;
        let orders = read.generated_orders.context("orders")?;
        assert_eq!(orders.sales_days, 30);
        let has_peak = preset["value"] == "seasonal";
        assert_eq!(
            orders.peak_day,
            has_peak.then_some(15),
            "{}",
            preset["value"]
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn changed_items_are_in_the_answers_of_a_run(pool: PgPool) -> TestResult {
    let factory = Factory::new(&pool, "UTC").await?;
    factory.demand().await?;
    let mut settings = settings(12, 1);
    settings["policies"][1] = json!({
        "name": "more stock", "display_horizon_days": DISPLAY,
        "item_settings": {
            "safety_stock_days": {"purchased": {"set": 10}},
            "order_early_days": {"set": 3},
            "fixed_order_qty": {"percent": "-20"}
        }
    });
    settings["vary"] = json!([
        {"place": "item_settings", "setting": "safety_stock_days", "group": "purchased",
         "values": [{"set": 5}, null]}
    ]);
    let started = call(&pool, "POST", RUN, &settings, 202).await?;
    // The first policy has no item settings, so null is equal to it.
    assert_eq!(
        (&started["policies"], &started["left_out"]),
        (&json!(3), &json!(1))
    );
    let id: Uuid = started["run_id"].as_str().context("run_id")?.parse()?;
    wait_for_end(&pool, id).await?;
    let run = get(&pool, &format!("/api/simulation/{id}")).await?;
    assert_eq!(run["status"], "completed", "{run}");
    let paths = [
        "item_settings.fixed_order_qty",
        "item_settings.order_early_days",
        "item_settings.safety_stock_days",
    ];
    assert_eq!(run["varied"], json!(paths));
    let policy = |index: usize| &run["policies"][index];
    assert_eq!(
        policy(2)["name"],
        "Safety stock in days, purchased items: 5"
    );
    assert_eq!(
        policy(1)["changes"]["item_settings.order_early_days"],
        json!({"set": 3})
    );
    let changes = |index: usize| policy(index)["results"][0]["item_changes"].clone();
    assert_eq!(changes(0), json!([]));
    let rows = changes(1);
    let rows = rows.as_array().context("rows")?;
    let keys: Vec<_> = rows
        .iter()
        .map(|row| (&row["setting"], &row["group"]))
        .collect();
    let all = ["purchased", "assembly", "finished"].map(|group| json!(group));
    let [stock, fixed, early] =
        ["safety_stock_days", "fixed_order_qty", "order_early_days"].map(|key| json!(key));
    assert_eq!(
        keys,
        [
            (&stock, &all[0]),
            (&fixed, &all[0]),
            (&fixed, &all[1]),
            (&fixed, &all[2]),
            (&early, &all[0]),
        ]
    );
    assert!(rows[0]["changed"].as_u64() > Some(0), "{}", rows[0]);
    assert_eq!(
        (&rows[1]["items"], &rows[1]["average_after"]),
        (&json!(0), &Value::Null)
    );
    let warnings = run["warnings"].as_array().context("warnings")?;
    let text = "Fixed order quantity changes no item, because no item has one.";
    assert!(warnings.contains(&json!(text)), "{warnings:?}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_in_several_conditions_shows_their_changes_and_results(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let mut settings = settings(12, 2);
    settings["conditions"] = json!([
        {"name": "today"},
        {"name": "slow suppliers", "supplier_lead_time_days": {"percent": "50"},
         "sales_known_days": {"set": 5}}
    ]);
    settings["vary"] = json!([
        {"place": "conditions", "setting": "sales_qty", "values": [{"percent": "100"}, null]}
    ]);
    let started = call(&pool, "POST", RUN, &settings, 202).await?;
    // Null is the stored value, so this entry is equal to the first one.
    let size = ["policies", "conditions", "left_out"].map(|name| started[name].clone());
    assert_eq!(size, [json!(2), json!(3), json!(1)]);
    let id: Uuid = started["run_id"].as_str().context("run_id")?.parse()?;
    assert_eq!(wait_for_end(&pool, id).await?, RunStatus::Completed);
    let run = get(&pool, &format!("/api/simulation/{id}")).await?;
    let conditions = run["conditions"].as_array().context("conditions")?;
    let names: Vec<_> = conditions.iter().map(|row| row["name"].clone()).collect();
    assert_eq!(names, ["today", "slow suppliers", "Sales quantity: +100 %"]);
    assert_eq!(
        conditions[1]["changes"],
        json!({"supplier_lead_time_days": {"percent": "50"}, "sales_known_days": {"set": 5}})
    );
    assert_eq!(
        run["varied_conditions"],
        json!(["sales_known_days", "sales_qty", "supplier_lead_time_days"])
    );
    for policy in 0..2 {
        let results = run["policies"][policy]["results"].as_array();
        let results = results.context("results")?;
        assert_eq!(results.len(), 3);
        // Each condition has the same number of lines, but not the same results.
        let of = |name: &str| -> Vec<Value> {
            let rows = results.iter();
            rows.map(|row| row["values"][name]["mean"].clone())
                .collect()
        };
        let lines = of("lines_due");
        assert!(lines.iter().all(|count| *count == lines[0]), "{lines:?}");
        let hours: Vec<f64> = of("run_hours").iter().map(number).collect::<Result<_>>()?;
        assert!(hours[2] > hours[0], "{hours:?}");
    }
    let warnings = run["warnings"].to_string();
    assert!(
        warnings.contains("At least one policy has no forecast."),
        "{warnings}"
    );
    Ok(())
}

/// Starts a run and reads its detail until it ends.
async fn complete(pool: &PgPool, settings: &Value) -> Result<Value> {
    let started = call(pool, "POST", RUN, settings, 202).await?;
    let path = format!(
        "/api/simulation/{}",
        started["run_id"].as_str().context("run_id")?
    );
    timeout(Duration::from_secs(120), async {
        loop {
            let run = get(pool, &path).await?;
            if run["status"] != "running" {
                return Ok(run);
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?
}

fn number(value: &Value) -> Result<f64> {
    Ok(value.as_str().context("a decimal string")?.parse()?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_started_simulation_completes_with_real_numbers(pool: PgPool) -> TestResult {
    let factory = Factory::new(&pool, "America/New_York").await?;
    factory.demand().await?;
    end_wire_source(&pool, &factory).await?;
    let run = complete(&pool, &settings(27, 2)).await?;
    assert_eq!(run["status"], "completed", "{run}");
    assert_eq!(run["error_message"], Value::Null);
    // 30 days, two policies and two trials.
    assert_eq!(
        (&run["trials_done"], &run["trials_total"]),
        (&json!(4), &json!(4))
    );
    assert_eq!(
        (&run["replans_done"], &run["replans_total"]),
        (&json!(120), &json!(120))
    );
    let warnings = run["warnings"].as_array().context("warnings")?;
    // The second one is about the short warm-up.
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    let warning = warnings[0].as_str().context("text")?;
    assert!(warning.starts_with("Last source for item"), "{warning}");

    let values = |policy: usize, name: &str| {
        run["policies"][policy]["results"][0]["values"][name]["mean"].clone()
    };
    for policy in 0..2 {
        // Eleven lines with one before the counted days. A part of the valve takes
        // 60 days, and nobody orders the gasket of the cap.
        assert_eq!(values(policy, "lines_due"), "10");
        assert_eq!(values(policy, "lines_not_shipped"), "2");
        let shipped =
            number(&values(policy, "lines_on_time"))? + number(&values(policy, "lines_late"))?;
        assert!((shipped - 8.0).abs() < 1e-9, "{shipped}");
        assert!(number(&values(policy, "run_hours"))? > 0.0);
        let centers = run["policies"][policy]["results"][0]["work_centers"].as_array();
        assert_eq!(centers.context("work centers")?.len(), 3);
    }
    assert!(number(&values(1, "setup_hours"))? < number(&values(0, "setup_hours"))?);
    assert!(number(&values(1, "stock_value_avg"))? > number(&values(0, "stock_value_avg"))?);

    let id = run["id"].as_str().context("id")?;
    let trials = get(&pool, &format!("/api/simulation/table/sim_result?run={id}")).await?;
    assert_eq!(trials["total"], 4);
    let path = format!("/api/simulation/table/sim_item_cost?run={id}&policy_number=1");
    let costs = get(&pool, &format!("{path}&item_id={}", factory.bolt)).await?;
    let bolt = &costs["rows"][0];
    // A purchased item costs its price in each run.
    assert_eq!(
        (&bolt["standard_cost"], &bolt["run_cost"]),
        (&json!("4"), &json!("4"))
    );
    let costs = get(
        &pool,
        &format!(
            "{path}&item_id={}&site_location_id={}",
            factory.motor, factory.east.site.id
        ),
    )
    .await?;
    let motor = &costs["rows"][0];
    // 3 wires at 4 with 5 percent allowance. Then 2700.5 s of setup for 10 units and
    // 1 / 1.3 h of run time for one unit, at 80 for one hour.
    assert!(
        (number(&motor["standard_cost"])? - (12.6 + 80.0 * (2700.5 / 36_000.0 + 1.0 / 1.3))).abs()
            < 1e-5
    );
    assert!(number(&motor["units"])? > 0.0);
    // The lots are smaller than the standard lot.
    assert!(number(&motor["cost_difference"])? > 0.0, "{motor}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn faults_of_the_start_data_end_the_run_with_a_readable_text(pool: PgPool) -> TestResult {
    let factory = Factory::new(&pool, "UTC").await?;
    factory.demand().await?;
    let order = factory.west.purchase_order("open").await?;
    let line = factory
        .west
        .purchase_line(order, 1, factory.bolt, 3, 0, 1)
        .await?;
    sqlx::query(
        "UPDATE purchase_order_line SET promised_at = NULL, requested_at = NULL WHERE id = $1",
    )
    .bind(line)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE item SET unit_cost = NULL WHERE id = $1")
        .bind(factory.wire)
        .execute(&pool)
        .await?;
    let run = complete(&pool, &settings(3, 1)).await?;
    assert_eq!(run["status"], "failed");
    assert_eq!(
        run["error_message"],
        "1 open purchase has no receipt date and never arrives: test-open-1. \
         Purchased item test-wire at site test-east needs unit_cost. Used by: test-motor."
    );
    assert!(run["completed_at"].is_string());
    assert_eq!(run["warnings"], Value::Null);
    assert_eq!(run["policies"][0]["results"], json!([]));
    let id = run["id"].as_str().context("id")?;
    for table in ["sim_result", "sim_item_cost"] {
        let rows = get(&pool, &format!("/api/simulation/table/{table}?run={id}")).await?;
        assert_eq!(rows["total"], 0);
    }
    let list = get(&pool, "/api/simulation?status=failed").await?;
    assert_eq!(
        list["simulations"][0]["error_message"],
        run["error_message"]
    );
    Ok(())
}

/// Counts the sessions that hold the lock of a simulation in this database.
async fn locks(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND objsubid = 1
           AND (classid::bigint << 32 | objid::bigint) = $1
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    )
    .bind(i64::from_be_bytes(*b"WAMN-SIM"))
    .fetch_one(pool)
    .await
}

// The test, the service and the tasks of the run share one thread. If the
// calculation used it, nobody would get an answer before its end.
#[sqlx::test(migrations = "../../migrations")]
async fn a_long_run_refuses_a_second_start_and_blocks_no_other_request(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    // 120,000 replans take longer than any test waits.
    let long = settings(57, 1000);
    let started = call(&pool, "POST", RUN, &long, 202).await?;
    let id = started["run_id"].as_str().context("run_id")?;
    let path = format!("/api/simulation/{id}");
    let after = async |known: u64| {
        timeout(Duration::from_secs(120), async {
            loop {
                let run = get(&pool, &path).await?;
                ensure!(run["status"] == "running", "{run}");
                let items = get(&pool, "/api/catalog/table/item?limit=1").await?;
                assert_eq!(items["total"], 10);
                let done = run["replans_done"].as_u64().context("replans_done")?;
                if done > known {
                    return Ok(done);
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await?
    };
    let first = after(0).await?;
    let refused = call(&pool, "POST", RUN, &long, 409).await?;
    assert_eq!(refused["run_id"], id);
    assert!(after(first).await? < 120_000);

    // A deleted run stops its calculation at the next sign of life.
    sqlx::query("DELETE FROM sim_run").execute(&pool).await?;
    timeout(Duration::from_secs(60), async {
        while locks(&pool).await? > 0 {
            sleep(Duration::from_millis(50)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_service_writes_the_warnings_of_a_run_to_its_log(pool: PgPool) -> TestResult {
    let factory = Factory::new(&pool, "UTC").await?;
    factory.demand().await?;
    end_wire_source(&pool, &factory).await?;
    let (program, address) = service(&pool)?;
    let work = async {
        let id: Uuid = post(&address, &settings(2, 1)).await?;
        anyhow::Ok((id, wait_for_end(&pool, id).await?))
    };
    let end = work.await;
    let log = stop(program)?;
    let (id, status) = end.with_context(|| format!("log: {log}"))?;
    assert_eq!(status, RunStatus::Completed, "{log}");
    let warning = format!("Simulation run {id}: Last source for item {}", factory.wire);
    assert!(log.contains(&warning), "{log}");
    Ok(())
}

async fn wait_for_replans(pool: &PgPool, id: Uuid) -> Result<()> {
    timeout(Duration::from_secs(120), async {
        while read_record(pool, id).await?.replans_done == 0 {
            sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    })
    .await?
}

// 120,000 replans take longer than any test waits.
#[sqlx::test(migrations = "../../migrations")]
async fn a_cancel_ends_a_long_run_without_results(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let started = call(&pool, "POST", RUN, &settings(57, 1000), 202).await?;
    let id: Uuid = started["run_id"].as_str().context("run_id")?.parse()?;
    wait_for_replans(&pool, id).await?;
    let refused = call(
        &pool,
        "POST",
        "/api/simulation/delete",
        &json!({"ids": [id.to_string()]}),
        409,
    )
    .await?;
    assert_eq!(
        refused,
        json!({"code": "conflict", "run_ids": [id.to_string()],
               "message": "1 of the simulations is running. Cancel it first. Nothing was deleted."})
    );

    let answer = call(
        &pool,
        "POST",
        &format!("/api/simulation/{id}/cancel"),
        &Value::Null,
        202,
    )
    .await?;
    assert_eq!(answer["run_id"], json!(id.to_string()));
    assert_eq!(wait_for_end(&pool, id).await?, RunStatus::Canceled);
    let run = get(&pool, &format!("/api/simulation/{id}")).await?;
    assert_eq!(run["status"], "canceled");
    assert_eq!(run["error_message"], Value::Null);
    assert!(run["completed_at"].is_string() && run["cancel_requested_at"].is_string());
    assert!(run["replans_done"].as_u64() > Some(0));
    assert_eq!(run["policies"][0]["results"], json!([]));
    let list = get(&pool, "/api/simulation?status=canceled").await?;
    assert_eq!(list["total"], 1);
    assert_eq!(list["simulations"][0]["status"], "canceled");
    assert_eq!(
        list["simulations"][0]["cancel_requested_at"],
        run["cancel_requested_at"]
    );
    for table in ["sim_result", "sim_item_cost"] {
        let rows = get(&pool, &format!("/api/simulation/table/{table}?run={id}")).await?;
        assert_eq!(rows["total"], 0);
    }

    // The next run can start.
    let next = call(&pool, "POST", RUN, &settings(57, 1000), 202).await?;
    let next: Uuid = next["run_id"].as_str().context("run_id")?.parse()?;
    call(
        &pool,
        "POST",
        &format!("/api/simulation/{next}/cancel"),
        &Value::Null,
        202,
    )
    .await?;
    assert_eq!(wait_for_end(&pool, next).await?, RunStatus::Canceled);
    let deleted = call(
        &pool,
        "POST",
        "/api/simulation/delete",
        &json!({"ids": [id.to_string(), next.to_string()]}),
        200,
    )
    .await?;
    assert_eq!(deleted, json!({"deleted": 2}));
    Ok(())
}

// The test is another process than the service, as the command wamn-sim is.
#[sqlx::test(migrations = "../../migrations")]
async fn the_service_stops_its_run_for_another_process(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let (program, address) = service(&pool)?;
    let work = async {
        let id = post(&address, &settings(57, 1000)).await?;
        wait_for_replans(&pool, id).await?;
        cancel_run(&pool, id).await?;
        let status = wait_for_end(&pool, id).await?;
        // The service writes its log after the end of the run.
        sleep(Duration::from_secs(1)).await;
        anyhow::Ok((id, status))
    };
    let end = work.await;
    let log = stop(program)?;
    let (id, status) = end.with_context(|| format!("log: {log}"))?;
    assert_eq!(status, RunStatus::Canceled);
    // The first line is the warning about the short warm-up.
    let lines: Vec<_> = log.lines().collect();
    assert_eq!(lines.len(), 2, "{log}");
    assert_eq!(lines[1], format!("Simulation run {id} was canceled."));
    Ok(())
}
