//! Publication, cleanup and scale of cases on PostgreSQL.

#[path = "common/factory.rs"]
mod factory;
#[expect(dead_code, reason = "only the database setup of a plant is needed")]
#[path = "common/plant.rs"]
mod plant;
#[expect(dead_code, reason = "the plant also supports replay")]
#[path = "common/record.rs"]
mod record;

use factory::{Factory, TestResult, settings};
use sim_core::fixture::plant::PlantSpec;
use sim_core::settings::{Change, Condition, Policy};
use sqlx::{AssertSqlSafe, PgPool};
use uuid::Uuid;
use wamn_sim::{RunStatus, cancel_run, read_record, read_run, start_run};

async fn empty(pool: &PgPool, id: Uuid) -> TestResult {
    let tables:Vec<String>=sqlx::query_scalar("SELECT DISTINCT conrelid::regclass::text FROM pg_constraint WHERE confrelid='sim_run'::regclass").fetch_all(pool).await?;
    for table in tables {
        let sql = format!("SELECT count(*) FROM {table} WHERE sim_run_id=$1");
        let rows: i64 = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(id)
            .fetch_one(pool)
            .await?;
        assert_eq!(rows, 0, "{table}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_hundred_bike_policies(pool: PgPool) -> TestResult {
    let mut bike = PlantSpec::new("bike", 12);
    bike.shift = (8, 16);
    bike.station("press", "main");
    bike.station("bench", "main");
    bike.buy("frame", "main", 3);
    bike.buy("spoke", "main", 2);
    bike.make("wheel", "main", 1, &[("press", 1)], &[("spoke", 3, 0)]);
    bike.make(
        "bike",
        "main",
        1,
        &[("bench", 2)],
        &[("wheel", 2, 0), ("frame", 1, 0)],
    );
    bike.sale("bike", 4, 10);
    plant::Shop::new(&pool, &bike).await?;
    let mut run = bike.settings();
    run.threads = Some(4);
    run.policies = (1..=200)
        .map(|n| Policy {
            name: format!("bike {n}"),
            plan_capacity: Some(false),
            ..run.policies[0].clone()
        })
        .collect();
    let started = start_run(&pool, run.into()).await?;
    let id = started.run_id();
    started.complete(|_| {}).await?;
    let stored = read_run(&pool, id).await?;
    assert_eq!(stored.record.status, RunStatus::Completed);
    assert_eq!(
        (stored.record.trials_done, stored.record.replans_done),
        (200, 2400)
    );
    let cases = stored.results.ok_or("missing results")?;
    assert_eq!(cases.len(), 200);
    for n in [1, 200] {
        let case = &cases[n - 1];
        assert_eq!(case.policy, format!("bike {n}"));
        let [row] = case.trials() else {
            return Err("one trial per policy".into());
        };
        assert_eq!(
            (row.lines_due, row.lines_on_time, row.lines_late),
            (1, 1, 0)
        );
        assert_eq!(row.run_hours, 16.into());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn second_condition_of_base_fails_after_first_commit(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let sale = f.west.sales_order("large").await?;
    f.west.sales_line(sale, 1, f.pump, 1_000_000, 0, 20).await?;
    let mut run = settings(2, &["base"]);
    run.threads = Some(1);
    run.conditions = vec![
        Condition {
            sales_known_days: Some(Change::Set(0)),
            ..Condition::new("hidden")
        },
        Condition::new("visible"),
    ];
    // This log survives only if the first case committed.
    sqlx::raw_sql(
        "CREATE TABLE seen(n integer);
        CREATE FUNCTION log_case() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN INSERT INTO seen VALUES(NEW.condition_number); RETURN NEW; END $$;
        CREATE TRIGGER log_case AFTER INSERT ON sim_case FOR EACH ROW EXECUTE FUNCTION log_case()",
    )
    .execute(&pool)
    .await?;
    let started = start_run(&pool, run.into()).await?;
    let id = started.run_id();
    let error = started
        .complete(|_| {})
        .await
        .err()
        .ok_or("expected the lot limit")?;
    assert!(error.to_string().contains("visible"), "{error}");
    assert_eq!(read_record(&pool, id).await?.status, RunStatus::Failed);
    assert_eq!(
        sqlx::query_scalar::<_, i32>("SELECT n FROM seen")
            .fetch_all(&pool)
            .await?,
        [1]
    );
    empty(&pool, id).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_later_failure_keeps_both_neighbors(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?.demand().await?;
    let mut run = settings(4, &["first", "invalid", "last"]);
    run.policies[1].item_settings = serde_json::from_str(
        r#"{"items":[{"item":"missing","site":"missing","safety_stock_qty":{"set":"1"}}]}"#,
    )?;
    let started = start_run(&pool, run.into()).await?;
    let id = started.run_id();
    started.complete(|_| {}).await?;
    let stored = read_run(&pool, id).await?;
    assert_eq!(stored.record.failed_cases, 1);
    let cases = stored.results.ok_or("results")?;
    assert!(cases[1].outcome.is_err());
    assert_eq!(cases[0].trials().len(), 1);
    assert_eq!(cases[0].trials(), cases[2].trials());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn next_start_and_cancel_clean_abandoned_runs(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    for cancel in [false, true] {
        let run = settings(2, &["base"]);
        let started = start_run(&pool, run.clone().into()).await?;
        let id = started.run_id();
        sqlx::query("INSERT INTO sim_case VALUES($1,1,1,'failed','message','[]')")
            .bind(id)
            .execute(&pool)
            .await?;
        assert_eq!(read_record(&pool, id).await?.failed_cases, 0);
        assert!(
            sqlx::query("DELETE FROM sim_case")
                .execute(&pool)
                .await
                .is_err()
        );
        drop(started);
        if cancel {
            assert_eq!(cancel_run(&pool, id).await?, RunStatus::Canceled);
        } else {
            let next = loop {
                match start_run(&pool, run.clone().into()).await {
                    Err(e) if e.is_run_in_progress() => continue,
                    result => break result?,
                }
            };
            assert_eq!(read_record(&pool, id).await?.status, RunStatus::Failed);
            next.complete(|_| {}).await?;
        }
        empty(&pool, id).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_write_releases_waiting_workers(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN PERFORM pg_advisory_xact_lock(9073); RAISE EXCEPTION 'write failed'; END $$;
    CREATE TRIGGER refuse BEFORE INSERT ON sim_case FOR EACH ROW EXECUTE FUNCTION refuse()",
    )
    .execute(&pool)
    .await?;
    let mut run = settings(1, &["base"]);
    run.policies = (1..=16)
        .map(|n| Policy::new(format!("policy {n}")))
        .collect();
    run.threads = Some(4);
    let started = start_run(&pool, run.into()).await?;
    let id = started.run_id();
    let mut gate = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(9073)")
        .execute(&mut *gate)
        .await?;
    let work = tokio::spawn(started.complete(|_| {}));
    // One case in the writer, two queued and all four workers waiting to send.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let count: i32 = sqlx::query_scalar("SELECT trials_done FROM sim_run WHERE id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await?;
            if count >= 7 {
                assert_eq!(count, 7);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Ok::<_, sqlx::Error>(())
    })
    .await??;
    gate.rollback().await?;
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(10), work)
            .await??
            .is_err()
    );
    assert_eq!(read_record(&pool, id).await?.status, RunStatus::Failed);
    empty(&pool, id).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn admission_reports_the_work_once_even_above_database_range(pool: PgPool) -> TestResult {
    let new = wamn_sim::NewRun {
        settings: serde_json::json!({}),
        trials_total: 1_000_000,
        replans_total: 4_016_000_000,
    };
    let error = wamn_sim::admit(&pool, &new)
        .await
        .err()
        .ok_or("accepted excess work")?;
    let [fault] = error.setting_faults() else {
        return Err(format!("{error}").into());
    };
    assert_eq!(fault.field, "replans_total");
    assert_eq!(fault.message, "is 4016000000. The limit is 200800000.");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn direct_failure_waits_for_case(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let started = start_run(&pool, settings(1, &["base"]).into()).await?;
    let id = started.run_id();
    let mut writer = pool.begin().await?;
    sqlx::query("INSERT INTO sim_case VALUES($1,1,1,'failed','message','[]')")
        .bind(id)
        .execute(&mut *writer)
        .await?;
    let fail = sqlx::query(
        "UPDATE sim_run SET status='failed',completed_at=now(),error_message='failed' WHERE id=$1",
    )
    .bind(id)
    .execute(&pool);
    tokio::pin!(fail);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(500), &mut fail)
            .await
            .is_err()
    );
    writer.commit().await?;
    fail.await?;
    empty(&pool, id).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn waiting_for_storage_does_not_slow_estimates(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    sqlx::raw_sql(
        "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_sleep(0.5); RETURN NEW; END $$;
        CREATE TRIGGER slow BEFORE INSERT ON sim_case FOR EACH ROW EXECUTE FUNCTION slow()",
    )
    .execute(&pool)
    .await?;
    let mut run = settings(1, &["a", "b", "c", "d", "e", "f"]);
    run.threads = Some(1);
    let started = start_run(&pool, run.into()).await?;
    started.complete(|_| {}).await?;
    let fast: bool = sqlx::query_scalar("SELECT seconds_per_replan*replans_total < 2 FROM sim_run")
        .fetch_one(&pool)
        .await?;
    assert!(fast);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn first_case_keeps_progress_writable(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let started = start_run(&pool, settings(1, &["base"]).into()).await?;
    let id = started.run_id();
    let mut gate = pool.begin().await?;
    sqlx::query("LOCK sim_case_recording IN SHARE MODE")
        .execute(&mut *gate)
        .await?;
    let work = tokio::spawn(started.complete(|_| {}));
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while !sqlx::query_scalar::<_,bool>("SELECT EXISTS (SELECT FROM pg_locks WHERE database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND relation='sim_case_recording'::regclass AND NOT granted)").fetch_one(&mut *gate).await? {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok::<_,sqlx::Error>(())
    }).await??;
    let progress = sqlx::query("SELECT id FROM sim_run WHERE id=$1 FOR NO KEY UPDATE NOWAIT")
        .bind(id)
        .fetch_one(&mut *gate)
        .await;
    gate.rollback().await?;
    work.await??;
    progress?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn negative_recordings_fail(pool: PgPool) -> TestResult {
    Factory::new(&pool, "UTC").await?;
    let run = start_run(&pool, settings(1, &["base"]).into()).await?;
    let id = run.run_id();
    sqlx::query("INSERT INTO sim_case VALUES($1,1,1,'failed','message','[]')")
        .bind(id)
        .execute(&pool)
        .await?;
    for sql in [
        "INSERT INTO sim_center_detail VALUES ($1,1,1,$1,'{-3600}','{0}','{0}','{0}')",
        "INSERT INTO sim_purchase_day VALUES ($1,1,1,$1,current_date,'{-1}','{0}','{0}','{0}','{0}','{0}','{0}')",
        "INSERT INTO sim_item_order_day VALUES ($1,1,1,$1,$1,current_date,'make','{1}','{-1}','{0}','{0}','{0}')",
        "INSERT INTO sim_plan_change VALUES ($1,1,1,$1,$1,current_date,'{0}','{-5}')",
    ] {
        let error = sqlx::query(sql)
            .bind(id)
            .execute(&pool)
            .await
            .err()
            .ok_or(sql)?;
        assert_eq!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("23514")
        );
    }
    Ok(())
}
