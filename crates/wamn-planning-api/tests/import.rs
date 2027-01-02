mod common;
#[path = "../../wamn-mrp/src/bin/wamn-mrp/seed.rs"]
mod seed;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;

async fn send(pool: &PgPool, doc: Value, status: u16) -> Result<Value> {
    let response = common::request(
        pool,
        "POST",
        "/api/import",
        "application/json; charset=utf-8",
        &serde_json::to_vec(&doc)?,
    )
    .await?;
    assert_eq!(response.status, status, "{}", response.body);
    assert_eq!(response.content_type, "application/json");
    Ok(serde_json::from_str(&response.body)?)
}

fn calendars(count: usize, name: &str) -> Vec<Value> {
    (0..count)
        .map(|i| json!({"code":format!("C{i}"),"name":name}))
        .collect()
}

async fn estimate(pool: &PgPool, table: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT reltuples::bigint FROM pg_class WHERE oid = $1::regclass")
        .bind(table)
        .fetch_one(pool)
        .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn import_updates_statistics_only_above_one_thousand_changes_per_table(
    pool: PgPool,
) -> Result<()> {
    // Keep automatic analysis from changing the estimate between requests.
    sqlx::query("ALTER TABLE shift_calendar SET (autovacuum_enabled = false)")
        .execute(&pool)
        .await?;
    send(&pool, json!({"employee":[{"number":"A"}]}), 200).await?;
    assert_eq!(estimate(&pool, "employee").await?, -1);

    send(
        &pool,
        json!({"shift_calendar":calendars(1000, "Early")}),
        200,
    )
    .await?;
    assert_eq!(estimate(&pool, "shift_calendar").await?, -1);

    let counts = send(
        &pool,
        json!({
            "shift_calendar":calendars(1001, "Late"),
            "employee":[{"number":"B"}]
        }),
        200,
    )
    .await?;
    assert_eq!(
        counts["shift_calendar"],
        json!({"inserted":1,"updated":1000})
    );
    assert!(estimate(&pool, "shift_calendar").await? >= 0);
    assert_eq!(estimate(&pool, "employee").await?, -1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn import_succeeds_and_updates_other_statistics_after_a_lock_timeout(
    pool: PgPool,
) -> Result<()> {
    // Automatic analysis could hide a missing update of the second table.
    sqlx::query("ALTER TABLE shift_calendar SET (autovacuum_enabled = false)")
        .execute(&pool)
        .await?;
    let mut blocker = pool.begin().await?;
    sqlx::query("LOCK TABLE employee IN SHARE UPDATE EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await?;
    let importer = PgPool::connect_with(
        pool.connect_options()
            .as_ref()
            .clone()
            .options([("lock_timeout", "100ms")]),
    )
    .await?;
    let employees: Vec<_> = (0..1001)
        .map(|i| json!({"number":format!("E{i}")}))
        .collect();
    let counts = send(
        &importer,
        json!({
            "employee":employees,
            "shift_calendar":calendars(1001, "Early")
        }),
        200,
    )
    .await?;
    importer.close().await;
    assert_eq!(counts["employee"]["inserted"], 1001);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM employee")
            .fetch_one(&pool)
            .await?,
        1001
    );
    assert_eq!(estimate(&pool, "employee").await?, -1);
    assert!(estimate(&pool, "shift_calendar").await? >= 0);
    blocker.rollback().await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn wrong_content_type_leaves_both_tables_unchanged(pool: PgPool) -> Result<()> {
    for (method, path, doc) in [
        ("POST", "/api/import", json!({"employee":[{"number":"A"}]})),
        (
            "PUT",
            "/api/setting/timezone",
            json!({"timezone":"America/New_York"}),
        ),
    ] {
        for media in ["text/plain", ""] {
            let response =
                common::request(&pool, method, path, media, &serde_json::to_vec(&doc)?).await?;
            assert_eq!(response.status, 415, "{path}");
            let error: Value = serde_json::from_str(&response.body)?;
            assert!(error["code"].is_string() && error["message"].is_string());
        }
    }
    let row: (String, i64) =
        sqlx::query_as("SELECT timezone,(SELECT count(*) FROM employee) FROM system_setting")
            .fetch_one(&pool)
            .await?;
    assert_eq!(row, ("UTC".into(), 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn timezone_must_be_known_to_postgres(pool: PgPool) -> Result<()> {
    for (name, status) in [("Europe/London", 200), ("Nowhere", 422)] {
        let response = common::request(
            &pool,
            "PUT",
            "/api/setting/timezone",
            "application/json",
            &serde_json::to_vec(&json!({"timezone":name}))?,
        )
        .await?;
        assert_eq!(response.status, status, "{}", response.body);
        if status == 422 {
            let error: Value = serde_json::from_str(&response.body)?;
            assert_eq!(error["code"], "invalid_data");
        }
    }
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT timezone FROM system_setting")
            .fetch_one(&pool)
            .await?,
        "Europe/London"
    );
    Ok(())
}

fn demo() -> Result<Value> {
    Ok(serde_json::from_slice(&std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/demo.json"
    ))?)?)
}

async fn plan(pool: &PgPool) -> Result<Vec<String>> {
    let id = wamn_mrp::run(
        pool,
        &wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new("2026-01-05T00:00:00Z".parse()?),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?
    .run_id;
    Ok(sqlx::query_scalar(
        "WITH results AS (
            SELECT item_id,site_location_id,json_build_array('order',order_type,trigger_type,quantity,
                required_release_date,release_date,receipt_date,available_date,projected_available_date) AS details
            FROM mrp_planned_order WHERE mrp_run_id=$1
            UNION ALL
            SELECT item_id,site_location_id,json_build_array('requirement',
                demand_sales_order_line_id IS NOT NULL, demand_forecast_id IS NOT NULL,
                demand_planned_order_id IS NOT NULL, bom_operation_line_id IS NOT NULL,
                required_qty,covered_on_time_qty,covered_late_qty,uncovered_qty,need_date,projected_coverage_date)
            FROM mrp_requirement WHERE mrp_run_id=$1
            UNION ALL
            SELECT item_id,site_location_id,json_build_array('message',action_type,
                scheduled_qty,suggested_qty,scheduled_date,suggested_date)
            FROM mrp_action_message WHERE mrp_run_id=$1
        )
        SELECT json_build_array(i.number,l.number,details)::text FROM results r
        JOIN item i ON i.id=r.item_id JOIN location l ON l.id=r.site_location_id ORDER BY 1")
        .bind(id).fetch_all(pool).await?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn demo_makes_the_same_plan_as_the_command(pool: PgPool) -> Result<()> {
    sqlx::query("CREATE SCHEMA seeded").execute(&pool).await?;
    let other = PgPool::connect_with(
        pool.connect_options()
            .as_ref()
            .clone()
            .options([("search_path", "seeded")]),
    )
    .await?;
    sqlx::migrate!("../../migrations").run(&other).await?;
    seed::load(&other, "2026-01-05".parse()?).await?;
    let expected = plan(&other).await?;
    other.close().await;
    assert!(!expected.is_empty());
    send(&pool, demo()?, 200).await?;
    assert_eq!(plan(&pool).await?, expected);
    Ok(())
}

async fn contents(pool: &PgPool) -> Result<Vec<String>> {
    let mut rows = Vec::new();
    for path in ["/api/catalog", "/api/operations", "/api/scheduling"] {
        let response = common::request(pool, "GET", path, "application/json", b"").await?;
        assert_eq!(response.status, 200);
        rows.push(response.body);
    }
    Ok(rows)
}

#[sqlx::test(migrations = "../../migrations")]
async fn importing_the_demo_twice_preserves_every_row(pool: PgPool) -> Result<()> {
    let first = send(&pool, demo()?, 200).await?;
    assert_eq!(first["item"]["inserted"], 4);
    let before = contents(&pool).await?;
    let stamp =
        || sqlx::query_scalar::<_, String>("SELECT xmin::text FROM item LIMIT 1").fetch_one(&pool);
    let original = stamp().await?;
    let second = send(&pool, demo()?, 200).await?;
    assert_eq!(
        second.as_object().context("counts")?.len(),
        demo()?.as_object().context("document")?.len()
    );
    for count in second.as_object().context("counts")?.values() {
        assert_eq!(*count, json!({"inserted":0,"updated":0}));
    }
    assert_eq!(contents(&pool).await?, before);
    assert_eq!(stamp().await?, original);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_quantity_changes_and_only_null_clears_a_date(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let counts = send(
        &pool,
        json!({"sales_order_line":[
            {"sales_order":"DEMO-SO1","line_number":1,"ordered_quantity":9,"requested_at":null},
            {"number":"DEMO-SO2-1","ordered_quantity":"10.00"}
        ]}),
        200,
    )
    .await?;
    assert_eq!(
        counts["sales_order_line"],
        json!({"inserted":0,"updated":1})
    );
    let changed: bool = sqlx::query_scalar(
        "SELECT ordered_quantity=9 AND requested_at IS NULL AND promised_at='2026-01-08T00:00Z'
         FROM sales_order_line WHERE number='DEMO-SO1-1'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(changed);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn children_can_come_before_their_parents(pool: PgPool) -> Result<()> {
    let counts = send(&pool, json!({
        "location":[
            {"number":"BIN","site_location":"S","parent_location":{"site_location":"S","number":"Z"},"type":"bin","status":"active","subsidiary":"A"},
            {"number":"Z","site_location":"S","parent_location":"S","type":"zone","status":"active","subsidiary":"A"},
            {"number":"S","site":true,"type":"site","status":"active","subsidiary":"A"}
        ],
        "subsidiary":[{"number":"A","status":"active","name":"Owner"}]
    }), 200).await?;
    assert_eq!(counts["location"]["inserted"], 3);
    let links: Vec<(String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT l.number,p.number,s.number,a.number FROM location l
         LEFT JOIN location p ON p.id=l.parent_location_id
         JOIN location s ON s.id=l.site_location_id JOIN subsidiary a ON a.id=l.subsidiary_id
         ORDER BY l.number",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        links,
        [
            ("BIN".into(), Some("Z".into()), "S".into(), "A".into()),
            ("S".into(), None, "S".into(), "A".into()),
            ("Z".into(), Some("S".into()), "S".into(), "A".into()),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn bad_fields_and_unknown_items_are_reported_together(pool: PgPool) -> Result<()> {
    let mut doc = demo()?;
    let before = contents(&pool).await?;
    doc["sales_order_line"][0]["item"] = json!("missing");
    doc["item"][1]["extra"] = json!(false);
    doc["item"][2]["id"] = json!(1);
    let result = send(&pool, doc, 422).await?;
    let errors = result["errors"].as_array().context("errors")?;
    assert_eq!(errors.len(), 3, "{result}");
    for (table, row, field) in [
        ("sales_order_line", 0, "item"),
        ("item", 1, "extra"),
        ("item", 2, "id"),
    ] {
        assert!(
            errors.iter().any(|e| e["table"] == table
                && e["row"] == row
                && e["field"] == field
                && e["message"].is_string()),
            "{result}"
        );
    }
    assert_eq!(contents(&pool).await?, before);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM subsidiary")
            .fetch_one(&pool)
            .await?,
        0
    );
    Ok(())
}

async fn set_members(pool: &PgPool) -> Result<Vec<String>> {
    let mut members: Vec<String> = sqlx::query_scalar(
        "SELECT c.code || ' window ' || w.weekday FROM shift_calendar_window w
         JOIN shift_calendar c ON c.id=w.shift_calendar_id
         UNION ALL SELECT c.code || ' exception ' || (e.start_at AT TIME ZONE 'UTC')::date
         FROM shift_calendar_exception e JOIN shift_calendar c ON c.id=e.shift_calendar_id
         UNION ALL SELECT w.number || ' calendar ' || c.code FROM work_center_shift_calendar m
         JOIN work_center w ON w.id=m.work_center_id JOIN shift_calendar c ON c.id=m.shift_calendar_id
         UNION ALL SELECT g.code || ' member ' || r.code FROM sched_resource_group_member m
         JOIN sched_resource_group g ON g.id=m.group_id JOIN sched_resource r ON r.id=m.resource_id"
    ).fetch_all(pool).await?;
    members.sort();
    Ok(members)
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_set_keeps_unchanged_rows_and_can_be_cleared(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let center = json!({"site_location":"PLANT","number":"ASSY"});
    let group = json!({"site_location":"PLANT","code":"G"});
    let doc = json!({
        "shift_calendar":[{"code":"A","name":"Early"},{"code":"B","name":"Late"}],
        "shift_calendar_window":[
            {"shift_calendar":"A","weekday":1,"start_time":"08:00","end_time":"12:00"},
            {"shift_calendar":"A","weekday":2,"start_time":"08:00","duration_s":60}
        ],
        "shift_calendar_exception":[
            {"shift_calendar":"A","start_at":"2026-01-01T08:00:00Z","end_at":"2026-01-01T09:00:00Z","available":false},
            {"shift_calendar":"A","start_at":"2026-01-02T08:00:00Z","end_at":"2026-01-02T09:00:00Z","available":false}
        ],
        "work_center_shift_calendar":[{"work_center":center,"shift_calendar":"A"},{"work_center":center,"shift_calendar":"B"}],
        "sched_resource_group":[{"site_location":"PLANT","code":"G","name":"Group"}],
        "sched_resource":[
            {"site_location":"PLANT","code":"R","name":"One","resource_type":"other","shift_calendar":"A"},
            {"site_location":"PLANT","code":"T","name":"Two","resource_type":"other","shift_calendar":"A"}
        ],
        "sched_resource_group_member":[
            {"group":group,"resource":{"site_location":"PLANT","code":"R"}},
            {"group":group,"resource":{"site_location":"PLANT","code":"T"}}
        ]
    });
    let sets = [
        "shift_calendar_window",
        "shift_calendar_exception",
        "work_center_shift_calendar",
        "sched_resource_group_member",
    ];
    let first = send(&pool, doc.clone(), 200).await?;
    let repeat = send(&pool, doc.clone(), 200).await?;
    send(&pool,json!({
        "shift_calendar":[{"code":"B",
            "shift_calendar_window":[{"weekday":3,"start_time":"08:00","duration_s":60}],
            "shift_calendar_exception":[{"start_at":"2026-01-03T08:00:00Z","end_at":"2026-01-03T09:00:00Z","available":false}]
        }],
        "work_center_shift_calendar":[{"work_center":{"site_location":"PLANT","number":"MACH"},"shift_calendar":"B"}],
        "sched_resource_group":[{"site_location":"PLANT","code":"H","name":"Other",
            "sched_resource_group_member":[{"resource":{"site_location":"PLANT","code":"T"}}]}]
    }),200).await?;
    let untouched = [
        "B exception 2026-01-03",
        "B window 3",
        "H member T",
        "MACH calendar B",
    ];
    let mut expected = untouched.to_vec();
    expected.extend([
        "A exception 2026-01-01",
        "A window 1",
        "ASSY calendar A",
        "G member R",
    ]);
    expected.sort();
    let mut full = expected.clone();
    full.extend([
        "A exception 2026-01-02",
        "A window 2",
        "ASSY calendar B",
        "G member T",
    ]);
    full.sort();
    assert_eq!(set_members(&pool).await?, full);
    let mut smaller = json!({});
    for name in sets {
        assert_eq!(first[name]["inserted"], 2);
        assert_eq!(repeat[name], json!({"inserted":0,"updated":0,"deleted":0}));
        smaller[name] = json!([doc[name][0]]);
    }
    let reduced = send(&pool, smaller, 200).await?;
    assert_eq!(set_members(&pool).await?, expected);
    let cleared = send(&pool, json!({
        "shift_calendar":[{"code":"A","shift_calendar_window":[],"shift_calendar_exception":[]}],
        "work_center":[{"site_location":"PLANT","number":"ASSY","work_center_shift_calendar":[]}],
        "sched_resource_group":[{"site_location":"PLANT","code":"G","sched_resource_group_member":[]}]
    }), 200).await?;
    assert_eq!(set_members(&pool).await?, untouched);
    for name in sets {
        for result in [&reduced, &cleared] {
            assert_eq!(result[name], json!({"inserted":0,"updated":0,"deleted":1}));
        }
    }
    Ok(())
}

async fn job(pool: &PgPool, fields: Value) -> Result<(String, String)> {
    let mut row = json!({"number":"JOB"});
    row.as_object_mut()
        .context("row")?
        .extend(fields.as_object().context("fields")?.clone());
    send(pool, json!({"work_order":[row]}), 200).await?;
    Ok(sqlx::query_as(
        "SELECT trim_scale(quantity)::text,trim_scale(start_qty)::text FROM work_order WHERE number='JOB'",
    )
    .fetch_one(pool)
    .await?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn old_work_order_documents_need_no_units_started(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let pair = |good: &str, start: &str| (good.to_owned(), start.to_owned());
    let new = json!({"subsidiary":"DEMO","site_location":"PLANT","item":"PUMP","uom":"DEMO-EA",
        "type":"standard","status":"open","quantity":"100"});
    assert_eq!(job(&pool, new).await?, pair("100", "100"));
    // Equal quantities stay equal.
    for value in ["50", "120", "100"] {
        let saved = job(&pool, json!({"quantity":value})).await?;
        assert_eq!(saved, pair(value, value));
    }
    // A lot with its own yield keeps the units started.
    let both = json!({"quantity":"100","start_qty":"106"});
    assert_eq!(job(&pool, both).await?, pair("100", "106"));
    for value in ["100", "90"] {
        let saved = job(&pool, json!({"quantity":value})).await?;
        assert_eq!(saved, pair(value, "106"));
    }
    assert_eq!(
        job(&pool, json!({"start_qty":"95"})).await?,
        pair("90", "95")
    );
    let error = send(
        &pool,
        json!({"work_order":[{"number":"JOB","quantity":"96"}]}),
        422,
    )
    .await?;
    let message = error["errors"][0]["message"].as_str().context("message")?;
    assert!(message.contains("work_order_start_qty_check"), "{message}");

    let error = send(
        &pool,
        json!({"work_order":[{"number":"NEW","subsidiary":"DEMO","site_location":"PLANT","item":"PUMP",
            "uom":"DEMO-EA","type":"standard","status":"open"}]}),
        422,
    )
    .await?;
    assert_eq!(error["errors"].as_array().map(Vec::len), Some(1), "{error}");
    assert_eq!(error["errors"][0]["field"], "quantity");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn import_names_the_yield_field_and_its_limits(pool: PgPool) -> Result<()> {
    let doc = demo()?;
    send(&pool, doc.clone(), 200).await?;
    for (table, field) in [
        ("bom_operation", "operation_yield_pct"),
        ("bom_operation_line", "component_yield_pct"),
    ] {
        let mut row = doc[table][0].clone();
        for value in [
            "0",
            "100.000001",
            "95.1234567",
            "95.12345678901234567890123456789012345",
        ] {
            row[field] = json!(value);
            let error = send(&pool, json!({(table):[row]}), 422).await?;
            assert_eq!(
                error["errors"],
                json!([{"table":table,"row":0,"field":field,"message":"The yield must be above 0 and at most 100, with up to six decimal places."}])
            );
        }
        row[field] = json!("95.123456");
        send(&pool, json!({(table):[row]}), 200).await?;
        let sql = match table {
            "bom_operation" => {
                "SELECT operation_yield_pct::text FROM bom_operation WHERE operation_yield_pct<>100"
            }
            _ => {
                "SELECT component_yield_pct::text FROM bom_operation_line WHERE component_yield_pct<>100"
            }
        };
        let stored: Vec<String> = sqlx::query_scalar(sql).fetch_all(&pool).await?;
        assert_eq!(stored, ["95.123456"]);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_check_names_the_row_and_rolls_back_earlier_tables(pool: PgPool) -> Result<()> {
    let mut doc = demo()?;
    doc["sales_order_line"][1]["ordered_quantity"] = json!("-1");
    let result = send(&pool, doc, 422).await?;
    let error = &result["errors"][0];
    assert_eq!(error["table"], "sales_order_line");
    assert_eq!(error["row"], 1);
    assert!(
        error["message"]
            .as_str()
            .context("message")?
            .contains("sales_order_line_quantities")
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM subsidiary")
            .fetch_one(&pool)
            .await?,
        0
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_values_and_duplicate_keys_are_found_before_writing(pool: PgPool) -> Result<()> {
    let result = send(
        &pool,
        json!({
            "sched_run":[], "lot":[{}],
            "employee":[{"number":"A"},{"number":"A"}],
            "item":[{"number":"A","has_stock_uom":true,"weight":"abc","name":2}],
            "calendar_exception":[{"exception_date":"2026-02-30"}],
            "sched_site_policy":[{"receiving_cutoff_time":"25:00"}],
            "sales_order":[{"number":"A","issued_at":"2026-01-05T00:00:00"}]
        }),
        422,
    )
    .await?;
    let errors = result["errors"].as_array().context("errors")?;
    for (table, field) in [
        ("sched_run", ""),
        ("lot", "id"),
        ("employee", "number"),
        ("item", "has_stock_uom"),
        ("item", "weight"),
        ("item", "name"),
        ("calendar_exception", "exception_date"),
        ("sched_site_policy", "receiving_cutoff_time"),
        ("sales_order", "issued_at"),
    ] {
        assert!(
            errors
                .iter()
                .any(|e| e["table"] == table && e["field"] == field),
            "{result}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scheduling_keys_can_refer_to_earlier_imports(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let resource = json!({"site_location":"PLANT","code":"R"});
    let op = "BOM-PUMP-PLANT-A-10";
    send(&pool, json!({
        "shift_calendar":[{"code":"C","name":"Day","shift_calendar_window":[{"weekday":1,"start_time":"09:00","duration_s":3600}]}],
        "sched_resource":[{"site_location":"PLANT","code":"R","name":"One","resource_type":"other","shift_calendar":"C"}],
        "sched_capability":[{"code":"Q","name":"Quality"}]
    }), 200).await?;
    send(&pool, json!({
        "sched_bom_operation_resource_req":[{"bom_operation":op,"line_number":1,"resource":resource}],
        "sched_resource_capability":[{"resource":resource,"capability":"Q","effective_at":"2026-01-01T00:00:00Z"}]
    }), 200).await?;
    let counts = send(&pool, json!({
        "sched_bom_operation_req_capability":[{"req":{"bom_operation":op,"line_number":1},"capability":"Q"}],
        "sched_resource_capability":[{"resource":resource,"capability":"Q","effective_at":"2026-01-01T01:00:00+01:00","expiration_at":"2026-01-02T00:00:00Z"}]
    }), 200).await?;
    assert_eq!(counts["sched_bom_operation_req_capability"]["inserted"], 1);
    assert_eq!(counts["sched_resource_capability"]["updated"], 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn import_rejects_malformed_and_oversized_json(pool: PgPool) -> Result<()> {
    for (body, status) in [(vec![b'{'], 400), (vec![b' '; 64 * 1024 * 1024 + 1], 413)] {
        let response =
            common::request(&pool, "POST", "/api/import", "application/json", &body).await?;
        assert_eq!(response.status, status);
        let error: Value = serde_json::from_str(&response.body)?;
        assert_eq!(error.as_object().context("error")?.len(), 2);
        assert!(error["code"].is_string() && error["message"].is_string());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn tax_id_is_text_and_a_line_cannot_be_updated_twice(pool: PgPool) -> Result<()> {
    let mut doc = demo()?;
    doc["subsidiary"][0]["tax_id"] = json!("001");
    send(&pool, doc, 200).await?;
    let result = send(
        &pool,
        json!({"sales_order_line":[
            {"number":"DEMO-SO1-1","ordered_quantity":4},
            {"sales_order":"DEMO-SO1","line_number":1,"ordered_quantity":6}
        ]}),
        422,
    )
    .await?;
    assert_eq!(result["errors"][0]["row"], 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_missing_source_key_and_missing_calendar_data_are_both_reported(
    pool: PgPool,
) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let errors = send(
        &pool,
        json!({
            "item_source":[{"item":"BEARING","site_location":"PLANT","source_type":"buy"}],
            "calendar_exception":[{"calendar":"DEMO-PLANT","exception_date":"2026-01-07"}]
        }),
        422,
    )
    .await?;
    let rows = errors["errors"].as_array().context("row errors")?;
    for field in ["vendor", "working_day"] {
        assert!(rows.iter().any(|e| e["field"] == field), "{errors}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_the_base_unit_matches_the_partial_unique_key(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let counts = send(
        &pool,
        json!({"unit_of_measure":[
            {"uom_type":"DEMO-COUNT","base":true,"symbol":"ea"}
        ]}),
        200,
    )
    .await?;
    assert_eq!(counts["unit_of_measure"]["updated"], 1);
    let result = send(
        &pool,
        json!({"unit_of_measure":[
            {"uom_type":"DEMO-COUNT","base":false,"symbol":"box"}
        ]}),
        422,
    )
    .await?;
    assert_eq!(result["errors"][0]["field"], "code");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn site_references_take_a_number(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let result = send(
        &pool,
        json!({"location_calendar":[
            {"site_location":{"site_location":"PLANT","number":"PLANT"},"calendar":"DEMO-PLANT"}
        ]}),
        422,
    )
    .await?;
    assert_eq!(result["errors"][0]["field"], "site_location");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn demo_stock_leaves_the_first_inventory_numbers_free(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM inventory ORDER BY id")
        .fetch_all(&pool)
        .await?;
    assert_eq!(ids, ["DEMO-INV1", "DEMO-INV2"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_numbers_and_dates_are_reported_with_other_rows(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let result = send(&pool,json!({
        "item":[{"number":"PUMP","weight":" NaN "},{"number":"ROTOR","weight":"infinity"},{"number":"SHAFT","weight":"-Inf"}],
        "demand_forecast":[{"bucket_date":"today"},{"bucket_date":"12/20/2026"},{"bucket_date":"2026-1-01"},{"bucket_date":"2026-02-30"},{"bucket_date":"infinity"}],
        "sales_order":[{"number":"DEMO-SO1","issued_at":"now"},{"number":"DEMO-SO2","issued_at":"-infinity"},{"number":"A","issued_at":"2026-02-01T12:00:00"},{"number":"B","issued_at":"2026/02/01 12:00:00Z"}],
        "sales_order_line":[{"number":"DEMO-SO1-1","item":"missing"}]
    }),422).await?;
    let errors = result["errors"].as_array().context("row errors")?;
    for (table, field, count, format) in [
        ("sales_order_line", "item", 1, "Unknown"),
        ("item", "weight", 3, "finite"),
        ("demand_forecast", "bucket_date", 5, "YYYY-MM-DD"),
        ("sales_order", "issued_at", 4, "offset"),
    ] {
        for row in 0..count {
            assert!(
                errors.iter().any(|e| e["table"] == table
                    && e["row"] == row
                    && e["field"] == field
                    && e["message"].as_str().is_some_and(|s| s.contains(format))),
                "{table}.{field} row {row}: {result}"
            );
        }
    }
    let counts = send(
        &pool,
        json!({"sales_order":[{"number":"DEMO-SO1","issued_at":"2026-01-05 02:00:00+02:00"}]}),
        200,
    )
    .await?;
    assert_eq!(counts["sales_order"]["updated"], 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_quantity_check_names_the_field(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let result = send(
        &pool,
        json!({"sales_order_line":[{"number":"DEMO-SO2-1","ordered_quantity":"-1"}]}),
        422,
    )
    .await?;
    assert_eq!(result["errors"][0]["field"], "ordered_quantity");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_existing_sources_with_the_same_key_block_the_update(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    sqlx::query(
        "INSERT INTO item_source(id,item_id,site_location_id,source_type,vendor_id,priority)
        SELECT uuidv7(),item_id,site_location_id,source_type,vendor_id,2 FROM item_source
        WHERE item_id=(SELECT id FROM item WHERE number='BEARING')",
    )
    .execute(&pool)
    .await?;
    let result = send(&pool,json!({"item_source":[
        {"item":"BEARING","site_location":"PLANT","source_type":"buy","vendor":"DEMO-V","lead_time_days":7}
    ]}),422).await?;
    let error = &result["errors"][0];
    assert_eq!(error["table"], "item_source");
    assert_eq!(error["row"], 0);
    assert!(
        error["message"]
            .as_str()
            .context("message")?
            .contains("more than one")
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_group_found_by_work_center_can_replace_and_clear_members(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let center = json!({"site_location":"PLANT","number":"ASSY"});
    send(&pool,json!({
        "shift_calendar":[{"code":"A","name":"Day"}],
        "sched_resource_group":[{"site_location":"PLANT","code":"G","work_center":center,"name":"Group"}],
        "sched_resource":[{"site_location":"PLANT","code":"R","name":"One","resource_type":"other","shift_calendar":"A"}]
    }),200).await?;
    let member = json!({"resource":{"site_location":"PLANT","code":"R"}});
    for (members, action) in [(json!([member]), "inserted"), (json!([]), "deleted")] {
        let counts=send(&pool,json!({"sched_resource_group":[{"work_center":center,"sched_resource_group_member":members}]}),200).await?;
        assert_eq!(counts["sched_resource_group_member"][action], 1);
    }
    let errors=send(&pool,json!({"sched_resource_group":[{"work_center":{"site_location":"PLANT","number":"missing"},"sched_resource_group_member":[]}]}),422).await?;
    assert_eq!(errors["errors"][0]["field"], "work_center");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn transaction_conflicts_ask_for_another_request(pool: PgPool) -> Result<()> {
    sqlx::raw_sql(
        "CREATE FUNCTION conflict() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'conflict' USING ERRCODE = NEW.number; END $$;
        CREATE TRIGGER conflict BEFORE INSERT ON employee FOR EACH ROW EXECUTE FUNCTION conflict()",
    )
    .execute(&pool)
    .await?;
    for code in ["40P01", "40001"] {
        let result = send(&pool, json!({"employee":[{"number":code}]}), 409).await?;
        assert_eq!(result["code"], "conflict");
        assert!(
            result["message"]
                .as_str()
                .context("message")?
                .contains("Send the request again")
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_oversized_index_entry_names_the_row_and_field(pool: PgPool) -> Result<()> {
    let long: String =
        sqlx::query_scalar("SELECT string_agg(md5(i::text),'') FROM generate_series(1,400) i")
            .fetch_one(&pool)
            .await?;
    for number in [&long[..], &long[..6000]] {
        let result = send(
            &pool,
            json!({"employee":[{"number":"A"},{"number":number}]}),
            422,
        )
        .await?;
        let error = &result["errors"][0];
        assert_eq!(error["table"], "employee");
        assert_eq!(error["row"], 1);
        assert_eq!(error["field"], "number");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn timezone_requires_an_object(pool: PgPool) -> Result<()> {
    let response = common::request(
        &pool,
        "PUT",
        "/api/setting/timezone",
        "application/json",
        br#"["Europe/London"]"#,
    )
    .await?;
    assert_eq!(response.status, 400);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT timezone FROM system_setting")
            .fetch_one(&pool)
            .await?,
        "UTC"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn json_strings_cannot_contain_a_null_character(pool: PgPool) -> Result<()> {
    let response = common::request(
        &pool,
        "PUT",
        "/api/setting/timezone",
        "application/json",
        br#"{"timezone":"UTC\u0000"}"#,
    )
    .await?;
    assert_eq!(response.status, 400);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT timezone FROM system_setting")
            .fetch_one(&pool)
            .await?,
        "UTC"
    );
    send(&pool, json!({"employee":[{"number":"A\0"}]}), 400).await?;
    send(&pool, json!({"employee":[{"number":r"A\u0000"}]}), 200).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn new_shifts_can_use_the_times_of_removed_shifts(pool: PgPool) -> Result<()> {
    // Exercise both constraints in this test database only.
    sqlx::raw_sql("CREATE UNIQUE INDEX window_start ON shift_calendar_window(shift_calendar_id,weekday,start_time);
        ALTER TABLE shift_calendar_exception ADD CONSTRAINT no_overlap
        EXCLUDE USING gist (tstzrange(start_at,end_at) WITH &&)")
        .execute(&pool).await?;
    let mut doc = json!({
        "shift_calendar":[{"code":"A","name":"Day"}],
        "shift_calendar_window":[{"shift_calendar":"A","weekday":1,"start_time":"08:00","end_time":"12:00"}],
        "shift_calendar_exception":[{"shift_calendar":"A","start_at":"2026-01-01T08:00:00Z","end_at":"2026-01-01T09:00:00Z","available":false}]
    });
    send(&pool, doc.clone(), 200).await?;
    doc["shift_calendar_window"][0]["end_time"] = json!("14:00");
    doc["shift_calendar_exception"][0]["start_at"] = json!("2026-01-01T08:30:00Z");
    let counts = send(&pool, doc.clone(), 200).await?;
    for table in ["shift_calendar_window", "shift_calendar_exception"] {
        assert_eq!(counts[table], json!({"inserted":1,"updated":0,"deleted":1}));
    }
    let again = send(&pool, doc, 200).await?;
    for table in ["shift_calendar_window", "shift_calendar_exception"] {
        assert_eq!(again[table], json!({"inserted":0,"updated":0,"deleted":0}));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_value_checks_include_other_rows_and_tables(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let result = send(&pool,json!({
        "sales_order_line":[{"number":"DEMO-SO1-1","ordered_quantity":"-1"},{"number":"DEMO-SO2-1","ordered_quantity":"-2"}],
        "purchase_order_line":[{"number":"DEMO-PO-1","ordered_quantity":"-1"}]
    }),422).await?;
    let errors = result["errors"].as_array().context("errors")?;
    for (table, row) in [
        ("sales_order_line", 0),
        ("sales_order_line", 1),
        ("purchase_order_line", 0),
    ] {
        assert!(
            errors.iter().any(|e| e["table"] == table
                && e["row"] == row
                && e["field"] == "ordered_quantity"),
            "{result}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_bad_number_does_not_hide_a_failed_quantity_check(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    let result = send(
        &pool,
        json!({
            "sales_order_line":[
                {"number":"DEMO-SO1-1","ordered_quantity":"NaN"},
                {"number":"DEMO-SO2-1","ordered_quantity":"-1"}
            ]
        }),
        422,
    )
    .await?;
    let errors = result["errors"].as_array().context("errors")?;
    for row in [0, 1] {
        assert!(
            errors
                .iter()
                .any(|e| e["row"] == row && e["field"] == "ordered_quantity"),
            "{result}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firm_line_refuses_a_new_promise(pool: PgPool) -> Result<()> {
    send(&pool, demo()?, 200).await?;
    sqlx::query("UPDATE sales_order_line SET firmed_at=now() WHERE number='DEMO-SO1-1'")
        .execute(&pool)
        .await?;
    let result = send(&pool,json!({"sales_order_line":[{"sales_order":"DEMO-SO1","line_number":1,"promised_at":"2026-01-09T00:00Z"}]}),422).await?;
    let message = result["errors"][0]["message"].as_str().context("message")?;
    assert!(
        message.contains("DEMO-SO1") && message.contains("line 1"),
        "{message}"
    );
    send(&pool, demo()?, 200).await?;
    for change in [
        json!({"item":"ROTOR"}),
        json!({"ordered_quantity":3,"firmed_at":null}),
        json!({"promised_at":null}),
    ] {
        let mut row = change;
        row["number"] = json!("DEMO-SO1-1");
        let error = send(&pool, json!({"sales_order_line":[row]}), 422).await?;
        assert!(
            error["errors"][0]["message"]
                .as_str()
                .context("message")?
                .contains("DEMO-SO1, line 1")
        );
    }
    send(
        &pool,
        json!({"sales_order_line":[{"number":"DEMO-SO1-1","status":"closed"}]}),
        200,
    )
    .await?;
    let unchanged:bool=sqlx::query_scalar("SELECT firmed_at IS NOT NULL AND promised_at='2026-01-08T00:00Z' AND ordered_quantity=2 FROM sales_order_line WHERE number='DEMO-SO1-1'").fetch_one(&pool).await?;
    assert!(unchanged);
    Ok(())
}
