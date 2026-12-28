//! Reads of the explanation of a schedule, compared with the summary.

mod common;
#[path = "../../wamn-sched/tests/common/mod.rs"]
mod fixture;

use anyhow::{Context, Result};
use fixture::explained::Example;
use fixture::mrp::planning::Policy;
use fixture::{Fixture, SchedFixture, at, snapshot_at};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use wamn_sched::{RunOptions, RunType, run};

const TABLES: [&str; 6] = [
    "sched_start_reason",
    "sched_gap",
    "sched_center_day",
    "sched_sale",
    "sched_holder",
    "sched_holder_sale",
];
const TABLE: &str = "/api/scheduling/table";
const PATH: &str = "/api/scheduling/path";

async fn get(pool: &PgPool, path: &str) -> Result<Value> {
    let response = common::request(pool, "GET", path, "", b"").await?;
    assert_eq!(response.status, 200, "{path} {}", response.body);
    assert_eq!(response.content_type, "application/json");
    Ok(serde_json::from_str(&response.body)?)
}

/// Compares the stored sales with the summary of the same run and returns the summary.
async fn check_sales(pool: &PgPool, id: Uuid) -> Result<Value> {
    let summary = get(pool, &format!("/api/scheduling/summary?run={id}")).await?;
    let lines = summary["sales_lines"].clone();
    let table = get(pool, &format!("{TABLE}/sched_sale?run={id}&limit=1000")).await?;
    let rows = table["rows"].as_array().context("Missing rows")?;
    let days: Vec<i64> = rows
        .iter()
        .filter_map(|row| row["late_days"].as_i64().filter(|days| *days > 0))
        .collect();
    let scheduled = rows.iter().filter(|r| r["status"] == "scheduled").count();
    assert_eq!(lines["evaluated"], json!(scheduled), "{table}");
    assert_eq!(
        lines["unscheduled"],
        json!(rows.len() - scheduled),
        "{table}"
    );
    assert_eq!(lines["late"], json!(days.len()), "{table}");
    assert_eq!(lines["max_days_late"], json!(days.iter().max()), "{table}");
    if let Some(average) = lines["average_days_late"].as_f64() {
        let total: i64 = days.iter().sum();
        assert!(
            (average * days.len() as f64 - total as f64).abs() < 1e-6,
            "{table}"
        );
    }
    Ok(lines)
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_table_has_pages_filters_groups_and_a_file(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    let mut options = example.options();
    options.extract.supply_links = Some(sched_core::shared::SupplyLinks::Fixed);
    let id = run(&pool, &options).await?.run_id;
    let whole = get(&pool, "/api/scheduling").await?;
    for table in TABLES {
        assert!(whole.get(table).is_none(), "the whole read returns {table}");
        let page = get(&pool, &format!("{TABLE}/{table}?run={id}")).await?;
        let stored: i64 =
            sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&pool)
                .await?;
        assert_eq!(page["total"], json!(stored), "{table}");
        // Without a run ID, the published schedule answers.
        assert_eq!(get(&pool, &format!("{TABLE}/{table}")).await?, page);
        let path = format!("/api/scheduling/export/{table}?run={id}");
        let file = common::request(&pool, "GET", &path, "", b"").await?;
        assert_eq!(file.status, 200, "{table}: {}", file.body);
        assert_eq!(
            file.body.lines().count(),
            usize::try_from(stored)? + 1,
            "{table}"
        );
    }

    // The questions of section 5.3 of the design.
    let rows = |data: Value| data["rows"].as_array().cloned().unwrap_or_default();
    let groups = rows(
        get(
            &pool,
            &format!("{TABLE}/sched_sale?group_by=status,late_days"),
        )
        .await?,
    );
    let sales: Vec<_> = groups
        .iter()
        .map(|g| (&g["late_days"], &g["count"]))
        .collect();
    assert_eq!(sales, [(&json!(0), &json!(1)), (&json!(1), &json!(2))]);
    let part = "holder_type=part&sort=-late_days";
    let parts = rows(get(&pool, &format!("{TABLE}/sched_holder?{part}")).await?);
    let part = parts.first().context("Missing part")?;
    assert_eq!(
        (&part["late_s"], &part["gap_path_s"]),
        (&json!(100_800), &json!(93_600))
    );
    let pairs = "group_by=holder_id&need_date_to=2026-01-05&sort=-sum_saved_days,-sum_saved_s";
    let pairs = rows(get(&pool, &format!("{TABLE}/sched_holder_sale?{pairs}")).await?);
    assert_eq!(
        (&pairs[0]["sum_saved_s"], &pairs[0]["count"]),
        (&json!("43200"), &json!(2))
    );
    let centers = "holder_type=work_center&sort=-late_days";
    let centers = rows(get(&pool, &format!("{TABLE}/sched_holder?{centers}")).await?);
    assert_eq!((centers.len(), &centers[0]["late_days"]), (3, &json!(1)));
    let gaps = "group_by=reason&before_late_sale=true";
    let gaps = rows(get(&pool, &format!("{TABLE}/sched_gap?{gaps}")).await?);
    let gaps: Vec<_> = gaps
        .iter()
        .map(|g| (&g["reason"], &g["sum_open_s"]))
        .collect();
    assert_eq!(
        gaps,
        [
            (&json!("part"), &json!("21600")),
            (&json!("supplying_order"), &json!("72000"))
        ]
    );
    let waits = rows(
        get(
            &pool,
            &format!("{TABLE}/sched_start_reason?group_by=reason"),
        )
        .await?,
    );
    let station = waits.iter().find(|g| g["reason"] == "station");
    let station = station.context("Missing group")?;
    assert_eq!(
        (&station["sum_wait_s"], &station["sum_gain_s"]),
        (&json!("21600"), &json!("21600"))
    );
    let sorted = rows(
        get(
            &pool,
            &format!("{TABLE}/sched_start_reason?sort=-item.number"),
        )
        .await?,
    );
    let last = sorted.first().context("Missing operation")?;
    let path = format!(
        "{TABLE}/sched_start_reason?operation_schedule_id={}",
        last["id"].as_str().unwrap_or_default()
    );
    assert_eq!(
        rows(get(&pool, &path).await?).as_slice(),
        std::slice::from_ref(last)
    );
    assert_eq!(last["reason"], "station");
    assert_eq!(last["ready_at"], "2026-01-06T14:00:00.000000Z");
    let path = "/api/scheduling/export/sched_holder?columns=order.durable_key,resource.code,late_days&holder_type=operation&sort=-late_days";
    let file = common::request(&pool, "GET", path, "", b"").await?.body;
    let line = file.lines().nth(1).context("Missing row")?;
    assert!(
        line.starts_with("planned:test-P/") && line.ends_with(",M1,2"),
        "{line}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_files_name_customers_items_and_the_site_of_a_work_center(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    sqlx::raw_sql(
        "UPDATE customer SET name = 'Harbor'; UPDATE item SET name = 'name of ' || number;",
    )
    .execute(&pool)
    .await?;
    run(&pool, &example.options()).await?;
    let (item, site) = ("name of test-", "test-site");
    for (table, names, filter, expected) in [
        (
            "sched_sale",
            "customer.name,item.name",
            "&sort=item.number",
            format!("Harbor,{item}S1"),
        ),
        (
            "sched_holder_sale",
            "customer.name,item.name",
            "",
            "Harbor,".to_owned(),
        ),
        (
            "sched_holder",
            "item.name,work_center_site.number",
            "&holder_type=part",
            format!("{item}X,"),
        ),
        (
            "sched_holder",
            "item.name,work_center_site.number",
            "&holder_type=work_center",
            format!(",{site}"),
        ),
        (
            "sched_center_day",
            "resource.code,work_center_site.number",
            "&sort=resource.code",
            format!("M0,{site}"),
        ),
        (
            "sched_gap",
            "next_item.name,work_center_site.number",
            "&reason=part",
            format!("{item}P,{site}"),
        ),
        (
            "sched_start_reason",
            "item.name,holder_item.name",
            "&reason=part",
            format!("{item}P,{item}X"),
        ),
    ] {
        let path = format!("/api/scheduling/export/{table}?");
        let selected = format!("{path}columns={names}{filter}");
        let file = common::request(&pool, "GET", &selected, "", b"").await?;
        assert_eq!(file.status, 200, "{table}: {}", file.body);
        let line = file.body.lines().nth(1).context("Missing row")?;
        assert!(line.starts_with(&expected), "{table}: {line}");
        // A file without a list of columns has them too.
        let all = common::request(&pool, "GET", &path, "", b"").await?.body;
        let header: Vec<_> = all
            .lines()
            .next()
            .context("Missing header")?
            .split(',')
            .collect();
        assert!(
            names.split(',').all(|name| header.contains(&name)),
            "{table}: {header:?}"
        );
    }
    Ok(())
}

