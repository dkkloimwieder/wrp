//! Snapshot facts, recording limits and the lifetime of case results.
#[path = "common/factory.rs"]
mod factory;
use factory::{Factory, TestResult, settings};
use sqlx::PgPool;
use wamn_sim::start_run;

#[sqlx::test(migrations = "../../migrations")]
async fn demand_uses_every_pool_and_the_transfer_origin(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let mut west = f.west.clone();
    west.demand_pool = west.project_pool("project").await?;
    let order = west.sales_order("motor").await?;
    west.sales_line(order, 1, f.motor, 5, 0, 2).await?;
    let mut r = settings(6, &["one", "two"]);
    r.threads = Some(4);
    r.trials = 2;
    assert!(
        r.policies.len() * usize::try_from(r.trials)? >= 4,
        "four workers need four policy and trial pairs"
    );
    let mut previous = None;
    for _ in 0..2 {
        let started = start_run(&pool, r.clone().into()).await?;
        let id = started.run_id();
        started.complete(|_| {}).await?;
        let rows:Vec<(String,String)>=sqlx::query_as("SELECT item_type,trim_scale(demand_qty)::text FROM sim_item_fact JOIN sim_item_demand USING(sim_run_id,item_id,site_location_id) WHERE sim_run_id=$1 AND item_id=$2").bind(id).bind(f.motor).fetch_all(&pool).await?;
        assert_eq!(rows, vec![("assembly".into(), "5".into()); 2]);
        let facts: String = sqlx::query_scalar(
            "SELECT jsonb_agg(v ORDER BY v)::text FROM (
            SELECT to_jsonb(t)-'sim_run_id' v FROM sim_item_fact t WHERE sim_run_id=$1 UNION ALL
            SELECT to_jsonb(t)-'sim_run_id' FROM sim_item_demand t WHERE sim_run_id=$1 UNION ALL
            SELECT to_jsonb(t)-'sim_run_id' FROM sim_center_fact t WHERE sim_run_id=$1 UNION ALL
            SELECT to_jsonb(t)-'sim_run_id' FROM sim_case_recording t WHERE sim_run_id=$1 UNION ALL
            SELECT to_jsonb(t)-'sim_run_id' FROM sim_shared_stop t WHERE sim_run_id=$1) r",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(previous.get_or_insert_with(|| facts.clone()), &facts);
        assert!(
            sqlx::query("UPDATE sim_item_fact SET item_type=NULL WHERE sim_run_id=$1")
                .bind(id)
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(sqlx::query("INSERT INTO sim_center_fact(sim_run_id,work_center_id,hourly_rate) VALUES ($1,uuidv7(),4)").bind(id).execute(&pool).await.is_err());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn omitted_demand_keeps_rates_and_warns_once(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let started = start_run(&pool, settings(8, &["one", "two"]).into()).await?;
    let id = started.run_id();
    wamn_sim::test_util::with_demand_limit(0, started.complete(|_| {})).await?;
    let (keys, warnings): (Vec<String>, serde_json::Value) =
        sqlx::query_as("SELECT recorded_metric_facts,warnings FROM sim_run WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(keys, ["item_facts", "center_rates"]);
    assert_eq!(warnings.to_string().matches("Days of supply").count(), 1);
    assert!(warnings.to_string().contains("2 cases"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cancel_removes_shared_and_case_recordings(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let started = start_run(&pool, settings(1, &["base"]).into()).await?;
    let id = started.run_id();
    sqlx::query("INSERT INTO sim_case VALUES($1,1,1,'completed',NULL,'[]')")
        .bind(id)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO sim_case_recording VALUES($1,1,1,'{}')")
        .bind(id)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO sim_center_fact(sim_run_id,work_center_id,hourly_rate) VALUES($1,uuidv7(),10)",
    )
    .bind(id)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE sim_run SET status='canceled',cancel_requested_at=now(),completed_at=now() WHERE id=$1").bind(id).execute(&pool).await?;
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT NOT EXISTS(TABLE sim_case_recording) AND NOT EXISTS(TABLE sim_center_fact)"
        )
        .fetch_one(&pool)
        .await?
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn extra_shifts_use_the_original_rate_after_edits(pool: PgPool) -> TestResult {
    use wamn_sim::metric::{MetricRequest, read_metrics};
    let f = Factory::new(&pool, "UTC").await?;
    let mut r = settings(7, &["base", "longer"]);
    r.policies[1].extra_hours = vec![sim_core::settings::ExtraHours {
        site: "test-site".into(),
        work_center: "test-press".into(),
        hours: 2.into(),
    }];
    let started = start_run(&pool, r.into()).await?;
    let id = started.run_id();
    started.complete(|_| {}).await?;
    sqlx::query("UPDATE work_center SET labor_rate=1,overhead_rate=1")
        .execute(&pool)
        .await?;
    let expected:Vec<i64>=sqlx::query_scalar("SELECT (sum(s)*80/3600)::bigint FROM sim_center_daily CROSS JOIN LATERAL unnest(open_seconds) s GROUP BY policy_number ORDER BY policy_number").fetch_all(&pool).await?;
    assert!(expected[1] > expected[0]);
    let request = MetricRequest {
        metrics: vec!["open_hours".into()],
        units: vec!["cost".into()],
        by: vec!["policy".into()],
        limit: 10,
        ..Default::default()
    };
    let answer = serde_json::to_value(read_metrics(&pool, id, &request).await?)?;
    for (i, cost) in expected.iter().enumerate() {
        assert_eq!(
            answer["rows"][i]["values"]["open_hours"]["mean"],
            cost.to_string()
        );
    }
    let unused:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM sim_item_fact WHERE item_id=$1) AND NOT EXISTS(SELECT FROM sim_item_demand WHERE item_id=$1)").bind(f.slow).fetch_one(&pool).await?;
    assert!(unused);
    Ok(())
}

#[test]
fn each_case_has_separate_value_and_memory_limits() {
    use sim_core::recording::Budget;
    // Four workers, two queued cases and one case in the writer.
    let mut first = Budget::new(70, 700, 7);
    let mut second = first;
    assert_eq!(first.reserve(10, 101), None);
    assert_eq!(first.reserve(11, 1), None);
    assert_eq!(first.reserve(10, 100), Some(()));
    assert_eq!(first.reserve(1, 1), None);
    assert_eq!(second.reserve(10, 100), Some(()));
}
