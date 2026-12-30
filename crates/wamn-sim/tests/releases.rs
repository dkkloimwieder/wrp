//! Compare release offsets with independent results of the existing recorder.
#[path = "common/factory.rs"]
mod factory;
use factory::{Factory, TestResult, settings};
use sqlx::PgPool;

#[sqlx::test(migrations = "../../migrations")]
async fn releases_agree_with_days_sites_and_final_lines(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let order = f.west.sales_order("late").await?;
    f.west.sales_line(order, 1, f.pump, 30, 0, 12).await?;
    f.west.sales_line(order, 2, f.motor, 7, 0, 0).await?;
    let mut run = settings(10, &["base", "second"]);
    run.trials = 2;
    run.threads = Some(4);
    run.warm_up_days = 3;
    run.max_extra_days = 25;
    let mut previous = None;
    for _ in 0..2 {
        let started = wamn_sim::start_run(&pool, run.clone().into()).await?;
        let id = started.run_id();
        started.complete(|_| {}).await?;
        let rows:String=sqlx::query_scalar("SELECT jsonb_agg(to_jsonb(r)-'sim_run_id' ORDER BY policy_number,sales_order_line_id,release_number)::text FROM sim_sales_release r WHERE sim_run_id=$1").bind(id).fetch_one(&pool).await?;
        assert_eq!(previous.get_or_insert_with(|| rows.clone()), &rows);
        let (days,sites,lines,extra):(bool,bool,bool,bool)=sqlx::query_as("
        WITH x AS (
            SELECT r.*,coalesce(l.site_location_id,o.site_location_id) site,
                   coalesce(l.standard_cost,o.standard_cost) cost,l.days_late,l.open_days
            FROM sim_sales_release r
            LEFT JOIN sim_line_result l USING(sim_run_id,policy_number,condition_number,sales_order_line_id)
            LEFT JOIN sim_sales_release_owner o USING(sim_run_id,policy_number,condition_number,sales_order_line_id)
            WHERE r.sim_run_id=$1
        ), trials AS (SELECT generate_series(1,2) t),
        last_line AS (
            SELECT policy_number,sales_order_line_id,t,
                bool_or(overdue_until_days[t]=10) still_open,
                bool_or(open_days[t] IS NOT NULL) unshipped,
                bool_or(days_late[t]>0) late
            FROM x,trials WHERE need_date >= $2
            GROUP BY 1,2,3
        )
        SELECT (SELECT bool_and(d.open_late_lines[t]=(
            SELECT count(DISTINCT sales_order_line_id) FROM x WHERE policy_number=d.policy_number
            AND need_date BETWEEN $2 AND d.day AND overdue_until_days[t]>d.day-$2::date))
            FROM sim_daily d,trials WHERE sim_run_id=$1),
        (SELECT bool_and(d.shipped_value[t]=coalesce((
            SELECT round(sum(quantity*cost),6) FROM x WHERE policy_number=d.policy_number
            AND site=d.site_location_id AND shipment_days[t]=d.day-$2::date),0))
            FROM sim_site_daily d,trials WHERE sim_run_id=$1),
        (SELECT bool_and((NOT unshipped OR still_open) AND (NOT still_open OR unshipped OR late)) FROM last_line),
        (SELECT bool_or(still_open AND NOT unshipped AND late) FROM last_line)").bind(id).bind(run.counted_from()).fetch_one(&pool).await?;
        assert!(
            days && sites && lines && extra,
            "days {days}, sites {sites}, lines {lines}, extra days {extra}"
        );
    }
    Ok(())
}