async fn status(pool: &PgPool, path: &str) -> Result<u16> {
    Ok(common::request(pool, "GET", path, "", b"").await?.status)
}

/// ID of the row of a sales line in a schedule.
async fn sale_row(pool: &PgPool, run: Uuid, line: Uuid) -> Result<Uuid> {
    let sql = "SELECT id FROM sched_sale WHERE sched_run_id = $1 AND sales_order_line_id = $2";
    Ok(sqlx::query_scalar(sql)
        .bind(run)
        .bind(line)
        .fetch_one(pool)
        .await?)
}

/// Item number of an operation schedule or of a part in the example.
async fn item_of(pool: &PgPool, id: &Value) -> Result<String> {
    Ok(sqlx::query_scalar(
        "SELECT split_part(number, '-', 2) FROM item WHERE id = coalesce(
             (SELECT o.item_id FROM sched_operation_schedule s JOIN sched_order o ON o.id = s.sched_order_id
              WHERE s.id = $1::uuid), $1::uuid)",
    )
    .bind(id.as_str())
    .fetch_one(pool)
    .await?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_path_of_a_sale_goes_back_to_the_part(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    let id = run(&pool, &example.options()).await?.run_id;
    let sale = sale_row(&pool, id, example.lines[1]).await?;
    let answer = get(&pool, &format!("{PATH}?run={id}&sale={sale}")).await?;
    assert_eq!(
        (&answer["sale"], &answer["complete"]),
        (&json!(sale.to_string()), &json!(true))
    );
    let mut steps = answer["steps"].as_array().context("Missing steps")?.clone();
    let mut items = Vec::new();
    for step in &mut steps {
        items.push(item_of(&pool, &step["id"]).await?);
        step.as_object_mut()
            .context("Expected an object")?
            .remove("id");
    }
    assert_eq!(items, ["S2", "Q", "P", "X"]);
    let time = |day: i32, hour: i32| format!("2026-01-0{}T{hour:02}:00:00.000000Z", 5 + day);
    assert_eq!(
        json!(steps),
        json!([
            {"position":1,"type":"operation","reason":"supplying_order","own":true,
             "start_at":time(1, 14),"end_at":time(1, 18),"wait_s":0,"holder_due_later":false},
            {"position":2,"type":"operation","reason":"station","own":true,
             "start_at":time(1, 6),"end_at":time(1, 14),"wait_s":7200,"holder_due_later":false},
            {"position":3,"type":"operation","reason":"part","own":false,
             "start_at":time(0, 12),"end_at":time(0, 22),"wait_s":0,"holder_due_later":false},
            {"position":4,"type":"part","reason":null,"own":false,
             "start_at":null,"end_at":time(0, 12),"wait_s":null,"holder_due_later":null}
        ])
    );
    // The published schedule answers without a run, also for a sale on time.
    let sale = sale_row(&pool, id, example.lines[2]).await?;
    let answer = get(&pool, &format!("{PATH}?sale={sale}")).await?;
    assert_eq!(answer["steps"].as_array().map(Vec::len), Some(5));

    for (query, expected) in [
        ("".to_owned(), 400),
        ("?sale=1".into(), 400),
        (format!("?sale={sale}&other=1"), 400),
        (format!("?sale={sale}&run=1"), 400),
        (format!("?sale={}", Uuid::nil()), 404),
        (format!("?sale={sale}&run={}", Uuid::nil()), 404),
    ] {
        assert_eq!(
            status(&pool, &format!("{PATH}{query}")).await?,
            expected,
            "{query}"
        );
    }
    let mut options = example.options();
    options.run_type = RunType::Simulation;
    options.extract.capacity_mode = sched_core::CapacityMode::Infinite;
    let infinite = run(&pool, &options).await?.run_id;
    let path = format!("{PATH}?sale={sale}&run={infinite}");
    let answer = common::request(&pool, "GET", &path, "", b"").await?;
    assert_eq!(answer.status, 409);
    assert!(answer.body.contains("no explanation"), "{}", answer.body);
    let running: Uuid = sqlx::query_scalar(
        "INSERT INTO sched_run SELECT (jsonb_populate_record(r, jsonb_build_object(
             'id', uuidv7(), 'status', 'running', 'completed_at', NULL))).* FROM sched_run r WHERE id = $1
         RETURNING id",
    )
    .bind(infinite)
    .fetch_one(&pool)
    .await?;
    let path = format!("{PATH}?sale={sale}&run={running}");
    assert_eq!(status(&pool, &path).await?, 409);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_path_of_a_sale_without_a_date_ends_at_the_missing_part(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    // MRP does not know the date of the part any more.
    sqlx::query("UPDATE purchase_order_line SET requested_at = NULL, promised_at = NULL")
        .execute(&pool)
        .await?;
    // So it plans no other purchase either.
    sqlx::query(
        "UPDATE item_planning_policy SET requires_engineering_def = true
         WHERE item_id = (SELECT id FROM item WHERE number = 'test-X')",
    )
    .execute(&pool)
    .await?;
    let mut options = example.options();
    options.extract.mrp_run_id = Some(plan(&pool).await?);
    let shared = run(&pool, &options).await?.run_id;
    let sale = sale_row(&pool, shared, example.lines[0]).await?;
    let path = get(&pool, &format!("{PATH}?sale={sale}")).await?;
    assert_eq!(path["steps"][0]["reason"], "material_unavailable");
    assert_eq!(path["steps"][1]["type"], "part");
    options.extract.supply_links = Some(sched_core::shared::SupplyLinks::Fixed);
    let id = run(&pool, &options).await?.run_id;
    let sale = sale_row(&pool, id, example.lines[0]).await?;
    let answer = get(&pool, &format!("{PATH}?sale={sale}")).await?;
    let steps = answer["steps"].as_array().context("Missing steps")?;
    let steps: Vec<_> = steps
        .iter()
        .map(|s| (&s["type"], &s["reason"], &s["own"]))
        .collect();
    let own = json!(true);
    assert_eq!(
        steps,
        [
            (&json!("operation"), &json!("predecessor_unscheduled"), &own),
            (&json!("operation"), &json!("material_unavailable"), &own),
            (&json!("part"), &Value::Null, &own),
        ]
    );
    for step in answer["steps"].as_array().into_iter().flatten() {
        for field in ["start_at", "end_at", "wait_s", "holder_due_later"] {
            assert!(step[field].is_null(), "{step}");
        }
    }
    let part = get(&pool, &format!("{TABLE}/sched_holder?holder_type=part")).await?;
    let part = &part["rows"][0];
    // S1 needs P. Without the part there is no date for its sale.
    assert_eq!(
        (&part["unscheduled_sales"], &part["late_sales"]),
        (&json!(1), &json!(0))
    );
    let pairs = get(
        &pool,
        &format!(
            "{TABLE}/sched_holder_sale?holder_id={}",
            part["id"].as_str().unwrap_or_default()
        ),
    )
    .await?;
    assert_eq!(
        (&pairs["total"], &pairs["rows"][0]["late_s"]),
        (&json!(1), &Value::Null)
    );
    assert_eq!(pairs["rows"][0]["saved_s"], Value::Null);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_path_has_at_most_1000_steps(pool: PgPool) -> Result<()> {
    let example = Example::new(&pool).await?;
    let id = run(&pool, &example.options()).await?.run_id;
    for (count, complete) in [(1000, true), (1001, false)] {
        // One order with a long route, in a copy of the run.
        let copy: Uuid = sqlx::query_scalar(
            "INSERT INTO sched_run SELECT (jsonb_populate_record(r, jsonb_build_object(
                 'id', uuidv7(), 'status', 'running', 'simulation', true, 'completed_at', NULL))).*
             FROM sched_run r WHERE id = $1 RETURNING id",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO sched_order SELECT (jsonb_populate_record(o, jsonb_build_object(
                 'id', uuidv7(), 'sched_run_id', $2))).*
             FROM sched_order o WHERE sched_run_id = $1 ORDER BY id LIMIT 1",
        )
        .bind(id)
        .bind(copy)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO sched_operation_schedule
                 (id, sched_run_id, sched_order_id, line_number, bom_operation_id, status, status_reason)
             SELECT uuidv7(), o.sched_run_id, o.id, n, (SELECT min(id::text)::uuid FROM bom_operation),
                    'unscheduled', 'predecessor_unscheduled'
             FROM sched_order o, generate_series(1, $2) n WHERE o.sched_run_id = $1",
        )
        .bind(copy)
        .bind(count)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO sched_start_reason
                 (sched_run_id, id, operation_schedule_id, reason, holder_operation_id, late_sale)
             SELECT s.sched_run_id, s.id, s.id, 'predecessor_unscheduled', h.id, false
             FROM sched_operation_schedule s LEFT JOIN sched_operation_schedule h
                  ON (h.sched_run_id, h.line_number) = (s.sched_run_id, s.line_number - 1)
             WHERE s.sched_run_id = $1",
        )
        .bind(copy)
        .execute(&pool)
        .await?;
        let sale: Uuid = sqlx::query_scalar(
            "INSERT INTO sched_sale
                 (sched_run_id, id, sales_order_line_id, sales_order_id, customer_id, item_id,
                  site_location_id, need_date, status, reason, last_operation_id)
             SELECT $2, uuidv7(), sales_order_line_id, sales_order_id, customer_id, item_id,
                    site_location_id, need_date, 'unscheduled', 'predecessor_unscheduled',
                    (SELECT id FROM sched_operation_schedule WHERE sched_run_id = $2 AND line_number = $3)
             FROM sched_sale WHERE sched_run_id = $1 LIMIT 1 RETURNING id",
        )
        .bind(id)
        .bind(copy)
        .bind(count)
        .fetch_one(&pool)
        .await?;
        sqlx::query("UPDATE sched_run SET status = 'completed' WHERE id = $1")
            .bind(copy)
            .execute(&pool)
            .await?;
        let answer = get(&pool, &format!("{PATH}?run={copy}&sale={sale}")).await?;
        assert_eq!(answer["complete"], json!(complete));
        assert_eq!(answer["steps"].as_array().map(Vec::len), Some(1000));
        assert_eq!(answer["steps"][999]["position"], json!(1000));
    }
    Ok(())
}

