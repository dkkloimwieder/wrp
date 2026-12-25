mod common;
#[path = "../../wamn-mrp/src/bin/wamn-mrp/seed.rs"]
mod seed;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::PgPool;

const PATH: &str = "/api/demand-forecast.csv";
const HEADER: &str = "item,site_location,bucket_date,quantity,uom,scenario\n";
const REQUIRED: &str = "item,site_location,bucket_date,quantity\n";

async fn export(pool: &PgPool, query: &str) -> Result<String> {
    let response = common::request(pool, "GET", &format!("{PATH}{query}"), "", b"").await?;
    assert_eq!(response.status, 200, "{}", response.body);
    assert_eq!(response.content_type, "text/csv; charset=utf-8");
    Ok(response.body)
}

async fn upload(pool: &PgPool, file: &str, status: u16) -> Result<Value> {
    let response = common::request(
        pool,
        "POST",
        PATH,
        "text/csv; charset=utf-8",
        file.as_bytes(),
    )
    .await?;
    assert_eq!(response.status, status, "{}", response.body);
    assert_eq!(response.content_type, "application/json");
    Ok(serde_json::from_str(&response.body)?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn uploading_the_export_leaves_every_forecast_unchanged(pool: PgPool) -> Result<()> {
    seed::load(&pool, "2026-01-05".parse()?).await?;
    sqlx::raw_sql(
        "UPDATE unit_of_measure_type SET whole_units=false;
         UPDATE demand_pool SET number='DEFAULT' WHERE is_default;
         INSERT INTO demand_pool (number,name,type_id,status_id)
         SELECT 'OTHER','Other',type_id,status_id FROM demand_pool;
         INSERT INTO demand_forecast
             (id,item_id,site_location_id,demand_pool_id,bucket_date,quantity,uom_id,scenario)
         SELECT uuidv7(),i.id,l.id,d.id,v.day::date,v.qty,i.stock_uom_id,v.scenario
         FROM (VALUES ('PUMP','PLANT','DEFAULT','2026-02-03',0,'high'),
                      ('BEARING','PLANT','DEFAULT','2026-02-01',10.50,'high, west'),
                      ('BEARING','PLANT','DEFAULT','2026-02-05',100,'baseline'),
                      ('PUMP','DC','DEFAULT','2026-02-02',20,'high'),
                      ('PUMP','DC','OTHER','2026-02-02',99,'high'))
             v(item,site,pool,day,qty,scenario)
         JOIN item i ON i.number=v.item JOIN location l ON l.number=v.site
         JOIN demand_pool d ON d.number=v.pool",
    )
    .execute(&pool)
    .await?;
    let rows = || {
        sqlx::query_scalar::<_, String>(
            "SELECT row_to_json(f)::text FROM demand_forecast f ORDER BY id",
        )
        .fetch_all(&pool)
    };
    let before = rows().await?;
    let file = export(&pool, "").await?;
    assert_eq!(
        file,
        format!(
            "{HEADER}\
        BEARING,PLANT,2026-02-04,3,DEMO-EA,baseline\n\
        BEARING,PLANT,2026-02-05,100,DEMO-EA,baseline\n\
        BEARING,PLANT,2026-02-01,10.5,DEMO-EA,\"high, west\"\n\
        PUMP,DC,2026-02-02,20,DEMO-EA,high\n\
        PUMP,PLANT,2026-02-03,0,DEMO-EA,high\n"
        )
    );
    assert_eq!(
        upload(&pool, &file, 200).await?,
        json!({"demand_forecast":{"inserted":0,"updated":0}})
    );
    assert_eq!(rows().await?, before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_zero_quantity_removes_demand_from_the_next_plan(pool: PgPool) -> Result<()> {
    seed::load(&pool, "2026-01-05".parse()?).await?;
    let file = format!("{REQUIRED}BEARING,PLANT,2026-02-04,0\nSHAFT,PLANT,2026-02-05,12\n");
    assert_eq!(
        upload(&pool, &file, 200).await?,
        json!({"demand_forecast":{"inserted":1,"updated":1}})
    );
    assert_eq!(
        export(&pool, "").await?,
        format!(
            "{HEADER}\
        BEARING,PLANT,2026-02-04,0,DEMO-EA,baseline\n\
        SHAFT,PLANT,2026-02-05,12,DEMO-EA,baseline\n"
        )
    );
    let run = wamn_mrp::run(
        &pool,
        &wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new("2026-01-05T00:00:00Z".parse()?),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?;
    let demand: Vec<(String, String)> = sqlx::query_as(
        "SELECT i.number,trim_scale(r.required_qty)::text FROM mrp_requirement r
         JOIN item i ON i.id=r.item_id WHERE r.mrp_run_id=$1 AND r.demand_forecast_id IS NOT NULL",
    )
    .bind(run.run_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(demand, [("SHAFT".into(), "12".into())]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn all_errors_name_the_file_lines_and_nothing_changes(pool: PgPool) -> Result<()> {
    seed::load(&pool, "2026-01-05".parse()?).await?;
    let file = format!(
        "{HEADER}\
        SHAFT,PLANT,2026-02-05,5,,\"two\nlines\"\n\
        UNKNOWN,PLANT,2026-02-05,1,,\n\
        BEARING,PLANT,12/20/2026,3,,\n\
        BEARING,PLANT,2026-02-04,8,,\n\
        BEARING,PLANT,2026-02-04,9,DEMO-EA,baseline\n\
        PUMP,PLANT,2026-02-05,NaN,,\n\
        PUMP,PLANT,2026-02-06,-1,,\n"
    );
    let result = upload(&pool, &file, 422).await?;
    assert_eq!(result["code"], "invalid_data");
    assert!(result["message"].is_string());
    let errors = result["errors"].as_array().context("CSV errors")?;
    assert_eq!(errors.len(), 5, "{result}");
    for (error, (line, field, part)) in errors.iter().zip([
        (4, "item", "Unknown"),
        (5, "bucket_date", "Expected YYYY-MM-DD."),
        (7, "item", "line 6"),
        (8, "quantity", "finite number"),
        (9, "quantity", "demand_forecast_quantity_check"),
    ]) {
        assert_eq!(error["line"], line, "{result}");
        assert_eq!(error["field"], field);
        assert!(
            error["message"].as_str().context("message")?.contains(part),
            "{error}"
        );
        assert_eq!(error.as_object().context("error")?.len(), 3);
    }
    assert_eq!(
        export(&pool, "").await?,
        format!("{HEADER}BEARING,PLANT,2026-02-04,3,DEMO-EA,baseline\n")
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_byte_order_mark_and_reordered_columns_are_accepted(pool: PgPool) -> Result<()> {
    seed::load(&pool, "2026-01-05".parse()?).await?;
    let file = "\u{feff}quantity,scenario,bucket_date,site_location,item,uom\r\n1.25, high ,2026-02-02,DC,PUMP,\r\n";
    let refused = upload(&pool, file, 422).await?;
    assert_eq!(
        refused["errors"],
        json!([{
            "line":2,"field":"quantity",
            "message":"Forecast PUMP at DC for 2026-02-02, scenario  high  has 1.25 DEMO-EA, but item PUMP has whole units."
        }])
    );
    sqlx::query("UPDATE unit_of_measure_type SET whole_units=false")
        .execute(&pool)
        .await?;
    assert_eq!(
        upload(&pool, file, 200).await?,
        json!({"demand_forecast":{"inserted":1,"updated":0}})
    );
    assert_eq!(
        export(&pool, "?site=DC&scenario=%20high%20").await?,
        format!("{HEADER}PUMP,DC,2026-02-02,1.25,DEMO-EA, high \n")
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn filters_distinguish_an_unknown_site_from_an_empty_result(pool: PgPool) -> Result<()> {
    seed::load(&pool, "2026-01-05".parse()?).await?;
    for query in ["?scenario=missing", "?site=DC"] {
        assert_eq!(export(&pool, query).await?, HEADER);
    }
    for (query, status) in [
        ("?site=missing", 404),
        ("?site=PLANT-BIN", 404),
        ("?item=PUMP", 400),
        ("?scenario=%00", 400),
        ("?site=PLANT%00", 400),
    ] {
        let response = common::request(&pool, "GET", &format!("{PATH}{query}"), "", b"").await?;
        assert_eq!(response.status, status, "{query}");
        let error: Value = serde_json::from_str(&response.body)?;
        assert!(error["message"].is_string());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_files_and_media_types_are_rejected(pool: PgPool) -> Result<()> {
    let error = upload(&pool, "", 400).await?;
    assert!(
        error["message"]
            .as_str()
            .context("message")?
            .contains("item")
    );
    for (file, part) in [
        ("item,site_location,quantity\n", "bucket_date"),
        ("item,site_location,bucket_date,quantity,item\n", "item"),
        ("item,site_location,bucket_date,quantity,pool\n", "pool"),
    ] {
        let error = upload(&pool, &format!("\n{file}"), 400).await?;
        let message = error["message"].as_str().context("message")?;
        assert!(
            message.contains(part) && message.contains("line 2"),
            "{error}"
        );
    }
    for record in ["x,y,z", "x,y,z,1,extra"] {
        let error = upload(&pool, &format!("{REQUIRED}\n{record}\n"), 400).await?;
        let message = error["message"].as_str().context("message")?;
        assert!(
            message.contains("quantity") && message.contains("line 3"),
            "{error}"
        );
    }
    let response = common::request(&pool, "POST", PATH, "application/json", b"{}").await?;
    assert_eq!(response.status, 415);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stray_quotes_go_through_row_checks(pool: PgPool) -> Result<()> {
    let file = format!("{REQUIRED}x,y,z,1\"2\n");
    let result = upload(&pool, &file, 422).await?;
    let errors = result["errors"].as_array().context("CSV errors")?;
    assert!(
        errors
            .iter()
            .any(|e| e["line"] == 2 && e["field"] == "quantity"),
        "{result}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_utf8_names_the_physical_line(pool: PgPool) -> Result<()> {
    let response = common::request(
        &pool,
        "POST",
        PATH,
        "text/csv",
        b"item,site_location,bucket_date,quantity\r\n\r\n\"first\r\n\xff\",y,z,1",
    )
    .await?;
    assert_eq!(response.status, 400);
    assert!(response.body.contains("line 4"), "{}", response.body);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn updates_use_the_stock_unit_and_report_items_without_one(pool: PgPool) -> Result<()> {
    seed::load(&pool, "2026-01-05".parse()?).await?;
    sqlx::raw_sql(
        "INSERT INTO unit_of_measure (uom_type_id,code,name,conversion_rate)
         SELECT id,'BOX','Box',10 FROM unit_of_measure_type;
         UPDATE demand_forecast SET uom_id=(SELECT id FROM unit_of_measure WHERE code='BOX');
         INSERT INTO item (number,name,uom_type_id,type_id,status_id)
         SELECT 'SERVICE','Service',uom_type_id,(SELECT id FROM item_type WHERE code='non_inventory'),status_id
         FROM item WHERE number='PUMP';"
    ).execute(&pool).await?;
    upload(
        &pool,
        &format!("{HEADER}BEARING,PLANT,2026-02-04,3,,\n"),
        200,
    )
    .await?;
    assert_eq!(
        export(&pool, "").await?,
        format!("{HEADER}BEARING,PLANT,2026-02-04,3,DEMO-EA,baseline\n")
    );
    let result = upload(
        &pool,
        &format!("{REQUIRED}SERVICE,PLANT,2026-02-04,3\n"),
        422,
    )
    .await?;
    let error = &result["errors"][0];
    assert_eq!(error["field"], "item");
    assert!(
        error["message"]
            .as_str()
            .context("message")?
            .contains("uom")
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn dates_must_be_exact_and_errors_use_the_csv_columns(pool: PgPool) -> Result<()> {
    seed::load(&pool, "2026-01-05".parse()?).await?;
    let file = "item,site_location,bucket_date,quantity\r\n\r\n\
        BEARING,PLANT,today,1\r\nBEARING,PLANT,2026-2-01,2\r\n\
        BEARING,PLANT,2026-02-29,3\r\nBEARING,PLANT,2026-02-04,abc\r\n";
    let result = upload(&pool, file, 422).await?;
    let errors = result["errors"].as_array().context("CSV errors")?;
    assert_eq!(errors.len(), 4, "{result}");
    for (error, line) in errors[..3].iter().zip(3..=5) {
        assert_eq!(error["line"], line);
        assert_eq!(error["field"], "bucket_date");
        assert!(
            error["message"]
                .as_str()
                .context("message")?
                .contains("YYYY-MM-DD")
        );
    }
    assert_eq!(errors[3]["field"], "quantity");
    let result = upload(
        &pool,
        &format!("{REQUIRED}BEARING,PLANT,2026-02-04,-1\n"),
        422,
    )
    .await?;
    assert_eq!(result["errors"][0]["field"], "quantity");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_error_after_a_quoted_carriage_return_uses_the_physical_line(
    pool: PgPool,
) -> Result<()> {
    seed::load(&pool, "2026-01-05".parse()?).await?;
    let file = "item,site_location,bucket_date,quantity,scenario\r\
        SHAFT,PLANT,2026-02-05,1,\"first\rsecond\"\r\
        PUMP,UNKNOWN,2026-02-04,1,baseline\r";
    let result = upload(&pool, file, 422).await?;
    assert_eq!(result["errors"][0]["field"], "site_location");
    assert_eq!(result["errors"][0]["line"], 4);
    Ok(())
}
