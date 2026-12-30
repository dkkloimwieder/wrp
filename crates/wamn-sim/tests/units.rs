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
