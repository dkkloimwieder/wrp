//! Independent sums of daily recordings and period reads.
#[path = "common/factory.rs"]
mod factory;
use factory::{Factory, TestResult, settings};
use serde_json::{Value, json};
use sim_core::settings::{LateVariant, Range, StopVariant};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::metric::{
    DistributionRequest, MetricFaultCode, MetricRequest, read_distribution, read_metrics,
};

#[sqlx::test(migrations = "../../migrations")]
async fn activity_per_trial(pool: PgPool) -> TestResult {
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
             SELECT to_jsonb(d)-'sim_run_id' v FROM sim_item_order_day d WHERE sim_run_id=$1 UNION ALL
             SELECT to_jsonb(d)-'sim_run_id' FROM sim_plan_change d WHERE sim_run_id=$1 UNION ALL
             SELECT to_jsonb(d)-'sim_run_id' FROM sim_item_supply_day d WHERE sim_run_id=$1 UNION ALL
             SELECT to_jsonb(d)-'sim_run_id' FROM sim_order_period d WHERE sim_run_id=$1 UNION ALL
             SELECT to_jsonb(d)-'sim_run_id' FROM sim_line_reason d WHERE sim_run_id=$1) s",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(previous.get_or_insert_with(|| rows.clone()), &rows);
        let late: bool = sqlx::query_scalar(
            "WITH a AS (
            SELECT policy_number,condition_number,reason,sum(late_days_millionths) n FROM sim_line_reason WHERE sim_run_id=$1 GROUP BY 1,2,3),
            b AS (SELECT policy_number,condition_number,reason,sum(late_days)*1000000 n FROM sim_late_reason WHERE sim_run_id=$1 GROUP BY 1,2,3)
            SELECT sum(a.n)>0 AND bool_and(a.n IS NOT DISTINCT FROM b.n) FROM a FULL JOIN b USING(policy_number,condition_number,reason)"
        ).bind(id).fetch_one(&pool).await?;
        assert!(late);
        let orders: bool = sqlx::query_scalar(
            "WITH trials AS (
             SELECT policy_number,condition_number,item_id,site_location_id,t,sum(orders[t]) n,sum(order_qty[t]) q,sum(setup_s[t]) s,round(sum(setup_cost[t]),6) c
             FROM sim_item_order_day, LATERAL generate_subscripts(orders,1) t WHERE sim_run_id=$1 GROUP BY 1,2,3,4,5),
             a AS (SELECT policy_number,condition_number,item_id,site_location_id,sum(n) n,sum(q) q,sum(s) s,sum(c) c FROM trials GROUP BY 1,2,3,4)
             SELECT sum(n)>0 AND bool_and((coalesce(n,0),coalesce(q,0),coalesce(s,0),coalesce(c,0)) IS NOT DISTINCT FROM
             (orders,order_qty,setup_seconds,setup_cost)) FROM a FULL JOIN (SELECT * FROM sim_item_check WHERE sim_run_id=$1) b USING(policy_number,condition_number,item_id,site_location_id)"
        ).bind(id).fetch_one(&pool).await?;
        assert!(orders);
        let plans: bool = sqlx::query_scalar("WITH a AS (
          SELECT policy_number,condition_number,item_id,site_location_id,sum(changed_qty[t]) c,sum(planned_qty[t]) p
          FROM sim_plan_change,LATERAL generate_subscripts(changed_qty,1) t WHERE sim_run_id=$1 GROUP BY 1,2,3,4)
          SELECT sum(p)>0 AND bool_and((c,p) IS NOT DISTINCT FROM (coalesce(changed_qty,0),coalesce(planned_qty,0)))
          FROM a FULL JOIN (SELECT * FROM sim_item_check WHERE sim_run_id=$1) b USING(policy_number,condition_number,item_id,site_location_id)").bind(id).fetch_one(&pool).await?;
        assert!(plans);
        // Each of the five differences rounds separately at six places in the pooled row.
        let supplies: bool = sqlx::query_scalar("WITH a AS (
          SELECT policy_number,condition_number,item_id,site_location_id,sum(quantity) q,sum(cost_difference) d,
          sum(actual_value) v,sum(quantity*standard_cost) e, min(standard_cost) lo,max(standard_cost) hi FROM sim_item_supply_day WHERE sim_run_id=$1 GROUP BY 1,2,3,4)
          SELECT sum(q)>0 AND bool_and(q IS NOT DISTINCT FROM units AND lo=hi AND round(lo,6)=standard_cost AND
          abs(d-(cause_lot_size+cause_run_time+cause_material+cause_scrap+cause_source))<=0.0000025 AND
          abs(v-e-d-cause_parts_cost)<=0.0000005 AND round(v/nullif(q,0),6) IS NOT DISTINCT FROM run_cost)
          FROM a FULL JOIN (SELECT * FROM sim_item_cost WHERE sim_run_id=$1) b USING(policy_number,condition_number,item_id,site_location_id)").bind(id).fetch_one(&pool).await?;
        assert!(supplies);
        let receipts: bool = sqlx::query_scalar("SELECT bool_and(cause_source_received=coalesce((SELECT round(sum(cost_difference),6)
         FROM sim_item_supply_day d WHERE d.order_type<>'make' AND (d.sim_run_id,d.policy_number,d.condition_number,d.trial)=
         (r.sim_run_id,r.policy_number,r.condition_number,r.trial)),0)) FROM sim_result r WHERE sim_run_id=$1").bind(id).fetch_one(&pool).await?;
        assert!(receipts);
        let reduced: bool = sqlx::query_scalar(
            "SELECT bool_and(r.reduced_orders IS NOT DISTINCT FROM (
                SELECT sum(d.reduced_orders[r.trial]) FROM sim_item_order_day d
                WHERE (d.sim_run_id,d.policy_number,d.condition_number)=
                      (r.sim_run_id,r.policy_number,r.condition_number)))
             FROM sim_result r WHERE sim_run_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert!(reduced);
        for (m, units, by) in [
            (
                "plan_changes",
                "quantity,planned_pct",
                "trial,item,site,item_type,day",
            ),
            (
                "item_supply_standard_cost",
                "value,estimate_pct,per_unit,quantity",
                "trial,item,site,item_type,order_type,month",
            ),
            (
                "item_supply_cost",
                "value,estimate_pct,per_unit,actual_value,actual_per_unit",
                "trial,item,site,item_type,order_type,week",
            ),
            (
                "item_supply_cost_difference",
                "value,estimate_pct,per_unit",
                "trial,item,site,item_type,order_type,day",
            ),
            (
                "cause_source_received",
                "value,estimate_pct",
                "trial,site,month",
            ),
            (
                "late_reasons",
                "days,days_pct,lines",
                "trial,reason,customer,line,order,month",
            ),
            (
                "item_orders",
                "orders,average_size,quantity,setup_hours,setup_cost",
                "trial,item,site,item_type,order_type,week",
            ),
            (
                "reduced_orders",
                "orders,orders_pct",
                "trial,order_type,day",
            ),
        ] {
            for u in units.split(',') {
                let q = request(m, u, by);
                let answer = json!(read_metrics(&pool, id, &q).await?);
                assert!(answer["total"].as_u64().is_some_and(|n| n > 0));
            }
        }
        // An omitted case is needed for a comparison or automatic class limits,
        // even if the ordinary request only selects the complete case.
        sqlx::raw_sql("ALTER TABLE sim_case_recording DISABLE TRIGGER USER;
            UPDATE sim_case_recording SET recorded_metrics=array_remove(array_remove(array_remove(recorded_metrics,'line_reasons'),'item_supplies'),'plan_changes')
            WHERE policy_number=2;
            ALTER TABLE sim_case_recording ENABLE TRIGGER USER;").execute(&pool).await?;
        for (m, u) in [
            ("plan_changes", "quantity"),
            ("item_supply_cost", "actual_value"),
        ] {
            let mut q = request(m, u, "policy,item,trial");
            read_metrics(&pool, id, &q).await?;
            q.base_policy = Some(2);
            let error = read_metrics(&pool, id, &q)
                .await
                .err()
                .ok_or("missing item recording")?;
            assert_eq!(error.metric_faults()[0].code, MetricFaultCode::NotRecorded);
            let d = DistributionRequest {
                metric: m.into(),
                unit: Some(u.into()),
                filters: q.filters,
                by: vec!["policy".into()],
                count_by: vec!["day".into()],
                ..Default::default()
            };
            let error = read_distribution(&pool, id, &d)
                .await
                .err()
                .ok_or("hidden item recording")?;
            assert_eq!(error.metric_faults()[0].code, MetricFaultCode::NotRecorded);
        }
        let mut q = request("late_reasons", "days", "policy,trial");
        read_metrics(&pool, id, &q).await?;
        q.base_policy = Some(2);
        let error = read_metrics(&pool, id, &q)
            .await
            .err()
            .ok_or("missing base")?;
        assert_eq!(error.metric_faults()[0].code, MetricFaultCode::NotRecorded);
        let d = DistributionRequest {
            metric: "late_reasons".into(),
            filters: q.filters,
            count_by: vec!["reason".into()],
            by: vec!["policy".into()],
            ..Default::default()
        };
        let error = read_distribution(&pool, id, &d)
            .await
            .err()
            .ok_or("missing hidden case")?;
        assert_eq!(error.metric_faults()[0].code, MetricFaultCode::NotRecorded);
    }
    Ok(())
}

