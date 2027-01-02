mod common;
#[path = "../../wamn-sched/tests/common/mod.rs"]
mod fixture;
#[path = "read/summary.rs"]
mod summary;
#[path = "read/summary_transfers.rs"]
mod summary_transfers;

use std::collections::BTreeSet;

use fixture::mrp::planning::Policy;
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
    location_calendar vendor_calendar item_planning_policy item_source item_standard_cost employee
    vendor_performance";
const OPERATIONS: &str = "
    purchase_order purchase_order_line purchase_order_line_release sales_order
    sales_order_line sales_order_line_release transfer_order transfer_order_line
    receipt receipt_line work_order work_order_operation work_order_operation_line
    lot inventory allocation allocation_line demand_forecast production_execution
    production_execution_operation";
const MRP: &str = "
    mrp_planning_control mrp_run mrp_firm_planned_order mrp_firm_planned_order_line mrp_firm_planned_order_load mrp_firm_operation";
const SCHEDULING: &str = "
    equipment sched_site_policy sched_resource sched_resource_group sched_resource_group_member
    sched_capability sched_resource_capability sched_setup_family sched_setup_matrix
    sched_bom_operation_policy sched_bom_operation_resource_req sched_bom_operation_req_capability
    sched_work_order_operation_policy sched_work_order_operation_resource_req
    sched_work_order_operation_req_capability sched_run sched_planning_control";
const MRP_RESULTS: &str = "
    mrp_planned_order mrp_supply mrp_requirement mrp_pegging mrp_action_message mrp_planned_order_load mrp_capacity_load mrp_run_operation mrp_run_component";
