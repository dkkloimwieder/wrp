//! HTTP requests for measures with units.
#[path = "../../wamn-sim/tests/common/chart_run.rs"]
#[expect(dead_code, reason = "Only the run ID is needed here.")]
mod chart_run;
mod common;
use chart_run::{TestResult, store};
use serde_json::Value;
use sqlx::PgPool;

async fn get(pool: &PgPool, path: &str, status: u16) -> TestResult<Value> {
    let response = common::request(pool, "GET", path, "", b"").await?;
    assert_eq!(response.content_type, "application/json");
    assert_eq!(response.status, status, "{path} {}", response.body);
    Ok(serde_json::from_str(&response.body)?)
}

async fn snapshot(pool: &PgPool) -> TestResult<chart_run::ChartRun> {
    let c = store(pool, true).await?;
    // Both sites have two gears at 2 and three axles at 4. Demand is
    // one gear a day at each site and no axles over ten input days.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("
        ALTER TABLE sim_run DISABLE TRIGGER USER;
        UPDATE sim_run SET settings=settings || '{{\"days\":8,\"warm_up_days\":2}}', recorded_metric_facts='{{item_facts,demand,center_rates}}';
        ALTER TABLE sim_run ENABLE TRIGGER USER;
        ALTER TABLE sim_item_daily DISABLE TRIGGER USER;
        UPDATE sim_item_daily SET standard_cost=2,unit_seconds=ARRAY(SELECT 2*s FROM unnest(seconds) s CROSS JOIN LATERAL generate_series(1,5+s*0));
        INSERT INTO sim_item_daily SELECT sim_run_id,1,1,'{}',site_location_id,first_day,seconds,4,
            ARRAY(SELECT 3*s FROM unnest(seconds) s CROSS JOIN LATERAL generate_series(1,5+s*0)),empty_seconds FROM sim_item_daily;
        ALTER TABLE sim_item_daily ENABLE TRIGGER USER;
        ALTER TABLE sim_item_fact DISABLE TRIGGER USER;
        INSERT INTO sim_item_fact(sim_run_id,item_id,site_location_id,item_type,base_unit_id,base_unit_code,base_unit_symbol)
        SELECT sim_run_id,item_id,site_location_id,CASE standard_cost WHEN 2 THEN 'finished' ELSE 'purchased' END,
            '00000000-0000-0000-0000-000000000001','EA','ea' FROM sim_item_daily;
        ALTER TABLE sim_item_fact ENABLE TRIGGER USER;
        ALTER TABLE sim_item_demand DISABLE TRIGGER USER;
        INSERT INTO sim_item_demand(sim_run_id,condition_number,item_id,site_location_id,demand_qty)
        SELECT sim_run_id,1,item_id,site_location_id,10 FROM sim_item_fact WHERE item_type='finished';
        ALTER TABLE sim_item_demand ENABLE TRIGGER USER;
        ALTER TABLE sim_center_fact DISABLE TRIGGER USER;
        INSERT INTO sim_center_fact(sim_run_id,work_center_id,hourly_rate)
        SELECT sim_run_id,work_center_id,CASE WHEN work_center_id='{}' THEN 10 ELSE 30 END FROM sim_center_daily;
        ALTER TABLE sim_center_fact ENABLE TRIGGER USER;
        UPDATE unit_of_measure SET symbol='edited';
        UPDATE work_center SET labor_rate=100;",c.items[1],c.centers[0]))).execute(pool).await?;
    Ok(c)
}