/// Published MRP run of the present data.
async fn plan(pool: &PgPool) -> Result<Uuid> {
    let options = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(snapshot_at()),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    Ok(wamn_mrp::run(pool, &options).await?.run_id)
}

fn options(f: &Fixture, mrp_run: Uuid) -> RunOptions {
    RunOptions {
        run_type: RunType::Simulation,
        extract: wamn_sched::ExtractOptions {
            snapshot_at: snapshot_at(),
            horizon_end_at: at(30),
            material_mode: sched_core::MaterialConstraintMode::On,
            mrp_run_id: Some(mrp_run),
            ..SchedFixture { base: f }.options()
        },
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn sales_agree_with_the_summary_through_firming_and_conversion(pool: PgPool) -> Result<()> {
    let origin = Fixture::new(pool.clone()).await?;
    let mut dest = origin.clone();
    dest.site = origin.site("dest", origin.site.subsidiary, 127).await?;
    for (f, code) in [(&origin, "west"), (&dest, "east")] {
        let s = SchedFixture { base: f };
        let calendar = s.calendar(code).await?;
        s.exception(calendar, at(0), at(90), true).await?;
        s.resource(code, calendar, "work_center", Some(f.site.work_center))
            .await?;
    }
    let sale = dest.sales_order("sale").await?;
    // Items with production, with a transfer of production, and with two releases.
    let made = dest.item("made").await?;
    let moved = origin.item("moved").await?;
    let bought = dest.item("bought").await?;
    let split = dest.item("split").await?;
    dest.buy(bought, 1).await?;
    for (item, name, f, days) in [
        (made, "made", &dest, 1),
        (moved, "moved", &origin, 1),
        (split, "split", &dest, 1),
    ] {
        f.make(item, f.bom(name, item).await?, days).await?;
    }
    let policy = Policy {
        gr_processing_days: 1,
        ..Policy::default()
    };
    dest.policy(moved, policy).await?;
    dest.transfer(moved, origin.site.id, 2).await?;
    // The first job takes until midnight of its need date, and the second one a second longer.
    sqlx::query("UPDATE bom_operation SET run_rate = NULL")
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO sched_bom_operation_policy (bom_operation_id, fixed_run_s)
         SELECT o.id, CASE i.number WHEN 'test-made' THEN 259200 WHEN 'test-moved' THEN 200000 ELSE 86401 END
         FROM bom_operation o JOIN bom_revision r ON r.id = o.bom_revision_id
         JOIN bom_item b ON b.bom_id = r.bom_id JOIN item i ON i.id = b.item_id",
    )
    .execute(&pool)
    .await?;
    dest.sales_line(sale, 1, made, 1, 0, 2).await?;
    let by_transfer = dest.sales_line(sale, 2, moved, 1, 0, 6).await?;
    dest.sales_line(sale, 3, bought, 1, 0, 6).await?;
    let line = dest.sales_line(sale, 4, split, 2, 0, 9).await?;
    dest.sales_release(line, 1, 1, 3).await?;
    dest.sales_release(line, 2, 1, 9).await?;

    let first = plan(&pool).await?;
    let mut seen = Vec::new();
    for step in ["planned", "firm", "converted", "planned again"] {
        let orders: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type <> 'purchase' ORDER BY id",
        )
        .bind(first)
        .fetch_all(&pool)
        .await?;
        for id in orders {
            match step {
                "firm" => {
                    wamn_mrp::firm_planned_order(&pool, id).await?;
                }
                "converted" => {
                    let firm = wamn_mrp::firm_planned_order(&pool, id).await?;
                    wamn_mrp::convert_firm_planned_order(&pool, firm.id).await?;
                }
                _ => {}
            }
        }
        let mrp_run = if step == "planned again" {
            plan(&pool).await?
        } else {
            first
        };
        let mut options = options(&dest, mrp_run);
        options.extract.snapshot_at = at(0);
        let id = run(&pool, &options).await?.run_id;
        let lines = check_sales(&pool, id).await?;
        // Only the purchased line has no row.
        assert_eq!(lines["evaluated"], 3, "{step}: {lines}");
        let sale = sale_row(&pool, id, by_transfer).await?;
        let answer = get(&pool, &format!("{PATH}?run={id}&sale={sale}")).await?;
        let trip = &answer["steps"][0];
        assert_eq!(
            (&trip["type"], &trip["wait_s"]),
            (&json!("transfer"), &Value::Null),
            "{step}"
        );
        assert!(trip["start_at"].is_string() && trip["end_at"].is_string());
        // A transfer has no order and no item in this table, but its own key.
        let transfers = format!(
            "{TABLE}/sched_start_reason?run={id}&search=transfer:&search_in=transfer.durable_key&sort=-transfer.durable_key"
        );
        let found = get(&pool, &transfers).await?;
        assert_eq!(found["total"], 1, "{step}");
        assert_eq!(found["rows"][0]["sched_transfer_id"], trip["id"]);
        if step == "planned" {
            assert_eq!(trip["reason"], "supplying_order");
            assert_eq!(answer["steps"][1]["type"], "operation");
        }
        seen.push(lines);
    }
    assert!(seen[0]["late"].as_i64() > Some(0), "{seen:?}");
    // An order with invalid data gives no date.
    sqlx::query("UPDATE work_order SET required_completion_at = 'infinity' WHERE item_id = $1")
        .bind(made)
        .execute(&pool)
        .await?;
    let id = run(&pool, &options(&dest, first)).await?.run_id;
    let lines = check_sales(&pool, id).await?;
    assert_eq!(lines["unscheduled"], 1, "{lines}");
    let sale = get(
        &pool,
        &format!("{TABLE}/sched_sale?run={id}&status=unscheduled"),
    )
    .await?;
    let row = &sale["rows"][0];
    assert_eq!(row["reason"], "invalid_data");
    assert!(row["last_order_id"].is_string() && row["last_operation_id"].is_null());
    let path = |row: &Value| {
        let sale = row["id"].as_str().unwrap_or_default().to_owned();
        format!("{PATH}?run={id}&sale={sale}")
    };
    let answer = get(&pool, &path(row)).await?;
    let step = json!({"position":1,"type":"order","id":row["last_order_id"],"reason":null,"own":true,
        "start_at":null,"end_at":null,"wait_s":null,"holder_due_later":null});
    assert_eq!(
        (&answer["steps"], &answer["complete"]),
        (&json!([step]), &json!(true))
    );
    let holders =
        format!("{TABLE}/sched_holder?run={id}&holder_type=order&sort=-unscheduled_sales");
    let holder = &get(&pool, &holders).await?["rows"][0];
    assert_eq!(
        (&holder["sched_order_id"], &holder["unscheduled_sales"]),
        (&row["last_order_id"], &json!(1))
    );
    // A closed order is not in the schedule at all.
    sqlx::query(
        "UPDATE work_order SET status_id = (SELECT id FROM work_order_status WHERE code = 'closed')
         WHERE item_id = $1",
    )
    .bind(made)
    .execute(&pool)
    .await?;
    let id = run(&pool, &options(&dest, first)).await?.run_id;
    check_sales(&pool, id).await?;
    let sale = get(
        &pool,
        &format!("{TABLE}/sched_sale?run={id}&status=unscheduled"),
    )
    .await?;
    let row = &sale["rows"][0];
    assert_eq!(row["reason"], "not_in_schedule");
    assert!(row["last_order_id"].is_null());
    let sale = row["id"].as_str().unwrap_or_default();
    let answer = get(&pool, &format!("{PATH}?run={id}&sale={sale}")).await?;
    assert_eq!(answer, json!({"sale":sale,"complete":true,"steps":[]}));
    Ok(())
}
