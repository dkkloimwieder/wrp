//! Transfers of the small demo in the run response, the table and the export.

use super::*;

const TABLE: &str = "/api/scheduling/table/sched_transfer";

/// Both machines work eight hours on Mondays, so the pumps are late for their transfer.
async fn late_pumps(pool: &PgPool) -> Result<Value> {
    demo(pool).await?;
    let resources = ["ASSY", "MACH"].map(|center| {
        json!({
            "site_location":"PLANT", "code":center, "name":center, "resource_type":"work_center",
            "work_center":{"site_location":"PLANT","number":center}, "shift_calendar":"DAY"
        })
    });
    post(pool, "/api/import", json!({
        "shift_calendar":[{"code":"DAY","name":"Day shift"}],
        "shift_calendar_window":[{"shift_calendar":"DAY","weekday":0,"start_time":"08:00","end_time":"16:00"}],
        "sched_resource":resources,
        "sched_bom_operation_policy":[
            {"bom_operation":"BOM-PUMP-PLANT-A-10","fixed_run_s":600},
            {"bom_operation":"BOM-ROTOR-PLANT-A-10","fixed_run_s":600}
        ]
    }), 200).await?;
    plan(pool).await?;
    post(pool, SCHEDULE, json!({"snapshot_at": SNAPSHOT}), 200).await
}

async fn total(pool: &PgPool, query: &str) -> Result<Value> {
    Ok(get(pool, &format!("{TABLE}?{query}")).await?["total"].clone())
}

async fn numbers(pool: &PgPool) -> Result<String> {
    let columns = "item.number,src_site_location.number,dst_site_location.number,transfer_order.number,transfer_order_line.number";
    let path = format!("/api/scheduling/export/sched_transfer?columns={columns}");
    let file = common::request(pool, "GET", &path, "", b"").await?;
    assert_eq!(file.status, 200, "{}", file.body);
    let row = file.body.lines().nth(1).context("No exported row")?;
    Ok(row.to_owned())
}

#[sqlx::test(migrations = "../../migrations")]
async fn transfers_can_be_filtered_sorted_searched_and_exported(pool: PgPool) -> Result<()> {
    let run = late_pumps(&pool).await?;
    assert_eq!(run["counts"]["transfers"], 1);
    assert_eq!(run["counts"]["late_transfers"], 1);
    let whole = get(&pool, "/api/scheduling").await?;
    let page = get(&pool, TABLE).await?;
    assert_eq!(page["rows"], whole["sched_transfer"]);
    let row = &page["rows"][0];
    assert_eq!(row["planned_dispatch_at"], "2026-01-17T00:00:00.000000Z");
    assert_eq!(row["dispatch_at"], "2026-01-19T08:10:00.000000Z");
    assert_eq!(row["arrival_at"], "2026-01-21T08:10:00.000000Z");
    assert_eq!(row["late_s"], 2 * 86_400 + 8 * 3600 + 600);
    assert_eq!(row["qty"], "10");

    let field = |name: &str| row[name].as_str().context("No identifier");
    let (item, src, dst) = (
        field("item_id")?,
        field("src_site_location_id")?,
        field("dst_site_location_id")?,
    );
    let run_id = run["run_id"].as_str().context("No run")?;
    for (query, expected) in [
        (
            format!(
                "run={run_id}&item_id={item}&src_site_location_id={src}&dst_site_location_id={dst}&status=scheduled"
            ),
            1,
        ),
        (format!("src_site_location_id={dst}"), 0),
        (format!("dst_site_location_id={src}"), 0),
        ("status=unscheduled".into(), 0),
        ("late_s_from=1".into(), 1),
        ("search=pum&search_in=item.number".into(), 1),
        (
            "search=dc&search_in=src_site_location.number,dst_site_location.number".into(),
            1,
        ),
        ("search=dc&search_in=src_site_location.number".into(), 0),
        ("search=planned_transfer&search_in=durable_key".into(), 1),
    ] {
        assert_eq!(total(&pool, &query).await?, expected, "{query}");
    }
    for sort in [
        "dispatch_at",
        "-arrival_at",
        "-late_s",
        "item.number",
        "src_site_location.number",
        "dst_site_location.number",
        "transfer_order.number",
        "transfer_order_line.number",
    ] {
        assert_eq!(total(&pool, &format!("sort={sort}")).await?, 1, "{sort}");
    }

    let path = format!(
        "/api/scheduling/table/sched_exception_message?sched_transfer_id={}",
        field("id")?
    );
    let messages = get(&pool, &path).await?;
    let types: Vec<_> = rows(&messages, "rows")?
        .iter()
        .map(|m| {
            assert_eq!(m["sched_order_id"], Value::Null);
            m["exception_type"].clone()
        })
        .collect();
    assert!(types.contains(&json!("late_finish")), "{types:?}");
    assert_eq!(numbers(&pool).await?, "PUMP,PLANT,DC,,");

    // After conversion the row names the transfer order.
    let id = field("planned_order_id")?;
    let claim = post(&pool, &firm(id), json!({}), 200).await?;
    let id = claim["id"].as_str().context("No firm order")?;
    post(&pool, &convert(id), json!({}), 200).await?;
    let again = post(&pool, SCHEDULE, json!({"snapshot_at": SNAPSHOT}), 200).await?;
    assert_eq!(again["counts"], run["counts"]);
    assert_eq!(
        numbers(&pool).await?,
        format!("PUMP,PLANT,DC,TO-{id},TO-{id}-1")
    );

    // With fail_fast, a transfer with bad data is an error of the caller.
    sqlx::query("UPDATE transfer_order SET delivery_at = dispatch_at - interval '1 day'")
        .execute(&pool)
        .await?;
    let body = json!({"snapshot_at": SNAPSHOT, "fail_fast": true});
    let error = post(&pool, SCHEDULE, body, 422).await?;
    let message = error["message"].as_str().context("No message")?;
    assert!(
        message.contains(&format!("transfer:TO-{id}-1")),
        "{message}"
    );
    let ejected = post(&pool, SCHEDULE, json!({"snapshot_at": SNAPSHOT}), 200).await?;
    assert_eq!(ejected["counts"]["transfers"], 1);
    assert_eq!(ejected["counts"]["late_transfers"], 0);
    assert_eq!(total(&pool, "status_reason=invalid_data").await?, 1);
    Ok(())
}
