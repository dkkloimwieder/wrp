mod common;

use std::time::Duration;

use chrono::{DateTime, Utc};
use common::planning::Policy;
use common::{Fixture, at, snapshot_at};
use mrp_core::{
    DemandRef, EnabledSupply, ExtKey, OrderType, PlanningSnapshot, SupplyRef, SupplyType, plan,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_mrp::persist::load_run;
use wamn_mrp::test_util::{PublishOutcome, admit, extract_for_run, persist, publish};
use wamn_mrp::{
    ConvertedOrder, ExtractOptions, FallbackAssignment, FirmPlannedOrder, RunOptions, RunType,
    convert_firm_planned_order, extract, firm_planned_order, run,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn options() -> RunOptions {
    RunOptions {
        extract: ExtractOptions::new(snapshot_at()),
        run_type: RunType::Authoritative,
        snapshot_uri: None,
    }
}

async fn plan_order(f: &Fixture, item: Uuid, opts: &RunOptions) -> TestResult<(Uuid, Uuid)> {
    f.policy(
        item,
        Policy {
            gr_processing_days: 2,
            ..Policy::default()
        },
    )
    .await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 12)
        .await?;
    let published = run(&f.pool, opts).await?;
    let planned_order = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2 AND site_location_id = $3",
    )
    .bind(published.run_id)
    .bind(item)
    .bind(f.site.id)
    .fetch_one(&f.pool)
    .await?;
    Ok((published.run_id, planned_order))
}

async fn firm(f: &Fixture, item: Uuid, opts: &RunOptions) -> TestResult<FirmPlannedOrder> {
    let (_, planned_order) = plan_order(f, item, opts).await?;
    Ok(firm_planned_order(&f.pool, planned_order).await?)
}

async fn purchase(pool: &PgPool, opts: &RunOptions) -> TestResult<(Fixture, FirmPlannedOrder)> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 3).await?;
    let firm_planned_order = firm(&f, item, opts).await?;
    Ok((f, firm_planned_order))
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_late_purchase_keeps_the_date_of_its_first_need(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    // The goods need two days of processing before the need of day 12.
    // MRP adds the present processing days again, so a change after the plan counts too.
    for (label, lead_days, processing, requested, promised) in [
        ("fits", 3, 2, 10, 10),
        ("late", 20, 2, 10, 20),
        ("changed", 3, 4, 8, 10),
    ] {
        let item = f.item(label).await?;
        f.buy(item, lead_days).await?;
        let policy = |gr_processing_days| Policy {
            gr_processing_days,
            ..Policy::default()
        };
        f.policy(item, policy(2)).await?;
        f.sales_line(f.sales_order(label).await?, 1, item, 10, 0, 12)
            .await?;
        let published = run(&pool, &options()).await?;
        let planned: Uuid = sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2",
        )
        .bind(published.run_id)
        .bind(item)
        .fetch_one(&pool)
        .await?;
        let firm = firm_planned_order(&pool, planned).await?;
        f.policy(item, policy(processing)).await?;
        let order = convert_firm_planned_order(&pool, firm.id).await?;
        let dates: (DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
            "SELECT requested_at, promised_at FROM purchase_order_line WHERE purchase_order_id = $1",
        )
        .bind(order.order_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(dates, (at(requested), at(promised)), "{label}");
    }
    Ok(())
}

async fn pump_assembly(pool: &PgPool) -> TestResult<(Fixture, Uuid, Uuid, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    f.buy(motor, 1).await?;
    let bom = f.bom("pump-bom", pump).await?;
    let line = f.component(bom, 1, motor, 2, 100).await?;
    f.make(pump, bom, 3).await?;
    Ok((f, pump, motor, line))
}

async fn assembly(pool: &PgPool) -> TestResult<(Fixture, FirmPlannedOrder, Uuid, Uuid)> {
    let (f, pump, motor, line) = pump_assembly(pool).await?;
    let work = firm(&f, pump, &options()).await?;
    Ok((f, work, motor, line))
}

// Counter and number of operational headers in this test database.
async fn totals(pool: &PgPool) -> sqlx::Result<(i64, i64)> {
    sqlx::query_as(
        "SELECT last_firming_seq, (SELECT count(*) FROM purchase_order)
              + (SELECT count(*) FROM work_order) + (SELECT count(*) FROM transfer_order)
         FROM mrp_planning_control",
    )
    .fetch_one(pool)
    .await
}

