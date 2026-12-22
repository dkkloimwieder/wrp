mod common;
#[path = "../../wamn-sched/tests/common/mod.rs"]
mod fixture;

use std::collections::BTreeSet;

use fixture::{Fixture, SchedFixture, at, snapshot_at};
use sched_core::LoadTarget;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const CATALOG: &str = "
    system_setting subsidiary location demand_pool unit_of_measure_type unit_of_measure
    operation_requirement item work_center shift_calendar shift_calendar_window
    shift_calendar_exception work_center_shift_calendar vendor customer bom bom_item
    bom_site bom_revision bom_operation bom_operation_line calendar calendar_exception
    location_calendar vendor_calendar item_planning_policy item_source employee";
const OPERATIONS: &str = "
    purchase_order purchase_order_line purchase_order_line_release sales_order
    sales_order_line sales_order_line_release transfer_order transfer_order_line
    receipt receipt_line work_order work_order_operation work_order_operation_line
    lot inventory allocation allocation_line demand_forecast production_execution
    production_execution_operation";
const MRP: &str = "
    mrp_planning_control mrp_run mrp_firm_planned_order mrp_firm_planned_order_line";
const SCHEDULING: &str = "
    equipment sched_site_policy sched_resource sched_resource_group sched_resource_group_member
    sched_capability sched_resource_capability sched_setup_family sched_setup_matrix
    sched_bom_operation_policy sched_bom_operation_resource_req sched_bom_operation_req_capability
    sched_work_order_operation_policy sched_work_order_operation_resource_req
    sched_work_order_operation_req_capability sched_run sched_planning_control";
const MRP_RESULTS: &str = "
    mrp_planned_order mrp_supply mrp_requirement mrp_pegging mrp_action_message";
const SCHEDULING_RESULTS: &str = "
    sched_order sched_operation_schedule sched_resource_booking sched_capacity_load
    sched_capacity_load_capability sched_exception_message";

async fn get(pool: &PgPool, path: &str) -> Result<Value> {
    let response = common::request(pool, "GET", path, "application/json", b"").await?;
    assert_eq!(response.status, 200, "{path} {}", response.body);
    assert_eq!(response.content_type, "application/json");
    Ok(serde_json::from_str(&response.body)?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn all_tables_and_values(pool: PgPool) -> Result {
    let expected: Vec<String> = sqlx::query_scalar(
        "SELECT tablename::text FROM pg_tables
         WHERE schemaname=current_schema AND tablename <> '_sqlx_migrations'
         ORDER BY tablename COLLATE \"C\"",
    )
    .fetch_all(&pool)
    .await?;
    let mut names = Vec::new();
    for (path, tables, results, empty) in [
        ("catalog", CATALOG, "", "item"),
        ("operations", OPERATIONS, "", "work_order"),
        ("mrp", MRP, MRP_RESULTS, "mrp_supply"),
        ("scheduling", SCHEDULING, SCHEDULING_RESULTS, "sched_order"),
    ] {
        let data = get(&pool, &format!("/api/{path}")).await?;
        assert_eq!(data[empty], json!([]));
        let object = data.as_object().ok_or("Expected object")?;
        let mut tables: BTreeSet<_> = tables
            .split_whitespace()
            .chain(results.split_whitespace())
            .collect();
        if path == "catalog" {
            tables.extend(
                expected
                    .iter()
                    .map(String::as_str)
                    .filter(|name| name.ends_with("_status") || name.ends_with("_type")),
            );
        }
        assert_eq!(
            object.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            tables,
            "{path}"
        );
        for (name, rows) in object {
            assert!(rows.is_array(), "{name}");
            names.push(name.clone());
        }
    }
    names.sort();
    assert_eq!(names, expected);

    let f = Fixture::new(pool.clone()).await?;
    f.item("sample").await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(),'a','A');
    INSERT INTO shift_calendar_window (id,shift_calendar_id,weekday,start_time,duration_s)
    SELECT uuidv7(),id,3,'08:09:10',60 FROM shift_calendar;
    INSERT INTO shift_calendar_window (id,shift_calendar_id,weekday,start_time,duration_s)
    SELECT uuidv7(),id,4,'08:09:10.123456',60 FROM shift_calendar;
    INSERT INTO shift_calendar_exception (id,shift_calendar_id,start_at,end_at,available)
    SELECT uuidv7(),id,'2026-03-04 10:20:30.12345+02','infinity',false FROM shift_calendar;
    INSERT INTO calendar_exception SELECT id,d,false,NULL FROM calendar
    CROSS JOIN (VALUES (date '2026-03-04'),(date '-infinity'),(date '300000-01-01')) v(d);
    UPDATE unit_of_measure SET conversion_rate=12.34000 WHERE NOT base",
    )
    .execute(&pool)
    .await?;
    let options = pool
        .connect_options()
        .as_ref()
        .clone()
        .options([("DateStyle", "SQL,DMY"), ("TimeZone", "America/New_York")]);
    let custom = PgPool::connect_with(options).await?;
    let data = get(&custom, "/api/catalog").await?;
    custom.close().await;
    assert_eq!(data["item"][0]["has_stock_uom"], true);
    let window = &data["shift_calendar_window"][0];
    assert_eq!(window["weekday"], 3);
    assert_eq!(window["start_time"], "08:09:10");
    assert_eq!(window.get("end_time"), Some(&Value::Null));
    assert_eq!(
        data["shift_calendar_window"][1]["start_time"],
        "08:09:10.123456"
    );
    let exception = &data["shift_calendar_exception"][0];
    assert_eq!(exception["start_at"], "2026-03-04T08:20:30.123450Z");
    assert_eq!(exception["end_at"], "infinity");
    assert_eq!(data["calendar_exception"][0]["exception_date"], "-infinity");
    assert_eq!(
        data["calendar_exception"][1]["exception_date"],
        "2026-03-04"
    );
    assert_eq!(
        data["calendar_exception"][2]["exception_date"],
        "300000-01-01"
    );
    assert!(
        data["unit_of_measure"]
            .as_array()
            .ok_or("Expected array")?
            .iter()
            .any(|r| r["conversion_rate"] == "12.34")
    );
    Ok(())
}

