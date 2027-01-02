#![expect(
    clippy::duplicate_mod,
    reason = "both fixtures of wamn-sim use the one of wamn-mrp"
)]

mod common;
#[path = "../../wamn-sim/tests/common/factory.rs"]
mod factory;
#[path = "../../wamn-sim/tests/common/mod.rs"]
mod fake;
#[path = "../../wamn-sim/tests/common/matrix.rs"]
mod matrix;
#[path = "../examples/openapi/mod.rs"]
mod openapi;

use anyhow::{Context, Result, ensure};
use matrix::{matrix_result, matrix_run};
use serde_json::{Value, json};
use sim_core::charts::CenterRow;
use sim_core::item_check::{CenterWeekRow, ItemCheckRow};
use sim_core::late_days::{LateKey, LateReason, LateReasonRow};
use sqlx::PgPool;

const FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/openapi.json");
const JSON: &str = "application/json";
const CSV: &str = "/api/demand-forecast.csv";
const DEMO: &str = include_str!("../../../examples/demo.json");

#[sqlx::test(migrations = "../../migrations")]
async fn the_service_returns_the_file_built_from_the_database(pool: PgPool) -> Result<()> {
    let reply = common::request(&pool, "GET", "/api/openapi.json", "", &[]).await?;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.content_type, JSON);
    let file = std::fs::read_to_string(FILE)?;
    ensure!(
        reply.body == file,
        "The service returned a different document."
    );
    ensure!(
        openapi::build(&mut *pool.acquire().await?).await? == file,
        "Regenerate docs/openapi.json."
    );
    let doc: Value = serde_json::from_str(&file)?;
    assert_eq!(doc["openapi"], "3.1.0");
    check(
        &doc,
        &doc["paths"]["/api/openapi.json"]["get"]["responses"]["200"]["content"][JSON]["schema"],
        &doc,
    )
}

fn check(doc: &Value, schema: &Value, value: &Value) -> Result<()> {
    // An import row has a type and also lists its keys as variants.
    if schema["type"].is_null()
        && let Some(variants) = schema["oneOf"].as_array().or(schema["anyOf"].as_array())
    {
        let faults: Vec<_> = variants
            .iter()
            .filter_map(|variant| check(doc, variant, value).err())
            .collect();
        ensure!(faults.len() < variants.len(), "No variant fits: {faults:?}");
        return Ok(());
    }
    if let Some(reference) = schema["$ref"].as_str() {
        let target = doc
            .pointer(reference.trim_start_matches('#'))
            .context("Missing schema")?;
        return check(doc, target, value).context(reference.to_owned());
    }
    let matches = |ty: &Value| match ty.as_str() {
        Some("object") => value.is_object(),
        Some("array") => value.is_array(),
        Some("string") => value.is_string(),
        Some("integer") => value.is_i64() || value.is_u64(),
        Some("number") => value.is_number(),
        Some("boolean") => value.is_boolean(),
        Some("null") => value.is_null(),
        _ => false,
    };
    let types = &schema["type"];
    ensure!(
        matches(types) || types.as_array().is_some_and(|ts| ts.iter().any(matches)),
        "Expected {types}"
    );
    if let Some(options) = schema["enum"].as_array() {
        ensure!(options.contains(value), "Unexpected value {value}");
    }
    if let Some(fields) = value.as_object() {
        for key in schema["required"].as_array().into_iter().flatten() {
            ensure!(
                fields.contains_key(key.as_str().context("Invalid field name")?),
                "Missing {key}"
            );
        }
        for (key, child) in fields {
            if let Some(property) = schema["properties"].get(key) {
                check(doc, property, child).with_context(|| key.clone())?;
            } else {
                ensure!(
                    schema["additionalProperties"] == true,
                    "Unexpected field {key}"
                );
            }
        }
    }
    if let Some(rows) = value.as_array() {
        for (i, row) in rows.iter().enumerate() {
            check(doc, &schema["items"], row).with_context(|| format!("Row {i}"))?;
        }
    }
    Ok(())
}

#[test]
fn the_small_demo_matches_the_import_request() -> Result<()> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(FILE)?)?;
    let schema = &doc["paths"]["/api/import"]["post"]["requestBody"]["content"][JSON]["schema"];
    check(&doc, schema, &serde_json::from_str(DEMO)?)
}

#[test]
fn an_import_row_needs_one_complete_key() -> Result<()> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(FILE)?)?;
    let rows = &doc["components"]["schemas"];
    assert_eq!(
        rows["import_sales_order_line"]["anyOf"],
        json!([{"required":["number"]}, {"required":["sales_order","line_number"]}])
    );
    assert_eq!(
        rows["import_unit_of_measure"]["anyOf"][1],
        json!({"required":["uom_type","base"],"properties":{"base":{"const":true}}})
    );
    assert_eq!(
        rows["import_location"]["anyOf"],
        json!([
            {"required":["site_location","number"]},
            {"required":["number"],"properties":{"site":{"const":true}}}
        ])
    );
    Ok(())
}

#[test]
fn item_sources_name_the_reference_for_each_source_type() -> Result<()> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(FILE)?)?;
    let note = doc["components"]["schemas"]["import_item_source"]["description"]
        .as_str()
        .context("Missing source references")?;
    for pair in [
        "vendor for buy",
        "bom for make",
        "src_site_location for transfer",
    ] {
        assert!(note.contains(pair), "Missing {pair}");
    }
    Ok(())
}

#[test]
fn import_keys_explain_how_omitted_values_match() -> Result<()> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(FILE)?)?;
    let rows = &doc["components"]["schemas"];
    assert_eq!(
        rows["import_demand_forecast"]["properties"]["scenario"]["default"],
        "baseline"
    );
    for name in ["import_item_source", "import_sched_resource_capability"] {
        let note = rows[name]["description"]
            .as_str()
            .context("Missing matching rule")?;
        assert!(note.contains("effective_at is null"), "{name}");
    }
    Ok(())
}

#[test]
fn both_shift_window_forms_explain_the_time_choice() -> Result<()> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(FILE)?)?;
    for name in [
        "import_shift_calendar_window",
        "nested_shift_calendar_window",
    ] {
        let note = doc["components"]["schemas"][name]["description"]
            .as_str()
            .context("Missing window rule")?;
        assert!(
            note.contains("exactly one of end_time and duration_s"),
            "{name}"
        );
    }
    Ok(())
}

struct Api {
    pool: PgPool,
    doc: Value,
}