async fn round_trip(
    pool: &PgPool,
    c: &FirmPlannedOrder,
    opts: &RunOptions,
    order_type: OrderType,
) -> TestResult<Uuid> {
    let before = extract(pool, &opts.extract).await?;
    assert_eq!(totals(pool).await?, (1, 0));
    let first = convert_firm_planned_order(pool, c.id).await?;
    assert!(first.created);
    assert_eq!(first.availability_change, None);
    assert!(first.fallback_assignments.is_empty());
    assert_eq!(first.order_type, order_type);
    let state: (String, Uuid) = sqlx::query_as(
        "SELECT status, coalesce(converted_purchase_order_id, converted_work_order_id, converted_transfer_order_id)
         FROM mrp_firm_planned_order WHERE id = $1",
    )
    .bind(c.id)
    .fetch_one(pool)
    .await?;
    assert_eq!(state, ("converted".into(), first.order_id));
    assert_eq!(totals(pool).await?, (2, 1));
    let retry = convert_firm_planned_order(pool, c.id).await?;
    assert_eq!(
        retry,
        ConvertedOrder {
            created: false,
            ..first
        }
    );
    assert_eq!(totals(pool).await?, (2, 1));

    let after = extract(pool, &opts.extract).await?;
    assert_eq!(before.snapshot.supplies.len(), 1);
    assert_eq!(after.snapshot.supplies.len(), 1);
    let frozen = &before.snapshot.supplies[0];
    let actual = &after.snapshot.supplies[0];
    assert_eq!(frozen.supply_type, SupplyType::FirmPlannedOrder);
    assert_eq!(frozen.id, ExtKey(c.id.to_string()));
    assert_eq!(
        actual.supply_type,
        match order_type {
            OrderType::Purchase => SupplyType::PurchaseOrderLine,
            OrderType::Work => SupplyType::WorkOrder,
            OrderType::Transfer => SupplyType::TransferAwaitingDispatch,
        }
    );
    assert_eq!(actual.node, frozen.node);
    assert_eq!(actual.remaining_qty, frozen.remaining_qty);
    assert_eq!(actual.fixed_receipt_date, frozen.fixed_receipt_date);
    assert_eq!(actual.available_date, frozen.available_date);
    assert_ne!(actual.available_date, actual.fixed_receipt_date);
    assert_eq!(actual.start_date, frozen.start_date);
    assert_eq!(actual.src_site_location_id, frozen.src_site_location_id);
    let inputs = |s: &PlanningSnapshot| {
        let mut rows: Vec<_> = s
            .demands
            .iter()
            .filter(|d| d.enables_supply.is_some())
            .map(|d| {
                (
                    d.node.clone(),
                    d.quantity,
                    d.need_date,
                    d.bom_operation_line_id.clone(),
                )
            })
            .collect();
        rows.sort();
        rows
    };
    let expected = inputs(&before.snapshot);
    assert_eq!(
        expected.len(),
        usize::from(order_type != OrderType::Purchase)
    );
    assert_eq!(inputs(&after.snapshot), expected);
    plan(&after.snapshot)?;
    Ok(first.order_id)
}

