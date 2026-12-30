//! Compare release offsets with independent results of the existing recorder.
#[path = "common/factory.rs"]
mod factory;
use factory::{Factory, TestResult, settings};
use sqlx::PgPool;
use wamn_sim::metric::{Dimension, MetricRequest, read_metrics};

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

    let mut previous = None;
    for extra_days in [25, 25, 0] {
        run.max_extra_days = extra_days;
        let started = wamn_sim::start_run(&pool, run.clone().into()).await?;
        let id = started.run_id();
        started.complete(|_| {}).await?;
        let warm:i64=sqlx::query_scalar("SELECT count(*) FROM sim_sales_release_owner
            JOIN sim_sales_release USING(sim_run_id,policy_number,condition_number,sales_order_line_id)
            WHERE sim_run_id=$1 AND need_date<$2 AND shipment_days[1] IS NOT NULL")
            .bind(id).bind(run.counted_from()).fetch_one(&pool).await?;
        assert_eq!(
            warm, 2,
            "a warm-up sale ships after the first counted midnight in both policies"
        );
        let rows: String = sqlx::query_scalar(
            "SELECT jsonb_agg(to_jsonb(r)-'sim_run_id'
            ORDER BY policy_number,sales_order_line_id,release_number)::text
            FROM sim_sales_release r WHERE sim_run_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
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
                bool_or(coalesce(days_late[t]>0,false)) late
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
            days && sites && lines && extra == (extra_days > 0),
            "days {days}, sites {sites}, lines {lines}, extra days {extra}"
        );
        // Force the release reader with the customer filter. The original
        // queries use the independent daily and site arrays.
        for metric in ["open_late_lines", "shipped_goods"] {
            let mut q = MetricRequest {
                metrics: vec![metric.into()],
                units: vec!["default".into()],
                by: vec!["policy".into(), "trial".into(), "day".into()],
                limit: 1000,
                ..Default::default()
            };
            let sites: Vec<Option<uuid::Uuid>> = if metric == "shipped_goods" {
                sqlx::query_scalar(
                    "SELECT DISTINCT site_location_id FROM sim_site_daily WHERE sim_run_id=$1",
                )
                .bind(id)
                .fetch_all(&pool)
                .await?
            } else {
                vec![None]
            };
            for site in sites {
                q.filters.ids.clear();
                if let Some(site) = site {
                    q.filters.ids.insert(Dimension::Site, [site].into());
                }
                let daily = read_metrics(&pool, id, &q).await?;
                q.filters
                    .ids
                    .insert(Dimension::Customer, [f.west.customer].into());
                let released = read_metrics(&pool, id, &q).await?;
                assert_eq!(daily.rows.len(), 40);
                assert_eq!(daily.rows, released.rows, "{metric} at {site:?}");
            }
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cancellation_cleans_both_tables_before_the_case(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let started = wamn_sim::start_run(&pool, settings(1, &["base"]).into()).await?;
    let id = started.run_id();
    sqlx::query("INSERT INTO sim_case VALUES($1,1,1,'completed',NULL,'[]')")
        .bind(id)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO sim_sales_release_owner VALUES($1,1,1,uuidv7(),uuidv7(),uuidv7(),uuidv7(),uuidv7(),1)").bind(id).execute(&pool).await?;
    sqlx::query("INSERT INTO sim_sales_release SELECT sim_run_id,1,1,sales_order_line_id,1,current_date,1,'{0}','{0}' FROM sim_sales_release_owner").execute(&pool).await?;
    sqlx::query("UPDATE sim_run SET status='canceled',cancel_requested_at=now(),completed_at=now() WHERE id=$1").bind(id).execute(&pool).await?;
    assert!(sqlx::query_scalar::<_,bool>("SELECT NOT EXISTS(TABLE sim_sales_release) AND NOT EXISTS(TABLE sim_sales_release_owner)").fetch_one(&pool).await?);
    Ok(())
}
