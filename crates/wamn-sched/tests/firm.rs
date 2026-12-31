mod common;
use anyhow::{Context, Result};
use common::{Fixture, SchedFixture, at};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{RunOptions, RunType, run, test_util};

async fn plan(pool: &PgPool) -> Result<Uuid> {
    Ok(wamn_mrp::run(
        pool,
        &wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions::new(at(0)),
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?
    .run_id)
}

async fn setup(pool: &PgPool) -> Result<RunOptions> {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let item = f.item("planned").await?;
    f.make(item, f.bom("route", item).await?, 1).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, item, 2, 0, 2).await?;
    f.sales_line(sale, 2, item, 3, 0, 3).await?;
    let calendar = s.calendar("open").await?;
    s.resource("R", calendar, "work_center", Some(f.site.work_center))
        .await?;
    sqlx::raw_sql("UPDATE bom_operation SET run_rate=1;
        INSERT INTO work_center_shift_calendar SELECT w.id,c.id FROM work_center w CROSS JOIN shift_calendar c;
        INSERT INTO shift_calendar_window SELECT uuidv7(),id,d,'06:00','22:00',NULL
        FROM shift_calendar CROSS JOIN generate_series(0,6) d;").execute(pool).await?;
    let mut extract = s.options();
    extract.mrp_run_id = Some(plan(pool).await?);
    Ok(RunOptions {
        extract,
        run_type: RunType::Authoritative,
    })
}

async fn state(pool: &PgPool) -> Result<(i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT last_firming_seq,(SELECT count(*) FROM mrp_firm_planned_order),
        (SELECT count(*) FROM sched_order) FROM mrp_planning_control",
    )
    .fetch_one(pool)
    .await?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn window_and_republication(pool: PgPool) -> Result<()> {
    let mut options = setup(&pool).await?;
    sqlx::query("UPDATE system_setting SET firm_window_days=2")
        .execute(&pool)
        .await?;
    options.run_type = RunType::Simulation;
    assert_eq!(run(&pool, &options).await?.firmed_orders, 0);
    assert_eq!(state(&pool).await?.1, 0);
    options.run_type = RunType::Authoritative;
    assert_eq!(run(&pool, &options).await?.firmed_orders, 1);
    assert_eq!(run(&pool, &options).await?.firmed_orders, 0);
    assert_eq!(state(&pool).await?.0, 1);
    sqlx::query("UPDATE system_setting SET firm_window_days=NULL")
        .execute(&pool)
        .await?;
    assert_eq!(run(&pool, &options).await?.firmed_orders, 1);
    assert_eq!(state(&pool).await?.1, 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stale_plan_rolls_back(pool: PgPool) -> Result<()> {
    let options = setup(&pool).await?;
    let mut handle = test_util::admit(&pool, &options).await?;
    let data = wamn_sched::extract(&pool, &options.extract).await?;
    let result = sched_core::schedule(&data.snapshot)?;
    plan(&pool).await?;
    let error = test_util::complete(&pool, &mut handle, &data, &result)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("Run the scheduler again"),
        "{error}"
    );
    assert_eq!(state(&pool).await?, (0, 0, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failure_after_firming_rolls_back(pool: PgPool) -> Result<()> {
    let options = setup(&pool).await?;
    sqlx::query("ALTER TABLE sched_run ADD CHECK (firmed_orders IS NULL)")
        .execute(&pool)
        .await?;
    assert!(run(&pool, &options).await.is_err());
    assert_eq!(state(&pool).await?, (0, 0, 0));
    Ok(())
}

async fn check(pool: &PgPool, id: Uuid, day: i32, dates: mrp_core::MrpDates) -> Result<()> {
    let mut options = wamn_mrp::ExtractOptions::new(at(0));
    options.plan_capacity = Some(true);
    let data = wamn_mrp::extract(pool, &options).await?.snapshot;
    let job = data
        .supplies
        .iter()
        .find(|s| s.id.0 == id.to_string())
        .context("missing job")?;
    assert_eq!(job.mrp_dates, Some(dates));
    assert_eq!(job.start_date, Some(at(day).date_naive()));
    assert_eq!(job.revised_eta_date, Some(at(day).date_naive()));
    let input = data.capacity.context("missing capacity")?;
    assert!(
        input
            .stored_operations
            .iter()
            .any(|op| op.days.get(&at(day).date_naive()) == Some(&7200)),
        "{input:?}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn schedule_follows_conversion(pool: PgPool) -> Result<()> {
    let mut options = setup(&pool).await?;
    assert_eq!(run(&pool, &options).await?.firmed_orders, 2);
    assert_eq!(state(&pool).await?.0, 1);
    let (id, start, due) = sqlx::query_as(
        "SELECT f.id,p.mrp_start_date,p.mrp_due_date FROM mrp_firm_planned_order f
        JOIN mrp_planned_order p ON p.id=f.origin_planned_order_id AND p.mrp_run_id=f.origin_run_id
        WHERE f.quantity=2",
    )
    .fetch_one(&pool)
    .await?;
    let dates = mrp_core::MrpDates { start, due };
    check(&pool, id, 1, dates).await?;
    let work = wamn_mrp::convert_firm_planned_order(&pool, id)
        .await?
        .order_id;
    check(&pool, work, 1, dates).await?;
    options.extract.snapshot_at = at(3);
    options.extract.horizon_end_at = at(6);
    run(&pool, &options).await?;
    check(&pool, work, 3, dates).await?;
    options.extract.horizon_end_at = at(3) + chrono::TimeDelta::minutes(1);
    run(&pool, &options).await?;
    let data = wamn_mrp::extract(&pool, &wamn_mrp::ExtractOptions::new(at(0)))
        .await?
        .snapshot;
    let job = data
        .supplies
        .iter()
        .find(|s| s.id.0 == work.to_string())
        .context("missing job")?;
    assert_eq!(job.revised_eta_date, None);
    assert_eq!(job.start_date, Some(at(1).date_naive()));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn zero_window_and_open_hours(pool: PgPool) -> Result<()> {
    let mut options = setup(&pool).await?;
    options.extract.snapshot_at = at(1);
    sqlx::query("UPDATE system_setting SET firm_window_days=0")
        .execute(&pool)
        .await?;
    let result = run(&pool, &options).await?;
    assert_eq!(result.firmed_orders, 1);
    let counts: (i32, i32) =
        sqlx::query_as("SELECT firm_window_days,firmed_orders FROM sched_run WHERE id=$1")
            .bind(result.run_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(counts, (0, 1));
    let mut extract = wamn_mrp::ExtractOptions::new(at(1) + chrono::TimeDelta::hours(7));
    extract.plan_capacity = Some(true);
    let input = wamn_mrp::extract(&pool, &extract)
        .await?
        .snapshot
        .capacity
        .context("missing capacity")?;
    assert_eq!(input.stored_operations.len(), 1);
    assert_eq!(
        input.stored_operations[0].days,
        [(at(1).date_naive(), 7200)].into()
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn temporary_orders_have_no_live_schedule(pool: PgPool) -> Result<()> {
    let options = setup(&pool).await?;
    run(&pool, &options).await?;
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(
        "CREATE TEMP TABLE work_order ON COMMIT DROP AS SELECT * FROM work_order;
                   DISCARD PLANS;",
    )
    .execute(&mut *tx)
    .await?;
    let mut extract = wamn_mrp::ExtractOptions::new(at(0));
    extract.plan_capacity = Some(true);
    let data = wamn_mrp::extract::extract_on(&mut tx, &extract)
        .await?
        .snapshot;
    assert!(data.supplies.iter().all(|s| s.revised_eta_date.is_none()));
    assert!(
        data.capacity
            .context("missing capacity")?
            .stored_operations
            .is_empty()
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unscheduled_jobs_stay_planned(pool: PgPool) -> Result<()> {
    let mut options = setup(&pool).await?;
    options.extract.horizon_end_at = at(1);
    let result = run(&pool, &options).await?;
    assert_eq!(result.firmed_orders, 0);
    assert_eq!(state(&pool).await?, (0, 0, 2));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stale_preview_rolls_back(pool: PgPool) -> Result<()> {
    let mut options = setup(&pool).await?;
    options.extract.horizon_end_at = at(1);
    let mut handle = test_util::admit(&pool, &options).await?;
    let data = wamn_sched::extract(&pool, &options.extract).await?;
    let result = sched_core::schedule(&data.snapshot)?;
    plan(&pool).await?;
    let error = test_util::complete(&pool, &mut handle, &data, &result)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Run the scheduler again"));
    assert_eq!(state(&pool).await?, (0, 0, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn slow_resource_books_the_whole_slot(pool: PgPool) -> Result<()> {
    let options = setup(&pool).await?;
    sqlx::query("UPDATE sched_resource SET efficiency_factor=0.5")
        .execute(&pool)
        .await?;
    run(&pool, &options).await?;
    let mut extract = wamn_mrp::ExtractOptions::new(at(0));
    extract.plan_capacity = Some(true);
    let data = wamn_mrp::extract(&pool, &extract).await?.snapshot;
    let seconds: i64 = data
        .capacity
        .unwrap()
        .stored_operations
        .iter()
        .flat_map(|o| o.days.values())
        .sum();
    assert_eq!(seconds, 10 * 3600);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_changed_center_loses_the_published_slot(pool: PgPool) -> Result<()> {
    let options = setup(&pool).await?;
    run(&pool, &options).await?;
    let id = sqlx::query_scalar("SELECT id FROM mrp_firm_planned_order WHERE quantity=2")
        .fetch_one(&pool)
        .await?;
    let job = wamn_mrp::convert_firm_planned_order(&pool, id)
        .await?
        .order_id;
    sqlx::query("INSERT INTO work_center (site_location_id,number,name,type_id,status_id) SELECT site_location_id,'new',name,type_id,status_id FROM work_center LIMIT 1").execute(&pool).await?;
    sqlx::query("UPDATE work_order_operation SET work_center_id=(SELECT id FROM work_center WHERE number='new') WHERE work_order_id=$1").bind(job).execute(&pool).await?;
    let data = wamn_mrp::extract(&pool, &wamn_mrp::ExtractOptions::new(at(0)))
        .await?
        .snapshot;
    assert_eq!(
        data.supplies
            .iter()
            .find(|s| s.id.0 == job.to_string())
            .unwrap()
            .revised_eta_date,
        None
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn migration_keeps_the_first_need(pool: PgPool) -> Result<()> {
    let options = setup(&pool).await?;
    run(&pool, &options).await?;
    sqlx::raw_sql("UPDATE mrp_firm_planned_order SET mrp_due_date=NULL,mrp_start_date=NULL,first_need_date=available_date-1").execute(&pool).await?;
    for statement in include_str!("../../../migrations/0035_scheduled_means_firm.sql")
        .split(';')
        .filter(|s| s.trim_start().starts_with("UPDATE mrp_firm_planned_order"))
    {
        sqlx::query(statement).execute(&pool).await?;
    }
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM mrp_firm_planned_order WHERE mrp_due_date=first_need_date AND mrp_start_date=release_date").fetch_one(&pool).await?;
    assert_eq!(count, 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firming_does_not_scan_every_operation_for_each_order(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("made").await?;
    let bom = f.bom("route", item).await?;
    f.make(item, bom, 1).await?;
    let mut tx = pool.begin().await?;
    let orders = 500;
    let expected = sqlx::query_scalar::<_, Uuid>(
        "WITH plan AS (
            INSERT INTO mrp_run
                (id,admission_seq,base_firming_seq,status,engine_version,snapshot_at,calc_horizon_date)
            VALUES (uuidv7(),1,0,'running','test',now(),current_date+10) RETURNING id
         ), planned AS (
            INSERT INTO mrp_planned_order
                (id,mrp_run_id,item_id,site_location_id,demand_pool_id,item_source_id,
                 order_type,bom_id,bom_revision_id,quantity,start_qty,required_release_date,
                 release_date,receipt_date,available_date,trigger_type,split_index)
            SELECT uuidv7(),plan.id,s.item_id,s.site_location_id,default_demand_pool_id(),s.id,
                   'work',s.bom_id,s.bom_revision_id,1,1,current_date,current_date,
                   current_date,current_date,'mrp_shortage',n
            FROM plan CROSS JOIN item_source s CROSS JOIN generate_series(1,$1) n
            RETURNING id,split_index
         ) SELECT id FROM planned WHERE split_index%2=0 ORDER BY id",
    )
    .bind(orders)
    .fetch_all(&mut *tx)
    .await?;
    let old = Uuid::now_v7();
    let new = Uuid::now_v7();
    for run in [old, new] {
        sqlx::query(
            "INSERT INTO sched_run
             (id,mrp_run_id,status,engine_version,planning_timezone,capacity_mode,direction,
              material_mode,priority_policy,snapshot_at,horizon_end_at,firm_window_days)
             SELECT $1,id,'running','test','UTC','finite','forward','on','due_date',
                    snapshot_at,snapshot_at+interval '10 days',7 FROM mrp_run",
        )
        .bind(run)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "WITH jobs AS (
                INSERT INTO sched_order
                    (id,sched_run_id,planned_order_id,durable_key,item_id,site_location_id,qty,priority,due_at)
                SELECT uuidv7(),$1,id,split_index::text,item_id,site_location_id,quantity,split_index,now()
                FROM mrp_planned_order RETURNING id,priority
             )
             INSERT INTO sched_operation_schedule
                (id,sched_run_id,sched_order_id,bom_operation_id,line_number,scheduled_start_at,status)
             SELECT uuidv7(),$1,id,$2,10,now()+interval '1 day' * (priority%2*7),'scheduled'
             FROM jobs",
        )
        .bind(run)
        .bind(bom.operation)
        .execute(&mut *tx)
        .await?;
        if run == old {
            sqlx::query("ANALYZE sched_order, sched_operation_schedule, mrp_planned_order")
                .execute(&mut *tx)
                .await?;
        }
    }
    let ids = sqlx::query_scalar::<_, Uuid>(include_str!("../src/firm_orders.sql"))
        .bind(new)
        .fetch_all(&mut *tx)
        .await?;
    assert_eq!(expected.len(), 250);
    assert_eq!(ids, expected);
    let plan = sqlx::query_scalar::<_, String>(concat!(
        "EXPLAIN (ANALYZE, TIMING OFF) ",
        include_str!("../src/firm_orders.sql")
    ))
    .bind(new)
    .fetch_all(&mut *tx)
    .await?;
    // EXPLAIN reports rows per loop. Include discarded rows as well as output.
    let mut work = 0.0;
    let mut loops = 1.0;
    for line in &plan {
        if let Some((_, actual)) = line.split_once("actual rows=") {
            let (rows, count) = actual.split_once(" loops=").context("missing loops")?;
            loops = count.trim_end_matches(')').parse::<f64>()?;
            work += rows.parse::<f64>()? * loops;
        } else if line.trim().starts_with("Rows Removed by ") {
            let (_, rows) = line.split_once(": ").context("missing removed rows")?;
            work += rows.parse::<f64>()? * loops;
        }
    }
    assert!(
        (f64::from(orders)..f64::from(orders) * 40.0).contains(&work),
        "{work}: {plan:#?}"
    );
    Ok(())
}
