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

#[sqlx::test(migrations = "../../migrations")]
async fn check_c_counts_all_three_excess_messages_on_converted_orders(
    pool: PgPool,
) -> Result<(), wamn_mrp::Error> {
    // Give three converted work orders one message each before publication freezes the run.
    sqlx::raw_sql(
        "CREATE FUNCTION add_excess_messages() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO mrp_action_message
                 (id, mrp_run_id, item_id, site_location_id, demand_pool_id, supply_id, action_type, reason)
             SELECT uuidv7(), NEW.id, f.item_id, f.site_location_id, f.demand_pool_id, s.id,
                    CASE row_number() OVER (ORDER BY s.id)
                        WHEN 1 THEN 'cancel' WHEN 2 THEN 'decrease_qty' ELSE 'excess_within_horizon'
                    END, 'test check c'
             FROM mrp_supply s JOIN mrp_firm_planned_order f ON f.converted_work_order_id = s.work_order_id
             WHERE s.mrp_run_id = NEW.id ORDER BY s.id LIMIT 3;
             RETURN NEW;
         END $$;
         CREATE TRIGGER add_excess_messages BEFORE UPDATE OF status ON mrp_run
         FOR EACH ROW WHEN (NEW.status = 'published') EXECUTE FUNCTION add_excess_messages()",
    )
    .execute(&pool)
    .await?;
    let report = flow::run(&pool, 1).await?;
    assert_eq!(report.checks[&'c'].failures(), 3, "{}", report.details);
    Ok(())
}
