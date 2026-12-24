//! Start checks and complete simulations on a small database.

#[path = "common/factory.rs"]
mod factory;

use factory::mrp::allocation::{Demand, Supply};
use factory::{Factory, TestResult, decimal, settings};
use mrp_core::fixture::day;
use mrp_core::{DemandRef, ExtKey};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sim_core::runner::{NoRunWatch, run};
use sim_core::settings::{
    CombineDays, EventRange, Events, LateEvents, RunSettings, StationStopEvents,
};
use sqlx::PgPool;
use wamn_sim::{Error, RunStatus, Simulation, admit, read_run, simulate, start_data};

fn range(low: &str, likely: &str, high: &str) -> EventRange {
    EventRange {
        low: decimal(low),
        likely: decimal(likely),
        high: decimal(high),
    }
}

fn events() -> Events {
    let late = |percent: i64, days| LateEvents {
        percent: percent.into(),
        days,
    };
    Events {
        station_stops: Some(StationStopEvents {
            mean_open_hours: 40.into(),
            repair_hours: range("1", "4", "24"),
        }),
        setup_time_factor: Some(range("0.8", "1", "1.5")),
        run_time_factor: Some(range("0.9", "1", "1.25")),
        late_purchases: Some(late(20, range("1", "3", "15"))),
        late_transfers: Some(late(10, range("1", "1", "5"))),
        part_use_factor: Some(range("1", "1.01", "1.05")),
        assembly_scrap_pct: Some(range("0", "2", "13")),
    }
}

