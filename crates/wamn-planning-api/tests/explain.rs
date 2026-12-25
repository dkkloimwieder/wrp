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
    let id = run(&pool, &example.options()).await?.run_id;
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
    dest.sales_line(sale, 2, moved, 1, 0, 6).await?;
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
    Ok(())
}