const SCHEDULING_RESULTS: &str = "
    sched_order sched_operation_schedule sched_transfer sched_resource_booking sched_capacity_load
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
           -- tests/simulation.rs and tests/explain.rs cover these tables. No whole read returns them.
           AND tablename NOT IN ('sched_start_reason', 'sched_gap', 'sched_center_day',
                                 'sched_sale', 'sched_holder', 'sched_holder_sale',
                                 'sim_run', 'sim_result', 'sim_item_cost',
                                 'sim_daily', 'sim_site_daily', 'sim_line_result',
                                 'sim_item_stock', 'sim_item_daily', 'sim_center_daily',
                                 'sim_vendor_result', 'sim_case', 'sim_data_set',
                                 'sim_late_reason', 'sim_late_line',
                                 'sim_item_check', 'sim_center_week',
                                 'sim_item_fact', 'sim_center_fact', 'sim_item_demand',
                                 'sim_case_recording', 'sim_shared_stop',
                                 'sim_sales_release', 'sim_sales_release_owner',
                                 'sim_center_detail', 'sim_line_reason', 'sim_plan_change','sim_item_supply_day','sim_item_order_day', 'sim_order_period', 'sim_purchase_day', 'sim_site_cost_day')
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
        if matches!(table, "mrp_run_operation" | "mrp_run_component") {
            let count: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT count(*) FROM {table} WHERE mrp_run_id=$1"
            )))
            .bind(run)
            .fetch_one(pool)
            .await?;
            assert_eq!(i64::try_from(rows.len())?, count);
            for row in rows {
                assert_eq!(id(row, "mrp_run_id")?, run);
            }
            continue;
        }
        if matches!(table, "mrp_planned_order_load" | "mrp_capacity_load") {
            assert!(
                rows.is_empty(),
                "{table} has load with capacity off for {run}"
            );
            continue;
        }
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
    let mut east = f.clone();
    east.site = f.site("east", f.site.subsidiary, 127).await?;
    let moved = f.item("moved").await?;
    f.buy(moved, 1).await?;
    east.policy(moved, Policy::default()).await?;
    east.transfer(moved, f.site.id, 1).await?;
    east.sales_line(east.sales_order("moved").await?, 1, moved, 1, 0, 4)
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
                assert_eq!(data["mrp_firm_planned_order_load"], json!([]));
                assert_eq!(
                    data["mrp_firm_planned_order"]
                        .as_array()
                        .ok_or("Expected array")?
                        .len(),
                    2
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

const ORDERS: &str = "/api/mrp/table/mrp_planned_order";
const RUNS: &str = "/api/mrp/table/mrp_run";

async fn publish(pool: &PgPool) -> Result<Uuid> {
    Ok(wamn_mrp::run(
        pool,
        &wamn_mrp::RunOptions {
            run_type: wamn_mrp::RunType::Authoritative,
            extract: wamn_mrp::ExtractOptions::new(snapshot_at()),
            snapshot_uri: None,
        },
    )
    .await?
    .run_id)
}

async fn purchases(pool: &PgPool) -> Result<(Fixture, Uuid, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let sale = f.sales_order("sale").await?;
    let z = f.item("Z").await?;
    let a = f.item("a").await?;
    f.buy(z, 1).await?;
    f.buy(a, 1).await?;
    f.sales_line(sale, 1, z, 2, 0, 2).await?;
    f.sales_line(sale, 2, z, 10, 0, 3).await?;
    f.sales_line(sale, 3, a, 3, 0, 4).await?;
    publish(pool).await?;
    Ok((f, z, a))
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_table_matches_the_whole_read(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let run = s.advisory_run().await?;
    let group = s.group("crew", Some(f.site.work_center)).await?;
    let calendar = s.calendar("late").await?;
    s.exception(calendar, at(3), at(4), true).await?;
    s.member(group, s.resource("machine", calendar, "other", None).await?)
        .await?;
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
    options.extract.mrp_run_id = Some(run);
    schedule_with_capabilities(&pool, &options).await?;
    schedule_with_capabilities(&pool, &options).await?;
    for path in ["mrp", "scheduling"] {
        let whole = get(&pool, &format!("/api/{path}")).await?;
        for (table, rows) in whole.as_object().ok_or("Expected tables")? {
            let count = rows.as_array().ok_or("Expected rows")?.len();
            for query in ["", "?limit=1000"] {
                let page = get(&pool, &format!("/api/{path}/table/{table}{query}")).await?;
                let mut expected = json!({"rows":rows,"total":count});
                if table == "mrp_planned_order" {
                    let claims = whole["mrp_firm_planned_order"]
                        .as_array()
                        .ok_or("Expected firm orders")?;
                    for order in expected["rows"].as_array_mut().ok_or("Expected orders")? {
                        let claim = claims
                            .iter()
                            .find(|c| c["origin_planned_order_id"] == order["id"]);
                        let labels = json!({
                            "firm_status": if claim.is_some() { "firmed" } else { "not_firmed" },
                            "firm_planned_order.id": claim.map(|c| &c["id"]),
                            "converted_purchase_order.id":null, "converted_purchase_order.number":null,
                            "converted_work_order.id":null, "converted_work_order.number":null,
                            "converted_transfer_order.id":null, "converted_transfer_order.number":null
                        });
                        for (key, value) in labels.as_object().ok_or("Expected fields")? {
                            assert!(order.get(key).is_none());
                            order[key] = value.clone();
                        }
                    }
                }
                assert_eq!(page, expected, "{table}");
            }
        }
    }
    for path in [
        "/api/mrp/table/unknown",
        "/api/mrp/table/sched_order",
        "/api/scheduling/table/mrp_run",
        "/api/scheduling/table/item",
    ] {
        check_error(&pool, "GET", path, 404).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn filters_compare_values_in_the_column_type(pool: PgPool) -> Result {
    let (_, z, a) = purchases(&pool).await?;
    let selected = get(&pool, &format!("{ORDERS}?item_id={a}")).await?;
    assert_eq!(selected["total"], 1);
    assert_eq!(id(&selected["rows"][0], "item_id")?, a);
    assert_eq!(selected["rows"][0]["quantity"], "3");
    for (query, total) in [
        (format!("item_id={z}&quantity=10.00"), 1),
        ("quantity=2,3&past_due=false&vendor_id=null".into(), 0),
        ("quantity=2,3&past_due=false&bom_id=null".into(), 2),
        ("available_date=2026-01-07".into(), 1),
        (
            "available_date_from=2026-01-07&available_date_to=2026-01-08".into(),
            2,
        ),
        (
            "quantity_from=3.0&quantity_to=10&split_index_from=1".into(),
            2,
        ),
    ] {
        assert_eq!(
            get(&pool, &format!("{ORDERS}?{query}")).await?["total"],
            total,
            "{query}"
        );
    }
    let published = id(&get(&pool, RUNS).await?["rows"][0], "id")?;
    let simulation = wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            run_type: wamn_mrp::RunType::Simulation,
            extract: wamn_mrp::ExtractOptions::new(at(1)),
            snapshot_uri: None,
        },
    )
    .await?
    .run_id;
    assert_eq!(get(&pool, RUNS).await?["total"], 2);
    for (query, expected) in [
        ("simulation=true", simulation),
        ("snapshot_at=2026-01-04T19:00:00-05:00", published),
    ] {
        let page = get(&pool, &format!("{RUNS}?{query}")).await?;
        assert_eq!(page["total"], 1, "{query}");
        assert_eq!(
            ids(page["rows"].as_array().ok_or("Expected runs")?)?,
            [expected],
            "{query}"
        );
    }
    sqlx::query("INSERT INTO sched_capability VALUES (uuidv7(),'a',$1),(uuidv7(),'b','other')")
        .bind("x' OR true --")
        .execute(&pool)
        .await?;
    let page = get(
        &pool,
        "/api/scheduling/table/sched_capability?name=x%27+OR+true+--",
    )
    .await?;
    assert_eq!(page["total"], 1);
    assert_eq!(page["rows"][0]["code"], "a");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_table_uses_the_selected_or_published_run(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    let first = SchedFixture { base: &f }.advisory_run().await?;
    let second = publish(&pool).await?;
    for (query, run) in [(String::new(), second), (format!("?run={first}"), first)] {
        let page = get(&pool, &format!("{ORDERS}{query}")).await?;
        let rows = page["rows"].as_array().ok_or("Expected orders")?;
        assert!(!rows.is_empty());
        for row in rows {
            assert_eq!(id(row, "mrp_run_id")?, run);
        }
    }
    check_error(&pool, "GET", &format!("{ORDERS}?run={}", Uuid::nil()), 404).await?;
    sqlx::query("UPDATE mrp_planning_control SET authoritative_run_id=NULL")
        .execute(&pool)
        .await?;
    assert_eq!(get(&pool, ORDERS).await?, json!({"rows":[],"total":0}));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn equal_sort_values_have_stable_pages_and_nulls_come_last(pool: PgPool) -> Result {
    sqlx::query("INSERT INTO mrp_run
        (id,admission_seq,base_firming_seq,status,engine_version,snapshot_at,calc_horizon_date,snapshot_uri)
        SELECT uuidv7(),n,0,'failed','test',now(),current_date,uri
        FROM (VALUES(1,'a'),(2,NULL),(3,'Z'),(4,'a')) v(n,uri)")
        .execute(&pool).await?;
    let whole = get(&pool, "/api/mrp").await?;
    let rows = whole["mrp_run"].as_array().ok_or("Expected runs")?;
    for (sort, expected) in [
        ("snapshot_uri", ["Z", "a", "a"]),
        ("-snapshot_uri", ["a", "a", "Z"]),
    ] {
        let mut seen = Vec::new();
        for offset in 0..4 {
            let page = get(
                &pool,
                &format!("{RUNS}?sort={sort}&limit=1&offset={offset}"),
            )
            .await?;
            assert_eq!(page["total"], 4);
            assert_eq!(page["rows"].as_array().ok_or("Expected rows")?.len(), 1);
            seen.push(page["rows"][0].clone());
        }
        for (row, value) in seen.iter().zip(expected) {
            assert_eq!(row["snapshot_uri"], value);
        }
        assert_eq!(seen[3]["snapshot_uri"], Value::Null);
        let mut sorted = ids(&seen)?;
        sorted.sort();
        assert_eq!(sorted, ids(rows)?);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn page_limits_and_offsets_keep_the_full_total(pool: PgPool) -> Result {
    sqlx::query(
        "INSERT INTO sched_capability SELECT uuidv7(),n::text,'Test' FROM generate_series(1,1001) n",
    )
    .execute(&pool)
    .await?;
    let path = "/api/scheduling/table/sched_capability";
    for (query, count) in [
        ("", 100),
        ("?limit=1&offset=0", 1),
        ("?limit=1000", 1000),
        ("?offset=1002", 0),
        ("?group_by=id", 1000),
        ("?group_by=id&limit=10000", 1001),
    ] {
        let page = get(&pool, &format!("{path}{query}")).await?;
        assert_eq!(page["total"], 1001);
        assert_eq!(page["rows"].as_array().ok_or("Expected rows")?.len(), count);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn groups_match_the_orders_and_sort_by_item_number_or_sum(pool: PgPool) -> Result {
    let (mut f, z, a) = purchases(&pool).await?;
    let first_site = f.site.id;
    f.site = f.site("second", f.site.subsidiary, 127).await?;
    f.policy(z, Default::default()).await?;
    f.buy(z, 1).await?;
    f.sales_line(f.sales_order("second").await?, 1, z, 5, 0, 2)
        .await?;
    publish(&pool).await?;
    let whole = get(&pool, "/api/mrp").await?;
    let orders = whole["mrp_planned_order"]
        .as_array()
        .ok_or("Expected orders")?;
    for (sort, first) in [("item.number", z), ("-item.number", a)] {
        let rows = get(&pool, &format!("{ORDERS}?sort={sort},quantity")).await?;
        assert_eq!(id(&rows["rows"][0], "item_id")?, first);
        let page = get(
            &pool,
            &format!("{ORDERS}?group_by=item_id,site_location_id&sort={sort}"),
        )
        .await?;
        assert_eq!(id(&page["rows"][0], "item_id")?, first);
    }
    for (offset, item, site) in [(0, a, first_site), (1, z, f.site.id), (2, z, first_site)] {
        let sort = "sum_quantity,-count,min_available_date,max_receipt_date";
        let path = format!(
            "{ORDERS}?group_by=item_id,site_location_id&sort={sort}&limit=1&offset={offset}"
        );
        let page = get(&pool, &path).await?;
        assert_eq!(page["total"], 3);
        assert_eq!(page["rows"].as_array().ok_or("Expected groups")?.len(), 1);
        let group = &page["rows"][0];
        let rows: Vec<_> = orders
            .iter()
            .filter(|r| {
                r["item_id"] == item.to_string() && r["site_location_id"] == site.to_string()
            })
            .collect();
        assert_eq!(id(group, "item_id")?, item);
        assert_eq!(id(group, "site_location_id")?, site);
        assert_eq!(group["count"], rows.len());
        assert_eq!(group["sum_split_index"], rows.len().to_string());
        let mut sum = rust_decimal::Decimal::ZERO;
        for row in &rows {
            let value = row["quantity"].as_str().ok_or("Expected quantity")?;
            sum = sum.checked_add(value.parse()?).ok_or("Quantity overflow")?;
        }
        assert_eq!(group["sum_quantity"], sum.to_string());
        let dates = rows.iter().filter_map(|r| r["available_date"].as_str());
        assert_eq!(group["min_available_date"], json!(dates.clone().min()));
        assert_eq!(group["max_available_date"], json!(dates.max()));
        assert!(group.get("order_type").is_none());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_group_by_counts_all_matching_orders(pool: PgPool) -> Result {
    purchases(&pool).await?;
    for (filter, count, sum) in [
        ("", 3, json!("15")),
        ("&quantity_from=10", 1, json!("10")),
        ("&quantity_from=11", 0, Value::Null),
    ] {
        let page = get(&pool, &format!("{ORDERS}?group_by={filter}")).await?;
        assert_eq!(page["total"], 1);
        assert_eq!(page["rows"][0]["count"], count);
        assert_eq!(page["rows"][0]["sum_quantity"], sum);
        if count == 0 {
            assert_eq!(page["rows"][0]["min_receipt_date"], Value::Null);
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn days_use_the_time_zone_of_the_named_schedule(pool: PgPool) -> Result {
    purchases(&pool).await?;
    let run = Uuid::now_v7();
    sqlx::query("INSERT INTO sched_run
        (id,status,engine_version,planning_timezone,capacity_mode,direction,material_mode,priority_policy,snapshot_at,horizon_end_at)
        VALUES ($1,'running','test','America/New_York','finite','forward','off','due_date',now(),now()+interval '1 day')")
        .bind(run).execute(&pool).await?;
    sqlx::query("INSERT INTO sched_order
        (id,sched_run_id,planned_order_id,durable_key,item_id,site_location_id,qty,priority,due_at)
        SELECT uuidv7(),$1,id,id::text,item_id,site_location_id,quantity,1,'2026-01-05 01:30:00Z' FROM mrp_planned_order")
        .bind(run).execute(&pool).await?;
    let page = get(
        &pool,
        &format!("/api/scheduling/table/sched_order?run={run}&group_by=due_at:day"),
    )
    .await?;
    assert_eq!(
        page,
        json!({"total":1,"rows":[{"due_at":"2026-01-04","count":3,"sum_qty":"15","sum_priority":"3","min_earliest_start_at":null,"max_earliest_start_at":null}]})
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn bad_parameters_name_the_parameter(pool: PgPool) -> Result {
    for (table, query) in [
        (ORDERS, "other=x"),
        (ORDERS, "limit=0"),
        (ORDERS, "limit=1001"),
        (ORDERS, "limit=x"),
        (ORDERS, "offset=-1"),
        (ORDERS, "limit=1&limit=1"),
        (ORDERS, "quantity=1&quantity=2"),
        (ORDERS, "id=bad"),
        (ORDERS, "quantity=1,bad"),
        (ORDERS, "quantity=1000000000000"),
        (ORDERS, "quantity_from=bad"),
        (ORDERS, "available_date_to=2026-02-30"),
        (ORDERS, "order_type_from=a"),
        (ORDERS, "split_index=2147483648"),
        (ORDERS, "past_due=bad"),
        (ORDERS, "run=x"),
        (RUNS, "run=00000000-0000-0000-0000-000000000000"),
        (RUNS, "snapshot_at=bad"),
        (RUNS, "snapshot_at_from=January+5%2C+2026+00:00+UTC"),
        (RUNS, "sort=item.number"),
        (ORDERS, "sort=item.unknown"),
        (ORDERS, "sort=item.name&group_by=site_location_id"),
        (ORDERS, "sort="),
        (ORDERS, "sort=sum_quantity"),
        (ORDERS, "sort=quantity,-bad"),
        (ORDERS, "group_by=bad"),
        (ORDERS, "group_by=item_id,item_id"),
        (ORDERS, "group_by=item_id,"),
        (ORDERS, "group_by=available_date:day"),
        (RUNS, "group_by=snapshot_at:day"),
        (
            "/api/scheduling/table/sched_run",
            "group_by=snapshot_at:day",
        ),
        ("/api/scheduling/table/sched_order", "group_by=due_at:month"),
        (ORDERS, "sort=quantity&group_by=item_id"),
        (ORDERS, "sort=item.number&group_by="),
        (ORDERS, "limit=10001&group_by="),
    ] {
        let path = format!("{table}?{query}");
        let response = common::request(&pool, "GET", &path, "", b"").await?;
        assert_eq!(response.status, 400, "{path} {}", response.body);
        let error: Value = serde_json::from_str(&response.body)?;
        let message = error["message"].as_str().ok_or("Expected error")?;
        assert!(
            message.contains(query.split_once('=').ok_or("Expected parameter")?.0),
            "{path} {message}"
        );
        assert!(!message.contains("SELECT"));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_whole_read_limit_applies_only_to_the_selected_run(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    let small = publish(&pool).await?;
    SchedFixture { base: &f }.advisory_run().await?;
    let router = wamn_planning_api::router_with_run_limit(pool, 5);
    let response = common::request_with_router(router.clone(), "GET", "/api/mrp", "", b"").await?;
    assert_eq!(response.status, 422);
    let error: Value = serde_json::from_str(&response.body)?;
    assert_eq!(
        error["message"],
        "This run has more than 5 rows. Read its tables with /api/mrp/table/{table}."
    );
    let response =
        common::request_with_router(router, "GET", &format!("/api/mrp?run={small}"), "", b"")
            .await?;
    assert_eq!(response.status, 200);
    let data: Value = serde_json::from_str(&response.body)?;
    assert_eq!(data["mrp_planned_order"], json!([]));
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn a_missing_table_is_a_database_error_even_with_a_filter(pool: PgPool) -> Result {
    check_error(&pool, "GET", &format!("{RUNS}?simulation=false"), 500).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn numeric_filters_reject_values_that_cannot_be_compared(pool: PgPool) -> Result {
    purchases(&pool).await?;
    for name in ["quantity", "quantity_from", "quantity_to"] {
        let path = format!("{ORDERS}?{name}=1e-20000");
        let response = common::request(&pool, "GET", &path, "", b"").await?;
        assert_eq!(response.status, 400, "{path}");
        let error: Value = serde_json::from_str(&response.body)?;
        assert_eq!(error["message"], format!("Invalid parameter {name}."));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_runs_use_only_the_first_line_of_the_message(pool: PgPool) -> Result {
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    sqlx::query(
        "INSERT INTO mrp_run
         (id, admission_seq, base_firming_seq, status, engine_version, snapshot_at,
          calc_horizon_date, error_message)
         VALUES ($1,1,0,'failed','test',now(),current_date,E'Failed\nZ'),
                ($2,2,0,'failed','test',now(),current_date,E'Failed\nA')",
    )
    .bind(first)
    .bind(second)
    .execute(&pool)
    .await?;
    let groups = get(&pool, &format!("{RUNS}?group_by=error_message")).await?;
    let filtered = get(&pool, &format!("{RUNS}?error_message=Failed")).await?;
    let sorted = get(&pool, &format!("{RUNS}?sort=error_message")).await?;
    let matches = ids(filtered["rows"].as_array().ok_or("Expected matches")?)?;
    let order = ids(sorted["rows"].as_array().ok_or("Expected sorted runs")?)?;
    assert_eq!(matches, [first, second]);
    assert_eq!(order, [first, second]);
    assert_eq!(groups["total"], 1);
    assert_eq!(groups["rows"][0]["error_message"], "Failed");
    assert_eq!(groups["rows"][0]["count"], 2);
    assert_eq!(filtered["total"], 2);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn invalid_table_paths_return_json(pool: PgPool) -> Result {
    for path in ["/api/mrp/table/%FF", "/api/scheduling/table/%FF"] {
        check_error(&pool, "GET", path, 400).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn whole_reads_reject_invalid_runs_before_connecting(pool: PgPool) -> Result {
    pool.close().await;
    for path in [
        "/api/mrp?run=bad",
        "/api/scheduling?run=bad",
        "/api/catalog?run=00000000-0000-0000-0000-000000000000",
        "/api/operations?run=00000000-0000-0000-0000-000000000000",
    ] {
        let response = common::request(&pool, "GET", path, "", b"").await?;
        assert_eq!(response.status, 400, "{path}");
        let error: Value = serde_json::from_str(&response.body)?;
        assert_eq!(error["message"], "Invalid query parameters.");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn input_pages_match_every_full_table(pool: PgPool) -> Result {
    let (f, item, _) = purchases(&pool).await?;
    f.bom("route", item).await?;
    for path in ["catalog", "operations"] {
        let whole = get(&pool, &format!("/api/{path}")).await?;
        for (table, rows) in whole.as_object().ok_or("Expected tables")? {
            let count = rows.as_array().ok_or("Expected rows")?.len();
            let page = get(&pool, &format!("/api/{path}/table/{table}")).await?;
            assert_eq!(page, json!({"rows":rows,"total":count}), "{table}");
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn input_pages_break_sort_ties_with_the_entire_primary_key(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    let second = f.calendar("second", 31).await?;
    sqlx::query(
        "INSERT INTO calendar_exception
        SELECT id, date '2026-05-01' + n, false, CASE WHEN n=0 THEN 'Holiday' END
        FROM calendar CROSS JOIN generate_series(8,0,-1) n",
    )
    .execute(&pool)
    .await?;
    let whole = get(&pool, "/api/catalog").await?;
    let expected = whole["calendar_exception"]
        .as_array()
        .ok_or("Expected rows")?;
    assert_eq!(expected.len(), 18);
    let mut calendars = [f.site.calendar, second];
    calendars.sort();
    for (calendar, rows) in calendars.into_iter().zip(expected.chunks(9)) {
        for (day, row) in rows.iter().enumerate() {
            assert_eq!(id(row, "calendar_id")?, calendar);
            assert_eq!(row["exception_date"], format!("2026-05-{:02}", day + 1));
        }
    }
    // The page at offset 8 crosses from one calendar to the other.
    for (index, rows) in expected.chunks(2).enumerate() {
        let offset = index * 2;
        let page = get(
            &pool,
            &format!(
                "/api/catalog/table/calendar_exception?sort=working_day&limit=2&offset={offset}"
            ),
        )
        .await?;
        assert_eq!(
            page,
            json!({"rows":rows, "total":expected.len()}),
            "offset {offset}"
        );
    }
    let page = get(&pool, "/api/catalog/table/calendar_exception?reason=null").await?;
    let missing: Vec<_> = expected
        .iter()
        .filter(|row| row["reason"].is_null())
        .collect();
    assert_eq!(page, json!({"rows":missing,"total":missing.len()}));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn input_pages_filter_and_group_before_paging(pool: PgPool) -> Result {
    let (_, z, a) = purchases(&pool).await?;
    let path = "/api/operations/table/sales_order_line";
    let filter = format!("item_id={z},{a}&ordered_quantity_from=2&ordered_quantity_to=3");
    let page = get(&pool, &format!("{path}?{filter}&sort=-item.number&limit=1")).await?;
    assert_eq!(page["total"], 2);
    assert_eq!(page["rows"].as_array().ok_or("Expected rows")?.len(), 1);
    assert_eq!(page["rows"][0]["item_id"], a.to_string());
    let day = at(3).format("%Y-%m-%d");
    let page = get(
        &pool,
        &format!("{path}?requested_at_from={day}T02:00:00%2B02&requested_at_to={day}T00:00:00Z"),
    )
    .await?;
    assert_eq!(page["total"], 1);
    assert_eq!(page["rows"][0]["line_number"], 2);
    // SQLx sets UTC on connection. Change the session before filtering a local timestamp.
    let local = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(pool.connect_options().as_ref().clone())
        .await?;
    sqlx::query("SET TIME ZONE 'America/New_York'")
        .execute(&local)
        .await?;
    let same = get(&local, &format!("{path}?requested_at=2026-01-07T19:00:00")).await?;
    local.close().await;
    assert_eq!(page, same);
    let page = get(
        &pool,
        &format!("{path}?group_by=item_id&sort=item.number&limit=10000"),
    )
    .await?;
    assert_eq!(page["total"], 2);
    let first = &page["rows"][0];
    assert_eq!(first["item_id"], z.to_string());
    assert_eq!(first["count"], 2);
    assert_eq!(first["sum_ordered_quantity"], "12");
    for (field, day) in [("min_requested_at", 2), ("max_requested_at", 3)] {
        assert_eq!(
            first[field],
            at(day).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn input_pages_sort_by_related_numbers_and_codes(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    let made = f.item("A").await?;
    let a = f.item("a").await?;
    let z = f.item("Z").await?;
    let make = f.make(made, f.bom("route", made).await?, 1).await?;
    let buy_a = f.buy(a, 1).await?;
    let buy_z = f.buy(z, 1).await?;
    let sale = f.sales_order("sale").await?;
    let first = f.sales_line(sale, 1, z, 2, 0, 2).await?;
    let second = f.sales_line(sale, 2, z, 10, 0, 3).await?;
    let third = f.sales_line(sale, 3, a, 3, 0, 4).await?;
    let other = f.sales_order("another").await?;
    let other_line = f.sales_line(other, 1, z, 7, 0, 2).await?;
    let lines = "/api/operations/table/sales_order_line";
    let sort = "sales_order.number,status.code,uom.code,-line_number";
    let page = get(&pool, &format!("{lines}?sort={sort}")).await?;
    assert_eq!(page["total"], 4);
    assert_eq!(
        ids(page["rows"].as_array().ok_or("Expected lines")?)?,
        [other_line, third, second, first]
    );
    assert_eq!(page["rows"][0]["sales_order_id"], other.to_string());
    assert_eq!(page["rows"][1]["line_number"], 3);
    let sort = "vendor.number,site_location.number,item.number,item.base_uom.code";
    let page = get(
        &pool,
        &format!("/api/catalog/table/item_source?sort={sort}"),
    )
    .await?;
    assert_eq!(page["total"], 3);
    assert_eq!(
        ids(page["rows"].as_array().ok_or("Expected sources")?)?,
        [buy_z, buy_a, make]
    );
    assert_eq!(page["rows"][0]["item_id"], z.to_string());
    assert_eq!(page["rows"][2].get("vendor_id"), Some(&Value::Null));
    for path in [
        "/api/catalog/table/bom_operation?sort=work_center.number,location.number",
        "/api/catalog/table/item?sort=type.code,status.code,stock_uom.code",
        "/api/operations/table/sales_order?sort=customer.number,site_location.number",
        "/api/operations/table/sales_order_line?group_by=sales_order_id&sort=sales_order.number",
    ] {
        get(&pool, path).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn input_pages_reject_wrong_tables_runs_and_invalid_parameters(pool: PgPool) -> Result {
    let unknown = common::request(&pool, "GET", "/api/mrp/table/unknown", "", b"").await?;
    for (path, table, other) in [
        ("catalog", "item", "sales_order"),
        ("operations", "sales_order", "item"),
    ] {
        for name in ["unknown", other, "mrp_run"] {
            let url = format!("/api/{path}/table/{name}");
            let reply = common::request(&pool, "GET", &url, "", b"").await?;
            assert_eq!(reply.status, 404);
            assert_eq!(reply.body, unknown.body);
        }
        for query in [
            "run=00000000-0000-0000-0000-000000000000",
            "limit=1001",
            "limit=10001&group_by=id",
            "sort=status.code&group_by=id",
            "columns=id",
        ] {
            let url = format!("/api/{path}/table/{table}?{query}");
            let reply = common::request(&pool, "GET", &url, "", b"").await?;
            assert_eq!(reply.status, 400, "{url}");
            let body: Value = serde_json::from_str(&reply.body)?;
            let name = query.split_once('=').ok_or("Missing parameter")?.0;
            assert_eq!(body["message"], format!("Invalid parameter {name}."));
        }
        check_error(&pool, "GET", &format!("/api/{path}/export/{table}"), 404).await?;
    }
    check_error(
        &pool,
        "GET",
        "/api/operations/table/sales_order?group_by=issued_at:day",
        400,
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn search_matches_literal_substrings_and_trims_the_term(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    let found = f.item("first").await?;
    f.item("second").await?;
    sqlx::query(r"UPDATE item SET name='LeftMiDdLe%_\,nullRight' WHERE id=$1")
        .bind(found)
        .execute(&pool)
        .await?;
    for term in ["+iddL+", "%25", "_", "%5C", "%2Cnull", "null", "irsT"] {
        let page = get(&pool, &format!("/api/catalog/table/item?search={term}")).await?;
        assert_eq!(page["total"], 1, "{term}");
        assert_eq!(id(&page["rows"][0], "id")?, found);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn search_filters_before_paging_and_grouping_and_preserves_null_joins(
    pool: PgPool,
) -> Result {
    let (f, z, a) = purchases(&pool).await?;
    sqlx::query("UPDATE item SET name='Special gear' WHERE id=$1")
        .bind(z)
        .execute(&pool)
        .await?;
    let query = "search=GEA&search_in=item.name,order_type&quantity_from=2";
    let page = get(&pool, &format!("{ORDERS}?{query}&sort=item.name&limit=1")).await?;
    assert_eq!(page["total"], 2);
    assert_eq!(page["rows"].as_array().ok_or("Expected rows")?.len(), 1);
    let grouped = get(
        &pool,
        &format!("{ORDERS}?{query}&quantity_to=5&group_by=item_id"),
    )
    .await?;
    assert_eq!(grouped["total"], 1);
    assert_eq!(grouped["rows"][0]["count"], 1);
    assert_eq!(grouped["rows"][0]["sum_quantity"], "2");
    assert_eq!(id(&grouped["rows"][0], "item_id")?, z);
    let made = f.item("gear").await?;
    f.make(made, f.bom("route", made).await?, 1).await?;
    let sources = "/api/catalog/table/item_source";
    let joined = get(
        &pool,
        &format!("{sources}?search=gear&search_in=vendor.name,item.name"),
    )
    .await?;
    assert_eq!(
        joined,
        get(&pool, &format!("{sources}?item_id={made},{z}")).await?
    );
    assert_eq!(joined["total"], 2);
    let sale = f.sales_order("document").await?;
    let line = f.sales_line(sale, 1, a, 3, 0, 4).await?;
    let release = f.sales_release(line, 1, 3, 4).await?;
    let path = "/api/operations/table/sales_order_line_release";
    let query = "search=CUM&search_in=sales_order.number";
    let sort = "customer.name,sales_order.issued_at,item.number";
    let page = get(&pool, &format!("{path}?{query}&sort={sort}")).await?;
    assert_eq!(page["total"], 1);
    assert_eq!(id(&page["rows"][0], "id")?, release);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn search_errors_name_the_bad_parameter(pool: PgPool) -> Result {
    for (query, status, key) in [
        ("search=++", 400, "search"),
        ("search=x", 422, "search_in"),
        ("search_in=item.name", 400, "search_in"),
        ("search=x&search_in=quantity", 400, "search_in"),
        ("search=x&search_in=item.name,unknown", 400, "search_in"),
        ("search=x&search_in=item.number,", 400, "search_in"),
        ("item.number=x", 400, "item.number"),
    ] {
        let reply = common::request(&pool, "GET", &format!("{ORDERS}?{query}"), "", b"").await?;
        assert_eq!(reply.status, status, "{query} {}", reply.body);
        assert!(reply.body.contains(key), "{query} {}", reply.body);
    }
    for name in ["status.open", "transfer_order.delivery_at"] {
        let path = format!("/api/operations/table/transfer_order_line?search=x&search_in={name}");
        check_error(&pool, "GET", &path, 400).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn search_csv_uses_the_same_joined_columns_for_get_and_post(pool: PgPool) -> Result {
    let (_, z, _) = purchases(&pool).await?;
    sqlx::query("UPDATE item SET name='Test,Turbine' WHERE id=$1")
        .bind(z)
        .execute(&pool)
        .await?;
    let path = "/api/mrp/export/mrp_planned_order";
    let query = "search=t,TUR&search_in=item.name,item.number&columns=item.number,quantity&sort=item.name,quantity";
    let get = common::request(&pool, "GET", &format!("{path}?{query}"), "", b"").await?;
    assert_eq!(get.status, 200, "{}", get.body);
    assert!(get.content_type.starts_with("text/csv"));
    let number: String = sqlx::query_scalar("SELECT number FROM item WHERE id=$1")
        .bind(z)
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        get.body,
        format!("item.number,quantity\n{number},2\n{number},10\n")
    );
    let body = json!({
        "search": "T,tur",
        "search_in": ["item.name","item.number"],
        "columns": "item.number,quantity",
        "sort": "item.name,quantity"
    });
    let post = common::request(
        &pool,
        "POST",
        path,
        "application/json",
        &serde_json::to_vec(&body)?,
    )
    .await?;
    assert_eq!(post.status, 200);
    assert_eq!(post.body, get.body);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn open_lines_sort_first_then_by_header_date_and_primary_key(pool: PgPool) -> Result {
    let mut f = Fixture::new(pool.clone()).await?;
    let origin = f.site("origin", f.site.subsidiary, 31).await?;
    let item = f.item("gear").await?;
    let late = f.transfer_order("late", origin.id, 1, 5).await?;
    let early = f.transfer_order("early", origin.id, 1, 2).await?;
    let mut ties = [
        f.transfer_line(late, 1, item, 5, 0, 0).await?,
        f.transfer_line(late, 2, item, 5, 0, 0).await?,
    ];
    ties.sort();
    let first = f.transfer_line(early, 1, item, 5, 0, 0).await?;
    f.order_status = "closed";
    let last = f.transfer_line(early, 2, item, 5, 5, 5).await?;
    let path = "/api/operations/table/transfer_order_line";
    let sort = "-status.open,transfer_order.delivery_at,transfer_order.dispatch_at";
    let page = get(&pool, &format!("{path}?sort={sort}")).await?;
    assert_eq!(page["total"], 4);
    assert_eq!(
        ids(page["rows"].as_array().ok_or("Expected lines")?)?,
        [first, ties[0], ties[1], last]
    );
    assert_eq!(
        get(&pool, &format!("{path}?sort=id,{sort}")).await?,
        get(&pool, path).await?
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shift_window_time_bounds_are_inclusive(pool: PgPool) -> Result {
    sqlx::raw_sql(
        "INSERT INTO shift_calendar (id,code,name) VALUES (uuidv7(),'day','Day');
         INSERT INTO shift_calendar_window (id,shift_calendar_id,weekday,start_time,end_time)
         SELECT uuidv7(),id,1,t,t+interval '1 hour' FROM shift_calendar
         CROSS JOIN (VALUES (time '08:00'),(time '10:00')) w(t)",
    )
    .execute(&pool)
    .await?;
    let path = "/api/catalog/table/shift_calendar_window";
    let query = "start_time_from=08:00&start_time_to=08:00&end_time=09:00,11:00,null";
    let page = get(&pool, &format!("{path}?{query}")).await?;
    assert_eq!(page["total"], 1);
    assert_eq!(page["rows"][0]["start_time"], "08:00:00");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn groups_sort_by_shift_calendar_code(pool: PgPool) -> Result {
    let base = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &base };
    let night = s.calendar("night").await?;
    let day = s.calendar("day").await?;
    s.resource("lathe", night, "other", None).await?;
    s.resource("mill", day, "other", None).await?;
    s.resource("press", day, "other", None).await?;
    let path = "/api/scheduling/table/sched_resource?group_by=shift_calendar_id";
    for (sort, first, second) in [
        ("shift_calendar.code", day, night),
        ("-shift_calendar.code", night, day),
    ] {
        let page = get(&pool, &format!("{path}&sort={sort}")).await?;
        assert_eq!(page["total"], 2);
        assert_eq!(id(&page["rows"][0], "shift_calendar_id")?, first);
        assert_eq!(id(&page["rows"][1], "shift_calendar_id")?, second);
        assert_eq!(page["rows"][0]["count"], if first == day { 2 } else { 1 });
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn grouped_sorts_require_each_join_id(pool: PgPool) -> Result {
    let mut failures = Vec::new();
    let order = "order.number_or_type,work_order.number,item.number,item.name";
    for (table, ids, sort) in [
        (
            "mrp_firm_planned_order",
            "converted_purchase_order_id",
            "converted_purchase_order.number",
        ),
        (
            "mrp_firm_planned_order",
            "converted_work_order_id",
            "converted_work_order.number",
        ),
        (
            "mrp_firm_planned_order",
            "converted_transfer_order_id",
            "converted_transfer_order.number",
        ),
        (
            "mrp_requirement",
            "demand_work_order_operation_line_id",
            "demand_work_order.number",
        ),
        (
            "mrp_pegging",
            "allocation_line_id",
            "allocation_line.number",
        ),
        (
            "mrp_pegging",
            "mrp_run_id,requirement_id",
            "requirement.item.number,requirement.item.name,requirement.need_date",
        ),
        ("mrp_pegging", "mrp_run_id,supply_id", "supply.supply_type"),
        ("sched_resource", "shift_calendar_id", "shift_calendar.code"),
        ("sched_resource", "equipment_id", "equipment.number"),
        ("sched_resource", "employee_id", "employee.number"),
        ("sched_resource_group_member", "group_id", "group.code"),
        (
            "sched_resource_group_member",
            "resource_id",
            "resource.code",
        ),
        ("sched_resource_capability", "resource_id", "resource.code"),
        (
            "sched_resource_capability",
            "capability_id",
            "capability.code",
        ),
        (
            "sched_bom_operation_req_capability",
            "capability_id",
            "capability.code",
        ),
        (
            "sched_work_order_operation_req_capability",
            "capability_id",
            "capability.code",
        ),
        (
            "sched_capacity_load_capability",
            "capability_id",
            "capability.code",
        ),
        (
            "sched_setup_matrix",
            "from_setup_family_id",
            "from_setup_family.code",
        ),
        (
            "sched_setup_matrix",
            "to_setup_family_id",
            "to_setup_family.code",
        ),
        (
            "sched_bom_operation_policy",
            "setup_family_id",
            "setup_family.code",
        ),
        (
            "sched_work_order_operation_policy",
            "setup_family_id",
            "setup_family.code",
        ),
        (
            "sched_transfer",
            "src_site_location_id",
            "src_site_location.number,src_site_location.name",
        ),
        (
            "sched_transfer",
            "dst_site_location_id",
            "dst_site_location.number,dst_site_location.name",
        ),
        (
            "sched_transfer",
            "transfer_order_line_id",
            "transfer_order.number,transfer_order_line.number",
        ),
        (
            "sched_operation_schedule",
            "sched_run_id,sched_order_id",
            order,
        ),
        (
            "sched_operation_schedule",
            "work_order_operation_id,bom_operation_id",
            "work_center.number,work_center.name",
        ),
        (
            "sched_resource_booking",
            "sched_run_id,operation_schedule_id",
            order,
        ),
        (
            "sched_resource_booking",
            "sched_run_id,operation_schedule_id",
            "operation_schedule.line_number",
        ),
    ]
    .into_iter()
    .chain(
        [
            "sched_setup_matrix",
            "sched_bom_operation_resource_req",
            "sched_work_order_operation_resource_req",
            "sched_resource_booking",
            "sched_capacity_load",
            "sched_exception_message",
        ]
        .into_iter()
        .flat_map(|table| {
            [
                (table, "resource_id", "resource.code"),
                (table, "group_id", "group.code"),
            ]
        }),
    ) {
        let area = if table.starts_with("mrp_") {
            "mrp"
        } else {
            "scheduling"
        };
        let path = format!("/api/{area}/table/{table}?sort={sort}&group_by=");
        let url = format!("{path}{ids}");
        let reply = common::request(&pool, "GET", &url, "", b"").await?;
        if reply.status != 200 {
            failures.push(format!("{url} returned {} {}", reply.status, reply.body));
        }
        // Dropping even one part of a composite join must invalidate the sort.
        for missing in ids.split(',') {
            let retained = ids
                .split(',')
                .filter(|id| *id != missing)
                .collect::<Vec<_>>()
                .join(",");
            let reply =
                common::request(&pool, "GET", &format!("{path}{retained}"), "", b"").await?;
            assert_eq!(reply.status, 400, "{path}{retained}");
            assert!(
                reply.body.contains("Invalid parameter sort."),
                "{}",
                reply.body
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}
