//! All stored results of the same factory with different worker counts.

#[path = "common/factory.rs"]
mod factory;

use factory::{Factory, TestResult, settings};
use sim_core::settings::{Change, Condition, Range, STORED_DATA};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

async fn digest(pool: &PgPool, id: Uuid) -> TestResult<(String, String)> {
    let tables:Vec<String>=sqlx::query_scalar("SELECT DISTINCT conrelid::regclass::text FROM pg_constraint WHERE confrelid='sim_run'::regclass ORDER BY 1").fetch_all(pool).await?;
    let mut parts =
        vec!["SELECT 'warnings' AS t, warnings::text AS v FROM sim_run WHERE id=$1".to_owned()];
    for table in tables {
        parts.push(format!(
            "SELECT '{table}', (to_jsonb(r)-'sim_run_id')::text FROM {table} r WHERE sim_run_id=$1"
        ));
    }
    // Ignore fresh fixture UUIDs in each database. Nested
    // JSON, including the simulated shipment times, counts too.
    let sql=format!("WITH rows AS ({}), normalized AS (
        SELECT t, regexp_replace(v,'[0-9a-f]{{8}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{12}}','ID','g') AS v FROM rows)
        SELECT (SELECT md5(jsonb_agg(jsonb_build_array(t,v) ORDER BY t,v)::text) FROM rows), md5(jsonb_agg(jsonb_build_array(t,v) ORDER BY t COLLATE \"C\",v COLLATE \"C\")::text) FROM normalized",parts.join(" UNION ALL "));
    Ok(sqlx::query_as(AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(pool)
        .await?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn same_stored_rows(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut run = settings(27, &["base", "second"]);
    run.trials = 2;
    run.warm_up_days = 3;
    run.policies[1].replan_days = 2;
    run.conditions = vec![
        Condition::new(STORED_DATA),
        Condition {
            sales_qty: Some(Change::Percent(100.into())),
            ..Condition::new("double")
        },
    ];
    run.event_variants.run_time_pct = vec![Range::normal((-10).into(), 25.into())];
    let mut raw = None;
    for threads in [1, 4] {
        run.threads = Some(threads);
        let started = wamn_sim::start_run(&pool, run.clone().into()).await?;
        let id = started.run_id();
        started.complete(|_| {}).await?;
        let populated:bool=sqlx::query_scalar("SELECT jsonb_array_length(warnings)>0 AND EXISTS(SELECT FROM sim_late_line WHERE sim_run_id=$1) FROM sim_run WHERE id=$1").bind(id).fetch_one(&pool).await?;
        assert!(populated);
        let (all, stable) = digest(&pool, id).await?;
        // The last pump operation loses ten percent even without a random event.
        let loss: bool = sqlx::query_scalar(
            "SELECT bool_or(scrapped_value > 0) FROM sim_result WHERE sim_run_id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert!(loss);
        assert_eq!(stable, "abfb0d02cd41dedc06f030992e88f701");
        assert_eq!(raw.get_or_insert_with(|| all.clone()), &all);
    }
    Ok(())
}