impl Api {
    async fn call(&self, method: &str, path: &str, body: &str, status: u16) -> Result<Value> {
        let media = if path == CSV { "text/csv" } else { JSON };
        let reply = common::request(&self.pool, method, path, media, body.as_bytes()).await?;
        assert_eq!(reply.status, status, "{path} {}", reply.body);
        let route = match path {
            "/api/mrp/planned-order/firm" => path,
            _ if path.ends_with("/firm") => "/api/mrp/planned-order/{id}/firm",
            _ if path.ends_with("/convert") => "/api/mrp/firm-planned-order/{id}/convert",
            _ if path.starts_with("/api/simulation/table/") => "/api/simulation/table/{table}",
            "/api/simulation/run"
            | "/api/simulation/check"
            | "/api/simulation/setting"
            | "/api/simulation/delete" => path,
            _ if path.starts_with("/api/simulation/") && path.ends_with("/cancel") => {
                "/api/simulation/{id}/cancel"
            }
            _ if path.starts_with("/api/simulation/metric") => "/api/simulation/metric",
            _ if path.contains("/metric/distribution") => {
                "/api/simulation/{id}/metric/distribution"
            }
            _ if path.starts_with("/api/simulation/") && path.contains("/metric") => {
                "/api/simulation/{id}/metric"
            }
            _ if path.contains("/item-check") => "/api/simulation/{id}/item-check",
            _ if path.contains("/center-check") => "/api/simulation/{id}/center-check",
            _ if path.starts_with("/api/simulation/") => "/api/simulation/{id}",
            _ => path,
        };
        let operation = &self.doc["paths"][route][method.to_lowercase()];
        if status < 300 && method != "GET" {
            let input = if media == JSON {
                serde_json::from_str(body)?
            } else {
                Value::String(body.into())
            };
            check(
                &self.doc,
                &operation["requestBody"]["content"][media]["schema"],
                &input,
            )?;
        }
        let response = &operation["responses"][status.to_string()];
        let content = reply
            .content_type
            .split(';')
            .next()
            .context("Missing media type")?;
        let value = if content == "text/csv" {
            Value::String(reply.body)
        } else {
            serde_json::from_str(&reply.body)?
        };
        check(&self.doc, &response["content"][content]["schema"], &value)
            .with_context(|| format!("{method} {path} {status}"))?;
        Ok(value)
    }

    async fn get(&self, path: &str) -> Result<Value> {
        self.call("GET", path, "", 200).await
    }

