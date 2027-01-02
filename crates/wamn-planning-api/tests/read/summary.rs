use super::{Fixture, PgPool, Result, Uuid, Value, at, check_error, get, json, snapshot_at};

pub(super) const PATH: &str = "/api/scheduling/summary";

pub(super) async fn schedule(pool: &PgPool, mrp: Option<Uuid>, zone: &str) -> Result<Uuid> {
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

pub(super) async fn finish_and_summarize(pool: &PgPool, run: Uuid) -> Result<Value> {
    sqlx::query("UPDATE sched_run SET status='published' WHERE id=$1")
        .bind(run)
        .execute(pool)
        .await?;
    get(pool, &format!("{PATH}?run={run}")).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn new_schedule_does_not_compare_every_order_with_every_finish(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("made").await?;
    let bom = f.bom("route", item).await?;
    f.work_order("first", item, 1, 0, 2, 3).await?;
    let old = schedule(&pool, None, "UTC").await?;
    let new = schedule(&pool, None, "UTC").await?;
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO work_order
         (number,subsidiary_id,site_location_id,item_id,uom_id,quantity, start_qty,type_id,status_id)
         SELECT n::text,subsidiary_id,site_location_id,item_id,uom_id,1, 1,type_id,status_id
         FROM work_order CROSS JOIN generate_series(1,499) n",
    )
    .execute(&mut *tx)
    .await?;
    for run in [old, new] {
        sqlx::query(
            "WITH orders AS (
                 INSERT INTO sched_order
                 (id,sched_run_id,work_order_id,durable_key,item_id,site_location_id,qty,priority,due_at)
                 SELECT uuidv7(),$1,id,number,item_id,site_location_id,1,1,now() FROM work_order
                 RETURNING id
             )
             INSERT INTO sched_operation_schedule
             (id,sched_run_id,sched_order_id,bom_operation_id,line_number,scheduled_end_at,status)
             SELECT uuidv7(),$1,id,$2,10,now(),'scheduled' FROM orders",
        )
        .bind(run)
        .bind(bom.operation)
        .execute(&mut *tx)
        .await?;
        if run == old {
            sqlx::query("ANALYZE sched_order, sched_operation_schedule")
                .execute(&mut *tx)
                .await?;
        }
    }
    // Before autoanalyze sees the new run, a quadratic join discards 249,500
    // pairs. Check the work done without depending on machine speed or join type.
    let plan = sqlx::query_scalar::<_, String>(concat!(
        "EXPLAIN (ANALYZE, TIMING OFF) ",
        include_str!("../../src/read/summary_dates.sql"),
        include_str!("../../../wamn-mrp/src/extract/day_starts.sql"),
        include_str!("../../src/read/summary.sql")
    ))
    .bind(new)
    .fetch_all(&mut *tx)
    .await?;
    for line in plan {
        if let Some(count) = line.trim().strip_prefix("Rows Removed by Join Filter: ") {
            assert!(count.parse::<u64>()? < 100_000, "{line}");
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_213_direct_production_lateness(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    wamn_mrp::set_planning_timezone(&pool, "Asia/Tokyo").await?;
    // Keep the day 2 lot separate to test lateness across split lines.
    sqlx::query("UPDATE system_setting SET open_order_tolerance_days = 0")
        .execute(&pool)
        .await?;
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
          ('split-plan',NULL,NULL,$7,'2026-01-09 15:00Z'),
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
    // Tokyo midnight falls at 15:00 UTC on the previous day.
    // The first release misses the end of its need date by one second.
    // The split line misses its own by 24 hours and one second.
    sqlx::query(
        "INSERT INTO sched_operation_schedule
         (id,sched_run_id,sched_order_id,bom_operation_id,line_number,scheduled_end_at,status)
         SELECT uuidv7(),$1,o.id,$2,v.line,v.finish,
                CASE WHEN v.finish IS NULL THEN 'unscheduled' ELSE 'scheduled' END
         FROM sched_order o JOIN (VALUES
          ('early',10,timestamptz '2026-01-07 15:00:01Z'),
          ('later',10,'2026-01-08 15:00Z'),
          ('split-work',10,'2026-01-07 14:00Z'),
          ('split-plan',10,'2026-01-09 15:00:01Z'),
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
        "run_id":run.to_string(), "mrp_run_id":mrp.to_string(), "plan_capacity":false, "max_days_early":0,"material_scope":"operation",
        "orders":{"total":5,"unscheduled":1,"late":2,"average_days_late":1,"max_days_late":1},
        "transfers":{"total":0,"unscheduled":0,"late":0,"average_days_late":null,"max_days_late":null},
        "sales_lines":{"total":4,"made":3,"transferred":0,"evaluated":2,"unscheduled":1,"late":2,
                       "average_days_late":1.5,"max_days_late":2}
    });
    assert_eq!(get(&pool, PATH).await?, expected);
    // Later conversion cannot change which order was scheduled in this run.
    wamn_mrp::convert_firm_planned_order(&pool, later.id).await?;
    let other = schedule(&pool, Some(mrp), "Asia/Tokyo").await?;
    sqlx::query("UPDATE sched_run SET material_mode='on', max_days_early=-1 WHERE id=$1")
        .bind(other)
        .execute(&pool)
        .await?;
    let data = finish_and_summarize(&pool, other).await?;
    assert_eq!(data["max_days_early"], -1);
    assert_eq!(
        data["sales_lines"],
        json!({"total":4,"made":3,"transferred":0,"evaluated":0,
        "unscheduled":3,"late":0,"average_days_late":null,"max_days_late":null})
    );
    assert_eq!(get(&pool, PATH).await?, expected);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn phantom_component_production_is_indirect(pool: PgPool) -> Result {
    use super::fixture::mrp::planning::Policy;

    let f = Fixture::new(pool.clone()).await?;
    let kit = f.item("kit").await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    let bom = f.bom("kit", kit).await?;
    f.make(kit, bom, 0).await?;
    let part = f.item("part").await?;
    f.component(bom, 10, part, 1, 100).await?;
    f.make(part, f.bom("part", part).await?, 1).await?;
    f.sales_line(f.sales_order("sale").await?, 1, kit, 1, 0, 3)
        .await?;
    let options = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(snapshot_at()),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let mrp = wamn_mrp::run(&pool, &options).await?.run_id;
    let run = schedule(&pool, Some(mrp), "UTC").await?;
    let data = finish_and_summarize(&pool, run).await?;
    assert_eq!(
        data["sales_lines"],
        json!({"total":1,"made":0,"transferred":0,"evaluated":0,
        "unscheduled":0,"late":0,"average_days_late":null,"max_days_late":null})
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn sales_need_date_with_25_hours(pool: PgPool) -> Result {
    // October 25 starts at 00:00 UTC. The next day starts at 01:00 UTC.
    azores_sales_delays(
        &pool,
        293,
        &[
            ("2026-10-25 00:30Z", None),
            ("2026-10-25 14:00-01", None),
            ("2026-10-26 00:00-01", None),
            ("2026-10-26 00:00:01-01", Some(1)),
            ("2026-10-27 14:00-01", Some(2)),
        ],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn sales_delay_starts_at_the_first_midnight_after_the_need_date(pool: PgPool) -> Result {
    // October 24 ends at the first of two midnights on October 25.
    // The finishes fall 30 minutes and 24 hours 30 minutes after that midnight.
    azores_sales_delays(
        &pool,
        292,
        &[
            ("2026-10-25 00:30Z", Some(1)),
            ("2026-10-26 00:30Z", Some(2)),
        ],
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn casey_sales_delay(pool: PgPool) -> Result {
    // March 4 ends at 13:00 UTC. The job finishes one hour later.
    sales_delays(
        &pool,
        "Antarctica/Casey",
        -5786,
        -5786,
        &[("2010-03-04 14:00Z", Some(1))],
    )
    .await
}

async fn azores_sales_delays(pool: &PgPool, need: i32, cases: &[(&str, Option<i32>)]) -> Result {
    sales_delays(pool, "Atlantic/Azores", 292, need, cases).await
}

async fn sales_delays(
    pool: &PgPool,
    zone: &str,
    base: i32,
    need: i32,
    cases: &[(&str, Option<i32>)],
) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    wamn_mrp::set_planning_timezone(pool, zone).await?;
    let item = f.item("made").await?;
    f.buy(item, 1).await?;
    let work = f.work_order("work", item, 1, 0, base - 2, base - 1).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 1, 0, need)
        .await?;
    let mut extract = wamn_mrp::ExtractOptions::new(at(base - 5));
    extract.plan_capacity = Some(true);
    let options = wamn_mrp::RunOptions {
        extract,
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let mrp = wamn_mrp::run(pool, &options).await?.run_id;
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for &(finish, days) in cases {
        let run = schedule(pool, Some(mrp), zone).await?;
        sqlx::query(
            "WITH placed AS (
                 INSERT INTO sched_order
                 (id,sched_run_id,work_order_id,durable_key,item_id,site_location_id,qty,priority,due_at)
                 SELECT uuidv7(),$1,id,number,item_id,site_location_id,quantity,1,required_completion_at
                 FROM work_order WHERE id=$2 RETURNING id
             )
             INSERT INTO sched_operation_schedule
             (id,sched_run_id,sched_order_id,work_order_operation_id,line_number,scheduled_end_at,status)
             SELECT uuidv7(),$1,id,$3,10,$4::text::timestamptz,'scheduled' FROM placed",
        )
        .bind(run)
        .bind(work.id)
        .bind(work.operation)
        .bind(finish)
        .execute(pool)
        .await?;
        let data = finish_and_summarize(pool, run).await?;
        assert_eq!(data["plan_capacity"], true);
        actual.push((finish, data["sales_lines"].clone()));
        let line = json!({
            "total":1,"made":1,"transferred":0,"evaluated":1,"unscheduled":0,
            "late":i32::from(days.is_some()),"average_days_late":days,"max_days_late":days
        });
        expected.push((finish, line));
    }
    assert_eq!(actual, expected);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn no_linked_plan_or_late_orders(pool: PgPool) -> Result {
    let run = schedule(&pool, None, "UTC").await?;
    assert_eq!(
        finish_and_summarize(&pool, run).await?,
        json!({
            "run_id":run.to_string(),"mrp_run_id":null,"plan_capacity":null,"max_days_early":0,"material_scope":"operation","sales_lines":null,
            "orders":{"total":0,"unscheduled":0,"late":0,"average_days_late":null,"max_days_late":null},
            "transfers":{"total":0,"unscheduled":0,"late":0,"average_days_late":null,"max_days_late":null}
        })
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn summary_rejects_running_and_failed_runs(pool: PgPool) -> Result {
    let failed = schedule(&pool, None, "UTC").await?;
    sqlx::query("UPDATE sched_run SET status='failed' WHERE id=$1")
        .bind(failed)
        .execute(&pool)
        .await?;
    let running = schedule(&pool, None, "UTC").await?;
    for (run, status) in [(failed, "failed"), (running, "running")] {
        let path = format!("{PATH}?run={run}");
        let response = super::common::request(&pool, "GET", &path, "application/json", b"").await?;
        assert_eq!(response.status, 409, "{status}");
        let error: Value = serde_json::from_str(&response.body)?;
        assert_eq!(error["code"], "conflict");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|m| m.contains(status)),
            "{error}"
        );
    }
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

#[sqlx::test(migrations = "../../migrations")]
async fn row_212_capacity_releases_and_direct_production_lateness(pool: PgPool) -> Result {
    let f = Fixture::new(pool.clone()).await?;
    let s = super::SchedFixture { base: &f };
    let shift = s.calendar("day").await?;
    s.resource("station", shift, "work_center", Some(f.site.work_center))
        .await?;
    let sale = f.sales_order("sale").await?;
    let mut lines = Vec::new();
    for n in 1..=3 {
        let item = f.item(&format!("item-{n}")).await?;
        f.make(item, f.bom(&format!("route-{n}"), item).await?, 1)
            .await?;
        lines.push(f.sales_line(sale, n, item, 16, 0, 8).await?);
    }
    lines.sort();
    sqlx::raw_sql(
        "UPDATE calendar SET workday_mask=31;
         UPDATE system_setting SET capacity_limit_pct=100, firm_window_days=1;
         UPDATE bom_operation SET run_rate=1, setup_time=0;
         INSERT INTO work_center_shift_calendar SELECT w.id,c.id FROM work_center w CROSS JOIN shift_calendar c;
         INSERT INTO shift_calendar_window SELECT uuidv7(),id,d,'06:00','22:00',NULL
         FROM shift_calendar CROSS JOIN generate_series(0,4) d;"
    ).execute(&pool).await?;
    let mut options = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(at(3)),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    for enabled in [false, true] {
        options.extract.plan_capacity = Some(enabled);
        let mrp = wamn_mrp::run(&pool, &options).await?.run_id;
        let releases: Vec<i32> = sqlx::query_scalar(
            "SELECT release_date - date '2026-01-05' FROM mrp_planned_order WHERE mrp_run_id=$1 ORDER BY 1"
        ).bind(mrp).fetch_all(&pool).await?;
        assert_eq!(releases, if enabled { [3, 4, 7] } else { [7, 7, 7] });
        let schedule = wamn_sched::run(
            &pool,
            &wamn_sched::RunOptions {
                run_type: wamn_sched::RunType::Authoritative,
                extract: wamn_sched::ExtractOptions {
                    snapshot_at: at(3),
                    horizon_end_at: at(15),
                    mrp_run_id: Some(mrp),
                    material_mode: sched_core::MaterialConstraintMode::On,
                    ..s.options()
                },
            },
        )
        .await?;
        let summary = get(&pool, &format!("{PATH}?run={}", schedule.run_id)).await?;
        assert_eq!(summary["mrp_run_id"], json!(mrp.to_string()));
        assert_eq!(summary["plan_capacity"], enabled);
        let sales = &summary["sales_lines"];
        assert_eq!(sales["total"], 3);
        assert_eq!(sales["evaluated"], 3, "{summary}");
        assert_eq!(sales["late"], if enabled { 0 } else { 1 });
        let days = if enabled { Value::Null } else { json!(1) };
        assert_eq!(sales["average_days_late"], days);
        assert_eq!(sales["max_days_late"], days);
        let evaluated: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT demand_sales_order_line_id FROM mrp_requirement
             WHERE mrp_run_id=$1 AND demand_sales_order_line_id IS NOT NULL ORDER BY 1",
        )
        .bind(mrp)
        .fetch_all(&pool)
        .await?;
        assert_eq!(evaluated, lines);
        if enabled {
            let ids: Vec<Uuid> =
                sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE mrp_run_id=$1")
                    .bind(mrp)
                    .fetch_all(&pool)
                    .await?;
            for id in ids {
                wamn_mrp::firm_planned_order(&pool, id).await?;
            }
            let rerun = wamn_mrp::run(&pool, &options).await?.run_id;
            let days: Vec<i32> = sqlx::query_scalar(
                "SELECT load_date - date '2026-01-05' FROM mrp_capacity_load
                 WHERE mrp_run_id=$1 AND existing_s=57600 ORDER BY 1",
            )
            .bind(rerun)
            .fetch_all(&pool)
            .await?;
            assert_eq!(days, releases);
        }
    }
    Ok(())
}
