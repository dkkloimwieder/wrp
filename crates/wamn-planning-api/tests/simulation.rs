//! Simulations over HTTP: start, progress, results and tables.

#[path = "simulation/client.rs"]
mod client;
mod common;
#[path = "../../wamn-sim/tests/common/mod.rs"]
mod fake;
#[path = "../../wamn-sim/tests/common/matrix.rs"]
mod matrix;

use std::io::{BufRead, BufReader};
use std::process::Child;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use client::{RUN, call, get, post, service, stop, wait_for_end};
use fake::{TestResult, keys, new_run, result, result_rows};
use matrix::{matrix_result, matrix_run};
use serde_json::{Value, json};
use sim_core::late_days::{LateKey, LateLine, LateLineRow, LateReason, LateReasonRow, days};
use sqlx::{Connection, PgConnection, PgPool};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::task::spawn_blocking;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_sim::{Counters, RunHandle, RunStatus, admit, read_record};

fn settings() -> Value {
    json!({
        "note": "two policies", "start_date": "2026-01-05", "warm_up_days": 0, "days": 3, "threads": 1,
        "policies": [{"name": "base", "combine_days": 7}, {"name": "weekly", "replan_days": 7}]
    })
}

async fn runs(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM sim_run")
        .fetch_one(pool)
        .await
}

/// Starts a run after PostgreSQL has freed the lock of an earlier one.
async fn admit_next(pool: &PgPool) -> Result<RunHandle> {
    loop {
        match admit(pool, &new_run()).await {
            Err(error) if error.is_run_in_progress() => {}
            run => return Ok(run?),
        }
    }
}