    async fn post(&self, path: &str, body: &str) -> Result<Value> {
        self.call("POST", path, body, 200).await
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn planning_responses_match_the_document(pool: PgPool) -> Result<()> {
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    api.call(
        "PUT",
        "/api/setting/capacity",
        r#"{"plan_capacity":false,"capacity_limit_pct":90,"combine_days":7}"#,
        200,
    )
    .await?;
    api.call("PUT", "/api/setting/timezone", r#"{"timezone":"UTC"}"#, 200)
        .await?;
    api.get("/api/demo/catalog").await?;
    let schema = &api.doc["paths"]["/api/demo/catalog"]["get"]["responses"]["200"]["content"][JSON]
        ["schema"];
    assert!(
        check(&api.doc, schema, &serde_json::json!({})).is_err(),
        "Missing catalog tables must fail validation"
    );
    api.post("/api/import", DEMO).await?;
    api.post(
        "/api/import",
        r#"{
        "shift_calendar":[{"code":"DAY","name":"Day","shift_calendar_window":[
            {"weekday":0,"start_time":"08:00","end_time":"16:00"}]}],
        "sched_resource":[
            {"site_location":"PLANT","code":"A","name":"Assembly","resource_type":"work_center",
             "work_center":{"site_location":"PLANT","number":"ASSY"},"shift_calendar":"DAY"},
            {"site_location":"PLANT","code":"M","name":"Machining","resource_type":"work_center",
             "work_center":{"site_location":"PLANT","number":"MACH"},"shift_calendar":"DAY"}],
        "sched_bom_operation_policy":[
            {"bom_operation":"BOM-PUMP-PLANT-A-10","fixed_run_s":600},
            {"bom_operation":"BOM-ROTOR-PLANT-A-10","fixed_run_s":600}]
    }"#,
    )
    .await?;
    api.post(
        "/api/demo/demand",
        r#"{"site":"PLANT","start_date":"2026-01-05","items":1}"#,
    )
    .await?;
    let file = api.get(CSV).await?;
    api.post(CSV, file.as_str().context("Missing CSV")?).await?;
    let run = r#"{"snapshot_at":"2026-01-05T08:00:00Z"}"#;
    api.post(
        "/api/mrp/run",
        r#"{"snapshot_at":"2026-01-05T08:00:00Z","combine_days":"item"}"#,
    )
    .await?;
    api.post("/api/mrp/run", run).await?;
    let mrp = api.get("/api/mrp").await?;
    let planned = mrp["mrp_planned_order"][0]["id"]
        .as_str()
        .context("Missing order")?;
    let firm = api
        .post(&format!("/api/mrp/planned-order/{planned}/firm"), "{}")
        .await?;
    let id = firm["id"].as_str().context("Missing firm order")?;
    let ids = json!({"ids":[id, "00000000-0000-0000-0000-000000000000"]}).to_string();
    let unfirm = "/api/mrp/firm-planned-order/unfirm";
    assert_eq!(api.post(unfirm, &ids).await?["done"], 1);
    api.post(
        "/api/mrp/planned-order/firm",
        &json!({"ids":[planned]}).to_string(),
    )
    .await?;
    api.post(unfirm, r#"{"filters":{"status":"converted"}}"#)
        .await?;
    api.post(&format!("/api/mrp/firm-planned-order/{id}/convert"), "{}")
        .await?;
    api.post("/api/scheduling/run", run).await?;
    for path in [
        "/api/catalog",
        "/api/operations",
        "/api/mrp",
        "/api/scheduling",
        "/api/scheduling/summary",
    ] {
        api.get(path).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn errors_match_their_status_and_row_details(pool: PgPool) -> Result<()> {
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    api.call("POST", "/api/mrp/run", "[]", 400).await?;
    let large = " ".repeat(2 * 1024 * 1024 + 1);
    api.call("POST", "/api/mrp/run", &large, 413).await?;
    for (path, status) in [("/api/catalog", 405), ("/api/mrp/run", 415)] {
        let reply = common::request(&api.pool, "POST", path, "", b"{}").await?;
        assert_eq!(reply.status, status);
        let schema = &api.doc["components"]["schemas"][format!("Error{status}")];
        check(&api.doc, schema, &serde_json::from_str(&reply.body)?)?;
    }
    api.call(
        "POST",
        "/api/mrp/planned-order/00000000-0000-0000-0000-000000000000/firm",
        "{}",
        404,
    )
    .await?;
    api.call("POST", "/api/scheduling/run", "{}", 409).await?;
    api.call("POST", "/api/import", r#"{"item":[{"id":1}]}"#, 422)
        .await?;
    api.call(
        "POST",
        CSV,
        "item,site_location,bucket_date,quantity\nx,y,bad,1",
        422,
    )
    .await?;
    api.call("POST", "/api/demo/demand", r#"{"site":"unknown"}"#, 422)
        .await?;
    api.pool.close().await;
    api.call("GET", "/api/catalog", "", 500).await?;
    Ok(())
}

#[test]
fn both_table_reads_describe_pages_and_whole_read_limits() -> Result<()> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(FILE)?)?;
    for path in ["/api/mrp", "/api/scheduling"] {
        let table = &doc["paths"][format!("{path}/table/{{table}}")]["get"];
        for status in ["200", "400", "404", "500"] {
            assert!(table["responses"][status].is_object(), "{path} {status}");
        }
        for name in ["table", "run", "sort", "group_by", "limit", "offset"] {
            assert!(
                table["parameters"]
                    .as_array()
                    .context("Expected parameters")?
                    .iter()
                    .any(|p| p["name"] == name),
                "{name}"
            );
        }
        let filters = table["parameters"]
            .as_array()
            .context("Expected parameters")?
            .iter()
            .find(|p| p["name"] == "filters")
            .context("Expected filters")?;
        let description = filters["description"]
            .as_str()
            .context("Expected filter rules")?;
        assert!(description.contains("Timestamps cannot contain commas."));
        assert!(doc["paths"][path]["get"]["responses"]["422"].is_object());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn input_pages_document_only_their_tables_and_supported_sorts(pool: PgPool) -> Result<()> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(FILE)?)?;
    // Keep these examples independent of the list used to generate the document.
    for (path, table, key) in [
        ("catalog", "item_standard_cost", "item_source.source_type"),
        ("catalog", "item_source", "src_site_location.number"),
        ("catalog", "item_source", "vendor.number"),
        ("catalog", "item_source", "item.base_uom.code"),
        ("catalog", "bom_operation", "work_center.number"),
        ("catalog", "bom_operation_line", "item.number"),
        ("operations", "inventory", "location.number"),
        ("operations", "sales_order", "customer.number"),
        ("operations", "sales_order_line", "sales_order.number"),
        ("operations", "sales_order_line", "status.code"),
        ("operations", "purchase_order_line", "uom.code"),
    ] {
        let page = &doc["paths"][format!("/api/{path}/table/{{table}}")];
        assert!(
            page["x-readable-columns"][table]
                .as_array()
                .is_some_and(|keys| keys.contains(&json!(key))),
            "Missing {key} for {path}/{table}"
        );
    }
    for (path, group) in [("catalog", "Catalog"), ("operations", "Operations")] {
        let page = &doc["paths"][format!("/api/{path}/table/{{table}}")];
        let readable = page["x-readable-columns"]
            .as_object()
            .context("Missing readable sort keys")?;
        assert!(!readable.is_empty());
        let params = page["get"]["parameters"]
            .as_array()
            .context("Missing parameters")?;
        assert!(!params.iter().any(|p| p["name"] == "run"));
        let names = params
            .iter()
            .find(|p| p["name"] == "table")
            .context("Missing table")?;
        let tables = doc["components"]["schemas"][group]["properties"]
            .as_object()
            .context("Missing tables")?;
        let listed = names["schema"]["enum"]
            .as_array()
            .context("Missing table names")?;
        assert_eq!(listed.len(), tables.len());
        for name in tables.keys() {
            assert!(listed.contains(&json!(name)), "{name}");
            if let Some(keys) = readable.get(name).and_then(Value::as_array) {
                let keys = keys
                    .iter()
                    .map(|k| k.as_str().context("Invalid sort key"))
                    .collect::<Result<Vec<_>>>()?;
                let url = format!("/api/{path}/table/{name}?sort={}", keys.join(","));
                let reply = common::request(&pool, "GET", &url, "", b"").await?;
                assert_eq!(reply.status, 200, "{url} {}", reply.body);
            }
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn documented_search_and_sort_keys_work_together(pool: PgPool) -> Result<()> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(FILE)?)?;
    for group in ["catalog", "operations", "mrp", "scheduling"] {
        let page = &doc["paths"][format!("/api/{group}/table/{{table}}")];
        let export = &doc["paths"][format!("/api/{group}/export/{{table}}")];
        let tables = page["get"]["parameters"][0]["schema"]["enum"]
            .as_array()
            .context("Tables")?;
        for table in tables {
            let name = table.as_str().context("Table name")?;
            let search = page["x-search-columns"][name]
                .as_array()
                .context("Missing search columns")?;
            let mut params = Vec::new();
            if !search.is_empty() {
                let columns = search
                    .iter()
                    .map(|k| k.as_str().context("Search key"))
                    .collect::<Result<Vec<_>>>()?;
                params.push(format!("search=test&search_in={}", columns.join(",")));
            }
            if let Some(keys) = page["x-readable-columns"][name].as_array() {
                let sort = keys
                    .iter()
                    .map(|k| k.as_str().context("Sort key"))
                    .collect::<Result<Vec<_>>>()?;
                params.push(format!("sort={}", sort.join(",")));
            }
            for route in ["table", "export"] {
                if route == "export" {
                    if export.is_null() {
                        continue;
                    }
                    assert_eq!(
                        export["x-search-columns"][name],
                        page["x-search-columns"][name]
                    );
                    assert_eq!(
                        export["x-sort-columns"][name],
                        page["x-readable-columns"][name]
                    );
                }
                let path = format!("/api/{group}/{route}/{name}?{}", params.join("&"));
                let response = common::request(&pool, "GET", &path, "", &[]).await?;
                assert_eq!(response.status, 200, "{path} {}", response.body);
            }
        }
    }
    Ok(())
}

#[test]
fn order_filters_document_scalar_and_list_types_by_column() -> Result<()> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(FILE)?)?;
    for route in [
        "/api/mrp/planned-order/firm",
        "/api/mrp/firm-planned-order/convert",
        "/api/mrp/firm-planned-order/unfirm",
    ] {
        let input = &doc["paths"][route]["post"]["requestBody"]["content"][JSON]["schema"];
        let props = &input["oneOf"][1]["properties"]["filters"]["properties"];
        let id = "00000000-0000-0000-0000-000000000000";
        for (field, good, bad) in [
            ("id", json!(id), json!(true)),
            ("vendor_id", json!(null), json!(12)),
            ("intercompany", json!(false), json!(1.5)),
            ("quantity", json!(1.5), json!(true)),
            ("receipt_date", json!("2026-01-05"), json!(false)),
        ] {
            let reference = props[field]["$ref"].as_str().context("Filter type")?;
            let variants = doc
                .pointer(reference.trim_start_matches('#'))
                .context("Filter schema")?["oneOf"]
                .as_array()
                .context("Scalar or list")?;
            let accepts = |value: &Value| variants.iter().any(|v| check(&doc, v, value).is_ok());
            assert!(accepts(&good), "{route} rejects {field}={good}");
            assert!(accepts(&json!([good, null])));
            assert!(!accepts(&bad), "{route} accepts {field}={bad}");
            assert!(!accepts(&json!([bad])), "{route} accepts {field}=[{bad}]");
        }
        check(&doc, &props["quantity_from"], &json!(1.5))?;
        assert!(check(&doc, &props["receipt_date_to"], &json!(false)).is_err());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn record_edits_match_their_documented_rows_and_errors(pool: PgPool) -> Result<()> {
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    api.post("/api/import", DEMO).await?;
    let send = async |method: &str, path: &str, route: &str, body: &Value, status: u16| {
        let text = body.to_string();
        let reply = common::request(&api.pool, method, path, JSON, text.as_bytes()).await?;
        ensure!(reply.status == status, "{method} {path} {}", reply.body);
        let operation = &api.doc["paths"][route][method.to_lowercase()];
        if status == 200 && method != "DELETE" {
            let input = &operation["requestBody"]["content"][JSON]["schema"];
            check(&api.doc, input, body)?;
        }
        let output = &operation["responses"][status.to_string()]["content"][JSON]["schema"];
        let value = serde_json::from_str(&reply.body)?;
        check(&api.doc, output, &value)?;
        anyhow::Ok::<Value>(value)
    };
    let catalog = api.get("/api/catalog").await?;
    for (table, path) in [
        ("item", "item"),
        ("work_center", "work-center"),
        ("bom_operation", "bom-operation"),
        ("bom_operation_line", "bom-operation-line"),
        ("calendar", "calendar"),
    ] {
        // Clients can send a complete stored row.
        let row = &catalog[table][0];
        let id = row["id"].as_str().context("id")?;
        let route = format!("/api/catalog/{path}/{{id}}");
        let saved = send(
            "PUT",
            &format!("/api/catalog/{path}/{id}"),
            &route,
            row,
            200,
        )
        .await?;
        assert_eq!(saved, *row);
    }
    let base = "/api/catalog/shift-calendar";
    let new = json!({"code":"DAY","name":"Day","active":true});
    let day = send("POST", base, base, &new, 200).await?;
    send("POST", base, base, &new, 422).await?;
    let id = day["id"].as_str().context("id")?;
    let window = "/api/catalog/shift-calendar-window";
    let row = json!({"shift_calendar_id":id,"weekday":0,"start_time":"08:00","end_time":null,"duration_s":60});
    send("POST", window, window, &row, 200).await?;
    let (path, route) = (format!("{base}/{id}"), format!("{base}/{{id}}"));
    send("DELETE", &path, &route, &Value::Null, 409).await?;
    let calendar = catalog["calendar"][0]["id"].as_str().context("id")?;
    let base = "/api/catalog/calendar-exception";
    let path = format!("{base}/{calendar}/2027-01-01");
    let route = format!("{base}/{{calendar_id}}/{{exception_date}}");
    let row = json!({"working_day":false,"reason":null});
    send("DELETE", &path, &route, &Value::Null, 404).await?;
    send("PUT", &path, &route, &row, 200).await?;
    send("DELETE", &path, &route, &Value::Null, 200).await?;

    let input = &api.doc["paths"]["/api/catalog/calendar"]["post"];
    let fields = &input["requestBody"]["content"][JSON]["schema"]["properties"];
    assert!(fields.get("timezone").is_none());
    let note = input["description"].as_str().context("description")?;
    assert!(note.contains("PUT /api/setting/timezone"), "{note}");
    Ok(())
}

#[test]
fn catalog_writes_require_every_mutable_field_and_return_the_read_schema() -> Result<()> {
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(FILE)?)?;
    for (path, table, method) in [
        ("/api/catalog/item-source", "item_source", "post"),
        ("/api/catalog/item-source/{id}", "item_source", "put"),
        (
            "/api/catalog/item-planning-policy/{item_id}/{site_location_id}",
            "item_planning_policy",
            "put",
        ),
    ] {
        let route = &doc["paths"][path];
        let input = &route[method]["requestBody"]["content"][JSON]["schema"];
        if method == "post" {
            assert!(input["properties"].get("id").is_none());
        }
        let qty = if table == "item_source" {
            "min_order_qty"
        } else {
            "fixed_order_qty"
        };
        let description = input["properties"][qty]["description"]
            .as_str()
            .context("quantity")?;
        assert!(description.contains("12.250000"), "{description}");
        let required = input["required"].as_array().context("Required fields")?;
        for field in doc["components"]["schemas"][table]["properties"]
            .as_object()
            .context("Read fields")?
            .keys()
        {
            let key = field == "id"
                || (method == "put" && matches!(field.as_str(), "item_id" | "site_location_id"));
            assert_eq!(required.contains(&json!(field)), !key, "{path} {field}");
        }
        for verb in [method, "delete"] {
            if verb == "delete" && method == "post" {
                continue;
            }
            assert_eq!(
                route[verb]["responses"]["200"]["content"][JSON]["schema"]["$ref"],
                format!("#/components/schemas/{table}")
            );
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cost_answers_match_the_document(pool: PgPool) -> Result<()> {
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    api.post("/api/import", DEMO).await?;
    let run = "/api/cost/standard/run";
    // Add a cycle of two items, so that every nested list occurs.
    sqlx::query(
        "INSERT INTO item_source (id, item_id, site_location_id, source_type, src_site_location_id)
         SELECT uuidv7(), item_id, src_site_location_id, 'transfer', site_location_id
         FROM item_source WHERE source_type = 'transfer'",
    )
    .execute(&api.pool)
    .await?;
    let error = api
        .call("POST", run, r#"{"date":"2026-01-05"}"#, 422)
        .await?;
    let codes: Vec<_> = error["errors"]
        .as_array()
        .context("errors")?
        .iter()
        .filter_map(|e| e["code"].as_str())
        .collect();
    assert!(codes.is_sorted_by_key(|c| *c != "cycle"), "{codes:?}");
    for code in [
        "cycle",
        "missing_unit_cost",
        "missing_rate",
        "missing_run_rate",
    ] {
        assert!(codes.contains(&code), "missing {code} in {codes:?}");
    }
    sqlx::raw_sql(
        "DELETE FROM item_source WHERE lead_time_days = 0 AND source_type = 'transfer';
         UPDATE item SET unit_cost = 2;
         UPDATE bom_operation SET run_rate = 10",
    )
    .execute(&api.pool)
    .await?;
    let rate = "/api/setting/work-center-rate";
    let body = r#"{"site_location_id":null,"labor_rate":"30","overhead_rate":"50"}"#;
    api.call("PUT", rate, body, 200).await?;
    let body = r#"{"site_location_id":null,"labor_rate":"-1","overhead_rate":null}"#;
    api.call("PUT", rate, body, 422).await?;
    let body = r#"{"site_location_id":"00000000-0000-0000-0000-000000000000","labor_rate":null,"overhead_rate":null}"#;
    api.call("PUT", rate, body, 404).await?;
    api.post(run, "{}").await?;
    let catalog = api.get("/api/catalog").await?;
    assert_eq!(
        catalog["item_standard_cost"].as_array().map(Vec::len),
        Some(5)
    );

    // The document names the table and its joined columns.
    let page = &api.doc["paths"]["/api/catalog/table/{table}"];
    let columns = page["x-readable-columns"]["item_standard_cost"]
        .as_array()
        .context("columns")?;
    for key in [
        "item.number",
        "item.name",
        "item.base_uom.code",
        "site_location.number",
        "item_source.source_type",
    ] {
        assert!(columns.contains(&json!(key)), "missing {key}");
    }
    assert!(api.doc["components"]["schemas"]["import_item_standard_cost"].is_null());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulation_answers_match_the_document(pool: PgPool) -> fake::TestResult {
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    let start = "/api/simulation/run";
    let wrong = r#"{"start_date":"2026-01-05","days":0,"policies":[]}"#;
    api.call("POST", start, wrong, 422).await?;
    let fake = fake::keys(&api.pool).await.context("fixture")?;
    sqlx::raw_sql(
        "INSERT INTO sched_setup_family (id, code, name) VALUES (uuidv7(), 'RED', 'Red');
         INSERT INTO sched_resource_group (id, site_location_id, code, name)
             SELECT uuidv7(), id, 'RED', 'Red' FROM location WHERE site ORDER BY id LIMIT 1;
         INSERT INTO sched_setup_matrix (id, group_id, from_type, to_setup_family_id, setup_s)
             SELECT uuidv7(), g.id, 'any', f.id, 60
             FROM sched_resource_group g, sched_setup_family f WHERE g.code = 'RED'",
    )
    .execute(&api.pool)
    .await?;
    for example in [
        include_str!("../../wamn-sim/examples/no-events.json"),
        include_str!("../../wamn-sim/examples/events.json"),
        include_str!("../../wamn-sim/examples/generated.json"),
    ] {
        // The document accepts both files. This data prevents the start.
        let schema = &api.doc["components"]["schemas"]["SimulationSettings"];
        check(&api.doc, schema, &serde_json::from_str(example)?)?;
        api.call("POST", start, example, 422).await?;
    }
    sqlx::query("DELETE FROM sched_setup_matrix")
        .execute(&api.pool)
        .await?;

    let mut settings =
        json!({"start_date":"2026-01-05","warm_up_days":0,"days":2,"policies":[{"name":"a"}]});
    let started = api.call("POST", start, &settings.to_string(), 202).await?;
    let id = started["run_id"].as_str().context("run_id")?.to_owned();
    let detail = api.get(&format!("/api/simulation/{id}")).await?;
    // All values of the stored settings are also valid in a new request.
    settings = detail["settings"].clone();
    assert_eq!(settings["policies"][0]["replan_days"], 1);

    // The run of another program, with complete results.
    let mut new = fake::new_run();
    new.settings = settings.clone();
    let mut other = settings["policies"][0].clone();
    other["name"] = json!("combine 30");
    new.settings["policies"][0]["name"] = json!("base");
    new.settings["policies"]
        .as_array_mut()
        .context("policies")?
        .push(other);
    let mut run = loop {
        match wamn_sim::admit(&api.pool, &new).await {
            Err(error) if error.is_run_in_progress() => {}
            run => break run?,
        }
    };
    api.call("POST", start, &settings.to_string(), 409).await?;
    let path = format!("/api/simulation/{}", run.run_id());
    let running = api.get(&path).await?;
    assert_eq!(running["policies"][0]["results"], json!([]));
    run.finish(&fake::result(fake), wamn_sim::Counters::default())
        .await?;
    let complete = api.get(&path).await?;
    assert_eq!(
        complete["policies"][1]["results"][0]["values"]["lines_due"]["mean"],
        "100"
    );
    let list = api.get("/api/simulation").await?;
    assert_eq!(list["total"], 2);
    assert_eq!(fake::result_rows(&api.pool).await?, (4, 2));

    api.get("/api/simulation/metric").await?;
    api.get(&format!("/api/simulation/metric?run={}", run.run_id()))
        .await?;
    for (query, status) in [
        (
            "metric=stock_value,average_days_late&by=policy&stat=mean,p90,count",
            200,
        ),
        ("metric=load_pct&by=policy,trial,work_center", 200),
        (
            "metric=stock_value,load_pct,average_days_late&by=policy,work_center&base_policy=1",
            422,
        ),
        (
            "metric=stock_value,average_days_late&by=policy&base_policy=1&stat=mean,count",
            200,
        ),
        (
            "metric=missed_lines&by=trial&policy=1&base_condition=1&sort=-percent.missed_lines.value",
            200,
        ),
        ("metric=missed_lines&by=policy&base_policy=0", 400),
        (
            "metric=stock_value&by=day&policy=1&trial=1&day_to=2026-01-06",
            422,
        ),
        ("metric=stock_value&by=policy&limit=x", 400),
        (
            "metric=stock_value&by=policy&stat=mean_low,mean_high,distance_to_best",
            200,
        ),
    ] {
        api.call("GET", &format!("{path}/metric?{query}"), "", status)
            .await?;
    }
    for (query, status) in [
        ("count_by=trial&by=policy", 200),
        ("count_by=trial&policy=2&base_policy=1&target=5", 200),
        (
            "count_by=trial&policy=2&base_policy=1&form=differences",
            200,
        ),
        ("count_by=item&policy=1", 422),
        ("count_by=trial&policy=1&classes=3", 400),
    ] {
        let path = format!("{path}/metric/distribution?metric=stock_value&{query}");
        api.call("GET", &path, "", status).await?;
    }

    let route = "/api/simulation/table/{table}";
    let page = &api.doc["paths"][route];
    let columns = page["x-readable-columns"]["sim_item_cost"]
        .as_array()
        .context("columns")?;
    for key in [
        "item.number",
        "item.name",
        "item.base_uom.code",
        "site_location.number",
    ] {
        assert!(columns.contains(&json!(key)), "missing {key}");
    }
    for (table, total) in [("sim_result", 4), ("sim_item_cost", 2)] {
        let sort: Vec<_> = page["x-readable-columns"][table]
            .as_array()
            .into_iter()
            .flatten()
            .chain(
                page["x-search-columns"][table]
                    .as_array()
                    .context("search")?,
            )
            .map(|key| key.as_str().unwrap_or_default())
            .collect();
        let query = format!("run={}&sort={}", run.run_id(), sort.join(","));
        let url = format!("/api/simulation/table/{table}?{query}");
        let rows = api.get(&url).await?;
        assert_eq!(rows["total"], total, "{table}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn clear_answers_match_the_document(pool: PgPool) -> Result<()> {
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    let clear = "/api/clear";
    api.post("/api/import", DEMO).await?;
    let orders =
        r#"{"clear":"orders","types":["sales","stock"],"simulations":false,"confirm":true}"#;
    assert_eq!(api.post(clear, orders).await?["goes"]["stock"], 2);
    api.call("POST", clear, r#"{"clear":"orders"}"#, 422)
        .await?;
    let selected = r#"{"clear":"orders","type":"forecast","filters":{"scenario":["baseline"]}}"#;
    assert_eq!(api.post(clear, selected).await?["goes"]["forecasts"], 1);
    let id = uuid::Uuid::nil();
    let unknown = format!(r#"{{"clear":"orders","type":"work","ids":["{id}"]}}"#);
    api.call("POST", clear, &unknown, 404).await?;
    let preview = api.post(clear, r#"{"clear":"everything"}"#).await?;
    let mut request = json!({"clear":"everything","confirm":true,"expected":preview["goes"]});
    request["expected"]["items"] = json!(1);
    let refused = api.call("POST", clear, &request.to_string(), 409).await?;
    assert_eq!(refused["goes"], preview["goes"]);
    request["expected"] = preview["goes"].clone();
    sqlx::query(
        "INSERT INTO mrp_run (id, admission_seq, base_firming_seq, status, engine_version,
                              snapshot_at, calc_horizon_date, simulation)
         VALUES (uuidv7(), 0, 0, 'running', 'test', now(), current_date, true)",
    )
    .execute(&api.pool)
    .await?;
    let refused = api.call("POST", clear, &request.to_string(), 409).await?;
    assert_eq!(refused["runs"][0]["type"], "mrp");
    request["stop_runs"] = json!(true);
    request["expected"]["mrp_runs"] = json!(1);
    request["stop_run_ids"] = json!([]);
    api.call("POST", clear, &request.to_string(), 409).await?;
    request["stop_run_ids"] = json!([refused["runs"][0]["run_id"]]);
    let done = api.post(clear, &request.to_string()).await?;
    assert_eq!(done["runs"], refused["runs"]);
    api.call("POST", clear, r#"{"clear":"items"}"#, 422).await?;
    let none = r#"{"clear":"items","filters":{"number":"NONE"}}"#;
    assert_eq!(api.post(clear, none).await?["items_by_bom"]["total"], 0);
    api.call("POST", clear, r#"{"clear":"none"}"#, 400).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cancel_and_delete_answers_match_the_document(pool: PgPool) -> fake::TestResult {
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    let mut new = fake::new_run();
    new.settings["start_date"] = json!("2026-01-05");
    let mut run = wamn_sim::admit(&api.pool, &new).await?;
    let path = format!("/api/simulation/{}", run.run_id());
    let cancel = format!("{path}/cancel");
    let delete = "/api/simulation/delete";
    let ids = json!({"ids":[run.run_id().to_string()]}).to_string();
    assert_eq!(api.get(&path).await?["cancel_requested_at"], Value::Null);
    api.call("POST", delete, &ids, 409).await?;
    // The request has no body, so the document has none to compare.
    let schema = &api.doc["paths"]["/api/simulation/{id}/cancel"]["post"]["responses"]["202"]["content"]
        [JSON]["schema"];
    let reply = common::request(&api.pool, "POST", &cancel, "", b"").await?;
    assert_eq!(reply.status, 202, "{}", reply.body);
    check(&api.doc, schema, &serde_json::from_str(&reply.body)?)?;
    api.get(&path).await?;
    let end = run.fail("late", wamn_sim::Counters::default()).await;
    assert!(end.is_err_and(|error| error.is_run_canceled()));
    assert_eq!(api.get(&path).await?["status"], "canceled");
    api.get("/api/simulation").await?;
    api.call("POST", &cancel, "", 409).await?;
    api.call("POST", "/api/simulation/first/cancel", "", 400)
        .await?;
    api.post(delete, &ids).await?;
    api.call("POST", &cancel, "", 404).await?;
    api.call("POST", delete, &ids, 404).await?;
    api.call("POST", delete, r#"{"ids":[]}"#, 400).await?;
    let many: Vec<_> = (0..101).map(|_| uuid::Uuid::now_v7().to_string()).collect();
    api.call("POST", delete, &json!({"ids":many}).to_string(), 422)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_detail_of_an_old_run_matches_the_document(pool: PgPool) -> fake::TestResult {
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    // An old run stored every event, and an event that was off had the value null.
    let mut old = json!({
        "station_stops": null, "setup_time_factor": null, "run_time_factor": null,
        "late_purchases": null, "late_transfers": null, "variable_consumption_pct": null,
        "random_scrap_pct": null
    });
    for factor in [
        Value::Null,
        json!({"low": "0.9", "likely": "1", "high": "1.25"}),
    ] {
        old["run_time_factor"] = factor;
        let mut new = fake::new_run();
        new.settings = json!({
            "note": null, "start_date": "2026-01-05", "warm_up_days": 0, "days": 2, "trials": 2,
            "seed": 0, "threads": 1, "policies": [{"name": "base", "replan_days": 1}],
            "events": old, "timezone": "UTC", "counted_from": "2026-01-05",
            "end_date": "2026-01-07"
        });
        let run = loop {
            match wamn_sim::admit(&api.pool, &new).await {
                Err(error) if error.is_run_in_progress() => {}
                run => break run?,
            }
        };
        let detail = api
            .get(&format!("/api/simulation/{}", run.run_id()))
            .await?;
        assert_eq!(detail["settings"]["events"], old);
        assert_eq!(
            detail["settings"]["policies"][0]["item_settings"],
            json!({})
        );
        assert_eq!(
            detail["policies"][0]["settings"]["item_settings"],
            json!({})
        );
        // A new start refuses the old form, and its schema says so.
        let start = &api.doc["components"]["schemas"]["SimulationSettings"];
        assert!(check(&api.doc, start, &detail["settings"]).is_err());
        let settings = detail["settings"].to_string();
        api.call("POST", "/api/simulation/run", &settings, 422)
            .await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_detail_of_several_conditions_matches_the_document(pool: PgPool) -> fake::TestResult {
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    let keys = fake::keys(&api.pool).await?;
    let mut run = wamn_sim::admit(&api.pool, &matrix_run()).await?;
    let path = format!("/api/simulation/{}", run.run_id());
    api.get(&path).await?;
    run.finish(
        &matrix_result(fake::result(keys)),
        wamn_sim::Counters::default(),
    )
    .await?;
    let answer = api.get(&path).await?;
    assert_eq!(answer["policies"][1]["results"][1]["status"], "failed");
    api.get("/api/simulation").await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_check_and_the_settings_list_match_the_document(pool: PgPool) -> fake::TestResult {
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    api.get("/api/simulation/setting").await?;
    let check = "/api/simulation/check";
    let mut run = wamn_sim::admit(&api.pool, &fake::new_run()).await?;
    run.start_calculation(&Vec::new().into()).await?;
    let done = wamn_sim::Counters {
        trials: 4,
        replans: 40,
        skipped_replans: 0,
        only_schedules: 0,
        open_replans: None,
    };
    run.finish(&fake::result(fake::keys(&api.pool).await?), done)
        .await?;
    // MRP plans no item of the fixture, because it has no sources.
    sqlx::query("DELETE FROM item_planning_policy")
        .execute(&api.pool)
        .await?;
    let mut body = json!({
        "start_date":"2026-01-05","warm_up_days":0,"days":2,"policies":[{"name":"a"}],
        "vary":[{"place":"policy","setting":"replan_days","values":[1, 2]}]
    });
    // The second number is above the planning horizon, which no schema can say.
    for (days, can_start) in [(2, true), (200, false)] {
        body["vary"][0]["values"][1] = json!(days);
        let answer = api.call("POST", check, &body.to_string(), 200).await?;
        assert_eq!(answer["can_start"], can_start, "{answer}");
        assert_eq!(answer["estimate"].is_object(), can_start);
    }
    api.call("POST", check, "[]", 400).await?;
    Ok(())
}

/// The answers about generated orders have the form of the document, with all numbers.
#[sqlx::test(migrations = "../../migrations")]
async fn generated_orders_match_the_document(pool: PgPool) -> factory::TestResult {
    factory::Factory::new(&pool, "UTC").await?;
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    let settings = json!({
        "start_date": "2026-01-05", "warm_up_days": 3, "days": 14, "max_extra_days": 0,
        "orders_from": "generated", "policies": [{"name": "a", "display_horizon_days": 40}],
        "generated_orders": {"orders": 9, "items": 5, "load_percent": 60, "peak_percent": 120,
                             "peak_length_days": 10}
    });
    let body = settings.to_string();
    let answer = api
        .call("POST", "/api/simulation/check", &body, 200)
        .await?;
    assert_eq!(answer["errors"], json!([]));
    assert_eq!(
        answer["orders"]["load"]["work_centers"]
            .as_array()
            .map(Vec::len),
        Some(3)
    );
    assert!(answer["stock"]["value"].is_string());
    let started = api.call("POST", "/api/simulation/run", &body, 202).await?;
    let id = started["run_id"].as_str().context("run_id")?;
    let detail = api.get(&format!("/api/simulation/{id}")).await?;
    assert_eq!(detail["settings"]["generated_orders"]["peak_day"], 7);
    api.get("/api/simulation").await?;
    Ok(())
}

/// A run of two trials with 30 days, one item with orders and one work center with a wait.
async fn checked_run(pool: &PgPool, keys: fake::Keys) -> Result<uuid::Uuid> {
    let key = |id: uuid::Uuid| mrp_core::ExtKey(id.to_string());
    let number = |value: i64| rust_decimal::Decimal::from(value);
    let mut found = fake::result(keys);
    found.charts.item_checks.push(ItemCheckRow {
        policy_number: 1,
        condition_number: 1,
        item_id: key(keys.item),
        site_location_id: key(keys.site),
        made: true,
        standard_cost: number(500),
        stock_qty: number(73),
        untouched_qty: number(2),
        waiting_days: 5,
        orders: 10,
        order_qty: number(50),
        setup_seconds: 36_000,
        setup_cost: number(300),
        late_deliveries: 4,
        delaying_deliveries: 1,
        planned_qty: number(150),
        changed_qty: number(210),
        daily_demand: number(12) / number(10),
        late_days_p90: 8,
        delivery_days_late_p90: 7,
    });
    let late = |reason, node: bool| LateReasonRow {
        policy_number: 1,
        condition_number: 1,
        key: LateKey {
            reason,
            item_id: node.then(|| key(keys.item)),
            site_location_id: node.then(|| key(keys.site)),
            vendor_id: None,
            origin_site_location_id: None,
            work_center_id: (!node).then(|| key(keys.work_center)),
        },
        late_days: number(3),
        late_lines: 2,
        trials: 1,
    };
    found.charts.late_reasons = vec![
        late(LateReason::StartedTooLate, true),
        late(LateReason::StationWait, false),
    ];
    // Two weeks with ten open hours. The first trial works for 5 and 8 hours of them.
    let hours = |values: [u64; 4]| values.map(|hours| hours * 3_600).to_vec();
    let monday = chrono::NaiveDate::from_ymd_opt(2026, 1, 5).context("date")?;
    let mut open = vec![0; 8];
    (open[0], open[7]) = (36_000, 36_000);
    let mut run_seconds = vec![0; 16];
    run_seconds[0] = 5 * 3_600;
    run_seconds[1] = 9 * 3_600;
    run_seconds[14] = 8 * 3_600;
    found.charts.centers.push(CenterRow {
        policy_number: 1,
        condition_number: 1,
        work_center_id: key(keys.work_center),
        first_day: monday,
        open_seconds: open,
        setup_seconds: vec![0; 16],
        run_seconds,
        standard_seconds: vec![number(0); 16],
        stop_seconds: vec![0; 16],
        stop_once_seconds: vec![0; 16],
    });
    found.charts.center_weeks.push(CenterWeekRow {
        policy_number: 1,
        condition_number: 1,
        work_center_id: key(keys.work_center),
        week: monday,
        waiting_seconds: hours([10, 4, 0, 0])[..2].to_vec(),
        stop_open_seconds: hours([1, 0, 0, 0])[..2].to_vec(),
        held_seconds: hours([9, 4, 0, 0])[..2].to_vec(),
        gap_seconds: hours([4, 1, 0, 0])[..2].to_vec(),
        late_days_behind: vec![6, 0],
    });
    let mut new = fake::new_run();
    new.settings["trials"] = json!(2);
    new.settings["days"] = json!(30);
    new.settings["holding_cost_pct"] = json!("20");
    let mut run = wamn_sim::admit(pool, &new).await?;
    run.finish(&found, wamn_sim::Counters::default()).await?;
    Ok(run.run_id())
}

#[sqlx::test(migrations = "../../migrations")]
async fn items_and_work_centers_to_check_match_the_document(pool: PgPool) -> fake::TestResult {
    let api = Api {
        pool,
        doc: serde_json::from_str(&std::fs::read_to_string(FILE)?)?,
    };
    let keys = fake::keys(&api.pool).await?;
    let run = checked_run(&api.pool, keys).await?;
    let path = format!("/api/simulation/{run}/item-check");
    let answer = api.get(&path).await?;
    assert_eq!(
        (&answer["recorded"], &answer["total"]),
        (&json!(true), &json!(1))
    );
    let row = &answer["rows"][0];
    assert_eq!(row["item"], "test-gear");
    // The setup of a lot costs 30. Half a lot costs 4.11 in the 6 days until the next lot.
    assert_eq!(
        row["problems"],
        json!([
            "too_little_stock",
            "supply_risk",
            "too_much_stock",
            "lot_size",
            "unstable_plan"
        ])
    );
    assert_eq!(row["main_problem"], "too_little_stock");
    let value = |name: &str| row["values"][name].clone();
    assert_eq!(value("late_days"), "1.5");
    assert_eq!(value("stock_value"), "36500");
    // 36,500 * 20 percent * 30 / 365.
    assert_eq!(value("holding_cost"), "600");
    assert_eq!(value("untouched_value"), "1000");
    assert_eq!(value("waiting_days"), "2.5");
    assert_eq!(
        (value("orders"), value("average_order_qty")),
        (json!("5"), json!("5"))
    );
    assert_eq!(
        (value("setup_hours"), value("plan_change_pct")),
        (json!("5"), json!("140"))
    );
    assert_eq!(row["reasons"][0]["reason"], "started_too_late");
    let little = &row["proposals"][0];
    // 1.2 units a day for 8 days. The unit type of the item has parts of a unit.
    assert_eq!(
        (&little["setting"], &little["value"], &little["reason"]),
        (&json!("safety_stock_qty"), &json!("9.6"), &Value::Null)
    );
    assert_eq!(
        row["proposals"][2]["reason"],
        "This item also has too little stock, so less safety stock is no proposal."
    );
    let none = api
        .get(&format!("{path}?problem=not_enough_data&all=true"))
        .await?;
    assert_eq!(none["total"], 0);

    // A run from before the values keeps the sentence.
    for sql in [
        "ALTER TABLE sim_item_check DISABLE TRIGGER USER",
        "UPDATE sim_item_check SET daily_demand = NULL, late_days_p90 = NULL,
             delivery_days_late_p90 = NULL",
    ] {
        sqlx::query(sql).execute(&api.pool).await?;
    }
    let old = api.get(&path).await?;
    let little = &old["rows"][0]["proposals"][0];
    assert_eq!(
        little["reason"],
        "The run does not store the late days of single lines and deliveries that this proposal needs."
    );
    api.call("GET", &format!("{path}?policy=9"), "", 404)
        .await?;
    api.call("GET", &format!("{path}?problem=other"), "", 400)
        .await?;
    api.call("GET", &format!("{path}?item=gear"), "", 400)
        .await?;

    let answer = api
        .get(&format!("/api/simulation/{run}/center-check"))
        .await?;
    let center = &answer["work_centers"][0];
    assert_eq!(
        (&center["bottleneck"], &center["waiting_hours"]),
        (&json!(true), &json!("7"))
    );
    let weeks = answer["weeks"].as_array().context("weeks")?;
    assert_eq!(weeks.len(), 2);
    assert_eq!(weeks[0]["week"], "2026-01-05");
    assert_eq!(weeks[0]["load_pct"], json!({"mean": "70", "p90": "90"}));
    assert_eq!(weeks[0]["waiting_hours"], json!({"mean": "7", "p90": "10"}));
    assert_eq!(
        weeks[0]["stop_open_hours"],
        json!({"mean": "0.5", "p90": "1"})
    );
    let held = &weeks[0]["held_hours"];
    assert_eq!(held, &json!({"mean": "6.5", "p90": "9"}));
    assert_eq!(weeks[0]["gap_hours"], json!({"mean": "2.5", "p90": "4"}));
    assert_eq!(
        weeks[0]["late_days_behind"],
        json!({"mean": "3", "p90": "6"})
    );
    // A week without a wait has no row and then really no wait.
    assert_eq!(weeks[1]["waiting_hours"], json!({"mean": "0", "p90": "0"}));
    assert_eq!(weeks[1]["load_pct"], json!({"mean": "40", "p90": "80"}));

    // A run from before migration 0033 has the waits, but not the three values after them.
    sqlx::raw_sql(
        "ALTER TABLE sim_center_week DISABLE TRIGGER USER;
         UPDATE sim_center_week SET held_seconds = NULL, gap_seconds = NULL,
                late_days_behind = NULL",
    )
    .execute(&api.pool)
    .await?;
    let old = api
        .get(&format!("/api/simulation/{run}/center-check"))
        .await?;
    let week = &old["weeks"][0];
    assert_eq!(week["waiting_hours"]["mean"], "7");
    for name in ["held_hours", "gap_hours", "late_days_behind"] {
        assert_eq!(week[name], json!({"mean": null, "p90": null}), "{name}");
    }

    let setting = "/api/setting/holding-cost";
    api.call("PUT", setting, r#"{"holding_cost_pct":"12.50"}"#, 200)
        .await?;
    let list = api.get("/api/simulation/setting").await?;
    assert_eq!(list["holding_cost_pct"], "12.5");
    assert_eq!(list["problems"][1]["limit"], 25);
    for wrong in ["1001", "-1", "x"] {
        let body = json!({"holding_cost_pct": wrong}).to_string();
        api.call("PUT", setting, &body, 422).await?;
    }
    Ok(())
}
