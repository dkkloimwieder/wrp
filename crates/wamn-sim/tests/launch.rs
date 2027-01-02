//! Defaults, first checks and admission of a simulation.

#[path = "../../wamn-mrp/tests/common/mod.rs"]
mod mrp;

use mrp::allocation::{Demand, Supply};
use mrp_core::fixture::day;
use serde_json::{Value, json};
use sqlx::PgPool;
use wamn_sim::{
    DataProblemCode, Error, RunStatus, complete_settings, parse_settings, processors, read_record,
    start_run,
};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn document() -> Value {
    json!({
        "note": "invented", "start_date": day(0), "warm_up_days": 5, "days": 10, "trials": 2,
        "policies": [{"name": "system"}, {
            "name": "own", "replan_days": 7, "schedule_days": 3, "release_days": 0,
            "released_work_dates": "schedule", "allow_short_production": false,
            "display_horizon_days": 60, "combine_days": "item",
            "combine_start":"fixed", "open_order_tolerance_days":5, "capacity_period_days":1,
            "plan_capacity": false, "capacity_limit_pct": "85.50", "capacity_buffer_days": 0,
            "max_days_early": -1, "material_scope": "order", "priority_policy": "critical_ratio"
        }],
        "event_variants": {"variable_consumption_pct": [{"low": "0", "high": "5"}]}
    })
}

async fn begin(pool: &PgPool, document: &Value) -> Result<uuid::Uuid, Error> {
    loop {
        match start_run(pool, parse_settings(document)?).await {
            // PostgreSQL frees the lock of a dropped run a moment later.
            Err(error) if error.is_run_in_progress() => {}
            simulation => return Ok(simulation?.run_id()),
        }
    }
}

