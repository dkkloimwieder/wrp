#[path = "actions/bulk.rs"]
mod bulk;
#[path = "actions/capacity.rs"]
mod capacity;
#[path = "actions/catalog.rs"]
mod catalog;
#[path = "actions/combine_days.rs"]
mod combine_days;
mod common;
#[path = "actions/firm_state.rs"]
mod firm_state;
#[path = "actions/transfers.rs"]
mod transfers;
#[path = "actions/undo.rs"]
mod undo;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MRP: &str = "/api/mrp/run";
const SCHEDULE: &str = "/api/scheduling/run";
const SNAPSHOT: &str = "2026-01-05T00:00:00Z";

async fn call(pool: &PgPool, method: &str, path: &str, body: &[u8], status: u16) -> Result<Value> {
    let response = common::request(pool, method, path, "application/json", body).await?;
    assert_eq!(response.status, status, "{path} {}", response.body);
    assert_eq!(response.content_type, "application/json");
    let value: Value = serde_json::from_str(&response.body)?;
    if status >= 400 {
        assert!(value["code"].is_string() && value["message"].is_string());
    }
    Ok(value)
}

async fn get(pool: &PgPool, path: &str) -> Result<Value> {
    call(pool, "GET", path, &[], 200).await
}

async fn post(pool: &PgPool, path: &str, body: Value, status: u16) -> Result<Value> {
    call(pool, "POST", path, &serde_json::to_vec(&body)?, status).await
}

async fn demo(pool: &PgPool) -> Result<()> {
    let data = include_bytes!("../../../examples/demo.json");
    call(pool, "POST", "/api/import", data, 200).await?;
    Ok(())
}

fn rows<'a>(doc: &'a Value, table: &str) -> Result<&'a [Value]> {
    Ok(doc[table].as_array().context("Missing table")?)
}

fn firm(id: &str) -> String {
    format!("/api/mrp/planned-order/{id}/firm")
}

fn convert(id: &str) -> String {
    format!("/api/mrp/firm-planned-order/{id}/convert")
}

async fn plan(pool: &PgPool) -> Result<Value> {
    post(pool, MRP, json!({"snapshot_at": SNAPSHOT}), 200).await
}

