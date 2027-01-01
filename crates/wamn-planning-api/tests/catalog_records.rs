//! Edits of single catalog records and their planning checks.

mod common;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const SNAPSHOT: &str = "2026-01-05T00:00:00Z";

async fn call(pool: &PgPool, method: &str, path: &str, body: &Value, status: u16) -> Result<Value> {
    let body = if body.is_null() {
        Vec::new()
    } else {
        serde_json::to_vec(body)?
    };
    let reply = common::request(pool, method, path, "application/json", &body).await?;
    assert_eq!(reply.status, status, "{method} {path} {}", reply.body);
    assert_eq!(reply.content_type, "application/json");
    Ok(serde_json::from_str(&reply.body)?)
}

async fn put(pool: &PgPool, path: &str, body: Value, status: u16) -> Result<Value> {
    call(pool, "PUT", path, &body, status).await
}

async fn post(pool: &PgPool, path: &str, body: Value, status: u16) -> Result<Value> {
    call(pool, "POST", path, &body, status).await
}

async fn delete(pool: &PgPool, path: &str, status: u16) -> Result<Value> {
    call(pool, "DELETE", path, &Value::Null, status).await
}

/// Checks a refusal that names the table and field.
fn names(error: &Value, table: &str, field: &str, text: &str) -> Result<()> {
    assert_eq!(error["code"], "invalid_data");
    let detail = &error["errors"][0];
    assert_eq!(detail["table"], table, "{error}");
    assert!(
        detail["field"]
            .as_str()
            .context("field")?
            .split(", ")
            .any(|f| f == field),
        "{error}"
    );
    let message = detail["message"].as_str().context("message")?;
    assert!(message.contains(text), "{error}");
    assert!(!message.contains('\n'), "{error}");
    Ok(())
}

async fn rows(pool: &PgPool, table: &str) -> Result<Vec<Value>> {
    let group = if table.starts_with("sched_") {
        "scheduling"
    } else {
        "catalog"
    };
    let page = call(
        pool,
        "GET",
        &format!("/api/{group}/table/{table}?limit=500"),
        &Value::Null,
        200,
    )
    .await?;
    Ok(page["rows"].as_array().context("rows")?.clone())
}

async fn row(pool: &PgPool, table: &str, field: &str, value: &str) -> Result<Value> {
    rows(pool, table)
        .await?
        .into_iter()
        .find(|r| r[field] == value)
        .with_context(|| format!("{table} {field}={value}"))
}

fn id(row: &Value) -> &str {
    row["id"].as_str().unwrap_or_default()
}

/// The editable fields of a work center without rates.
fn capacity(plan_capacity: bool, limit: Value) -> Value {
    json!({"plan_capacity":plan_capacity,"capacity_limit_pct":limit,
           "labor_rate":null,"overhead_rate":null})
}

