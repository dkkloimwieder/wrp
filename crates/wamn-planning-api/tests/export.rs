mod common;
#[path = "../../wamn-sched/tests/common/mod.rs"]
mod fixture;

use anyhow::{Context, Result};
use fixture::{Fixture, SchedFixture, at};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::{Duration, timeout},
};
use uuid::Uuid;

const JSON: &str = "application/json";
const RUNS: &str = "/api/mrp/export/mrp_run";
const REQUIREMENTS: &str = "/api/mrp/export/mrp_requirement";
const CAPABILITIES: &str = "/api/scheduling/export/sched_capability";

async fn csv(pool: &PgPool, path: &str, body: Option<Value>) -> Result<String> {
    let method = if body.is_some() { "POST" } else { "GET" };
    let body = body.map(|v| v.to_string()).unwrap_or_default();
    let reply = common::request(pool, method, path, JSON, body.as_bytes()).await?;
    assert_eq!(reply.status, 200, "{path} {}", reply.body);
    assert_eq!(reply.content_type, "text/csv; charset=utf-8");
    Ok(reply.body)
}

async fn error(
    pool: &PgPool,
    path: &str,
    body: Option<&str>,
    status: u16,
    name: &str,
) -> Result<()> {
    let method = if body.is_some() { "POST" } else { "GET" };
    let reply = common::request(
        pool,
        method,
        path,
        JSON,
        body.unwrap_or_default().as_bytes(),
    )
    .await?;
    assert_eq!(reply.status, status, "{path} {}", reply.body);
    assert_eq!(reply.content_type, JSON);
    let value: Value = serde_json::from_str(&reply.body)?;
    assert!(
        value["message"]
            .as_str()
            .context("Missing message")?
            .contains(name),
        "{value}"
    );
    Ok(())
}

