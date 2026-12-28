use super::{MRP, SNAPSHOT, call, common, get, plan, post, rows};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;

const SETTING: &str = "/api/setting/capacity";
const FIRM: &str = "/api/mrp/planned-order/firm";

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_setting_limits_and_run_override(pool: PgPool) -> Result<()> {
    for limit in [json!(1), json!(100), json!("87.25")] {
        let body = json!({"plan_capacity":true,"capacity_limit_pct":limit,"supply_links":"fixed"});
        let response = call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, 200).await?;
        assert_eq!(response["plan_capacity"], true);
        assert_eq!(response["supply_links"], "fixed");
    }
    for limit in ["0.99", "100.01"] {
        let body = json!({"plan_capacity":false,"capacity_limit_pct":limit});
        call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, 422).await?;
    }
    let setting = &get(&pool, "/api/catalog").await?["system_setting"][0];
    assert_eq!(setting["plan_capacity"], true);
    assert_eq!(setting["supply_links"], "fixed");
    assert_eq!(setting["capacity_limit_pct"], "87.25");
    let on = plan(&pool).await?;
    assert_eq!(on["plan_capacity"], true);
    assert_eq!(on["capacity_limit_pct"], "87.25");
    let off = post(
        &pool,
        MRP,
        json!({"snapshot_at":SNAPSHOT,"plan_capacity":false}),
        200,
    )
    .await?;
    assert_eq!(off["plan_capacity"], false);
    assert_eq!(off.get("capacity_limit_pct"), Some(&Value::Null));
    let run = get(
        &pool,
        &format!(
            "/api/mrp/table/mrp_run?id={}",
            off["run_id"].as_str().context("run")?
        ),
    )
    .await?;
    assert_eq!(run["rows"][0]["plan_capacity"], false);
    Ok(())
}

