//! Start checks and complete simulations on a small database.

#[path = "common/factory.rs"]
mod factory;

use std::collections::{BTreeMap, BTreeSet};

use factory::{Factory, TestResult, decimal, prepare, settings};
use mrp_core::fixture::day;
use mrp_core::{DemandRef, ExtKey};
use rust_decimal::Decimal;
use serde_json::json;
use sim_core::runner::{NoRunWatch, run};
use sim_core::settings::{
    CombineDays, EventVariants, LateVariant, Range, RunSettings, StopVariant,
};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::metric::{
    Cell, Dimension, KeyValue, METRICS, MetricFilters, MetricRequest, read_metrics,
};
use wamn_sim::{
    DataProblemCode, Error, NewRun, RunRecord, RunStatus, StartedRun, admit, execute, read_run,
    start_data, start_run,
};

fn range(low: &str, high: &str) -> Range {
    Range::normal(decimal(low), decimal(high))
}

fn events() -> EventVariants {
    let late = |percent: i64, days| LateVariant {
        percent: percent.into(),
        days,
    };
    EventVariants {
        setup_time_pct: vec![range("-20", "50")],
        run_time_pct: vec![range("-10", "25")],
        variable_consumption_pct: vec![range("0", "5")],
        random_scrap_pct: vec![range("0", "13")],
        late_purchases: vec![late(20, range("1", "15"))],
        late_transfers: vec![late(10, range("1", "5"))],
        station_stops: vec![StopVariant {
            mean_open_hours: 40.into(),
            repair_hours: range("1", "24"),
        }],
        ..EventVariants::default()
    }
}

async fn begin(pool: &PgPool, run: RunSettings) -> Result<StartedRun, Error> {
    start_run(pool, run.into()).await
}

/// Runs a complete simulation and returns its ID and its warnings.
async fn simulate(pool: &PgPool, run: RunSettings) -> Result<(Uuid, Vec<String>), Error> {
    let run = begin(pool, run).await?;
    let id = run.run_id();
    let mut warnings = Vec::new();
    run.complete(|found| warnings = found.to_vec()).await?;
    Ok((id, warnings))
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
    let (id, warnings) = simulate(&pool, settings.clone()).await?;
    let [warning, short] = &warnings[..] else {
        return Err(format!("two warnings, got {warnings:?}").into());
    };
    assert!(short.starts_with("The warm-up has 3 days, but "), "{short}");
    assert!(warning.starts_with("Last source for item"), "{warning}");
    assert!(warning.contains(&f.wire.to_string()), "{warning}");
    let stored = read_run(&pool, id).await?;
    let record = &stored.record;
    assert_eq!(record.warnings.as_ref(), Some(&warnings));
    assert_eq!(record.status, RunStatus::Completed);
    assert_eq!((record.trials_done, record.trials_total), (4, 4));
    // Both policies make a schedule on each of 30 days, in two trials.
    assert_eq!((record.replans_done, record.replans_total), (120, 120));
    // The stored settings have a value for everything that the caller omitted.
    let policy = &record.settings["policies"][0];
    let expected = json!({
        "name": "base", "replan_days": 1, "schedule_days": 1, "release_days": 7,
        "released_work_dates": "schedule", "allow_short_production": true,
        "capacity_period_days":1, "combine_start":"fixed","open_order_tolerance_days":null,
        "display_horizon_days": factory::DISPLAY,
        "combine_days": "item", "plan_capacity": true, "capacity_limit_pct": "85",
        "capacity_buffer_days": 0, "max_days_early": 0, "material_scope": "operation",
        "priority_policy": "due_date", "forecast_scenario": "baseline", "item_settings": {},
        "vendor_choice": "stored", "supply_links": "shared"
    });
    assert_eq!(policy, &expected);
    let varied = ["combine_days", "replan_days"].map(String::from);
    assert_eq!(record.varied(), varied.into());
    assert!(record.calculation_started_at > Some(record.started_at));
    assert!(record.seconds_per_replan > Some(Decimal::ZERO));
    let parts = record.start_data.as_ref().and_then(|data| data.as_object());
    assert_eq!(parts.map(serde_json::Map::len), Some(5));
    assert_eq!(record.settings["timezone"], "America/New_York");
    assert_eq!(record.settings["counted_from"], "2026-01-08");
    assert_eq!(record.settings["end_date"], "2026-02-04");
    assert!(record.settings["threads"].as_u64() > Some(0));

    let results = stored.results.ok_or("no results")?;
    let [base, pooled] = [results[0].trials(), results[1].trials()];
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
    let (again, found) = simulate(&pool, settings).await?;
    assert_eq!(found, warnings);
    let again = read_run(&pool, again).await?.results.ok_or("no results")?;
    assert_eq!(again, results);
    Ok(())
}

