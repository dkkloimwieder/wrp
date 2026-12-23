mod common;

use anyhow::{Context, Result};
use chrono::{Days, TimeDelta};
use common::{Fixture, at, manufacturing::Bom};
use mrp_core::{CapacityDay, ExtKey, PlanningSnapshot, WorkCenterCapacity, fixture::day, plan};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::{ExtractOptions, RunOptions, RunType, extract, run, snapshot_file};

fn options() -> ExtractOptions {
    ExtractOptions {
        plan_capacity: Some(true),
        ..ExtractOptions::new(at(0))
    }
}

fn simulation(extract: ExtractOptions) -> RunOptions {
    RunOptions {
        run_type: RunType::Simulation,
        extract,
        snapshot_uri: None,
    }
}

async fn route(pool: &PgPool) -> Result<(Fixture, Bom)> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    let bom = f.bom("route", item).await?;
    f.make(item, bom, 2).await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(),'day','Day');
         INSERT INTO work_center_shift_calendar SELECT w.id,c.id FROM work_center w CROSS JOIN shift_calendar c;
         INSERT INTO shift_calendar_window SELECT uuidv7(),id,d,'06:00','22:00',NULL
         FROM shift_calendar CROSS JOIN generate_series(0,4) d;
         UPDATE bom_operation SET run_rate=7,setup_time=0.25;"
    ).execute(pool).await?;
    Ok((f, bom))
}

fn center(s: &PlanningSnapshot, id: Uuid) -> Result<&WorkCenterCapacity> {
    s.capacity
        .as_ref()
        .context("missing capacity")?
        .work_centers
        .get(&ExtKey(id.to_string()))
        .context("missing work center")
}