async fn schedule(pool: &PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let run = s.advisory_run().await?;
    let group = s.group("crew", Some(f.site.work_center)).await?;
    let calendar = s.calendar("day").await?;
    s.exception(calendar, at(0), at(4), true).await?;
    let resource = s.resource("machine", calendar, "other", None).await?;
    s.member(group, resource).await?;
    sqlx::query(
        "INSERT INTO sched_bom_operation_policy (bom_operation_id,fixed_run_s)
                 SELECT id,60 FROM bom_operation",
    )
    .execute(pool)
    .await?;
    let mut extract = s.options();
    extract.mrp_run_id = Some(run);
    wamn_sched::run(
        pool,
        &wamn_sched::RunOptions {
            run_type: wamn_sched::RunType::Authoritative,
            extract,
        },
    )
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn every_export_has_the_documented_headers_and_the_table_rows_in_order(
    pool: PgPool,
) -> Result<()> {
    schedule(&pool).await?;
    let doc: Value = serde_json::from_str(include_str!("../../../docs/openapi.json"))?;
    for path in ["mrp", "scheduling"] {
        let tables = &doc["paths"][format!("/api/{path}/table/{{table}}")]["get"]["parameters"][0]
            ["schema"]["enum"];
        for name in tables.as_array().context("Missing tables")? {
            let table = name.as_str().context("Missing table")?;
            let file = csv(&pool, &format!("/api/{path}/export/{table}"), None).await?;
            let mut reader = csv::Reader::from_reader(file.as_bytes());
            let mut names: Vec<String> = sqlx::query_scalar(
                "SELECT attname FROM pg_attribute
                 WHERE attrelid=$1::text::regclass AND attnum>0 AND NOT attisdropped
                 ORDER BY attnum",
            )
            .bind(table)
            .fetch_all(&pool)
            .await?;
            if table == "mrp_firm_planned_order" {
                names.retain(|field| !matches!(field.as_str(), "first_need_date" | "refill_date"));
            }
            let width = names.len();
            let extra =
                &doc["paths"][format!("/api/{path}/export/{{table}}")]["x-readable-columns"][table];
            names.extend(serde_json::from_value::<Vec<String>>(extra.clone())?);
            assert_eq!(
                reader.headers()?.iter().collect::<Vec<_>>(),
                names,
                "{table}"
            );
            let page =
                common::request(&pool, "GET", &format!("/api/{path}/table/{table}"), "", b"")
                    .await?;
            let data: Value = serde_json::from_str(&page.body)?;
            let records = reader.records().collect::<csv::Result<Vec<_>>>()?;
            assert_eq!(json!(records.len()), data["total"], "{table}");
            for (record, row) in records
                .iter()
                .zip(data["rows"].as_array().context("Missing rows")?)
            {
                for (index, key) in names[..width].iter().enumerate() {
                    if key == "id" || key.ends_with("_id") {
                        assert_eq!(
                            &record[index],
                            row[key].as_str().unwrap_or_default(),
                            "{table}.{key}"
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn bookings_identify_the_order_item_operation_and_resource(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let item = f.item("planned").await?;
    f.make(item, f.bom("route", item).await?, 1).await?;
    f.forecast(item, "baseline", 1, 3).await?;
    let plan = wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            run_type: wamn_mrp::RunType::Authoritative,
            extract: wamn_mrp::ExtractOptions::new(at(0)),
            snapshot_uri: None,
        },
    )
    .await?;
    f.work_order("WO", f.item("rotor").await?, 1, 0, 0, 1)
        .await?;
    let calendar = s.calendar("day").await?;
    s.exception(calendar, at(0), at(4), true).await?;
    let group = s.group("crew", Some(f.site.work_center)).await?;
    let lathe = s.resource("lathe", calendar, "other", None).await?;
    s.member(group, lathe).await?;
    sqlx::raw_sql(
        "UPDATE work_order_operation SET line_number=20, run_rate=1;
        UPDATE bom_operation SET run_rate=1;
        INSERT INTO sched_work_order_operation_resource_req
            (id,work_order_operation_id,line_number,resource_id,is_primary)
        SELECT uuidv7(),op.id,1,r.id,true FROM work_order_operation op CROSS JOIN sched_resource r",
    )
    .execute(&pool)
    .await?;
    // Infinite capacity keeps the group booking and the specific resource booking distinct.
    let mut extract = s.options();
    extract.mrp_run_id = Some(plan.run_id);
    extract.capacity_mode = sched_core::CapacityMode::Infinite;
    let run = wamn_sched::run(
        &pool,
        &wamn_sched::RunOptions {
            run_type: wamn_sched::RunType::Simulation,
            extract,
        },
    )
    .await?
    .run_id
    .to_string();
    sqlx::query("UPDATE system_setting SET timezone='America/New_York'")
        .execute(&pool)
        .await?;
    let times = csv(
        &pool,
        "/api/scheduling/export/sched_resource_booking",
        Some(json!({"columns":"segment_start_at","run":run})),
    )
    .await?;
    assert!(times.contains(" UTC"), "{times}");
    let file = csv(
        &pool,
        "/api/scheduling/export/sched_resource_booking",
        Some(json!({"run":run,"sort":"segment_start_at","columns":["order.number_or_type","item.number",
            "operation_schedule.line_number","resource.code","group.code"]})),
    )
    .await?;
    assert_eq!(
        file,
        "order.number_or_type,item.number,operation_schedule.line_number,resource.code,group.code\n\
         test-WO,test-rotor,20,lathe,\n\
         work,test-planned,10,,crew\n"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn columns_choose_the_order_and_can_all_be_readable(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    SchedFixture { base: &f }.advisory_run().await?;
    sqlx::query("UPDATE item SET number='=part'")
        .execute(&pool)
        .await?;
    let file = csv(
        &pool,
        &format!("{REQUIREMENTS}?columns=item.base_uom.code,item.number,site_location.number"),
        None,
    )
    .await?;
    assert_eq!(
        file,
        "item.base_uom.code,item.number,site_location.number\ntest-units-each,'=part,test-site\ntest-units-each,'=part,test-site\n"
    );
    for columns in ["id,id", "id,", "", "missing", "item.code"] {
        error(
            &pool,
            &format!("{REQUIREMENTS}?columns={columns}"),
            None,
            400,
            "columns",
        )
        .await?;
    }
    error(
        &pool,
        REQUIREMENTS,
        Some(r#"{"columns":[]}"#),
        400,
        "columns",
    )
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_requests_return_json_before_the_file(pool: PgPool) -> Result<()> {
    for (key, value) in [
        ("limit", "10"),
        ("offset", "0"),
        ("group_by", "item_id"),
        ("run", "wrong"),
        ("sort", "wrong"),
        ("required_qty", "wrong"),
        ("unknown", "wrong"),
    ] {
        error(
            &pool,
            &format!("{REQUIREMENTS}?{key}={value}"),
            None,
            400,
            key,
        )
        .await?;
    }
    let sorted = csv(
        &pool,
        &format!("{REQUIREMENTS}?sort=site_location.number"),
        None,
    )
    .await?;
    assert_eq!(sorted, csv(&pool, REQUIREMENTS, None).await?);
    error(
        &pool,
        &format!("{REQUIREMENTS}?sort=site_location.unknown"),
        None,
        400,
        "sort",
    )
    .await?;
    error(
        &pool,
        &format!("{REQUIREMENTS}?run={}", Uuid::nil()),
        None,
        404,
        "run",
    )
    .await?;
    error(&pool, "/api/mrp/export/sched_order", None, 404, "table").await?;
    error(
        &pool,
        "/api/scheduling/export/mrp_run",
        Some("{}"),
        404,
        "table",
    )
    .await?;
    Ok(())
}

async fn runs(pool: &PgPool) -> Result<()> {
    sqlx::raw_sql(r"UPDATE system_setting SET timezone='America/New_York';
        INSERT INTO mrp_run(id,admission_seq,base_firming_seq,status,engine_version,snapshot_at,
                            calc_horizon_date,snapshot_uri,error_message)
        VALUES (uuidv7(),-1,0,'failed','summer','2026-07-10 12:30:45+00','2026-08-10',NULL,E'first\nprivate'),
               (uuidv7(),2,0,'failed','winter','2026-01-10 12:30+00','infinity','null',''),
               (uuidv7(),3,0,'failed','spring','infinity','20000-01-01','a,b',NULL);
        INSERT INTO sched_run(id,status,engine_version,planning_timezone,capacity_mode,direction,
                              material_mode,priority_policy,snapshot_at,horizon_end_at)
        SELECT uuidv7(),'running','1',zone,'finite','forward','off','due_date',
               '2026-07-10 12:30+00','2026-07-12 12:30+00'
        FROM unnest(ARRAY['UTC','America/Chicago']) zone").execute(pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cells_use_the_planning_zone_and_keep_numbers_plain(pool: PgPool) -> Result<()> {
    runs(&pool).await?;
    let columns = "admission_seq,snapshot_at,calc_horizon_date,simulation,error_message";
    let file = csv(
        &pool,
        &format!("{RUNS}?columns={columns}&sort=admission_seq"),
        None,
    )
    .await?;
    assert_eq!(
        file,
        format!(
            "{columns}\n\
            -1,2026/07/10 08:30 EDT,2026/08/10,false,first\n\
            2,2026/01/10 07:30 EST,infinity,false,\n\
            3,infinity,20000/01/01,false,\n"
        )
    );
    let file = csv(
        &pool,
        "/api/scheduling/export/sched_run?columns=snapshot_at&sort=planning_timezone",
        None,
    )
    .await?;
    assert_eq!(
        file,
        "snapshot_at\n2026/07/10 07:30 CDT\n2026/07/10 12:30 UTC\n"
    );
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    f.forecast(
        item,
        "baseline",
        "1.230000".parse::<rust_decimal::Decimal>()?,
        1,
    )
    .await?;
    wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            run_type: wamn_mrp::RunType::Authoritative,
            extract: wamn_mrp::ExtractOptions::new(at(0)),
            snapshot_uri: None,
        },
    )
    .await?;
    let file = csv(
        &pool,
        &format!("{REQUIREMENTS}?columns=required_qty,item_id"),
        None,
    )
    .await?;
    assert_eq!(file, format!("required_qty,item_id\n1.23,{item}\n"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn text_is_quoted_and_formula_prefixes_are_escaped(pool: PgPool) -> Result<()> {
    let values = ["=a", "+b", "-c", "@d", "\te", "\rf", "a,\"b\"\nc", ""];
    sqlx::query(
        "INSERT INTO sched_capability
        SELECT uuidv7(),n::text,v FROM unnest($1::text[]) WITH ORDINALITY a(v,n)",
    )
    .bind(&values[..])
    .execute(&pool)
    .await?;
    let file = csv(
        &pool,
        &format!("{CAPABILITIES}?sort=code&columns=name"),
        None,
    )
    .await?;
    assert_eq!(
        file,
        "name\n'=a\n'+b\n'-c\n'@d\n'\te\n\"'\rf\"\n\"a,\"\"b\"\"\nc\"\n\"\"\n"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn filters_and_sort_match_the_table_even_without_a_time_zone(pool: PgPool) -> Result<()> {
    runs(&pool).await?;
    schedule(&pool).await?;
    for path in [
        format!(
            "{RUNS}?snapshot_at_from=2026-01-10T12:30&snapshot_at_to=2026-07-10T13:00&sort=-engine_version"
        ),
        format!("{REQUIREMENTS}?required_qty_from=2&required_qty_to=3&sort=item.number,-need_date"),
        format!("{REQUIREMENTS}?demand_sales_order_line_release_id=null&sort=-item.number"),
    ] {
        let reply =
            common::request(&pool, "GET", &path.replace("/export/", "/table/"), "", b"").await?;
        let page: Value = serde_json::from_str(&reply.body)?;
        let rows = page["rows"].as_array().context("Missing rows")?;
        assert_eq!(rows.len(), 2);
        let file = csv(&pool, &path, None).await?;
        let mut reader = csv::Reader::from_reader(file.as_bytes());
        let records = reader.records().collect::<csv::Result<Vec<_>>>()?;
        assert_eq!(records.len(), rows.len());
        for (record, row) in records.iter().zip(rows) {
            assert_eq!(&record[0], row["id"].as_str().context("Missing id")?);
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn post_distinguishes_literal_text_null_and_lists(pool: PgPool) -> Result<()> {
    runs(&pool).await?;
    for (filter, expected) in [
        (json!(null), "summer\n"),
        (json!("null"), "winter\n"),
        (json!("a,b"), "spring\n"),
        (json!(["a,b", null, "null"]), "spring\nwinter\nsummer\n"),
        (json!([]), ""),
    ] {
        let file = csv(
            &pool,
            RUNS,
            Some(json!({
                "columns":["engine_version"],"sort":["-admission_seq"],
                "snapshot_uri":filter,"simulation":false,"admission_seq_from":-1
            })),
        )
        .await?;
        assert_eq!(file, format!("engine_version\n{expected}"));
    }
    let ids: Vec<String> = sqlx::query_scalar(
        "INSERT INTO sched_capability
        SELECT uuidv7(),n::text,'x' FROM generate_series(1,5000) n RETURNING id::text",
    )
    .fetch_all(&pool)
    .await?;
    sqlx::query("INSERT INTO sched_capability VALUES (uuidv7(),'other','other')")
        .execute(&pool)
        .await?;
    let file = csv(&pool, CAPABILITIES, Some(json!({"id":ids,"columns":"id"}))).await?;
    let mut expected = ids;
    expected.sort();
    assert_eq!(file.lines().skip(1).collect::<Vec<_>>(), expected);
    error(
        &pool,
        RUNS,
        Some(r#"{"status":"a","status":"b"}"#),
        400,
        "status",
    )
    .await?;
    error(&pool, RUNS, Some(r#"{"bad":true}"#), 400, "bad").await?;
    error(
        &pool,
        RUNS,
        Some(r#"{"admission_seq_from":[1]}"#),
        400,
        "admission_seq_from",
    )
    .await?;
    error(
        &pool,
        RUNS,
        Some(r#"{"columns":["id,id"]}"#),
        400,
        "columns",
    )
    .await?;
    let reply = common::request(&pool, "POST", RUNS, "text/plain", b"{}").await?;
    assert_eq!(reply.status, 415);
    assert_eq!(reply.content_type, JSON);
    Ok(())
}

async fn slow_client(
    pool: &PgPool,
    send_timeout: Option<Duration>,
) -> Result<(PgPool, BufReader<TcpStream>, i32)> {
    sqlx::query(
        "INSERT INTO sched_capability
        SELECT uuidv7(),n::text,repeat('x',4096) FROM generate_series(1,8192) n",
    )
    .execute(pool)
    .await?;
    let service = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(pool.connect_options().as_ref().clone())
        .await?;
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&service)
        .await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let router = match send_timeout {
        Some(limit) => wamn_planning_api::router_with_export_timeout(service.clone(), limit),
        None => wamn_planning_api::router(service.clone()),
    };
    tokio::spawn(async move { axum::serve(listener, router).await });
    let mut socket = TcpStream::connect(address).await?;
    socket
        .write_all(
            format!("GET {CAPABILITIES} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    let mut reader = BufReader::new(socket);
    let mut headers = String::new();
    while reader.read_line(&mut headers).await? > 0 && !headers.ends_with("\r\n\r\n") {}
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert!(headers.contains("attachment; filename=\"sched_capability.csv\""));
    assert!(headers.contains("chunked"));
    reader.read_exact(&mut [0; 1024]).await?;
    assert_eq!(service.num_idle(), 0);
    Ok((service, reader, pid))
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_database_failure_breaks_the_download(pool: PgPool) -> Result<()> {
    let (service, mut reader, pid) = slow_client(&pool, None).await?;
    let stopped: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1,5000)")
        .bind(pid)
        .fetch_one(&pool)
        .await?;
    assert!(stopped);
    let mut bytes = Vec::new();
    let read = timeout(Duration::from_secs(10), reader.read_to_end(&mut bytes)).await?;
    service.close().await;
    assert!(read.is_err() || !bytes.ends_with(b"\r\n0\r\n\r\n"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_disconnect_returns_the_connection_to_the_pool(pool: PgPool) -> Result<()> {
    let (service, reader, pid) = slow_client(&pool, None).await?;
    drop(reader);
    let returned: i32 = timeout(
        Duration::from_secs(5),
        sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&service),
    )
    .await??;
    service.close().await;
    assert_eq!(returned, pid);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn dates_outside_the_display_range_keep_postgres_text(pool: PgPool) -> Result<()> {
    sqlx::query("INSERT INTO mrp_run(id,admission_seq,base_firming_seq,status,engine_version,snapshot_at,calc_horizon_date)
        VALUES (uuidv7(),1,0,'failed','1','20000-02-01 10:20:30.123+00','0001-01-01 BC'),
               (uuidv7(),2,0,'failed','1','-infinity','-infinity')")
        .execute(&pool).await?;
    let file = csv(
        &pool,
        &format!("{RUNS}?columns=snapshot_at,calc_horizon_date&sort=admission_seq"),
        None,
    )
    .await?;
    assert_eq!(
        file,
        "snapshot_at,calc_horizon_date\n20000/02/01 10:20:30.123+00,0001/01/01 BC\n-infinity,-infinity\n"
    );
    Ok(())
}

#[test]
fn export_posts_take_parameters_only_in_the_body() -> Result<()> {
    let doc: Value = serde_json::from_str(include_str!("../../../docs/openapi.json"))?;
    for path in ["mrp", "scheduling"] {
        let export = &doc["paths"][format!("/api/{path}/export/{{table}}")];
        assert_eq!(export["parameters"][0]["name"], "table");
        assert!(export["get"]["parameters"].is_array());
        assert!(export["post"]["requestBody"]["content"][JSON].is_object());
        assert!(export["post"].get("parameters").is_none(), "{path}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn today_uses_the_filter_zone_for_every_row(pool: PgPool) -> Result<()> {
    // These zones are 26 hours apart. Include two rows for each possible date.
    sqlx::raw_sql("UPDATE system_setting SET timezone='Pacific/Kiritimati';
        INSERT INTO mrp_run(id,admission_seq,base_firming_seq,status,engine_version,snapshot_at,calc_horizon_date)
        SELECT uuidv7(),n,0,'failed','1',now(),current_date + d
        FROM generate_series(-2,2) d CROSS JOIN generate_series(1,2) n ORDER BY d,n")
        .execute(&pool).await?;
    let client = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(pool.connect_options().as_ref().clone())
        .await?;
    // Scan in key order so the first row is formatted before the next filter.
    sqlx::raw_sql("SET TIME ZONE 'Etc/GMT+12'; SET enable_seqscan=off")
        .execute(&client)
        .await?;
    let file = csv(
        &client,
        &format!("{RUNS}?calc_horizon_date=today&columns=calc_horizon_date,snapshot_at"),
        None,
    )
    .await?;
    client.close().await;
    let rows: Vec<_> = file.lines().skip(1).collect();
    assert_eq!(rows.len(), 2, "{file}");
    assert_eq!(rows[0], rows[1]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_stalled_download_releases_the_connection_and_fails(pool: PgPool) -> Result<()> {
    let (service, mut reader, pid) = slow_client(&pool, Some(Duration::from_secs(1))).await?;
    let returned: i32 = timeout(
        Duration::from_secs(5),
        sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&service),
    )
    .await
    .context("The stalled download kept the connection")??;
    assert_eq!(returned, pid);
    let mut bytes = Vec::new();
    let read = timeout(Duration::from_secs(10), reader.read_to_end(&mut bytes)).await?;
    service.close().await;
    assert!(read.is_err() || !bytes.ends_with(b"\r\n0\r\n\r\n"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_slow_client_can_finish_the_download(pool: PgPool) -> Result<()> {
    let (service, mut reader, _) = slow_client(&pool, Some(Duration::from_secs(1))).await?;
    let mut bytes = vec![0; 1024 * 1024];
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        reader.read_exact(&mut bytes).await?;
    }
    bytes.clear();
    reader.read_to_end(&mut bytes).await?;
    service.close().await;
    assert!(bytes.ends_with(b"\r\n0\r\n\r\n"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scheduling_search_defaults_and_post_validation(pool: PgPool) -> Result<()> {
    sqlx::query(
        "INSERT INTO sched_capability (id,code,name)
                 VALUES (uuidv7(),'LATHE','Turning'),(uuidv7(),'MILL','Milling')",
    )
    .execute(&pool)
    .await?;
    let get = csv(
        &pool,
        &format!("{CAPABILITIES}?search=ath&columns=code"),
        None,
    )
    .await?;
    let post = csv(
        &pool,
        CAPABILITIES,
        Some(json!({
            "search":" uRn ", "search_in":"code,name", "columns":"code"
        })),
    )
    .await?;
    assert_eq!(get, "code\nLATHE\n");
    assert_eq!(get, post);
    for (body, key) in [
        (r#"{"search":null}"#, "search"),
        (r#"{"search":["x"]}"#, "search"),
        (r#"{"search":"x","search_in":["id"]}"#, "search_in"),
        (r#"{"search":"x","search_in":[]}"#, "search_in"),
    ] {
        error(&pool, CAPABILITIES, Some(body), 400, key).await?;
    }
    Ok(())
}
