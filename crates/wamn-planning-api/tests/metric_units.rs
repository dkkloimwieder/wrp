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

#[sqlx::test(migrations = "../../migrations")]
async fn discovery_selection_and_faults(pool: PgPool) -> TestResult {
    let run = store(&pool, true).await?.run;
    let path = format!("/api/simulation/{run}/metric");
    let list = get(
        &pool,
        &format!("/api/simulation/metric?run={run}&units=true"),
        200,
    )
    .await?;
    let metrics = list["metrics"].as_array().ok_or("metrics")?;
    assert_eq!(metrics.len(), 68);
    for (key, filter) in [
        ("late_reasons", "reason=stop"),
        ("item_orders", "order_type=make"),
    ] {
        let metric = metrics.iter().find(|m| m["key"] == key).ok_or("activity")?;
        assert_eq!(metric["available"], false);
        get(
            &pool,
            &format!("{path}?metric={key}&by=policy&{filter}"),
            422,
        )
        .await?;
        get(
            &pool,
            &format!("{path}?metric={key}&by=policy&{filter}_invalid"),
            400,
        )
        .await?;
    }
    for metric in metrics {
        let first = &metric["units"][0];
        assert_eq!(metric["default_unit"], first["key"]);
        for field in [
            "filters",
            "dimensions",
            "statistics",
            "available",
            "count_by",
            "unit",
        ] {
            assert_eq!(metric[field], first[field]);
        }
    }
    let a=get(&pool,&format!("{path}?metric=lines_due,lines_late&unit=default,orders_pct&by=policy,trial&trial=2&base_policy=2"),200).await?;
    assert_eq!(a["metrics"][0]["unit_key"], "lines");
    assert_eq!(a["metrics"][1]["difference_unit"], "percent_points");
    assert_eq!(a["rows"][0]["difference"]["lines_late"]["value"], "100");
    let d=get(&pool,&format!("{path}/distribution?metric=vendor_late&unit=deliveries_pct&count_by=trial&by=policy&limits=open,24,26,open"),200).await?;
    assert_eq!(d["metric"]["unit_key"], "deliveries_pct");
    assert_eq!(d["rows"][0]["classes"][1]["units"], "5");
    for bad in ["unit=", "unit=value,", "unit=hours&unit=hours"] {
        get(
            &pool,
            &format!("{path}?metric=open_hours&by=policy&{bad}"),
            400,
        )
        .await?;
    }
    for (query, code) in [
        ("metric=lines_due&unit=nonsense", "unknown_unit"),
        ("metric=lines_due&unit=hours", "unsupported_unit"),
        ("metric=lines_due&unit=quantity", "unknown_base_unit"),
        (
            "metric=lines_due,lines_late&unit=orders,lines,value",
            "unit_count",
        ),
        ("metric=lines_due,lines_due&unit=orders", "repeated_value"),
        (
            "metric=lines_late&unit=orders_pct&stat=sum",
            "unsupported_statistic",
        ),
        ("metric=free_hours", "not_recorded"),
    ] {
        let e = get(&pool, &format!("{path}?by=policy&{query}"), 422).await?;
        assert_eq!(e["errors"][0]["code"], code, "{e}");
    }
    Ok(())
}