#[sqlx::test(migrations = "../../migrations")]
async fn today_is_clipped_before_applying_the_limit(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let mut opts = options();
    opts.snapshot_at += TimeDelta::hours(8);
    let data = extract(&pool, &opts).await?;
    let c = center(&data.snapshot, f.site.work_center)?;
    assert_eq!(
        c.on(day(0)),
        CapacityDay {
            station_s: 50400,
            bucket_s: 45360
        }
    );
    assert_eq!(
        c.on(day(7)),
        CapacityDay {
            station_s: 57600,
            bucket_s: 51840
        }
    );
    assert_eq!(c.dates.len(), 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn system_limit_center_limit_and_run_override(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let opts = ExtractOptions::new(at(0));
    assert!(extract(&pool, &opts).await?.snapshot.capacity.is_none());
    sqlx::query("UPDATE system_setting SET plan_capacity=true,capacity_limit_pct=50")
        .execute(&pool)
        .await?;
    let data = extract(&pool, &opts).await?;
    assert_eq!(
        center(&data.snapshot, f.site.work_center)?.weekly[0].bucket_s,
        28800
    );
    sqlx::query("UPDATE work_center SET capacity_limit_pct=75")
        .execute(&pool)
        .await?;
    let data = extract(&pool, &opts).await?;
    assert_eq!(
        center(&data.snapshot, f.site.work_center)?.weekly[0].bucket_s,
        43200
    );
    for value in [None, Some(false), None] {
        let mut opts = opts.clone();
        opts.plan_capacity = value;
        let result = run(&pool, &simulation(opts)).await?;
        let used: bool = sqlx::query_scalar("SELECT plan_capacity FROM mrp_run WHERE id=$1")
            .bind(result.run_id)
            .fetch_one(&pool)
            .await?;
        assert_eq!(used, value.unwrap_or(true));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn operation_order_rounding_and_snapshot_replay(pool: PgPool) -> Result<()> {
    let (f, bom) = route(&pool).await?;
    let first: Uuid = sqlx::query_scalar(
        "INSERT INTO bom_operation (bom_revision_id,line_number,number,work_center_id,type_id,status_id,setup_time,run_rate)
         SELECT bom_revision_id,1,'first',work_center_id,type_id,status_id,0.75,14400 FROM bom_operation RETURNING id"
    ).fetch_one(&pool).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(
        sale,
        1,
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM item")
            .fetch_one(&pool)
            .await?,
        1,
        0,
        10,
    )
    .await?;
    let off = extract(&pool, &ExtractOptions::new(at(0))).await?;
    let mut file = Vec::new();
    snapshot_file::write(&mut file, &off)?;
    assert!(
        serde_json::from_slice::<serde_json::Value>(&file)?["snapshot"]
            .get("capacity")
            .is_none()
    );
    let (older, original) = snapshot_file::replay(&file[..])?;
    assert!(older.snapshot.capacity.is_none());
    assert_eq!(original, plan(&off.snapshot)?);
    let on = extract(&pool, &options()).await?;
    let input = on.snapshot.capacity.as_ref().context("missing capacity")?;
    let ops = &input.routes[&ExtKey(bom.revision.to_string())];
    assert_eq!(ops[0].bom_operation_id.0, first.to_string());
    assert_eq!(ops[1].bom_operation_id.0, bom.operation.to_string());
    assert_eq!(ops[1].work_center_id.0, f.site.work_center.to_string());
    assert_eq!(ops[0].required_s(Decimal::ONE)?, 1);
    assert_eq!(ops[1].required_s(Decimal::ONE)?, 515);
    assert_eq!(ops[1].required_s(Decimal::from(7))?, 3601);
    file.clear();
    snapshot_file::write(&mut file, &on)?;
    assert_eq!(snapshot_file::read(&file[..])?.snapshot, on.snapshot);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn overnight_dst_holiday_overtime_and_indefinite_downtime(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    sqlx::raw_sql(
        "UPDATE system_setting SET capacity_limit_pct=100;
         DELETE FROM shift_calendar_window;
         INSERT INTO shift_calendar_window SELECT uuidv7(),id,5,'22:00','06:00',NULL FROM shift_calendar;
         INSERT INTO shift_calendar_exception (id,shift_calendar_id,start_at,end_at,available)
         SELECT uuidv7(),id,a::timestamptz,b::timestamptz,open FROM shift_calendar CROSS JOIN (VALUES
           ('2026-01-11 00:00-06','2026-01-12 00:00-06',false),
           ('2027-01-04 06:00-06','2027-01-04 11:00-06',true),
           ('2027-01-04 10:00-06','2027-01-04 12:00-06',true),
           ('2027-01-04 09:00-06','2027-01-04 11:00-06',false),
           ('2028-01-01 00:00-06','infinity',false)) v(a,b,open);"
    ).execute(&pool).await?;
    let data = extract(&pool, &options()).await?;
    let c = center(&data.snapshot, f.site.work_center)?;
    assert_eq!(c.on(day(5)).station_s, 7200);
    assert_eq!(c.on(day(6)).station_s, 0);
    assert_eq!(c.on(day(13)).station_s, 21600);
    for (date, hours) in [
        ("2026-03-08", 5),
        ("2026-11-01", 7),
        ("2027-01-04", 4),
        ("2031-01-05", 0),
    ] {
        assert_eq!(c.on(date.parse()?).station_s, hours * 3600);
    }
    assert!(
        c.dates.last_key_value().context("no overrides")?.0
            <= &(data.snapshot.calc_horizon_date + Days::new(1830))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn groups_direct_resources_and_shared_hours(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(),'short','Short');
         INSERT INTO shift_calendar_window SELECT uuidv7(),id,0,'08:00',NULL,3601 FROM shift_calendar WHERE code='short';
         INSERT INTO sched_resource (id,site_location_id,resource_type,work_center_id,code,name,shift_calendar_id)
         SELECT uuidv7(),site_location_id,'work_center',w.id,'own','Direct',c.id
         FROM work_center w CROSS JOIN shift_calendar c WHERE c.code='short';"
    ).execute(&pool).await?;
    let data = extract(&pool, &options()).await?;
    assert_eq!(
        center(&data.snapshot, f.site.work_center)?
            .on(day(0))
            .station_s,
        3601
    );
    sqlx::raw_sql(
        "INSERT INTO work_center (site_location_id,number,name,type_id,status_id)
         SELECT site_location_id,'second','Second',type_id,status_id FROM work_center;
         INSERT INTO sched_resource_group SELECT uuidv7(),site_location_id,id,number,name FROM work_center;
         INSERT INTO sched_resource (id,site_location_id,resource_type,code,name,shift_calendar_id,active)
         SELECT uuidv7(),site_location_id,'other',r,r,c.id,r <> 'inactive' FROM sched_resource
         CROSS JOIN shift_calendar c CROSS JOIN (VALUES ('extra'),('inactive')) v(r) WHERE c.code='day';
         INSERT INTO sched_resource_group_member SELECT g.id,r.id,g.site_location_id
         FROM sched_resource_group g CROSS JOIN sched_resource r WHERE r.code='extra' OR g.code <> 'second';
         UPDATE system_setting SET capacity_limit_pct=50;
         UPDATE shift_calendar_window SET end_time='22:00:01' WHERE end_time IS NOT NULL;"
    ).execute(&pool).await?;
    let data = extract(&pool, &options()).await?;
    let c = center(&data.snapshot, f.site.work_center)?;
    assert_eq!(
        c.on(day(0)),
        CapacityDay {
            station_s: 57601,
            bucket_s: 30601
        }
    );
    assert_eq!(c.on(day(1)).bucket_s, 28800);
    let warnings = run(&pool, &simulation(options())).await?.warnings;
    assert_eq!(
        warnings
            .iter()
            .filter(|s| s.contains("more than one work center"))
            .count(),
        1
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_group_fails_only_for_limited_used_center(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    sqlx::query("INSERT INTO sched_resource_group SELECT uuidv7(),site_location_id,id,number,name FROM work_center")
        .execute(&pool).await?;
    run(&pool, &simulation(ExtractOptions::new(at(0)))).await?;
    let error = run(&pool, &simulation(options()))
        .await
        .err()
        .context("expected a failed run")?;
    assert!(error.to_string().contains("test-site-center"), "{error}");
    let failed: bool =
        sqlx::query_scalar("SELECT plan_capacity FROM mrp_run WHERE status='failed'")
            .fetch_one(&pool)
            .await?;
    assert!(failed);
    sqlx::query("UPDATE work_center SET plan_capacity=false")
        .execute(&pool)
        .await?;
    let data = extract(&pool, &options()).await?;
    assert!(center(&data.snapshot, f.site.work_center)?.unlimited);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_rate_omits_whole_route_and_warns_once(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let item = sqlx::query_scalar("SELECT id FROM item")
        .fetch_one(&pool)
        .await?;
    f.work_order("one", item, 1, 0, 2, 3).await?;
    f.work_order("two", item, 1, 0, 2, 3).await?;
    sqlx::query(
        "INSERT INTO bom_operation (bom_revision_id,line_number,number,work_center_id,type_id,status_id)
         SELECT bom_revision_id,20,'missing',work_center_id,type_id,status_id FROM bom_operation"
    ).execute(&pool).await?;
    let data = extract(&pool, &options()).await?;
    assert!(
        data.snapshot
            .capacity
            .context("missing capacity")?
            .routes
            .is_empty()
    );
    assert_eq!(data.snapshot.sources[0].lead_time_days, 2);
    let warnings = run(&pool, &simulation(options())).await?.warnings;
    assert_eq!(
        warnings
            .iter()
            .filter(|s| s.contains("1 route") && s.contains("2 orders"))
            .count(),
        1
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_run_uses_the_setting_at_extraction(pool: PgPool) -> Result<()> {
    route(&pool).await?;
    // Simulate a setting change between admission and the snapshot transaction.
    sqlx::raw_sql(
        "INSERT INTO sched_resource_group SELECT uuidv7(),site_location_id,id,number,name FROM work_center;
         CREATE FUNCTION enable_capacity() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             UPDATE system_setting SET plan_capacity = true;
             RETURN NEW;
         END $$;
         CREATE TRIGGER change_setting AFTER INSERT ON mrp_run
         FOR EACH ROW EXECUTE FUNCTION enable_capacity();"
    ).execute(&pool).await?;
    let error = run(&pool, &simulation(ExtractOptions::new(at(0))))
        .await
        .err()
        .context("expected a failed run")?;
    assert!(error.is_zero_capacity(), "{error}");
    let used: bool = sqlx::query_scalar("SELECT plan_capacity FROM mrp_run WHERE status='failed'")
        .fetch_one(&pool)
        .await?;
    assert!(used);
    Ok(())
}

async fn empty_group(pool: &PgPool) -> Result<()> {
    sqlx::query("INSERT INTO sched_resource_group SELECT uuidv7(),site_location_id,id,number,name FROM work_center")
        .execute(pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn resource_calendar_without_legacy_calendar_keeps_fixed_lead(pool: PgPool) -> Result<()> {
    let (f, bom) = route(&pool).await?;
    sqlx::raw_sql(
        "DELETE FROM work_center_shift_calendar;
         INSERT INTO sched_resource (id,site_location_id,resource_type,work_center_id,code,name,shift_calendar_id)
         SELECT uuidv7(),site_location_id,'work_center',w.id,'own','Direct',c.id
         FROM work_center w CROSS JOIN shift_calendar c;"
    ).execute(&pool).await?;
    let error = extract(&pool, &ExtractOptions::new(at(0)))
        .await
        .err()
        .context("missing calendar accepted")?;
    assert!(error.is_invalid_duration());
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(center(&s, f.site.work_center)?.weekly[0].station_s, 57600);
    let source = &s.sources[0];
    assert_eq!(source.lead_time_days, 2);
    assert_eq!(source.lead_time_fixed_days, None);
    assert_eq!(source.lead_time_per_unit_days, None);
    let capacity = s.capacity.context("missing capacity")?;
    assert_eq!(
        capacity.routes[&ExtKey(bom.revision.to_string())][0].required_s(Decimal::ONE)?,
        515
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn non_replenishing_routes_do_not_require_capacity(pool: PgPool) -> Result<()> {
    route(&pool).await?;
    empty_group(&pool).await?;
    for statement in [
        "UPDATE item_planning_policy SET phantom=true",
        "UPDATE item_planning_policy SET phantom=false, requires_engineering_def=true",
        "UPDATE item_planning_policy SET requires_engineering_def=false, planning_method='none'",
    ] {
        sqlx::query(statement).execute(&pool).await?;
        run(&pool, &simulation(options())).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rated_existing_work_without_active_source_requires_capacity(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let item = sqlx::query_scalar("SELECT id FROM item")
        .fetch_one(&pool)
        .await?;
    f.work_order("job", item, 10, 0, 2, 4).await?;
    sqlx::raw_sql(
        "UPDATE item_source SET active=false;
                   UPDATE item_planning_policy SET planning_method='none';
                   UPDATE work_order_operation SET run_rate=5;",
    )
    .execute(&pool)
    .await?;
    empty_group(&pool).await?;
    let error = extract(&pool, &options())
        .await
        .err()
        .context("ignored existing work")?;
    assert!(error.is_zero_capacity(), "{error}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unrated_route_skips_empty_group_but_rejects_invalid_numbers(pool: PgPool) -> Result<()> {
    route(&pool).await?;
    empty_group(&pool).await?;
    sqlx::query("INSERT INTO bom_operation (bom_revision_id,line_number,number,work_center_id,type_id,status_id)
                 SELECT bom_revision_id,20,'missing',work_center_id,type_id,status_id FROM bom_operation")
        .execute(&pool).await?;
    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.iter().any(|w| w.contains("1 route")));
    assert!(
        data.snapshot
            .capacity
            .context("missing capacity")?
            .routes
            .is_empty()
    );
    for statement in [
        "UPDATE bom_operation SET run_rate=0 WHERE line_number=10",
        "UPDATE bom_operation SET run_rate=1,setup_time=-1 WHERE line_number=10",
    ] {
        sqlx::query(statement).execute(&pool).await?;
        let error = extract(&pool, &options())
            .await
            .err()
            .context("invalid timing accepted")?;
        assert!(error.is_invalid_duration(), "{error}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn overtime_in_first_occurrence_of_midnight_counts_on_the_new_day(
    pool: PgPool,
) -> Result<()> {
    let (f, _) = route(&pool).await?;
    wamn_mrp::set_planning_timezone(&pool, "Atlantic/Azores").await?;
    sqlx::query("INSERT INTO shift_calendar_exception (id,shift_calendar_id,start_at,end_at,available)
                 SELECT uuidv7(),id,'2026-10-25 00:10+00','2026-10-25 00:40+00',true FROM shift_calendar")
        .execute(&pool).await?;
    let s = extract(&pool, &options()).await?.snapshot;
    let c = center(&s, f.site.work_center)?;
    assert_eq!(
        c.on("2026-10-25".parse()?),
        CapacityDay {
            station_s: 1800,
            bucket_s: 1620
        }
    );
    assert_eq!(c.on("2026-10-24".parse()?), CapacityDay::default());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn phantom_without_operations_does_not_warn(pool: PgPool) -> Result<()> {
    route(&pool).await?;
    sqlx::raw_sql("DELETE FROM bom_operation; UPDATE item_planning_policy SET phantom=true;")
        .execute(&pool)
        .await?;
    let warnings = run(&pool, &simulation(options())).await?.warnings;
    assert!(warnings.is_empty(), "{warnings:?}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_hours_follow_operation_target_and_progress_in_base_units(
    pool: PgPool,
) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let item = sqlx::query_scalar("SELECT id FROM item")
        .fetch_one(&pool)
        .await?;
    f.work_order("job", item, 10, 10, 2, 4).await?;
    sqlx::query("UPDATE work_order_operation SET quantity=1,uom_id=$1")
        .bind(f.case)
        .execute(&pool)
        .await?;
    // One case is twelve units. Ten built and eleven completed leave one, not zero.
    sqlx::query("INSERT INTO production_execution (number,site_location_id) SELECT 'exec',site_location_id FROM work_order")
        .execute(&pool).await?;
    sqlx::query("INSERT INTO production_execution_operation
                    (production_execution_id,line_number,number,work_order_operation_id,work_center_id,completed_quantity,uom_id)
                 SELECT e.id,1,'progress',o.id,o.work_center_id,11,$1
                 FROM production_execution e CROSS JOIN work_order_operation o")
        .bind(f.uom).execute(&pool).await?;
    let warnings = extract(&pool, &options()).await?.warnings;
    assert!(
        warnings.iter().any(|w| w.contains("1 order")),
        "{warnings:?}"
    );
    sqlx::query("UPDATE production_execution_operation SET completed_quantity=12")
        .execute(&pool)
        .await?;
    assert!(extract(&pool, &options()).await?.warnings.is_empty());
    sqlx::raw_sql(
        "UPDATE work_order SET built_quantity=1;
                   UPDATE production_execution_operation SET completed_quantity=1,uom_id=NULL;",
    )
    .execute(&pool)
    .await?;
    assert!(extract(&pool, &options()).await?.warnings.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firm_hours_need_capacity_only_when_reconstructed(pool: PgPool) -> Result<()> {
    route(&pool).await?;
    empty_group(&pool).await?;
    sqlx::raw_sql(
        "UPDATE item_planning_policy SET planning_method='none';
         INSERT INTO mrp_firm_planned_order
             (id, origin_run_id, origin_planned_order_id, item_id, site_location_id, demand_pool_id,
              item_source_id, order_type, bom_id, bom_revision_id, quantity, release_date, receipt_date, available_date)
         SELECT uuidv7(),uuidv7(),uuidv7(),item_id,site_location_id,default_demand_pool_id(),
                id,'work',bom_id,bom_revision_id,2,'2026-01-06','2026-01-07','2026-01-07' FROM item_source;
         UPDATE item_source SET active=false;"
    ).execute(&pool).await?;
    let error = extract(&pool, &options())
        .await
        .err()
        .context("ignored firmed order")?;
    assert!(error.is_zero_capacity(), "{error}");
    sqlx::query(
        "INSERT INTO mrp_firm_planned_order_load
                 SELECT f.id,o.id,o.work_center_id,f.release_date,100 FROM mrp_firm_planned_order f
                 JOIN bom_operation o ON o.bom_revision_id=f.bom_revision_id",
    )
    .execute(&pool)
    .await?;
    assert!(extract(&pool, &options()).await?.warnings.is_empty());
    let firm = sqlx::query_scalar("SELECT id FROM mrp_firm_planned_order")
        .fetch_one(&pool)
        .await?;
    wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
    assert!(extract(&pool, &options()).await?.warnings.is_empty());
    sqlx::query("UPDATE work_order SET planned_end_at=planned_end_at + interval '1 day'")
        .execute(&pool)
        .await?;
    let error = extract(&pool, &options())
        .await
        .err()
        .context("changed dates require reconstruction")?;
    assert!(error.is_zero_capacity(), "{error}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn undated_job_without_legacy_calendar_still_warns(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let item = sqlx::query_scalar("SELECT id FROM item")
        .fetch_one(&pool)
        .await?;
    f.work_order("job", item, 10, 0, 2, 4).await?;
    sqlx::raw_sql(
        "DELETE FROM work_center_shift_calendar;
         UPDATE bom_operation SET run_rate=NULL;
         UPDATE work_order SET planned_end_at=NULL,required_completion_at=NULL;
         UPDATE work_order_operation SET run_rate=5;",
    )
    .execute(&pool)
    .await?;
    let error = extract(&pool, &ExtractOptions::new(at(0)))
        .await
        .err()
        .context("missing calendar accepted")?;
    assert!(error.is_invalid_duration());
    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.iter().any(|w| w.contains("1 order")));
    Ok(())
}

async fn capacity_sale(pool: &PgPool) -> Result<()> {
    let (f, _) = route(pool).await?;
    sqlx::raw_sql(
        "UPDATE system_setting SET capacity_limit_pct=100;
                   UPDATE item_source SET max_order_qty=112",
    )
    .execute(pool)
    .await?;
    let item: Uuid = sqlx::query_scalar("SELECT id FROM item")
        .fetch_one(pool)
        .await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 336, 0, 2)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_22_loads_and_delay_survive_one_row_batches(pool: PgPool) -> Result<()> {
    use wamn_mrp::test_util::{admit, extract_for_run, persist_one_row_batches};
    capacity_sale(&pool).await?;
    let run = admit(&pool, &simulation(options())).await?;
    let mut data = extract_for_run(&pool, &run).await?;
    let input = data
        .snapshot
        .capacity
        .as_mut()
        .context("missing capacity")?;
    input.stored_operations.push(mrp_core::StoredOperation {
        work_center_id: input
            .work_centers
            .keys()
            .next()
            .context("no center")?
            .clone(),
        days: [(day(0), 123)].into(),
    });
    let result = plan(&data.snapshot)?;
    assert!(
        result
            .actions
            .iter()
            .any(|a| a.action_type == mrp_core::ActionType::CapacityDelay)
    );
    assert!(result.capacity_loads.iter().any(|r| r.existing_s == 123));
    assert!(result.planned_order_loads.len() > 3);
    persist_one_row_batches(&pool, &run, &result).await?;
    for table in ["mrp_planned_order_load", "mrp_capacity_load"] {
        let statements: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(DISTINCT cmin::text) FROM {table}"
        )))
        .fetch_one(&pool)
        .await?;
        assert!(statements > 1, "{table}");
    }
    assert_eq!(
        wamn_mrp::persist::load_run(&pool, run.run_id()).await?,
        result
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_output_requires_enabled_snapshot(pool: PgPool) -> Result<()> {
    use wamn_mrp::test_util::{admit, extract_for_run, persist};
    capacity_sale(&pool).await?;
    let run = admit(&pool, &simulation(ExtractOptions::new(at(0)))).await?;
    let off = extract_for_run(&pool, &run).await?;
    let on = plan(&extract(&pool, &options()).await?.snapshot)?;
    assert!(
        persist(&pool, &run, &on)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    let result = plan(&off.snapshot)?;
    persist(&pool, &run, &result).await?;
    let empty: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM mrp_capacity_load)
         AND NOT EXISTS (SELECT FROM mrp_planned_order_load)",
    )
    .fetch_one(&pool)
    .await?;
    assert!(empty);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn load_dates_and_daily_totals_checked_against_snapshot(pool: PgPool) -> Result<()> {
    use wamn_mrp::test_util::{admit, extract_for_run, persist};
    capacity_sale(&pool).await?;
    let run = admit(&pool, &simulation(options())).await?;
    let result = plan(&extract_for_run(&pool, &run).await?.snapshot)?;
    sqlx::query("UPDATE work_center SET plan_capacity=false")
        .execute(&pool)
        .await?;
    let mut invalid = result.clone();
    invalid.capacity_loads.clear();
    assert!(
        persist(&pool, &run, &invalid)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    let mut invalid = result.clone();
    invalid.capacity_loads[0].existing_s += 1;
    assert!(
        persist(&pool, &run, &invalid)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    let mut invalid = result.clone();
    for order in &mut invalid.planned_orders {
        order.receipt_date = day(-1);
    }
    assert!(
        persist(&pool, &run, &invalid)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    persist(&pool, &run, &result).await?;
    let unlimited = admit(&pool, &simulation(options())).await?;
    let result = plan(&extract_for_run(&pool, &unlimited).await?.snapshot)?;
    assert!(result.capacity_loads.is_empty() && !result.planned_order_loads.is_empty());
    persist(&pool, &unlimited, &result).await?;
    assert_eq!(
        wamn_mrp::persist::load_run(&pool, unlimited.run_id()).await?,
        result
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn published_loads_are_guarded_and_firmed_once(pool: PgPool) -> Result<()> {
    capacity_sale(&pool).await?;
    run(
        &pool,
        &RunOptions {
            run_type: RunType::Authoritative,
            ..simulation(options())
        },
    )
    .await?;
    for table in ["mrp_planned_order_load", "mrp_capacity_load"] {
        for sql in [
            format!("UPDATE {table} SET load_s=load_s"),
            format!("DELETE FROM {table}"),
        ] {
            let err = sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(&pool)
                .await
                .err()
                .context("published load was writable")?;
            assert_eq!(
                err.as_database_error().and_then(|e| e.code()).as_deref(),
                Some("MR001")
            );
        }
    }
    let id: Uuid = sqlx::query_scalar("SELECT id FROM mrp_planned_order ORDER BY id LIMIT 1")
        .fetch_one(&pool)
        .await?;
    let firm = wamn_mrp::firm_planned_order(&pool, id).await?;
    sqlx::query("UPDATE mrp_firm_planned_order SET status='cancelled'")
        .execute(&pool)
        .await?;
    assert!(!wamn_mrp::firm_planned_order(&pool, id).await?.created);
    let copied: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_firm_planned_order_load f
        JOIN mrp_planned_order_load p USING (bom_operation_id,work_center_id,load_date,load_s)
        WHERE f.firm_planned_order_id=$1 AND p.planned_order_id=$2",
    )
    .bind(firm.id)
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert!(copied > 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_off_persists_while_load_tables_are_locked(pool: PgPool) -> Result<()> {
    capacity_sale(&pool).await?;
    let mut blocker = pool.begin().await?;
    sqlx::query("LOCK TABLE mrp_capacity_load, mrp_planned_order_load IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await?;
    let runner = PgPool::connect_with(
        pool.connect_options()
            .as_ref()
            .clone()
            .options([("lock_timeout", "100ms")]),
    )
    .await?;
    let outcome = run(&runner, &simulation(ExtractOptions::new(at(0)))).await?;
    assert!(outcome.counts.planned_orders > 0);
    assert!(!outcome.warnings.iter().any(|w| w.contains("ANALYZE")));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_off_skips_load_statistics(pool: PgPool) -> Result<()> {
    capacity_sale(&pool).await?;
    for (enabled, analyzed) in [(false, 0), (true, 2)] {
        let mut opts = options();
        opts.plan_capacity = Some(enabled);
        run(&pool, &simulation(opts)).await?;
        let tables: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_class WHERE oid IN
             ('mrp_capacity_load'::regclass, 'mrp_planned_order_load'::regclass) AND reltuples >= 0"
        ).fetch_one(&pool).await?;
        assert_eq!(tables, analyzed);
    }
    Ok(())
}

async fn plan_for_validation(
    pool: &PgPool,
) -> Result<(wamn_mrp::test_util::RunHandle, mrp_core::PlanningResult)> {
    let handle = wamn_mrp::test_util::admit(pool, &simulation(options())).await?;
    let data = wamn_mrp::test_util::extract_for_run(pool, &handle).await?;
    Ok((handle, plan(&data.snapshot)?))
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejects_load_before_release_with_matching_totals(pool: PgPool) -> Result<()> {
    capacity_sale(&pool).await?;
    let (handle, mut result) = plan_for_validation(&pool).await?;
    result.planned_orders[0].release_date = result.planned_orders[0].receipt_date;
    assert!(
        wamn_mrp::test_util::persist(&pool, &handle, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejects_capacity_above_snapshot_bucket(pool: PgPool) -> Result<()> {
    capacity_sale(&pool).await?;
    let (handle, mut result) = plan_for_validation(&pool).await?;
    result.capacity_loads[0].capacity_s *= 2;
    assert!(
        wamn_mrp::test_util::persist(&pool, &handle, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejects_load_from_another_revision(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let item: Uuid = sqlx::query_scalar("SELECT id FROM item")
        .fetch_one(&pool)
        .await?;
    let other = f.bom("other", item).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 1, 0, 4)
        .await?;
    let (handle, mut result) = plan_for_validation(&pool).await?;
    result.planned_order_loads[0].bom_operation_id = ExtKey(other.operation.to_string());
    assert!(
        wamn_mrp::test_util::persist(&pool, &handle, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejects_load_on_another_operations_center(pool: PgPool) -> Result<()> {
    capacity_sale(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO work_center (site_location_id,number,name,type_id,status_id)
         SELECT site_location_id,'PAINT','Paint',type_id,status_id FROM work_center;
         INSERT INTO work_center_shift_calendar SELECT w.id,c.id FROM work_center w CROSS JOIN shift_calendar c WHERE w.number='PAINT';
         INSERT INTO bom_operation (bom_revision_id,line_number,number,work_center_id,type_id,status_id,run_rate)
         SELECT o.bom_revision_id,20,'paint',w.id,o.type_id,o.status_id,7 FROM bom_operation o CROSS JOIN work_center w WHERE w.number='PAINT';"
    ).execute(&pool).await?;
    let (handle, mut result) = plan_for_validation(&pool).await?;
    let wrong = result
        .planned_order_loads
        .iter()
        .find(|r| r.work_center_id != result.planned_order_loads[0].work_center_id)
        .context("no second center")?
        .bom_operation_id
        .clone();
    result.planned_order_loads[0].bom_operation_id = wrong;
    assert!(
        wamn_mrp::test_util::persist(&pool, &handle, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    Ok(())
}
