//! Calendar groups and distributions from small stored runs.
#[path = "../../wamn-sim/tests/common/chart_run.rs"]
#[expect(dead_code, reason = "The chart tests share this fixture.")]
mod chart_run;
mod common;
use chart_run::{TestResult, store};
use serde_json::{Value, json};
use sqlx::PgPool;

async fn get(pool: &PgPool, path: &str, status: u16) -> TestResult<Value> {
    let r = common::request(pool, "GET", path, "", b"").await?;
    assert_eq!(r.content_type, "application/json");
    assert_eq!(r.status, status, "{path} {}", r.body);
    Ok(serde_json::from_str(&r.body)?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn months_weight_local_seconds_and_keep_empty_periods(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    sqlx::raw_sql("ALTER TABLE sim_daily DISABLE TRIGGER USER;
    DELETE FROM sim_daily;
    INSERT INTO sim_daily SELECT id,p,1,d,
        CASE WHEN d='2026-03-08' THEN 82800 ELSE 86400 END,
        z,z,z,array_fill((CASE WHEN p=2 THEN 100 WHEN d='2026-03-08' THEN 763
        WHEN d<'2026-03-01' THEN 10 ELSE 20 END)::numeric,ARRAY[5]),z,z,z,array_fill(0,ARRAY[5])
        FROM sim_run,generate_series(1,2) p,generate_series(0,41) n,
        LATERAL (SELECT date '2026-02-23'+n AS d,array_fill(0::numeric,ARRAY[5]) AS z) dates;
    ALTER TABLE sim_daily ENABLE TRIGGER USER;
    ALTER TABLE sim_line_result DISABLE TRIGGER USER;
    UPDATE sim_line_result SET need_date=CASE WHEN quantity IN (6,60) THEN date '2026-04-01' ELSE date '2026-02-23' END;
    ALTER TABLE sim_line_result ENABLE TRIGGER USER").execute(&pool).await?;
    let path = format!("/api/simulation/{run}/metric");
    let a=get(&pool,&format!("{path}?metric=stock_value,lines_due&policy=1&by=month&base_policy=2&month_from=2026-02-01&month_to=2026-04-01"),200).await?;
    // March has 743 hours. The short day adds 743 * 23 to the area.
    assert_eq!(
        a["rows"][1]["values"],
        json!({"stock_value":{"mean":"43"},"lines_due":{"mean":"0"}})
    );
    assert_eq!(a["rows"][1]["difference"]["stock_value"]["mean"], "-57");
    for (i, partial) in [true, false, true].into_iter().enumerate() {
        assert_eq!(a["dimensions"][0]["members"][i]["partial"], partial);
    }
    let w = get(
        &pool,
        &format!("{path}?metric=stock_value&policy=1&by=week,month&week=2026-02-23"),
        200,
    )
    .await?;
    assert_eq!(w["rows"][0]["values"]["stock_value"]["mean"], "10");
    assert_eq!(w["rows"][1]["values"]["stock_value"]["mean"], "20");
    let d = get(
        &pool,
        &format!("{path}/distribution?metric=lines_due&count_by=month&policy=1"),
        200,
    )
    .await?;
    assert_eq!(d["rows"][0]["left_out_months"], 2);
    assert_eq!(d["rows"][0]["units"], "1");
    let d = get(
        &pool,
        &format!("{path}/distribution?metric=lines_due&count_by=day&month=2026-03-01&policy=1"),
        200,
    )
    .await?;
    assert_eq!(d["rows"][0]["units"], "31");
    let d = get(
        &pool,
        &format!("{path}/distribution?metric=stock_value&count_by=month&policy=1&target=40"),
        200,
    )
    .await?;
    assert_eq!(d["rows"][0]["units"], "3");
    // Only March is above 40. February has 6 days and April has 5.
    let expected = sqlx::query_scalar::<_, String>("SELECT round(74300::numeric/1007,6)::text")
        .fetch_one(&pool)
        .await?;
    assert_eq!(d["rows"][0]["target"]["above"]["mean"], expected);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn sales_and_case_populations(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let path = format!("/api/simulation/{run}/metric/distribution");
    for (key, units) in [
        ("line", "3"),
        ("customer", "1"),
        ("site", "1"),
        ("order", "2"),
    ] {
        let d = get(
            &pool,
            &format!("{path}?metric=lines_late&count_by={key}&policy=1&trial=2"),
            200,
        )
        .await?;
        assert_eq!(d["rows"][0]["units"], units);
        if key == "line" {
            assert_eq!(d["rows"][0]["classes"][0]["units"], "1");
            assert_eq!(d["rows"][0]["classes"][1]["units"], "2");
        }
    }
    let d = get(
        &pool,
        &format!("{path}?metric=lines_late&count_by=policy&month=2026-01-01&trial=2&target=1"),
        200,
    )
    .await?;
    assert_eq!(d["rows"].as_array().map(Vec::len), Some(1));
    assert_eq!(d["rows"][0]["units"], "2");
    assert_eq!(d["rows"][0]["target"]["above"]["mean"], "50");
    let d = get(
        &pool,
        &format!("{path}?metric=lines_late&count_by=condition&by=policy"),
        200,
    )
    .await?;
    assert_eq!(d["rows"].as_array().map(Vec::len), Some(2));
    let d = get(
        &pool,
        &format!(
            "{path}?metric=lines_due&count_by=line&by=policy,condition,site,item,order,customer"
        ),
        200,
    )
    .await?;
    assert_eq!(d["rows"].as_array().map(Vec::len), Some(4));
    for key in ["day", "month"] {
        let d = get(
            &pool,
            &format!("{path}?metric=open_hours&count_by=work_center,{key}&policy=1"),
            200,
        )
        .await?;
        if key == "month" {
            assert_eq!(d["rows"][0]["left_out_months"], 1);
        } else {
            assert_eq!(d["rows"][0]["units"], "16");
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn calendar_rules_and_dimensions(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let path = format!("/api/simulation/{run}/metric");
    let a = get(
        &pool,
        &format!("{path}?metric=lines_due&by=policy,trial,condition,item,site,customer,order"),
        200,
    )
    .await?;
    assert_eq!(a["rows"].as_array().map(Vec::len), Some(20));
    for field in ["month", "month_from", "month_to"] {
        let e = get(
            &pool,
            &format!("{path}?metric=stock_value&by=policy&{field}=2026-01-02"),
            422,
        )
        .await?;
        assert_eq!(e["errors"][0]["field"], field);
        assert_eq!(e["errors"][0]["code"], "invalid_period");
    }
    for params in [
        "count_by=month&by=week",
        "count_by=week&by=month",
        "count_by=policy&base_policy=1",
    ] {
        let e = get(
            &pool,
            &format!("{path}/distribution?metric=stock_value&policy=1&{params}"),
            422,
        )
        .await?;
        assert_eq!(e["errors"][0]["code"], "incompatible_dimensions");
    }
    let list = get(&pool, "/api/simulation/metric?units=true", 200).await?;
    assert_eq!(list["max_dimensions"], 7);
    for m in list["metrics"].as_array().ok_or("metrics")? {
        for u in m["units"].as_array().ok_or("units")? {
            let dims = u["dimensions"].as_array().ok_or("dimensions")?;
            if dims.contains(&json!("trial")) {
                let counts = u["count_by"].as_array().ok_or("count_by")?;
                assert!(dims.iter().all(|d| counts.contains(d)), "{m}");
            }
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn weekly_only_stock_does_not_cross_months(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_item_daily DISABLE TRIGGER USER;
    DELETE FROM sim_item_daily;
    ALTER TABLE sim_item_daily ENABLE TRIGGER USER;
    ALTER TABLE sim_item_stock DISABLE TRIGGER USER",
    )
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO sim_item_stock VALUES($1,1,1,$2,$3,date '2026-01-26',604800,2,'{1,2,3,4,5}','{0,0,0,0,0}')")
    .bind(c.run).bind(c.items[0]).bind(c.sites[0]).execute(&pool).await?;
    sqlx::raw_sql("ALTER TABLE sim_item_stock ENABLE TRIGGER USER")
        .execute(&pool)
        .await?;
    for (path, field) in [
        ("?metric=item_stock_value&by=policy,month", "by"),
        (
            "?metric=item_stock_value&by=policy&month=2026-01-01",
            "month",
        ),
        (
            "/distribution?metric=item_stock_value&by=policy&count_by=month",
            "count_by",
        ),
        (
            "/distribution?metric=waiting_hours&by=policy&count_by=work_center,month",
            "count_by",
        ),
    ] {
        let e = get(
            &pool,
            &format!("/api/simulation/{}/metric{path}", c.run),
            422,
        )
        .await?;
        assert_eq!(e["errors"][0]["code"], "not_recorded");
        assert_eq!(e["errors"][0]["field"], field);
        assert_eq!(
            e["errors"][0]["message"],
            "This run saved weeks only. A week can cross a month."
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn hidden_trials_and_group_limit(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let path =
        format!("/api/simulation/{run}/metric/distribution?metric=stock_value&count_by=policy");
    let all = get(&pool, &path, 200).await?;
    let one = get(&pool, &format!("{path}&trial=1&policy=1"), 200).await?;
    assert_eq!(one["limits"], all["limits"]);
    assert_eq!(one["rows"][0]["units"], "1");
    assert_eq!(all["rows"][0]["units"], "2");
    sqlx::raw_sql("ALTER TABLE sim_daily DISABLE TRIGGER USER;
    INSERT INTO sim_daily SELECT sim_run_id,policy_number,1,day+n,seconds,purchased_value,assembly_value,
    finished_value,stock_value,wip_value,transit_value,processing_value,open_late_lines
    FROM sim_daily,generate_series(1,250) n WHERE day=date '2026-01-12';
    ALTER TABLE sim_daily ENABLE TRIGGER USER").execute(&pool).await?;
    for suffix in ["", "&limits=open,10,open"] {
        let e=get(&pool,&format!("/api/simulation/{run}/metric/distribution?metric=stock_value&count_by=trial&by=policy,day{suffix}"),422).await?;
        assert_eq!(e["errors"][0]["code"], "too_many_rows");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn conditions_share_trial_positions_and_skip_failed_cases(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    sqlx::raw_sql(
        r#"ALTER TABLE sim_run DISABLE TRIGGER USER;
        UPDATE sim_run SET trials_total=20, settings=settings ||
        '{"conditions":[{"name":"normal"},{"name":"slow"}],"condition_matrix":[
            {"name":"normal","condition":1,"event_variants":{}},
            {"name":"slow","condition":2,"event_variants":{}}]}'::jsonb;
        ALTER TABLE sim_run ENABLE TRIGGER USER;
        ALTER TABLE sim_case DISABLE TRIGGER USER;
        INSERT INTO sim_case SELECT id,1,2,'completed',NULL,'[]' FROM sim_run;
        INSERT INTO sim_case SELECT id,2,2,'failed','No plan','[]' FROM sim_run;
        ALTER TABLE sim_case ENABLE TRIGGER USER;
        ALTER TABLE sim_daily DISABLE TRIGGER USER;
        INSERT INTO sim_daily SELECT sim_run_id,1,2,day,seconds,purchased_value,assembly_value,
            finished_value,stock_value,wip_value,transit_value,processing_value,open_late_lines
            FROM sim_daily WHERE policy_number=2;
        ALTER TABLE sim_daily ENABLE TRIGGER USER"#,
    )
    .execute(&pool)
    .await?;
    let path = format!(
        "/api/simulation/{run}/metric/distribution?metric=stock_value&month=2026-01-01&target=50"
    );
    let a = get(&pool, &format!("{path}&count_by=condition&by=policy"), 200).await?;
    assert_eq!(a["rows"][0]["trials"], 5);
    assert_eq!(
        a["rows"][0]["target"]["above"],
        json!({"mean":"50","p10":"50","p90":"50"})
    );
    assert_eq!(a["rows"][1]["units"], "1");
    assert_eq!(a["rows"][1]["target"]["above"]["mean"], "100");
    assert_eq!(a["failed"][0]["condition"], 2);
    let e = get(&pool, &format!("{path}&count_by=policy"), 422).await?;
    assert_eq!(e["errors"][0]["field"], "condition");
    let a = get(
        &pool,
        &format!("{path}&count_by=policy&condition=2&base_condition=1&form=differences"),
        200,
    )
    .await?;
    assert_eq!(a["rows"][0]["units"], "1");
    assert_eq!(a["rows"][0]["target"]["above"]["mean"], "100");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_weeks_across_a_month_without_factory_days(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    sqlx::raw_sql(r#"ALTER TABLE sim_run DISABLE TRIGGER USER;
        UPDATE sim_run SET settings=settings ||
          '{"start_date":"2026-01-25","warm_up_days":1,"days":14,"timezone":"America/New_York"}'::jsonb;
        ALTER TABLE sim_run ENABLE TRIGGER USER;
        ALTER TABLE sim_daily DISABLE TRIGGER USER;
        DELETE FROM sim_daily;
        ALTER TABLE sim_daily ENABLE TRIGGER USER;
        ALTER TABLE sim_line_result DISABLE TRIGGER USER;
        UPDATE sim_line_result SET need_date=need_date+21;
        ALTER TABLE sim_line_result ENABLE TRIGGER USER"#).execute(&pool).await?;
    let path = format!("/api/simulation/{run}/metric");
    let a = get(
        &pool,
        &format!("{path}?metric=lines_due&unit=orders&by=week,month&policy=1"),
        200,
    )
    .await?;
    let rows = a["rows"].as_array().ok_or("rows")?;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["values"]["lines_due"]["mean"], "1");
    assert_eq!(rows[1]["values"]["lines_due"]["mean"], "0");
    assert_eq!(rows[2]["values"]["lines_due"]["mean"], "1");
    let a=get(&pool,&format!("{path}/distribution?metric=lines_due&unit=lines&count_by=week&policy=1&month=2026-02-01"),200).await?;
    assert_eq!(a["rows"][0]["left_out_weeks"], 1);
    assert_eq!(a["rows"][0]["units"], "1");
    Ok(())
}