#[sqlx::test(migrations = "../../migrations")]
async fn purchase_round_trips_in_the_planning_timezone_and_base_unit(pool: PgPool) -> TestResult {
    let opts = options();
    wamn_mrp::set_planning_timezone(&pool, "America/New_York").await?;
    let (f, c) = purchase(&pool, &opts).await?;
    sqlx::query("UPDATE item SET stock_uom_id = $2, purchase_uom_id = $2 WHERE id = $1")
        .bind(c.item_id)
        .bind(f.case)
        .execute(&pool)
        .await?;
    let id = round_trip(&pool, &c, &opts, OrderType::Purchase).await?;
    let row: (String, Uuid, Uuid, Uuid, Decimal) = sqlx::query_as(
        "SELECT h.number, h.vendor_id, h.subsidiary_id, l.uom_id, l.ordered_quantity
         FROM purchase_order h JOIN purchase_order_line l ON l.purchase_order_id = h.id
         WHERE h.id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        row,
        (
            format!("PO-{}", c.id),
            f.vendor,
            f.site.subsidiary,
            f.uom,
            c.quantity
        )
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn tied_work_input_precedes_sale_then_forecast_through_conversion(
    pool: PgPool,
) -> TestResult {
    let (f, pump, motor, _) = pump_assembly(&pool).await?;
    // Day 12 less two processing days and three production days.
    let sale = f
        .sales_line(f.sales_order("motor-sale").await?, 1, motor, 1, 0, 7)
        .await?;
    let forecast = f.forecast(motor, "baseline", 2, 7).await?;
    let opts = options();
    let (run_id, lot) = plan_order(&f, pump, &opts).await?;
    let planned = load_run(&pool, run_id).await?;
    let pump_id = ExtKey(pump.to_string());
    let pump_lot = planned
        .planned_orders
        .iter()
        .find(|o| o.node.item_id == pump_id)
        .ok_or("missing planned pump order")?
        .id;
    let work = firm_planned_order(&pool, lot).await?;
    let firmed = plan(&extract(&pool, &opts.extract).await?.snapshot)?;
    let converted = convert_firm_planned_order(&pool, work.id).await?;
    let after = plan(&extract(&pool, &opts.extract).await?.snapshot)?;

    let motor = ExtKey(motor.to_string());
    for (result, order) in [
        (planned, EnabledSupply::PlannedOrder(pump_lot)),
        (
            firmed,
            EnabledSupply::FirmPlannedOrder(ExtKey(work.id.to_string())),
        ),
        (
            after,
            EnabledSupply::WorkOrder(ExtKey(converted.order_id.to_string())),
        ),
    ] {
        let needs = result
            .requirements
            .iter()
            .filter(|r| r.node.item_id == motor)
            .collect::<Vec<_>>();
        assert_eq!(needs.len(), 3);
        assert!(needs.iter().all(|r| r.need_date == work.release_date));
        assert_eq!(needs[0].enables_supply, Some(order));
        assert_eq!(
            needs[1].demand,
            DemandRef::SalesOrderLine(ExtKey(sale.to_string()))
        );
        assert_eq!(
            needs[2].demand,
            DemandRef::Forecast(ExtKey(forecast.to_string()))
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_round_trips_frozen_inputs_after_bom_edit(pool: PgPool) -> TestResult {
    #[derive(sqlx::FromRow)]
    struct Job {
        number: String,
        subsidiary_id: Uuid,
        bom_id: Option<Uuid>,
        bom_revision_id: Option<Uuid>,
        uom_id: Uuid,
        work_center_id: Uuid,
        item_id: Uuid,
        expected_quantity: Decimal,
        bom_operation_line_id: Uuid,
    }

    let (f, c, motor, line) = assembly(&pool).await?;
    sqlx::query(
        "UPDATE bom_operation_line SET quantity_per_unit = 9, component_yield_pct = 0.5
         WHERE id = $1",
    )
    .bind(line)
    .execute(&pool)
    .await?;
    let id = round_trip(&pool, &c, &options(), OrderType::Work).await?;
    let job: Job = sqlx::query_as(
        "SELECT w.number, w.subsidiary_id, w.bom_id, w.bom_revision_id, w.uom_id,
                o.work_center_id, l.item_id, l.expected_quantity, l.bom_operation_line_id
         FROM work_order w JOIN work_order_operation o ON o.work_order_id = w.id
         JOIN work_order_operation_line l ON l.work_order_operation_id = o.id WHERE w.id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(job.number, format!("WO-{}", c.id));
    assert_eq!(job.subsidiary_id, f.site.subsidiary);
    assert_eq!(job.bom_id, c.bom_id);
    assert_eq!(job.bom_revision_id, c.bom_revision_id);
    assert_eq!(job.uom_id, f.uom);
    assert_eq!(job.work_center_id, f.site.work_center);
    assert_eq!(job.item_id, motor);
    assert_eq!(job.expected_quantity, 20.into());
    assert_eq!(job.bom_operation_line_id, line);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn transfer_availability_change_uses_the_destination_calendar(pool: PgPool) -> TestResult {
    use mrp_core::fixture::day;

    let src = Fixture::new(pool.clone()).await?;
    let item = src.item("motor").await?;
    src.buy(item, 1).await?;
    let mut dest = src.clone();
    dest.site = src.site("destination", src.site.subsidiary, 127).await?;
    dest.transfer(item, src.site.id, 2).await?;
    let c = firm(&dest, item, &options()).await?;
    assert_eq!((c.receipt_date, c.available_date), (day(10), day(12)));

    dest.policy(
        item,
        Policy {
            gr_processing_days: 3,
            ..Policy::default()
        },
    )
    .await?;
    sqlx::query(
        "INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
         VALUES ($1, $2, false)",
    )
    .bind(dest.site.calendar)
    .bind(day(11))
    .execute(&pool)
    .await?;
    let order = convert_firm_planned_order(&pool, c.id).await?;
    let change = order
        .availability_change
        .ok_or("missing availability change")?;
    assert_eq!(
        (change.frozen_date, change.operational_date),
        (day(12), day(14))
    );
    let after = extract(&pool, &options().extract).await?.snapshot;
    assert_eq!(
        after.supplies[0].available_date,
        Some(change.operational_date)
    );
    let retry = convert_firm_planned_order(&pool, c.id).await?;
    assert_eq!(retry.order_id, order.order_id);
    assert_eq!(retry.availability_change, None);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn transfer_round_trips_the_dispatch_across_subsidiaries(pool: PgPool) -> TestResult {
    let src = Fixture::new(pool.clone()).await?;
    let item = src.item("motor").await?;
    src.buy(item, 1).await?;
    let mut dest = src.clone();
    dest.site = src
        .site("destination", src.subsidiary("other").await?, 127)
        .await?;
    dest.transfer(item, src.site.id, 2).await?;
    let c = firm(&dest, item, &options()).await?;
    assert!(c.intercompany);
    let id = round_trip(&pool, &c, &options(), OrderType::Transfer).await?;
    let row: (String, Uuid, Uuid, Uuid, Decimal) = sqlx::query_as(
        "SELECT h.number, h.src_site_location_id, h.dst_site_location_id, l.uom_id, l.quantity
         FROM transfer_order h JOIN transfer_order_line l ON l.transfer_order_id = h.id
         WHERE h.id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        row,
        (
            format!("TO-{}", c.id),
            src.site.id,
            dest.site.id,
            src.uom,
            c.quantity
        )
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cancelled_and_missing_firm_planned_orders_cannot_create_orders(
    pool: PgPool,
) -> TestResult {
    let (_, c) = purchase(&pool, &options()).await?;
    sqlx::query("UPDATE mrp_firm_planned_order SET status = 'cancelled' WHERE id = $1")
        .bind(c.id)
        .execute(&pool)
        .await?;
    assert!(
        convert_firm_planned_order(&pool, c.id)
            .await
            .is_err_and(|e| e.is_cancelled_firm_planned_order())
    );
    assert!(
        convert_firm_planned_order(&pool, Uuid::now_v7())
            .await
            .is_err_and(|e| e.is_unknown_id())
    );
    assert_eq!(totals(&pool).await?, (1, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn timezone_is_needed_only_when_creating_the_order(pool: PgPool) -> TestResult {
    let (_, c) = purchase(&pool, &options()).await?;
    sqlx::query("UPDATE system_setting SET timezone = 'No/Such_Zone'")
        .execute(&pool)
        .await?;
    assert!(
        convert_firm_planned_order(&pool, c.id)
            .await
            .is_err_and(|e| e.is_invalid_timezone())
    );
    assert_eq!(totals(&pool).await?, (1, 0));
    wamn_mrp::set_planning_timezone(&pool, "UTC").await?;
    let first = convert_firm_planned_order(&pool, c.id).await?;
    sqlx::query("UPDATE system_setting SET timezone = 'No/Such_Zone'")
        .execute(&pool)
        .await?;
    let retry = convert_firm_planned_order(&pool, c.id).await?;
    assert_eq!(
        retry,
        ConvertedOrder {
            created: false,
            ..first
        }
    );
    assert_eq!(totals(&pool).await?, (2, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_input_insert_rolls_back_order_and_allows_retry(pool: PgPool) -> TestResult {
    let (_, c, _, _) = assembly(&pool).await?;
    sqlx::query("ALTER TABLE work_order_operation_line ADD CONSTRAINT reject_input CHECK (false)")
        .execute(&pool)
        .await?;
    assert!(
        convert_firm_planned_order(&pool, c.id)
            .await
            .is_err_and(|e| e.is_database())
    );
    assert_eq!(totals(&pool).await?, (1, 0));
    let status: String =
        sqlx::query_scalar("SELECT status FROM mrp_firm_planned_order WHERE id = $1")
            .bind(c.id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(status, "firmed");
    sqlx::query("ALTER TABLE work_order_operation_line DROP CONSTRAINT reject_input")
        .execute(&pool)
        .await?;
    assert!(convert_firm_planned_order(&pool, c.id).await?.created);
    assert_eq!(totals(&pool).await?, (2, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rerun_pegs_the_job_once_and_keeps_the_frozen_motor_quantity(pool: PgPool) -> TestResult {
    let (_, c, motor, _) = assembly(&pool).await?;
    let frozen: Decimal = sqlx::query_scalar(
        "SELECT sum(quantity) FROM mrp_firm_planned_order_line
         WHERE firm_planned_order_id = $1 AND item_id = $2",
    )
    .bind(c.id)
    .bind(motor)
    .fetch_one(&pool)
    .await?;
    let order = convert_firm_planned_order(&pool, c.id).await?;
    let next = run(&pool, &options()).await?;
    let result = load_run(&pool, next.run_id).await?;
    let item = ExtKey(c.item_id.to_string());
    let job = ExtKey(order.order_id.to_string());
    assert!(result.planned_orders.iter().all(|o| o.node.item_id != item));
    let sale = result
        .requirements
        .iter()
        .find(|r| matches!(r.demand, DemandRef::SalesOrderLine(_)))
        .ok_or("missing pump sale")?;
    assert_eq!(sale.covered_on_time_qty, Decimal::TEN);
    let supply = SupplyRef::External {
        supply_type: SupplyType::WorkOrder,
        id: job.clone(),
    };
    assert!(result.peggings.iter().any(|p| p.requirement_id == sale.id
        && p.supply == supply
        && p.pegged_qty == Decimal::TEN));
    let motor = ExtKey(motor.to_string());
    let inputs: Vec<_> = result
        .requirements
        .iter()
        .filter(|r| r.node.item_id == motor)
        .collect();
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].required_qty, frozen);
    assert_eq!(
        inputs[0].enables_supply,
        Some(EnabledSupply::WorkOrder(job))
    );
    assert!(matches!(
        inputs[0].demand,
        DemandRef::WorkOrderOperationLine(_)
    ));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_after_extraction_makes_publication_stale(pool: PgPool) -> TestResult {
    let (_, c) = purchase(&pool, &options()).await?;
    let mut candidate = admit(&pool, &options()).await?;
    let data = extract_for_run(&pool, &candidate).await?;
    convert_firm_planned_order(&pool, c.id).await?;
    persist(&pool, &candidate, &plan(&data.snapshot)?).await?;
    assert_eq!(publish(&pool, &mut candidate).await?, PublishOutcome::Stale);
    let authority: Uuid =
        sqlx::query_scalar("SELECT authoritative_run_id FROM mrp_planning_control")
            .fetch_one(&pool)
            .await?;
    assert_eq!(authority, c.origin_run_id);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn concurrent_conversions_create_one_order_and_advance_once(pool: PgPool) -> TestResult {
    let (_, c) = purchase(&pool, &options()).await?;
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT * FROM mrp_planning_control FOR UPDATE")
        .execute(&mut *lock)
        .await?;
    let convert = || {
        let pool = pool.clone();
        tokio::spawn(async move { convert_firm_planned_order(&pool, c.id).await })
    };
    let first = convert();
    let second = convert();
    // Both callers must reach the control lock before either takes the firm planned order lock.
    timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT pid) FROM pg_locks
                 WHERE relation = 'mrp_planning_control'::regclass
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                   AND cardinality(pg_blocking_pids(pid)) > 0",
            )
            .fetch_one(&mut *lock)
            .await?;
            if waiting == 2 {
                return Ok::<(), sqlx::Error>(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    lock.commit().await?;
    let first = timeout(Duration::from_secs(10), first).await???;
    let second = timeout(Duration::from_secs(10), second).await???;
    assert_eq!(first.order_id, second.order_id);
    assert_ne!(first.created, second.created);
    assert_eq!(totals(&pool).await?, (2, 1));
    Ok(())
}

// Add cutting before the fixture's assembly operation, despite inserting it later.
async fn add_cutting(f: &Fixture, revision: Uuid) -> sqlx::Result<(Uuid, Uuid)> {
    sqlx::query_as(
        "WITH cutting AS (
             INSERT INTO work_center (site_location_id, number, name, type_id, status_id)
             SELECT site_location_id, 'cutting', 'Cutting', type_id, status_id
             FROM work_center WHERE id = $1 RETURNING id
         )
         INSERT INTO bom_operation
             (bom_revision_id, line_number, number, work_center_id, type_id, status_id, optional)
         SELECT r.id, 5, r.number || '-5', cutting.id,
                (SELECT id FROM bom_operation_type WHERE code = 'standard'),
                (SELECT id FROM bom_operation_status WHERE code = 'active'), true
         FROM bom_revision r CROSS JOIN cutting WHERE r.id = $2
         RETURNING id, work_center_id",
    )
    .bind(f.site.work_center)
    .bind(revision)
    .fetch_one(&f.pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_keeps_the_frozen_revision_when_a_new_one_takes_effect(
    pool: PgPool,
) -> TestResult {
    let (f, c, motor, line) = assembly(&pool).await?;
    let original = c.bom_revision_id.ok_or("missing frozen revision")?;
    // After firming on Day 0, switch the same source to a different
    // operation and nine motors per pump, before the committed release.
    let revision = sqlx::query_scalar(
        "WITH prior AS (
             UPDATE bom_revision SET expiration_at = $2 WHERE id = $1
             RETURNING bom_id, site_location_id, status_id
         )
         INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id, effective_at)
         SELECT bom_id, site_location_id, 'B', 'pump-B', status_id, $3 FROM prior RETURNING id",
    )
    .bind(original)
    .bind(at(0))
    .bind(at(1))
    .fetch_one(&pool)
    .await?;
    let (operation, _) = add_cutting(&f, revision).await?;
    let newer = common::manufacturing::Bom {
        id: c.bom_id.ok_or("missing frozen BOM")?,
        revision,
        operation,
    };
    f.component(newer, 1, motor, 9, 100).await?;
    sqlx::query("UPDATE item_source SET bom_revision_id = $2 WHERE id = $1")
        .bind(c.item_source_id)
        .bind(revision)
        .execute(&pool)
        .await?;
    let current = extract(&pool, &ExtractOptions::new(at(1))).await?.snapshot;
    assert_eq!(current.boms.len(), 1);
    assert_eq!(current.boms[0].id, ExtKey(revision.to_string()));
    assert_eq!(current.boms[0].components[0].quantity_per_unit, 9.into());

    let job = convert_firm_planned_order(&pool, c.id).await?;
    // Count operations independently so an extra operation without inputs is visible.
    let operations: i64 =
        sqlx::query_scalar("SELECT count(*) FROM work_order_operation WHERE work_order_id = $1")
            .bind(job.order_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(operations, 1, "revision A has exactly one operation");
    let rows: Vec<(Uuid, Uuid, Uuid, Uuid, Decimal)> = sqlx::query_as(
        "SELECT w.bom_revision_id, b.bom_revision_id, l.bom_operation_line_id,
                l.item_id, l.expected_quantity
         FROM work_order w JOIN work_order_operation o ON o.work_order_id = w.id
         JOIN bom_operation b ON b.id = o.bom_operation_id
         JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
         WHERE w.id = $1",
    )
    .bind(job.order_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(rows, [(original, original, line, motor, 20.into())]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cutting_and_assembly_keep_their_centers_and_frozen_inputs(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    let plate = f.item("plate").await?;
    f.buy(motor, 1).await?;
    f.buy(plate, 1).await?;
    let bom = f.bom("pump-bom", pump).await?;
    let (cutting, center) = add_cutting(&f, bom.revision).await?;
    let motor_line = f.component(bom, 1, motor, 2, 100).await?;
    let cutting_bom = common::manufacturing::Bom {
        operation: cutting,
        ..bom
    };
    let plate_line = f.component(cutting_bom, 1, plate, 3, 100).await?;
    f.make(pump, bom, 3).await?;
    let c = firm(&f, pump, &options()).await?;
    let order = convert_firm_planned_order(&pool, c.id).await?;
    let rows: Vec<(i32, Uuid, Uuid, bool, Uuid, Decimal)> = sqlx::query_as(
        "SELECT o.line_number, o.bom_operation_id, o.work_center_id, o.optional,
                l.bom_operation_line_id, l.expected_quantity
         FROM work_order_operation o
         LEFT JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
         WHERE o.work_order_id = $1 ORDER BY o.line_number",
    )
    .bind(order.order_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        rows,
        [
            (5, cutting, center, true, plate_line, 30.into()),
            (
                10,
                bom.operation,
                f.site.work_center,
                false,
                motor_line,
                20.into()
            ),
        ]
    );
    let snapshot = extract(&pool, &options().extract).await?.snapshot;
    let inputs: Vec<_> = snapshot
        .demands
        .iter()
        .filter(|d| d.enables_supply.is_some())
        .collect();
    assert_eq!(inputs.len(), 2);
    assert!(inputs.iter().all(|d| d.need_date == c.release_date));
    Ok(())
}

async fn converted_inputs(
    pool: &PgPool,
    id: Uuid,
) -> sqlx::Result<Vec<(Uuid, Uuid, Decimal, Option<Uuid>)>> {
    sqlx::query_as(
        "SELECT o.bom_operation_id, l.item_id, l.expected_quantity, l.bom_operation_line_id
         FROM work_order_operation o JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
         WHERE o.work_order_id = $1 ORDER BY o.line_number, l.line_number",
    )
    .bind(id)
    .fetch_all(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn phantom_leaf_keeps_the_consuming_operation_without_foreign_revision_lineage(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    f.buy(motor, 1).await?;
    let bom = f.bom("pump-bom", pump).await?;
    add_cutting(&f, bom.revision).await?;
    let motor_line = f.component(bom, 1, motor, 2, 100).await?;
    let kit = f.item("kit").await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    let kit_bom = f.bom("kit-bom", kit).await?;
    f.make(kit, kit_bom, 1).await?;
    f.component(bom, 2, kit, 3, 100).await?;
    let bolt = f.item("bolt").await?;
    f.buy(bolt, 1).await?;
    f.component(kit_bom, 1, bolt, 4, 100).await?;
    f.make(pump, bom, 3).await?;
    let c = firm(&f, pump, &options()).await?;
    let job = convert_firm_planned_order(&pool, c.id).await?;
    let inputs = converted_inputs(&pool, job.order_id).await?;
    assert_eq!(inputs.len(), 2);
    assert!(inputs.contains(&(bom.operation, bolt, 120.into(), None)));
    assert!(inputs.contains(&(bom.operation, motor, 20.into(), Some(motor_line))));
    assert!(job.fallback_assignments.is_empty());

    let retry = convert_firm_planned_order(&pool, c.id).await?;
    assert_eq!(retry.order_id, job.order_id);
    assert!(!retry.created);
    assert!(retry.fallback_assignments.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn deleted_cover_stays_at_the_bench(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let product = f.item("product").await?;
    let bolt = f.item("bolt").await?;
    let cover = f.item("cover").await?;
    f.buy(bolt, 1).await?;
    f.buy(cover, 1).await?;
    let bom = f.bom("product", product).await?;
    let bench = bom.operation;
    let (press, _) = add_cutting(&f, bom.revision).await?;
    let press_bom = common::manufacturing::Bom {
        operation: press,
        ..bom
    };
    let bolts = f.component(press_bom, 1, bolt, 2, 100).await?;
    let covers = f.component(bom, 1, cover, 1, 100).await?;
    f.make(product, bom, 3).await?;
    let order = firm(&f, product, &options()).await?;
    sqlx::query("DELETE FROM bom_operation_line WHERE id = $1")
        .bind(covers)
        .execute(&pool)
        .await?;
    let job = convert_firm_planned_order(&pool, order.id).await?;
    assert_eq!(
        converted_inputs(&pool, job.order_id).await?,
        [
            (press, bolt, 20.into(), Some(bolts)),
            (bench, cover, 10.into(), None),
        ]
    );
    assert!(job.fallback_assignments.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_saved_operations_fall_back_to_the_first_operation(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    f.buy(motor, 1).await?;
    let bom = f.bom("pump", pump).await?;
    let (first, _) = add_cutting(&f, bom.revision).await?;
    f.component(bom, 1, motor, 2, 100).await?;
    f.component(bom, 2, motor, 3, 100).await?;
    f.make(pump, bom, 3).await?;
    let c = firm(&f, pump, &options()).await?;
    let mut lines: Vec<(i32, Uuid)> = sqlx::query_as(
        "UPDATE mrp_firm_planned_order_line SET consuming_operation_id =
            CASE WHEN line_number = 2 THEN gen_random_uuid() END
         WHERE firm_planned_order_id = $1 RETURNING line_number, id",
    )
    .bind(c.id)
    .fetch_all(&pool)
    .await?;
    lines.sort_unstable();
    let job = convert_firm_planned_order(&pool, c.id).await?;
    assert_eq!(
        converted_inputs(&pool, job.order_id).await?,
        [
            (first, motor, 20.into(), None),
            (first, motor, 30.into(), None),
        ]
    );
    assert_eq!(
        job.fallback_assignments,
        [
            FallbackAssignment {
                firm_planned_order_line_id: lines[0].1,
                line_number: 1,
                operation_number: 5
            },
            FallbackAssignment {
                firm_planned_order_line_id: lines[1].1,
                line_number: 2,
                operation_number: 5
            },
        ]
    );
    Ok(())
}

async fn assert_still_firmed(pool: &PgPool, id: Uuid) -> TestResult {
    let state: (String, Option<Uuid>) = sqlx::query_as(
        "SELECT status, coalesce(converted_purchase_order_id, converted_work_order_id, converted_transfer_order_id)
         FROM mrp_firm_planned_order WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    assert_eq!(state, ("firmed".into(), None));
    assert_eq!(totals(pool).await?, (1, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn revision_without_operations_cannot_generate_a_job(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let bom = f.bom("pump-bom", pump).await?;
    f.make(pump, bom, 3).await?;
    let c = firm(&f, pump, &options()).await?;
    sqlx::query("DELETE FROM bom_operation WHERE id = $1")
        .bind(bom.operation)
        .execute(&pool)
        .await?;
    assert!(
        convert_firm_planned_order(&pool, c.id)
            .await
            .is_err_and(|e| e.is_missing_bom_operation())
    );
    assert_still_firmed(&pool, c.id).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn inactive_output_and_component_base_units_each_block_conversion(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let mut parts = f.clone();
    (parts.uom, parts.case) = f.units("parts").await?;
    let motor = parts.item("motor").await?;
    parts.buy(motor, 1).await?;
    let bom = f.bom("pump-bom", pump).await?;
    parts.component(bom, 1, motor, 2, 100).await?;
    f.make(pump, bom, 3).await?;
    let c = firm(&f, pump, &options()).await?;
    for unit in [f.uom, parts.uom] {
        sqlx::query("UPDATE unit_of_measure SET active = false WHERE id = $1")
            .bind(unit)
            .execute(&pool)
            .await?;
        assert!(
            convert_firm_planned_order(&pool, c.id)
                .await
                .is_err_and(|e| e.is_wrong_uom())
        );
        assert_still_firmed(&pool, c.id).await?;
        sqlx::query("UPDATE unit_of_measure SET active = true WHERE id = $1")
            .bind(unit)
            .execute(&pool)
            .await?;
    }
    assert!(convert_firm_planned_order(&pool, c.id).await?.created);
    Ok(())
}

// Observe the row wait from the blocking session without accessing planning control.
async fn wait_for_conversion(blocker: &mut sqlx::PgConnection) -> TestResult {
    timeout(Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_locks
                 WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *blocker)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_locks_bom_site_and_retries_after_approval_returns(pool: PgPool) -> TestResult {
    let (_, c, _, _) = assembly(&pool).await?;
    // Compare the complete stored rows, including the identities of frozen inputs.
    let firm_planned_order = || {
        sqlx::query_as::<_, (String, Vec<String>)>(
            "SELECT c::text, ARRAY(SELECT l::text FROM mrp_firm_planned_order_line l
                                   WHERE l.firm_planned_order_id = c.id ORDER BY l.line_number)
             FROM mrp_firm_planned_order c WHERE c.id = $1",
        )
        .bind(c.id)
        .fetch_one(&pool)
    };
    let frozen = firm_planned_order().await?;
    assert_eq!(frozen.1.len(), 1);
    let mut approval = pool.begin().await?;
    sqlx::query(
        "UPDATE bom_site SET active = false WHERE bom_id = $1 AND site_location_id = $2
         RETURNING bom_id",
    )
    .bind(c.bom_id)
    .bind(c.site_location_id)
    .fetch_one(&mut *approval)
    .await?;
    let worker = pool.clone();
    let task = tokio::spawn(async move { convert_firm_planned_order(&worker, c.id).await });
    wait_for_conversion(&mut approval).await?;
    approval.commit().await?;
    let result = timeout(Duration::from_secs(10), task).await??;
    assert!(result.is_err_and(|e| e.is_inactive_bom_site()));
    assert_still_firmed(&pool, c.id).await?;
    assert_eq!(firm_planned_order().await?, frozen);

    sqlx::query("UPDATE bom_site SET active = true WHERE bom_id = $1 AND site_location_id = $2")
        .bind(c.bom_id)
        .bind(c.site_location_id)
        .execute(&pool)
        .await?;
    // Convert the firm planned order twice and check the order ID and counter.
    round_trip(&pool, &c, &options(), OrderType::Work).await?;
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM work_order_operation),
                (SELECT count(*) FROM work_order_operation_line)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(counts, (1, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_waits_for_firm_planned_order_and_observes_cancellation(
    pool: PgPool,
) -> TestResult {
    let (_, c) = purchase(&pool, &options()).await?;
    let mut cancellation = pool.begin().await?;
    sqlx::query("SELECT id FROM mrp_firm_planned_order WHERE id = $1 FOR UPDATE")
        .bind(c.id)
        .fetch_one(&mut *cancellation)
        .await?;
    let worker = pool.clone();
    let task = tokio::spawn(async move { convert_firm_planned_order(&worker, c.id).await });
    wait_for_conversion(&mut cancellation).await?;
    sqlx::query("UPDATE mrp_firm_planned_order SET status = 'cancelled' WHERE id = $1")
        .bind(c.id)
        .execute(&mut *cancellation)
        .await?;
    cancellation.commit().await?;
    let result = timeout(Duration::from_secs(10), task).await??;
    assert!(result.is_err_and(|e| e.is_cancelled_firm_planned_order()));
    assert_eq!(totals(&pool).await?, (1, 0));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn dated_purchases_keep_each_source_through_firming_and_conversion(
    pool: PgPool,
) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    let vendor = f.vendor;
    let first = f.buy(item, 1).await?;
    f.vendor = f.vendor("second", None).await?;
    let second = f.buy(item, 3).await?;
    sqlx::query("UPDATE item_source SET expiration_at = $2 WHERE id = $1")
        .bind(first)
        .bind(at(9))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_source SET effective_at = $2 WHERE id = $1")
        .bind(second)
        .bind(at(10))
        .execute(&pool)
        .await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, item, 2, 0, 8).await?;
    f.sales_line(sale, 2, item, 3, 0, 12).await?;

    let opts = options();
    let snapshot = extract(&pool, &opts.extract).await?.snapshot;
    assert_eq!(snapshot.sources.len(), 2);
    let published = run(&pool, &opts).await?;
    let orders: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT id, item_source_id FROM mrp_planned_order
         WHERE mrp_run_id = $1 ORDER BY available_date",
    )
    .bind(published.run_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(orders.len(), 2);
    for ((id, source), (expected, supplier)) in orders
        .into_iter()
        .zip([(first, vendor), (second, f.vendor)])
    {
        assert_eq!(source, expected);
        let frozen = firm_planned_order(&pool, id).await?;
        assert_eq!(frozen.item_source_id, expected);
        assert_eq!(frozen.vendor_id, Some(supplier));
        let converted = convert_firm_planned_order(&pool, frozen.id).await?;
        let actual: Uuid = sqlx::query_scalar("SELECT vendor_id FROM purchase_order WHERE id = $1")
            .bind(converted.order_id)
            .fetch_one(&pool)
            .await?;
        assert_eq!(actual, supplier);
    }
    let after = extract(&pool, &opts.extract).await?.snapshot;
    for (offset, supplier) in [(8, vendor), (12, f.vendor)] {
        let receipt = after
            .supplies
            .iter()
            .find(|s| s.fixed_receipt_date == Some(at(offset).date_naive()))
            .ok_or("missing converted receipt")?;
        assert_eq!(receipt.vendor_id, Some(ExtKey(supplier.to_string())));
    }
    Ok(())
}