/// Reads all metrics that have a value by day, for each policy and trial.
///
/// The stock of an item needs an item, so [stock_of_items_agrees] compares it.
async fn by_trial(
    pool: &PgPool,
    run: Uuid,
    filters: &MetricFilters,
) -> TestResult<Vec<(&'static str, KeyValue, KeyValue, Option<Decimal>)>> {
    let dated = METRICS
        .iter()
        .filter(|row| row.dimensions().contains(&Dimension::Day))
        .filter(|row| !row.required(false).contains(&Dimension::Item));
    let mut values = Vec::new();
    for metric in dated {
        let request = MetricRequest {
            metrics: vec![metric.key.into()],
            by: vec!["policy".into(), "trial".into()],
            filters: filters.clone(),
            limit: 100,
            ..MetricRequest::default()
        };
        for row in read_metrics(pool, run, &request).await?.rows {
            let Cell::Value(value) = row.values[metric.key]["value"] else {
                return Err("a number of trials".into());
            };
            values.push((metric.key, row.by["policy"], row.by["trial"], value));
        }
    }
    Ok(values)
}

/// Compares every metric from the tables for charts with the values of the report.
async fn charts_agree(pool: &PgPool, run: Uuid) -> TestResult {
    // The first date is before the run, so the filter leaves every day. But it
    // makes the read use the days and the lines, not the values of the report.
    let mut every_day = MetricFilters::default();
    let report = by_trial(pool, run, &every_day).await?;
    every_day.day.from = Some(day(-30));
    let charts = by_trial(pool, run, &every_day).await?;
    assert_eq!(report.len(), charts.len());
    let mut present = 0;
    for (one, other) in report.iter().zip(&charts) {
        assert_eq!((one.0, one.1, one.2), (other.0, other.1, other.2));
        match (one.3, other.3) {
            (Some(a), Some(b)) => {
                // The costs of all days and sites make the largest sum of rounded values.
                let limit = decimal("0.00005");
                assert!((a - b).abs() <= limit, "{one:?} {other:?}");
                present += usize::from(!a.is_zero());
            }
            (a, b) => assert_eq!(a, b, "{one:?}"),
        }
    }
    assert!(present > 40, "{present}");
    Ok(())
}

/// Compares the stock value of all items at a site with the one of the site.
async fn stock_of_items_agrees(pool: &PgPool, run: Uuid) -> TestResult {
    // Of the first trial, for each date and site.
    let values = async |metric: &str, by: &str| -> TestResult<BTreeMap<String, Vec<Decimal>>> {
        let request = MetricRequest {
            metrics: vec![metric.into()],
            by: by.split(',').map(str::to_owned).collect(),
            filters: MetricFilters {
                policy: Some([1].into()),
                trial: Some([1].into()),
                ..MetricFilters::default()
            },
            limit: 10_000,
            ..MetricRequest::default()
        };
        let mut found = BTreeMap::<_, Vec<_>>::new();
        for row in read_metrics(pool, run, &request).await?.rows {
            let Cell::Value(Some(value)) = row.values[metric]["mean"] else {
                return Err("no value".into());
            };
            let date = row.by.get("day").or(row.by.get("week"));
            let place = format!("{date:?} {:?}", row.by["site"]);
            found.entry(place).or_default().push(value);
        }
        Ok(found)
    };
    for date in ["day", "week"] {
        let sites = values("stock_value", &format!("{date},site")).await?;
        let items = values("item_stock_value", &format!("item,{date},site")).await?;
        assert!(sites.keys().eq(items.keys()));
        for (place, items) in items {
            // Each value of the answer is rounded to six places. The ledger also rounds each
            // change of a stock value to ten places. There is no other difference.
            let limit = decimal("0.000001") * Decimal::from(items.len());
            let (items, site) = (items.iter().sum::<Decimal>(), sites[&place][0]);
            assert!((items - site).abs() <= limit, "{place}: {items} {site}");
            assert!(!site.is_zero());
        }
    }
    Ok(())
}