fn request(m: &str, u: &str, by: &str) -> MetricRequest {
    let mut q = MetricRequest {
        metrics: vec![m.into()],
        units: vec![u.into()],
        by: by.split(',').map(String::from).collect(),
        limit: 200,
        ..Default::default()
    };
    q.filters.policy = Some([1].into());
    q
}
async fn first(pool: &PgPool, id: Uuid, q: &MetricRequest) -> TestResult<Value> {
    let answer = json!(read_metrics(pool, id, q).await?);
    Ok(answer["rows"][0]["values"][&q.metrics[0]]["value"].clone())
}

#[sqlx::test(migrations = "../../migrations")]
async fn first_reduction_and_later_setup(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut r = settings(10, &["one"]);
    r.trials = 2;
    let run = wamn_sim::start_run(&pool, r.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    sqlx::raw_sql("ALTER TABLE sim_item_order_day DISABLE TRIGGER USER;
            ALTER TABLE sim_order_period DISABLE TRIGGER USER;
            ALTER TABLE sim_line_reason DISABLE TRIGGER USER;
            DELETE FROM sim_item_order_day;
            DELETE FROM sim_order_period;
            DELETE FROM sim_line_reason;
            INSERT INTO sim_line_reason
            SELECT sim_run_id,policy_number,condition_number,sales_order_line_id,k,t,n
            FROM (SELECT * FROM sim_line_result LIMIT 1) s CROSS JOIN (VALUES ('stop',1,750000),('slow_work',1,2250000),('stop',2,1000000)) v(k,t,n);
            INSERT INTO sim_order_period
            SELECT sim_run_id,policy_number,condition_number,1,n,item_id,site_location_id,'make',first_day+a,first_day+b
            FROM (SELECT * FROM sim_item_daily ORDER BY item_id LIMIT 1) s CROSS JOIN (VALUES (1,0,5),(2,1,3),(3,2,2)) v(n,a,b);
            INSERT INTO sim_item_order_day
            SELECT sim_run_id,policy_number,condition_number,item_id,site_location_id,first_day+a,'make',ARRAY[n,0],ARRAY[q,0],ARRAY[s,0],ARRAY[c,0],ARRAY[r,0]
            FROM (SELECT * FROM sim_item_daily ORDER BY item_id LIMIT 1) d CROSS JOIN (VALUES (1,1,8,0,0,0),(2,1,2,0,0,0),(3,0,0,1800,15,1)) v(a,n,q,s,c,r);").execute(&pool).await?;
    let mut q = request("late_reasons", "lines", "trial");
    let mut d = DistributionRequest {
        metric: "late_reasons".into(),
        unit: Some("lines".into()),
        by: vec!["policy".into()],
        count_by: vec!["month".into()],
        ..Default::default()
    };
    d.filters.trial = Some([1].into());
    let a = json!(read_distribution(&pool, id, &d).await?);
    assert_eq!(a["rows"][0]["units"], "1");
    let mut by_reason = request("late_reasons", "days_pct", "trial,reason,week");
    by_reason.filters.reason = Some(["stop".into()].into());
    let response = json!(read_metrics(&pool, id, &by_reason).await?);
    assert!(
        response["rows"]
            .as_array()
            .ok_or("reason weeks")?
            .iter()
            .any(|r| r["values"]["late_reasons"]["value"] == "25")
    );
    assert_eq!(first(&pool, id, &q).await?, "1");
    q.filters.reason = Some(["stop".into()].into());
    q.units = vec!["days_pct".into()];
    assert_eq!(first(&pool, id, &q).await?, "25");
    q.filters.trial = Some([2].into());
    assert_eq!(first(&pool, id, &q).await?, "100");
    for (u, expected) in [
        ("average_size", "5"),
        ("setup_cost", "15"),
        ("setup_hours", "0.5"),
        ("quantity", "10"),
        ("orders", "2"),
    ] {
        assert_eq!(
            first(&pool, id, &request("item_orders", u, "trial")).await?,
            expected
        );
    }
    let mut q = request("reduced_orders", "orders_pct", "trial");
    assert_eq!(first(&pool, id, &q).await?, "33.333333");
    let days: Vec<chrono::NaiveDate> =
        sqlx::query_scalar("SELECT day FROM sim_item_order_day ORDER BY day")
            .fetch_all(&pool)
            .await?;
    q.filters.day.list = Some([days[0], days[2]].into());
    assert_eq!(first(&pool, id, &q).await?, "50");
    q.filters.order_type = Some(["buy".into()].into());
    assert_eq!(first(&pool, id, &q).await?, Value::Null);
    for (metric, unit, count, units, zeros, share) in [
        ("late_reasons", "days_pct", "reason", "7", "5", "71.428571"),
        ("item_orders", "orders", "order_type", "1", "0", "0"),
        ("reduced_orders", "orders_pct", "day", "6", "5", "83.333333"),
    ] {
        let mut d = DistributionRequest {
            metric: metric.into(),
            unit: Some(unit.into()),
            by: vec!["policy".into()],
            count_by: vec![count.into()],
            ..Default::default()
        };
        d.filters.trial = Some([1].into());
        let limits = if metric == "reduced_orders" {
            vec![1.into(), 50.into(), 51.into()]
        } else {
            vec![1.into()]
        };
        d.limits = wamn_sim::metric::ClassLimits::new(limits, true, true);
        let answer = read_distribution(&pool, id, &d).await?;
        assert_eq!(answer.rows.len(), 1);
        let row = json!(&answer.rows[0]);
        assert_eq!(row["units"], units, "{metric} {row}");
        assert_eq!(row["classes"][0]["units"], zeros);
        assert_eq!(row["classes"][0]["share"]["mean"], share);
        if metric == "reduced_orders" {
            assert_eq!(row["classes"][2]["units"], "1", "{row}");
            assert_eq!(row["classes"][2]["share"]["mean"], "16.666667");
        }
    }
    // A second base unit matters only on days with orders for that item.
    sqlx::raw_sql(
        "ALTER TABLE sim_item_fact DISABLE TRIGGER USER;
        UPDATE sim_item_fact SET base_unit_id=gen_random_uuid();
        INSERT INTO sim_item_order_day
        SELECT sim_run_id,policy_number,condition_number,item_id,site_location_id,first_day+4,'buy',
          ARRAY[1,0],ARRAY[4,0],ARRAY[0,0],ARRAY[0,0],ARRAY[0,0]
        FROM sim_item_daily WHERE item_id NOT IN (SELECT item_id FROM sim_item_order_day) LIMIT 1;",
    )
    .execute(&pool)
    .await?;
    for unit in ["quantity", "average_size"] {
        let mut query = request("item_orders", unit, "trial");
        let err = read_metrics(&pool, id, &query)
            .await
            .err()
            .ok_or("mixed units")?;
        assert_eq!(err.metric_faults()[0].code, MetricFaultCode::MixedUnits);
        query.filters.day.to = Some(days[2]);
        let expected = if unit == "quantity" { "10" } else { "5" };
        assert_eq!(first(&pool, id, &query).await?, expected);
    }
    sqlx::raw_sql("ALTER TABLE sim_case_recording DISABLE TRIGGER USER;
        UPDATE sim_case_recording SET recorded_metrics=array_remove(recorded_metrics,'order_periods')").execute(&pool).await?;
    let err = read_metrics(&pool, id, &q)
        .await
        .err()
        .ok_or("missing periods")?;
    assert_eq!(err.metric_faults()[0].code, MetricFaultCode::NotRecorded);
    assert_eq!(
        first(&pool, id, &request("item_orders", "orders", "trial")).await?,
        "3"
    );
    Ok(())
}

async fn two_policies(pool: &PgPool) -> TestResult<Uuid> {
    let f = Factory::new(pool, "UTC").await?;
    f.demand().await?;
    let mut r = settings(10, &["one", "two"]);
    r.trials = 1;
    let run = wamn_sim::start_run(pool, r.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    Ok(id)
}

#[sqlx::test(migrations = "../../migrations")]
async fn percentage_needs_both_keys_in_one_case(pool: PgPool) -> TestResult {
    let id = two_policies(&pool).await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_case_recording DISABLE TRIGGER USER;
        UPDATE sim_case_recording SET recorded_metrics=array_remove(recorded_metrics,
        CASE WHEN policy_number=1 THEN 'order_periods' ELSE 'item_orders' END)",
    )
    .execute(&pool)
    .await?;
    let list = json!(wamn_sim::metric::list_units(&pool, Some(id)).await?);
    let metric = list["metrics"]
        .as_array()
        .ok_or("metrics")?
        .iter()
        .find(|m| m["key"] == "reduced_orders")
        .ok_or("reductions")?;
    assert_eq!(metric["units"][0]["available"], true);
    let pct = &metric["units"][1];
    assert_eq!(pct["available"], false);
    assert_eq!(pct["dimensions"], json!([]));
    assert_eq!(pct["unavailable_cases"].as_array().ok_or("cases")?.len(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn zero_order_policy_counts(pool: PgPool) -> TestResult {
    let id = two_policies(&pool).await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_item_order_day DISABLE TRIGGER USER;
        DELETE FROM sim_item_order_day;
        INSERT INTO sim_item_order_day
        SELECT sim_run_id,policy_number,condition_number,item_id,site_location_id,first_day,'make',
        ARRAY[2],ARRAY[5],ARRAY[0],ARRAY[0],ARRAY[0]
        FROM sim_item_daily WHERE policy_number=1 LIMIT 1",
    )
    .execute(&pool)
    .await?;
    let mut d = DistributionRequest {
        metric: "item_orders".into(),
        count_by: vec!["policy".into()],
        by: vec!["item".into()],
        ..Default::default()
    };
    for fixed in [false, true] {
        if fixed {
            d.limits = wamn_sim::metric::ClassLimits::new(vec![1.into()], true, true);
        }
        let a = json!(read_distribution(&pool, id, &d).await?);
        let row = &a["rows"][0];
        assert_eq!(row["units"], "2");
        assert_eq!(row["classes"][0]["units"], "1");
        assert_eq!(row["classes"][0]["share"]["mean"], "50");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn supply_prices_and_plan_shares(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut r = settings(10, &["one"]);
    r.trials = 2;
    let run = wamn_sim::start_run(&pool, r.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    let mut pooled = request("item_supply_cost", "value", "policy");
    pooled.units.clear();
    let original = json!(read_metrics(&pool, id, &pooled).await?);
    sqlx::raw_sql("ALTER TABLE sim_plan_change DISABLE TRIGGER USER;
        ALTER TABLE sim_item_supply_day DISABLE TRIGGER USER;
        DELETE FROM sim_item_supply_day;
        UPDATE sim_plan_change SET changed_qty=array_fill(0,ARRAY[20]),planned_qty=array_fill(0,ARRAY[20]);
        UPDATE sim_plan_change SET changed_qty[1]=8,changed_qty[2]=3,changed_qty[3]=4,planned_qty[1]=2,planned_qty[3]=6
        WHERE item_id=(SELECT min(item_id::text)::uuid FROM sim_plan_change);
        INSERT INTO sim_item_supply_day SELECT sim_run_id,policy_number,condition_number,item_id,site_location_id,
            first_day+a,k,t,q,10,d,v FROM (SELECT * FROM sim_item_daily ORDER BY item_id LIMIT 1) s
            CROSS JOIN (VALUES (0,'make',1,0,5,6),(1,'buy',1,2,2,22),(2,'transfer',1,3,-2,32),(0,'make',2,1,4,15)) x(a,k,t,q,d,v)").execute(&pool).await?;
    assert_eq!(json!(read_metrics(&pool, id, &pooled).await?), original);
    for (m, u, want) in [
        ("plan_changes", "quantity", "12"),
        ("plan_changes", "planned_pct", "150"),
        ("item_supply_standard_cost", "quantity", "5"),
        ("item_supply_standard_cost", "per_unit", "10"),
        ("item_supply_standard_cost", "estimate_pct", "100"),
        ("item_supply_standard_cost", "value", "50"),
        ("item_supply_cost", "value", "55"),
        ("item_supply_cost", "estimate_pct", "110"),
        ("item_supply_cost", "actual_value", "60"),
        ("item_supply_cost", "actual_per_unit", "12"),
        ("item_supply_cost", "per_unit", "11"),
        ("item_supply_cost_difference", "value", "5"),
        ("item_supply_cost_difference", "estimate_pct", "10"),
        ("item_supply_cost_difference", "per_unit", "1"),
        ("cause_source_received", "estimate_pct", "0"),
    ] {
        assert_eq!(
            first(&pool, id, &request(m, u, "trial")).await?,
            want,
            "{m} {u}"
        );
    }
    let mut q = request("item_supply_cost", "actual_per_unit", "trial");
    q.filters.order_type = Some(["make".into()].into());
    assert_eq!(first(&pool, id, &q).await?, Value::Null);
    q.filters.trial = Some([2].into());
    assert_eq!(first(&pool, id, &q).await?, "15");
    let mut q = request("plan_changes", "planned_pct", "trial");
    q.filters.trial = Some([2].into());
    assert_eq!(first(&pool, id, &q).await?, Value::Null);
    let mut q = request("cause_source_received", "estimate_pct", "trial");
    let day: chrono::NaiveDate =
        sqlx::query_scalar("SELECT day FROM sim_item_supply_day WHERE order_type='buy'")
            .fetch_one(&pool)
            .await?;
    q.filters.day.list = Some([day].into());
    assert_eq!(first(&pool, id, &q).await?, "10");
    for (m, u, limit) in [
        ("item_supply_cost", "actual_per_unit", 13),
        ("plan_changes", "quantity", 5),
    ] {
        let d = DistributionRequest {
            metric: m.into(),
            unit: Some(u.into()),
            count_by: vec!["trial".into()],
            by: vec!["policy".into()],
            limits: wamn_sim::metric::ClassLimits::new(vec![limit.into()], true, true),
            ..Default::default()
        };
        let a = json!(read_distribution(&pool, id, &d).await?);
        assert_eq!(a["rows"][0]["units"], "2", "{a}");
        assert_eq!(a["rows"][0]["classes"][0]["units"], "1");
    }
    sqlx::raw_sql("ALTER TABLE sim_item_fact DISABLE TRIGGER USER;
        UPDATE sim_item_fact SET base_unit_id=gen_random_uuid();
        INSERT INTO sim_item_supply_day SELECT sim_run_id,policy_number,condition_number,item_id,site_location_id,first_day,'buy',1,2,5,0,10
        FROM sim_item_daily ORDER BY item_id DESC LIMIT 1;
        UPDATE sim_plan_change SET changed_qty[1]=1 WHERE item_id=(SELECT max(item_id::text)::uuid FROM sim_plan_change)").execute(&pool).await?;
    for (m, u) in [
        ("plan_changes", "planned_pct"),
        ("item_supply_cost", "per_unit"),
    ] {
        let err = read_metrics(&pool, id, &request(m, u, "trial"))
            .await
            .err()
            .ok_or("mixed units")?;
        assert_eq!(err.metric_faults()[0].code, MetricFaultCode::MixedUnits);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn hidden_supplies(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut r = settings(10, &["one", "two"]);
    r.trials = 2;
    let run = wamn_sim::start_run(&pool, r.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    sqlx::raw_sql("ALTER TABLE sim_item_supply_day DISABLE TRIGGER USER;
        DELETE FROM sim_item_supply_day;
        INSERT INTO sim_item_supply_day SELECT sim_run_id,policy_number,condition_number,item_id,site_location_id,first_day,'buy',2,2,5,0,10
        FROM sim_item_daily WHERE item_id=(SELECT min(item_id::text)::uuid FROM sim_item_daily)").execute(&pool).await?;
    let mut d = DistributionRequest {
        metric: "item_supply_cost".into(),
        unit: Some("value".into()),
        count_by: vec!["policy".into()],
        by: vec!["item".into()],
        ..Default::default()
    };
    for fixed in [true, false] {
        d.limits = fixed
            .then(|| wamn_sim::metric::ClassLimits::new(vec![1.into()], true, true))
            .flatten();
        d.filters.trial = Some([2].into());
        assert_eq!(read_distribution(&pool, id, &d).await?.rows.len(), 1);
        d.filters.trial = Some([1].into());
        assert!(read_distribution(&pool, id, &d).await?.rows.is_empty());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn zero_plan_unit(pool: PgPool) -> TestResult {
    let id = two_policies(&pool).await?;
    sqlx::raw_sql("ALTER TABLE sim_plan_change DISABLE TRIGGER USER;
        UPDATE sim_plan_change SET changed_qty=array_fill(0,ARRAY[10]),planned_qty=array_fill(0,ARRAY[10]);").execute(&pool).await?;
    let (item, unit): (Uuid, Uuid) = sqlx::query_as(
        "SELECT item_id,base_unit_id FROM sim_item_fact WHERE item_type IS NOT NULL LIMIT 1",
    )
    .fetch_one(&pool)
    .await?;
    let mut q = request("plan_changes", "quantity", "item,day,trial");
    q.filters
        .ids
        .insert(wamn_sim::metric::Dimension::Item, [item].into());
    let a = json!(read_metrics(&pool, id, &q).await?);
    assert_eq!(a["total"], 10);
    for row in a["rows"].as_array().ok_or("rows")? {
        assert_eq!(row["values"]["plan_changes"]["value"], "0");
        assert_eq!(row["base_unit"]["id"], unit.to_string());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn signed_item_differences(pool: PgPool) -> TestResult {
    let id = two_policies(&pool).await?;
    sqlx::raw_sql("ALTER TABLE sim_plan_change DISABLE TRIGGER USER;
        ALTER TABLE sim_item_supply_day DISABLE TRIGGER USER;
        DELETE FROM sim_item_supply_day;
        DELETE FROM sim_plan_change WHERE (item_id,site_location_id)<>(SELECT item_id,site_location_id FROM sim_plan_change ORDER BY 1,2 LIMIT 1);
        UPDATE sim_plan_change SET changed_qty=ARRAY[2,policy_number*3] || array_fill(0,ARRAY[8]);
        INSERT INTO sim_item_supply_day SELECT sim_run_id,policy_number,condition_number,item_id,site_location_id,first_day+n,'buy',1,1,10,v-10,v
        FROM sim_plan_change JOIN (VALUES(1,0,20),(1,1,40),(2,0,45)) x(p,n,v) ON policy_number=p").execute(&pool).await?;
    // Changed units are 2+3 against 2+6. Actual cost is 20+40 against 45.
    for (m, u, shown, base, difference) in [
        ("item_supply_cost", "actual_value", "60", "45", "15"),
        ("plan_changes", "quantity", "5", "8", "-3"),
    ] {
        let mut q = request(m, u, "policy,item,trial");
        q.base_policy = Some(2);
        let answer = json!(read_metrics(&pool, id, &q).await?);
        assert_eq!(answer["total"], 1);
        let row = &answer["rows"][0];
        assert_eq!(row["values"][m]["value"], shown);
        assert_eq!(row["base"][m]["value"], base);
        assert_eq!(row["difference"][m]["value"], difference, "{m}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn hidden_orders(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut r = settings(10, &["one", "two"]);
    r.trials = 2;
    let run = wamn_sim::start_run(&pool, r.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    sqlx::raw_sql("ALTER TABLE sim_item_order_day DISABLE TRIGGER USER;
        DELETE FROM sim_item_order_day;
        INSERT INTO sim_item_order_day SELECT sim_run_id,policy_number,condition_number,item_id,site_location_id,first_day,'buy','{0,1}','{0,5}','{0,0}','{0,0}','{0,0}' FROM sim_item_daily LIMIT 1").execute(&pool).await?;
    let mut d = DistributionRequest {
        metric: "item_orders".into(),
        unit: Some("orders".into()),
        count_by: vec!["policy".into()],
        by: vec!["item".into()],
        ..Default::default()
    };
    d.filters.trial = Some([2].into());
    assert_eq!(read_distribution(&pool, id, &d).await?.rows.len(), 1);
    d.filters.trial = Some([1].into());
    assert!(read_distribution(&pool, id, &d).await?.rows.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn hidden_groups_only_set_limits(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut r = settings(10, &["one", "two"]);
    r.trials = 2;
    let run = wamn_sim::start_run(&pool, r.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    sqlx::raw_sql("ALTER TABLE sim_item_supply_day DISABLE TRIGGER USER;
        DELETE FROM sim_item_supply_day;
        INSERT INTO sim_item_supply_day SELECT sim_run_id,policy_number,condition_number,gen_random_uuid(),site_location_id,first_day,'buy',CASE WHEN n=1 THEN 1 ELSE 2 END,1,n,0,n FROM (SELECT * FROM sim_item_daily LIMIT 1) s CROSS JOIN generate_series(1,501) n").execute(&pool).await?;
    let mut d = DistributionRequest {
        metric: "item_supply_cost".into(),
        unit: Some("value".into()),
        count_by: vec!["policy".into()],
        by: vec!["item".into()],
        ..Default::default()
    };
    d.filters.trial = Some([1].into());
    assert_eq!(read_distribution(&pool, id, &d).await?.rows.len(), 1);
    Ok(())
}