async fn scheduled_demo(pool: &PgPool) -> Result<()> {
    demo(pool).await?;
    // The MRP demo has no scheduling resources or run rates.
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
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_component_stops_single_bulk_and_schedule_firming(pool: PgPool) -> Result<()> {
    use wamn_mrp::test_util::{PublishOutcome, admit, extract_for_run, persist, publish};

    scheduled_demo(&pool).await?;
    sqlx::query("UPDATE system_setting SET firm_window_days=NULL")
        .execute(&pool)
        .await?;
    let options = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(SNAPSHOT.parse()?),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let mut run = admit(&pool, &options).await?;
    let data = extract_for_run(&pool, &run).await?;
    persist(&pool, &run, &mrp_core::plan(&data.snapshot)?).await?;
    let (id, line): (String,Uuid) = sqlx::query_as(
        "SELECT demand_planned_order_id::text,bom_operation_line_id FROM mrp_requirement
         WHERE mrp_run_id=$1 AND demand_planned_order_id IS NOT NULL AND bom_operation_line_id IS NOT NULL
         ORDER BY id LIMIT 1"
    ).bind(run.run_id()).fetch_one(&pool).await?;
    sqlx::query("DELETE FROM mrp_run_component WHERE mrp_run_id=$1 AND bom_operation_line_id=$2")
        .bind(run.run_id())
        .bind(line)
        .execute(&pool)
        .await?;
    assert_eq!(publish(&pool, &mut run).await?, PublishOutcome::Published);

    let single = post(&pool, &firm(&id), json!({}), 409).await?;
    assert!(
        single["message"]
            .as_str()
            .context("message")?
            .contains("MRP must run again")
    );
    let bulk = post(
        &pool,
        "/api/mrp/planned-order/firm",
        json!({"ids":[id]}),
        200,
    )
    .await?;
    assert_eq!(bulk["failed"], 1);
    assert_eq!(bulk["failures"][0]["message"], single["message"]);
    let schedule = post(&pool, SCHEDULE, json!({"snapshot_at": SNAPSHOT}), 409).await?;
    assert_eq!(schedule["message"], single["message"]);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mrp_firm_planned_order")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn converted_work_order_and_its_operations_appear_in_the_schedule(
    pool: PgPool,
) -> Result<()> {
    scheduled_demo(&pool).await?;
    let first = plan(&pool).await?;
    assert_eq!(first["status"], "published");
    assert_eq!(first["admission_seq"], 1);
    assert!(first["warnings"].is_array());
    let doc = get(&pool, "/api/mrp").await?;
    let orders = rows(&doc, "mrp_planned_order")?;
    assert_eq!(first["counts"]["planned_orders"], orders.len());
    let order = orders
        .iter()
        .find(|row| row["order_type"] == "work")
        .context("No work order")?;
    let claim = post(
        &pool,
        &firm(order["id"].as_str().context("No planned id")?),
        json!({}),
        200,
    )
    .await?;
    assert_eq!(claim["origin_run_id"], first["run_id"]);
    assert_eq!(claim["origin_snapshot_at"], "2026-01-05T00:00:00.000000Z");
    assert_eq!(claim["origin_planned_order_id"], order["id"]);
    assert_eq!(claim["quantity"], order["quantity"]);
    assert_eq!(claim["start_qty"], order["start_qty"]);
    assert_eq!(claim["start_qty"], claim["quantity"]);
    assert_eq!(claim["available_date"], order["available_date"]);
    let result = post(
        &pool,
        &convert(claim["id"].as_str().context("No firm id")?),
        json!({}),
        200,
    )
    .await?;
    assert_eq!(result["order_type"], "work");
    assert_eq!(result.get("availability_change"), Some(&Value::Null));
    assert_eq!(result["fallback_assignments"], json!([]));
    let id = &result["order_id"];
    assert!(id.is_string());

    let second = plan(&pool).await?;
    let schedule = post(&pool, SCHEDULE, json!({"snapshot_at": SNAPSHOT}), 200).await?;
    assert_eq!(schedule["status"], "published");
    assert_eq!(schedule["admission_seq"], 1);
    assert!(schedule["warnings"].is_array());
    let catalog = get(&pool, "/api/catalog").await?;
    assert!(
        rows(&catalog, "item")?
            .iter()
            .any(|row| row["id"] == claim["item_id"])
    );
    let mrp = get(&pool, "/api/mrp").await?;
    assert_eq!(
        mrp["mrp_planning_control"][0]["authoritative_run_id"],
        second["run_id"]
    );
    assert_eq!(
        mrp["mrp_firm_planned_order"][0]["converted_work_order_id"],
        *id
    );
    let operations = get(&pool, "/api/operations").await?;
    assert!(
        rows(&operations, "work_order")?
            .iter()
            .any(|row| row["id"] == *id)
    );
    let scheduling = get(&pool, "/api/scheduling").await?;
    let run = &scheduling["sched_run"][0];
    assert_eq!(run["id"], schedule["run_id"]);
    assert_eq!(run["mrp_run_id"], second["run_id"]);
    assert_eq!(run["supply_links"], "shared");
    assert_eq!(run["capacity_mode"], "finite");
    assert_eq!(run["direction"], "forward");
    assert_eq!(run["material_mode"], "on");
    assert_eq!(run["priority_policy"], "due_date");
    assert_eq!(run["horizon_end_at"], "2026-07-04T00:00:00.000000Z");
    let scheduled = rows(&scheduling, "sched_order")?
        .iter()
        .find(|row| row["work_order_id"] == *id)
        .context("Order absent from schedule")?;
    let steps = rows(&scheduling, "sched_operation_schedule")?;
    assert_eq!(schedule["counts"]["operations"], steps.len());
    let converted: Vec<_> = rows(&operations, "work_order_operation")?
        .iter()
        .filter(|row| row["work_order_id"] == *id)
        .collect();
    assert!(!converted.is_empty());
    for operation in converted {
        assert!(
            steps
                .iter()
                .any(|step| step["sched_order_id"] == scheduled["id"]
                    && step["work_order_operation_id"] == operation["id"]
                    && step["status"] == "scheduled")
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn retries_keep_the_same_orders_and_superseded_orders_cannot_be_firmed(
    pool: PgPool,
) -> Result<()> {
    demo(&pool).await?;
    let run = plan(&pool).await?;
    let doc = get(&pool, "/api/mrp").await?;
    let orders = rows(&doc, "mrp_planned_order")?;
    let path = firm(orders[0]["id"].as_str().context("No planned id")?);
    let claim = post(&pool, &path, json!({}), 200).await?;
    let retry = post(&pool, &path, json!({}), 200).await?;
    assert_eq!(claim["created"], true);
    assert_eq!(retry["created"], false);
    assert_eq!(claim["id"], retry["id"]);
    let path = convert(claim["id"].as_str().context("No firm id")?);
    let order = post(&pool, &path, json!({}), 200).await?;
    let retry = post(&pool, &path, json!({}), 200).await?;
    assert_eq!(order["created"], true);
    assert_eq!(retry["created"], false);
    assert_eq!(order["order_id"], retry["order_id"]);
    plan(&pool).await?;
    post(
        &pool,
        &firm(orders[1]["id"].as_str().context("No planned id")?),
        json!({}),
        409,
    )
    .await?;
    post(&pool, SCHEDULE, json!({"mrp_run_id":run["run_id"]}), 409).await?;
    let missing = Uuid::nil().to_string();
    for path in [firm(&missing), convert(&missing)] {
        post(&pool, &path, json!({}), 404).await?;
    }
    post(&pool, SCHEDULE, json!({"mrp_run_id": missing}), 404).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn active_runs_and_missing_published_plans_give_conflicts(pool: PgPool) -> Result<()> {
    post(&pool, SCHEDULE, json!({}), 409).await?;
    let options = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(SNAPSHOT.parse()?),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let mut active = wamn_mrp::test_util::admit(&pool, &options).await?;
    post(&pool, MRP, json!({}), 409).await?;
    let error = call(
        &pool,
        "PUT",
        "/api/setting/timezone",
        br#"{"timezone":"UTC"}"#,
        409,
    )
    .await?;
    assert_eq!(error["code"], "conflict");
    wamn_mrp::test_util::fail(&pool, &mut active, "Test finished").await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_second_authoritative_schedule_is_rejected(pool: PgPool) -> Result<()> {
    let run = plan(&pool).await?;
    let options = wamn_sched::RunOptions {
        run_type: wamn_sched::RunType::Authoritative,
        extract: wamn_sched::ExtractOptions {
            snapshot_at: SNAPSHOT.parse()?,
            horizon_end_at: "2026-01-06T00:00:00Z".parse()?,
            capacity_mode: sched_core::CapacityMode::Finite,
            direction: sched_core::Direction::Forward,
            material_mode: sched_core::MaterialConstraintMode::On,
            supply_links: None,
            material_scope: wamn_sched::MaterialScope::Operation,
            max_days_early: 0,
            priority_policy: sched_core::PriorityPolicy::DueDate,
            fail_fast: false,
            mrp_run_id: Some(run["run_id"].as_str().context("No run id")?.parse()?),
        },
    };
    let mut active = wamn_sched::test_util::admit(&pool, &options).await?;
    let error = post(&pool, SCHEDULE, json!({}), 409).await?;
    assert_eq!(error["code"], "conflict");
    wamn_sched::test_util::fail(&pool, &mut active, "Test finished\n   0: private frame").await?;
    let doc = get(&pool, "/api/scheduling").await?;
    assert_eq!(doc["sched_run"][0]["error_message"], "Test finished");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn repeated_fields_cannot_publish_a_run(pool: PgPool) -> Result<()> {
    plan(&pool).await?;
    for path in [MRP, SCHEDULE] {
        let error = call(
            &pool,
            "POST",
            path,
            br#"{"simulation":true,"simulation":false}"#,
            400,
        )
        .await?;
        assert_eq!(error["code"], "bad_request");
    }
    assert_eq!(rows(&get(&pool, "/api/mrp").await?, "mrp_run")?.len(), 1);
    assert_eq!(get(&pool, "/api/scheduling").await?["sched_run"], json!([]));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_or_wrong_content_type_leaves_runs_and_orders_unchanged(
    pool: PgPool,
) -> Result<()> {
    demo(&pool).await?;
    plan(&pool).await?;
    let doc = get(&pool, "/api/mrp").await?;
    let orders = rows(&doc, "mrp_planned_order")?;
    let first = firm(orders[0]["id"].as_str().context("No planned id")?);
    let claim = post(&pool, &first, json!({}), 200).await?;
    let convert_path = convert(claim["id"].as_str().context("No firm id")?);
    let firm_path = firm(orders[1]["id"].as_str().context("No planned id")?);
    let mrp = get(&pool, "/api/mrp").await?;
    let operations = get(&pool, "/api/operations").await?;
    let schedule = get(&pool, "/api/scheduling").await?;
    for path in [MRP, SCHEDULE, &firm_path, &convert_path] {
        for media in ["text/plain", ""] {
            let response = common::request(&pool, "POST", path, media, b"{}").await?;
            assert_eq!(response.status, 415, "{path}");
            let error: Value = serde_json::from_str(&response.body)?;
            assert_eq!(error["code"], "unsupported_media_type");
        }
    }
    assert_eq!(get(&pool, "/api/mrp").await?, mrp);
    assert_eq!(get(&pool, "/api/operations").await?, operations);
    assert_eq!(get(&pool, "/api/scheduling").await?, schedule);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn actions_require_json_and_reject_unknown_fields_and_bad_ids(pool: PgPool) -> Result<()> {
    let id = Uuid::nil().to_string();
    for path in [MRP, SCHEDULE, &firm(&id), &convert(&id)] {
        let response = common::request(&pool, "POST", path, "text/plain", b"{}").await?;
        assert_eq!(response.status, 415, "{path}");
        post(&pool, path, json!({"extra":1}), 400).await?;
        post(&pool, path, json!([]), 400).await?;
    }
    for path in [firm("bad"), convert("bad")] {
        post(&pool, &path, json!({}), 400).await?;
    }
    assert_eq!(get(&pool, "/api/mrp").await?["mrp_run"], json!([]));
    assert_eq!(get(&pool, "/api/scheduling").await?["sched_run"], json!([]));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn high_forecast_simulation_leaves_the_baseline_published(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    post(
        &pool,
        "/api/import",
        json!({"demand_forecast":[{
            "item":"BEARING", "site_location":"PLANT", "demand_pool":"COMMON",
            "bucket_date":"2026-02-04", "uom":"DEMO-EA", "quantity":"37", "scenario":"high"
        }]}),
        200,
    )
    .await?;
    let baseline = plan(&pool).await?;
    let high = post(
        &pool,
        MRP,
        json!({"snapshot_at":SNAPSHOT, "simulation":true, "forecast_scenario":"high"}),
        200,
    )
    .await?;
    assert_eq!(high["status"], "completed");
    assert_eq!(high["admission_seq"], 0);
    let current = get(&pool, "/api/mrp").await?;
    assert_eq!(
        current["mrp_planning_control"][0]["authoritative_run_id"],
        baseline["run_id"]
    );
    let simulated = get(
        &pool,
        &format!(
            "/api/mrp?run={}",
            high["run_id"].as_str().context("No run id")?
        ),
    )
    .await?;
    for (doc, qty) in [(current, "3"), (simulated, "37")] {
        let forecasts: Vec<_> = rows(&doc, "mrp_requirement")?
            .iter()
            .filter(|row| row["demand_forecast_id"].is_string())
            .map(|row| &row["required_qty"])
            .collect();
        assert_eq!(forecasts, [qty]);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scheduling_uses_the_requested_plan_and_checks_options(pool: PgPool) -> Result<()> {
    let error = post(&pool, MRP, json!({"horizon_days":0}), 422).await?;
    assert_eq!(error["message"], "planning horizon is out of range");
    let simulation = post(&pool, MRP, json!({"simulation":true}), 200).await?;
    let id = &simulation["run_id"];
    let result = post(
        &pool,
        SCHEDULE,
        json!({
            "mrp_run_id":id, "snapshot_at":SNAPSHOT, "horizon_days":2, "capacity_mode":"infinite",
            "direction":"backward", "material_mode":"off", "priority_policy":"setup_aware_due_date",
            "lookahead_s":3600, "fail_fast":true, "simulation":true, "supply_links":"fixed"
        }),
        200,
    )
    .await?;
    assert_eq!(result["status"], "completed");
    let doc = get(&pool, "/api/scheduling").await?;
    let run = &doc["sched_run"][0];
    assert_eq!(run["mrp_run_id"], *id);
    assert_eq!(run["horizon_end_at"], "2026-01-07T00:00:00.000000Z");
    assert_eq!(run["supply_links"], "fixed");
    assert_eq!(run["capacity_mode"], "infinite");
    assert_eq!(run["direction"], "backward");
    assert_eq!(run["material_mode"], "off");
    assert_eq!(run["max_days_early"], 0);
    assert_eq!(run["priority_policy"], "setup_aware_due_date");
    assert_eq!(run["lookahead_s"], 3600);
    assert_eq!(run["fail_fast"], true);
    for policy in ["due_date", "critical_ratio", "latest_start"] {
        let body = json!({
            "mrp_run_id":id, "snapshot_at":SNAPSHOT, "horizon_days":2, "simulation":true,
            "priority_policy":policy
        });
        let run = post(&pool, SCHEDULE, body, 200).await?;
        let sql = "SELECT priority_policy FROM sched_run WHERE id::text = $1";
        let stored: String = sqlx::query_scalar(sql)
            .bind(run["run_id"].as_str())
            .fetch_one(&pool)
            .await?;
        assert_eq!(stored, policy);
    }
    plan(&pool).await?;
    for body in [
        json!({"capacity_mode":"invalid"}),
        json!({"direction":"invalid"}),
        json!({"material_mode":"invalid"}),
        json!({"priority_policy":"invalid"}),
        json!({"priority_policy":"priority_due_date"}),
        json!({"lookahead_s":60}),
        json!({"priority_policy":"latest_start","lookahead_s":60}),
        json!({"priority_policy":"setup_aware_due_date"}),
        json!({"priority_policy":"setup_aware_due_date","lookahead_s":2147483648_i64}),
        json!({"horizon_days":-1}),
        json!({"horizon_days":0}),
        json!({"capacity_mode":"infinite"}),
        json!({"direction":"backward"}),
    ] {
        post(&pool, SCHEDULE, body, 422).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cancelled_firm_order_cannot_be_converted(pool: PgPool) -> Result<()> {
    demo(&pool).await?;
    plan(&pool).await?;
    let doc = get(&pool, "/api/mrp").await?;
    let id = doc["mrp_planned_order"][0]["id"]
        .as_str()
        .context("No planned id")?;
    let claim = post(&pool, &firm(id), json!({}), 200).await?;
    let id = claim["id"].as_str().context("No firm id")?;
    sqlx::query("UPDATE mrp_firm_planned_order SET status='cancelled' WHERE id=$1")
        .bind(Uuid::parse_str(id)?)
        .execute(&pool)
        .await?;
    post(&pool, &convert(id), json!({}), 409).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn database_conflicts_in_both_libraries_ask_for_a_retry(pool: PgPool) -> Result<()> {
    plan(&pool).await?;
    sqlx::raw_sql(
        "CREATE FUNCTION conflict() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'private detail' USING ERRCODE = TG_ARGV[0]; END $$;
         CREATE TRIGGER conflict BEFORE INSERT ON mrp_run FOR EACH ROW EXECUTE FUNCTION conflict('40001');
         CREATE TRIGGER conflict BEFORE INSERT ON sched_run FOR EACH ROW EXECUTE FUNCTION conflict('40P01')",
    ).execute(&pool).await?;
    for path in [MRP, SCHEDULE] {
        let error = post(&pool, path, json!({}), 409).await?;
        assert_eq!(error["code"], "conflict");
        assert!(
            error["message"]
                .as_str()
                .context("message")?
                .contains("Send the request again")
        );
        assert!(!error.to_string().contains("private detail"));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn database_errors_hide_sql(pool: PgPool) -> Result<()> {
    pool.close().await;
    let error = post(&pool, MRP, json!({}), 500).await?;
    assert_eq!(error["code"], "internal_error");
    assert_eq!(error["message"], "The request failed inside the service.");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn mrp_finishes_after_the_client_disconnects(pool: PgPool) -> Result<()> {
    use tokio::{
        io::AsyncWriteExt,
        net::{TcpListener, TcpStream},
        time::{Duration, timeout},
    };

    // Pause extraction after admission until the client has gone away.
    let mut lock = pool.begin().await?;
    sqlx::query("LOCK TABLE demand_pool IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let router = wamn_planning_api::router(pool.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let mut client = TcpStream::connect(address).await?;
    client.write_all(b"POST /api/mrp/run HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}").await?;
    async fn wait_for(pool: &PgPool, status: &str) -> Result<()> {
        timeout(Duration::from_secs(5), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT FROM mrp_run WHERE status=$1)",
            )
            .bind(status)
            .fetch_one(pool)
            .await?
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, sqlx::Error>(())
        })
        .await
        .with_context(|| format!("Run never reached {status}"))??;
        Ok(())
    }
    wait_for(&pool, "running").await?;
    drop(client);
    lock.rollback().await?;
    wait_for(&pool, "published").await?;
    server.abort();
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scheduling_validates_early_starts_before_selecting_a_plan(pool: PgPool) -> Result<()> {
    for (body, reason) in [
        (json!({"max_days_early":-2}), "-1"),
        (json!({"max_days_early":1.5}), "integer"),
        (json!({"max_days_early":2147483648_i64}), "2147483647"),
        (
            json!({"max_days_early":-1, "material_mode":"off"}),
            "material_mode",
        ),
    ] {
        let response = post(&pool, SCHEDULE, body, 422).await?;
        assert_eq!(response["code"], "invalid_data");
        let message = response["message"].as_str().context("No message")?;
        assert!(
            message.contains("max_days_early") && message.contains(reason),
            "{message}"
        );
    }
    plan(&pool).await?;
    post(&pool, SCHEDULE, json!({"max_days_early":2}), 200).await?;
    let doc = get(&pool, "/api/scheduling").await?;
    assert_eq!(doc["sched_run"][0]["max_days_early"], 2);
    let table = get(&pool, "/api/scheduling/table/sched_run").await?;
    assert_eq!(table["rows"][0]["max_days_early"], 2);
    let summary = get(&pool, "/api/scheduling/summary").await?;
    assert_eq!(summary["max_days_early"], 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scheduling_checks_and_reports_material_scope(pool: PgPool) -> Result<()> {
    for body in [
        json!({"material_scope":"order","material_mode":"off"}),
        json!({"material_scope":"other"}),
        json!({"material_scope":1}),
    ] {
        let response = post(&pool, SCHEDULE, body, 422).await?;
        assert_eq!(response["code"], "invalid_data");
        assert!(
            response["message"]
                .as_str()
                .context("No message")?
                .contains("material_scope")
        );
    }
    plan(&pool).await?;
    for (body, expected) in [
        (json!({}), "operation"),
        (
            json!({"material_scope":"order","max_days_early":2}),
            "order",
        ),
        (
            json!({"material_scope":"operation","material_mode":"off"}),
            "operation",
        ),
    ] {
        let result = post(&pool, SCHEDULE, body, 200).await?;
        let doc = get(&pool, "/api/scheduling").await?;
        let table = get(&pool, "/api/scheduling/table/sched_run").await?;
        for headers in [rows(&doc, "sched_run")?, rows(&table, "rows")?] {
            let run = headers
                .iter()
                .find(|r| r["id"] == result["run_id"])
                .context("Missing run")?;
            assert_eq!(run["material_scope"], expected);
        }
        let summary = get(&pool, "/api/scheduling/summary").await?;
        assert_eq!(summary["run_id"], result["run_id"]);
        assert_eq!(summary["material_scope"], expected);
    }
    Ok(())
}
