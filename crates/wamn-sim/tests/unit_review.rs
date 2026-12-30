//! Historical measurements and comparisons.
#[path = "common/chart_run.rs"]
#[expect(dead_code, reason = "Each test uses only a few fixture records.")]
mod chart_run;
use chart_run::{TestResult, store};
use serde_json::json;
use sqlx::PgPool;
use wamn_sim::metric::{Dimension, MetricRequest, list_units, read_metrics};

fn query(metric: &str, unit: &str, by: &str) -> MetricRequest {
    let mut q = MetricRequest {
        metrics: vec![metric.into()],
        units: vec![unit.into()],
        by: by.split(',').map(String::from).collect(),
        limit: 100,
        ..Default::default()
    };
    q.filters.policy = Some([1].into());
    q.filters.trial = Some([2].into());
    q
}

#[sqlx::test(migrations = "../../migrations")]
async fn weekly_share_includes_unlisted_items(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    sqlx::raw_sql("ALTER TABLE sim_item_daily DISABLE TRIGGER USER;
      ALTER TABLE sim_item_stock DISABLE TRIGGER USER;
      INSERT INTO sim_item_stock SELECT sim_run_id,policy_number,condition_number,item_id,site_location_id,first_day,129600,2,'{1,1,1,1,1}','{0,0,0,0,0}' FROM sim_item_daily;
      DELETE FROM sim_item_daily;
      ALTER TABLE sim_item_daily ENABLE TRIGGER USER;
      ALTER TABLE sim_item_stock ENABLE TRIGGER USER").execute(&pool).await?;
    for m in ["item_stock_value", "stock_value"] {
        let a = json!(read_metrics(&pool, c.run, &query(m, "value", "policy,item,week")).await?);
        assert_eq!(a["rows"][0]["values"][m]["mean"], "4");
    }
    let mut q = query("item_stock_value", "stock_pct", "item,week");
    let a = json!(read_metrics(&pool, c.run, &q).await?);
    // Two sites each hold one unit worth 2. The factory has 20 on both days.
    assert_eq!(a["rows"][0]["values"]["item_stock_value"]["mean"], "20");
    // First site stock is 12 for two parts of the week and 15 for one.
    q.filters.ids.insert(Dimension::Site, [c.sites[0]].into());
    let site = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(
        site["rows"][0]["values"]["item_stock_value"]["mean"],
        "15.384615"
    );
    q.filters.ids.insert(Dimension::Item, [c.items[0]].into());
    let a = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(a["rows"][0]["values"]["item_stock_value"]["mean"], "100");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn absent_class_has_zero_share_with_a_population(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    let mut q = query("lines_due", "lines_pct", "policy,late_class");
    q.filters.ids.insert(Dimension::Line, [c.lines[0]].into());
    q.base_policy = Some(2);
    let a = json!(read_metrics(&pool, c.run, &q).await?);
    let rows = a["rows"].as_array().ok_or("rows")?;
    let late = rows
        .iter()
        .find(|r| r["by"]["late_class"] == "1")
        .ok_or("late")?;
    assert_eq!(late["base"]["lines_due"]["mean"], "0");
    assert_eq!(late["difference"]["lines_due"]["mean"], "100");
    assert_eq!(rows.len(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn value_chart_does_not_label_historical_quantities_from_catalog(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    let q = query("lines_late", "value", "line");
    let a = json!(read_metrics(&pool, c.run, &q).await?);
    let details = &a["dimensions"][0]["members"][0]["details"];
    assert!(details["quantity"].is_string());
    assert!(details["unit"].is_null(), "{details}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stop_share_uses_seconds(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    let mut center = sim_core::result::work_center_hours(
        mrp_core::ExtKey(c.centers[0].to_string()),
        0.into(),
        0.into(),
        1.into(),
        1.into(),
    );
    center.stop_open_hours = Some(rust_decimal::Decimal::new(16667, 6));
    let mut tx = pool.begin().await?;
    sqlx::query("ALTER TABLE sim_result DISABLE TRIGGER USER")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE sim_result SET work_centers=$1::text::jsonb,stop_open_hours=0.016667,stop_hours=1",
    )
    .bind(json!([center]).to_string())
    .execute(&mut *tx)
    .await?;
    sqlx::query("ALTER TABLE sim_result ENABLE TRIGGER USER")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    for by in ["trial", "trial,work_center"] {
        let q = query("stop_open_hours", "open_pct", by);
        let a = json!(read_metrics(&pool, c.run, &q).await?);
        assert_eq!(
            a["rows"][0]["values"]["stop_open_hours"]["value"],
            "1.666667"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn maximum_delay_describes_only_shipped_lines(pool: PgPool) -> TestResult {
    let list = list_units(&pool, None).await?;
    let metric = list
        .metrics
        .iter()
        .find(|m| m.key == "max_days_late")
        .ok_or("maximum")?;
    let unit = &metric.units.as_ref().ok_or("units")?[0];
    assert!(
        unit.options.description.contains("shipped late"),
        "{}",
        unit.options.description
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn load_counts_work(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    let mut center = sim_core::result::work_center_hours(
        mrp_core::ExtKey(c.centers[0].to_string()),
        2.into(),
        6.into(),
        1.into(),
        10.into(),
    );
    center.stop_open_hours = Some(1.into());
    sqlx::raw_sql("ALTER TABLE sim_result DISABLE TRIGGER USER")
        .execute(&pool)
        .await?;
    sqlx::query(
        "UPDATE sim_result SET work_centers=$1::text::jsonb,stop_open_hours=1,stop_hours=1",
    )
    .bind(json!([center]).to_string())
    .execute(&pool)
    .await?;
    let a = json!(
        read_metrics(
            &pool,
            c.run,
            &query("load_pct", "open_pct", "trial,work_center")
        )
        .await?
    );
    assert_eq!(a["rows"][0]["values"]["load_pct"]["value"], "80");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn absent_filtered_class(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    let mut q = query("lines_due", "lines_pct", "policy");
    q.filters.ids.insert(Dimension::Line, [c.lines[0]].into());
    q.filters.late_class = Some([wamn_sim::metric::LateClass::NotShipped].into());
    let a = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(a["rows"][0]["values"]["lines_due"]["mean"], "0");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn best_needs_common_unit(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_run DISABLE TRIGGER USER;
        UPDATE sim_run SET recorded_metric_facts='{item_facts}';
        ALTER TABLE sim_item_fact DISABLE TRIGGER USER;
        INSERT INTO sim_item_fact(sim_run_id,item_id,site_location_id,base_unit_id,base_unit_code)
        SELECT DISTINCT sim_run_id,item_id,site_location_id,item_id,'test' FROM sim_line_result;
        ALTER TABLE sim_line_result DISABLE TRIGGER USER; UPDATE sim_line_result SET days_late='{1,1,1,1,1}' WHERE policy_number=2;",
    )
    .execute(&pool)
    .await?;
    sqlx::query("DELETE FROM sim_line_result WHERE (policy_number=1) <> (item_id=$1)")
        .bind(c.items[0])
        .execute(&pool)
        .await?;
    let mut q = query("lines_late", "quantity", "policy");
    q.filters.policy = None;
    q.filters.trial = None;
    assert_eq!(read_metrics(&pool, c.run, &q).await?.rows.len(), 2);
    q.statistics = Some(vec!["distance_to_best".into()]);
    let e = read_metrics(&pool, c.run, &q)
        .await
        .err()
        .ok_or("mixed policies")?;
    assert_eq!(
        e.metric_faults()[0].code,
        wamn_sim::metric::MetricFaultCode::MixedUnits
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_factory_deliveries(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    sqlx::raw_sql("ALTER TABLE sim_vendor_result DISABLE TRIGGER USER;
        DELETE FROM sim_vendor_result;
        ALTER TABLE sim_case_recording DISABLE TRIGGER USER;
        INSERT INTO sim_case_recording SELECT id, policy,1,'{purchase_days}' FROM sim_run,generate_series(1,2) policy").execute(&pool).await?;
    let a = json!(
        read_metrics(
            &pool,
            c.run,
            &query("vendor_deliveries", "deliveries", "policy")
        )
        .await?
    );
    assert_eq!(a["rows"][0]["values"]["vendor_deliveries"]["mean"], "0");
    Ok(())
}