async fn runs(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM sim_run")
        .fetch_one(pool)
        .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn stored_settings_have_every_value_that_the_run_uses(pool: PgPool) -> TestResult {
    sqlx::query(
        "UPDATE system_setting SET timezone = 'America/New_York', plan_capacity = true,
                capacity_limit_pct = 92.50, capacity_buffer_days = 3, combine_days = 14,
                open_order_tolerance_days = 4, capacity_period_days = 7, combine_start = 'first_need'",
    )
    .execute(&pool)
    .await?;
    let id = begin(&pool, &document()).await?;
    // A later change of the system settings does not change the stored ones.
    sqlx::query("UPDATE system_setting SET combine_days = NULL, plan_capacity = false")
        .execute(&pool)
        .await?;
    let record = read_record(&pool, id).await?;
    let expected = json!({
        "note": "invented", "start_date": day(0), "warm_up_days": 5, "days": 10,
        "max_extra_days": 180, "holding_cost_pct": "20",
        "trials": 2, "seed": 0, "threads": processors(),
        "start_preset": null, "orders_from": "live", "stock_from": "live",
        "generated_orders": null, "generated_stock": null, "orders_data_set": null,
        "stock_data_set": null,
        "policies": [{
            "name": "system", "replan_days": 1, "schedule_days": 1, "release_days": 7,
            "released_work_dates": "schedule", "allow_short_production": true,
            "combine_start":"first_need", "open_order_tolerance_days":4, "capacity_period_days":7,
            "display_horizon_days": 180, "combine_days": 14, "plan_capacity": true,
            "capacity_limit_pct": "92.5", "capacity_buffer_days": 3,
            "max_days_early": 0, "material_scope": "operation", "priority_policy": "due_date",
            "supply_links": "shared",
            "forecast_scenario": "baseline", "item_settings": {}, "vendor_choice": "stored"
        }, {
            "name": "own", "replan_days": 7, "schedule_days": 3, "release_days": 0,
            "released_work_dates": "schedule", "allow_short_production": false,
            "display_horizon_days": 60, "combine_days": "item",
            "combine_start":"fixed", "open_order_tolerance_days":5, "capacity_period_days":1,
            "plan_capacity": false, "capacity_limit_pct": "85.50", "capacity_buffer_days": 0,
            "max_days_early": -1, "material_scope": "order", "priority_policy": "critical_ratio",
            "supply_links": "shared",
            "forecast_scenario": "baseline", "item_settings": {}, "vendor_choice": "stored"
        }],
        "conditions": [{"name": "stored data"}],
        "event_variants": {
            "setup_time_pct": [], "run_time_pct": [],
            "variable_consumption_pct": [{"low": "0", "high": "5", "distribution": "normal"}],
            "random_scrap_pct": [], "late_purchases": [], "late_transfers": [],
            "station_stops": [], "vendor_performance": [], "vendor_outages": []
        }
    });
    assert_eq!(record.start_settings(), expected);
    let mut stored = expected.clone();
    stored["sales_date"] = json!("promised");
    stored["timezone"] = json!("America/New_York");
    stored["counted_from"] = json!(day(5));
    stored["end_date"] = json!(day(15));
    stored["generated_from"] = json!(null);
    // Only the first policy left its release window out.
    stored["from_default"] = json!([["release_days"], []]);
    stored["condition_matrix"] = json!([
        {"name": "stored data", "condition": 1, "event_variants": {"variable_consumption_pct": 1}}
    ]);
    stored["start_from_default"] = json!(["stock_from"]);
    stored["data_sets"] = json!([]);
    assert_eq!(record.settings, stored);
    // Two policies with two trials. 15 days and 180 extra days give 195 schedules. The
    // second policy has 27 complete weeks with 3 schedules and 6 days with 2 of them.
    assert_eq!((record.trials_total, record.replans_total), (4, 556));

    // The settings of a run start the same run again.
    let again = parse_settings(&record.start_settings())?;
    let again = complete_settings(&pool, again).await?;
    let stored = read_record(&pool, id).await?;
    assert_eq!(json!(again.entries), expected["conditions"]);
    assert_eq!(json!(again.run.event_variants), expected["event_variants"]);
    assert_eq!(again.run.conditions[0].name, stored.conditions()[0].name);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_system_settings_store_the_settings_of_the_items(pool: PgPool) -> TestResult {
    let mut plain = document();
    plain
        .as_object_mut()
        .ok_or("object")?
        .remove("event_variants");
    let id = begin(&pool, &plain).await?;
    let settings = read_record(&pool, id).await?.settings;
    assert_eq!(settings["policies"][0]["combine_days"], "item");
    assert_eq!(settings["policies"][0]["capacity_limit_pct"], "90");
    let events = settings["event_variants"].as_object().ok_or("events")?;
    assert_eq!(events.len(), 9);
    assert!(events.values().all(|variants| *variants == json!([])));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_copy_of_an_old_run_can_name_items_of_the_stock_history(pool: PgPool) -> TestResult {
    // The item does not have to exist any more.
    let mut settings = document();
    settings["stock_items"] = json!(["test-gear"]);
    let id = begin(&pool, &settings).await?;
    let mut old = read_record(&pool, id).await?;
    assert_eq!(old.settings.get("stock_items"), None);
    old.settings["stock_items"] = json!(["test-gear"]);
    // The interface shows the settings of an old run without it.
    assert_eq!(old.start_settings().get("stock_items"), None);
    let copy = begin(&pool, &old.start_settings()).await?;
    let copy = read_record(&pool, copy).await?;
    assert_eq!(copy.settings.get("stock_items"), None);
    assert_eq!(copy.settings["policies"], old.settings["policies"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_scenario_without_a_forecast_is_a_wrong_setting(pool: PgPool) -> TestResult {
    let mut settings = document();
    settings["policies"][1]["forecast_scenario"] = json!("high");
    let error = begin(&pool, &settings).await.expect_err("no forecast");
    assert!(error.is_invalid_settings(), "{error}");
    let fault = &error.setting_faults()[0];
    assert_eq!(fault.field, "policies[1].forecast_scenario");
    assert_eq!(fault.message, "names a scenario without a forecast");
    assert_eq!(runs(&pool).await?, 0);

    let fixture = mrp::Fixture::new(pool.clone()).await?;
    let item = fixture.item("gear").await?;
    fixture.forecast(item, "high", 5, 3).await?;
    begin(&pool, &settings).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unsupported_start_data_is_counted_before_the_start(pool: PgPool) -> TestResult {
    let f = mrp::Fixture::new(pool.clone()).await?;
    let gear = f.item("gear").await?;
    let origin = f.site("origin", f.site.subsidiary, 127).await?;
    // Closed, unlimited and expired rows do not count.
    let mut done = f.clone();
    done.order_status = "closed";
    done.work_order("done", gear, 1, 1, 0, 1).await?;
    let past = done.transfer_order("past", origin.id, 0, 1).await?;
    done.transfer_line(past, 1, gear, 5, 5, 5).await?;
    f.lot_stock("old", gear, 5, 0).await?;
    let stock = f.stock("free", gear, 50).await?;
    let sale = f.sales_order("sale").await?;
    let line = f.sales_line(sale, 1, gear, 9, 0, 3).await?;
    let expired = f.allocation("expired").await?;
    let demand = Demand::Sales(line, None);
    f.lock(expired, 1, gear, Supply::Inventory(&stock), demand, 1)
        .await?;
    sqlx::query("UPDATE allocation SET expires_at = $1")
        .bind(mrp::at(0))
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO production_execution (number, site_location_id, started_at, ended_at) VALUES ('old', $1, $2, $3), ('new', $1, NULL, NULL)")
        .bind(f.site.id)
        .bind(mrp::at(-3))
        .bind(mrp::at(-2))
        .execute(&pool)
        .await?;
    begin(&pool, &document()).await?;
    assert_eq!(runs(&pool).await?, 1);

    // The open orders can start, or the calculation names them.
    f.work_order("job", gear, 5, 0, 1, 2).await?;
    let moving = f.transfer_order("moving", origin.id, 0, 4).await?;
    f.transfer_line(moving, 1, gear, 5, 5, 0).await?;
    let active = f.allocation("active").await?;
    f.lock(active, 1, gear, Supply::Inventory(&stock), demand, 1)
        .await?;
    f.lot_stock("fresh", gear, 5, 30).await?;
    sqlx::query("UPDATE production_execution SET started_at = $1 WHERE number = 'new'")
        .bind(mrp::at(-1))
        .execute(&pool)
        .await?;
    let error = begin(&pool, &document()).await.expect_err("open data");
    assert!(error.is_unsupported_data(), "{error}");
    let found: Vec<_> = error
        .data_problems()
        .iter()
        .map(|problem| (problem.code, problem.count))
        .collect();
    assert_eq!(found, [(DataProblemCode::ExpiringStock, 1)]);
    assert_eq!(
        error.data_problems()[0].message,
        "The database has 1 inventory row with an expiration date. A simulation cannot start with this data."
    );
    // Nothing was stored, and the lock is free.
    assert_eq!(runs(&pool).await?, 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_setup_matrix_prevents_a_start_and_a_firm_order_does_not(pool: PgPool) -> TestResult {
    let f = mrp::Fixture::new(pool.clone()).await?;
    let gear = f.item("gear").await?;
    f.buy(gear, 2).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, gear, 9, 0, 5).await?;
    let options = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(mrp::snapshot_at()),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    wamn_mrp::run(&pool, &options).await?;
    let order: uuid::Uuid = sqlx::query_scalar("SELECT id FROM mrp_planned_order")
        .fetch_one(&pool)
        .await?;
    // A plan that nobody confirmed does not matter.
    begin(&pool, &document()).await?;
    wamn_mrp::firm_planned_order(&pool, order).await?;
    begin(&pool, &document()).await?;
    sqlx::raw_sql(
        "INSERT INTO sched_setup_family (id, code, name) VALUES (uuidv7(), 'RED', 'Red');
         INSERT INTO sched_resource_group (id, site_location_id, code, name)
         SELECT uuidv7(), id, 'G', 'G' FROM location WHERE site;
         INSERT INTO sched_setup_matrix (id, group_id, from_type, to_setup_family_id, setup_s)
         SELECT uuidv7(), g.id, 'any', f.id, 60 FROM sched_resource_group g, sched_setup_family f",
    )
    .execute(&pool)
    .await?;
    let error = begin(&pool, &document()).await.expect_err("a setup matrix");
    let codes: Vec<_> = error.data_problems().iter().map(|p| p.code).collect();
    assert_eq!(codes, [DataProblemCode::SetupMatrix]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_first_and_the_last_accepted_date_start_a_run(pool: PgPool) -> TestResult {
    for date in ["0001-01-01", "9999-12-31"] {
        let mut settings = document();
        settings["start_date"] = json!(date);
        let id = begin(&pool, &settings).await?;
        assert_eq!(
            read_record(&pool, id).await?.settings["start_date"],
            json!(date)
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_of_an_empty_factory_completes(pool: PgPool) -> TestResult {
    let run = start_run(&pool, parse_settings(&document())?).await?;
    let id = run.run_id();
    let expected = "The warm-up has 5 days, which is less than the usual 120 days. \
                    The results can depend on the start.";
    run.complete(|warnings| assert_eq!(warnings, [expected]))
        .await?;
    let record = read_record(&pool, id).await?;
    assert_eq!(record.status, RunStatus::Completed);
    // The counter has also the schedules of the extra days that nobody needs.
    assert_eq!((record.trials_done, record.replans_done), (4, 556));
    assert_eq!(record.warnings, Some(vec![expected.to_owned()]));
    let complete: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sim_case_recording
         WHERE sim_run_id=$1 AND recorded_metrics @> ARRAY['job_reasons','scrap_days']",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(complete, 2);
    Ok(())
}
