//! Independent sums of daily recordings and period reads.
#[path = "common/factory.rs"]
mod factory;
use factory::{Factory, TestResult, settings};
use serde_json::{Value, json};
use sim_core::settings::{LateVariant, Range, StopVariant};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::metric::{MetricRequest, read_metrics};

async fn values(pool: &PgPool, id: Uuid, key: &str, unit: &str, by: &str) -> TestResult<Value> {
    let mut q = MetricRequest {
        metrics: vec![key.into()],
        by: by.split(',').map(String::from).collect(),
        limit: 200,
        ..Default::default()
    };
    q.filters.policy = Some([1].into());
    q.filters.trial = Some([1].into());
    if !unit.is_empty() {
        q.units.push(unit.into());
    }
    Ok(json!(read_metrics(pool, id, &q).await?))
}

#[sqlx::test(migrations = "../../migrations")]
async fn daily_sums_per_trial(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "America/New_York").await?;
    f.demand().await?;
    let mut r = settings(27, &["one", "two"]);
    r.threads = Some(4);
    r.trials = 2;
    r.event_variants.station_stops = vec![StopVariant {
        mean_open_hours: 20.into(),
        repair_hours: Range::normal(12.into(), 26.into()),
    }];
    r.event_variants.late_purchases = vec![LateVariant {
        percent: 100.into(),
        days: Range::normal(2.into(), 5.into()),
    }];
    r.event_variants.assembly_scrap_pct = vec![Range::normal(5.into(), 20.into())];
    let mut previous = None;
    for _ in 0..2 {
        let run = wamn_sim::start_run(&pool, r.clone().into()).await?;
        let id = run.run_id();
        run.complete(|_| {}).await?;
        let rows: String = sqlx::query_scalar(
            "SELECT jsonb_agg(v ORDER BY v)::text FROM (
            SELECT to_jsonb(t)-'sim_run_id' v FROM sim_center_detail t WHERE sim_run_id=$1 UNION ALL
            SELECT to_jsonb(t)-'sim_run_id' FROM sim_purchase_day t WHERE sim_run_id=$1 UNION ALL
            SELECT to_jsonb(t)-'sim_run_id' FROM sim_site_cost_day t WHERE sim_run_id=$1) r",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(previous.get_or_insert_with(|| rows.clone()), &rows);
        let centers:bool=sqlx::query_scalar("WITH days AS (
            SELECT policy_number,condition_number,work_center_id,date_trunc('week',first_day+(i-1)/2)::date AS week,
              (i-1)%2+1 t,sum(gap_s[i]) gap,sum(waiting_s[i]) waiting,sum(stop_open_s[i]) stopped
            FROM sim_center_detail JOIN sim_center_daily USING(sim_run_id,policy_number,condition_number,work_center_id),
            LATERAL generate_subscripts(gap_s,1) i WHERE sim_run_id=$1 GROUP BY 1,2,3,4,5)
            SELECT sum(stopped)>0 AND bool_and(gap=coalesce(gap_seconds[t],0) AND waiting=coalesce(waiting_seconds[t],0)
                AND stopped=coalesce(stop_open_seconds[t],0))
            FROM days LEFT JOIN (SELECT * FROM sim_center_week WHERE sim_run_id=$1) w
            USING(policy_number,condition_number,work_center_id,week)").bind(id).fetch_one(&pool).await?;
        assert!(centers);
        // Money is stored at event precision in the new rows. Only the original
        // vendor total rounds to six places, so the difference is at most 0.0000005.
        let vendors:bool=sqlx::query_scalar("SELECT sum(v.late_days[t])>0 AND bool_and(
            (v.orders[t],v.deliveries[t],v.on_time[t],v.late_days[t],v.purchase_value[t],v.price_difference[t])=
            (SELECT coalesce(sum(d.orders[t]),0),coalesce(sum(d.deliveries[t]),0),coalesce(sum(d.on_time[t]),0),
             coalesce(sum(d.late_days[t]),0),round(coalesce(sum(d.purchase_value[t]),0),6),round(coalesce(sum(d.price_difference[t]),0),6)
             FROM sim_purchase_day d WHERE (d.sim_run_id,d.policy_number,d.condition_number,d.vendor_id)=
             (v.sim_run_id,v.policy_number,v.condition_number,v.vendor_id)))
            FROM sim_vendor_result v,generate_subscripts(v.orders,1) t WHERE sim_run_id=$1").bind(id).fetch_one(&pool).await?;
        assert!(vendors);
        // Each site day and the total can round by at most half a millionth.
        let costs = || {
            sqlx::query_scalar::<_,bool>("SELECT count(*)=4 AND sum(scrapped_value)>0 AND bool_and(
            n>0 AND complete AND num_nulls(cause_lot_size,cause_run_time,cause_material,
                cause_source,cause_scrap,scrapped_value,loss_value)=0 AND
            greatest(abs(a-cause_lot_size),abs(b-cause_run_time),abs(c-cause_material),abs(d-cause_source),
            abs(e-cause_scrap),abs(f-scrapped_value),abs(g-loss_value)) <= (n+1)*0.0000005)
            FROM sim_result r CROSS JOIN LATERAL (
            SELECT count(*) n,bool_and(num_nulls(reason_lot_size[trial],reason_run_time[trial],
                reason_material[trial],reason_source[trial],s.cause_scrap[trial],
                j.scrapped_value[trial],j.loss_value[trial])=0) complete,
            sum(reason_lot_size[trial]) a,sum(reason_run_time[trial]) b,
            sum(reason_material[trial]) c,sum(reason_source[trial]) d,sum(s.cause_scrap[trial]) e,
            sum(j.scrapped_value[trial]) f,sum(j.loss_value[trial]) g
            FROM sim_site_cost_day j JOIN sim_site_daily s USING(sim_run_id,policy_number,condition_number,site_location_id,day)
            WHERE (j.sim_run_id,j.policy_number,j.condition_number)=(r.sim_run_id,r.policy_number,r.condition_number)) x
            WHERE r.sim_run_id=$1").bind(id)
        };
        assert!(costs().fetch_one(&pool).await?);
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(
            "ALTER TABLE sim_site_cost_day DISABLE TRIGGER USER;
            UPDATE sim_site_cost_day SET reason_material=ARRAY[NULL,NULL]::numeric[];
            ALTER TABLE sim_result DISABLE TRIGGER USER;
            UPDATE sim_result SET cause_material=125;",
        )
        .execute(&mut *tx)
        .await?;
        assert!(!costs().fetch_one(&mut *tx).await?);
        tx.rollback().await?;
        for (key, unit) in [
            ("free_hours", "open_pct"),
            ("waiting_hours", "average_queue"),
            ("stop_open_hours", "cost"),
            ("vendor_orders", ""),
            ("vendor_deliveries", "deliveries"),
            ("vendor_late", "deliveries_pct"),
            ("vendor_on_time_pct", "deliveries"),
            ("vendor_purchase_value", "value"),
            ("vendor_price_difference", "cheapest_pct"),
            ("vendor_average_days_late", "highest_days"),
            ("cause_lot_size", ""),
            ("cause_run_time", "estimate_pct"),
            ("cause_material", "value"),
            ("cause_source", "value"),
            ("cause_scrap", "value"),
            ("scrapped_value", "value"),
            ("loss_value", "value"),
        ] {
            for period in ["day", "week", "month"] {
                let by = if key.starts_with("cause_")
                    || key.ends_with("_value") && !key.starts_with("vendor")
                {
                    format!("trial,site,{period}")
                } else {
                    format!("trial,{period}")
                };
                let a = values(&pool, id, key, unit, &by).await?;
                assert!(a["total"].as_u64().is_some_and(|n| n > 0), "{key} {by}");
            }
        }
        let max = values(
            &pool,
            id,
            "vendor_average_days_late",
            "highest_days",
            "trial",
        )
        .await?;
        let expected:Option<i16>=sqlx::query_scalar("SELECT max(highest_late_days[1]) FROM sim_purchase_day WHERE sim_run_id=$1 AND policy_number=1").bind(id).fetch_one(&pool).await?;
        assert_eq!(
            max["rows"][0]["values"]["vendor_average_days_late"]["value"],
            json!(expected.map(|v| v.to_string()))
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_week_in_two_months(pool: PgPool) -> TestResult {
    use wamn_sim::metric::{DistributionRequest, read_distribution};
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut r = settings(28, &["base"]);
    r.trials = 1;
    let run = wamn_sim::start_run(&pool, r.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    sqlx::raw_sql("ALTER TABLE sim_purchase_day DISABLE TRIGGER USER;
        DELETE FROM sim_purchase_day;
        INSERT INTO sim_purchase_day
        SELECT sim_run_id,1,1,vendor_id,day,ARRAY[o],ARRAY[n],ARRAY[good],ARRAY[late],ARRAY[highest]::smallint[],ARRAY[v],ARRAY[p]
        FROM (SELECT * FROM sim_vendor_result LIMIT 1) s CROSS JOIN
        (VALUES ('2026-01-30'::date,2,1,0,3,3,15,15),('2026-01-31',0,3,2,7,7,0,0),('2026-02-01',1,2,2,0,NULL,20,5)) x(day,o,n,good,late,highest,v,p);
        ALTER TABLE sim_purchase_day ENABLE TRIGGER USER;
        ALTER TABLE sim_center_detail DISABLE TRIGGER USER;
        UPDATE sim_center_detail SET waiting_s=array_fill(0::bigint,ARRAY[28]),stop_open_once_s=array_fill(0::bigint,ARRAY[28]);
        UPDATE sim_center_detail SET waiting_s[26]=7200,stop_open_once_s[26]=3600,stop_open_once_s[28]=7200
          WHERE work_center_id=(SELECT work_center_id FROM sim_center_detail LIMIT 1);
        ALTER TABLE sim_center_detail ENABLE TRIGGER USER;
        ALTER TABLE sim_site_cost_day DISABLE TRIGGER USER;
        UPDATE sim_site_cost_day SET reason_material=ARRAY[0];
        UPDATE sim_site_cost_day SET reason_material=ARRAY[CASE WHEN day='2026-02-01' THEN -4 ELSE 3 END]
          WHERE day>='2026-01-30' AND site_location_id=(SELECT site_location_id FROM sim_site_cost_day LIMIT 1);
        ALTER TABLE sim_site_cost_day ENABLE TRIGGER USER;").execute(&pool).await?;
    for (key, unit, expected) in [
        ("vendor_orders", "", json!(["2", "1"])),
        ("vendor_on_time_pct", "", json!(["50", "100"])),
        ("vendor_late", "deliveries", json!(["2", "0"])),
        (
            "vendor_average_days_late",
            "average_days",
            json!(["5", null]),
        ),
        (
            "vendor_average_days_late",
            "highest_days",
            json!(["7", null]),
        ),
        ("vendor_average_days_late", "total_days", json!(["10", "0"])),
        (
            "vendor_price_difference",
            "cheapest_pct",
            json!([null, "33.333333"]),
        ),
        ("stop_open_hours", "hours", json!(["1", "2"])),
        ("stop_open_hours", "cost", json!(["80", "160"])),
        ("waiting_hours", "hours", json!(["2", "0"])),
        ("cause_material", "", json!(["6", "-4"])),
    ] {
        let a = values(&pool, id, key, unit, "trial,month").await?;
        let amounts: Vec<_> = a["rows"]
            .as_array()
            .ok_or("rows")?
            .iter()
            .map(|r| r["values"][key]["value"].clone())
            .collect();
        assert_eq!(json!(amounts), expected, "{key} {unit}");
    }
    // Changing only the daily amounts cannot change the original totals.
    let (material, price): (String, String) = sqlx::query_as(
        "SELECT trim_scale(cause_material)::text,
       (SELECT trim_scale(sum(purchase_value[1]))::text FROM sim_vendor_result)
       FROM sim_result",
    )
    .fetch_one(&pool)
    .await?;
    for (key, expected) in [
        ("cause_material", material),
        ("vendor_purchase_value", price),
    ] {
        let a = values(&pool, id, key, "value", "trial").await?;
        assert_eq!(a["rows"][0]["values"][key]["value"], expected);
    }
    let weeks = values(&pool, id, "stop_open_hours", "", "trial,week").await?;
    assert_eq!(weeks["rows"][3]["values"]["stop_open_hours"]["value"], "3");
    let days = values(&pool, id, "vendor_orders", "", "trial,day").await?;
    assert_eq!(days["total"], 28);
    assert_eq!(days["rows"][0]["values"]["vendor_orders"]["value"], "0");
    for (key, unit) in [
        ("vendor_orders", "orders"),
        ("waiting_hours", "average_queue"),
        ("cause_material", "value"),
    ] {
        let q = DistributionRequest {
            metric: key.into(),
            unit: Some(unit.into()),
            count_by: vec!["day".into()],
            by: vec!["policy".into()],
            ..Default::default()
        };
        let answer = read_distribution(&pool, id, &q).await?;
        assert_eq!(answer.rows.len(), 1);
        let row = &answer.rows[0];
        // Average queue has no value on the eight closed weekend days.
        let days = if key == "waiting_hours" { "20" } else { "28" };
        assert_eq!(json!(row.units), days, "{key}");
        if key == "vendor_orders" {
            let counts: Vec<_> = row.classes.iter().map(|class| json!(class.units)).collect();
            assert_eq!(json!(counts), json!(["26", "1", "1"]));
        }
    }
    sqlx::raw_sql(
        "ALTER TABLE sim_purchase_day DISABLE TRIGGER USER;
        DELETE FROM sim_purchase_day;
        ALTER TABLE sim_purchase_day ENABLE TRIGGER USER;",
    )
    .execute(&pool)
    .await?;
    let max = values(
        &pool,
        id,
        "vendor_average_days_late",
        "highest_days",
        "trial",
    )
    .await?;
    assert_eq!(max["total"], 1);
    assert!(max["rows"][0]["values"]["vendor_average_days_late"]["value"].is_null());
    sqlx::raw_sql(
        "ALTER TABLE sim_case_recording DISABLE TRIGGER USER;
        UPDATE sim_case_recording SET recorded_metrics=ARRAY['scrap_days','shared_stops'];
        ALTER TABLE sim_case_recording ENABLE TRIGGER USER;",
    )
    .execute(&pool)
    .await?;
    for (key, unit) in [
        ("vendor_orders", "orders"),
        ("vendor_average_days_late", "highest_days"),
        ("waiting_hours", "average_queue"),
        ("cause_material", "value"),
    ] {
        assert!(
            values(&pool, id, key, unit, "trial,day").await.is_err(),
            "{key}"
        );
    }
    values(&pool, id, "waiting_hours", "hours", "trial,week").await?;
    values(&pool, id, "scrapped_value", "value", "trial,day").await?;
    values(&pool, id, "cause_material", "value", "trial").await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn recorded_week_without_vendors(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let mut r = settings(7, &["base"]);
    r.trials = 1;
    let run = wamn_sim::start_run(&pool, r.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    // Keep the complete recording key and model an empty purchase catalog.
    sqlx::raw_sql(
        "ALTER TABLE sim_purchase_day DISABLE TRIGGER USER;
        DELETE FROM sim_purchase_day;
        ALTER TABLE sim_purchase_day ENABLE TRIGGER USER;
        ALTER TABLE sim_vendor_result DISABLE TRIGGER USER;
        DELETE FROM sim_vendor_result;
        ALTER TABLE sim_vendor_result ENABLE TRIGGER USER;",
    )
    .execute(&pool)
    .await?;
    for (key, unit, expected) in [
        ("vendor_orders", "orders", json!("0")),
        ("vendor_on_time_pct", "", Value::Null),
        ("vendor_average_days_late", "highest_days", Value::Null),
    ] {
        let a = values(&pool, id, key, unit, "trial,day").await?;
        assert_eq!(a["total"], 7);
        for row in a["rows"].as_array().ok_or("rows")? {
            assert_eq!(row["values"][key]["value"], expected);
        }
    }
    let a = values(&pool, id, "vendor_orders", "orders", "vendor,day").await?;
    assert_eq!(a["total"], 0);
    Ok(())
}