fn id(row: &Value, column: &str) -> Result<Uuid> {
    Ok(row[column].as_str().ok_or("Expected a UUID")?.parse()?)
}

fn ids(rows: &[Value]) -> Result<Vec<Uuid>> {
    rows.iter().map(|row| id(row, "id")).collect()
}

async fn check_results(
    pool: &PgPool,
    data: &Value,
    prefix: &str,
    tables: &str,
    run: Uuid,
) -> Result {
    let run_column = format!("{prefix}_run_id");
    for table in tables.split_whitespace() {
        let rows = data[table].as_array().ok_or("Expected array")?;
        assert!(!rows.is_empty(), "{table} is empty for {run}");
        if table == "sched_capacity_load_capability" {
            let expected: Vec<(Uuid, Uuid)> = sqlx::query_as(
                "SELECT c.capacity_load_id, c.capability_id
                 FROM sched_capacity_load_capability c
                 JOIN sched_capacity_load l ON l.id = c.capacity_load_id
                 WHERE l.sched_run_id = $1 ORDER BY c.capacity_load_id, c.capability_id",
            )
            .bind(run)
            .fetch_all(pool)
            .await?;
            let actual = rows
                .iter()
                .map(|row| Ok((id(row, "capacity_load_id")?, id(row, "capability_id")?)))
                .collect::<Result<Vec<_>>>()?;
            assert_eq!(actual, expected, "{table} for {run}");
        } else {
            let sql = format!("SELECT id FROM {table} WHERE {run_column} = $1 ORDER BY id");
            let expected: Vec<Uuid> = sqlx::query_scalar(AssertSqlSafe(sql))
                .bind(run)
                .fetch_all(pool)
                .await?;
            assert_eq!(ids(rows)?, expected, "{table} for {run}");
            for row in rows {
                assert_eq!(id(row, &run_column)?, run, "{table}");
            }
        }
    }
    Ok(())
}

async fn schedule_with_capabilities(
    pool: &PgPool,
    options: &wamn_sched::RunOptions,
) -> Result<Uuid> {
    let mut handle = wamn_sched::test_util::admit(pool, options).await?;
    let extracted = wamn_sched::extract(pool, &options.extract).await?;
    let snapshot = &extracted.snapshot;
    let mut result = sched_core::schedule(snapshot)?;
    // The scheduler cannot filter by capability yet. Add both keys before saving.
    for load in &mut result.load_buckets {
        load.target = LoadTarget::Group {
            group_id: snapshot.resource_groups[0].id.clone(),
            required_capabilities: snapshot.capabilities.iter().map(|c| c.id.clone()).collect(),
        };
    }
    wamn_sched::test_util::complete(pool, &mut handle, &extracted, &result).await?;
    Ok(handle.run_id())
}