/// Compares the cost differences of all items with those of the jobs and the received goods.
async fn costs_of_items_agree(pool: &PgPool, run: Uuid) -> TestResult {
    let metrics = [
        "item_supply_cost_difference",
        "job_cost_difference",
        "cause_source_received",
    ];
    let request = MetricRequest {
        metrics: metrics.map(str::to_owned).into(),
        by: vec!["policy".into()],
        limit: 100,
        ..MetricRequest::default()
    };
    let rows = read_metrics(pool, run, &request).await?.rows;
    assert_eq!(rows.len(), 2);
    for row in rows {
        let [items, jobs, received] = metrics.map(|metric| match row.values[metric]["mean"] {
            Cell::Value(value) => value.unwrap_or_default(),
            Cell::Count(count) => count,
        });
        assert!(!items.is_zero());
        // Each of a few dozen rounded values can differ in the last place.
        let limit = decimal("0.0001");
        assert!(
            (items - jobs - received).abs() <= limit,
            "{items} {jobs} {received}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_charts_of_a_real_run_agree_with_its_report(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = two_policies();
    settings.event_variants = events();
    let (run, warnings) = simulate(&pool, settings.clone()).await?;
    // The charts have no limit here. The only warning is about the short warm-up.
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with("The warm-up "), "{warnings:?}");
    charts_agree(&pool, run).await?;

    // Some lines ship in the extra days, with their real days late.
    settings.days = 12;
    settings.max_extra_days = 40;
    let (extra, _) = simulate(&pool, settings).await?;
    charts_agree(&pool, extra).await?;
    stock_of_items_agrees(&pool, run).await?;
    stock_of_items_agrees(&pool, extra).await?;
    costs_of_items_agree(&pool, run).await?;
    costs_of_items_agree(&pool, extra).await?;
    let late: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sim_line_result, unnest(days_late) d
         WHERE sim_run_id = $1 AND need_date + d >= date '2026-01-20'",
    )
    .bind(extra)
    .fetch_one(&pool)
    .await?;
    assert!(late > 0);

    // The booked days of each policy are the late and open days of its lines.
    let days: Vec<(i32, Decimal, i64, i64)> = sqlx::query_as(
        "SELECT policy_number, (
                    SELECT coalesce(sum(late_days), 0) FROM sim_late_reason r
                    WHERE (r.sim_run_id, r.policy_number) = (l.sim_run_id, l.policy_number)
                ), sum(days)::bigint, (
                    SELECT count(*) FROM sim_late_line s
                    WHERE (s.sim_run_id, s.policy_number) = (l.sim_run_id, l.policy_number)
                ) - count(DISTINCT sales_order_line_id) FILTER (WHERE days > 0)
         FROM sim_line_result l, unnest(days_late || open_days) days
         WHERE sim_run_id = $1 GROUP BY sim_run_id, policy_number ORDER BY 1",
    )
    .bind(run)
    .fetch_all(&pool)
    .await?;
    assert_eq!(days.len(), 2);
    for (policy, booked, late, lines) in days {
        assert!(late > 0);
        assert_eq!((booked, lines), (late.into(), 0), "policy {policy}");
    }

    // Every item at each site with a source, also those without sales or stock.
    let odd: Vec<(i32, String)> = sqlx::query_as(
        "WITH place AS (
             SELECT p AS policy_number, s.item_id, s.site_location_id
             FROM (SELECT DISTINCT item_id, site_location_id FROM item_source) s,
                  generate_series(1, 2) p
         ), stock AS (
             SELECT * FROM sim_item_daily
             WHERE sim_run_id = $1 AND first_day = '2026-01-08' AND cardinality(seconds) = 27
               AND cardinality(unit_seconds) = 54
         )
         SELECT policy_number, number
         FROM place FULL JOIN stock USING (policy_number, item_id, site_location_id)
         JOIN item ON item.id = item_id
         WHERE place.item_id IS NULL OR stock.item_id IS NULL",
    )
    .bind(run)
    .fetch_all(&pool)
    .await?;
    assert_eq!(odd, []);
    let empty: Vec<String> = sqlx::query_scalar(
        "SELECT number FROM sim_item_daily JOIN item ON item.id = item_id
         WHERE sim_run_id = $1 AND policy_number = 1 AND 0 = ALL (unit_seconds) ORDER BY 1",
    )
    .bind(run)
    .fetch_all(&pool)
    .await?;
    // Nobody stocks a phantom. The part of the valve comes after the run, and nobody orders
    // the second gasket of the cap.
    assert_eq!(empty, ["test-cap", "test-kit", "test-slow", "test-valve"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_sales_line_without_an_estimated_cost_gives_a_warning(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    // MRP does not plan this item, so it needs no source.
    let odd = f.west.item("odd").await?;
    let order = f.west.sales_order("odd").await?;
    f.west.sales_line(order, 1, odd, 5, 0, 3).await?;
    f.west.sales_line(order, 2, odd, 5, 0, 4).await?;
    sqlx::query("UPDATE item_planning_policy SET planning_method = 'none' WHERE item_id = $1")
        .bind(odd)
        .execute(&pool)
        .await?;
    let (run, warnings) = simulate(&pool, two_policies()).await?;
    // The first warning is about the short warm-up.
    assert_eq!(
        warnings[1..],
        [
            "2 sales lines have no estimated cost, so the values of late sales leave them out: \
          test-odd-1, test-odd-2."
        ]
    );
    let without: Vec<(i32, i64, i64)> = sqlx::query_as(
        "SELECT policy_number, count(*) FILTER (WHERE standard_cost IS NULL),
                count(*) FILTER (WHERE standard_cost > 0)
         FROM sim_line_result WHERE sim_run_id = $1 GROUP BY 1 ORDER BY 1",
    )
    .bind(run)
    .fetch_all(&pool)
    .await?;
    let lines = without.first().map_or(0, |row| row.2);
    assert_eq!(without, [(1, 2, lines), (2, 2, lines)]);
    assert!(lines > 0);
    Ok(())
}

// A database can have many years of finished orders.
#[sqlx::test(migrations = "../../migrations")]
async fn the_start_data_leaves_out_the_owners_of_finished_sales(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let old = f.west.sales_order("old").await?;
    let closed = f.west.sales_line(old, 1, f.pump, 5, 0, 8).await?;
    f.west.sales_line(old, 2, f.pump, 3, 3, 9).await?;
    sqlx::query(
        "UPDATE sales_order_line SET status_id = (SELECT id FROM sales_order_line_status WHERE NOT open LIMIT 1)
         WHERE id = $1",
    )
    .bind(closed)
    .execute(&pool)
    .await?;
    let complete = prepare(&pool, two_policies()).await?;
    let data = start_data(&pool, &complete).await?;
    let sales = data.bases.iter().flat_map(|row| &row.opening.sales);
    let lines: BTreeSet<_> = sales.map(|sale| &sale.line).collect();
    assert_eq!(lines.len(), 10);
    assert_eq!(data.owners.keys().collect::<BTreeSet<_>>(), lines);
    Ok(())
}

// Rows 29 to 32 and 36 on data of the database. Debug builds check every balance.
#[sqlx::test(migrations = "../../migrations")]
async fn random_events_run_on_data_of_the_database(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let mut settings = two_policies();
    settings.trials = 4;
    settings.event_variants = events();
    settings.policies[0].plan_capacity = Some(true);
    let complete = prepare(&pool, settings).await?;
    let mut data = start_data(&pool, &complete).await?;
    let mut results = Vec::new();
    for threads in [1, 8] {
        data.settings.threads = Some(threads);
        results.push(run(&data, &NoRunWatch)?);
    }
    assert_eq!(results[0], results[1]);
    let trials = results[0].cases[0].trials();
    assert!(trials.iter().any(|trial| trial != &trials[0]));
    for trial in results[0].cases.iter().flat_map(|case| case.trials()) {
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

fn counts(error: &Error) -> Vec<(DataProblemCode, u64)> {
    assert!(error.is_unsupported_data(), "{error}");
    let problems = error.data_problems().iter();
    problems.map(|p| (p.code, p.count)).collect()
}

async fn refused(pool: &PgPool) -> TestResult<Error> {
    let complete = prepare(pool, two_policies()).await?;
    match start_data(pool, &complete).await {
        Ok(_) => Err("the start data has no fault".into()),
        Err(error) => Ok(error),
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_start_check_finds_lots_and_undated_purchases(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let west = &f.west;
    west.lot_stock("lot-1", f.shell, 2, 9).await?;
    let order = west.purchase_order("open").await?;
    // Only the late one can arrive.
    west.purchase_line(order, 1, f.bolt, 3, 0, -1).await?;
    let undated = west.purchase_line(order, 2, f.bolt, 3, 0, 5).await?;
    without_date(&pool, undated).await?;

    let error = refused(&pool).await?;
    assert_eq!(
        counts(&error),
        [
            (DataProblemCode::ExpiringStock, 1),
            (DataProblemCode::UndatedPurchases, 1),
        ]
    );
    let last = error.data_problems().last().ok_or("no problem")?;
    assert_eq!(
        last.message,
        "1 open purchase has no receipt date and never arrives: test-open-2."
    );
    Ok(())
}

async fn without_date(pool: &PgPool, line: Uuid) -> TestResult {
    sqlx::query(
        "UPDATE purchase_order_line SET promised_at = NULL, requested_at = NULL WHERE id = $1",
    )
    .bind(line)
    .execute(pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn late_purchases_arrive_on_the_start_date_with_a_warning(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let settings = two_policies();
    let (_, warnings) = simulate(&pool, settings.clone()).await?;
    let is_late = |text: &&String| text.contains("receipt date");
    assert_eq!(warnings.iter().find(is_late), None);

    // One line is late. Of the other one, only the first release is late.
    let order = f.west.purchase_order("late").await?;
    f.west.purchase_line(order, 1, f.bolt, 3, 1, -1).await?;
    let released = f.west.purchase_line(order, 2, f.bolt, 6, 0, -40).await?;
    f.west.purchase_release(released, 1, 2, -20).await?;
    f.west.purchase_release(released, 2, 4, 5).await?;
    let (id, warnings) = simulate(&pool, settings.clone()).await?;
    let expected = "2 open purchases are past their receipt date and are expected on the start \
                    date 2026-01-05: test-late-1 (2026-01-04), test-late-2-1 (2025-12-16).";
    assert_eq!(warnings.iter().find(is_late).map(|w| &**w), Some(expected));
    assert_eq!(read_run(&pool, id).await?.record.warnings, Some(warnings));

    // The run gives them to the factory, and the release of day five keeps its date.
    let data = start_data(&pool, &prepare(&pool, settings).await?).await?;
    let purchases = data.bases[0].opening.purchases.iter();
    let bolts = purchases.filter(|row| row.node.item_id == ExtKey(f.bolt.to_string()));
    let mut bolts: Vec<_> = bolts
        .map(|row| (row.promised_date, row.wanted_date, row.quantity))
        .collect();
    bolts.sort();
    assert_eq!(
        bolts,
        [
            (day(0), Some(day(-20)), 2.into()),
            (day(0), Some(day(-1)), 2.into()),
            (day(5), None, 4.into()),
        ]
    );
    Ok(())
}

// The data can change between the check before the answer and the calculation.
#[sqlx::test(migrations = "../../migrations")]
async fn a_lot_after_the_start_gives_the_text_of_the_first_check(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let run = begin(&pool, two_policies()).await?;
    let id = run.run_id();
    f.west.lot_stock("lot-1", f.shell, 2, 9).await?;
    let error = run.complete(|_| {}).await.expect_err("a lot");
    assert!(error.is_run_failed(), "{error}");
    let record = read_run(&pool, id).await?.record;
    assert_eq!(record.status, RunStatus::Failed);
    assert_eq!(record.warnings, None);
    let message = record.error_message.ok_or("no message")?;
    let error = begin(&pool, two_policies()).await.expect_err("a lot");
    assert!(error.is_unsupported_data(), "{error}");
    let expected = "The database has 1 inventory row with an expiration date. A simulation cannot \
                    start with this data.";
    assert_eq!(error.data_problems()[0].message, expected);
    // A backtrace can follow in the next lines.
    assert_eq!(message.lines().next(), Some(expected));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_start_check_finds_setup_times(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    sqlx::raw_sql(
        "INSERT INTO sched_setup_family (id, code, name) VALUES (uuidv7(), 'red', 'Red');
         INSERT INTO sched_setup_matrix (id, resource_id, from_type, to_setup_family_id, setup_s)
             SELECT uuidv7(), r.id, 'any', f.id, 60 FROM sched_resource r, sched_setup_family f",
    )
    .execute(&pool)
    .await?;
    let error = refused(&pool).await?;
    assert_eq!(counts(&error), [(DataProblemCode::SetupMatrix, 4)]);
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
    // The missing revision has only the text that names the known revisions.
    let one_each = [
        (DataProblemCode::BomRevision, 1),
        (DataProblemCode::Cost, 1),
    ];
    assert_eq!(counts(&error), one_each, "{error}");
    let message = &error.data_problems()[0].message;
    let start = "Item test-valve at site test-site needs exactly one active BOM revision that is valid from 2026-01-05 to ";
    assert!(message.starts_with(start), "{message}");
    assert!(
        message.contains("Its revisions are ") && message.contains("valve-B"),
        "{message}"
    );

    sqlx::raw_sql("DELETE FROM bom_revision WHERE number = 'valve-B'")
        .execute(&pool)
        .await?;
    let error = refused(&pool).await?;
    assert_eq!(counts(&error), [(DataProblemCode::Cost, 1)], "{error}");
    let message = &error.data_problems()[0].message;
    assert!(message.contains("test-wire"), "{message}");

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
    assert_eq!(counts(&error), [(DataProblemCode::StockWithoutCost, 1)]);
    assert_eq!(
        error.data_problems()[0].message,
        "1 item in stock or on order has no source and so no estimated cost: test-odd at test-site."
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_start_check_names_work_centers_without_an_open_station(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let expect = |error: Error, count: u64, parts: &[&str]| {
        assert!(error.is_unsupported_data(), "{error}");
        let problems = error.data_problems();
        let found = problems
            .iter()
            .find(|problem| problem.code == DataProblemCode::ClosedWorkCenters);
        let found = found.expect("the problem");
        assert_eq!(found.count, count, "{error}");
        for part in parts {
            assert!(found.message.contains(part), "{part}: {error}");
        }
        problems.len()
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
    let complete = prepare(&pool, two_policies()).await?;
    start_data(&pool, &complete).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn settings_of_the_system_count_only_at_the_preparation(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let complete = prepare(&pool, two_policies()).await?;
    let before = start_data(&pool, &complete).await?;
    sqlx::query(
        "UPDATE system_setting SET plan_capacity = true, combine_days = 30, capacity_buffer_days = 5",
    )
    .execute(&pool)
    .await?;
    let after = start_data(&pool, &complete).await?;
    assert_eq!(after.settings, before.settings);
    for (after, before) in after.bases.iter().zip(&before.bases) {
        assert_eq!(after.snapshot, before.snapshot);
    }
    let later = prepare(&pool, two_policies()).await?;
    let policy = &later.run.policies[0];
    assert_eq!(policy.plan_capacity, Some(true));
    assert_eq!(policy.combine_days, Some(CombineDays::Days(30)));
    assert_eq!(policy.capacity_buffer_days, Some(5));

    // The run cannot start if its dates have another meaning.
    sqlx::query("UPDATE system_setting SET timezone = 'Asia/Tokyo'")
        .execute(&pool)
        .await?;
    let error = start_data(&pool, &complete).await.expect_err("a change");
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
    let complete = prepare(&pool, settings(4, &["base"])).await?;
    let data = start_data(&pool, &complete).await?;
    let demand = DemandRef::SalesOrderLine(ExtKey(line.to_string()));
    let inputs = &data.bases[0];
    assert_eq!(inputs.undated, [demand.clone()].into());
    let sales = &inputs.opening.sales;
    let sale = sales
        .iter()
        .find(|sale| sale.demand == demand)
        .ok_or("no sale")?;
    assert_eq!(sale.need_date, day(0));
    let result = run(&data, &NoRunWatch)?;
    let trial = &result.cases[0].trials()[0];
    assert_eq!((trial.lines_due, trial.lines_on_time), (1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn wrong_settings_name_every_fault(pool: PgPool) -> TestResult {
    let mut settings = two_policies();
    settings.days = 0;
    settings.policies[1].name = "base".into();
    let error = prepare(&pool, settings).await.expect_err("faults");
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
    let complete = prepare(&pool, settings).await?;
    let data = start_data(&pool, &complete).await?;
    let used: Vec<_> = data.cases.iter().map(|start| start.base).collect();
    assert_eq!((used, data.bases.len()), (vec![0, 0, 0, 1], 2));
    let (base, horizons) = (&data.bases[0], &data.cases[0].horizons);
    assert_eq!(horizons.len(), 60);
    // The part with a lead time of 60 working days extends the last horizon most.
    let last = horizons[&(day(0) + chrono::Days::new(59))];
    assert!(last > day(59 + 40 + 60), "{last}");
    assert!(base.snapshot.calc_horizon_date >= last);
    assert!(data.conditions[0].factory.clock.day(last).is_ok());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_calendars_cover_the_last_schedule(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let mut settings = settings(200, &["one plan"]);
    settings.policies[0].replan_days = 200;
    settings.policies[0].display_horizon_days = 500;
    let complete = prepare(&pool, settings).await?;
    let data = start_data(&pool, &complete).await?;
    // Only the first day has a plan, and the last day still has a schedule.
    assert_eq!(data.cases[0].horizons.len(), 1);
    let policy = &data.settings.policies[0];
    assert_eq!(data.settings.schedule_dates(policy).last(), Some(day(199)));
    let clock = &data.conditions[0].factory.clock;
    assert!(clock.day(day(199 + 500)).is_ok());
    Ok(())
}

/// Starts a run that must fail and returns its row with the first line of its message.
async fn failed(pool: &PgPool, run: RunSettings) -> TestResult<(RunRecord, String)> {
    let run = begin(pool, run).await?;
    let id = run.run_id();
    let end = run.complete(|_| {}).await;
    assert!(end.is_err_and(|error| error.is_run_failed()));
    let record = read_run(pool, id).await?.record;
    assert_eq!(record.status, RunStatus::Failed);
    let message = record.error_message.as_deref().unwrap_or_default();
    let first = message.lines().next().unwrap_or_default().to_owned();
    Ok((record, first))
}

/// Sets the dates of a source. The planning time zone of the test is UTC.
async fn limit(
    pool: &PgPool,
    source: Uuid,
    first: Option<i32>,
    last: Option<i32>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE item_source SET effective_at = $2::date::timestamptz,
                expiration_at = $3::date::timestamptz WHERE id = $1",
    )
    .bind(source)
    .bind(first.map(day))
    .bind(last.map(day))
    .execute(pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_source_that_ends_before_the_last_plan_prevents_the_run(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    // Nobody needs this item, but MRP plans it.
    let odd = f.west.item("odd").await?;
    let source = f.west.buy(odd, 1).await?;
    sqlx::query("UPDATE item SET unit_cost = 1 WHERE id = $1")
        .bind(odd)
        .execute(&pool)
        .await?;
    limit(&pool, source, None, Some(5)).await?;
    let (record, message) = failed(&pool, settings(8, &["base"])).await?;
    assert_eq!(
        message,
        "1 item has no valid source for a plan of the run: \
         test-odd at test-site (plan of 2026-01-11, last source ends on 2026-01-10)."
    );
    assert_eq!((record.trials_done, record.replans_done), (0, 0));
    assert_eq!(record.warnings, None);

    // The plan of the last day of the source still works. The run then has only a warning.
    let last_plan = async |days: u32| {
        let complete = prepare(&pool, settings(days, &["base"])).await?;
        start_data(&pool, &complete).await
    };
    let data = last_plan(6).await?;
    assert_eq!(data.warnings.len(), 2, "{:?}", data.warnings);
    let error = last_plan(7).await.expect_err("one more day");
    assert_eq!(counts(&error), [(DataProblemCode::MissingSource, 1)]);

    // Another policy has its last plan before the end of the source.
    let mut weekly = settings(8, &["base"]);
    weekly.policies[0].replan_days = 5;
    start_data(&pool, &prepare(&pool, weekly).await?).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_gap_between_two_sources_prevents_the_run(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    // Without the slow part, the plans look only a few days further than they show.
    sqlx::raw_sql(
        "UPDATE item_planning_policy SET planning_method = 'none'
             WHERE item_id IN (SELECT id FROM item WHERE number IN ('test-slow', 'test-valve'))",
    )
    .execute(&pool)
    .await?;
    let odd = f.west.item("odd").await?;
    let early = f.west.buy(odd, 1).await?;
    let late = f.west.buy(odd, 1).await?;
    let never = f.west.item("never").await?;
    let kit = f.west.item("wrong-kit").await?;
    f.west.buy(kit, 1).await?;
    sqlx::query("UPDATE item_planning_policy SET phantom = true WHERE item_id = $1")
        .bind(kit)
        .execute(&pool)
        .await?;
    sqlx::raw_sql("UPDATE item SET unit_cost = 1 WHERE unit_cost IS NULL")
        .execute(&pool)
        .await?;
    limit(&pool, early, None, Some(1)).await?;
    limit(&pool, late, Some(25), None).await?;
    // The first and the last plan have a source, but not all plans between them.
    let mut run = settings(30, &["base"]);
    run.policies[0].display_horizon_days = 2;
    let complete = prepare(&pool, run.clone()).await?;
    let error = start_data(&pool, &complete).await.expect_err("no source");
    assert_eq!(counts(&error), [(DataProblemCode::MissingSource, 3)]);
    assert_eq!(
        error.data_problems()[0].message,
        "3 items have no valid source for a plan of the run: \
         test-never at test-site (plan of 2026-01-05, no source), \
         test-odd at test-site (plan of 2026-01-07, source ends on 2026-01-06, \
         next source starts on 2026-01-30), \
         test-wrong-kit at test-site (plan of 2026-01-05, no make source)."
    );
    sqlx::query("DELETE FROM item_planning_policy WHERE item_id IN ($1, $2)")
        .bind(never)
        .bind(kit)
        .execute(&pool)
        .await?;
    // A plan that sees the next source in time covers the gap.
    limit(&pool, late, Some(3), None).await?;
    let (id, warnings) = simulate(&pool, run).await?;
    let [warning] = &warnings[..] else {
        return Err(format!("one warning, got {warnings:?}").into());
    };
    assert!(warning.starts_with("The warm-up has "), "{warning}");
    assert_eq!(read_run(&pool, id).await?.record.replans_done, 30);
    Ok(())
}

/// Checks that a planner can read the message.
fn assert_readable(message: &str) {
    assert!(!message.contains("ExtKey"), "{message}");
    let words = message.split(|c: char| !c.is_ascii_hexdigit() && c != '-');
    let ids: Vec<_> = words.filter(|word| Uuid::try_parse(word).is_ok()).collect();
    assert!(ids.is_empty(), "{message}");
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_error_of_the_extraction_names_the_calendar(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    sqlx::query(
        "INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
         SELECT $1, date '2026-01-06' + n, false FROM generate_series(1, 9000) n
         ON CONFLICT DO NOTHING",
    )
    .bind(f.east.site.calendar)
    .execute(&pool)
    .await?;
    let code: String = sqlx::query_scalar("SELECT code FROM calendar WHERE id = $1")
        .bind(f.east.site.calendar)
        .fetch_one(&pool)
        .await?;
    let (_, message) = failed(&pool, settings(3, &["base"])).await?;
    assert_readable(&message);
    assert!(message.starts_with("the data setup could not be read for MRP: "));
    assert!(
        message.ends_with(&format!(" for calendar {code}")),
        "{message}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_cost_fault_names_the_source_without_an_id(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let bom: String = sqlx::query_scalar(
        "UPDATE bom_operation o SET status_id = s.id
         FROM bom_operation_status s, item_source i JOIN bom b ON b.id = i.bom_id
         WHERE s.code = 'inactive' AND i.item_id = $1 AND i.bom_revision_id = o.bom_revision_id
         RETURNING b.number",
    )
    .bind(f.motor)
    .fetch_one(&pool)
    .await?;
    let (_, message) = failed(&pool, settings(3, &["base"])).await?;
    assert_eq!(
        message,
        format!(
            "Source test-motor at test-east (make with BOM {bom}) of item test-motor \
             at site test-east has no active operation."
        )
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_error_of_a_plan_names_the_item(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let sale = f.west.sales_order("huge").await?;
    f.west
        .sales_line(sale, 1, f.bolt, 100_000_000, 0, 9)
        .await?;
    let (_, message) = failed(&pool, settings(3, &["base"])).await?;
    assert_eq!(
        message,
        "policy \"base\", trial 1, plan of 2026-01-05: MRP failed: \
         the daily limit of 100000 lots per item and site would be exceeded for item test-bolt"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_that_fits_no_shift_names_the_order_and_the_hours(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let sale = f.west.sales_order("long").await?;
    f.west.sales_line(sale, 1, f.cap, 2, 0, 9).await?;
    sqlx::query("UPDATE bom_operation SET run_rate = 0.0002 WHERE number LIKE 'test-cap%'")
        .execute(&pool)
        .await?;
    // All shifts together are too short.
    let (_, message) = failed(&pool, settings(3, &["base"])).await?;
    assert_readable(&message);
    assert_eq!(
        message,
        "policy \"base\", trial 1, plan of 2026-01-05: the plan does not fit the factory: \
         operation test-cap-test-site-A-10 of the planned order for 2 of item test-cap at site \
         test-site, planned for 2028-05-31, needs 10000.5 hours, but station \
         test-site/test-site-center has 4324 hours of shifts from 2026-01-05 until the \
         calendars end on 2027-01-19"
    );

    // A run that must not pause is longer than the 16 hours of each day.
    sqlx::query("UPDATE bom_operation SET run_rate = 0.1 WHERE number LIKE 'test-cap%'")
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO sched_bom_operation_policy (bom_operation_id, run_interruptible)
         SELECT id, false FROM bom_operation WHERE number LIKE 'test-cap%'",
    )
    .execute(&pool)
    .await?;
    let (_, message) = failed(&pool, settings(3, &["base"])).await?;
    assert_readable(&message);
    assert_eq!(
        message,
        "policy \"base\", trial 1, plan of 2026-01-05: the plan does not fit the factory: \
         operation test-cap-test-site-A-10 of the planned order for 2 of item test-cap at site \
         test-site, planned for 2026-01-13, needs 1800 seconds of setup \
         and 72000 seconds of run, but no shift of its stations is long enough from now on"
    );
    Ok(())
}

// The check of the start data finds each missing source, so remove one after it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_missing_route_names_the_item_the_site_and_the_source(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let settings = settings(3, &["base"]);
    let mut data = start_data(&pool, &prepare(&pool, settings).await?).await?;
    let bolt = ExtKey(f.bolt.to_string());
    let inputs = std::sync::Arc::make_mut(&mut data.bases[0]);
    for source in &mut inputs.snapshot.sources {
        if source.item_id == bolt {
            source.expiration_date = Some(day(0));
        }
    }
    let new = NewRun {
        settings: json!({"policies": [{"name": "base"}]}),
        trials_total: 1,
        replans_total: 3,
    };
    let run = admit(&pool, &new).await?;
    let id = run.run_id();
    let start = async { Ok::<_, String>((data, Vec::new())) };
    let end = execute(
        run,
        |_| start,
        |data, progress| sim_core::runner::run(&data, progress).map_err(|error| error.to_string()),
    );
    assert!(end.await.is_err_and(|error| error.is_run_failed()));
    let message = read_run(&pool, id).await?.record.error_message;
    let message = message.ok_or("no message")?;
    assert_readable(&message);
    let vendor: String = sqlx::query_scalar(
        "SELECT v.number FROM vendor v JOIN item_source s ON s.vendor_id = v.id WHERE s.item_id = $1",
    )
    .bind(f.bolt)
    .fetch_one(&pool)
    .await?;
    let expected = format!(
        "policy \"base\", trial 1, plan of 2026-01-06: MRP failed: missing effective route for \
         item test-bolt at site test-site on 2026-01-06 with sources \
         [test-bolt at test-site (buy from {vendor})]"
    );
    assert_eq!(message.lines().next(), Some(&*expected));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn midnight_skipped_date(pool: PgPool) -> TestResult {
    Factory::new(&pool, "Pacific/Apia").await?;
    let mut run = settings(3, &["base"]);
    run.start_date = "2011-12-29".parse()?;
    let (id, _) = simulate(&pool, run).await?;
    // The clock jumps from Thursday to Saturday. Friday has zero elapsed hours.
    let seconds: Vec<i32> =
        sqlx::query_scalar("SELECT seconds FROM sim_item_daily WHERE sim_run_id=$1 LIMIT 1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(seconds, [86400, 0, 86400]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn midnight_toronto(pool: PgPool) -> TestResult {
    Factory::new(&pool, "America/Toronto").await?;
    let mut run = settings(1, &["base"]);
    run.start_date = "1919-03-31".parse()?;
    let (id, _) = simulate(&pool, run).await?;
    let seconds: i32 = sqlx::query_scalar("SELECT seconds FROM sim_daily WHERE sim_run_id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(seconds, 23 * 3600 + 1800);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn midnight_skipped_first_date(pool: PgPool) -> TestResult {
    Factory::new(&pool, "Pacific/Apia").await?;
    let mut run = settings(2, &["base"]);
    run.start_date = "2011-12-30".parse()?;
    let (id, _) = simulate(&pool, run).await?;
    let seconds: Vec<i32> =
        sqlx::query_scalar("SELECT seconds FROM sim_item_daily WHERE sim_run_id=$1 LIMIT 1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(seconds, [0, 86400]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn sales_date_at_start_sets_lateness_for_every_policy(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let order = f.west.sales_order("pump").await?;
    f.west.sales_line(order, 1, f.pump, 1, 0, 0).await?;
    sqlx::query("UPDATE sales_order_line SET promised_at='2026-01-19T00:00Z'")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE system_setting SET sales_date='requested'")
        .execute(&pool)
        .await?;
    let started = begin(&pool, settings(20, &["one", "two"])).await?;
    let id = started.run_id();
    sqlx::query("UPDATE system_setting SET sales_date='promised'")
        .execute(&pool)
        .await?;
    started.complete(|_| {}).await?;
    let rows: Vec<(chrono::NaiveDate, bool)> =
        sqlx::query_as("SELECT need_date,days_late[1]>0 FROM sim_line_result WHERE sim_run_id=$1")
            .bind(id)
            .fetch_all(&pool)
            .await?;
    assert_eq!(rows, [(day(0), true); 2]);
    assert_eq!(
        wamn_sim::read_record(&pool, id).await?.settings["sales_date"],
        "requested"
    );
    Ok(())
}
