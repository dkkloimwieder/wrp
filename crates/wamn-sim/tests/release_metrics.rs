//! Independent release examples. The second recorded day has half the usual length.
#[path = "common/chart_run.rs"]
#[expect(dead_code, reason = "Other chart tests need more fields.")]
mod chart_run;
use chart_run::{ChartRun, TestResult, store};
use mrp_core::fixture::day;
use serde_json::{Value, json};
use sqlx::PgPool;
use wamn_sim::metric::{
    Dimension, DistributionRequest, MetricFaultCode, MetricRequest, list_units, read_distribution,
    read_metrics,
};

async fn sample(pool: &PgPool) -> TestResult<ChartRun> {
    let c = store(pool, true).await?;
    sqlx::raw_sql("ALTER TABLE sim_case_recording DISABLE TRIGGER USER;
        INSERT INTO sim_case_recording SELECT id, policy,1,'{sales_releases}' FROM sim_run,generate_series(1,2) policy;
        ALTER TABLE sim_case_recording ENABLE TRIGGER USER;
        ALTER TABLE sim_sales_release DISABLE TRIGGER USER;").execute(pool).await?;
    // The first line opens twice. The second has one late and one on-time release.
    // The third has overlapping releases. Its second one stays open.
    for (line, n, need, q, ship, end) in [
        (0, 1, 0, 1, Some(1), 1),
        (0, 2, 7, 3, None, 8),
        (1, 1, 0, 2, Some(7), 7),
        (1, 2, 1, 3, Some(1), 1),
        (2, 1, 0, 2, Some(7), 7),
        (2, 2, 1, 4, None, 8),
    ] {
        sqlx::query("INSERT INTO sim_sales_release SELECT $1,p,1,$2,$3,$4,$5,array_fill($6::smallint,ARRAY[5]),array_fill($7::smallint,ARRAY[5]) FROM generate_series(1,2) p")
        .bind(c.run).bind(c.lines[line]).bind(n).bind(day(need)).bind(q).bind(ship).bind(end).execute(pool).await?;
    }
    sqlx::raw_sql("ALTER TABLE sim_sales_release ENABLE TRIGGER USER")
        .execute(pool)
        .await?;
    Ok(c)
}
fn request(c: &ChartRun, metric: &str, unit: &str, by: &str) -> MetricRequest {
    let mut q = MetricRequest {
        metrics: vec![metric.into()],
        units: vec![unit.into()],
        by: by.split(',').map(String::from).collect(),
        limit: 1000,
        ..Default::default()
    };
    q.filters.policy = Some([1].into());
    q.filters.trial = Some([1].into());
    q.filters.ids.insert(Dimension::Order, [c.orders[0]].into());
    q
}
async fn values(pool: &PgPool, c: &ChartRun, q: &MetricRequest) -> TestResult<Vec<Value>> {
    let a = json!(read_metrics(pool, c.run, q).await?);
    Ok(a["rows"]
        .as_array()
        .ok_or("missing rows")?
        .iter()
        .map(|r| r["values"][&q.metrics[0]]["value"].clone())
        .collect())
}
const OPEN: &str = "open_late_lines";
const SHIP: &str = "shipped_goods";

#[sqlx::test(migrations = "../../migrations")]
async fn elapsed_time_and_cumulative_bases(pool: PgPool) -> TestResult {
    let c = sample(&pool).await?;
    // Open quantities 3, 2, 3. Due quantities 3, 6, 9. Day weights 2, 1, 2.
    for (unit, expected) in [
        ("lines", "1.4"),
        ("quantity", "2.8"),
        ("value", "5.6"),
        ("orders", "1"),
        ("lines_pct", "70"),
        ("orders_pct", "100"),
        ("quantity_pct", "46.666667"),
        ("value_pct", "46.666667"),
    ] {
        let q = request(&c, OPEN, unit, "trial,customer,month");
        assert_eq!(values(&pool, &c, &q).await?, [expected], "{unit}");
    }
    let mut q = request(&c, OPEN, "quantity_pct", "trial,week,day");
    q.filters.day.from = Some(day(1));
    assert_eq!(values(&pool, &c, &q).await?, ["33.333333", "33.333333"]);
    let mut q = request(&c, OPEN, "lines", "trial,day");
    q.filters.ids.clear();
    for (i, expected) in [["1", "0", "1"], ["1", "1", "0"], ["1", "1", "1"]]
        .into_iter()
        .enumerate()
    {
        q.filters.ids.insert(Dimension::Line, [c.lines[i]].into());
        assert_eq!(values(&pool, &c, &q).await?, expected);
    }
    q.filters.ids.clear();
    q.by.push("customer".into());
    assert_eq!(values(&pool, &c, &q).await?, ["3", "2", "2"]);
    q.units = vec!["orders".into()];
    assert_eq!(values(&pool, &c, &q).await?, ["2", "2", "2"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shipment_date_and_distinct_members(pool: PgPool) -> TestResult {
    let c = sample(&pool).await?;
    for (unit, expected) in [
        ("lines", ["0", "2", "1"]),
        ("quantity", ["0", "4", "2"]),
        ("value", ["0", "8", "4"]),
    ] {
        let q = request(&c, SHIP, unit, "trial,site,item,order,customer,day");
        assert_eq!(values(&pool, &c, &q).await?, expected);
    }
    let mut q = request(&c, SHIP, "lines", "trial,month,line");
    assert_eq!(values(&pool, &c, &q).await?, ["1", "1"]);
    q.by.pop();
    assert_eq!(values(&pool, &c, &q).await?, ["2"]);
    q.filters.ids.clear();
    q.units = vec!["quantity".into()];
    assert_eq!(
        read_metrics(&pool, c.run, &q)
            .await
            .err()
            .ok_or("request should fail")?
            .metric_faults()[0]
            .code,
        MetricFaultCode::UnknownBaseUnit
    );
    q.filters.day.to = Some(day(1));
    assert_eq!(values(&pool, &c, &q).await?, ["4"]);
    for metric in [OPEN, SHIP] {
        let d = DistributionRequest {
            metric: metric.into(),
            unit: Some("lines".into()),
            by: vec!["policy".into()],
            count_by: vec!["line".into()],
            limits: wamn_sim::metric::ClassLimits::new(vec![1.into()], true, true),
            ..Default::default()
        };
        let a = json!(read_distribution(&pool, c.run, &d).await?);
        let rows = a["rows"].as_array().ok_or("rows")?;
        assert_eq!(rows.len(), 2);
        // Each line shipped. The overdue averages are 0.8, 0.6 and 1.
        let expected = if metric == SHIP {
            [("0", "0"), ("3", "100")]
        } else {
            [("2", "66.666667"), ("1", "33.333333")]
        };
        for row in rows {
            assert_eq!(row["units"], "3");
            assert_eq!(row["classes"].as_array().ok_or("classes")?.len(), 2);
            for (i, (units, share)) in expected.into_iter().enumerate() {
                let class = &row["classes"][i];
                assert_eq!(class["units"], units, "{metric} class {i}");
                assert_eq!(class["share"]["mean"], share);
            }
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_case_is_not_an_empty_recording(pool: PgPool) -> TestResult {
    let c = sample(&pool).await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_case_recording DISABLE TRIGGER USER;
        DELETE FROM sim_case_recording WHERE policy_number=2;
        ALTER TABLE sim_case_recording ENABLE TRIGGER USER",
    )
    .execute(&pool)
    .await?;
    let list = json!(list_units(&pool, Some(c.run)).await?);
    let metric = list["metrics"]
        .as_array()
        .ok_or("metrics")?
        .iter()
        .find(|m| m["key"] == OPEN)
        .ok_or("open")?;
    assert_eq!(metric["units"].as_array().ok_or("units")?.len(), 8);
    assert_eq!(metric["units"][2]["unavailable_cases"][0]["policy"], 2);
    let mut q = request(&c, OPEN, "orders", "trial,day");
    assert_eq!(values(&pool, &c, &q).await?, ["1", "1", "1"]);
    q.filters.policy = Some([2].into());
    assert_eq!(
        read_metrics(&pool, c.run, &q)
            .await
            .err()
            .ok_or("request should fail")?
            .metric_faults()[0]
            .code,
        MetricFaultCode::NotRecorded
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_cost_and_empty_measurements(pool: PgPool) -> TestResult {
    let c = sample(&pool).await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_line_result DISABLE TRIGGER USER;
    UPDATE sim_line_result SET standard_cost=NULL;
    ALTER TABLE sim_line_result ENABLE TRIGGER USER;",
    )
    .execute(&pool)
    .await?;
    for metric in [OPEN, SHIP] {
        let q = request(&c, metric, "value", "trial,customer");
        let a = json!(read_metrics(&pool, c.run, &q).await?);
        assert_eq!(a["without_cost"][0]["lines"], 2);
        assert_eq!(a["rows"][0]["values"][metric]["value"], Value::Null);
    }
    let mut q = request(&c, SHIP, "value", "trial,customer");
    q.filters.day.to = Some(day(0));
    q.by = vec!["trial".into()];
    assert_eq!(values(&pool, &c, &q).await?, ["0"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn units_apply_to_due_releases_and_selected_shipments(pool: PgPool) -> TestResult {
    let c = sample(&pool).await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_run DISABLE TRIGGER USER;
        UPDATE sim_run SET recorded_metric_facts='{item_facts}';
        ALTER TABLE sim_run ENABLE TRIGGER USER;
        ALTER TABLE sim_item_fact DISABLE TRIGGER USER;
        INSERT INTO sim_item_fact(sim_run_id,item_id,site_location_id,base_unit_id,base_unit_code)
        SELECT DISTINCT sim_run_id,item_id,site_location_id,item_id,'test' FROM sim_line_result;
        ALTER TABLE sim_item_fact ENABLE TRIGGER USER",
    )
    .execute(&pool)
    .await?;
    let mut q = request(&c, OPEN, "quantity_pct", "trial");
    q.filters.ids.clear();
    q.filters.day.from = Some(day(7));
    let err = read_metrics(&pool, c.run, &q)
        .await
        .err()
        .ok_or("mixed units")?;
    assert_eq!(err.metric_faults()[0].code, MetricFaultCode::MixedUnits);
    q.filters
        .ids
        .insert(Dimension::BaseUnit, [c.items[0]].into());
    let answer = read_metrics(&pool, c.run, &q).await?;
    assert_eq!(
        answer.rows[0].base_unit.as_ref().map(|u| u.id),
        Some(c.items[0])
    );
    assert_eq!(values(&pool, &c, &q).await?, ["33.333333"]);
    q.metrics = vec![SHIP.into()];
    q.units = vec!["quantity".into()];
    assert_eq!(values(&pool, &c, &q).await?, ["2"]);
    q.filters.ids.clear();
    q.filters.day.from = None;
    q.filters.day.to = Some(day(1));
    assert_eq!(values(&pool, &c, &q).await?, ["4"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn percentages_give_each_counted_day_one_vote(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    let mut d = DistributionRequest {
        metric: OPEN.into(),
        unit: Some("lines_pct".into()),
        by: vec!["policy".into()],
        count_by: vec!["day".into()],
        limits: wamn_sim::metric::ClassLimits::new(vec![40.into()], false, false),
        ..Default::default()
    };
    d.filters.trial = Some([2].into());
    d.filters.policy = Some([1].into());
    d.filters.day.from = Some(day(1));
    // One of two lines on the short day, one of three on the full day.
    let a = json!(read_distribution(&pool, c.run, &d).await?);
    for i in 0..2 {
        assert_eq!(a["rows"][0]["classes"][i]["share"]["mean"], "50");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn omitted_unit_uses_releases_without_daily_rows(pool: PgPool) -> TestResult {
    let c = sample(&pool).await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_run DISABLE TRIGGER USER;
        UPDATE sim_run SET settings=settings || '{\"start_date\":\"2026-01-05\",\"days\":2}';
        ALTER TABLE sim_run ENABLE TRIGGER USER;
        ALTER TABLE sim_daily DISABLE TRIGGER USER;
        DELETE FROM sim_daily;
        ALTER TABLE sim_daily ENABLE TRIGGER USER",
    )
    .execute(&pool)
    .await?;
    let mut q = request(&c, OPEN, "lines", "policy,trial,day");
    q.filters.ids.clear();
    assert_eq!(values(&pool, &c, &q).await?, ["3", "2"]);
    q.units.clear();
    assert_eq!(values(&pool, &c, &q).await?, ["3", "2"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shipped_value_keeps_site_day_rounding(pool: PgPool) -> TestResult {
    let c = sample(&pool).await?;
    sqlx::raw_sql("ALTER TABLE sim_sales_release DISABLE TRIGGER USER;
        ALTER TABLE sim_line_result DISABLE TRIGGER USER;
        ALTER TABLE sim_site_daily DISABLE TRIGGER USER;
        DELETE FROM sim_sales_release WHERE shipment_days[1] IS NULL OR release_number<>1;
        UPDATE sim_sales_release SET quantity=0.1;
        UPDATE sim_line_result SET standard_cost=1.000004;
        UPDATE sim_site_daily SET shipped_value=array_fill(0::numeric,ARRAY[5]);
        UPDATE sim_site_daily SET shipped_value=array_fill(0.1,ARRAY[5])
        WHERE day>(SELECT min(day) FROM sim_daily) AND site_location_id IN(SELECT site_location_id FROM sim_line_result);
        ALTER TABLE sim_site_daily ENABLE TRIGGER USER;
        ALTER TABLE sim_line_result ENABLE TRIGGER USER;
        DELETE FROM sim_sales_release WHERE sales_order_line_id IN(SELECT sales_order_line_id FROM sim_line_result WHERE need_date>(SELECT min(day) FROM sim_daily));
        ALTER TABLE sim_sales_release ENABLE TRIGGER USER").execute(&pool).await?;
    let mut q = request(&c, SHIP, "value", "trial");
    q.filters.ids.clear();
    assert_eq!(values(&pool, &c, &q).await?, ["0.2"]);
    q.filters
        .ids
        .insert(Dimension::Customer, [c.customer].into());
    assert_eq!(values(&pool, &c, &q).await?, ["0.2"]);
    // On the same day the two amounts reach 0.2000008 before rounding.
    sqlx::raw_sql(
        "ALTER TABLE sim_sales_release DISABLE TRIGGER USER;
        UPDATE sim_sales_release SET shipment_days=array_fill(7::smallint,ARRAY[5]);
        ALTER TABLE sim_sales_release ENABLE TRIGGER USER",
    )
    .execute(&pool)
    .await?;
    assert_eq!(values(&pool, &c, &q).await?, ["0.200001"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn overdue_days_vote_equally(pool: PgPool) -> TestResult {
    let c = sample(&pool).await?;
    let mut d = DistributionRequest {
        metric: OPEN.into(),
        unit: Some("quantity_pct".into()),
        by: vec!["policy".into()],
        count_by: vec!["day".into()],
        limits: wamn_sim::metric::ClassLimits::new(vec![50.into()], true, true),
        ..Default::default()
    };
    d.filters = request(&c, OPEN, "quantity_pct", "policy").filters;
    d.filters.day.to = Some(day(1));
    // The full day has 3 of 3 overdue. The half day has 2 of 6.
    let a = json!(read_distribution(&pool, c.run, &d).await?);
    assert_eq!(a["rows"][0]["classes"][1]["share"]["mean"], "50");
    Ok(())
}