async fn catalog(pool: &PgPool) -> Result<()> {
    let mut data: Value = serde_json::from_str(include_str!("../../../../examples/demo.json"))?;
    data["work_center"][0]["capacity_limit_pct"] = json!("85.5");
    data["work_center"][1]["plan_capacity"] = json!(false);
    for op in data["bom_operation"].as_array_mut().context("operations")? {
        op["run_rate"] = json!(60);
    }
    data["shift_calendar"] = json!([{"code":"DAY","name":"Day"}]);
    data["shift_calendar_window"] = Value::Array((0..5).map(|d| {
        json!({"shift_calendar":"DAY","weekday":d,"start_time":"06:00","end_time":"22:00"})
    }).collect());
    data["work_center_shift_calendar"] = json!(["ASSY", "MACH"].map(|number| {
        json!({"work_center":{"site_location":"PLANT","number":number},"shift_calendar":"DAY"})
    }));
    post(pool, "/api/import", data, 200).await?;
    sqlx::query("UPDATE system_setting SET plan_capacity=true")
        .execute(pool)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_import_labels_and_firm_load_scope(pool: PgPool) -> Result<()> {
    catalog(&pool).await?;
    let data = get(&pool, "/api/catalog/table/work_center?sort=number").await?;
    assert_eq!(data["rows"][0]["capacity_limit_pct"], "85.5");
    assert_eq!(data["rows"][1]["plan_capacity"], false);
    let run = plan(&pool).await?;
    post(
        &pool,
        FIRM,
        json!({"run":run["run_id"],"filters":{"order_type":"work"}}),
        200,
    )
    .await?;
    let first = get(&pool, "/api/mrp").await?;
    for table in [
        "mrp_planned_order_load",
        "mrp_capacity_load",
        "mrp_firm_planned_order_load",
    ] {
        let query =
            "search=emb&search_in=work_center.name&work_center.number=ASSY&sort=work_center.name";
        let page = get(&pool, &format!("/api/mrp/table/{table}?{query}")).await?;
        assert_eq!(page["total"], 1);
        let row = &page["rows"][0];
        assert_eq!(row["work_center.name"], "Assembly");
        assert_eq!(row["work_center.number"], "ASSY");
        assert!(rows(&first, table)?.contains(row));
        let csv = common::request(
            &pool,
            "GET",
            &format!("/api/mrp/export/{table}?{query}&columns=work_center.number,work_center.name"),
            "",
            &[],
        )
        .await?;
        assert_eq!(csv.status, 200, "{}", csv.body);
        assert!(csv.body.contains("ASSY,Assembly"));
    }
    post(
        &pool,
        MRP,
        json!({"snapshot_at":SNAPSHOT,"plan_capacity":false}),
        200,
    )
    .await?;
    let next = get(&pool, "/api/mrp").await?;
    assert_eq!(next["mrp_planned_order_load"], json!([]));
    assert_eq!(next["mrp_capacity_load"], json!([]));
    assert_eq!(
        next["mrp_firm_planned_order_load"],
        first["mrp_firm_planned_order_load"]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_firms_commit_each_order_with_its_load(pool: PgPool) -> Result<()> {
    catalog(&pool).await?;
    sqlx::raw_sql(
        "UPDATE item_source SET max_order_qty=1
         WHERE source_type='make' AND item_id=(SELECT id FROM item WHERE number='PUMP');
         UPDATE sales_order_line SET ordered_quantity=1000 WHERE number='DEMO-SO2-1'",
    )
    .execute(&pool)
    .await?;
    let run = plan(&pool).await?;
    let body = json!({"run":run["run_id"],"filters":{"order_type":"work","search_in":"item.number","search":"PUMP"}});
    let start = std::time::Instant::now();
    let result = post(&pool, FIRM, body.clone(), 200).await?;
    eprintln!("Firm 1,000 orders via HTTP took {:?}", start.elapsed());
    assert_eq!(result["done"], 1000);
    let orders: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_firm_planned_order f
         JOIN mrp_planned_order p ON p.mrp_run_id=f.origin_run_id AND p.id=f.origin_planned_order_id
         WHERE (p.mrp_start_date,p.mrp_due_date)=(f.mrp_start_date,f.mrp_due_date)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(orders, 1000);
    let (orders, statements, transactions): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(DISTINCT f.id),count(DISTINCT (l.xmin::text,l.cmin::text)),count(DISTINCT f.xmin::text)
         FROM mrp_firm_planned_order f JOIN mrp_firm_planned_order_load l ON l.firm_planned_order_id=f.id AND l.xmin=f.xmin
         JOIN mrp_planned_order_load p ON p.mrp_run_id=f.origin_run_id AND p.planned_order_id=f.origin_planned_order_id
         AND (p.bom_operation_id,p.work_center_id,p.load_date,p.load_s)=(l.bom_operation_id,l.work_center_id,l.load_date,l.load_s)"
    ).fetch_one(&pool).await?;
    assert_eq!(orders, 1000);
    assert_eq!((statements, transactions), (1000, 1000));
    assert_eq!(post(&pool, FIRM, body, 200).await?["already_done"], 1000);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn zero_capacity_is_a_planning_error(pool: PgPool) -> Result<()> {
    catalog(&pool).await?;
    sqlx::query("DELETE FROM work_center_shift_calendar")
        .execute(&pool)
        .await?;
    let error = post(&pool, MRP, json!({"snapshot_at":SNAPSHOT}), 422).await?;
    assert!(
        error["message"]
            .as_str()
            .context("message")?
            .contains("ASSY")
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_rejects_invalid_decimal_strings_without_updating_settings(
    pool: PgPool,
) -> Result<()> {
    for limit in [
        "abc",
        "",
        "NaN",
        "Infinity",
        "9_0",
        "100.00000000000000000000000000001",
    ] {
        let body = json!({"plan_capacity":true,"capacity_limit_pct":limit});
        call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, 422).await?;
    }
    let setting = &get(&pool, "/api/catalog").await?["system_setting"][0];
    assert_eq!(setting["plan_capacity"], false);
    assert_eq!(setting["capacity_limit_pct"], "90");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_rejects_nondecimal_bases_and_keeps_json_type_errors(pool: PgPool) -> Result<()> {
    for body in [
        json!({"plan_capacity":true,"capacity_limit_pct":null}),
        json!({"plan_capacity":true,"capacity_limit_pct":false}),
        json!({"plan_capacity":"true","capacity_limit_pct":90}),
    ] {
        call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, 400).await?;
    }
    post(&pool, MRP, json!({"plan_capacity":"true"}), 400).await?;
    for limit in ["0x50", "0b1010", "0o120"] {
        let body = json!({"plan_capacity":true,"capacity_limit_pct":limit});
        call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, 422).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_buffer_is_optional_and_reported_by_runs(pool: PgPool) -> Result<()> {
    let mut body = json!({"plan_capacity":true,"capacity_limit_pct":100});
    for (value, expected) in [(None, 0), (Some(3), 3), (None, 3), (Some(0), 0)] {
        if let Some(days) = value {
            body["capacity_buffer_days"] = json!(days);
        } else {
            body.as_object_mut()
                .context("setting")?
                .remove("capacity_buffer_days");
        }
        let response = call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, 200).await?;
        assert_eq!(response["capacity_buffer_days"], expected);
        assert_eq!(
            get(&pool, "/api/catalog").await?["system_setting"][0]["capacity_buffer_days"],
            expected
        );
        assert_eq!(plan(&pool).await?["capacity_buffer_days"], expected);
        let off = post(
            &pool,
            MRP,
            json!({"snapshot_at":SNAPSHOT,"plan_capacity":false}),
            200,
        )
        .await?;
        assert_eq!(off.get("capacity_buffer_days"), Some(&Value::Null));
    }
    body["capacity_buffer_days"] = json!(-1);
    call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, 422).await?;
    Ok(())
}

async fn set_rows(pool: &PgPool, capacity: bool, limit: Value, status: u16) -> Result<Value> {
    let body = json!({"plan_capacity":capacity,"capacity_limit_pct":100,"max_plan_rows":limit});
    call(pool, "PUT", SETTING, &serde_json::to_vec(&body)?, status).await
}

async fn check_failed_run(pool: &PgPool, published: &Value, limit: i64) -> Result<()> {
    let error = post(pool, MRP, json!({"snapshot_at":SNAPSHOT}), 422).await?;
    let message = error["message"].as_str().context("message")?;
    assert!(
        message.contains(&format!("max_plan_rows = {limit}")),
        "{message}"
    );
    assert!(message.contains("shorter horizon"));
    assert!(message.contains("less demand"));
    assert!(message.contains("larger maximum order quantity"));
    let status: String =
        sqlx::query_scalar("SELECT status FROM mrp_run ORDER BY admission_seq DESC LIMIT 1")
            .fetch_one(pool)
            .await?;
    assert_eq!(status, "failed");
    let current = get(pool, "/api/mrp").await?;
    assert_eq!(
        current["mrp_planning_control"][0]["authoritative_run_id"],
        published["run_id"]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_13_max_plan_rows_includes_every_stored_requirement(pool: PgPool) -> Result<()> {
    catalog(&pool).await?;
    let settings = get(&pool, "/api/catalog").await?;
    assert_eq!(
        settings["system_setting"][0].get("max_plan_rows"),
        Some(&Value::Null)
    );
    for bad in [json!(0), json!(-1), json!(1.5)] {
        set_rows(&pool, true, bad, 422).await?;
    }
    plan(&pool).await?;
    let result = get(&pool, "/api/mrp").await?;
    let count = i64::try_from(
        rows(&result, "mrp_planned_order")?.len() + rows(&result, "mrp_requirement")?.len(),
    )?;
    for capacity in [true, false] {
        let saved = set_rows(&pool, capacity, json!(count), 200).await?;
        assert_eq!(saved["max_plan_rows"], count);
        let body = json!({"plan_capacity":capacity,"capacity_limit_pct":100});
        let kept = call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, 200).await?;
        assert_eq!(kept["max_plan_rows"], count);
        let published = plan(&pool).await?;
        assert_eq!(published["status"], "published");
        set_rows(&pool, capacity, json!(count - 1), 200).await?;
        check_failed_run(&pool, &published, count - 1).await?;
        let cleared = set_rows(&pool, capacity, Value::Null, 200).await?;
        assert_eq!(cleared.get("max_plan_rows"), Some(&Value::Null));
        plan(&pool).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_max_plan_rows_stops_one_split(pool: PgPool) -> Result<()> {
    catalog(&pool).await?;
    // The unsplit demo fits. Splitting the ten-unit transfer alone needs 20 orders.
    let limit = 15;
    set_rows(&pool, true, json!(limit), 200).await?;
    let published = plan(&pool).await?;
    assert_eq!(published["status"], "published");
    // The demo has whole units, and half a unit is no valid maximum for them.
    sqlx::raw_sql(
        "UPDATE unit_of_measure_type SET whole_units=false;
         UPDATE item_source SET max_order_qty=0.5 WHERE source_type='transfer'",
    )
    .execute(&pool)
    .await?;
    check_failed_run(&pool, &published, limit).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_buffer_and_plan_limit_can_be_updated_independently(pool: PgPool) -> Result<()> {
    let mut body = json!({"plan_capacity":true,"capacity_limit_pct":100,
        "capacity_buffer_days":2,"max_plan_rows":15});
    let saved = call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, 200).await?;
    assert_eq!(saved["capacity_buffer_days"], 2);
    assert_eq!(saved["max_plan_rows"], 15);

    body.as_object_mut()
        .context("setting")?
        .remove("max_plan_rows");
    body["capacity_buffer_days"] = json!(1);
    let kept = call(&pool, "PUT", SETTING, &serde_json::to_vec(&body)?, 200).await?;
    assert_eq!(kept["max_plan_rows"], 15);
    let cleared = set_rows(&pool, true, Value::Null, 200).await?;
    assert_eq!(cleared.get("max_plan_rows"), Some(&Value::Null));
    assert_eq!(cleared["capacity_buffer_days"], 1);
    Ok(())
}
