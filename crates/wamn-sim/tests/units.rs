//! Units of stored simulation metrics.
#[path = "common/chart_run.rs"]
#[expect(
    dead_code,
    reason = "The fixture also names records for other chart tests."
)]
mod chart_run;
use chart_run::{TestResult, store};
use sqlx::PgPool;
use wamn_sim::metric::{
    DistributionRequest, MetricRequest, list_metrics, read_distribution, read_metrics,
};

fn request(keys: &str, by: &str) -> MetricRequest {
    MetricRequest {
        metrics: keys.split(',').map(String::from).collect(),
        by: by.split(',').map(String::from).collect(),
        limit: 1000,
        ..Default::default()
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn legacy_bytes(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let list = list_metrics(&pool, None).await?;
    let answer = read_metrics(
        &pool,
        run,
        &request("stock_value,lines_late", "policy,week"),
    )
    .await?;
    let distribution = read_distribution(
        &pool,
        run,
        &DistributionRequest {
            metric: "stock_value".into(),
            count_by: vec!["trial".into()],
            by: vec!["policy".into()],
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        serde_json::to_vec(&list)?,
        include_bytes!("units/list.json").as_slice()
    );
    assert_eq!(
        serde_json::to_vec(&answer)?,
        include_bytes!("units/answer.json").as_slice()
    );
    assert_eq!(
        serde_json::to_vec(&distribution)?,
        include_bytes!("units/distribution.json").as_slice()
    );
    Ok(())
}

use mrp_core::fixture::day;
use serde_json::{Value, json};
use wamn_sim::metric::{Dimension, MetricFaultCode, list_units};

fn selected(keys: &str, units: &str, by: &str) -> MetricRequest {
    let mut q = request(keys, by);
    q.units = units.split(',').map(String::from).collect();
    q.filters.policy = Some([1].into());
    q.filters.trial = Some([2, 3].into());
    q
}

#[sqlx::test(migrations = "../../migrations")]
async fn split_orders_costs_classes_and_delays(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    let mut q = selected(
        "lines_due,lines_late,missed_lines,lines_on_time",
        "orders,orders_pct,value,lines_pct",
        "trial",
    );
    let answer = json!(read_metrics(&pool, c.run, &q).await?);
    // Two lines share the first order. Trial 2 ships four and six units late.
    assert_eq!(
        answer["rows"][0]["values"],
        json!({"lines_due":{"value":"2"},"lines_late":{"value":"100"},"missed_lines":{"value":"20"},"lines_on_time":{"value":"33.333333"}})
    );
    assert_eq!(answer["rows"][1]["values"]["lines_late"]["value"], "50");
    q = selected(
        "average_days_late,average_days_late_all,days_past_need",
        "total_days,highest_days,total_days",
        "trial",
    );
    let answer = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(
        answer["rows"][0]["values"],
        json!({"average_days_late":{"value":"3"},"average_days_late_all":{"value":"2"},"days_past_need":{"value":"3"}})
    );
    q = selected("lines_due", "orders_pct", "late_class,trial");
    let answer = json!(read_metrics(&pool, c.run, &q).await?);
    assert!(answer["rows"].as_array().is_some_and(|rows| {
        rows.iter()
            .any(|r| r["values"]["lines_due"]["value"] == "50")
    }));
    q = selected("lines_due,lines_late", "quantity,quantity_pct", "trial");
    let err = read_metrics(&pool, c.run, &q)
        .await
        .err()
        .ok_or("mixed items")?;
    assert_eq!(err.metric_faults().len(), 2);
    assert_eq!(
        err.metric_faults()[0].code,
        MetricFaultCode::UnknownBaseUnit
    );
    q.filters.ids.insert(Dimension::Item, [c.items[0]].into());
    let answer = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(
        answer["rows"][0]["values"],
        json!({"lines_due":{"value":"9"},"lines_late":{"value":"44.444444"}})
    );
    assert!(answer["metrics"][0]["unit_text"].is_null());
    sqlx::raw_sql(
        "ALTER TABLE sim_line_result DISABLE TRIGGER USER;
        UPDATE sim_line_result SET standard_cost=NULL WHERE quantity=6;
        ALTER TABLE sim_line_result ENABLE TRIGGER USER",
    )
    .execute(&pool)
    .await?;
    q = selected("lines_late", "value_pct", "trial");
    let answer = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(
        answer["rows"][0]["values"]["lines_late"]["value"],
        "44.444444"
    );
    assert_eq!(answer["without_cost"][0]["lines"], 1);
    q.filters.ids.insert(Dimension::Item, [c.items[1]].into());
    let answer = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(
        answer["rows"][0]["values"]["lines_late"]["value"],
        Value::Null
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ratios_use_component_sums(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    let run = c.run;
    let q = selected(
        "job_cost_difference,job_cost_at_standard,output_standard_cost,shipped_goods",
        "estimate_pct,estimate_pct,estimate_pct,default",
        "week,trial",
    );
    let a = json!(read_metrics(&pool, run, &q).await?);
    // Trial 2 costs 111 + 21 + 8 against 110 + 20 + 10.
    assert_eq!(
        a["rows"][0]["values"],
        json!({"job_cost_difference":{"value":"0"},"job_cost_at_standard":{"value":"100"},"output_standard_cost":{"value":"100"},"shipped_goods":{"value":"4"}})
    );
    assert_eq!(
        a["rows"][2]["values"]["job_cost_at_standard"]["value"],
        Value::Null
    );
    let q = selected(
        "vendor_deliveries,vendor_on_time_pct,vendor_late,vendor_price_difference",
        "default,deliveries,deliveries_pct,cheapest_pct",
        "trial",
    );
    let a = json!(read_metrics(&pool, run, &q).await?);
    assert_eq!(
        a["rows"][0]["values"],
        json!({"vendor_deliveries":{"value":"4"},"vendor_on_time_pct":{"value":"3"},"vendor_late":{"value":"25"},"vendor_price_difference":{"value":"11.111111"}})
    );
    let q = selected(
        "open_hours,load_pct,efficiency_pct,stop_hours",
        "hours,hours,lost_hours,open_pct",
        "week,trial",
    );
    let a = json!(read_metrics(&pool, run, &q).await?);
    assert_eq!(
        a["rows"][0]["values"],
        json!({"open_hours":{"value":"35"},"load_pct":{"value":"18"},"efficiency_pct":{"value":"1"},"stop_hours":{"value":"2.857143"}})
    );
    let q = selected(
        "items_without_stock,stock_value,item_stock_quantity",
        "empty_pct,stock_pct,default",
        "week,trial",
    );
    let a = json!(read_metrics(&pool, run, &q).await?);
    assert_eq!(
        a["rows"][0]["values"],
        json!({"items_without_stock":{"value":"50"},"stock_value":{"value":"100"},"item_stock_quantity":{"value":"12"}})
    );
    let q = selected("items_without_stock", "items", "week,trial");
    let a = json!(read_metrics(&pool, run, &q).await?);
    assert_eq!(a["rows"][0]["values"]["items_without_stock"]["value"], "1");
    let q = selected(
        "wip_value,transit_value,purchased_value,open_late_lines",
        "inventory_pct,inventory_pct,stock_pct,lines_pct",
        "week,trial",
    );
    let a = json!(read_metrics(&pool, run, &q).await?);
    assert_eq!(
        a["rows"][0]["values"],
        json!({"wip_value":{"value":"3.846154"},"transit_value":{"value":"7.692308"},"purchased_value":{"value":"100"},"open_late_lines":{"value":"50"}})
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn old_weeks_and_sparse_center_time(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_center_week DISABLE TRIGGER USER;
        ALTER TABLE sim_item_daily DISABLE TRIGGER USER;
        ALTER TABLE sim_item_stock DISABLE TRIGGER USER;
        DELETE FROM sim_item_daily",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO sim_center_week(sim_run_id,policy_number,condition_number,work_center_id,week,waiting_seconds,stop_open_seconds,gap_seconds,held_seconds,late_days_behind)
        VALUES($1,1,1,$2,$3,'{0,252000,126000,0,0}','{0,0,0,0,0}','{0,12600,0,0,0}','{0,0,0,0,0}','{0,0,0,0,0}')")
        .bind(c.run).bind(c.centers[0]).bind(day(0)).execute(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO sim_item_stock VALUES($1,1,1,$2,$3,$4,200,2,'{1,2,3,4,5}','{0,0,0,0,0}')",
    )
    .bind(c.run)
    .bind(c.items[0])
    .bind(c.sites[0])
    .bind(day(0))
    .execute(&mut *tx)
    .await?;
    sqlx::raw_sql(
        "ALTER TABLE sim_center_week ENABLE TRIGGER USER;
        ALTER TABLE sim_item_daily ENABLE TRIGGER USER;
        ALTER TABLE sim_item_stock ENABLE TRIGGER USER",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let q = selected(
        "free_hours,waiting_hours",
        "open_pct,average_queue",
        "week,trial",
    );
    let a = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(
        a["rows"][0]["values"],
        json!({"free_hours":{"value":"10"},"waiting_hours":{"value":"2"}})
    );
    assert_eq!(a["rows"][2]["values"]["waiting_hours"]["value"], "0");
    let q = selected("item_stock_value", "quantity", "week,trial");
    let a = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(a["rows"][0]["values"]["item_stock_value"]["value"], "2");
    let list = list_units(&pool, Some(c.run)).await?;
    let stock = list
        .metrics
        .iter()
        .find(|m| m.key == "item_stock_value")
        .ok_or("stock")?;
    assert!(
        stock
            .units
            .as_ref()
            .is_some_and(|u| u[0].unavailable_dimensions.contains_key("day"))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stock_share_keeps_filters_and_drops_only_item_grouping(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("ALTER TABLE sim_item_daily DISABLE TRIGGER USER")
        .execute(&mut *tx)
        .await?;
    // The second item has the same unit-seconds and twice the cost at each site.
    sqlx::query(
        "INSERT INTO sim_item_daily
        SELECT sim_run_id,policy_number,condition_number,$1,site_location_id,first_day,
               seconds,standard_cost*2,unit_seconds,empty_seconds FROM sim_item_daily",
    )
    .bind(c.items[1])
    .execute(&mut *tx)
    .await?;
    sqlx::query("ALTER TABLE sim_item_daily ENABLE TRIGGER USER")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut q = selected(
        "stock_value,item_stock_value",
        "stock_pct,quantity",
        "trial,item",
    );
    let a = json!(read_metrics(&pool, c.run, &q).await?);
    let rows = a["rows"].as_array().ok_or("rows")?;
    for r in rows {
        let share = if r["by"]["item"] == c.items[0].to_string() {
            "33.333333"
        } else {
            "66.666667"
        };
        assert_eq!(r["values"]["stock_value"]["value"], share);
    }
    q.filters.ids.insert(Dimension::Item, [c.items[0]].into());
    let a = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(a["rows"][0]["values"]["stock_value"]["value"], "100");
    let q = DistributionRequest {
        metric: "lines_late".into(),
        unit: Some("quantity".into()),
        count_by: vec!["item".into()],
        by: vec!["policy".into()],
        ..Default::default()
    };
    let err = read_distribution(&pool, c.run, &q)
        .await
        .err()
        .ok_or("one shared axis")?;
    assert_eq!(
        err.metric_faults()[0].code,
        MetricFaultCode::UnknownBaseUnit
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn explicit_defaults_keep_values_and_statistics(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    for (keys, by) in [
        (
            "lines_due,lines_late,average_days_late,max_days_late",
            "policy,week",
        ),
        ("stock_value,job_cost_difference,inventory_value", "policy"),
        ("item_stock_quantity,item_stock_value", "policy,item,week"),
        (
            "setup_hours,stop_hours,efficiency_pct,load_pct",
            "policy,week",
        ),
        (
            "vendor_price_difference,vendor_on_time_pct",
            "policy,vendor",
        ),
    ] {
        let mut q = request(keys, by);
        q.filters.trial = Some([2, 3].into());
        q.statistics = Some(vec!["mean".into(), "p90".into(), "count".into()]);
        let before = read_metrics(&pool, run, &q).await?;
        q.units = vec!["default".into()];
        let after = read_metrics(&pool, run, &q).await?;
        assert_eq!(before.rows, after.rows, "{keys}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_shared_stop_uses_the_factory_total_and_both_open_times(pool: PgPool) -> TestResult {
    let c = store(&pool, true).await?;
    let hours = c.centers.map(|id| {
        let mut row = sim_core::result::work_center_hours(
            mrp_core::ExtKey(id.to_string()),
            0.into(),
            0.into(),
            2.into(),
            10.into(),
        );
        row.stop_open_hours = Some(2.into());
        row
    });
    let mut tx = pool.begin().await?;
    sqlx::query("ALTER TABLE sim_result DISABLE TRIGGER USER")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE sim_result SET work_centers=$1::text::jsonb, stop_hours=2, stop_open_hours=2",
    )
    .bind(json!(hours).to_string())
    .execute(&mut *tx)
    .await?;
    sqlx::query("ALTER TABLE sim_result ENABLE TRIGGER USER")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let q = selected("stop_open_hours", "open_pct", "trial");
    let a = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(a["rows"][0]["values"]["stop_open_hours"]["value"], "10");
    let q = selected("stop_open_hours", "open_pct", "trial,work_center");
    let a = json!(read_metrics(&pool, c.run, &q).await?);
    assert_eq!(a["rows"][0]["values"]["stop_open_hours"]["value"], "20");
    Ok(())
}