#[sqlx::test(migrations = "../../migrations")]
async fn selected_runs(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let part = f.item("urgent").await?;
    f.buy(part, 5).await?;
    f.sales_line(f.sales_order("urgent").await?, 1, part, 1, 0, 1)
        .await?;
    let first = s.advisory_run().await?;
    let group = s.group("crew", Some(f.site.work_center)).await?;
    let calendar = s.calendar("late").await?;
    s.exception(calendar, at(3), at(4), true).await?;
    let resource = s.resource("machine", calendar, "other", None).await?;
    s.member(group, resource).await?;
    sqlx::raw_sql(
        "INSERT INTO sched_capability VALUES (uuidv7(),'cut','Cut'), (uuidv7(),'fold','Fold');
         INSERT INTO sched_bom_operation_policy (bom_operation_id,fixed_run_s)
         SELECT id,60 FROM bom_operation",
    )
    .execute(&pool)
    .await?;
    let mut options = wamn_sched::RunOptions {
        run_type: wamn_sched::RunType::Authoritative,
        extract: s.options(),
    };
    options.extract.mrp_run_id = Some(first);
    let old_schedule = schedule_with_capabilities(&pool, &options).await?;
    let current_schedule = schedule_with_capabilities(&pool, &options).await?;
    options.run_type = wamn_sched::RunType::Simulation;
    let simulated_schedule = schedule_with_capabilities(&pool, &options).await?;
    let mut mrp = wamn_mrp::RunOptions {
        run_type: wamn_mrp::RunType::Authoritative,
        extract: wamn_mrp::ExtractOptions::new(snapshot_at()),
        snapshot_uri: None,
    };
    let second = wamn_mrp::run(&pool, &mrp).await?.run_id;
    mrp.run_type = wamn_mrp::RunType::Simulation;
    let simulated = wamn_mrp::run(&pool, &mrp).await?.run_id;
    for (path, prefix, tables, old, current, simulation) in [
        ("mrp", "mrp", MRP_RESULTS, first, second, simulated),
        (
            "scheduling",
            "sched",
            SCHEDULING_RESULTS,
            old_schedule,
            current_schedule,
            simulated_schedule,
        ),
    ] {
        let mut expected = [old, current, simulation];
        expected.sort();
        for (query, run) in [
            (String::new(), current),
            (format!("?run={old}"), old),
            (format!("?run={simulation}"), simulation),
        ] {
            let data = get(&pool, &format!("/api/{path}{query}")).await?;
            let headers = data[format!("{prefix}_run")]
                .as_array()
                .ok_or("Expected array")?;
            assert_eq!(ids(headers)?, expected, "{path}");
            if prefix == "mrp" {
                assert_eq!(
                    data["mrp_firm_planned_order"]
                        .as_array()
                        .ok_or("Expected array")?
                        .len(),
                    1
                );
            }
            check_results(&pool, &data, prefix, tables, run).await?;
        }
        let unknown = format!("/api/{path}?run={}", Uuid::nil());
        check_error(&pool, "GET", &unknown, 404).await?;

        // Keep the results so an unfiltered read would return rows.
        let sql = format!("UPDATE {prefix}_planning_control SET authoritative_run_id = NULL");
        sqlx::query(AssertSqlSafe(sql)).execute(&pool).await?;
        let data = get(&pool, &format!("/api/{path}")).await?;
        for table in tables.split_whitespace() {
            assert_eq!(data[table], json!([]), "{table}");
        }
    }
    Ok(())
}

async fn check_error(pool: &PgPool, method: &str, path: &str, status: u16) -> Result {
    let response = common::request(pool, method, path, "application/json", b"").await?;
    assert_eq!(response.status, status, "{path}");
    assert_eq!(response.content_type, "application/json");
    let data: Value = serde_json::from_str(&response.body)?;
    assert_eq!(data.as_object().ok_or("Expected object")?.len(), 2);
    assert!(data["code"].is_string() && data["message"].is_string());
    if status == 500 {
        assert_eq!(data["message"], "The request failed inside the service.");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn json_errors(pool: PgPool) -> Result {
    for path in [
        "/api/mrp?run=bad",
        "/api/scheduling?x=1",
        "/api/catalog?run=bad",
        "/api/operations?x=2",
    ] {
        check_error(&pool, "GET", path, 400).await?;
    }
    check_error(&pool, "GET", "/api/missing", 404).await?;
    check_error(&pool, "POST", "/api/catalog", 405).await?;
    pool.close().await;
    check_error(&pool, "GET", "/api/catalog", 500).await
}