/// Two policies with a warm-up of three days.
fn two_policies() -> RunSettings {
    let mut settings = settings(27, &["base", "combine 20"]);
    settings.warm_up_days = 3;
    settings.trials = 2;
    settings.policies[1].combine_days = Some(CombineDays::Days(20));
    settings
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_call_runs_and_stores_a_complete_simulation(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "America/New_York").await?;
    f.demand().await?;
    sqlx::query("UPDATE system_setting SET plan_capacity = true, capacity_limit_pct = 85")
        .execute(&pool)
        .await?;
    // Nobody needs the wire after this date, but the catalog looks wrong.
    sqlx::query("UPDATE item_source SET expiration_at = '2026-02-20T00:00Z' WHERE item_id = $1")
        .bind(f.wire)
        .execute(&pool)
        .await?;
    let mut settings = two_policies();
    settings.policies[1].replan_days = 2;
    let done = simulate(&pool, settings.clone()).await?;
    let [warning] = &done.warnings[..] else {
        return Err(format!("one warning, got {:?}", done.warnings).into());
    };
    assert!(warning.starts_with("Last source for item"), "{warning}");
    assert!(warning.contains(&f.wire.to_string()), "{warning}");
    let id = done.run_id;
    let stored = read_run(&pool, id).await?;
    let record = &stored.record;
    assert_eq!(record.status, RunStatus::Completed);
    assert_eq!((record.trials_done, record.trials_total), (4, 4));
    assert_eq!((record.replans_done, record.replans_total), (90, 90));
    // The stored settings have a value for everything that the caller omitted.
    let policy = &record.settings["policies"][0];
    let expected = json!({
        "name": "base", "replan_days": 1, "display_horizon_days": factory::DISPLAY,
        "combine_days": "item", "plan_capacity": true, "capacity_limit_pct": "85",
        "capacity_buffer_days": 0, "max_days_early": 0, "material_scope": "operation",
        "priority_policy": "due_date", "forecast_scenario": "baseline"
    });
    assert_eq!(policy, &expected);
    assert_eq!(record.varied(), ["combine_days", "replan_days"].into());
    assert_eq!(record.settings["timezone"], "America/New_York");
    assert_eq!(record.settings["counted_from"], "2026-01-08");
    assert_eq!(record.settings["end_date"], "2026-02-04");
    assert!(record.settings["threads"].as_u64() > Some(0));

    let policies = stored.policies.ok_or("no results")?;
    let [base, pooled] = [&policies[0].trials, &policies[1].trials];
    // Without events, all trials are equal.
    assert_eq!(base[0], base[1]);
    let (base, pooled) = (&base[0], &pooled[0]);
    // The part of the valve takes 60 days, and nobody orders the gasket of the cap.
    assert_eq!(base.lines_due, 10);
    assert_eq!((base.lines_not_shipped, pooled.lines_not_shipped), (2, 2));
    assert!(base.lines_on_time > 0, "{base:?}");
    assert!(pooled.setup_hours < base.setup_hours);
    assert!(pooled.stock_value_avg > base.stock_value_avg);
    // The transfer is a cost of the west site at the cost of the east site.
    let items: i64 = sqlx::query_scalar("SELECT count(*) FROM sim_item_cost WHERE sim_run_id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert!(items >= 8, "{items}");

    // A second run with another number of threads gives the same rows.
    settings.threads = Some(1);
    let again = simulate(&pool, settings).await?;
    assert_eq!(again.warnings, done.warnings);
    let again = read_run(&pool, again.run_id)
        .await?
        .policies
        .ok_or("no results")?;
    assert_eq!(again, policies);
    Ok(())
}

// Rows 29 to 32 and 36 on data of the database. Debug builds check every balance.
#[sqlx::test(migrations = "../../migrations")]
async fn random_events_run_on_data_of_the_database(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let mut settings = two_policies();
    settings.trials = 4;
    settings.events = Some(events());
    settings.policies[0].plan_capacity = Some(true);
    let simulation = Simulation::prepare(&pool, settings).await?;
    let mut data = start_data(&pool, &simulation).await?;
    let mut results = Vec::new();
    for threads in [1, 8] {
        data.settings.threads = Some(threads);
        results.push(run(&data, &NoRunWatch)?);
    }
    assert_eq!(results[0], results[1]);
    let trials = &results[0].policies[0].trials;
    assert!(trials.iter().any(|trial| trial != &trials[0]));
    for trial in results[0].policies.iter().flat_map(|p| &p.trials) {
        assert!(trial.stop_hours > Decimal::ZERO);
        let total = trial.job_cost_at_standard - trial.output_standard_cost;
        let five = trial.cause_lot_size
            + trial.cause_run_time
            + trial.cause_material
            + trial.cause_scrap
            + trial.cause_source;
        assert!((total - five).abs() < decimal("0.000000001"), "{trial:?}");
    }
    Ok(())
}

async fn refused(pool: &PgPool) -> TestResult<Error> {
    let simulation = Simulation::prepare(pool, two_policies()).await?;
    match start_data(pool, &simulation).await {
        Ok(_) => Err("the start data has no fault".into()),
        Err(error) => Ok(error),
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_start_check_counts_every_unsupported_order(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // One planned order becomes firm before the other orders exist.
    let run = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(factory::mrp::snapshot_at()),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let run = wamn_mrp::run(&pool, &run).await?.run_id;
    let planned = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 ORDER BY id LIMIT 1",
    )
    .bind(run)
    .fetch_one(&pool)
    .await?;
    wamn_mrp::firm_planned_order(&pool, planned).await?;
    let west = &f.west;
    for label in ["job-1", "job-2"] {
        west.work_order(label, f.pump, 3, 0, 0, 4).await?;
    }
    let order = west.transfer_order("trip", f.east.site.id, 0, 2).await?;
    west.transfer_line(order, 1, f.motor, 2, 0, 0).await?;
    west.transfer_line(order, 2, f.motor, 2, 2, 1).await?;
    // This line has nothing left to do.
    west.transfer_line(order, 3, f.motor, 2, 2, 2).await?;
    west.lot_stock("lot-1", f.shell, 2, 9).await?;
    let late = west.purchase_order("late").await?;
    west.purchase_line(late, 1, f.bolt, 3, 0, -1).await?;
    let undated = west.purchase_line(late, 2, f.bolt, 3, 0, 5).await?;
    sqlx::query(
        "UPDATE purchase_order_line SET promised_at = NULL, requested_at = NULL WHERE id = $1",
    )
    .bind(undated)
    .execute(&pool)
    .await?;

    let error = refused(&pool).await?;
    assert!(error.is_invalid_start(), "{error}");
    let faults: Vec<_> = error
        .start_faults()
        .iter()
        .map(|fault| (fault.subject, fault.count))
        .collect();
    assert_eq!(
        faults,
        [
            ("open work orders", 2),
            ("firm planned orders", 1),
            ("open transfer order lines", 2),
            ("stock with an expiration date", 1),
            ("open purchases without a usable date", 2),
        ]
    );
    let text = error.to_string();
    for part in ["2 open work orders", "lot-1", "(no date)", "(2026-01-04)"] {
        assert!(text.contains(part), "{part}: {text}");
    }

    // The failed run keeps the text and has no results.
    let simulation = Simulation::prepare(&pool, two_policies()).await?;
    let handle = admit(&pool, &simulation.new_run()?).await?;
    let id = handle.run_id();
    let error = simulation
        .execute(&pool, handle)
        .await
        .expect_err("a fault");
    assert!(error.is_run_failed(), "{error}");
    let record = read_run(&pool, id).await?.record;
    assert_eq!(record.status, RunStatus::Failed);
    let message = record.error_message.ok_or("no message")?;
    assert!(message.contains("2 open work orders"), "{message}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_start_check_finds_reservations_and_setup_times(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let line: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM sales_order_line WHERE item_id = $1 ORDER BY line_number LIMIT 1",
    )
    .bind(f.bolt)
    .fetch_one(&pool)
    .await?;
    let lock = f.west.allocation("lock").await?;
    let (supply, demand) = (Supply::Inventory("test-bolts"), Demand::Sales(line, None));
    f.west.lock(lock, 1, f.bolt, supply, demand, 2).await?;
    sqlx::raw_sql(
        "INSERT INTO sched_setup_family (id, code, name) VALUES (uuidv7(), 'red', 'Red');
         INSERT INTO sched_setup_matrix (id, resource_id, from_type, to_setup_family_id, setup_s)
             SELECT uuidv7(), r.id, 'any', f.id, 60 FROM sched_resource r, sched_setup_family f",
    )
    .execute(&pool)
    .await?;
    let error = refused(&pool).await?;
    let faults: Vec<_> = error
        .start_faults()
        .iter()
        .map(|fault| (fault.subject, fault.count))
        .collect();
    assert_eq!(
        faults,
        [
            ("active reservations", 1),
            ("setup times that depend on the order of the work", 4),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_start_check_names_invalid_catalog_data(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // A second revision starts during the run, a price is missing and stock has no source.
    sqlx::query("UPDATE item_source SET bom_revision_id = NULL WHERE item_id = $1")
        .bind(f.valve)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id, effective_at)
         SELECT r.bom_id, r.site_location_id, 'B', 'valve-B', r.status_id, '2026-02-10'
         FROM bom_revision r JOIN item_source s ON s.bom_id = r.bom_id WHERE s.item_id = $1",
    )
    .bind(f.valve)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE item SET unit_cost = NULL WHERE id = $1")
        .bind(f.wire)
        .execute(&pool)
        .await?;
    let error = refused(&pool).await?;
    let faults = error.start_faults();
    let subjects: Vec<_> = faults.iter().map(|fault| fault.subject).collect();
    assert_eq!(subjects, ["BOM revision", "cost", "cost"], "{error}");
    assert!(faults[0].message.contains("test-valve") && faults[0].message.contains("valve-B"));

    sqlx::raw_sql("DELETE FROM bom_revision WHERE number = 'valve-B'")
        .execute(&pool)
        .await?;
    let error = refused(&pool).await?;
    let faults = error.start_faults();
    assert_eq!(faults.len(), 1, "{error}");
    assert_eq!(faults[0].subject, "cost");
    assert!(faults[0].message.contains("test-wire"), "{error}");

    sqlx::query("UPDATE item SET unit_cost = 1 WHERE id = $1")
        .bind(f.wire)
        .execute(&pool)
        .await?;
    let odd = f.west.item("odd").await?;
    sqlx::query("UPDATE item_planning_policy SET planning_method = 'none' WHERE item_id = $1")
        .bind(odd)
        .execute(&pool)
        .await?;
    f.west.stock("odds", odd, 3).await?;
    let error = refused(&pool).await?;
    let faults = error.start_faults();
    assert_eq!(faults.len(), 1, "{error}");
    assert_eq!(faults[0].subject, "stock without a cost");
    assert!(
        faults[0].message.contains("test-odd at test-site"),
        "{error}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_start_check_names_work_centers_without_an_open_station(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let expect = |error: Error, count: u64, parts: &[&str]| {
        assert!(error.is_invalid_start(), "{error}");
        let faults = error.start_faults();
        let found = faults
            .iter()
            .find(|fault| fault.subject == "work centers without an open station");
        let found = found.expect("the fault");
        assert_eq!(found.count, count, "{error}");
        for part in parts {
            assert!(found.message.contains(part), "{part}: {error}");
        }
        faults.len()
    };
    let motor = "test-east-center (operation test-motor-test-east-A-10)";
    let pump = "test-press (operation test-pump-test-site-A-10-next)";

    // An inactive station and an empty group, together with another fault.
    sqlx::raw_sql(
        "UPDATE sched_resource SET active = false WHERE code = 'test-east-center';
         DELETE FROM sched_resource_group_member;
         UPDATE item SET unit_cost = NULL WHERE number = 'test-wire'",
    )
    .execute(&pool)
    .await?;
    assert_eq!(expect(refused(&pool).await?, 2, &[motor, pump]), 2);
    // The own station of the work center does not replace the group.
    sqlx::raw_sql("UPDATE item SET unit_cost = 4 WHERE number = 'test-wire'")
        .execute(&pool)
        .await?;
    assert_eq!(expect(refused(&pool).await?, 2, &[motor, pump]), 1);
    sqlx::raw_sql("DELETE FROM sched_resource_group")
        .execute(&pool)
        .await?;
    assert_eq!(expect(refused(&pool).await?, 1, &[motor]), 1);

    // No station at all.
    sqlx::raw_sql("DELETE FROM sched_resource WHERE code = 'test-east-center'")
        .execute(&pool)
        .await?;
    assert_eq!(expect(refused(&pool).await?, 1, &[motor]), 1);

    // An active station that never opens.
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(), 'closed', 'Closed');
         INSERT INTO sched_resource (id, site_location_id, code, name, shift_calendar_id,
                                     resource_type, work_center_id, efficiency_factor)
             SELECT uuidv7(), w.site_location_id, w.number, w.number, c.id, 'work_center', w.id, 1
             FROM work_center w JOIN shift_calendar c ON c.code = 'closed'
             WHERE w.number = 'test-east-center'",
    )
    .execute(&pool)
    .await?;
    assert_eq!(expect(refused(&pool).await?, 1, &[motor]), 1);
    sqlx::raw_sql(
        "UPDATE sched_resource SET shift_calendar_id = (SELECT id FROM shift_calendar WHERE code = 'both')
         WHERE code = 'test-east-center'",
    )
    .execute(&pool)
    .await?;
    let simulation = Simulation::prepare(&pool, two_policies()).await?;
    start_data(&pool, &simulation).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn settings_of_the_system_count_only_at_the_preparation(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let simulation = Simulation::prepare(&pool, two_policies()).await?;
    let before = start_data(&pool, &simulation).await?;
    sqlx::query(
        "UPDATE system_setting SET plan_capacity = true, combine_days = 30, capacity_buffer_days = 5",
    )
    .execute(&pool)
    .await?;
    let after = start_data(&pool, &simulation).await?;
    assert_eq!(after.settings, before.settings);
    for (after, before) in after.policies.iter().zip(&before.policies) {
        assert_eq!(after.snapshot, before.snapshot);
    }
    let later = Simulation::prepare(&pool, two_policies()).await?;
    let policy = &later.settings().policies[0];
    assert_eq!(policy.plan_capacity, Some(true));
    assert_eq!(policy.combine_days, Some(CombineDays::Days(30)));
    assert_eq!(policy.capacity_buffer_days, Some(5));

    // The run cannot start if its dates have another meaning.
    sqlx::query("UPDATE system_setting SET timezone = 'Asia/Tokyo'")
        .execute(&pool)
        .await?;
    let error = start_data(&pool, &simulation).await.expect_err("a change");
    assert!(error.is_timezone_changed(), "{error}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_sales_line_without_a_date_is_due_on_the_start_date(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let line: uuid::Uuid = sqlx::query_scalar(
        "UPDATE sales_order_line SET promised_at = NULL, requested_at = NULL
         WHERE item_id = $1 RETURNING id",
    )
    .bind(f.bolt)
    .fetch_one(&pool)
    .await?;
    let simulation = Simulation::prepare(&pool, settings(4, &["base"])).await?;
    let data = start_data(&pool, &simulation).await?;
    let demand = DemandRef::SalesOrderLine(ExtKey(line.to_string()));
    let inputs = &data.policies[0];
    assert_eq!(inputs.undated, [demand.clone()].into());
    let sales = &inputs.opening.sales;
    let sale = sales
        .iter()
        .find(|sale| sale.demand == demand)
        .ok_or("no sale")?;
    assert_eq!(sale.need_date, day(0));
    let result = run(&data, &NoRunWatch)?;
    let trial = &result.policies[0].trials[0];
    assert_eq!((trial.lines_due, trial.lines_on_time), (1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn wrong_settings_name_every_fault(pool: PgPool) -> TestResult {
    let mut settings = two_policies();
    settings.days = 0;
    settings.policies[1].name = "base".into();
    let error = Simulation::prepare(&pool, settings)
        .await
        .expect_err("faults");
    assert!(error.is_invalid_settings());
    let fields: Vec<_> = error.setting_faults().iter().map(|f| &*f.field).collect();
    assert_eq!(fields, ["days", "policies[1].name"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn policies_share_equal_planning_inputs_and_cover_the_last_plan(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let mut settings = settings(60, &["base", "early", "weekly", "pooled"]);
    settings.policies[1].max_days_early = -1;
    settings.policies[2].replan_days = 7;
    settings.policies[3].combine_days = Some(CombineDays::Days(30));
    let simulation = Simulation::prepare(&pool, settings).await?;
    let data = start_data(&pool, &simulation).await?;
    let same = |a: usize, b: usize| std::sync::Arc::ptr_eq(&data.policies[a], &data.policies[b]);
    assert!(same(0, 1) && same(0, 2) && !same(0, 3));
    let base = &data.policies[0];
    assert_eq!(base.horizons.len(), 60);
    // The part with a lead time of 60 working days extends the last horizon most.
    let last = base.horizons[&(day(0) + chrono::Days::new(59))];
    assert!(last > day(59 + 40 + 60), "{last}");
    assert!(base.snapshot.calc_horizon_date >= last);
    assert!(data.factory.clock.day(last).is_ok());
    let stored: Value = simulation.new_run()?.settings;
    assert_eq!(stored["policies"].as_array().map(Vec::len), Some(4));
    Ok(())
}