#[sqlx::test(migrations = "../../migrations")]
async fn eight_stock_groups(pool: PgPool) -> TestResult {
    let c = snapshot(&pool).await?;
    let path = format!("/api/simulation/{}/metric", c.run);
    for dims in [
        "",
        ",item",
        ",site",
        ",item_type",
        ",item,site",
        ",item,item_type",
        ",site,item_type",
        ",item,site,item_type",
    ] {
        let r=get(&pool,&format!("{path}?metric=item_stock_quantity,item_stock_value,stock_value,finished_value&unit=quantity,value,stock_pct,days_of_supply&policy=1&by=policy{dims}"),200).await?;
        let sites = if dims.contains("site") { 1 } else { 2 };
        let split = dims.contains("item");
        assert_eq!(
            r["total"],
            (if split { 2 } else { 1 }) * (3 - sites),
            "{dims}"
        );
        for row in r["rows"].as_array().ok_or("rows")? {
            let axle = row["by"]["item"] == c.items[1].to_string()
                || row["by"]["item_type"] == "purchased";
            let (qty, value, pct) = if axle {
                (3, 12, "75")
            } else if split {
                (2, 4, "25")
            } else {
                (5, 16, "100")
            };
            let v = &row["values"];
            assert_eq!(row["base_unit"]["symbol"], "ea");
            assert_eq!(v["item_stock_quantity"]["mean"], (qty * sites).to_string());
            assert_eq!(v["item_stock_value"]["mean"], (value * sites).to_string());
            assert_eq!(v["stock_value"]["mean"], pct);
            if axle {
                assert!(v["finished_value"]["mean"].is_null());
            } else {
                assert_eq!(v["finished_value"]["mean"], "2");
            }
        }
    }
    let q=get(&pool,&format!("{path}?metric=lines_due,lines_late&unit=quantity,quantity_pct&policy=1&trial=2&by=trial"),200).await?;
    assert_eq!(q["rows"][0]["values"]["lines_due"]["value"], "15");
    assert_eq!(q["rows"][0]["values"]["lines_late"]["value"], "66.666667");
    let q = get(
        &pool,
        &format!("{path}?metric=stock_value&by=policy&policy=1&unit=days_of_supply"),
        200,
    )
    .await?;
    assert_eq!(q["rows"][0]["values"]["stock_value"]["mean"], "5");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn mixed_units_and_filters(pool: PgPool) -> TestResult {
    let c = snapshot(&pool).await?;
    sqlx::raw_sql("ALTER TABLE sim_item_fact DISABLE TRIGGER USER;
        UPDATE sim_item_fact SET base_unit_id='00000000-0000-0000-0000-000000000002',base_unit_code='KG',base_unit_symbol='kg' WHERE item_type='purchased';
        ALTER TABLE sim_item_fact ENABLE TRIGGER USER").execute(&pool).await?;
    let path = format!("/api/simulation/{}/metric", c.run);
    for suffix in [
        "?metric=stock_value&by=policy",
        "?metric=lines_due&by=policy",
        "/distribution?metric=stock_value&count_by=item",
    ] {
        let e = get(
            &pool,
            &format!("{path}{suffix}&policy=1&unit=quantity"),
            422,
        )
        .await?;
        assert_eq!(e["errors"][0]["code"], "mixed_units");
    }
    let q=get(&pool,&format!("{path}?metric=stock_value,finished_value,purchased_value&unit=days_of_supply,quantity,quantity&by=policy&policy=1"),200).await?;
    assert_eq!(q["rows"][0]["values"]["stock_value"]["mean"], "8");
    assert_eq!(q["rows"][0]["base_units"]["finished_value"]["code"], "EA");
    assert_eq!(q["rows"][0]["base_units"]["purchased_value"]["code"], "KG");
    let q=get(&pool,&format!("{path}?metric=stock_value&unit=stock_pct&by=policy,item_type&policy=1&item_type=finished"),200).await?;
    assert_eq!(q["rows"][0]["values"]["stock_value"]["mean"], "100");
    let q=get(&pool,&format!("{path}/distribution?metric=stock_value&unit=quantity&count_by=item_type&policy=1&base_unit=00000000-0000-0000-0000-000000000002"),200).await?;
    assert_eq!(q["base_unit"]["symbol"], "kg");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn center_costs_use_saved_rates(pool: PgPool) -> TestResult {
    let c = snapshot(&pool).await?;
    let path = format!("/api/simulation/{}/metric?by=trial&policy=1&trial=2", c.run);
    let r=get(&pool,&format!("{path}&metric=run_hours,standard_hours,load_pct,efficiency_pct&unit=cost,cost,cost,lost_cost"),200).await?;
    // 7 hours at 10 and 10 at 30. One setup hour and one excess run hour.
    assert_eq!(
        r["rows"][0]["values"],
        serde_json::json!({"run_hours":{"value":"370"},"standard_hours":{"value":"360"},"load_pct":{"value":"380"},"efficiency_pct":{"value":"10"}})
    );
    let r = get(
        &pool,
        &format!("{path}&metric=stop_hours,setup_hours,open_hours&unit=cost"),
        200,
    )
    .await?;
    assert_eq!(
        r["rows"][0]["values"],
        serde_json::json!({"stop_hours":{"value":"10"},"setup_hours":{"value":"10"},"open_hours":{"value":"850"}})
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn old_run_has_no_rates_types_or_demand(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    for query in [
        "metric=stock_value&unit=days_of_supply",
        "metric=run_hours&unit=cost",
        "metric=stock_value&item_type=purchased",
    ] {
        let e = get(
            &pool,
            &format!("/api/simulation/{}/metric?by=policy&{query}", c.run),
            422,
        )
        .await?;
        assert_eq!(e["errors"][0]["code"], "not_recorded");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn opening_stops_and_missing_case(pool: PgPool) -> TestResult {
    let c = snapshot(&pool).await?;
    sqlx::raw_sql("ALTER TABLE sim_result DISABLE TRIGGER USER;
    UPDATE sim_result SET stop_open_hours=1;
    ALTER TABLE sim_result ENABLE TRIGGER USER;
    ALTER TABLE sim_case_recording DISABLE TRIGGER USER;
    INSERT INTO sim_case_recording SELECT id,1,1,'{shared_stops}' FROM sim_run;
    ALTER TABLE sim_case_recording ENABLE TRIGGER USER;
    ALTER TABLE sim_center_week DISABLE TRIGGER USER;
    INSERT INTO sim_center_week SELECT sim_run_id,1,1,work_center_id,date_trunc('week',first_day)::date,
        array_fill(3600,ARRAY[5]),array_fill(3600,ARRAY[5]),array_fill(0,ARRAY[5]),array_fill(7200,ARRAY[5]),array_fill(0,ARRAY[5]) FROM sim_center_daily;
    ALTER TABLE sim_center_week ENABLE TRIGGER USER;
    ALTER TABLE sim_shared_stop DISABLE TRIGGER USER;
    INSERT INTO sim_shared_stop SELECT sim_run_id,1,1,work_center_id,week,array_fill(0,ARRAY[5]) FROM sim_center_week WHERE work_center_id='00000000-0000-0000-0000-000000000002';
    ALTER TABLE sim_shared_stop ENABLE TRIGGER USER").execute(&pool).await?;
    let path = format!(
        "/api/simulation/{}/metric?by=policy&metric=stop_open_hours,free_hours,waiting_hours&unit=cost",
        c.run
    );
    let r = get(&pool, &format!("{path}&policy=1"), 200).await?;
    assert_eq!(
        r["rows"][0]["values"],
        serde_json::json!({"stop_open_hours":{"mean":"10"},"free_hours":{"mean":"80"},"waiting_hours":{"mean":"40"}})
    );
    let e = get(&pool, &path, 422).await?;
    assert_eq!(e["errors"][0]["code"], "not_recorded");
    let list = get(
        &pool,
        &format!("/api/simulation/metric?run={}&units=true", c.run),
        200,
    )
    .await?;
    let metric = list["metrics"]
        .as_array()
        .ok_or("metrics")?
        .iter()
        .find(|m| m["key"] == "stop_open_hours")
        .ok_or("stops")?;
    assert_eq!(metric["units"][2]["unavailable_cases"][0]["policy"], 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stock_rounds_after_adding_unit_seconds(pool: PgPool) -> TestResult {
    let c = snapshot(&pool).await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_item_daily DISABLE TRIGGER USER;
        DELETE FROM sim_item_daily WHERE ctid=(SELECT ctid FROM sim_item_daily LIMIT 1);
        UPDATE sim_item_daily SET seconds=array_fill(86400,ARRAY[8]),
          unit_seconds=array_fill(0.072::numeric,ARRAY[40]);
        ALTER TABLE sim_item_daily ENABLE TRIGGER USER",
    )
    .execute(&pool)
    .await?;
    // Three contributions of 0.072 / 86400 give exactly 0.0000025.
    let r=get(&pool,&format!("/api/simulation/{}/metric?metric=item_stock_quantity,stock_value&unit=quantity,quantity&by=policy&policy=1",c.run),200).await?;
    for key in ["item_stock_quantity", "stock_value"] {
        assert_eq!(r["rows"][0]["values"][key]["mean"], "0.000003");
    }
    Ok(())
}

async fn different_units_at_one_site(pool: &PgPool) -> TestResult<chart_run::ChartRun> {
    let c = snapshot(pool).await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE sim_item_fact DISABLE TRIGGER USER;
        UPDATE sim_item_fact SET base_unit_id=uuidv7(),base_unit_code='KG',base_unit_symbol='kg'
        WHERE item_type='purchased' AND site_location_id='{}';
        ALTER TABLE sim_item_fact ENABLE TRIGGER USER",
        c.sites[0]
    )))
    .execute(pool)
    .await?;
    Ok(c)
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_month_has_no_quantity_population(pool: PgPool) -> TestResult {
    let c = different_units_at_one_site(&pool).await?;
    let r = get(
        &pool,
        &format!(
            "/api/simulation/{}/metric?metric=stock_value&unit=quantity&by=policy&month=2030-02-01",
            c.run
        ),
        200,
    )
    .await?;
    assert_eq!(r["total"], 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn coverage_identifies_the_basis_at_each_site(pool: PgPool) -> TestResult {
    let c = different_units_at_one_site(&pool).await?;
    let r=get(&pool,&format!("/api/simulation/{}/metric?metric=stock_value&unit=days_of_supply&by=policy,site&policy=1",c.run),200).await?;
    assert_eq!(r["metrics"][0]["label"], "Days of supply");
    assert_eq!(r["total"], 2);
    for row in r["rows"].as_array().ok_or("rows")? {
        let mixed = row["by"]["site"] == c.sites[0].to_string();
        // One gear per day. Stock is five units or sixteen at cost.
        assert_eq!(
            row["values"]["stock_value"]["mean"],
            if mixed { "8" } else { "5" }
        );
        assert_eq!(
            row["coverage_basis"]["stock_value"],
            if mixed { "value" } else { "quantity" }
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn alternatives_require_recorded_facts(pool: PgPool) -> TestResult {
    let c = snapshot(&pool).await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_run DISABLE TRIGGER USER;
        UPDATE sim_run SET recorded_metric_facts=NULL;
        ALTER TABLE sim_run ENABLE TRIGGER USER",
    )
    .execute(&pool)
    .await?;
    let e = get(
        &pool,
        &format!(
            "/api/simulation/{}/metric?metric=stock_value&unit=quantity&by=policy&policy=1",
            c.run
        ),
        422,
    )
    .await?;
    assert_eq!(e["errors"][0]["code"], "unknown_base_unit");
    assert_eq!(
        e["errors"][0]["allowed"],
        serde_json::json!(["value", "stock_pct"])
    );
    Ok(())
}