/// Keeps only the editable fields of a stored row.
fn only(row: &Value, fields: &[&str]) -> Value {
    fields
        .iter()
        .map(|f| (f.to_string(), row[*f].clone()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

async fn plan(pool: &PgPool) -> Result<Value> {
    let run = post(pool, "/api/mrp/run", json!({"snapshot_at":SNAPSHOT}), 200).await?;
    assert_eq!(run["status"], "published");
    call(pool, "GET", "/api/mrp", &Value::Null, 200).await
}

/// Capacity of the first loaded day, with its date.
fn first_load(doc: &Value) -> Result<(chrono::NaiveDate, Vec<Value>)> {
    let loads = doc["mrp_capacity_load"].as_array().context("loads")?;
    let first = loads
        .iter()
        .filter_map(|r| r["load_date"].as_str())
        .min()
        .context("load date")?;
    Ok((first.parse()?, capacity_on(doc, first)))
}

fn capacity_on(doc: &Value, date: &str) -> Vec<Value> {
    doc["mrp_capacity_load"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["load_date"] == date)
        .map(|r| r["capacity_s"].clone())
        .collect()
}

async fn schedule(pool: &PgPool) -> Result<Value> {
    post(
        pool,
        "/api/scheduling/run",
        json!({"snapshot_at":SNAPSHOT}),
        200,
    )
    .await?;
    call(pool, "GET", "/api/scheduling", &Value::Null, 200).await
}

/// Loads the small demo with rates, shifts and one resource for each work center.
async fn catalog(pool: &PgPool, plan_capacity: bool) -> Result<()> {
    let mut data: Value = serde_json::from_str(include_str!("../../../examples/demo.json"))?;
    for op in data["bom_operation"].as_array_mut().context("operations")? {
        op["run_rate"] = json!(60);
    }
    data["shift_calendar"] =
        json!(["DAY", "NIGHT", "EMPTY"].map(|code| json!({"code":code,"name":code})));
    data["shift_calendar_window"] = ["DAY", "NIGHT"]
        .iter()
        .flat_map(|code| {
            (0..5).map(move |d| {
                json!({"shift_calendar":code,"weekday":d,"start_time":"08:00","duration_s":28800})
            })
        })
        .collect();
    data["work_center_shift_calendar"] = json!(["ASSY", "MACH"].map(|number| {
        json!({"work_center":{"site_location":"PLANT","number":number},"shift_calendar":"DAY"})
    }));
    data["sched_resource"] = json!(["ASSY", "MACH"].map(|center| {
        json!({
            "site_location":"PLANT","code":center,"name":center,"resource_type":"work_center",
            "work_center":{"site_location":"PLANT","number":center},"shift_calendar":"DAY"
        })
    }));
    // This center has neither shifts nor a resource.
    data["work_center"].as_array_mut().context("centers")?.push(
        json!({"site_location":"PLANT","number":"IDLE","name":"Idle","type":"standard","status":"active"}),
    );
    post(pool, "/api/import", data, 200).await?;
    sqlx::query("UPDATE system_setting SET plan_capacity=$1, capacity_limit_pct=100")
        .bind(plan_capacity)
        .execute(pool)
        .await?;
    Ok(())
}

async fn same_day_transfer(pool: &PgPool) -> Result<()> {
    sqlx::query("UPDATE item_source SET lead_time_days=0 WHERE source_type='transfer'")
        .execute(pool)
        .await?;
    Ok(())
}

async fn unchanged(pool: &PgPool, table: &str, before: &[Value], except: &Value) -> Result<()> {
    let keep = |rows: Vec<Value>| -> Vec<Value> {
        rows.into_iter()
            .filter(|r| r["id"] != except["id"])
            .collect()
    };
    assert_eq!(keep(rows(pool, table).await?), keep(before.to_vec()));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unknown_records_and_invalid_keys_are_reported(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    let none = Uuid::now_v7().to_string();
    let window = json!({"weekday":1,"start_time":"08:00","end_time":"09:00","duration_s":null});
    let break_ = json!({"start_at":"2027-01-01T00:00:00Z","end_at":"2027-01-02T00:00:00Z",
        "available":false,"reason":null});
    for (table, body) in [
        ("work-center", capacity(true, Value::Null)),
        (
            "bom-operation",
            json!({"setup_time":null,"run_rate":"1","work_center_id":none,"optional":false,"operation_yield_pct":"100"}),
        ),
        (
            "bom-operation-line",
            json!({"quantity_per_unit":"1","component_yield_pct":"100","variable_consumption":false}),
        ),
        (
            "sched-resource",
            json!({"efficiency_factor":"1","active":true,"shift_calendar_id":none}),
        ),
        ("shift-calendar", json!({"name":"A","active":true})),
        ("shift-calendar-window", window),
        ("shift-calendar-exception", break_),
        (
            "calendar",
            json!({"name":"A","workday_mask":31,"active":true}),
        ),
    ] {
        put(
            &pool,
            &format!("/api/catalog/{table}/{none}"),
            body.clone(),
            404,
        )
        .await?;
        put(&pool, &format!("/api/catalog/{table}/7"), body, 400).await?;
        if table.contains("calendar") {
            delete(&pool, &format!("/api/catalog/{table}/{none}"), 404).await?;
        } else {
            delete(&pool, &format!("/api/catalog/{table}/{none}"), 405).await?;
        }
    }
    let calendar = row(&pool, "calendar", "code", "DEMO-DC").await?;
    let shift = row(&pool, "shift_calendar", "code", "DAY").await?;
    let closed = json!({"working_day":false,"reason":null});
    for (path, body) in [
        (
            format!("work-center-shift-calendar/{none}/{}", id(&shift)),
            json!({}),
        ),
        (
            format!("calendar-exception/{none}/2027-01-01"),
            closed.clone(),
        ),
        (
            format!("location-calendar/{none}"),
            json!({"calendar_id":id(&calendar)}),
        ),
        (
            format!("vendor-calendar/{none}"),
            json!({"calendar_id":id(&calendar)}),
        ),
    ] {
        put(&pool, &format!("/api/catalog/{path}"), body, 404).await?;
        delete(&pool, &format!("/api/catalog/{path}"), 404).await?;
    }
    for date in ["2027-02-30", "today", "infinity", "2027-1-1"] {
        put(
            &pool,
            &format!("/api/catalog/calendar-exception/{}/{date}", id(&calendar)),
            closed.clone(),
            400,
        )
        .await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_work_center_changes_its_capacity_for_the_next_run(pool: PgPool) -> Result<()> {
    catalog(&pool, true).await?;
    let assembly = row(&pool, "work_center", "number", "ASSY").await?;
    let others = rows(&pool, "work_center").await?;
    let path = format!("/api/catalog/work-center/{}", id(&assembly));
    for (field, value, text) in [
        ("capacity_limit_pct", json!("0.5"), "1 to 100"),
        ("capacity_limit_pct", json!("101"), "1 to 100"),
        ("capacity_limit_pct", json!(50), "decimal string"),
        ("plan_capacity", json!("yes"), "boolean"),
        ("plan_capacity", Value::Null, "boolean"),
        ("number", json!("OTHER"), "cannot change"),
        ("color", json!("red"), "Unknown field"),
    ] {
        let mut bad = assembly.clone();
        bad[field] = value;
        names(
            &put(&pool, &path, bad, 422).await?,
            "work_center",
            field,
            text,
        )?;
    }
    let error = put(&pool, &path, json!({"plan_capacity":true}), 422).await?;
    names(&error, "work_center", "capacity_limit_pct", "required")?;
    assert_eq!(row(&pool, "work_center", "number", "ASSY").await?, assembly);

    let hours = |doc: &Value| {
        doc["mrp_capacity_load"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["work_center_id"] == assembly["id"])
            .map(|r| r["capacity_s"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(hours(&plan(&pool).await?), [json!(28800)]);
    // A complete stored row is valid input.
    let mut half = assembly.clone();
    half["capacity_limit_pct"] = json!("50.0");
    let saved = put(&pool, &path, half, 200).await?;
    assert_eq!(saved["capacity_limit_pct"], "50");
    assert_eq!(saved["number"], "ASSY");
    unchanged(&pool, "work_center", &others, &assembly).await?;
    assert_eq!(hours(&plan(&pool).await?), [json!(14400)]);
    let off = capacity(false, Value::Null);
    let saved = put(&pool, &path, off, 200).await?;
    assert_eq!(saved.get("capacity_limit_pct"), Some(&Value::Null));
    assert!(hours(&plan(&pool).await?).is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_required_work_center_cannot_be_limited_without_hours(pool: PgPool) -> Result<()> {
    catalog(&pool, true).await?;
    sqlx::raw_sql(
        "DELETE FROM sched_resource; DELETE FROM work_center_shift_calendar;
         UPDATE work_center SET plan_capacity=false",
    )
    .execute(&pool)
    .await?;
    let on = capacity(true, Value::Null);
    let idle = row(&pool, "work_center", "number", "IDLE").await?;
    let path = format!("/api/catalog/work-center/{}", id(&idle));
    put(&pool, &path, on.clone(), 200).await?;
    let machine = row(&pool, "work_center", "number", "MACH").await?;
    let path = format!("/api/catalog/work-center/{}", id(&machine));
    let error = put(&pool, &path, on, 422).await?;
    names(&error, "work_center", "plan_capacity", "zero capacity")?;
    assert_eq!(row(&pool, "work_center", "number", "MACH").await?, machine);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shift_links_change_one_at_a_time(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    let center = row(&pool, "work_center", "number", "ASSY").await?;
    let day = row(&pool, "shift_calendar", "code", "DAY").await?;
    let night = row(&pool, "shift_calendar", "code", "NIGHT").await?;
    let before = rows(&pool, "work_center_shift_calendar").await?;
    let link = |shift: &Value| {
        format!(
            "/api/catalog/work-center-shift-calendar/{}/{}",
            id(&center),
            id(shift)
        )
    };
    // The next plan would fail without the only link of a rated operation.
    let error = delete(&pool, &link(&day), 422).await?;
    names(
        &error,
        "work_center_shift_calendar",
        "shift_calendar_id",
        "no shift calendar",
    )?;
    let error = put(&pool, &link(&night), json!({"weekday":1}), 422).await?;
    names(&error, "work_center_shift_calendar", "weekday", "Unknown")?;
    let saved = put(&pool, &link(&night), json!({}), 200).await?;
    assert_eq!(saved["shift_calendar_id"], night["id"]);
    assert_eq!(put(&pool, &link(&night), saved.clone(), 200).await?, saved);
    let mut after = rows(&pool, "work_center_shift_calendar").await?;
    assert_eq!(after.len(), 3);
    after.retain(|r| *r != saved);
    assert_eq!(after, before);
    let removed = delete(&pool, &link(&day), 200).await?;
    assert_eq!(removed["shift_calendar_id"], day["id"]);
    delete(&pool, &link(&day), 404).await?;
    plan(&pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_routing_step_changes_the_next_plan_and_schedule(pool: PgPool) -> Result<()> {
    catalog(&pool, true).await?;
    let step = row(&pool, "bom_operation", "number", "BOM-PUMP-PLANT-A-10").await?;
    let machine = row(&pool, "work_center", "number", "MACH").await?;
    let idle = row(&pool, "work_center", "number", "IDLE").await?;
    let others = rows(&pool, "bom_operation").await?;
    let path = format!("/api/catalog/bom-operation/{}", id(&step));
    for (field, value, text) in [
        ("setup_time", json!("-1"), "nonnegative"),
        ("setup_time", json!("NaN"), "decimal string"),
        ("run_rate", json!("0"), "positive"),
        ("run_rate", json!("-4"), "positive"),
        (
            "work_center_id",
            json!(Uuid::now_v7().to_string()),
            "existing",
        ),
        ("work_center_id", Value::Null, "uuid"),
        ("optional", json!(1), "boolean"),
        ("line_number", json!(99), "cannot change"),
        // The step would have no hours in MRP and no resource in the scheduler.
        ("work_center_id", idle["id"].clone(), "zero capacity"),
    ] {
        let mut bad = step.clone();
        bad[field] = value;
        names(
            &put(&pool, &path, bad, 422).await?,
            "bom_operation",
            field,
            text,
        )?;
    }
    let mut next = only(
        &step,
        &[
            "setup_time",
            "run_rate",
            "work_center_id",
            "optional",
            "operation_yield_pct",
        ],
    );
    next["setup_time"] = json!("1800");
    next["run_rate"] = json!("30");
    next["work_center_id"] = machine["id"].clone();
    next["optional"] = json!(true);
    let saved = put(&pool, &path, next, 200).await?;
    assert_eq!(saved["setup_time"], "1800");
    assert_eq!(saved["optional"], true);
    assert_eq!(saved["line_number"], step["line_number"]);
    unchanged(&pool, "bom_operation", &others, &step).await?;
    let doc = plan(&pool).await?;
    let load = doc["mrp_planned_order_load"]
        .as_array()
        .context("loads")?
        .iter()
        .find(|r| r["bom_operation_id"] == step["id"])
        .context("load")?;
    assert_eq!(load["work_center_id"], machine["id"]);
    let doc = schedule(&pool).await?;
    let work = doc["sched_operation_schedule"]
        .as_array()
        .context("steps")?
        .iter()
        .find(|r| r["bom_operation_id"] == step["id"])
        .context("scheduled step")?;
    assert_eq!(work["setup_s"], 1800);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_step_cannot_move_to_a_center_without_a_resource(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    let step = row(&pool, "bom_operation", "number", "BOM-PUMP-PLANT-A-10").await?;
    let idle = row(&pool, "work_center", "number", "IDLE").await?;
    let day = row(&pool, "shift_calendar", "code", "DAY").await?;
    let link = format!(
        "/api/catalog/work-center-shift-calendar/{}/{}",
        id(&idle),
        id(&day)
    );
    put(&pool, &link, json!({}), 200).await?;
    let path = format!("/api/catalog/bom-operation/{}", id(&step));
    let mut next = step.clone();
    next["work_center_id"] = idle["id"].clone();
    let error = put(&pool, &path, next.clone(), 422).await?;
    names(
        &error,
        "bom_operation",
        "work_center_id",
        "no resource or group",
    )?;
    // Without resources the step was already impossible to schedule.
    sqlx::query("DELETE FROM sched_resource")
        .execute(&pool)
        .await?;
    put(&pool, &path, next, 200).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_component_line_changes_the_next_requirement(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    let bearing = row(
        &pool,
        "bom_operation_line",
        "number",
        "BOM-PUMP-PLANT-A-10-2",
    )
    .await?;
    let rotor = row(
        &pool,
        "bom_operation_line",
        "number",
        "BOM-PUMP-PLANT-A-10-1",
    )
    .await?;
    let others = rows(&pool, "bom_operation_line").await?;
    let path = format!("/api/catalog/bom-operation-line/{}", id(&bearing));
    for (field, value, text) in [
        ("quantity_per_unit", json!("-1"), "nonnegative"),
        ("quantity_per_unit", json!("0.0000001"), "numeric(18,6)"),
        ("component_yield_pct", json!("-0.1"), "above 0"),
        ("component_yield_pct", json!("101"), "at most 100"),
        ("component_yield_pct", Value::Null, "decimal string"),
        // Planning needs a positive quantity for each input.
        ("quantity_per_unit", json!("0"), "quantity_per_unit"),
        ("quantity_per_unit", Value::Null, "quantity_per_unit"),
    ] {
        let mut bad = bearing.clone();
        bad[field] = value;
        names(
            &put(&pool, &path, bad, 422).await?,
            "bom_operation_line",
            field,
            text,
        )?;
    }
    let need = |doc: &Value| -> Result<f64> {
        let mut total = 0.0;
        for row in doc["mrp_requirement"].as_array().context("requirements")? {
            if row["bom_operation_line_id"] == bearing["id"] {
                total += row["required_qty"]
                    .as_str()
                    .context("qty")?
                    .parse::<f64>()?;
            }
        }
        Ok(total)
    };
    let first = need(&plan(&pool).await?)?;
    assert!(first > 0.0);
    let next =
        json!({"quantity_per_unit":"3","component_yield_pct":"50","variable_consumption":true});
    let saved = put(&pool, &path, next.clone(), 200).await?;
    assert_eq!(saved["component_yield_pct"], "50");
    unchanged(&pool, "bom_operation_line", &others, &bearing).await?;
    assert_eq!(need(&plan(&pool).await?)?, first * 3.0);

    // The error on the other line existed before, so it does not block this edit.
    sqlx::query("UPDATE bom_operation_line SET quantity_per_unit=0 WHERE id=$1::uuid")
        .bind(id(&rotor))
        .execute(&pool)
        .await?;
    put(&pool, &path, next, 200).await?;
    let bad =
        json!({"quantity_per_unit":"0","component_yield_pct":"100","variable_consumption":false});
    let error = put(&pool, &path, bad, 422).await?;
    names(
        &error,
        "bom_operation_line",
        "quantity_per_unit",
        "BOM-PUMP-PLANT-A-10-2",
    )
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_resource_keeps_a_usable_calendar(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    let resource = row(&pool, "sched_resource", "code", "ASSY").await?;
    let others = rows(&pool, "sched_resource").await?;
    let empty = row(&pool, "shift_calendar", "code", "EMPTY").await?;
    let night = row(&pool, "shift_calendar", "code", "NIGHT").await?;
    let path = format!("/api/catalog/sched-resource/{}", id(&resource));
    for (field, value, text) in [
        ("efficiency_factor", json!("0"), "positive"),
        ("efficiency_factor", json!("0.00001"), "numeric(7,4)"),
        ("active", json!("true"), "boolean"),
        (
            "shift_calendar_id",
            json!(Uuid::now_v7().to_string()),
            "existing",
        ),
        ("shift_calendar_id", empty["id"].clone(), "no working time"),
        ("resource_type", json!("tooling"), "cannot change"),
    ] {
        let mut bad = resource.clone();
        bad[field] = value;
        names(
            &put(&pool, &path, bad, 422).await?,
            "sched_resource",
            field,
            text,
        )?;
    }
    sqlx::query("UPDATE shift_calendar SET active=false WHERE code='NIGHT'")
        .execute(&pool)
        .await?;
    let mut next = only(
        &resource,
        &["efficiency_factor", "active", "shift_calendar_id"],
    );
    next["shift_calendar_id"] = night["id"].clone();
    let error = put(&pool, &path, next.clone(), 422).await?;
    names(
        &error,
        "sched_resource",
        "shift_calendar_id",
        "no active calendar",
    )?;
    // An inactive resource needs no hours.
    next["active"] = json!(false);
    put(&pool, &path, next.clone(), 200).await?;
    next["active"] = json!(true);
    put(&pool, &path, next.clone(), 422).await?;
    next["shift_calendar_id"] = resource["shift_calendar_id"].clone();
    next["efficiency_factor"] = json!("0.5");
    let saved = put(&pool, &path, next, 200).await?;
    assert_eq!(saved["efficiency_factor"], "0.5");
    unchanged(&pool, "sched_resource", &others, &resource).await?;
    plan(&pool).await?;
    let doc = schedule(&pool).await?;
    let step = row(&pool, "bom_operation", "number", "BOM-PUMP-PLANT-A-10").await?;
    let work = doc["sched_operation_schedule"]
        .as_array()
        .context("steps")?
        .iter()
        .find(|r| r["bom_operation_id"] == step["id"])
        .context("step")?;
    let quantity: f64 = doc["sched_order"]
        .as_array()
        .context("orders")?
        .iter()
        .find(|o| o["id"] == work["sched_order_id"])
        .and_then(|o| o["qty"].as_str())
        .context("quantity")?
        .parse()?;
    // At 60 units per hour each unit takes one minute, or two at half speed.
    assert_eq!(work["run_s"].as_f64(), Some(quantity * 120.0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_shift_calendar_is_created_changed_and_deleted(pool: PgPool) -> Result<()> {
    const PATH: &str = "/api/catalog/shift-calendar";
    catalog(&pool, false).await?;
    let before = rows(&pool, "shift_calendar").await?;
    let new = json!({"code":"LATE","name":"Late shift","active":true});
    for (field, value, text) in [
        ("code", json!("DAY"), "Another"),
        ("code", Value::Null, "text"),
        ("active", json!(0), "boolean"),
        ("id", json!(Uuid::now_v7().to_string()), "server assigns"),
    ] {
        let mut bad = new.clone();
        bad[field] = value;
        names(
            &post(&pool, PATH, bad, 422).await?,
            "shift_calendar",
            field,
            text,
        )?;
    }
    let error = post(&pool, PATH, json!({"code":"LATE","name":"Late"}), 422).await?;
    names(&error, "shift_calendar", "active", "required")?;
    let late = post(&pool, PATH, new, 200).await?;
    unchanged(&pool, "shift_calendar", &before, &late).await?;
    let path = format!("{PATH}/{}", id(&late));
    let saved = put(&pool, &path, json!({"name":"Evening","active":false}), 200).await?;
    assert_eq!(saved["name"], "Evening");
    assert_eq!(saved["code"], "LATE");
    let mut renamed = saved.clone();
    renamed["code"] = json!("EVE");
    names(
        &put(&pool, &path, renamed, 422).await?,
        "shift_calendar",
        "code",
        "cannot change",
    )?;
    assert_eq!(delete(&pool, &path, 200).await?, saved);
    assert_eq!(rows(&pool, "shift_calendar").await?, before);

    let day = row(&pool, "shift_calendar", "code", "DAY").await?;
    let path = format!("{PATH}/{}", id(&day));
    let error = put(&pool, &path, json!({"name":"DAY","active":false}), 422).await?;
    names(&error, "shift_calendar", "active", "")?;
    let error = delete(&pool, &path, 409).await?;
    let message = error["message"].as_str().context("message")?;
    for table in [
        "shift_calendar_window",
        "work_center_shift_calendar",
        "sched_resource",
    ] {
        assert!(message.contains(table), "{message}");
    }
    assert!(!message.contains("shift_calendar_exception"), "{message}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn deactivating_a_calendar_of_an_active_resource_is_refused(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    // With other shifts for MRP, only the scheduler reads this calendar.
    sqlx::query(
        "UPDATE work_center_shift_calendar SET shift_calendar_id=(SELECT id FROM shift_calendar WHERE code='NIGHT')",
    )
        .execute(&pool)
        .await?;
    let day = row(&pool, "shift_calendar", "code", "DAY").await?;
    let path = format!("/api/catalog/shift-calendar/{}", id(&day));
    let off = json!({"name":"DAY","active":false});
    let error = put(&pool, &path, off.clone(), 422).await?;
    names(&error, "shift_calendar", "active", "no active calendar")?;
    sqlx::query("UPDATE sched_resource SET active=false")
        .execute(&pool)
        .await?;
    put(&pool, &path, off, 200).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_shift_window_changes_without_its_siblings(pool: PgPool) -> Result<()> {
    const PATH: &str = "/api/catalog/shift-calendar-window";
    catalog(&pool, true).await?;
    let day = row(&pool, "shift_calendar", "code", "DAY").await?;
    let empty = row(&pool, "shift_calendar", "code", "EMPTY").await?;
    let before = rows(&pool, "shift_calendar_window").await?;
    let new = json!({"shift_calendar_id":id(&day),"weekday":5,"start_time":"08:00",
        "end_time":"12:00","duration_s":null});
    for (field, value, text) in [
        ("weekday", json!(7), "0 (Monday) to 6 (Sunday)"),
        ("weekday", json!("1"), "smallint"),
        ("start_time", json!("25:00"), "HH:MM"),
        ("duration_s", json!(3600), "exactly one"),
        ("end_time", Value::Null, "exactly one"),
        (
            "shift_calendar_id",
            json!(Uuid::now_v7().to_string()),
            "existing",
        ),
    ] {
        let mut bad = new.clone();
        bad[field] = value;
        names(
            &post(&pool, PATH, bad, 422).await?,
            "shift_calendar_window",
            field,
            text,
        )?;
    }
    let mut long = new.clone();
    long["end_time"] = Value::Null;
    long["duration_s"] = json!(86401);
    names(
        &post(&pool, PATH, long, 422).await?,
        "shift_calendar_window",
        "duration_s",
        "1 to 86400",
    )?;
    let saturday = post(&pool, PATH, new.clone(), 200).await?;
    assert_eq!(saturday["end_time"], "12:00:00");
    unchanged(&pool, "shift_calendar_window", &before, &saturday).await?;
    // An identical window would make the import key ambiguous.
    let error = post(&pool, PATH, new, 422).await?;
    names(&error, "shift_calendar_window", "weekday", "Another")?;

    let (date, hours) = first_load(&plan(&pool).await?)?;
    assert!(hours.iter().all(|s| *s == 28800), "{hours:?}");
    let weekday = chrono::Datelike::weekday(&date).num_days_from_monday();
    let window = before
        .iter()
        .find(|w| w["shift_calendar_id"] == day["id"] && w["weekday"] == weekday)
        .context("window")?;
    let path = format!("{PATH}/{}", id(window));
    let mut moved = window.clone();
    moved["shift_calendar_id"] = empty["id"].clone();
    names(
        &put(&pool, &path, moved, 422).await?,
        "shift_calendar_window",
        "shift_calendar_id",
        "cannot change",
    )?;
    let four = json!({"weekday":weekday,"start_time":"08:00","end_time":null,"duration_s":14400});
    let saved = put(&pool, &path, four, 200).await?;
    assert_eq!(saved["shift_calendar_id"], day["id"]);
    let doc = plan(&pool).await?;
    let hours = capacity_on(&doc, &date.to_string());
    assert!(
        !hours.is_empty() && hours.iter().all(|s| *s == 14400),
        "{hours:?}"
    );

    let mut removed = 0;
    let windows = rows(&pool, "shift_calendar_window").await?;
    let windows: Vec<_> = windows
        .iter()
        .filter(|w| w["shift_calendar_id"] == day["id"])
        .collect();
    let (last, rest) = windows.split_last().context("windows")?;
    for window in rest {
        delete(&pool, &format!("{PATH}/{}", id(window)), 200).await?;
        removed += 1;
    }
    assert_eq!(removed, 5);
    let error = delete(&pool, &format!("{PATH}/{}", id(last)), 422).await?;
    names(&error, "shift_calendar_window", "id", "zero capacity")?;
    assert_eq!(rows(&pool, "shift_calendar_window").await?.len(), 6);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_shift_exception_closes_hours_for_the_next_run(pool: PgPool) -> Result<()> {
    const PATH: &str = "/api/catalog/shift-calendar-exception";
    catalog(&pool, true).await?;
    let day = row(&pool, "shift_calendar", "code", "DAY").await?;
    let (date, _) = first_load(&plan(&pool).await?)?;
    let start = format!("{date}T08:00:00Z");
    let new = json!({"shift_calendar_id":id(&day),"start_at":start,
        "end_at":format!("{date}T12:00:00Z"),"available":false,"reason":"Stocktaking"});
    for (field, value, text) in [
        ("end_at", json!(start), "after start_at"),
        ("start_at", json!("2026-01-05"), "UTC offset"),
        ("available", Value::Null, "boolean"),
        ("reason", json!(4), "text"),
    ] {
        let mut bad = new.clone();
        bad[field] = value;
        names(
            &post(&pool, PATH, bad, 422).await?,
            "shift_calendar_exception",
            field,
            text,
        )?;
    }
    let closed = post(&pool, PATH, new.clone(), 200).await?;
    assert_eq!(closed["start_at"], format!("{date}T08:00:00.000000Z"));
    let other = json!({"shift_calendar_id":id(&day),"start_at":"2027-02-05T08:00:00Z",
        "end_at":"2027-02-05T12:00:00Z","available":true,"reason":null});
    post(&pool, PATH, other, 200).await?;
    let found = capacity_on(&plan(&pool).await?, &date.to_string());
    assert!(
        !found.is_empty() && found.iter().all(|s| *s == 14400),
        "{found:?}"
    );
    let siblings = rows(&pool, "shift_calendar_exception").await?;
    let path = format!("{PATH}/{}", id(&closed));
    let mut shorter = only(&new, &["start_at", "end_at", "available", "reason"]);
    shorter["end_at"] = json!(format!("{date}T09:00:00Z"));
    put(&pool, &path, shorter, 200).await?;
    unchanged(&pool, "shift_calendar_exception", &siblings, &closed).await?;
    let found = capacity_on(&plan(&pool).await?, &date.to_string());
    assert!(
        !found.is_empty() && found.iter().all(|s| *s == 25200),
        "{found:?}"
    );
    // An active resource would disappear from the schedule without a message.
    let mut always = only(&new, &["start_at", "end_at", "available", "reason"]);
    always["end_at"] = json!("2036-01-01T00:00:00Z");
    let error = put(&pool, &path, always, 422).await?;
    names(
        &error,
        "shift_calendar_exception",
        "end_at",
        "no working time",
    )?;
    delete(&pool, &path, 200).await?;
    assert_eq!(rows(&pool, "shift_calendar_exception").await?.len(), 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_calendar_changes_working_days_but_not_the_time_zone(pool: PgPool) -> Result<()> {
    const PATH: &str = "/api/catalog/calendar";
    catalog(&pool, false).await?;
    same_day_transfer(&pool).await?;
    let before = rows(&pool, "calendar").await?;
    let new = json!({"code":"SPARE","name":"Spare","workday_mask":31,"active":true});
    for (field, value, text) in [
        ("workday_mask", json!(0), "1 to 127"),
        ("workday_mask", json!(128), "1 to 127"),
        ("workday_mask", json!("31"), "smallint"),
        ("name", Value::Null, "text"),
        ("code", json!("DEMO-DC"), "Another"),
        ("timezone", json!("UTC"), "/api/setting/timezone"),
    ] {
        let mut bad = new.clone();
        bad[field] = value;
        names(&post(&pool, PATH, bad, 422).await?, "calendar", field, text)?;
    }
    let spare = post(&pool, PATH, new, 200).await?;
    unchanged(&pool, "calendar", &before, &spare).await?;
    let path = format!("{PATH}/{}", id(&spare));
    // The stored time zone is accepted so that a complete row can be sent back.
    let mut next = spare.clone();
    next["name"] = json!("Reserve");
    assert_eq!(put(&pool, &path, next.clone(), 200).await?, next);
    next["timezone"] = json!("Europe/Berlin");
    names(
        &put(&pool, &path, next, 422).await?,
        "calendar",
        "timezone",
        "/api/setting/timezone",
    )?;
    delete(&pool, &path, 200).await?;

    let plant = row(&pool, "calendar", "code", "DEMO-PLANT").await?;
    let warehouse = row(&pool, "calendar", "code", "DEMO-DC").await?;
    let path = format!("{PATH}/{}", id(&warehouse));
    let error = delete(&pool, &path, 409).await?;
    let message = error["message"].as_str().context("message")?;
    assert!(message.contains("location_calendar"), "{message}");
    assert!(!message.contains("vendor_calendar"), "{message}");
    let week = |mask: i32, active: bool| json!({"name":"DC","workday_mask":mask,"active":active});
    let error = put(&pool, &path, week(127, false), 422).await?;
    names(&error, "calendar", "active", "no working calendar")?;
    put(&pool, &path, week(2, true), 200).await?;
    // A transfer on the same day needs a day when both sites work.
    let monday = json!({"name":"Plant","workday_mask":1,"active":true});
    let error = put(&pool, &format!("{PATH}/{}", id(&plant)), monday, 422).await?;
    names(&error, "calendar", "workday_mask", "item PUMP at site DC")?;
    let doc = plan(&pool).await?;
    for order in doc["mrp_planned_order"].as_array().context("orders")? {
        if order["order_type"] == "transfer" {
            let date: chrono::NaiveDate =
                order["receipt_date"].as_str().context("date")?.parse()?;
            assert_eq!(chrono::Datelike::weekday(&date), chrono::Weekday::Tue);
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_calendar_day_is_set_and_removed(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    let calendar = row(&pool, "calendar", "code", "DEMO-DC").await?;
    let path = |date: &str| format!("/api/catalog/calendar-exception/{}/{date}", id(&calendar));
    let transfer = |doc: &Value| {
        doc["mrp_planned_order"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["order_type"] == "transfer")
            .and_then(|o| o["receipt_date"].as_str().map(str::to_owned))
    };
    let first = transfer(&plan(&pool).await?).context("receipt")?;
    let error = put(
        &pool,
        &path(&first),
        json!({"working_day":null,"reason":null}),
        422,
    )
    .await?;
    names(&error, "calendar_exception", "working_day", "boolean")?;
    let mut closed = json!({"working_day":false,"reason":"Holiday"});
    let saved = put(&pool, &path(&first), closed.clone(), 200).await?;
    assert_eq!(saved["exception_date"], json!(first));
    let other = put(&pool, &path("2027-05-01"), closed.clone(), 200).await?;
    assert_ne!(transfer(&plan(&pool).await?), Some(first.clone()));
    closed["reason"] = Value::Null;
    put(&pool, &path(&first), closed, 200).await?;
    assert_eq!(rows(&pool, "calendar_exception").await?.len(), 2);
    delete(&pool, &path(&first), 200).await?;
    delete(&pool, &path(&first), 404).await?;
    assert_eq!(rows(&pool, "calendar_exception").await?, [other]);
    assert_eq!(transfer(&plan(&pool).await?), Some(first));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_closed_day_cannot_remove_the_last_shared_day(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    sqlx::query("UPDATE item_source SET lead_time_days=0")
        .execute(&pool)
        .await?;
    // Outside their normal weeks both sites open together on two Wednesdays.
    let today: chrono::NaiveDate = sqlx::query_scalar("SELECT current_date")
        .fetch_one(&pool)
        .await?;
    let late = today + chrono::Days::new(200);
    let first = late
        .iter_days()
        .find(|d| chrono::Datelike::weekday(d) == chrono::Weekday::Wed)
        .context("Wednesday")?;
    let last = first + chrono::Days::new(28);
    sqlx::query("UPDATE calendar SET workday_mask=CASE code WHEN 'DEMO-DC' THEN 1 ELSE 2 END")
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO calendar_exception(calendar_id,exception_date,working_day)
         SELECT id,d,true FROM calendar, unnest(ARRAY[$1,$2]) d",
    )
    .bind(first)
    .bind(last)
    .execute(&pool)
    .await?;
    let calendar = row(&pool, "calendar", "code", "DEMO-DC").await?;
    let path = |date| format!("/api/catalog/calendar-exception/{}/{date}", id(&calendar));
    let closed = json!({"working_day":false,"reason":null});
    put(&pool, &path(first), closed.clone(), 200).await?;
    let error = put(&pool, &path(last), closed, 422).await?;
    names(
        &error,
        "calendar_exception",
        "working_day",
        "no common working day",
    )?;
    let error = delete(&pool, &path(last), 422).await?;
    names(
        &error,
        "calendar_exception",
        "exception_date",
        "no common working day",
    )
}

#[sqlx::test(migrations = "../../migrations")]
async fn sites_and_vendors_change_their_calendar(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    let site = row(&pool, "location", "number", "DC").await?;
    let bin = row(&pool, "location", "number", "DC-BIN").await?;
    let vendor = row(&pool, "vendor", "number", "DEMO-V").await?;
    let plant = row(&pool, "calendar", "code", "DEMO-PLANT").await?;
    let own = row(&pool, "calendar", "code", "DEMO-DC").await?;
    let before = rows(&pool, "location_calendar").await?;
    let path = |table: &str, key: &Value| format!("/api/catalog/{table}/{}", id(key));
    let to = |calendar: &Value| json!({"calendar_id":id(calendar)});
    for table in ["location-calendar", "vendor-calendar"] {
        let key = if table == "location-calendar" {
            &site
        } else {
            &vendor
        };
        for (value, text) in [
            (Value::Null, "uuid"),
            (json!(Uuid::now_v7().to_string()), "existing"),
        ] {
            let error = put(&pool, &path(table, key), json!({"calendar_id":value}), 422).await?;
            names(&error, &table.replace('-', "_"), "calendar_id", text)?;
        }
    }
    let error = put(&pool, &path("location-calendar", &bin), to(&plant), 422).await?;
    names(&error, "location_calendar", "site_location_id", "site")?;
    let saved = put(&pool, &path("location-calendar", &site), to(&plant), 200).await?;
    assert_eq!(saved["calendar_id"], plant["id"]);
    let after = rows(&pool, "location_calendar").await?;
    assert_eq!(after.len(), before.len());
    // Every run stops at a site without a calendar.
    let error = delete(&pool, &path("location-calendar", &site), 422).await?;
    names(
        &error,
        "location_calendar",
        "site_location_id",
        "no working calendar",
    )?;
    let removed = delete(&pool, &path("vendor-calendar", &vendor), 200).await?;
    assert_eq!(removed["calendar_id"], plant["id"]);
    let saved = put(&pool, &path("vendor-calendar", &vendor), to(&own), 200).await?;
    assert_eq!(saved["vendor_id"], vendor["id"]);
    plan(&pool).await?;
    sqlx::query("UPDATE calendar SET active=false WHERE code='DEMO-DC'")
        .execute(&pool)
        .await?;
    let error = put(&pool, &path("location-calendar", &site), to(&own), 422).await?;
    names(
        &error,
        "location_calendar",
        "calendar_id",
        "no working calendar",
    )
}

#[sqlx::test(migrations = "../../migrations")]
async fn earlier_errors_do_not_block_a_repair_or_hide_a_new_error(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    same_day_transfer(&pool).await?;
    // The transfer has no common day and the plant step has no shifts.
    sqlx::raw_sql(
        "UPDATE calendar SET workday_mask=CASE code WHEN 'DEMO-DC' THEN 1 ELSE 2 END;
         DELETE FROM work_center_shift_calendar WHERE work_center_id=(SELECT id FROM work_center WHERE number='MACH')",
    )
    .execute(&pool)
    .await?;
    let machine = row(&pool, "work_center", "number", "MACH").await?;
    let assembly = row(&pool, "work_center", "number", "ASSY").await?;
    let day = row(&pool, "shift_calendar", "code", "DAY").await?;
    let night = row(&pool, "shift_calendar", "code", "NIGHT").await?;
    let link = |center: &Value, shift: &Value| {
        format!(
            "/api/catalog/work-center-shift-calendar/{}/{}",
            id(center),
            id(shift)
        )
    };
    put(&pool, &link(&assembly, &night), json!({}), 200).await?;
    delete(&pool, &link(&assembly, &night), 200).await?;
    let error = delete(&pool, &link(&assembly, &day), 422).await?;
    names(
        &error,
        "work_center_shift_calendar",
        "work_center_id",
        "BOM-PUMP-PLANT-A-10",
    )?;
    put(&pool, &link(&machine, &day), json!({}), 200).await?;
    let plant = row(&pool, "calendar", "code", "DEMO-PLANT").await?;
    let path = format!("/api/catalog/calendar/{}", id(&plant));
    put(
        &pool,
        &path,
        json!({"name":"Plant","workday_mask":3,"active":true}),
        200,
    )
    .await?;
    plan(&pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_missing_site_calendar_does_not_hide_the_other_errors(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    sqlx::raw_sql(
        "DELETE FROM location_calendar; DELETE FROM work_center_shift_calendar;
         UPDATE item_source SET min_order_qty=6, max_order_qty=7, order_multiple=5
         WHERE source_type='buy'",
    )
    .execute(&pool)
    .await?;
    // The shifts and lots were wrong before, so the site can get its calendar.
    let site = row(&pool, "location", "number", "PLANT").await?;
    let calendar = row(&pool, "calendar", "code", "DEMO-PLANT").await?;
    put(
        &pool,
        &format!("/api/catalog/location-calendar/{}", id(&site)),
        json!({"calendar_id":id(&calendar)}),
        200,
    )
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_unlimited_center_still_needs_opening_hours(pool: PgPool) -> Result<()> {
    catalog(&pool, true).await?;
    sqlx::raw_sql("DELETE FROM sched_resource; UPDATE work_center SET plan_capacity=false")
        .execute(&pool)
        .await?;
    let center = row(&pool, "work_center", "number", "ASSY").await?;
    let day = row(&pool, "shift_calendar", "code", "DAY").await?;
    let link = format!(
        "/api/catalog/work-center-shift-calendar/{}/{}",
        id(&center),
        id(&day)
    );
    let error = delete(&pool, &link, 422).await?;
    names(
        &error,
        "work_center_shift_calendar",
        "work_center_id",
        "capacity search exhausted",
    )
}

async fn activate(pool: &PgPool, code: &str, status: u16) -> Result<Value> {
    let mut calendar = row(pool, "calendar", "code", code).await?;
    calendar["active"] = json!(true);
    let path = format!("/api/catalog/calendar/{}", id(&calendar));
    put(pool, &path, calendar, status).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn sites_that_supply_each_other_get_their_calendars_back_in_turn(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    // The plant supplies pumps to DC. Let DC supply shafts to the plant.
    sqlx::raw_sql(
        "INSERT INTO item_planning_policy(item_id,site_location_id,planning_method)
         SELECT i.id,l.id,'mrp' FROM item i, location l WHERE i.number='SHAFT' AND l.number='DC';
         INSERT INTO item_source(id,item_id,site_location_id,source_type,vendor_id)
         SELECT uuidv7(),i.id,l.id,'buy',v.id FROM item i, location l, vendor v
         WHERE i.number='SHAFT' AND l.number='DC';
         UPDATE item_source SET source_type='transfer', vendor_id=NULL,
             src_site_location_id=(SELECT id FROM location WHERE number='DC')
         WHERE item_id=(SELECT id FROM item WHERE number='SHAFT')
             AND site_location_id=(SELECT id FROM location WHERE number='PLANT')",
    )
    .execute(&pool)
    .await?;
    plan(&pool).await?;
    sqlx::query("UPDATE calendar SET active=false")
        .execute(&pool)
        .await?;
    activate(&pool, "DEMO-DC", 200).await?;
    activate(&pool, "DEMO-PLANT", 200).await?;
    plan(&pool).await?;

    // The conflict between both calendars also existed before.
    same_day_transfer(&pool).await?;
    sqlx::query(
        "UPDATE calendar SET active=false, workday_mask=CASE code WHEN 'DEMO-DC' THEN 1 ELSE 2 END",
    )
    .execute(&pool)
    .await?;
    activate(&pool, "DEMO-DC", 200).await?;
    activate(&pool, "DEMO-PLANT", 200).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_error_near_the_end_of_the_horizon_does_not_block_a_calendar(
    pool: PgPool,
) -> Result<()> {
    catalog(&pool, false).await?;
    // One working day per week extends the horizon to this unusable source.
    sqlx::raw_sql(
        "UPDATE calendar SET active=false, workday_mask=1 WHERE code='DEMO-PLANT';
         INSERT INTO item_source(id,item_id,site_location_id,source_type,bom_id,effective_at)
         SELECT uuidv7(),s.item_id,s.site_location_id,'make',b.id,now()+interval '240 days'
         FROM item_source s JOIN item i ON i.id=s.item_id, bom b
         WHERE i.number='ROTOR' AND b.number='BOM-PUMP'",
    )
    .execute(&pool)
    .await?;
    activate(&pool, "DEMO-PLANT", 200).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_setup_must_fit_the_scheduler_and_the_capacity_search(pool: PgPool) -> Result<()> {
    catalog(&pool, true).await?;
    let step = row(&pool, "bom_operation", "number", "BOM-PUMP-PLANT-A-10").await?;
    let path = format!("/api/catalog/bom-operation/{}", id(&step));
    let setup = |seconds: &str| {
        let mut next = step.clone();
        next["setup_time"] = json!(seconds);
        next
    };
    let error = put(&pool, &path, setup("2147483648"), 422).await?;
    names(&error, "bom_operation", "setup_time", "at most 2147483647")?;
    let error = put(&pool, &path, setup("60000000"), 422).await?;
    names(
        &error,
        "bom_operation",
        "setup_time",
        "capacity search exhausted",
    )?;
    // A long setup inside the search window still gives a plan.
    put(&pool, &path, setup("20000000"), 200).await?;
    plan(&pool).await?;
    // The same limit applies if a center loses hours.
    let center = row(&pool, "work_center", "number", "ASSY").await?;
    let error = put(
        &pool,
        &format!("/api/catalog/work-center/{}", id(&center)),
        capacity(true, json!("10")),
        422,
    )
    .await?;
    names(
        &error,
        "work_center",
        "capacity_limit_pct",
        "capacity search exhausted",
    )?;
    sqlx::query("UPDATE system_setting SET plan_capacity=false")
        .execute(&pool)
        .await?;
    put(&pool, &path, setup("60000000"), 200).await?;
    plan(&pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_date_in_the_path_needs_its_normal_form(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    let calendar = row(&pool, "calendar", "code", "DEMO-DC").await?;
    for date in ["0000-01-01", "+123-01-01", "-001-01-01", "2027-1-001"] {
        let path = format!("/api/catalog/calendar-exception/{}/{date}", id(&calendar));
        put(
            &pool,
            &path,
            json!({"working_day":false,"reason":null}),
            400,
        )
        .await?;
        delete(&pool, &path, 400).await?;
    }
    assert!(rows(&pool, "calendar_exception").await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_finished_job_needs_shifts_only_for_inputs_of_the_plan(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    sqlx::raw_sql(
        "INSERT INTO work_center_shift_calendar SELECT w.id,s.id FROM work_center w, shift_calendar s
         WHERE w.number='IDLE' AND s.code='NIGHT';
         INSERT INTO work_order(number,subsidiary_id,type_id,status_id,site_location_id,item_id,quantity, start_qty,built_quantity,uom_id)
         SELECT 'WO-1',l.subsidiary_id,1,s.id,l.id,i.id,5, 5,5,i.stock_uom_id
         FROM location l, item i, work_order_status s
         WHERE l.number='PLANT' AND i.number='PUMP' AND s.code='open';
         INSERT INTO work_order_operation(work_order_id,line_number,number,type_id,status_id,work_center_id,run_rate)
         SELECT w.id,10,'WO-1-10',1,s.id,c.id,60 FROM work_order w, work_order_operation_status s, work_center c
         WHERE s.code='open' AND c.number='IDLE';
         INSERT INTO work_order_operation_line(work_order_operation_id,line_number,number,type_id,status_id,item_id,expected_quantity,uom_id)
         SELECT o.id,1,'WO-1-10-1',t.id,s.id,NULL,5,i.stock_uom_id
         FROM work_order_operation o, work_order_operation_line_type t, work_order_operation_line_status s, item i
         WHERE t.code='input' AND s.code='open' AND i.number='BEARING'",
    )
    .execute(&pool)
    .await?;
    let idle = row(&pool, "work_center", "number", "IDLE").await?;
    let night = row(&pool, "shift_calendar", "code", "NIGHT").await?;
    let link = format!(
        "/api/catalog/work-center-shift-calendar/{}/{}",
        id(&idle),
        id(&night)
    );
    // MRP ignores a line without an item.
    delete(&pool, &link, 200).await?;
    plan(&pool).await?;
    put(&pool, &link, json!({}), 200).await?;
    // It also ignores a need after the horizon.
    sqlx::raw_sql(
        "UPDATE work_order_operation_line SET item_id=(SELECT id FROM item WHERE number='BEARING');
         UPDATE work_order_operation SET planned_start_at=now()+interval '5 years'",
    )
    .execute(&pool)
    .await?;
    delete(&pool, &link, 200).await?;
    plan(&pool).await?;
    put(&pool, &link, json!({}), 200).await?;
    sqlx::query("UPDATE work_order_operation SET planned_start_at=now()")
        .execute(&pool)
        .await?;
    let error = delete(&pool, &link, 422).await?;
    names(
        &error,
        "work_center_shift_calendar",
        "work_center_id",
        "WO-1-10",
    )
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_step_of_an_unplanned_item_needs_no_resource(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    sqlx::raw_sql(
        "UPDATE item_planning_policy SET planning_method='none' WHERE item_id=(SELECT id FROM item WHERE number='PUMP')
             AND site_location_id=(SELECT id FROM location WHERE number='PLANT');
         INSERT INTO work_center_shift_calendar SELECT w.id,s.id FROM work_center w, shift_calendar s
         WHERE w.number='IDLE' AND s.code='DAY'",
    )
    .execute(&pool)
    .await?;
    let mut step = row(&pool, "bom_operation", "number", "BOM-PUMP-PLANT-A-10").await?;
    step["work_center_id"] = row(&pool, "work_center", "number", "IDLE").await?["id"].clone();
    let path = format!("/api/catalog/bom-operation/{}", id(&step));
    put(&pool, &path, step, 200).await?;
    plan(&pool).await?;
    schedule(&pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_edit_does_not_wait_for_a_new_reference(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    let night = row(&pool, "shift_calendar", "code", "NIGHT").await?;
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO work_center_shift_calendar SELECT id,$1::uuid FROM work_center WHERE number='IDLE'",
    )
    .bind(id(&night))
    .execute(&mut *tx)
    .await?;
    let path = format!("/api/catalog/shift-calendar/{}", id(&night));
    let body = json!({"name":"Late","active":true});
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        put(&pool, &path, body, 200),
    )
    .await??;
    tx.commit().await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_open_job_without_dates_keeps_its_shifts(pool: PgPool) -> Result<()> {
    catalog(&pool, false).await?;
    sqlx::raw_sql(
        "INSERT INTO work_center_shift_calendar SELECT w.id,s.id FROM work_center w, shift_calendar s
         WHERE w.number='IDLE' AND s.code='NIGHT';
         INSERT INTO work_order(number,subsidiary_id,type_id,status_id,site_location_id,item_id,quantity, start_qty,uom_id)
         SELECT 'WO-1',l.subsidiary_id,1,s.id,l.id,i.id,5, 5,i.stock_uom_id
         FROM location l, item i, work_order_status s
         WHERE l.number='PLANT' AND i.number='PUMP' AND s.code='open';
         INSERT INTO work_order_operation(work_order_id,line_number,number,type_id,status_id,work_center_id,run_rate)
         SELECT w.id,10,'WO-1-10',1,s.id,c.id,60 FROM work_order w, work_order_operation_status s, work_center c
         WHERE s.code='open' AND c.number='IDLE'",
    )
    .execute(&pool)
    .await?;
    let idle = row(&pool, "work_center", "number", "IDLE").await?;
    let night = row(&pool, "shift_calendar", "code", "NIGHT").await?;
    let link = format!(
        "/api/catalog/work-center-shift-calendar/{}/{}",
        id(&idle),
        id(&night)
    );
    let error = delete(&pool, &link, 422).await?;
    names(
        &error,
        "work_center_shift_calendar",
        "shift_calendar_id",
        "WO-1-10",
    )?;
    // With dates on the job, MRP does not estimate its duration.
    sqlx::query("UPDATE work_order SET planned_start_at='2026-01-05Z',planned_end_at='2026-01-06Z',required_completion_at='2026-01-06Z'")
        .execute(&pool)
        .await?;
    delete(&pool, &link, 200).await?;
    // Capacity planning places the dated job, so its center needs hours.
    sqlx::query("UPDATE system_setting SET plan_capacity=true")
        .execute(&pool)
        .await?;
    put(&pool, &link, json!({}), 200).await?;
    let error = delete(&pool, &link, 422).await?;
    names(
        &error,
        "work_center_shift_calendar",
        "shift_calendar_id",
        "zero capacity",
    )
}
