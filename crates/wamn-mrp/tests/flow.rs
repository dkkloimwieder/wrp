mod common;

use sqlx::PgPool;
use wamn_mrp::test_util::flow;
use wamn_mrp::{ExtractOptions, extract};

#[sqlx::test(migrations = "../../migrations")]
async fn plan_firm_convert_and_replan_three_families(pool: PgPool) -> Result<(), wamn_mrp::Error> {
    let report = flow::run(&pool, 3).await?;

    for letter in 'a'..='f' {
        assert!(
            report
                .checks
                .get(&letter)
                .is_some_and(|check| check.cases.is_empty()),
            "check {letter} failed or missing\n{}",
            report.details
        );
    }
    let data = extract(&pool, &ExtractOptions::new(common::snapshot_at())).await?;
    let estimated = data
        .snapshot
        .sources
        .iter()
        .filter(|s| s.lead_time_fixed_days.is_some() && s.lead_time_per_unit_days.is_some())
        .count();
    assert_eq!(estimated, 6, "each family needs two estimated make sources");
    Ok(())
}