/// Holds the end of every run until the returned session closes.
async fn hold_ends(pool: &PgPool) -> Result<PgConnection> {
    sqlx::raw_sql(
        "CREATE FUNCTION wait_for_test() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.status <> 'running' THEN PERFORM pg_advisory_xact_lock(45); END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER wait_for_test BEFORE UPDATE ON sim_run
         FOR EACH ROW EXECUTE FUNCTION wait_for_test()",
    )
    .execute(pool)
    .await?;
    let mut barrier = pool.acquire().await?.detach();
    sqlx::query("SELECT pg_advisory_lock(45)")
        .execute(&mut barrier)
        .await?;
    Ok(barrier)
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_test_of_changes_needs_a_completed_run(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut run = admit(&pool, &new_run()).await?;
    let path = |end: &str| format!("/api/simulation/{}/test{end}", run.run_id());
    let (test, check) = (path(""), path("/check"));
    let body = json!({"policy": 1, "items": [
        {"item": "P", "site": "S", "order_early_days": {"set": 400}}
    ]});
    for path in [&test, &check] {
        let error = call(&pool, "POST", path, &body, 409).await?;
        assert_eq!(error["message"], "A test needs a completed simulation.");
    }
    let unknown = format!("/api/simulation/{}/test", Uuid::nil());
    call(&pool, "POST", &unknown, &body, 404).await?;
    run.finish(&result(keys), Counters::default()).await?;
    for path in [&test, &check] {
        let error = call(&pool, "POST", path, &body, 422).await?;
        assert_eq!(error["errors"][0]["field"], "items[0].order_early_days.set");
    }
    call(&pool, "POST", &test, &json!({"policy": 1}), 400).await?;
    call(&pool, "GET", &test, &Value::Null, 422).await?;
    let list = get(&pool, "/api/simulation").await?;
    assert_eq!(list["simulations"][0]["first_run_id"], Value::Null);
    Ok(())
}

// Test 45 of the order.
#[sqlx::test(migrations = "../../migrations")]
async fn row_45_one_of_two_starts_runs_and_the_other_gets_409(pool: PgPool) -> TestResult {
    // The first run must not end before the second request, however fast it is.
    let barrier = hold_ends(&pool).await?;
    let body = settings().to_string();
    let post = || common::request(&pool, "POST", RUN, "application/json", body.as_bytes());
    let (one, two) = tokio::join!(post(), post());
    let (one, two) = (one?, two?);
    let (winner, loser) = if one.status == 202 {
        (one, two)
    } else {
        (two, one)
    };
    assert_eq!((winner.status, loser.status), (202, 409), "{}", loser.body);
    let started: Value = serde_json::from_str(&winner.body)?;
    let id = started["run_id"].as_str().context("run_id")?;
    assert_eq!(
        started,
        json!({"run_id": id, "status": "running", "policies": 2, "conditions": 1, "left_out": 0,
               "days": 3, "warm_up_days": 0, "orders_from": "live", "stock_from": "live",
               "start_preset": null})
    );
    let refused: Value = serde_json::from_str(&loser.body)?;
    assert_eq!(
        refused,
        json!({"code": "conflict", "message": "Another simulation runs in this database.",
               "run_id": id})
    );
    assert_eq!(runs(&pool).await?, 1);
    let run = get(&pool, &format!("/api/simulation/{id}")).await?;
    assert_eq!(run["status"], "running");
    assert_eq!(run["policies"][0]["settings"]["combine_days"], 7);
    assert_eq!(run["policies"][1]["settings"]["combine_days"], "item");
    // Nobody wrote the release windows, so they follow the days between the MRP runs.
    assert_eq!(run["release"], true);
    assert_eq!(run["short_production"], true);
    for policy in run["policies"].as_array().context("policies")? {
        assert_eq!(policy["settings"]["allow_short_production"], true);
        assert_eq!(policy["from_default"], json!(["release_days"]));
        assert_eq!(policy["settings"]["release_days"], 7);
    }
    // A new start accepts the settings of the answer. They do not have this list.
    let copy = call(
        &pool,
        "POST",
        "/api/simulation/check",
        &run["settings"],
        200,
    )
    .await?;
    assert_eq!(copy["errors"], json!([]));
    assert_eq!(copy["policies"][0]["from_default"], json!([]));
    let list = get(&pool, "/api/simulation").await?;
    let row = list["simulations"][0].as_object().context("a run")?;
    assert!(!row.contains_key("release") && !row.contains_key("short_production"));
    // Three days and 180 possible extra days. Both policies make a schedule on each day.
    assert_eq!(run["replans_total"], 366);

    barrier.close().await?;
    wait_for_end(&pool, id.parse()?).await?;
    Ok(())
}

/// Waits until the log has this text, then stops the program and returns its log.
///
/// The service writes some lines only after the database shows their reason.
async fn stop_after(mut service: Child, text: String) -> Result<String> {
    let mut lines = BufReader::new(service.stderr.take().context("stderr")?);
    let mut reader = spawn_blocking(move || {
        let mut log = String::new();
        while !log.contains(&text) && lines.read_line(&mut log)? > 0 {}
        std::io::Result::Ok(log)
    });
    let found = timeout(Duration::from_secs(60), &mut reader).await;
    // The end of the program also ends a reader that still waits.
    service.kill()?;
    service.wait()?;
    let log = match found {
        Ok(log) => log,
        Err(_) => reader.await,
    };
    Ok(log??)
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_without_its_session_becomes_failed_and_is_in_the_log(pool: PgPool) -> TestResult {
    let barrier = hold_ends(&pool).await?;
    let (program, address) = service(&pool)?;
    let work = async {
        let id = post(&address, &settings()).await?;

        // End the session while it stores the end of the run.
        let session: i32 = timeout(Duration::from_secs(60), async {
            loop {
                let waiting = sqlx::query_scalar(
                    "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND objid = 45
                       AND NOT granted AND database =
                           (SELECT oid FROM pg_database WHERE datname = current_database())",
                )
                .fetch_optional(&pool)
                .await?;
                if let Some(pid) = waiting {
                    return anyhow::Ok(pid);
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 10000)")
            .bind(session)
            .fetch_one(&pool)
            .await?;
        ensure!(ended, "The session of the run is still alive");
        barrier.close().await?;
        anyhow::Ok((id, wait_for_end(&pool, id).await?))
    };
    let (id, status) = match work.await {
        Ok(end) => end,
        Err(error) => return Err(error.context(format!("log: {}", stop(program)?)).into()),
    };
    let log = stop_after(program, id.to_string()).await?;
    assert_eq!(status, RunStatus::Failed);
    let message = read_record(&pool, id).await?.error_message;
    let message = message.context("message")?;
    assert!(message.contains("lost its database session"), "{message}");
    assert!(log.contains(&id.to_string()), "{log}");
    Ok(())
}

// Test 45 of the order: a stopped service, as seen by the next service.
#[sqlx::test(migrations = "../../migrations")]
async fn row_45_a_new_service_marks_the_run_of_a_stopped_one(pool: PgPool) -> TestResult {
    let run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    // The first service sees that the run is alive.
    let start = || stop(service(&pool)?.0);
    assert_eq!(start()?, "");
    assert_eq!(read_record(&pool, id).await?.status, RunStatus::Running);
    drop(run);
    // The lock ends with the session of the stopped service.
    timeout(Duration::from_secs(30), async {
        while read_record(&pool, id).await?.status == RunStatus::Running {
            start()?;
        }
        anyhow::Ok(())
    })
    .await??;
    let run = get(&pool, &format!("/api/simulation/{id}")).await?;
    assert_eq!(run["status"], "failed");
    assert!(run["completed_at"].is_string());
    let message = run["error_message"].as_str().context("message")?;
    assert!(message.contains("lost its database session"), "{message}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn every_wrong_setting_is_named_by_its_field(pool: PgPool) -> TestResult {
    let wrong = json!({
        "start_date": "2026-01-05", "days": 4000, "trials": 1001, "seed": 9_007_199_254_740_992_i64,
        "policies": [
            {"name": "base", "forecast_scenario": ""},
            {"name": "base", "capacity_limit_pct": 80}
        ],
        "event_variants": {"late_purchases": [{"percent": "20", "days": {"low": "4", "high": "3"}}]}
    });
    let error = call(&pool, "POST", RUN, &wrong, 422).await?;
    assert_eq!(error["code"], "invalid_data");
    assert_eq!(error["message"], "The settings have 7 errors.");
    let fields: Vec<_> = error["errors"]
        .as_array()
        .context("errors")?
        .iter()
        .map(|entry| {
            assert_eq!(entry["code"], "invalid_setting");
            assert!(entry["message"].is_string());
            entry["field"].as_str().unwrap_or_default()
        })
        .collect();
    assert_eq!(
        fields,
        [
            "seed",
            "policies[1].capacity_limit_pct",
            "days",
            "trials",
            "policies[0].forecast_scenario",
            "policies[1].name",
            "event_variants.late_purchases[0].days",
        ]
    );
    let mut mode = settings();
    mode["policies"][0]["item_settings"] = json!({"safety_stock_days": {"percent": "5"}});
    let error = call(&pool, "POST", RUN, &mode, 422).await?;
    assert_eq!(
        error["errors"][0],
        json!({
            "code": "unsupported_mode", "message": "supports only set",
            "field": "policies[0].item_settings.safety_stock_days.percent"
        })
    );
    let mut unknown = settings();
    unknown["policies"][1]["forecast_scenario"] = json!("high");
    let error = call(&pool, "POST", RUN, &unknown, 422).await?;
    assert_eq!(error["message"], "The settings have 1 error.");
    assert_eq!(error["errors"][0]["field"], "policies[1].forecast_scenario");
    for (body, status) in [("[]", 400), ("{", 400)] {
        let media = "application/json";
        let reply = common::request(&pool, "POST", RUN, media, body.as_bytes()).await?;
        assert_eq!(reply.status, status);
    }
    assert_eq!(runs(&pool).await?, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unsupported_start_data_is_refused_with_its_counts(pool: PgPool) -> TestResult {
    keys(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO lot (id, item_id, status_id, expiration_at)
             SELECT 'L1', i.id, s.id, '2099-01-01' FROM item i, lot_status s
             WHERE s.code = 'active' AND i.stock_uom_id IS NOT NULL LIMIT 1;
         INSERT INTO inventory (id, item_id, location_id, demand_pool_id, quantity, uom_id,
                                type_id, status_id, lot_id)
             SELECT 'S' || n, i.id, p.id, default_demand_pool_id(), 5, i.stock_uom_id, t.id, s.id, l.id
             FROM lot l JOIN item i ON i.id = l.item_id,
                  (SELECT id FROM location WHERE site ORDER BY id LIMIT 1) p,
                  inventory_type t, inventory_status s, generate_series(1, 2) n
             WHERE t.code = 'stock' AND s.code = 'active'",
    )
    .execute(&pool)
    .await?;
    let error = call(&pool, "POST", RUN, &settings(), 422).await?;
    assert_eq!(
        error,
        json!({
            "code": "invalid_data",
            "message": "The simulation cannot start. The data has 1 problem.",
            "errors": [{
                "code": "expiring_stock", "count": 2,
                "message": "The database has 2 inventory rows with an expiration date. A simulation cannot start with this data."
            }]
        })
    );
    assert_eq!(runs(&pool).await?, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_detail_shows_progress_and_then_the_report(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut new = new_run();
    let policy = |name: &str, days: Value| json!({"name": name, "combine_days": days, "capacity_limit_pct": "90"});
    new.settings = json!({
        "note": "invented", "start_date": "2026-01-05", "counted_from": "2026-01-07",
        "end_date": "2026-01-17", "timezone": "UTC", "warm_up_days": 2, "days": 10, "trials": 2,
        "seed": 7, "policies": [policy("base", json!(7)), policy("combine 30", json!(30))]
    });
    let mut run = admit(&pool, &new).await?;
    let id = run.run_id();
    let path = format!("/api/simulation/{id}");
    let before = get(&pool, &path).await?;
    let done = Counters {
        trials: 1,
        replans: 11,
        skipped_replans: 0,
        only_schedules: 0,
        open_replans: None,
    };
    run.save_progress(done).await?;
    let during = get(&pool, &path).await?;
    assert_eq!(
        (&before["replans_done"], &during["replans_done"]),
        (&json!(0), &json!(11))
    );
    assert_eq!(
        (&during["trials_done"], &during["trials_total"]),
        (&json!(1), &json!(4))
    );
    assert!(during["heartbeat_at"].as_str() > before["heartbeat_at"].as_str());
    assert_eq!(during["completed_at"], Value::Null);
    assert_eq!(during["varied"], json!(["combine_days"]));
    // The settings start the same run again. The other three fields are results of the start.
    let mut again = new.settings.clone();
    for name in ["counted_from", "end_date", "timezone"] {
        assert_eq!(during[name], again[name]);
        again.as_object_mut().context("settings")?.remove(name);
    }
    // This run is older than the item settings. Every answer has them.
    for policy in again["policies"].as_array_mut().context("policies")? {
        policy["item_settings"] = json!({});
    }
    // Nor has it the choices of the start. It used the rows of the database, and so does a copy.
    for (name, value) in [
        ("orders_from", json!("live")),
        ("stock_from", json!("live")),
        ("start_preset", Value::Null),
        ("generated_orders", Value::Null),
        ("generated_stock", Value::Null),
        ("orders_data_set", Value::Null),
        ("stock_data_set", Value::Null),
    ] {
        again[name] = value;
    }
    assert_eq!(during["settings"], again);
    assert_eq!(
        (&during["orders_from"], &during["stock_from"]),
        (&json!("live"), &json!("live"))
    );
    assert_eq!(
        (&during["start_from_default"], &during["data_sets"]),
        (&json!([]), &json!([]))
    );
    let listed = get(&pool, "/api/simulation").await?;
    assert_eq!(listed["simulations"][0]["data_sets"], json!([]));
    // It is also older than the release settings, and nobody writes them into its answer.
    assert_eq!(during["release"], false);
    assert_eq!(during["short_production"], false);
    assert_eq!(
        during["policies"],
        json!([
            {"number": 1, "name": "base", "changes": {}, "from_default": [],
             "settings": {"combine_days": 7, "capacity_limit_pct": "90", "item_settings": {}},
             "results": []},
            {"number": 2, "name": "combine 30", "changes": {"combine_days": 30},
             "from_default": [], "settings": {"combine_days": 30, "capacity_limit_pct": "90", "item_settings": {}},
             "results": []}
        ])
    );
    // A run from before the conditions has one with the stored data.
    assert_eq!(
        during["conditions"],
        json!([{"number": 1, "name": "stored data", "settings": {}, "changes": {},
                "event_variants": {}}])
    );
    assert_eq!(during["varied_conditions"], json!([]));
    assert_eq!(
        (&during["left_out"], &during["failed_cases"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(during["generated_from"], Value::Null);

    // Each trial has one open line. The first trial used 20 extra days. The second policy
    // has the values of a run from before the extra days and the scrap.
    let mut found = result(keys);
    found.cases[0].outcome.as_mut().unwrap()[0].extra_days = Some(20);
    for trial in found.cases[1].outcome.as_mut().unwrap() {
        trial.extra_days = None;
        trial.scrapped_value = None;
        trial.reduced_orders = None;
        trial.stop_open_hours = None;
    }
    run.finish(&found, done).await?;
    let router = wamn_planning_api::router(pool.clone());
    let read = async || {
        let reply = common::request_with_router(router.clone(), "GET", &path, "", b"").await?;
        assert_eq!(reply.content_type, "application/json");
        anyhow::Ok((reply.status, reply.body))
    };
    let (status, body) = read().await?;
    assert_eq!(status, 200, "{body}");
    let complete: Value = serde_json::from_str(&body)?;
    assert_eq!(complete["status"], "completed");
    let [first, second] = complete["policies"]
        .as_array()
        .context("policies")?
        .as_slice()
    else {
        return Err("two policies".into());
    };
    let (first, second) = (&first["results"][0], &second["results"][0]);
    assert_eq!(first["condition_number"], 1);
    assert_eq!(
        (&first["status"], &first["error_message"]),
        (&json!("completed"), &Value::Null)
    );
    assert_eq!(
        first["values"].as_object().map(serde_json::Map::len),
        Some(38)
    );
    assert_eq!(first["values"]["scrapped_value"]["mean"], "1.000027");
    assert_eq!(first["values"]["reduced_orders"]["mean"], "28");
    // Nobody knows these values for a run from before them. They are not zero.
    let unknown = json!({"mean": null, "p10": null, "p50": null, "p90": null,
                         "trials_with_value": 0});
    assert_eq!(second["values"]["scrapped_value"], unknown);
    assert_eq!(second["values"]["reduced_orders"], unknown);
    assert_eq!(second["values"]["stop_open_hours"], unknown);
    assert_eq!(first["values"]["stop_open_hours"]["mean"], "1");
    // 9 lines with 23 days and an open line with 7 days, and the open line alone.
    assert_eq!(first["values"]["average_days_late_all"]["p10"], "3");
    // Missed lines are 10 and 1 for the base policy and 5 and 1 for the other one.
    assert_eq!(
        first["values"]["missed_lines"],
        json!({"mean": "5.5", "p10": "1", "p50": "1", "p90": "10", "trials_with_value": 2})
    );
    assert_eq!(
        first["values"]["average_days_late"],
        json!({"mean": "2.5", "p10": "2.5", "p50": "2.5", "p90": "2.5", "trials_with_value": 1})
    );
    assert_eq!(
        first["extra_days"],
        json!({"mean": "10", "max": 20, "open_lines_mean": "1", "open_lines_max": 1})
    );
    assert_eq!(second["extra_days"], Value::Null);
    assert_eq!(
        complete["warnings"],
        json!([
            "Policy base: 1 sales line was still not shipped after 20 extra days \
                in the worst trial. 1 of 2 trials had an open line."
        ])
    );
    // The stored settings are from before the extra days.
    assert_eq!(complete["max_extra_days"], Value::Null);
    assert_eq!(first["compared_with_first"], Value::Null);
    assert_eq!(
        second["compared_with_first"]["missed_lines"],
        json!({"better": 1, "equal": 1, "worse": 0, "mean": "-2.5", "p10": "-5", "p90": "0"})
    );
    assert_eq!(
        second["compared_with_first"]["lines_on_time"],
        json!({"better": 1, "equal": 1, "worse": 0, "mean": "2.5", "p10": "0", "p90": "5"})
    );
    let center = &first["work_centers"][0];
    assert_eq!(
        center["work_center_id"],
        json!(keys.work_center.to_string())
    );
    assert_eq!(center["site_location_id"], json!(keys.site.to_string()));
    assert_eq!(center["number"], "test-site-center");
    assert_eq!(center["site"], "test-site");
    assert_eq!(center["load_pct"]["mean"], "62.5");
    assert!(first.get("trials").is_none());

    // The trials are read once. A deleted run is still unknown at once.
    // Nothing can change a finished result, so the test turns its guard off.
    sqlx::raw_sql(
        "ALTER TABLE sim_result DISABLE TRIGGER sim_result_write_guard;
         UPDATE sim_result SET setup_hours = 99;
         ALTER TABLE sim_result ENABLE TRIGGER sim_result_write_guard",
    )
    .execute(&pool)
    .await?;
    assert_eq!(read().await?, (200, body));
    // The names come from the present catalog, also for a run that was read before.
    let center = async || {
        let answer: Value = serde_json::from_str(&read().await?.1)?;
        let center = &answer["policies"][0]["results"][0]["work_centers"][0];
        assert_eq!(center["load_pct"]["mean"], "62.5");
        anyhow::Ok((center["number"].clone(), center["site"].clone()))
    };
    sqlx::query("UPDATE work_center SET number = 'renamed'")
        .execute(&pool)
        .await?;
    assert_eq!(center().await?, (json!("renamed"), json!("test-site")));
    sqlx::query("DELETE FROM work_center")
        .execute(&pool)
        .await?;
    assert_eq!(center().await?, (Value::Null, Value::Null));
    sqlx::query("DELETE FROM sim_run").execute(&pool).await?;
    assert_eq!(result_rows(&pool).await?, (0, 0));
    assert_eq!(read().await?.0, 404);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_trial_gives_single_values_and_a_failure_gives_its_message(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut single = result(keys);
    for case in &mut single.cases {
        case.outcome.as_mut().expect("values").truncate(1);
    }
    let mut new = new_run();
    new.trials_total = 2;
    let mut run = admit(&pool, &new).await?;
    run.finish(&single, Counters::default()).await?;
    let answer = get(&pool, &format!("/api/simulation/{}", run.run_id())).await?;
    let policy = &answer["policies"][1]["results"][0];
    assert_eq!(policy["values"]["missed_lines"], json!({"value": "5"}));
    assert_eq!(policy["compared_with_first"], Value::Null);

    let mut run = admit_next(&pool).await?;
    run.fail("no route for item gear\nstack frame", Counters::default())
        .await?;
    let answer = get(&pool, &format!("/api/simulation/{}", run.run_id())).await?;
    assert_eq!(answer["status"], "failed");
    assert_eq!(answer["error_message"], "no route for item gear");
    assert_eq!(answer["policies"][0]["results"], json!([]));

    for (path, status) in [
        (format!("/api/simulation/{}", Uuid::now_v7()), 404),
        ("/api/simulation/first".to_owned(), 400),
        (RUN.to_owned(), 405),
    ] {
        call(&pool, "GET", &path, &Value::Null, status).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_list_has_pages_a_sort_and_a_state_filter(pool: PgPool) -> TestResult {
    assert_eq!(
        get(&pool, "/api/simulation").await?,
        json!({"simulations": [], "total": 0})
    );
    let mut ids = Vec::new();
    for _ in 0..2 {
        let mut run = admit_next(&pool).await?;
        run.fail("no stock", Counters::default()).await?;
        ids.push(run.run_id().to_string());
    }
    let run = admit_next(&pool).await?;
    ids.push(run.run_id().to_string());
    let page = async |query: &str| {
        let list = get(&pool, &format!("/api/simulation{query}")).await?;
        let rows = list["simulations"].as_array().context("rows")?;
        let positions: Vec<_> = rows
            .iter()
            .map(|row| ids.iter().position(|id| row["id"] == *id))
            .collect();
        let positions: Option<Vec<_>> = positions.into_iter().collect();
        anyhow::Ok((list["total"].as_i64(), positions.context("unknown run")?))
    };
    for (query, total, expected) in [
        ("", 3, vec![2, 1, 0]),
        ("?sort=started_at", 3, vec![0, 1, 2]),
        ("?sort=-started_at&limit=1&offset=1", 3, vec![1]),
        ("?status=failed&limit=1", 2, vec![1]),
        ("?status=completed", 0, vec![]),
        ("?sort=status", 3, vec![1, 0, 2]),
        ("?sort=-status", 3, vec![2, 1, 0]),
    ] {
        assert_eq!(page(query).await?, (Some(total), expected), "{query}");
    }
    let list = get(&pool, "/api/simulation?limit=1").await?;
    let row = &list["simulations"][0];
    assert_eq!(row["policies"], json!(["base", "combine 30"]));
    assert_eq!(
        (&row["note"], &row["seed"]),
        (&json!("invented"), &json!(7))
    );
    assert_eq!(row["days"], 10);
    for query in [
        "?status=lost",
        "?sort=note",
        "?limit=0",
        "?limit=1001",
        "?offset=-1",
        "?offset=x",
        "?run=1",
        "?limit=1&limit=2",
    ] {
        let path = format!("/api/simulation{query}");
        call(&pool, "GET", &path, &Value::Null, 400).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn both_result_tables_need_a_run_and_have_readable_columns(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut run = admit(&pool, &new_run()).await?;
    let id = run.run_id();
    let table = |name: &str, query: &str| format!("/api/simulation/table/{name}{query}");
    for (path, status) in [
        (table("sim_result", ""), 400),
        (table("sim_item_cost", "?run=x"), 400),
        (
            table("sim_item_cost", &format!("?run={}", Uuid::now_v7())),
            404,
        ),
        (table("sim_run", &format!("?run={id}")), 404),
    ] {
        call(&pool, "GET", &path, &Value::Null, status).await?;
    }
    let error = call(&pool, "GET", &table("sim_result", ""), &Value::Null, 400).await?;
    assert_eq!(error["message"], "Invalid parameter run.");
    for name in ["sim_result", "sim_item_cost"] {
        let page = get(&pool, &table(name, &format!("?run={id}"))).await?;
        assert_eq!(page, json!({"rows": [], "total": 0}));
    }

    run.finish(&result(keys), Counters::default()).await?;
    // A second run must not add rows.
    let mut other = admit_next(&pool).await?;
    other.finish(&result(keys), Counters::default()).await?;
    let read = async |name: &str, query: &str| {
        get(&pool, &table(name, &format!("?run={id}{query}"))).await
    };
    let trials = read("sim_result", "&sort=-lines_on_time&policy_number=1").await?;
    assert_eq!(trials["total"], 2);
    let best = &trials["rows"][0];
    assert_eq!(
        (&best["trial"], &best["lines_on_time"]),
        (&json!(2), &json!(99))
    );
    assert_eq!(best["setup_hours"], "1.000015");
    let hours = &best["work_centers"][0];
    assert_eq!(hours["load_pct"], "62.5");
    assert_eq!(hours["work_center_id"], json!(keys.work_center.to_string()));

    let costs = read("sim_item_cost", "&sort=-cost_difference").await?;
    assert_eq!(costs["total"], 2);
    assert_eq!(costs["rows"][0]["cost_difference"], "2.5");
    assert_eq!(costs["rows"][0]["run_cost"], "12.5");
    assert_eq!(costs["rows"][1]["cost_difference"], Value::Null);
    let found = read(
        "sim_item_cost",
        "&search=gear&search_in=item.number,item.name&sort=item.number,site_location.number,item.base_uom.code&limit=1",
    )
    .await?;
    assert_eq!(found["total"], 2);
    let groups = read("sim_result", "&group_by=policy_name").await?;
    assert_eq!(groups["rows"][0]["count"], 2);
    assert_eq!(groups["rows"][0]["sum_lines_due"], "200");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_detail_has_a_result_for_each_condition(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut new = matrix_run();
    let from = json!({"vary": [], "vary_combinations": false, "policies": 1, "conditions": 2,
                      "left_out": 2});
    new.settings["generated_from"] = from.clone();
    let mut run = admit(&pool, &new).await?;
    run.finish(&matrix_result(result(keys)), Counters::default())
        .await?;
    let answer = get(&pool, &format!("/api/simulation/{}", run.run_id())).await?;
    assert_eq!(answer["failed_cases"], 1);
    assert_eq!(
        (&answer["left_out"], &answer["generated_from"]),
        (&json!(2), &from)
    );
    assert_eq!(
        answer["conditions"],
        json!([
            {"number": 1, "name": "today", "settings": {}, "changes": {},
             "event_variants": {"run_time_pct": 1}},
            {"number": 2, "name": "slow",
             "settings": {"supplier_lead_time_days": {"percent": "20"}},
             "changes": {"supplier_lead_time_days": {"percent": "20"}},
             "event_variants": {"run_time_pct": 1}}
        ])
    );
    assert_eq!(
        answer["varied_conditions"],
        json!(["supplier_lead_time_days"])
    );
    let path = "item_settings.safety_stock_days";
    assert_eq!(answer["varied"], json!([path]));
    let second = &answer["policies"][1];
    assert_eq!(second["changes"], json!({path: {"set": 5}}));
    let [today, slow] = [0, 1].map(|index| &second["results"][index]);
    assert_eq!(
        today["item_changes"],
        json!([{"setting": "safety_stock_days", "group": "purchased", "items": 3, "changed": 2,
                "not_possible": 0, "average_before": "0", "average_after": "18.4"}])
    );
    // The first policy misses 10 and 1 lines today, and the second one 5 and 1.
    assert_eq!(
        today["compared_with_first"]["missed_lines"],
        json!({"better": 1, "equal": 1, "worse": 0, "mean": "-2.5", "p10": "-5", "p90": "0"})
    );
    assert_eq!(
        slow,
        &json!({
            "condition_number": 2, "status": "failed",
            "error_message": "trial 3, plan of 2026-01-06: no lot for test-gear",
            "item_changes": [], "extra_days": null, "values": null, "work_centers": null, "compared_with_first": null
        })
    );
    let list = get(&pool, "/api/simulation").await?;
    let row = &list["simulations"][0];
    assert_eq!(row["conditions"], json!(["today", "slow"]));
    assert_eq!(row["failed_cases"], 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_check_answers_200_also_with_faults(pool: PgPool) -> TestResult {
    let path = "/api/simulation/check";
    let check = async |body: &Value, status| call(&pool, "POST", path, body, status).await;
    let mut body = settings();
    body["vary"] = json!([{"place": "policy", "setting": "max_days_early", "values": [14]}]);
    let answer = check(&body, 200).await?;
    assert_eq!(answer["can_start"], true, "{answer}");
    assert_eq!(answer["policies"][2]["name"], "Early start: 14");
    assert_eq!(
        answer["policies"][2]["changes"],
        json!({"max_days_early": 14})
    );
    assert_eq!(answer["cases"].as_array().map(Vec::len), Some(3));
    assert_eq!(
        (&answer["trials"], &answer["replans"], &answer["mrp_runs"]),
        (&json!(3), &json!(9), &json!(7))
    );
    assert_eq!(answer["estimate"], Value::Null);
    body["days"] = json!("many");
    let answer = check(&body, 200).await?;
    assert_eq!(answer["can_start"], false);
    assert_eq!(
        (&answer["replans"], &answer["mrp_runs"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(
        answer["errors"],
        json!([{"code": "invalid_setting", "field": "days", "message": "must be a whole number"}])
    );
    assert_eq!(
        (&answer["days"], &answer["cases"]),
        (&Value::Null, &Value::Null)
    );
    check(&json!([]), 400).await?;
    assert_eq!(runs(&pool).await?, 0);
    Ok(())
}

/// Counts the sessions of the database that wait for a lock of a table.
async fn waiting(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks
         WHERE NOT granted AND locktype = 'relation'
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    )
    .fetch_one(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_check_stops_after_the_client_leaves(pool: PgPool) -> TestResult {
    // The check first counts the rows of one table and later reads the other one.
    let hold = async |table: &str| {
        let mut session = pool.acquire().await?.detach();
        let lock = format!("BEGIN; LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE");
        sqlx::raw_sql(sqlx::AssertSqlSafe(lock))
            .execute(&mut session)
            .await?;
        anyhow::Ok(session)
    };
    let first = hold("production_execution").await?;
    let last = hold("bom_operation").await?;
    let (program, address) = service(&pool)?;
    let work = async {
        let body = settings().to_string();
        let mut stream = TcpStream::connect(&address).await?;
        let request = format!(
            "POST /api/simulation/check HTTP/1.1\r\nhost: {address}\r\n\
             content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await?;
        while waiting(&pool).await? == 0 {
            sleep(Duration::from_millis(20)).await;
        }
        drop(stream);
        sleep(Duration::from_millis(500)).await;
        first.close().await?;
        // The present query ends, and nobody asks the next one.
        while waiting(&pool).await? > 0 {
            sleep(Duration::from_millis(20)).await;
        }
        sleep(Duration::from_secs(1)).await;
        ensure!(waiting(&pool).await? == 0, "the check goes on");
        anyhow::Ok(())
    };
    let end = timeout(Duration::from_secs(60), work).await;
    let log = stop(program)?;
    end?.with_context(|| format!("log: {log}"))?;
    last.close().await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_settings_list_has_every_setting_and_the_present_defaults(pool: PgPool) -> TestResult {
    sqlx::query(
        "UPDATE system_setting SET plan_capacity = true, capacity_limit_pct = 85.50,
                capacity_buffer_days = 2, combine_days = 14",
    )
    .execute(&pool)
    .await?;
    let list = get(&pool, "/api/simulation/setting").await?;
    let rows = list["settings"].as_array().context("settings")?;
    let count = |place: &str| rows.iter().filter(|row| row["place"] == place).count();
    let places = ["policy", "item_settings", "conditions", "event_variants"];
    assert_eq!(places.map(count), [19, 11, 5, 9]);
    let find = |key: &str| {
        let row = rows.iter().find(|row| row["key"] == key);
        row.with_context(|| format!("no {key}"))
    };
    for (key, default) in [
        ("plan_capacity", json!(true)),
        ("capacity_limit_pct", json!("85.5")),
        ("capacity_buffer_days", json!(2)),
        ("combine_days", json!(14)),
        ("schedule_days", json!(1)),
        ("release_days", json!(7)),
        ("released_work_dates", json!("schedule")),
        ("capacity_period_days", json!(1)),
        ("combine_start", json!("fixed")),
        ("open_order_tolerance_days", json!(null)),
        ("allow_short_production", json!(true)),
        ("max_days_early", json!(0)),
        ("material_scope", json!("operation")),
        ("supply_links", json!("shared")),
        ("priority_policy", json!("due_date")),
        ("safety_stock_days", Value::Null),
    ] {
        assert_eq!(find(key)?["default"], default, "{key}");
    }
    // These four decide when the factory plans and when a work order is real.
    for key in [
        "replan_days",
        "schedule_days",
        "release_days",
        "released_work_dates",
    ] {
        let row = find(key)?;
        let choice = key == "released_work_dates";
        let unit = if choice { Value::Null } else { json!("days") };
        assert_eq!(row["unit"], unit, "{key}");
        assert_eq!(
            (&row["vary"], &row["available"]),
            (&json!(true), &json!(true)),
            "{key}"
        );
    }
    assert_eq!(find("release_days")?["label"], "Release window");
    let short = find("allow_short_production")?;
    assert_eq!(
        (&short["type"], &short["vary"]),
        (&json!("flag"), &json!(true))
    );
    assert_eq!(short["available"], true);
    let scenario = json!([{"value": "baseline", "label": "baseline"}]);
    assert_eq!(find("forecast_scenario")?["choices"], scenario);
    assert_eq!(find("max_days_early")?["available"], true);
    for row in rows.iter().filter(|row| row["place"] != "event_variants") {
        assert_eq!(row["available"], true, "{}", row["key"]);
    }
    assert_eq!(
        list["groups"][1],
        json!({"value": "assembly", "label": "Assemblies"})
    );
    assert_eq!(list["distributions"].as_array().map(Vec::len), Some(3));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_detail_and_the_list_show_the_rest_time(pool: PgPool) -> TestResult {
    let mut run = admit(&pool, &matrix_run()).await?;
    let path = format!("/api/simulation/{}", run.run_id());
    let read = async || {
        let detail = get(&pool, &path).await?;
        let list = get(&pool, "/api/simulation").await?;
        let row = list["simulations"][0]["remaining_seconds"].clone();
        anyhow::Ok((detail["remaining_seconds"].clone(), row))
    };
    assert_eq!(read().await?, (Value::Null, Value::Null));
    run.start_calculation(&Vec::new().into()).await?;
    let done = Counters {
        trials: 2,
        replans: 20,
        skipped_replans: 10,
        only_schedules: 0,
        open_replans: Some(30),
    };
    run.save_progress(done).await?;
    sqlx::query("UPDATE sim_run SET seconds_per_replan = 0.5")
        .execute(&pool)
        .await?;
    assert_eq!(read().await?, (json!(15), json!(15)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_tables_of_the_late_days_can_be_read(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut found = result(keys);
    let key = |id: Uuid| mrp_core::ExtKey(id.to_string());
    found.charts.late_reasons.push(LateReasonRow {
        policy_number: 1,
        condition_number: 1,
        key: LateKey {
            reason: LateReason::StartedTooLate,
            item_id: Some(key(keys.item)),
            site_location_id: Some(key(keys.site)),
            vendor_id: None,
            origin_site_location_id: None,
            work_center_id: None,
        },
        late_days: days(4_500_000),
        late_lines: 2,
        trials: 1,
    });
    found.charts.late_lines.push(LateLineRow {
        policy_number: 1,
        condition_number: 1,
        trial: 2,
        line: LateLine {
            line: key(keys.item),
            late_days: 4,
            shipped_at: None,
            steps: Vec::new(),
            rest: Vec::new(),
        },
    });
    let mut run = admit(&pool, &new_run()).await?;
    run.finish(&found, Counters::default()).await?;
    let id = run.run_id();
    let read = async |table: &str| {
        let path = {
            let mark = if table.contains('?') { '&' } else { '?' };
            format!("/api/simulation/table/{table}{mark}run={id}&policy_number=1&sort=-late_days")
        };
        get(&pool, &path).await
    };
    let answer = read("sim_late_reason").await?;
    let row = &answer["rows"][0];
    assert_eq!(
        (&answer["total"], &row["reason"]),
        (&json!(1), &json!("started_too_late"))
    );
    assert_eq!(
        (&row["late_days"], &row["trials"]),
        (&json!("4.5"), &json!(1))
    );
    let other = read("sim_late_reason?search=other&search_in=item.number").await?;
    assert_eq!(other["total"], 0);
    let answer = read("sim_late_line").await?;
    let row = &answer["rows"][0];
    assert_eq!((&row["late_days"], &row["steps"]), (&json!(4), &json!([])));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_31_refuse_retired_priority_for_new_runs(pool: PgPool) -> TestResult {
    let mut sim = settings();
    sim["policies"][0]["priority_policy"] = json!("priority_due_date");
    let response = call(&pool, "POST", RUN, &sim, 422).await?;
    assert_eq!(
        response["errors"][0]["field"],
        "policies[0].priority_policy"
    );
    assert!(
        response["errors"][0]["message"]
            .as_str()
            .is_some_and(|s| s.contains("due_date"))
    );
    let schedule = json!({"priority_policy":"priority_due_date"});
    let response = call(&pool, "POST", "/api/scheduling/run", &schedule, 422).await?;
    assert!(
        response["message"]
            .as_str()
            .is_some_and(|s| s.contains("priority_due_date"))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_31_read_stored_schedule_and_simulation(pool: PgPool) -> TestResult {
    sqlx::query("INSERT INTO sched_run
        (id,status,engine_version,planning_timezone,capacity_mode,direction,material_mode,priority_policy,snapshot_at,horizon_end_at)
        VALUES (uuidv7(),'running','test','UTC','finite','forward','off','priority_due_date',now(),now()+interval '1 day')")
        .execute(&pool).await?;
    let table = get(&pool, "/api/scheduling/table/sched_run").await?;
    assert_eq!(table["rows"][0]["priority_policy"], "priority_due_date");
    let mut old = new_run();
    old.settings["policies"][0]["priority_policy"] = json!("priority_due_date");
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO sim_run (id, engine_version, settings, status, trials_total, replans_total, completed_at, error_message) VALUES ($1, 'test', $2::text::jsonb, 'failed', 4, 40, now(), 'old failure')")
        .bind(id).bind(old.settings.to_string()).execute(&pool).await?;
    let detail = get(&pool, &format!("/api/simulation/{id}")).await?;
    assert_eq!(
        detail["settings"]["policies"][0]["priority_policy"],
        "priority_due_date"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_31_library_rejects_retired_priority_before_admission(pool: PgPool) -> TestResult {
    let mut new = new_run();
    new.settings["policies"][1]["priority_policy"] = json!("priority_due_date");
    let error = admit(&pool, &new)
        .await
        .err()
        .context("library accepted retired priority")?;
    assert!(error.is_invalid_settings());
    assert!(error.to_string().contains("priority_due_date"));
    assert_eq!(runs(&pool).await?, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn four_requests_refuse_item_entries_before_reading_start_data(pool: PgPool) -> TestResult {
    let keys = keys(&pool).await?;
    let mut first = new_run();
    let items: Vec<_> = (0..201)
        .map(|i| json!({"item":i.to_string(),"site":"S","safety_stock_qty":{"set":"1"}}))
        .collect();
    first.settings["policies"][0]["item_settings"] = json!({"items":items});
    let mut run = admit(&pool, &first).await?;
    let path = format!("/api/simulation/{}/test", run.run_id());
    run.finish(&result(keys), Counters::default()).await?;

    // An attempted read of live orders would now fail.
    sqlx::query("ALTER TABLE sales_order_line RENAME TO unreadable_lines")
        .execute(&pool)
        .await?;
    let mut body = settings();
    body["orders_from"] = json!("generated");
    body["policies"] = json!([first.settings["policies"][0].take()]);
    body["vary"] = json!([{"place":"policy","setting":"max_days_early","values":(1..=999).collect::<Vec<_>>()}]);
    let test = json!({"policy":1,"items":(0..998).map(|i|json!({"item":i.to_string(),"site":"S","safety_stock_qty":{"set":"2"}})).collect::<Vec<_>>()});
    for (url, request, status, count) in [
        (RUN, &body, 422, "201000"),
        ("/api/simulation/check", &body, 200, "201000"),
        (&path, &test, 422, "201998"),
        (&format!("{path}/check"), &test, 422, "201998"),
    ] {
        let answer = call(&pool, "POST", url, request, status).await?;
        assert!(
            answer["errors"][0]["message"]
                .as_str()
                .is_some_and(|m| m.contains(count)),
            "{answer}"
        );
    }
    assert_eq!(runs(&pool).await?, 1);
    Ok(())
}
