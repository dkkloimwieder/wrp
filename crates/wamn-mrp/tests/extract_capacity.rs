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
    let second = sqlx::query_scalar("SELECT id FROM work_center WHERE number='second'")
        .fetch_one(&pool)
        .await?;
    assert_eq!(
        center(&data.snapshot, second)?.on(day(0)),
        CapacityDay {
            station_s: 57601,
            bucket_s: 28800
        }
    );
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
              item_source_id, order_type, bom_id, bom_revision_id, quantity, start_qty, release_date, receipt_date, available_date)
         SELECT uuidv7(),uuidv7(),uuidv7(),item_id,site_location_id,default_demand_pool_id(),
                id,'work',bom_id,bom_revision_id,2, 2,'2026-01-06','2026-01-07','2026-01-07' FROM item_source;
         UPDATE item_source SET active=false;"
    ).execute(&pool).await?;
    let error = extract(&pool, &options())
        .await
        .err()
        .context("ignored firmed order")?;
    assert!(error.is_zero_capacity(), "{error}");
    sqlx::query(
        "INSERT INTO mrp_firm_planned_order_load
                 SELECT f.id,o.id,o.work_center_id,f.release_date,1029 FROM mrp_firm_planned_order f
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
    let input = hours(&pool).await?;
    assert!(input.existing_orders.is_empty());
    assert_eq!(input.stored_operations[0].days, [(day(1), 1029)].into());
    sqlx::query("UPDATE work_order_operation SET run_rate=8")
        .execute(&pool)
        .await?;
    let error = extract(&pool, &options())
        .await
        .err()
        .context("changed duration requires reconstruction")?;
    assert!(error.is_zero_capacity(), "{error}");
    sqlx::query("UPDATE work_order_operation SET run_rate=7")
        .execute(&pool)
        .await?;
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
    assert!(result.planned_order_loads.len() > 1);
    persist_one_row_batches(&pool, &run, &result).await?;
    for table in ["mrp_planned_order_load", "mrp_capacity_load"] {
        let statements: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(DISTINCT cmin::text) FROM {table}"
        )))
        .fetch_one(&pool)
        .await?;
        assert!(statements > 1, "{table}");
    }
    let owned = wamn_mrp::persist::load_run(&pool, run.run_id()).await?;
    assert_eq!(owned, result);

    let compact_run = admit(&pool, &simulation(options())).await?;
    wamn_mrp::test_util::update_after_extract(&pool, &compact_run, &data).await?;
    let compact = mrp_core::plan_compact(&data.snapshot)?;
    let counts = wamn_mrp::test_util::persist_compact(&pool, &compact_run, compact).await?;
    assert!(counts.planned_order_loads > 0 && counts.capacity_loads > 0);
    assert_eq!(
        wamn_mrp::persist::load_run(&pool, compact_run.run_id()).await?,
        owned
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
    // Only one of the split lots fits. The others have no bookings.
    let (id, expected): (Uuid, i64) = sqlx::query_as(
        "SELECT planned_order_id, count(*) FROM mrp_planned_order_load
         GROUP BY planned_order_id ORDER BY planned_order_id",
    )
    .fetch_one(&pool)
    .await?;
    assert!(expected > 1);
    let firm = wamn_mrp::firm_planned_order(&pool, id).await?;
    sqlx::query("UPDATE mrp_firm_planned_order SET status='cancelled'")
        .execute(&pool)
        .await?;
    // A new firming uses the hours of the first one.
    assert!(wamn_mrp::firm_planned_order(&pool, id).await?.created);
    let copied: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mrp_firm_planned_order_load f
        JOIN mrp_planned_order_load p USING (bom_operation_id,work_center_id,load_date,load_s)
        WHERE f.firm_planned_order_id=$1 AND p.planned_order_id=$2",
    )
    .bind(firm.id)
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(copied, expected);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_off_extracts_while_work_center_is_locked(pool: PgPool) -> Result<()> {
    let (f, _, _, _) = cross_subsidiary_route(&pool).await?;
    let mut blocker = pool.begin().await?;
    sqlx::query("LOCK TABLE work_center IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await?;
    let runner = PgPool::connect_with(
        pool.connect_options()
            .as_ref()
            .clone()
            .options([("lock_timeout", "100ms")]),
    )
    .await?;
    let mut opts = options();
    opts.scope_subsidiary_id = Some(f.site.subsidiary);
    opts.plan_capacity = Some(false);
    let data = extract(&runner, &opts).await?;
    assert!(data.snapshot.capacity.is_none());
    assert!(data.snapshot.sources[0].lead_time_per_unit_days.is_some());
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
async fn rejects_missing_operation_even_with_matching_daily_totals(pool: PgPool) -> Result<()> {
    let (f, other, _, first) = cross_subsidiary_route(&pool).await?;
    plan_sale(&f, 16, 16, 7).await?;
    let (handle, mut result) = plan_for_validation(&pool).await?;
    result
        .planned_order_loads
        .retain(|r| r.bom_operation_id.0 != first.to_string());
    result
        .capacity_loads
        .retain(|r| r.work_center_id.0 != other.site.work_center.to_string());
    assert_eq!(result.planned_order_loads.len(), 1);
    assert_eq!(result.capacity_loads.len(), 1);
    assert!(
        wamn_mrp::test_util::persist(&pool, &handle, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_late_lot_without_hours_is_stored(pool: PgPool) -> Result<()> {
    let (f, ..) = cross_subsidiary_route(&pool).await?;
    plan_sale(&f, 16, 16, 7).await?;
    let (handle, mut result) = plan_for_validation(&pool).await?;
    // It has no share of a daily total. A lot with some hours needs all of them, see
    // rejects_missing_operation_even_with_matching_daily_totals.
    assert!(!result.planned_order_loads.is_empty());
    result.planned_order_loads.clear();
    result.capacity_loads.clear();
    wamn_mrp::test_util::persist(&pool, &handle, &result).await?;
    let stored = wamn_mrp::persist::load_run(&pool, handle.run_id()).await?;
    assert_eq!(stored.planned_orders, result.planned_orders);
    assert!(stored.planned_order_loads.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_refill_that_waits_for_hours_is_ordered_once(pool: PgPool) -> Result<()> {
    // Each lot of 16 fills one day. The sales take the first three days, so the refill of
    // today comes on Friday. A new refill would find the hours of today beside this order.
    let (f, _) = route(&pool).await?;
    sqlx::query("UPDATE item_planning_policy SET safety_stock_qty = 16")
        .execute(&pool)
        .await?;
    let item = f.item("shaft").await?;
    let bom = f.bom("shaft route", item).await?;
    f.make(item, bom, 2).await?;
    sqlx::raw_sql(
        "UPDATE system_setting SET capacity_limit_pct = 100;
         UPDATE calendar SET workday_mask = 31;
         UPDATE bom_operation SET run_rate = 1, setup_time = 0;",
    )
    .execute(&pool)
    .await?;
    let sale = f.sales_order("sale").await?;
    for line in 1..=3 {
        f.sales_line(sale, line, item, 16, 0, line).await?;
    }
    let options = RunOptions {
        run_type: RunType::Authoritative,
        ..simulation(options())
    };
    for convert in [false, true] {
        let id = run(&pool, &options).await?.run_id;
        let refills: Vec<(Uuid, chrono::NaiveDate)> = sqlx::query_as(
            "SELECT id, receipt_date FROM mrp_planned_order
             WHERE mrp_run_id = $1 AND trigger_type = 'safety_stock_refill'",
        )
        .bind(id)
        .fetch_all(&pool)
        .await?;
        if convert {
            assert_eq!(refills, []);
            let firm = sqlx::query_scalar("SELECT id FROM mrp_firm_planned_order")
                .fetch_one(&pool)
                .await?;
            wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
        } else {
            assert_eq!(refills.len(), 1);
            assert_eq!(refills[0].1, day(4));
            wamn_mrp::firm_planned_order(&pool, refills[0].0).await?;
        }
        let snapshot = extract(&pool, &options.extract).await?.snapshot;
        assert_eq!(snapshot.supplies[0].mrp_dates.map(|d| d.due), Some(day(0)));
        let lots = plan(&snapshot)?.planned_orders;
        // The three sales keep their own lots.
        let dates: Vec<_> = lots.iter().map(|lot| lot.receipt_date).collect();
        assert_eq!(dates, [day(1), day(2), day(3)]);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_need_that_hours_moved_gives_a_message_and_no_second_purchase(
    pool: PgPool,
) -> Result<()> {
    // A gear needs one wire, and 16 gears fill one day. The wires come on Thursday for the
    // sale of Friday. Then the shafts of Monday take the hours of Thursday and Friday, so the
    // gears start on Wednesday.
    let (f, bom) = route(&pool).await?;
    let gear: Uuid = sqlx::query_scalar("SELECT id FROM item")
        .fetch_one(&pool)
        .await?;
    let wire = f.item("wire").await?;
    f.buy(wire, 1).await?;
    f.component(bom, 1, wire, 1, 100).await?;
    let shaft = f.item("shaft").await?;
    let other = f.bom("shaft route", shaft).await?;
    f.make(shaft, other, 2).await?;
    sqlx::raw_sql(
        "UPDATE system_setting SET capacity_limit_pct = 100;
         UPDATE calendar SET workday_mask = 31;
         UPDATE bom_operation SET run_rate = 1, setup_time = 0;",
    )
    .execute(&pool)
    .await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, gear, 16, 0, 4).await?;
    let options = RunOptions {
        run_type: RunType::Authoritative,
        ..simulation(options())
    };
    let planned = async |order_type: &str| -> Result<Vec<(Uuid, chrono::NaiveDate)>> {
        let run_id = run(&pool, &options).await?.run_id;
        let rows = sqlx::query_as(
            "SELECT id, release_date FROM mrp_planned_order
             WHERE mrp_run_id = $1 AND order_type = $2 AND item_id <> $3",
        );
        let rows = rows.bind(run_id).bind(order_type).bind(shaft);
        Ok(rows.fetch_all(&pool).await?)
    };
    let wires = planned("purchase").await?;
    assert_eq!(wires.len(), 1);
    let wires = wamn_mrp::firm_planned_order(&pool, wires[0].0).await?.id;
    f.sales_line(sale, 2, shaft, 32, 0, 7).await?;
    let gears = planned("work").await?;
    assert_eq!(gears.len(), 1);
    assert_eq!(gears[0].1, day(2));
    let gears = wamn_mrp::firm_planned_order(&pool, gears[0].0).await?.id;

    for convert in [None, Some(gears), Some(wires)] {
        if let Some(id) = convert {
            wamn_mrp::convert_firm_planned_order(&pool, id).await?;
        }
        assert_eq!(planned("purchase").await?, []);
        assert_eq!(planned("work").await?, []);
        let messages: Vec<(chrono::NaiveDate, chrono::NaiveDate, Uuid)> = sqlx::query_as(
            "SELECT m.scheduled_date, m.suggested_date, m.item_id
             FROM mrp_action_message m JOIN mrp_supply s ON s.mrp_run_id = m.mrp_run_id
                                                        AND s.id = m.supply_id
             WHERE m.action_type = 'reschedule_in'
               AND m.mrp_run_id = (SELECT authoritative_run_id FROM mrp_planning_control)",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(messages, [(day(3), day(2), wire)], "{convert:?}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firming_leaves_out_the_hours_of_an_old_past_due_lot(pool: PgPool) -> Result<()> {
    let (f, ..) = cross_subsidiary_route(&pool).await?;
    plan_sale(&f, 16, 16, 7).await?;
    let options = RunOptions {
        run_type: RunType::Authoritative,
        ..simulation(options())
    };
    let mut handle = wamn_mrp::test_util::admit(&pool, &options).await?;
    let data = wamn_mrp::test_util::extract_for_run(&pool, &handle).await?;
    let mut result = plan(&data.snapshot)?;
    // An older version stored hours for such a lot, which overlap the hours of other lots.
    result.planned_orders[0].past_due = true;
    wamn_mrp::test_util::persist(&pool, &handle, &result).await?;
    wamn_mrp::test_util::publish(&pool, &mut handle).await?;
    let id: Uuid = sqlx::query_scalar(
        "SELECT p.id FROM mrp_planned_order p
         JOIN mrp_planned_order_load l ON l.planned_order_id = p.id WHERE p.past_due LIMIT 1",
    )
    .fetch_one(&pool)
    .await?;
    wamn_mrp::firm_planned_order(&pool, id).await?;
    let copied: i64 = sqlx::query_scalar("SELECT count(*) FROM mrp_firm_planned_order_load")
        .fetch_one(&pool)
        .await?;
    assert_eq!(copied, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejects_wrong_operation_seconds_even_with_matching_daily_totals(
    pool: PgPool,
) -> Result<()> {
    capacity_sale(&pool).await?;
    let (handle, mut result) = plan_for_validation(&pool).await?;
    let row = result
        .planned_order_loads
        .iter_mut()
        .find(|r| r.load_s > 1)
        .context("missing multi-second operation day")?;
    row.load_s -= 1;
    result
        .capacity_loads
        .iter_mut()
        .find(|r| r.work_center_id == row.work_center_id && r.load_date == row.load_date)
        .context("missing daily total")?
        .load_s -= 1;
    assert!(
        wamn_mrp::test_util::persist(&pool, &handle, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejects_load_before_release_with_matching_totals(pool: PgPool) -> Result<()> {
    capacity_sale(&pool).await?;
    let (handle, mut result) = plan_for_validation(&pool).await?;
    let id = result
        .planned_order_loads
        .first()
        .context("missing load")?
        .planned_order_id;
    let order = result
        .planned_orders
        .iter_mut()
        .find(|o| o.id == id)
        .context("missing loaded lot")?;
    order.release_date = order.receipt_date;
    assert!(
        wamn_mrp::test_util::persist(&pool, &handle, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejects_load_on_receipt_date_with_matching_totals(pool: PgPool) -> Result<()> {
    capacity_sale(&pool).await?;
    let (handle, mut result) = plan_for_validation(&pool).await?;
    let id = result
        .planned_order_loads
        .first()
        .context("missing load")?
        .planned_order_id;
    let order = result
        .planned_orders
        .iter_mut()
        .find(|o| o.id == id)
        .context("missing loaded lot")?;
    order.receipt_date = result
        .planned_order_loads
        .iter()
        .filter(|load| load.planned_order_id == order.id)
        .map(|load| load.load_date)
        .max()
        .context("missing load for planned order")?;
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
         SELECT o.bom_revision_id,20,'paint',w.id,o.type_id,o.status_id,7 FROM bom_operation o CROSS JOIN work_center w WHERE w.number='PAINT';
         -- A lot that is late has no hours to check.
         UPDATE sales_order_line SET requested_at = requested_at + interval '7 days', promised_at = promised_at + interval '7 days';"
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

async fn plan_lots(f: &Fixture, qty: i32, limit: i32, setup: i32) -> Result<Uuid> {
    sqlx::query("UPDATE bom_operation SET run_rate=1,setup_time=$1")
        .bind(setup)
        .execute(&f.pool)
        .await?;
    plan_sale(f, qty, limit, 2).await
}

async fn plan_sale(f: &Fixture, qty: i32, limit: i32, due: i32) -> Result<Uuid> {
    let pool = &f.pool;
    sqlx::raw_sql(
        "UPDATE system_setting SET capacity_limit_pct=100;
         UPDATE calendar SET workday_mask=31;",
    )
    .execute(pool)
    .await?;
    let item = sqlx::query_scalar("UPDATE item_source SET max_order_qty=$1 RETURNING item_id")
        .bind(limit)
        .fetch_one(pool)
        .await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, qty, 0, due)
        .await?;
    let opts = RunOptions {
        run_type: RunType::Authoritative,
        ..simulation(options())
    };
    Ok(run(pool, &opts).await?.run_id)
}

async fn firm_run(pool: &PgPool, first: Uuid) -> Result<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id=$1 ORDER BY receipt_date",
    )
    .bind(first)
    .fetch_all(pool)
    .await?;
    let mut firms = Vec::new();
    for id in ids {
        firms.push(wamn_mrp::firm_planned_order(pool, id).await?.id);
    }
    Ok(firms)
}

async fn firm_lots(pool: &PgPool, qty: i32, limit: i32, setup: i32) -> Result<Vec<Uuid>> {
    let (f, _) = route(pool).await?;
    firm_run(pool, plan_lots(&f, qty, limit, setup).await?).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_five_firm_then_converted_lots_cover_the_sale(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let first = plan_lots(&f, 80, 16, 0).await?;
    let result = wamn_mrp::persist::load_run(&pool, first).await?;
    let mut dates: Vec<_> = result
        .planned_orders
        .iter()
        .map(|o| o.available_date)
        .collect();
    dates.sort();
    assert_eq!(dates, [1, 2, 3, 4, 7].map(day));
    assert_eq!(
        result
            .actions
            .iter()
            .filter(|m| m.action_type == mrp_core::ActionType::CapacityDelay)
            .count(),
        3
    );
    assert!(result.planned_orders.iter().all(|o| !o.past_due));
    let firms = firm_run(&pool, first).await?;
    for convert in [false, true] {
        if convert {
            for id in &firms {
                wamn_mrp::convert_firm_planned_order(&pool, *id).await?;
            }
        }
        let rerun = run(
            &pool,
            &RunOptions {
                run_type: RunType::Authoritative,
                ..simulation(options())
            },
        )
        .await?;
        assert_eq!(rerun.counts.planned_orders, 0);
        let days: Vec<chrono::NaiveDate> = sqlx::query_scalar(
            "SELECT load_date FROM mrp_capacity_load WHERE mrp_run_id=$1 AND existing_s=57600 AND load_s=existing_s ORDER BY 1"
        ).bind(rerun.run_id).fetch_all(&pool).await?;
        assert_eq!(days, [0, 1, 2, 3, 4].map(day));
    }
    Ok(())
}

async fn hours(pool: &PgPool) -> Result<mrp_core::CapacityInput> {
    extract(pool, &options())
        .await?
        .snapshot
        .capacity
        .context("missing capacity")
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_21_keep_latest_stored_days_after_progress(pool: PgPool) -> Result<()> {
    let firms = firm_lots(&pool, 10, 10, 28800).await?;
    sqlx::query("UPDATE shift_calendar_window SET end_time='14:00'")
        .execute(&pool)
        .await?;
    let firm = hours(&pool).await?.stored_operations;
    assert_eq!(firm.len(), 1);
    assert_eq!(firm[0].days, [(day(0), 7200), (day(1), 57600)].into());
    wamn_mrp::convert_firm_planned_order(&pool, firms[0]).await?;
    sqlx::query("UPDATE work_order SET planned_start_at=planned_start_at + interval '7 hours'")
        .execute(&pool)
        .await?;
    assert_eq!(hours(&pool).await?.stored_operations, firm);
    sqlx::raw_sql(
        "UPDATE work_order SET built_quantity=6;
         INSERT INTO production_execution (number,site_location_id) SELECT 'exec',site_location_id FROM work_order;
         INSERT INTO production_execution_operation
           (production_execution_id,line_number,number,work_order_operation_id,work_center_id,completed_quantity,started_at)
         SELECT e.id,n,'op-'||n,o.id,o.work_center_id,qty,'2026-01-04'
         FROM production_execution e CROSS JOIN work_order_operation o CROSS JOIN (VALUES(1,3),(2,5)) x(n,qty);"
    ).execute(&pool).await?;
    let started = hours(&pool).await?;
    assert!(started.existing_orders.is_empty());
    assert_eq!(started.stored_operations[0].days, [(day(1), 7200)].into());
    sqlx::query("UPDATE work_order SET built_quantity=10")
        .execute(&pool)
        .await?;
    assert!(hours(&pool).await?.stored_operations.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_21_edits_reconstruct_the_converted_job(pool: PgPool) -> Result<()> {
    let firms = firm_lots(&pool, 10, 10, 0).await?;
    wamn_mrp::convert_firm_planned_order(&pool, firms[0]).await?;
    for (sql, date, seconds) in [
        ("UPDATE work_order SET quantity=11, start_qty=11", 2, 36000),
        (
            "UPDATE work_order SET quantity=10, start_qty=10, planned_end_at=planned_end_at + interval '1 day'",
            3,
            36000,
        ),
        (
            "UPDATE work_order SET planned_end_at=required_completion_at, planned_start_at=planned_start_at - interval '1 day'",
            2,
            36000,
        ),
        (
            "UPDATE work_order SET planned_start_at=issued_at; UPDATE work_order_operation SET run_rate=2",
            2,
            18000,
        ),
        (
            "UPDATE work_order_operation SET run_rate=1,planned_start_at=planned_start_at - interval '1 day'",
            2,
            36000,
        ),
        (
            "UPDATE work_order_operation SET planned_start_at=planned_start_at + interval '1 day',bom_operation_id=NULL",
            2,
            36000,
        ),
    ] {
        sqlx::raw_sql(sql).execute(&pool).await?;
        let input = hours(&pool).await?;
        assert!(input.stored_operations.is_empty(), "{sql}");
        assert_eq!(input.existing_orders.len(), 1, "{sql}");
        let job = &input.existing_orders[0];
        assert_eq!(job.receipt_date, day(date));
        assert_eq!(job.operations[0].remaining_s, seconds);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn running_step_uses_base_units_once_and_only_idle_work_needs_setup(
    pool: PgPool,
) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let item = sqlx::query_scalar("SELECT id FROM item")
        .fetch_one(&pool)
        .await?;
    f.work_order("job", item, 12, 0, 1, 3).await?;
    sqlx::query(
        "UPDATE work_order_operation SET quantity=1, uom_id=$1, run_rate=1, setup_time=0.5",
    )
    .bind(f.case)
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        "INSERT INTO production_execution (number,site_location_id) SELECT 'exec',site_location_id FROM work_order;
         INSERT INTO production_execution_operation
           (production_execution_id,line_number,number,work_order_operation_id,work_center_id,started_at)
         SELECT e.id,n,'op-'||n,o.id,o.work_center_id,'2026-01-05'
         FROM production_execution e CROSS JOIN work_order_operation o CROSS JOIN generate_series(1,2) n;"
    ).execute(&pool).await?;
    for (sql, seconds) in [
        ("UPDATE work_order SET planned_end_at=NULL", 3600),
        (
            "UPDATE production_execution SET ended_at='2026-01-05'",
            3601,
        ),
        ("UPDATE work_order SET built_quantity=3", 2700),
        (
            "UPDATE production_execution_operation SET completed_quantity=0.375",
            900,
        ),
    ] {
        sqlx::query(sql).execute(&pool).await?;
        let input = hours(&pool).await?;
        assert_eq!(input.existing_orders.len(), 1);
        assert_eq!(input.existing_orders[0].operations[0].remaining_s, seconds);
    }
    sqlx::query("UPDATE work_order SET required_completion_at=NULL")
        .execute(&pool)
        .await?;
    let data = extract(&pool, &options()).await?;
    assert!(data.warnings.iter().any(|w| w.contains("1 order")));
    assert!(
        data.snapshot
            .capacity
            .context("missing capacity")?
            .existing_orders
            .is_empty()
    );
    Ok(())
}

async fn cross_subsidiary_route(pool: &PgPool) -> Result<(Fixture, Fixture, Bom, Uuid)> {
    let (f, bom) = route(pool).await?;
    let other = Fixture::named(pool.clone(), "other").await?;
    let remote = other.site.work_center;
    sqlx::query("INSERT INTO work_center_shift_calendar SELECT $1,id FROM shift_calendar")
        .bind(remote)
        .execute(pool)
        .await?;
    let first: Uuid = sqlx::query_scalar(
        "INSERT INTO bom_operation (bom_revision_id,line_number,number,work_center_id,type_id,status_id)
         SELECT bom_revision_id,5,'first',$1,type_id,status_id FROM bom_operation RETURNING id"
    ).bind(remote).fetch_one(pool).await?;
    sqlx::query("UPDATE bom_operation SET run_rate=1,setup_time=0")
        .execute(pool)
        .await?;
    Ok((f, other, bom, first))
}

#[sqlx::test(migrations = "../../migrations")]
async fn scoped_non_replenishing_route_excludes_remote_work(pool: PgPool) -> Result<()> {
    let (f, other, _, _) = cross_subsidiary_route(&pool).await?;
    other
        .work_order("private", other.item("part").await?, 16, 0, 3, 4)
        .await?;
    sqlx::query("DELETE FROM work_center_shift_calendar WHERE work_center_id=$1")
        .bind(other.site.work_center)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate=1")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_planning_policy SET planning_method='none' WHERE site_location_id=$1")
        .bind(f.site.id)
        .execute(&pool)
        .await?;
    let mut opts = options();
    opts.scope_subsidiary_id = Some(f.site.subsidiary);
    let data = extract(&pool, &opts).await?;
    assert!(data.warnings.is_empty(), "{:?}", data.warnings);
    let input = data.snapshot.capacity.context("missing capacity")?;
    assert!(input.routes.is_empty());
    assert!(input.existing_orders.is_empty());
    assert_eq!(input.work_centers.len(), 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scoped_unrated_route_excludes_remote_work(pool: PgPool) -> Result<()> {
    let (f, other, bom, _) = cross_subsidiary_route(&pool).await?;
    other
        .work_order("private", other.item("part").await?, 16, 0, 3, 4)
        .await?;
    // The remote step has a rate, but the local step does not.
    sqlx::query("UPDATE bom_operation SET run_rate=NULL WHERE id=$1")
        .bind(bom.operation)
        .execute(&pool)
        .await?;
    let mut opts = options();
    opts.scope_subsidiary_id = Some(f.site.subsidiary);
    let data = extract(&pool, &opts).await?;
    assert_eq!(data.warnings.len(), 1);
    assert!(
        data.warnings[0].contains("1 route and 0 orders"),
        "{:?}",
        data.warnings
    );
    let input = data.snapshot.capacity.context("missing capacity")?;
    assert!(input.routes.is_empty());
    assert_eq!(input.work_centers.len(), 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_15_scoped_run_keeps_remote_operation_and_existing_hours(pool: PgPool) -> Result<()> {
    let (f, mut other, bom, first) = cross_subsidiary_route(&pool).await?;
    let remote = other.site.work_center;
    sqlx::query("UPDATE item_source SET lead_time_days=1")
        .execute(&pool)
        .await?;
    let full = wamn_mrp::persist::load_run(&pool, plan_sale(&f, 16, 16, 7).await?).await?;
    assert_eq!(full.planned_orders[0].release_date, day(3));
    let mut scoped = options();
    scoped.scope_subsidiary_id = Some(f.site.subsidiary);
    scoped.plan_capacity = Some(false);
    let snapshot = extract(&pool, &scoped).await?.snapshot;
    assert_ne!(
        snapshot.sources[0].lead_time_days, 2,
        "fixed lead masks a missing duration estimate"
    );
    assert_eq!(
        snapshot.sources[0].lead_time_per_unit_days,
        Some(Decimal::new(125, 3))
    );
    let off = plan(&snapshot)?;
    assert_eq!(off.planned_orders[0].release_date, day(3));
    assert!(off.planned_order_loads.is_empty());

    scoped.plan_capacity = Some(true);
    for (busy, release) in [(false, day(3)), (true, day(2))] {
        if busy {
            // The other site's receipt of the same item cannot cover our sale.
            let item = sqlx::query_scalar("SELECT item_id FROM item_source")
                .fetch_one(&pool)
                .await?;
            other.uom = f.uom;
            other.policy(item, Default::default()).await?;
            other.work_order("busy", item, 16, 0, 3, 4).await?;
            sqlx::query("UPDATE work_order_operation SET run_rate=1")
                .execute(&pool)
                .await?;
        }
        let id = run(&pool, &simulation(scoped.clone())).await?.run_id;
        let result = wamn_mrp::persist::load_run(&pool, id).await?;
        assert_eq!(result.planned_orders.len(), 1);
        let order = &result.planned_orders[0];
        assert_eq!((order.release_date, order.receipt_date), (release, day(7)));
        assert_eq!(result.planned_order_loads.len(), 2);
        for (op, center, date) in [
            (first, remote, release),
            (bom.operation, f.site.work_center, day(4)),
        ] {
            assert!(
                result
                    .planned_order_loads
                    .iter()
                    .any(|row| row.bom_operation_id.0 == op.to_string()
                        && row.work_center_id.0 == center.to_string()
                        && row.load_date == date
                        && row.load_s == 57600)
            );
        }
        if busy {
            assert!(result.capacity_loads.iter().any(|row| row.work_center_id.0
                == remote.to_string()
                && row.load_date == day(3)
                && row.existing_s == 57600
                && row.capacity_s == 57600));
            assert!(!sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT FROM mrp_supply WHERE mrp_run_id=$1 AND work_order_id IS NOT NULL)"
            ).bind(id).fetch_one(&pool).await?);
        } else {
            assert_eq!(result.planned_order_loads, full.planned_order_loads);
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_route_center_names_operation_and_center(pool: PgPool) -> Result<()> {
    let (_, bom) = route(&pool).await?;
    // Simulate a dangling reference in this test's isolated catalog.
    sqlx::query("ALTER TABLE bom_operation DROP CONSTRAINT bom_operation_work_center_id_fkey")
        .execute(&pool)
        .await?;
    let missing: Uuid = sqlx::query_scalar(
        "UPDATE bom_operation SET number='cut', work_center_id=uuidv7() RETURNING work_center_id",
    )
    .fetch_one(&pool)
    .await?;
    let message = extract(&pool, &options())
        .await
        .err()
        .context("missing work center accepted")?
        .to_string();
    assert!(message.contains("cut"), "{message}");
    assert!(message.contains(&bom.operation.to_string()), "{message}");
    assert!(message.contains(&missing.to_string()), "{message}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scoped_run_counts_other_sites_open_work_on_its_center(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let mut other = Fixture::named(pool.clone(), "other").await?;
    let item = other.item("gear").await?;
    other.work_order("private", item, 3, 0, 1, 3).await?;
    other.site.work_center = f.site.work_center;
    other.work_order("shared", item, 2, 0, 1, 3).await?;
    other.work_order("finished", item, 2, 2, 1, 3).await?;
    for status in ["closed", "cancelled"] {
        other.order_status = status;
        other.work_order(status, item, 3, 0, 1, 3).await?;
    }
    sqlx::query("UPDATE work_order_operation SET run_rate=1")
        .execute(&pool)
        .await?;
    let mut opts = options();
    opts.scope_subsidiary_id = Some(f.site.subsidiary);
    let data = extract(&pool, &opts).await?;
    let loads = plan(&data.snapshot)?.capacity_loads;
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0].existing_s, 7200);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_steps_warn_once_but_closed_steps_are_finished(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let item = sqlx::query_scalar("SELECT id FROM item")
        .fetch_one(&pool)
        .await?;
    let job = f.work_order("empty", item, 2, 0, 1, 3).await?;
    sqlx::query("DELETE FROM work_order_operation WHERE work_order_id=$1")
        .bind(job.id)
        .execute(&pool)
        .await?;
    let mut done = f.clone();
    done.operation_status = "closed";
    done.work_order("finished", item, 2, 0, 1, 3).await?;
    let data = extract(&pool, &options()).await?;
    assert_eq!(data.warnings.len(), 1);
    assert!(data.warnings[0].contains("1 order"));
    assert!(
        data.snapshot
            .capacity
            .context("missing capacity")?
            .existing_orders
            .is_empty()
    );
    Ok(())
}

async fn two_step_route(pool: &PgPool) -> Result<Fixture> {
    let (f, _) = route(pool).await?;
    sqlx::query(
        "INSERT INTO bom_operation (bom_revision_id,line_number,number,work_center_id,type_id,status_id)
         SELECT bom_revision_id,20,'paint',work_center_id,type_id,status_id FROM bom_operation"
    ).execute(pool).await?;
    Ok(f)
}

async fn two_step_firm(pool: &PgPool) -> Result<Uuid> {
    let f = two_step_route(pool).await?;
    let run = plan_lots(&f, 16, 16, 0).await?;
    Ok(firm_run(pool, run).await?[0])
}

#[sqlx::test(migrations = "../../migrations")]
async fn live_bom_reversal_preserves_converted_bookings(pool: PgPool) -> Result<()> {
    let firm = two_step_firm(&pool).await?;
    wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
    sqlx::query("UPDATE bom_operation SET line_number=30 WHERE line_number=10")
        .execute(&pool)
        .await?;
    let input = hours(&pool).await?;
    assert!(input.existing_orders.is_empty());
    assert_eq!(input.stored_operations[0].days, [(day(0), 57600)].into());
    assert_eq!(input.stored_operations[1].days, [(day(1), 57600)].into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn same_center_bookings_must_match_seconds_per_operation(pool: PgPool) -> Result<()> {
    let f = two_step_route(&pool).await?;
    sqlx::query(
        "UPDATE bom_operation SET run_rate=1,setup_time=CASE WHEN line_number=10 THEN 3600 ELSE 0 END"
    ).execute(&pool).await?;
    let firm = firm_run(&pool, plan_sale(&f, 1, 1, 2).await?).await?[0];
    wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
    sqlx::query("UPDATE bom_operation SET line_number=30 WHERE line_number=10")
        .execute(&pool)
        .await?;
    let input = hours(&pool).await?;
    assert_eq!(input.stored_operations.len(), 2);
    assert_eq!(input.stored_operations[0].days, [(day(1), 7200)].into());
    assert_eq!(input.stored_operations[1].days, [(day(1), 3600)].into());
    sqlx::query("UPDATE work_order_operation SET setup_time=3600-setup_time")
        .execute(&pool)
        .await?;
    assert!(hours(&pool).await?.stored_operations.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn reversed_route_cannot_reuse_contradictory_days(pool: PgPool) -> Result<()> {
    let firm = two_step_firm(&pool).await?;
    sqlx::query("UPDATE bom_operation SET line_number=30 WHERE line_number=10")
        .execute(&pool)
        .await?;
    wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
    let input = hours(&pool).await?;
    assert!(input.stored_operations.is_empty());
    assert_eq!(input.existing_orders[0].operations.len(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn renumbering_preserves_relative_operation_sequence(pool: PgPool) -> Result<()> {
    let firm = two_step_firm(&pool).await?;
    wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
    sqlx::query("UPDATE bom_operation SET line_number=line_number*10")
        .execute(&pool)
        .await?;
    let input = hours(&pool).await?;
    assert_eq!(input.stored_operations.len(), 2);
    assert!(input.existing_orders.is_empty());
    sqlx::query("UPDATE work_order_operation SET line_number=30 WHERE line_number=10")
        .execute(&pool)
        .await?;
    assert!(hours(&pool).await?.stored_operations.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scoped_reconstruction_respects_stored_hours_at_other_center(pool: PgPool) -> Result<()> {
    let (f, other, _, _) = cross_subsidiary_route(&pool).await?;
    // Reserve Thursday at the other center and Friday at the selected center.
    let firm = firm_run(&pool, plan_sale(&f, 16, 16, 7).await?).await?[0];

    // The job due Friday needs the same centers in reverse order.
    let job = other
        .work_order("shared", other.item("part").await?, 16, 0, 0, 4)
        .await?;
    add_shared_step(&f, job.operation).await?;
    let mut scoped = options();
    scoped.scope_subsidiary_id = Some(f.site.subsidiary);
    for converted in [false, true] {
        if converted {
            wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
        }
        let data = extract(&pool, &scoped).await?;
        let loads = plan(&data.snapshot)?.capacity_loads;
        let local: Vec<_> = loads
            .iter()
            .filter(|l| l.work_center_id.0 == f.site.work_center.to_string())
            .map(|l| (l.load_date, l.existing_s))
            .collect();
        assert_eq!(local, [(day(1), 57600), (day(4), 57600)]);
    }
    Ok(())
}

async fn add_shared_step(f: &Fixture, operation: Uuid) -> Result<()> {
    sqlx::query("UPDATE work_order_operation SET line_number=20, run_rate=1 WHERE id=$1")
        .bind(operation)
        .execute(&f.pool)
        .await?;
    sqlx::query(
        "INSERT INTO work_order_operation (work_order_id,line_number,number,work_center_id,quantity,uom_id,type_id,status_id,run_rate)
         SELECT work_order_id,10,'shared-step',$1,quantity,uom_id,type_id,status_id,1 FROM work_order_operation WHERE id=$2"
    ).bind(f.site.work_center).bind(operation).execute(&f.pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scoped_run_keeps_private_step_after_shared_work(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let other = Fixture::named(pool.clone(), "other").await?;
    let item = other.item("gear").await?;
    let job = other.work_order("shared", item, 16, 0, 0, 2).await?;
    other.work_order("unrated", item, 1, 0, 0, 2).await?;
    add_shared_step(&f, job.operation).await?;
    sqlx::query("INSERT INTO work_center_shift_calendar SELECT $1,id FROM shift_calendar")
        .bind(other.site.work_center)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE system_setting SET capacity_limit_pct=100")
        .execute(&pool)
        .await?;
    let mut opts = options();
    opts.scope_subsidiary_id = Some(f.site.subsidiary);
    let data = extract(&pool, &opts).await?;
    assert!(data.warnings.is_empty(), "{:?}", data.warnings);
    let loads = plan(&data.snapshot)?.capacity_loads;
    let load = loads
        .iter()
        .find(|l| l.work_center_id.0 == f.site.work_center.to_string())
        .context("no shared load")?;
    assert_eq!((load.load_date, load.existing_s), (day(0), 57600));
    assert_eq!(
        center(&data.snapshot, other.site.work_center)?
            .on(day(1))
            .bucket_s,
        57600
    );
    sqlx::query("DELETE FROM work_center_shift_calendar WHERE work_center_id=$1")
        .bind(other.site.work_center)
        .execute(&pool)
        .await?;
    assert!(
        extract(&pool, &opts)
            .await
            .is_err_and(|e| e.is_zero_capacity())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn incompatible_units_cannot_hide_behind_zero_remaining(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let item = sqlx::query_scalar("SELECT id FROM item")
        .fetch_one(&pool)
        .await?;
    f.work_order("job", item, 1, 1, 1, 2).await?;
    let other = Fixture::named(pool.clone(), "other").await?;
    sqlx::query("UPDATE work_order_operation SET uom_id=$1,run_rate=1")
        .bind(other.uom)
        .execute(&pool)
        .await?;
    assert!(
        extract(&pool, &options())
            .await
            .is_err_and(|e| e.is_invalid_duration())
    );
    sqlx::query("UPDATE work_order_operation SET uom_id=$1")
        .bind(f.uom)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE work_order SET uom_id=$1")
        .bind(other.uom)
        .execute(&pool)
        .await?;
    assert!(
        extract(&pool, &options())
            .await
            .is_err_and(|e| e.is_invalid_duration())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn distant_work_uses_the_week_after_the_forward_search(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    let item = sqlx::query_scalar("SELECT id FROM item")
        .fetch_one(&pool)
        .await?;
    f.work_order("distant", item, 1, 0, 2099, 2101).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate=1")
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO shift_calendar_exception (id,shift_calendar_id,start_at,end_at,available)
                 SELECT uuidv7(),id,$1,'infinity',false FROM shift_calendar",
    )
    .bind(at(2000))
    .execute(&pool)
    .await?;
    let data = extract(&pool, &options()).await?;
    let c = center(&data.snapshot, f.site.work_center)?;
    assert_eq!(c.on(day(2100)).bucket_s, c.weekly[0].bucket_s);
    assert!(
        c.dates
            .keys()
            .all(|d| *d <= data.snapshot.calc_horizon_date + Days::new(1830))
    );
    assert_eq!(plan(&data.snapshot)?.capacity_loads[0].load_date, day(2100));
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum HorizonCase {
    Stocked,
    Purchase,
    Refill,
}

async fn closed_station(pool: &PgPool) -> Result<(Fixture, Bom, Uuid)> {
    let (f, bom) = route(pool).await?;
    sqlx::raw_sql(
        "UPDATE system_setting SET capacity_limit_pct=100;
         UPDATE calendar SET workday_mask=31;
         UPDATE bom_operation SET run_rate=1, setup_time=0;
         INSERT INTO shift_calendar_exception (id,shift_calendar_id,start_at,end_at,available)
         SELECT uuidv7(),id,'2026-01-05 00:00+00','2026-01-08 00:00+00',false FROM shift_calendar;",
    )
    .execute(pool)
    .await?;
    let item = sqlx::query_scalar("UPDATE item_source SET lead_time_days=1 RETURNING item_id")
        .fetch_one(pool)
        .await?;
    Ok((f, bom, item))
}

fn short_run(capacity: bool) -> RunOptions {
    RunOptions {
        run_type: RunType::Authoritative,
        ..simulation(ExtractOptions {
            display_horizon_days: 1,
            plan_capacity: Some(capacity),
            ..options()
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum HorizonPolicy {
    Grouped,
    Foq,
    SeparateL4l,
}

async fn assembly_policy(pool: &PgPool, policy: HorizonPolicy) -> Result<()> {
    let update = match policy {
        HorizonPolicy::Grouped => return Ok(()),
        HorizonPolicy::Foq => {
            "UPDATE item_planning_policy SET lot_sizing_rule='foq', fixed_order_qty=16"
        }
        HorizonPolicy::SeparateL4l => "UPDATE item_planning_policy SET combine_days=0",
    };
    sqlx::query(update).execute(pool).await?;
    Ok(())
}

async fn replan_commitment(
    pool: PgPool,
    case: HorizonCase,
    capacity: bool,
    policy: HorizonPolicy,
) -> Result<()> {
    let (f, bom, item) = closed_station(&pool).await?;
    assembly_policy(&pool, policy).await?;
    let component = if matches!(case, HorizonCase::Refill) {
        sqlx::query("UPDATE item_planning_policy SET safety_stock_qty=16")
            .execute(&pool)
            .await?;
        None
    } else {
        let part = f.item("part").await?;
        f.buy(part, 0).await?;
        f.component(bom, 1, part, 1, 100).await?;
        if matches!(case, HorizonCase::Stocked) {
            f.stock("stock", part, 16).await?;
        }
        f.sales_line(f.sales_order("sale").await?, 1, item, 16, 0, 1)
            .await?;
        Some(ExtKey(part.to_string()))
    };
    let opts = short_run(capacity);
    let first = run(&pool, &opts).await?.run_id;
    let result = wamn_mrp::persist::load_run(&pool, first).await?;
    let order = result
        .planned_orders
        .iter()
        .find(|o| o.order_type == mrp_core::OrderType::Work)
        .context("missing assembly")?;
    assert_eq!(order.quantity, Decimal::from(16));
    // The station opens on day 3. The lot is late, so its parts are due on day 0.
    let ready = if capacity { 4 } else { 1 };
    assert_eq!(
        (order.release_date, order.available_date),
        (day(0), day(ready))
    );
    assert_eq!(
        result.planned_orders.len(),
        1 + usize::from(matches!(case, HorizonCase::Purchase))
    );
    if matches!(case, HorizonCase::Purchase) {
        let purchase = result
            .planned_orders
            .iter()
            .find(|o| o.order_type == mrp_core::OrderType::Purchase)
            .context("missing purchase")?;
        assert_eq!(Some(&purchase.node.item_id), component.as_ref());
        assert_eq!(purchase.quantity, Decimal::from(16));
        assert_eq!(
            [
                purchase.release_date,
                purchase.receipt_date,
                purchase.available_date
            ],
            [day(0); 3]
        );
    }
    let firms = firm_run(&pool, first).await?;
    for converted in [false, true] {
        if converted {
            for id in &firms {
                wamn_mrp::convert_firm_planned_order(&pool, *id).await?;
            }
        }
        let snapshot = extract(&pool, &opts.extract).await?.snapshot;
        assert_eq!(snapshot.calc_horizon_date, day(2));
        let again = plan(&snapshot)?;
        assert!(
            again.planned_orders.is_empty(),
            "{case:?}, converted {converted}"
        );
        if let Some(part) = &component {
            let sale = again
                .requirements
                .iter()
                .find(|r| r.node.item_id != *part)
                .context("missing sale")?;
            assert_eq!(sale.projected_coverage_date, Some(day(ready)));
            let input = again
                .requirements
                .iter()
                .find(|r| &r.node.item_id == part)
                .context("missing component")?;
            assert_eq!(
                (input.need_date, input.covered_on_time_qty),
                (day(0), Decimal::from(16))
            );
        }
        if capacity {
            assert_eq!(again.capacity_loads.len(), 1);
            let load = &again.capacity_loads[0];
            assert_eq!(
                (load.load_date, load.existing_s, load.load_s),
                (day(3), 57600, 57600)
            );
        } else {
            assert!(again.capacity_loads.is_empty());
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_horizon_stocked(pool: PgPool) -> Result<()> {
    replan_commitment(pool, HorizonCase::Stocked, true, HorizonPolicy::Grouped).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_11_horizon_purchase(pool: PgPool) -> Result<()> {
    replan_commitment(pool, HorizonCase::Purchase, true, HorizonPolicy::Grouped).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_horizon_refill(pool: PgPool) -> Result<()> {
    replan_commitment(pool, HorizonCase::Refill, true, HorizonPolicy::Grouped).await
}

async fn distant_job(pool: PgPool, capacity: bool, policy: HorizonPolicy) -> Result<()> {
    let (f, bom, item) = closed_station(&pool).await?;
    assembly_policy(&pool, policy).await?;
    let part = f.item("part").await?;
    f.buy(part, 0).await?;
    f.component(bom, 1, part, 1, 100).await?;
    f.stock("stock", part, 16).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 16, 0, 1)
        .await?;
    let later = f.work_order("later", item, 16, 0, 365, 366).await?;
    let snapshot = extract(&pool, &short_run(capacity).extract).await?.snapshot;
    let job = mrp_core::EnabledSupply::WorkOrder(ExtKey(later.id.to_string()));
    assert_eq!(snapshot.retained_orders.contains(&job), capacity);
    let receipt = snapshot
        .supplies
        .iter()
        .find(|r| r.dependent_order().as_ref() == Some(&job))
        .context("missing work order")?;
    assert_eq!(
        (receipt.remaining_qty, receipt.available_date),
        (Decimal::from(16), Some(day(366)))
    );
    let result = plan(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    let supply = mrp_core::SupplyRef::External {
        supply_type: receipt.supply_type,
        id: receipt.id.clone(),
    };
    let need = result
        .requirement(&mrp_core::DemandRef::SalesOrderLine(ExtKey(
            sale.to_string(),
        )))
        .context("missing sale")?;
    assert_eq!(need.projected_coverage_date, Some(day(366)));
    assert!(result.peggings.iter().any(|p| p.requirement_id == need.id
        && p.supply == supply
        && p.pegged_qty == Decimal::from(16)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_13_horizon_distant_job_covers_sale(pool: PgPool) -> Result<()> {
    distant_job(pool, true, HorizonPolicy::Grouped).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_horizon_stocked_off(pool: PgPool) -> Result<()> {
    replan_commitment(pool, HorizonCase::Stocked, false, HorizonPolicy::Grouped).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_horizon_purchase_off(pool: PgPool) -> Result<()> {
    replan_commitment(pool, HorizonCase::Purchase, false, HorizonPolicy::Grouped).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_horizon_refill_off(pool: PgPool) -> Result<()> {
    replan_commitment(pool, HorizonCase::Refill, false, HorizonPolicy::Grouped).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_horizon_foq_stocked(pool: PgPool) -> Result<()> {
    replan_commitment(pool, HorizonCase::Stocked, true, HorizonPolicy::Foq).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_horizon_foq_purchase(pool: PgPool) -> Result<()> {
    replan_commitment(pool, HorizonCase::Purchase, true, HorizonPolicy::Foq).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_horizon_separate_l4l_stocked(pool: PgPool) -> Result<()> {
    replan_commitment(pool, HorizonCase::Stocked, true, HorizonPolicy::SeparateL4l).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_horizon_separate_l4l_purchase(pool: PgPool) -> Result<()> {
    replan_commitment(
        pool,
        HorizonCase::Purchase,
        true,
        HorizonPolicy::SeparateL4l,
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_11_horizon_foq_distant_job(pool: PgPool) -> Result<()> {
    distant_job(pool, true, HorizonPolicy::Foq).await
}

async fn one_day_buffer(pool: &PgPool) -> Result<()> {
    sqlx::query("UPDATE system_setting SET capacity_buffer_days=1")
        .execute(pool)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_buffer_foq_stocked(pool: PgPool) -> Result<()> {
    one_day_buffer(&pool).await?;
    replan_commitment(pool, HorizonCase::Stocked, true, HorizonPolicy::Foq).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_buffer_foq_purchase(pool: PgPool) -> Result<()> {
    one_day_buffer(&pool).await?;
    replan_commitment(pool, HorizonCase::Purchase, true, HorizonPolicy::Foq).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_buffer_separate_l4l_stocked(pool: PgPool) -> Result<()> {
    one_day_buffer(&pool).await?;
    replan_commitment(pool, HorizonCase::Stocked, true, HorizonPolicy::SeparateL4l).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_10_buffer_separate_l4l_purchase(pool: PgPool) -> Result<()> {
    one_day_buffer(&pool).await?;
    replan_commitment(
        pool,
        HorizonCase::Purchase,
        true,
        HorizonPolicy::SeparateL4l,
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_11_buffer_foq_distant_job(pool: PgPool) -> Result<()> {
    one_day_buffer(&pool).await?;
    distant_job(pool, true, HorizonPolicy::Foq).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_11_buffer_separate_l4l_distant_job(pool: PgPool) -> Result<()> {
    one_day_buffer(&pool).await?;
    distant_job(pool, true, HorizonPolicy::SeparateL4l).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_horizon_foq_stocked_off(pool: PgPool) -> Result<()> {
    replan_commitment(pool, HorizonCase::Stocked, false, HorizonPolicy::Foq).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_horizon_foq_purchase_off(pool: PgPool) -> Result<()> {
    replan_commitment(pool, HorizonCase::Purchase, false, HorizonPolicy::Foq).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_horizon_separate_l4l_stocked_off(pool: PgPool) -> Result<()> {
    replan_commitment(
        pool,
        HorizonCase::Stocked,
        false,
        HorizonPolicy::SeparateL4l,
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_horizon_separate_l4l_purchase_off(pool: PgPool) -> Result<()> {
    replan_commitment(
        pool,
        HorizonCase::Purchase,
        false,
        HorizonPolicy::SeparateL4l,
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_horizon_foq_distant_job_off(pool: PgPool) -> Result<()> {
    distant_job(pool, false, HorizonPolicy::Foq).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_horizon_separate_l4l_counts_purchase_beyond_horizon_off(
    pool: PgPool,
) -> Result<()> {
    let (f, _, item) = closed_station(&pool).await?;
    assembly_policy(&pool, HorizonPolicy::SeparateL4l).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 48, 0, 1)
        .await?;
    f.purchase_line(f.purchase_order("supply").await?, 1, item, 48, 0, 3)
        .await?;
    let snapshot = extract(&pool, &short_run(false).extract).await?.snapshot;
    assert_eq!(snapshot.calc_horizon_date, day(2));
    assert_eq!(snapshot.supplies[0].available_date, Some(day(3)));
    let result = plan(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements[0].projected_coverage_date, Some(day(3)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn separate_horizon_counts_all_open_purchases(pool: PgPool) -> Result<()> {
    let (f, _, item) = closed_station(&pool).await?;
    assembly_policy(&pool, HorizonPolicy::SeparateL4l).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 33, 0, 1)
        .await?;
    let po = f.purchase_order("supply").await?;
    f.purchase_line(po, 1, item, 16, 0, 1).await?;
    f.purchase_line(po, 2, item, 1, 0, 2).await?;
    f.purchase_line(po, 3, item, 8, 0, 7).await?;
    f.purchase_line(po, 4, item, 8, 0, 8).await?;
    let snapshot = extract(&pool, &short_run(true).extract).await?.snapshot;
    let result = plan(&snapshot)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements[0].projected_coverage_date, Some(day(8)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn separate_horizon_needs_share_only_the_unreserved_balance(pool: PgPool) -> Result<()> {
    use common::allocation::{Demand, Supply};

    let (f, _, item) = closed_station(&pool).await?;
    sqlx::query("UPDATE item_planning_policy SET lot_sizing_rule='poq', period_order_days=1, combine_days=0")
        .execute(&pool).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, item, 8, 0, 0).await?;
    f.sales_line(sale, 2, item, 10, 0, 1).await?;
    let reserved = f.sales_line(sale, 3, item, 4, 0, 7).await?;
    let po = f.purchase_order("supply").await?;
    f.purchase_line(po, 1, item, 2, 0, 2).await?;
    let late = f.purchase_line(po, 2, item, 16, 0, 4).await?;
    f.lock(
        f.allocation("reserved").await?,
        1,
        item,
        Supply::Purchase(late, None),
        Demand::Sales(reserved, None),
        4,
    )
    .await?;
    let snapshot = extract(&pool, &short_run(true).extract).await?.snapshot;
    let result = plan(&snapshot)?;
    let receipt = mrp_core::SupplyRef::External {
        supply_type: mrp_core::SupplyType::PurchaseOrderLine,
        id: ExtKey(late.to_string()),
    };
    let shared: Vec<_> = result
        .peggings
        .iter()
        .filter(|p| p.supply == receipt)
        .map(|p| (p.requirement_id, p.pegged_qty))
        .collect();
    assert_eq!(
        shared,
        [
            // The new lot covers four units of the first need.
            (result.requirements[0].id, Decimal::from(2)),
            (result.requirements[1].id, Decimal::from(10))
        ]
    );
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, Decimal::from(4));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_11_horizon_keeps_open_inputs_through_two_jobs(pool: PgPool) -> Result<()> {
    use common::allocation::{Demand, Supply};

    let (f, _, item) = closed_station(&pool).await?;
    let part = f.item("part").await?;
    let raw = f.item("raw").await?;
    f.buy(part, 0).await?;
    f.buy(raw, 0).await?;
    let assembly = f.work_order("assembly", item, 16, 0, 4, 7).await?;
    let supplier = f.work_order("supplier", part, 16, 0, 3, 4).await?;
    let line = f.work_order_input(assembly, 1, part, 16, 0, 100).await?;
    f.lock(
        f.allocation("part").await?,
        1,
        part,
        Supply::Work(supplier.id),
        Demand::WorkInput(line),
        16,
    )
    .await?;
    f.work_order_input(supplier, 1, raw, 16, 5, 100).await?;
    let data = extract(&pool, &short_run(true).extract).await?;
    let result = plan(&data.snapshot)?;
    assert_eq!(result.requirements.len(), 2);
    assert!(
        result
            .peggings
            .iter()
            .any(|peg| peg.pegging_type == mrp_core::PeggingType::Hard)
    );
    assert_eq!(result.planned_orders.len(), 1);
    let purchase = &result.planned_orders[0];
    assert_eq!(purchase.node.item_id, ExtKey(raw.to_string()));
    assert_eq!(
        (purchase.quantity, purchase.available_date),
        (Decimal::from(11), day(3))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_horizon_refill_counts_receipts_from_their_arrival(pool: PgPool) -> Result<()> {
    let (f, _, item) = closed_station(&pool).await?;
    sqlx::query("UPDATE system_setting SET open_order_tolerance_days=0")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_planning_policy SET safety_stock_qty=24, safety_stock_policy='hard'")
        .execute(&pool)
        .await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 8, 0, 0)
        .await?;
    let po = f.purchase_order("supply").await?;
    f.purchase_line(po, 1, item, 12, 0, 4).await?;
    f.purchase_line(po, 2, item, 4, 0, 7).await?;
    f.purchase_line(po, 3, item, 30, 0, 8).await?;
    let data = extract(&pool, &short_run(true).extract).await?;
    let result = plan(&data.snapshot)?;
    assert_eq!(result.requirements[0].projected_coverage_date, Some(day(7)));
    // Neither future receipt can reduce today's reserve or sale.
    let lots: Vec<_> = result
        .planned_orders
        .iter()
        .map(|o| (o.trigger_type, o.quantity))
        .collect();
    assert_eq!(
        lots,
        [
            (mrp_core::TriggerType::SafetyStockRefill, Decimal::from(24)),
            (mrp_core::TriggerType::SafetyStockRefill, Decimal::from(8))
        ]
    );
    let shortage = result
        .actions
        .iter()
        .find(|a| a.action_type == mrp_core::ActionType::Shortage)
        .context("missing hard floor shortage")?;
    assert_eq!(shortage.suggested_date, Some(day(7)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_11_horizon_reserved_output_keeps_its_inputs(pool: PgPool) -> Result<()> {
    use common::allocation::{Demand, Supply};

    let (f, _, item) = closed_station(&pool).await?;
    let part = f.item("part").await?;
    f.buy(part, 0).await?;
    let job = f.work_order("assembly", item, 16, 0, 3, 4).await?;
    f.work_order_input(job, 1, part, 16, 0, 100).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 16, 0, 7)
        .await?;
    f.lock(
        f.allocation("reserved").await?,
        1,
        item,
        Supply::Work(job.id),
        Demand::Sales(sale, None),
        16,
    )
    .await?;
    let data = extract(&pool, &short_run(true).extract).await?;
    assert_eq!(data.snapshot.supplies[0].withheld_qty, Decimal::from(16));
    let result = plan(&data.snapshot)?;
    assert_eq!(result.requirements.len(), 1);
    assert_eq!(
        result.requirements[0].node.item_id,
        ExtKey(part.to_string())
    );
    assert_eq!(result.requirements[0].required_qty, Decimal::from(16));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_11_horizon_converted_transfer_supplies_planned_subassembly(
    pool: PgPool,
) -> Result<()> {
    let (f, bom, part) = closed_station(&pool).await?;
    let parent = f.item("parent").await?;
    f.buy(parent, 0).await?;
    let assembly = f.work_order("assembly", parent, 16, 0, 4, 7).await?;
    f.work_order_input(assembly, 1, part, 16, 0, 100).await?;
    let raw = f.item("raw").await?;
    f.component(bom, 1, raw, 1, 100).await?;
    let mut origin = f.clone();
    origin.site = f.site("origin", f.site.subsidiary, 31).await?;
    origin.policy(raw, Default::default()).await?;
    origin.buy(raw, 0).await?;
    origin.stock("raw", raw, 16).await?;
    f.transfer(raw, origin.site.id, 0).await?;

    let opts = short_run(true);
    let first = run(&pool, &opts).await?;
    let transfer = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id=$1 AND item_id=$2 AND order_type='transfer' AND quantity=16 AND receipt_date=$3"
    ).bind(first.run_id).bind(raw).bind(day(3)).fetch_one(&pool).await?;
    let firm = wamn_mrp::firm_planned_order(&pool, transfer).await?;
    for converted in [false, true] {
        if converted {
            wamn_mrp::convert_firm_planned_order(&pool, firm.id).await?;
        }
        let snapshot = extract(&pool, &opts.extract).await?.snapshot;
        assert_eq!(snapshot.calc_horizon_date, day(2));
        let result = plan(&snapshot)?;
        assert_eq!(result.planned_orders.len(), 1, "converted {converted}");
        assert_eq!(
            result.planned_orders[0].node.item_id,
            ExtKey(part.to_string())
        );
        let dispatch = result
            .requirements
            .iter()
            .find(|r| r.node.site_location_id == ExtKey(origin.site.id.to_string()))
            .context("missing origin demand")?;
        assert_eq!(
            (dispatch.need_date, dispatch.covered_on_time_qty),
            (day(3), Decimal::from(16))
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_horizon_refill_ignores_expiry_after_the_horizon(pool: PgPool) -> Result<()> {
    let (f, _, item) = closed_station(&pool).await?;
    sqlx::query("UPDATE system_setting SET open_order_tolerance_days=0")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_planning_policy SET safety_stock_qty=40, safety_stock_policy='hard'")
        .execute(&pool)
        .await?;
    f.lot_stock("expires", item, 16, 3).await?;
    let parent = f.item("parent").await?;
    f.buy(parent, 0).await?;
    let job = f.work_order("assembly", parent, 1, 0, 3, 4).await?;
    f.work_order_input(job, 1, item, 1, 0, 100).await?;
    let po = f.purchase_order("supply").await?;
    f.purchase_line(po, 1, item, 9, 0, 3).await?;
    f.purchase_line(po, 2, item, 16, 0, 9).await?;
    let snapshot = extract(&pool, &short_run(true).extract).await?.snapshot;
    assert_eq!(snapshot.calc_horizon_date, day(2));
    let result = plan(&snapshot)?;
    // The opening gap is 24. The stock expires on day 3, after the day 2 horizon.
    let lots: Vec<_> = result
        .planned_orders
        .iter()
        .map(|o| (o.trigger_type, o.quantity, o.available_date))
        .collect();
    assert_eq!(
        lots,
        [(mrp_core::TriggerType::SafetyStockRefill, 24.into(), day(7))]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn buffer_07_firm_and_converted_work_keep_receipt_and_load(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    sqlx::raw_sql(
        "UPDATE bom_operation SET run_rate=1,setup_time=0;
        UPDATE system_setting SET capacity_buffer_days=1;",
    )
    .execute(&pool)
    .await?;
    let first = plan_sale(&f, 20, 20, 7).await?;
    let initial = wamn_mrp::persist::load_run(&pool, first).await?;
    assert_eq!(initial.planned_orders[0].receipt_date, day(7));
    let firms = firm_run(&pool, first).await?;
    assert_eq!(firms.len(), 1);
    for converted in [false, true] {
        let query = if converted {
            wamn_mrp::convert_firm_planned_order(&pool, firms[0]).await?;
            "SELECT planned_end_at::date FROM work_order"
        } else {
            "SELECT receipt_date FROM mrp_firm_planned_order"
        };
        let receipt: chrono::NaiveDate = sqlx::query_scalar(query).fetch_one(&pool).await?;
        assert_eq!(receipt, day(7));
        let rerun = run(
            &pool,
            &RunOptions {
                run_type: RunType::Authoritative,
                ..simulation(options())
            },
        )
        .await?;
        let result = wamn_mrp::persist::load_run(&pool, rerun.run_id).await?;
        assert!(result.planned_orders.is_empty());
        assert!(result.actions.is_empty(), "{:?}", result.actions);
        let hours: Vec<_> = result
            .capacity_loads
            .iter()
            .map(|l| (l.load_date, l.existing_s, l.load_s))
            .collect();
        assert_eq!(hours, [(day(2), 14400, 14400), (day(3), 57600, 57600)]);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn buffer_08_capacity_off_ignores_buffer(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    plan_sale(&f, 20, 20, 7).await?;
    let opts = ExtractOptions::new(at(0));
    let zero = extract(&pool, &opts).await?.snapshot;
    sqlx::query("UPDATE system_setting SET capacity_buffer_days=1")
        .execute(&pool)
        .await?;
    let one = extract(&pool, &opts).await?.snapshot;
    assert!(one.capacity.is_none());
    assert_eq!(plan(&zero)?, plan(&one)?);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn capacity_across_a_date_change(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    wamn_mrp::set_planning_timezone(&pool, "Antarctica/Casey").await?;
    sqlx::raw_sql(
        "DELETE FROM shift_calendar_window WHERE weekday <> 0;
        INSERT INTO shift_calendar_exception (id,shift_calendar_id,start_at,end_at,available)
        SELECT uuidv7(),id,'2010-03-04 14:30Z','2010-03-04 15:30Z',true FROM shift_calendar",
    )
    .execute(&pool)
    .await?;
    let mut opt = options();
    opt.snapshot_at = "2010-03-04T12:00:00Z".parse()?;
    let s = extract(&pool, &opt).await?.snapshot;
    let c = center(&s, f.site.work_center)?;
    assert_eq!(c.on("2010-03-05".parse()?).station_s, 3600);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn midnight_shift_includes_both_hours(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    wamn_mrp::set_planning_timezone(&pool, "Atlantic/Azores").await?;
    sqlx::query("INSERT INTO shift_calendar_window SELECT uuidv7(),id,6,'00:00','02:00',NULL FROM shift_calendar").execute(&pool).await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(
        center(&s, f.site.work_center)?.on(day(293)).station_s,
        10800
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shift_ending_at_24_stops_at_first_midnight(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    wamn_mrp::set_planning_timezone(&pool, "Atlantic/Azores").await?;
    // Saturday 22:00 to 24:00 is two hours. Neither Sunday midnight hour is open.
    sqlx::query("INSERT INTO shift_calendar_window SELECT uuidv7(),id,5,'22:00','24:00',NULL FROM shift_calendar").execute(&pool).await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(center(&s, f.site.work_center)?.on(day(293)).station_s, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn monday_24_to_24(pool: PgPool) -> Result<()> {
    let (f, _) = route(&pool).await?;
    sqlx::query("DELETE FROM shift_calendar_window WHERE weekday = 1")
        .execute(&pool)
        .await?;
    // Monday 24:00 to Tuesday 24:00 covers all 24 hours of Tuesday in UTC.
    sqlx::query("INSERT INTO shift_calendar_window SELECT uuidv7(),id,0,'24:00','24:00',NULL FROM shift_calendar").execute(&pool).await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(center(&s, f.site.work_center)?.on(day(1)).station_s, 86400);
    Ok(())
}
