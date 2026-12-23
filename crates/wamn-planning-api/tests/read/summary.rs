use super::{Fixture, PgPool, Result, Uuid, at, check_error, get, json, snapshot_at};

const PATH: &str = "/api/scheduling/summary";

async fn schedule(pool: &PgPool, mrp: Option<Uuid>, zone: &str) -> Result<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO sched_run
         (id,mrp_run_id,status,engine_version,planning_timezone,capacity_mode,direction,
          material_mode,priority_policy,snapshot_at,horizon_end_at)
         SELECT uuidv7(),$1,'running','test',$2,'finite','forward','off','due_date',
                start_at,start_at + interval '15 days'
         FROM (SELECT coalesce((SELECT snapshot_at FROM mrp_run WHERE id=$1),now()) AS start_at) t
         RETURNING id",
    )
    .bind(mrp)
    .bind(zone)
    .fetch_one(pool)
    .await?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn direct_production_lateness(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    wamn_mrp::set_planning_timezone(&pool, "Asia/Tokyo").await?;
    let item = f.item("made").await?;
    let bom = f.bom("route", item).await?;
    f.make(item, bom, 1).await?;
    let bought = f.item("bought").await?;
    f.buy(bought, 1).await?;
    let sale = f.sales_order("sale").await?;
    let releases = f.sales_line(sale, 1, item, 2, 0, 4).await?;
    f.sales_release(releases, 1, 1, 2).await?;
    f.sales_release(releases, 2, 1, 4).await?;
    f.sales_line(sale, 2, item, 2, 0, 3).await?;
    f.sales_line(sale, 3, item, 1, 0, 8).await?;
    f.sales_line(sale, 4, bought, 1, 0, 3).await?;
    let split = f.work_order("split", item, 1, 0, 2, 3).await?;
    let partial = f.work_order("partial", item, 1, 0, 7, 8).await?;
    let options = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(snapshot_at()),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let first = wamn_mrp::run(&pool, &options).await?.run_id;
    let planned = |run, day| {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM mrp_planned_order WHERE mrp_run_id=$1 AND order_type='work'
             AND receipt_date=date '2026-01-05'+$2::int",
        )
        .bind(run)
        .bind(day)
        .fetch_one(&pool)
    };
    let early = wamn_mrp::firm_planned_order(&pool, planned(first, 2).await?).await?;
    let mrp = wamn_mrp::run(&pool, &options).await?.run_id;
    let converted = wamn_mrp::convert_firm_planned_order(&pool, early.id).await?;
    let later = wamn_mrp::firm_planned_order(&pool, planned(mrp, 4).await?).await?;
    let run = schedule(&pool, Some(mrp), "Asia/Tokyo").await?;
    sqlx::query(
        "INSERT INTO sched_order
         (id,sched_run_id,item_id,site_location_id,qty,priority,durable_key,
          work_order_id,firm_planned_order_id,planned_order_id,due_at)
         SELECT uuidv7(),$1,$2,$3,1,1,v.* FROM (VALUES
          ('early',$4::uuid,NULL::uuid,NULL::uuid,timestamptz '2026-01-07 10:00Z'),
          ('later',NULL,$5,NULL,'2026-01-08 15:00Z'),
          ('split-work',$6,NULL,NULL,'2026-01-07 15:00Z'),
          ('split-plan',NULL,NULL,$7,'2026-01-07 15:00Z'),
          ('partial',$8,NULL,NULL,'2026-01-12 15:00Z')) v",
    )
    .bind(run)
    .bind(item)
    .bind(f.site.id)
    .bind(converted.order_id)
    .bind(later.id)
    .bind(split.id)
    .bind(planned(mrp, 3).await?)
    .bind(partial.id)
    .execute(&pool)
    .await?;
    // Tokyo midnight is 15:00 UTC the previous day. The first release is just over
    // a day late, the second exactly on time. The split line is one second late.
    sqlx::query(
        "INSERT INTO sched_operation_schedule
         (id,sched_run_id,sched_order_id,bom_operation_id,line_number,scheduled_end_at,status)
         SELECT uuidv7(),$1,o.id,$2,v.line,v.finish,
                CASE WHEN v.finish IS NULL THEN 'unscheduled' ELSE 'scheduled' END
         FROM sched_order o JOIN (VALUES
          ('early',10,timestamptz '2026-01-07 15:00:01Z'),
          ('later',10,'2026-01-08 15:00Z'),
          ('split-work',10,'2026-01-07 14:00Z'),
          ('split-plan',10,'2026-01-07 15:00:01Z'),
          ('partial',10,'2026-01-18 12:00Z'),
          ('partial',20,NULL)) v(key,line,finish) ON o.durable_key=v.key
         WHERE o.sched_run_id=$1",
    )
    .bind(run)
    .bind(bom.operation)
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        "UPDATE sched_run SET status='published';
         UPDATE sched_planning_control SET authoritative_run_id=(SELECT id FROM sched_run)",
    )
    .execute(&pool)
    .await?;
    wamn_mrp::set_planning_timezone(&pool, "UTC").await?;
    let expected = json!({
        "run_id":run.to_string(), "mrp_run_id":mrp.to_string(), "plan_capacity":false,
        "orders":{"total":5,"unscheduled":1,"late":2,"average_days_late":1,"max_days_late":1},
        "sales_lines":{"total":4,"made":3,"evaluated":2,"unscheduled":1,"late":2,
                       "average_days_late":1.5,"max_days_late":2}
    });
    assert_eq!(get(&pool, PATH).await?, expected);
    // Later conversion cannot change which order was scheduled in this run.
    wamn_mrp::convert_firm_planned_order(&pool, later.id).await?;
    let other = schedule(&pool, Some(mrp), "Asia/Tokyo").await?;
    let data = get(&pool, &format!("{PATH}?run={other}")).await?;
    assert_eq!(
        data["sales_lines"],
        json!({"total":4,"made":3,"evaluated":0,
        "unscheduled":3,"late":0,"average_days_late":null,"max_days_late":null})
    );
    assert_eq!(get(&pool, PATH).await?, expected);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn sales_need_starts_at_the_first_midnight(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    let zone = "Atlantic/Azores";
    wamn_mrp::set_planning_timezone(&pool, zone).await?;
    let item = f.item("made").await?;
    f.buy(item, 1).await?;
    let work = f.work_order("work", item, 1, 0, 290, 291).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 1, 0, 293)
        .await?;
    let mut extract = wamn_mrp::ExtractOptions::new(at(287));
    extract.plan_capacity = Some(true);
    let options = wamn_mrp::RunOptions {
        extract,
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let mrp = wamn_mrp::run(&pool, &options).await?.run_id;
    let run = schedule(&pool, Some(mrp), zone).await?;
    // The two local midnights on October 25 occur at 00:00 and 01:00 UTC.
    sqlx::query(
        "WITH placed AS (
             INSERT INTO sched_order
             (id,sched_run_id,work_order_id,durable_key,item_id,site_location_id,qty,priority,due_at)
             SELECT uuidv7(),$1,id,number,item_id,site_location_id,quantity,1,required_completion_at
             FROM work_order WHERE id=$2 RETURNING id
         )
         INSERT INTO sched_operation_schedule
         (id,sched_run_id,sched_order_id,work_order_operation_id,line_number,scheduled_end_at,status)
         SELECT uuidv7(),$1,id,$3,10,'2026-10-25 00:30Z','scheduled' FROM placed",
    )
    .bind(run)
    .bind(work.id)
    .bind(work.operation)
    .execute(&pool).await?;
    let data = get(&pool, &format!("{PATH}?run={run}")).await?;
    assert_eq!(data["sales_lines"]["evaluated"], 1);
    assert_eq!(data["sales_lines"]["late"], 1);
    assert_eq!(data["sales_lines"]["max_days_late"], 1);
    assert_eq!(data["plan_capacity"], true);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn no_linked_plan_or_late_orders(pool: PgPool) -> Result {
    let run = schedule(&pool, None, "UTC").await?;
    assert_eq!(
        get(&pool, &format!("{PATH}?run={run}")).await?,
        json!({
            "run_id":run.to_string(),"mrp_run_id":null,"plan_capacity":null,"sales_lines":null,
            "orders":{"total":0,"unscheduled":0,"late":0,"average_days_late":null,"max_days_late":null}
        })
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn run_selection_errors(pool: PgPool) -> Result {
    check_error(&pool, "GET", PATH, 409).await?;
    check_error(&pool, "GET", &format!("{PATH}?run={}", Uuid::nil()), 404).await?;
    for query in [
        "run=bad",
        "unknown=1",
        &format!("run={0}&run={0}", Uuid::nil()),
    ] {
        check_error(&pool, "GET", &format!("{PATH}?{query}"), 400).await?;
    }
    Ok(())
}
