//! All stored results of the same factory with different worker counts.

#[path = "common/factory.rs"]
mod factory;

use factory::{Factory, TestResult, settings};
use sim_core::settings::{Change, Condition, Range, STORED_DATA};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;

async fn named(pool: &PgPool, id: Uuid, swap: bool) -> TestResult<String> {
    let tables:Vec<String>=sqlx::query_scalar("SELECT DISTINCT conrelid::regclass::text FROM pg_constraint WHERE confrelid='sim_run'::regclass ORDER BY 1").fetch_all(pool).await?;
    let mut parts =
        vec!["SELECT 'warnings' AS t, warnings::text AS v FROM sim_run WHERE id=$1".to_owned()];
    for table in tables {
        parts.push(format!(
            "SELECT '{table}', (to_jsonb(r)-'sim_run_id')::text FROM {table} r WHERE sim_run_id=$1"
        ));
    }
    let sql = format!(
        r#"WITH rows AS ({}) SELECT t,v FROM rows"#,
        parts.join(" UNION ALL ")
    );
    let mut rows: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(id)
        .fetch_all(pool)
        .await?;
    let names:Vec<(Uuid,String)>=sqlx::query_as("SELECT id,'item/'||number FROM item
        UNION ALL SELECT id,'site/'||number FROM location
        UNION ALL SELECT id,'customer/'||number FROM customer
        UNION ALL SELECT id,'vendor/'||number FROM vendor
        UNION ALL SELECT id,'center/'||number FROM work_center
        UNION ALL SELECT id,'order/'||number FROM sales_order
        UNION ALL SELECT l.id,'line/'||o.number||'/'||l.line_number FROM sales_order_line l JOIN sales_order o ON o.id=l.sales_order_id").fetch_all(pool).await?;
    for (key, name) in names {
        let name = match (swap, name.as_str()) {
            (true, "item/test-pump") => "item/test-shell",
            (true, "item/test-shell") => "item/test-pump",
            (_, value) => value,
        };
        let key = key.to_string();
        for (_, text) in &mut rows {
            *text = text.replace(&key, name);
        }
    }
    rows.sort();
    let json = serde_json::to_string(&rows)?;
    let (hash,unknown):(String,Option<String>)=sqlx::query_as("SELECT md5($1),substring($1 from '[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}')").bind(json).fetch_one(pool).await?;
    assert_eq!(unknown, None);
    Ok(hash)
}

#[sqlx::test(migrations = "../../migrations")]
async fn named_stored_rows(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut run = settings(27, &["base", "sec\nond"]);
    run.trials = 2;
    run.warm_up_days = 3;
    run.max_extra_days = 1;
    run.policies[1].replan_days = 2;
    run.conditions = vec![
        Condition::new(STORED_DATA),
        Condition {
            sales_qty: Some(Change::Percent(100.into())),
            ..Condition::new("double")
        },
    ];
    run.event_variants.run_time_pct = vec![Range::normal((-10).into(), 25.into())];
    for threads in [1, 4] {
        run.threads = Some(threads);
        let started = wamn_sim::start_run(&pool, run.clone().into()).await?;
        let id = started.run_id();
        started.complete(|_| {}).await?;
        let populated:bool=sqlx::query_scalar("SELECT jsonb_array_length(warnings)>0 AND EXISTS(SELECT FROM sim_late_line WHERE sim_run_id=$1) FROM sim_run WHERE id=$1").bind(id).fetch_one(&pool).await?;
        assert!(populated);
        let actual = named(&pool, id, false).await?;
        assert_eq!(actual, "f7dbef60832d003ebd9062c28874c923");
        assert_ne!(named(&pool, id, true).await?, actual);
    }
    Ok(())
}
