mod common;
#[path = "../../wamn-sched/tests/common/mod.rs"]
mod fixture;

use fixture::{Fixture, SchedFixture, snapshot_at};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn get(pool: &PgPool, path: &str) -> Result<Value> {
    let response = common::request(pool, "GET", path, "application/json", b"").await?;
    assert_eq!(response.status, 200, "{path} {}", response.body);
    assert_eq!(response.content_type, "application/json");
    Ok(serde_json::from_str(&response.body)?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn all_tables_and_values(pool: PgPool) -> Result {
    let mut names = Vec::new();
    for (path, empty) in [
        ("catalog", "item"),
        ("operations", "work_order"),
        ("mrp", "mrp_supply"),
        ("scheduling", "sched_order"),
    ] {
        let data = get(&pool, &format!("/api/{path}")).await?;
        assert_eq!(data[empty], json!([]));
        for (name, rows) in data.as_object().ok_or("Expected object")? {
            assert!(rows.is_array(), "{name}");
            names.push(name.clone());
        }
    }
    names.sort();
    let expected: Vec<String> = sqlx::query_scalar(
        "SELECT tablename::text FROM pg_tables
         WHERE schemaname=current_schema AND tablename <> '_sqlx_migrations'
         ORDER BY tablename COLLATE \"C\"",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(names, expected);

    let f = Fixture::new(pool.clone()).await?;
    f.item("sample").await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(),'a','A');
    INSERT INTO shift_calendar_window (id,shift_calendar_id,weekday,start_time,duration_s)
    SELECT uuidv7(),id,3,'08:09:10',60 FROM shift_calendar;
    INSERT INTO shift_calendar_exception (id,shift_calendar_id,start_at,end_at,available)
    SELECT uuidv7(),id,'2026-03-04 10:20:30.12345+02','infinity',false FROM shift_calendar;
    INSERT INTO calendar_exception SELECT id,d,false,NULL FROM calendar
    CROSS JOIN (VALUES (date '2026-03-04'),(date '-infinity')) v(d);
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
    let exception = &data["shift_calendar_exception"][0];
    assert_eq!(exception["start_at"], "2026-03-04T08:20:30.123450Z");
    assert_eq!(exception["end_at"], "infinity");
    assert_eq!(data["calendar_exception"][0]["exception_date"], "-infinity");
    assert_eq!(
        data["calendar_exception"][1]["exception_date"],
        "2026-03-04"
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

#[sqlx::test(migrations = "../../migrations")]
async fn selected_runs(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let first = s.advisory_run().await?;
    s.group("crew", Some(f.site.work_center)).await?;
    sqlx::query(
        "INSERT INTO sched_bom_operation_policy (bom_operation_id,fixed_run_s)
         SELECT id,60 FROM bom_operation",
    )
    .execute(&pool)
    .await?;
    let mut options = wamn_sched::RunOptions {
        run_type: wamn_sched::RunType::Authoritative,
        extract: s.options(),
    };
    options.extract.mrp_run_id = Some(first);
    let a = wamn_sched::run(&pool, &options).await?.run_id;
    let b = wamn_sched::run(&pool, &options).await?.run_id;
    let second = wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            run_type: wamn_mrp::RunType::Authoritative,
            extract: wamn_mrp::ExtractOptions::new(snapshot_at()),
            snapshot_uri: None,
        },
    )
    .await?
    .run_id;
    for (path, prefix, table, old, current) in [
        ("mrp", "mrp", "mrp_planned_order", first, second),
        ("scheduling", "sched", "sched_order", a, b),
    ] {
        for (query, id) in [(String::new(), current), (format!("?run={old}"), old)] {
            let data = get(&pool, &format!("/api/{path}{query}")).await?;
            assert_eq!(
                data[format!("{prefix}_run")]
                    .as_array()
                    .ok_or("Expected array")?
                    .len(),
                2
            );
            if prefix == "mrp" {
                assert_eq!(
                    data["mrp_firm_planned_order"]
                        .as_array()
                        .ok_or("Expected array")?
                        .len(),
                    1
                );
            }
            let rows = data[table].as_array().ok_or("Expected array")?;
            assert!(!rows.is_empty(), "{table}");
            assert!(
                rows.iter()
                    .all(|r| r[format!("{prefix}_run_id")] == id.to_string())
            );
        }
        let path = format!("/api/{path}?run={}", Uuid::nil());
        check_error(&pool, "GET", &path, 404).await?;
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
