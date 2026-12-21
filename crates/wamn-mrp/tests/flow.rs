use sqlx::PgPool;
use wamn_mrp::test_util::flow;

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
    Ok(())
}
