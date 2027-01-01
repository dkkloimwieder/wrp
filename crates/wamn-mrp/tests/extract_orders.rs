mod common;

use common::planning::Policy;
use common::{Fixture, at, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::{
    DemandRef, EnabledSupply, ExtKey, OrderType, PoolNodeKey, SupplyRef, SupplyType, plan,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::ops::{ReceivePoLine, receive_po_line};
use wamn_mrp::{ExtractOptions, extract};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn options() -> ExtractOptions {
    ExtractOptions::new(snapshot_at())
}

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

fn node(f: &Fixture, item: Uuid) -> PoolNodeKey {
    PoolNodeKey {
        item_id: key(item),
        site_location_id: key(f.site.id),
        demand_pool_id: key(f.demand_pool),
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn purchase_receipts_use_the_order_vendors_calendar(pool: PgPool) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 2).await?;
    let job = f.work_order("job", item, 1, 0, 1, 3).await?;
    // The order's vendor is no longer the item's source.
    let calendar = f.calendar("weekdays", 31).await?;
    f.vendor = f.vendor("other", Some(calendar)).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, item, 10, 0, 4).await?;
    let release = f.purchase_release(line, 1, 4, 2).await?;

    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.supplies.len(), 3);
    for (id, expected) in [
        (line, Some(calendar)),
        (release, Some(calendar)),
        (job.id, None),
    ] {
        let receipt = s
            .supplies
            .iter()
            .find(|r| r.id == key(id))
            .ok_or("missing receipt")?;
        assert_eq!(receipt.vendor_calendar_id, expected.map(key));
    }
    assert!(s.calendars.iter().any(|c| c.id == key(calendar)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn purchase_receipts_count_once_in_base_units(pool: PgPool) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    let po = f.purchase_order("po").await?;
    let each = f.uom;
    f.uom = f.case;
    let single = f.purchase_line(po, 1, item, 5, 2, 3).await?;
    let line = f.purchase_line(po, 2, item, 5, 1, 4).await?;
    let release = f.purchase_release(line, 1, 3, 2).await?;
    // The release gets six named units and the earlier unnamed case of twelve.
    receive_po_line(
        &pool,
        ReceivePoLine {
            line_id: line,
            release_id: Some(release),
            quantity: 6.into(),
            uom_id: each,
            location_id: f.site.bin,
            inspection: false,
            receipt_at: snapshot_at(),
        },
    )
    .await?;

    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.supplies.len(), 3);
    for (id, received, remaining) in [(release, 18, 18), (line, 0, 24), (single, 24, 36)] {
        let row = s
            .supplies
            .iter()
            .find(|r| r.id == key(id))
            .ok_or("missing purchase")?;
        assert_eq!(row.received_qty, received.into());
        assert_eq!(row.remaining_qty, remaining.into());
        assert!(!row.started);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn closed_releases_absorb_first_then_open_releases_then_residual(pool: PgPool) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    f.demand_pool = f.project_pool("project").await?;
    let item = f.item("part").await?;
    f.buy(item, 5).await?;
    f.policy(
        item,
        Policy {
            gr_processing_days: 1,
            ..Policy::default()
        },
    )
    .await?;
    sqlx::query("UPDATE calendar SET workday_mask = 31 WHERE id = $1")
        .bind(f.site.calendar)
        .execute(&pool)
        .await?;
    let mut closed = f.clone();
    closed.order_status = "closed";
    let mut cancelled = f.clone();
    cancelled.order_status = "cancelled";

    let po = f.purchase_order("po").await?;
    let purchase = f.purchase_line(po, 1, item, 100, 30, 10).await?;
    // Schedule the closed release last to exercise precedence over FIFO.
    closed.purchase_release(purchase, 1, 20, 9).await?;
    let p2 = f.purchase_release(purchase, 2, 40, 4).await?;
    let p3 = f.purchase_release(purchase, 3, 30, 7).await?;
    cancelled.purchase_release(purchase, 4, 10, 1).await?;

    let so = f.sales_order("so").await?;
    let sale = f.sales_line(so, 1, item, 100, 30, 12).await?;
    closed.sales_release(sale, 1, 20, 1).await?;
    let s2 = f.sales_release(sale, 2, 40, 5).await?;
    let s3 = f.sales_release(sale, 3, 30, 8).await?;
    cancelled.sales_release(sale, 4, 10, 2).await?;

    let result = extract(&pool, &options()).await?;
    let s = &result.snapshot;
    assert_eq!(s.supplies.len(), 3);
    let line_key = format!("order:{po}/0000000001");
    assert_eq!(s.supplies[0].durable_key, format!("{line_key}/0000000002"));
    assert_eq!(s.supplies[1].durable_key, format!("{line_key}/0000000003"));
    assert_eq!(s.supplies[2].durable_key, line_key);
    assert_eq!(
        s.supplies.iter().map(|r| r.remaining_qty).sum::<Decimal>(),
        Decimal::from(70)
    );
    for (row, (supply_type, id, qty, due, usable)) in s.supplies.iter().zip([
        (SupplyType::PurchaseOrderLineRelease, p2, 30, 4, 7),
        (SupplyType::PurchaseOrderLineRelease, p3, 30, 7, 8),
        (SupplyType::PurchaseOrderLine, purchase, 10, 10, 11),
    ]) {
        assert_eq!(row.supply_type, supply_type);
        assert_eq!(row.id, key(id));
        assert_eq!(row.node, node(&f, item));
        assert_eq!(row.remaining_qty, qty.into());
        assert_eq!(row.fixed_receipt_date, Some(day(due)));
        assert_eq!(row.available_date, Some(day(usable)));
        assert_eq!(row.revised_eta_date, None);
    }
    assert_eq!(s.demands.len(), 3);
    for (row, (reference, qty, due)) in s.demands.iter().zip([
        (DemandRef::SalesOrderLineRelease(key(s2)), 30, 5),
        (DemandRef::SalesOrderLineRelease(key(s3)), 30, 8),
        (DemandRef::SalesOrderLine(key(sale)), 10, 12),
    ]) {
        assert_eq!(row.demand, reference);
        assert_eq!(row.node, node(&f, item));
        assert_eq!(row.quantity, qty.into());
        assert_eq!(row.need_date, day(due));
        assert_eq!(row.priority, 0);
        assert_eq!(row.enables_supply, None);
    }
    plan(s)?;
    assert_eq!(result, extract(&pool, &options()).await?);
    sqlx::raw_sql(
        "CREATE TEMP TABLE buys ON COMMIT DROP AS SELECT * FROM purchase_order_line_release;
         CREATE TEMP TABLE sales ON COMMIT DROP AS SELECT * FROM sales_order_line_release;
         DELETE FROM purchase_order_line_release;
         DELETE FROM sales_order_line_release;
         INSERT INTO purchase_order_line_release SELECT * FROM buys ORDER BY release_number DESC;
         INSERT INTO sales_order_line_release SELECT * FROM sales ORDER BY release_number DESC;",
    )
    .execute(&pool)
    .await?;
    assert_eq!(result, extract(&pool, &options()).await?);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn same_day_releases_absorb_receipts_in_timestamp_order(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, item, 10, 5, 3).await?;
    let afternoon = f.purchase_release(line, 1, 5, 3).await?;
    f.purchase_release(line, 2, 5, 3).await?;
    sqlx::query(
        "UPDATE purchase_order_line_release
         SET scheduled_at = scheduled_at + CASE release_number
             WHEN 1 THEN interval '15 hours' ELSE interval '9 hours' END
         WHERE purchase_order_line_id = $1",
    )
    .bind(line)
    .execute(&pool)
    .await?;

    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.supplies.len(), 1);
    assert_eq!(
        s.supplies[0].supply_type,
        SupplyType::PurchaseOrderLineRelease
    );
    assert_eq!(s.supplies[0].id, key(afternoon));
    assert_eq!(s.supplies[0].remaining_qty, 5.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn trim_latest_and_reconcile_blankets_in_parent_units(pool: PgPool) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, item, 10, 2, 9).await?;
    // Same day and timestamp, so release number breaks the tie.
    let last = f.purchase_release(line, 2, 8, 3).await?;
    let first = f.purchase_release(line, 1, 7, 3).await?;
    f.purchase_release(line, 3, 4, 4).await?;
    f.uom = f.case;
    let blanket = f.purchase_line(po, 2, item, 0, 3, 9).await?;
    sqlx::query("UPDATE purchase_order_line SET ordered_quantity = NULL WHERE id = $1")
        .bind(blanket)
        .execute(&pool)
        .await?;
    let later = f.purchase_release(blanket, 1, 3, 6).await?;
    f.purchase_release(blanket, 2, 2, 5).await?;
    let single = f.purchase_line(po, 3, item, 3, 1, 8).await?;
    f.purchase_line(po, 4, item, 4, 5, 8).await?;

    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.supplies.len(), 4);
    for (id, qty) in [(first, 5), (last, 3), (later, 24), (single, 24)] {
        let row = s
            .supplies
            .iter()
            .find(|r| r.id == key(id))
            .ok_or("missing purchase")?;
        assert_eq!(row.remaining_qty, qty.into());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn status_flags_filter_orders_lines_and_releases(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    let mut inactive = f.clone();
    inactive.order_status = "draft";
    let draft = inactive.purchase_order("draft").await?;
    f.purchase_line(draft, 1, item, 1, 0, 1).await?;
    let draft_sale = inactive.sales_order("draft-sale").await?;
    f.sales_line(draft_sale, 1, item, 1, 0, 1).await?;
    let po = f.purchase_order("po").await?;
    let so = f.sales_order("so").await?;
    inactive.order_status = "closed";
    let closed = inactive.purchase_line(po, 1, item, 1, 0, 1).await?;
    f.purchase_release(closed, 1, 1, 1).await?;
    inactive.sales_line(so, 1, item, 1, 0, 1).await?;
    sqlx::query(
        "INSERT INTO sales_order_line_release_status (code, name, open)
                 VALUES ('issued', 'Issued', true)",
    )
    .execute(&pool)
    .await?;
    let sale = f.sales_line(so, 2, item, 3, 0, 6).await?;
    let mut issued = f.clone();
    issued.order_status = "issued";
    let id = issued.sales_release(sale, 1, 3, 2).await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert!(s.supplies.is_empty());
    assert_eq!(s.demands.len(), 1);
    assert_eq!(
        s.demands[0].demand,
        DemandRef::SalesOrderLineRelease(key(id))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn custom_open_purchase_release_can_be_planned_and_received(pool: PgPool) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, item, 5, 0, 2).await?;
    sqlx::query(
        "INSERT INTO purchase_order_line_release_status (code, name, open)
         VALUES ('issued', 'Issued', true)",
    )
    .execute(&pool)
    .await?;
    f.order_status = "issued";
    let release = f.purchase_release(line, 1, 5, 2).await?;
    let before = extract(&pool, &options()).await?.snapshot;
    assert_eq!(before.supplies.len(), 1);
    assert_eq!(
        before.supplies[0].supply_type,
        SupplyType::PurchaseOrderLineRelease
    );
    assert_eq!(before.supplies[0].id, key(release));
    assert_eq!(before.supplies[0].remaining_qty, 5.into());

    receive_po_line(
        &pool,
        ReceivePoLine {
            line_id: line,
            release_id: Some(release),
            quantity: 5.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            inspection: false,
            receipt_at: at(2),
        },
    )
    .await?;
    let after = extract(&pool, &ExtractOptions::new(at(2))).await?.snapshot;
    assert!(after.supplies.is_empty());
    assert_eq!(after.opening_stock.len(), 1);
    assert_eq!(after.opening_stock[0].free_qty, 5.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn local_dates_fallbacks_and_horizon_after_reconciliation(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    let po = f.purchase_order("po").await?;
    let undated = f.purchase_line(po, 1, item, 3, 0, 4).await?;
    sqlx::query(
        "UPDATE purchase_order_line SET promised_at = NULL, requested_at = NULL WHERE id = $1",
    )
    .bind(undated)
    .execute(&pool)
    .await?;
    let future = f.purchase_line(po, 2, item, 3, 0, 300).await?;
    let so = f.sales_order("so").await?;
    let sale = f.sales_line(so, 1, item, 3, 0, 6).await?;
    sqlx::query("UPDATE sales_order_line SET promised_at = NULL WHERE id = $1")
        .bind(sale)
        .execute(&pool)
        .await?;
    let today = f.sales_line(so, 2, item, 7, 0, 6).await?;
    sqlx::query(
        "UPDATE sales_order_line SET promised_at = NULL, requested_at = NULL WHERE id = $1",
    )
    .bind(today)
    .execute(&pool)
    .await?;
    let split = f.sales_line(so, 3, item, 10, 0, 4).await?;
    sqlx::query("UPDATE sales_order_line SET requested_at = $2 WHERE id = $1")
        .bind(split)
        .bind(at(8))
        .execute(&pool)
        .await?;
    f.sales_release(split, 1, 6, 300).await?;
    f.sales_line(so, 4, item, 1, 0, 300).await?;
    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    let opts = options();
    let s = extract(&pool, &opts).await?.snapshot;
    assert_eq!(s.supplies.len(), 2);
    for (id, date) in [(undated, None), (future, Some(day(299)))] {
        let row = s
            .supplies
            .iter()
            .find(|r| r.id == key(id))
            .ok_or("missing purchase")?;
        assert_eq!(row.fixed_receipt_date, date);
        assert_eq!(row.available_date, date);
    }
    assert_eq!(s.demands.len(), 3);
    for (id, qty, due) in [(sale, 3, 5), (today, 7, -1), (split, 4, 3)] {
        let row = s
            .demands
            .iter()
            .find(|r| r.demand == DemandRef::SalesOrderLine(key(id)))
            .ok_or("missing sale")?;
        assert_eq!(row.need_date, day(due));
        assert_eq!(row.quantity, qty.into());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_01_wait_for_the_earlier_receipt(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 5).await?;
    let so = f.sales_order("so").await?;
    let sale = f.sales_line(so, 1, item, 10, 0, 2).await?;
    let po = f.purchase_order("po").await?;
    let purchase = f.purchase_line(po, 1, item, 10, 0, 4).await?;
    let result = plan(&extract(&pool, &options()).await?.snapshot)?;
    assert!(result.planned_orders.is_empty());
    let row = result
        .requirement(&DemandRef::SalesOrderLine(key(sale)))
        .ok_or("missing sale")?;
    assert_eq!(row.covered_late_qty, 10.into());
    assert_eq!(row.projected_coverage_date, Some(day(4)));
    let peg = result.pegs(row.id).next().ok_or("missing peg")?;
    assert_eq!(
        peg.supply,
        SupplyRef::External {
            supply_type: SupplyType::PurchaseOrderLine,
            id: key(purchase)
        }
    );
    Ok(())
}

async fn transfer_sites(pool: &PgPool) -> sqlx::Result<(Fixture, Fixture, Uuid)> {
    let mut dest = Fixture::new(pool.clone()).await?;
    dest.demand_pool = dest.project_pool("project").await?;
    let item = dest.item("part").await?;
    let mut src = dest.clone();
    src.site = dest.site("origin", dest.site.subsidiary, 127).await?;
    src.policy(item, Policy::default()).await?;
    src.buy(item, 1).await?;
    dest.policy(
        item,
        Policy {
            gr_processing_days: 1,
            ..Policy::default()
        },
    )
    .await?;
    dest.transfer(item, src.site.id, 8).await?;
    Ok((dest, src, item))
}

#[sqlx::test(migrations = "../../migrations")]
async fn delivery_before_dispatch_warns_and_leaves_duration_unknown(pool: PgPool) -> TestResult {
    let (dest, src, item) = transfer_sites(&pool).await?;
    let order = dest.transfer_order("to", src.site.id, 7, 4).await?;
    let line = dest.transfer_line(order, 1, item, 10, 0, 0).await?;

    let result = extract(&pool, &options()).await?;
    assert_eq!(result.snapshot.supplies.len(), 1);
    let leg = &result.snapshot.supplies[0];
    assert_eq!(leg.supply_type, SupplyType::TransferAwaitingDispatch);
    assert_eq!(leg.id, key(line));
    assert_eq!(leg.remaining_run_days, None);
    assert_eq!(result.warnings.len(), 1);
    assert!(result.warnings[0].contains(&line.to_string()));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_12_only_undispatched_stock_needs_origin_supply(pool: PgPool) -> TestResult {
    let (dest, src, item) = transfer_sites(&pool).await?;
    let order = dest.transfer_order("to", src.site.id, 4, 7).await?;
    let line = dest.transfer_line(order, 1, item, 75, 35, 0).await?;
    dest.transfer_line(order, 2, item, 12, 12, 12).await?;
    let mut closed = dest.clone();
    closed.order_status = "closed";
    closed.transfer_line(order, 3, item, 5, 3, 1).await?;
    let closed_order = closed.transfer_order("closed", src.site.id, 4, 7).await?;
    dest.transfer_line(closed_order, 1, item, 6, 4, 2).await?;

    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.supplies.len(), 2);
    for leg in &s.supplies {
        assert_eq!(leg.durable_key, format!("order:{order}/0000000001"));
        assert_eq!(leg.node, node(&dest, item));
        assert_eq!(leg.id, key(line));
        assert_eq!(leg.src_site_location_id, Some(key(src.site.id)));
        assert_eq!(leg.fixed_receipt_date, Some(day(7)));
        assert_eq!(leg.available_date, Some(day(8)));
    }
    let transit = &s.supplies[0];
    assert_eq!(transit.supply_type, SupplyType::TransferInTransit);
    assert_eq!(transit.remaining_qty, 35.into());
    assert_eq!(transit.start_date, None);
    assert_eq!(transit.remaining_run_days, None);
    let awaiting = &s.supplies[1];
    assert_eq!(awaiting.supply_type, SupplyType::TransferAwaitingDispatch);
    assert_eq!(awaiting.remaining_qty, 40.into());
    assert_eq!(awaiting.start_date, Some(day(4)));
    assert_eq!(awaiting.remaining_run_days, Some(3));
    assert_eq!(s.demands.len(), 1);
    let dispatch = &s.demands[0];
    assert_eq!(dispatch.durable_key, awaiting.durable_key);
    assert_eq!(dispatch.demand, DemandRef::TransferOrderLine(key(line)));
    assert_eq!(dispatch.node, node(&src, item));
    assert_eq!(dispatch.need_date, day(4));
    assert_eq!(dispatch.quantity, 40.into());
    assert_eq!(
        dispatch.enables_supply,
        Some(EnabledSupply::TransferAwaitingDispatch(key(line)))
    );
    plan(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn partial_transfer_receipts_missing_dates_and_dispatch_horizon(pool: PgPool) -> TestResult {
    let (mut dest, src, item) = transfer_sites(&pool).await?;
    dest.uom = dest.case;
    let order = dest.transfer_order("to", src.site.id, 1, 3).await?;
    let line = dest.transfer_line(order, 1, item, 5, 3, 2).await?;
    sqlx::query("UPDATE transfer_order SET dispatch_at = NULL, delivery_at = NULL WHERE id = $1")
        .bind(order)
        .execute(&pool)
        .await?;
    let future = dest.transfer_order("future", src.site.id, 300, 305).await?;
    let later = dest.transfer_line(future, 1, item, 1, 0, 0).await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.supplies.len(), 3);
    let mut legs = s.supplies.iter().filter(|r| r.id == key(line));
    let transit = legs.next().ok_or("missing transit")?;
    assert_eq!(transit.supply_type, SupplyType::TransferInTransit);
    assert_eq!(transit.remaining_qty, 12.into());
    assert_eq!(transit.received_qty, Decimal::ZERO);
    assert!(!transit.started);
    let awaiting = legs.next().ok_or("missing dispatch")?;
    assert_eq!(awaiting.remaining_qty, 24.into());
    assert_eq!(awaiting.received_qty, 36.into());
    assert!(!awaiting.started);
    assert_eq!(awaiting.fixed_receipt_date, None);
    assert_eq!(awaiting.available_date, None);
    assert_eq!(awaiting.remaining_run_days, Some(8));
    assert!(s.supplies.iter().any(|r| r.id == key(later)));
    assert_eq!(s.demands.len(), 1);
    assert_eq!(s.demands[0].need_date, day(0));
    assert_eq!(s.demands[0].quantity, 24.into());
    Ok(())
}

// Seed a frozen Friday-to-Tuesday order with one day of processing.
async fn firm_planned_order(f: &Fixture, source: Uuid, status: &str) -> sqlx::Result<Uuid> {
    let converted = if status == "converted" {
        let item = sqlx::query_scalar("SELECT item_id FROM item_source WHERE id = $1")
            .bind(source)
            .fetch_one(&f.pool)
            .await?;
        Some(f.work_order("converted", item, 10, 10, 4, 8).await?.id)
    } else {
        None
    };
    sqlx::query_scalar(
        "INSERT INTO mrp_firm_planned_order
             (id, origin_run_id, origin_planned_order_id, item_id, site_location_id, demand_pool_id,
              item_source_id, order_type, vendor_id, src_site_location_id, bom_id, bom_revision_id,
              quantity, start_qty, release_date, receipt_date, available_date, status, converted_work_order_id)
         SELECT uuidv7(), uuidv7(), uuidv7(), item_id, site_location_id, $2, id,
                CASE source_type WHEN 'buy' THEN 'purchase' WHEN 'make' THEN 'work' ELSE 'transfer' END,
                vendor_id, src_site_location_id, bom_id, bom_revision_id, 10, 10, $3, $4, $5, $6, $7
         FROM item_source WHERE id = $1 RETURNING id",
    )
    .bind(source)
    .bind(f.demand_pool)
    .bind(day(4))
    .bind(day(8))
    .bind(day(9))
    .bind(status)
    .bind(converted)
    .fetch_one(&f.pool)
    .await
}

async fn frozen_line(
    f: &Fixture,
    parent: Uuid,
    number: i32,
    item: Uuid,
    component: Option<Uuid>,
    need: i32,
) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO mrp_firm_planned_order_line
             (id, firm_planned_order_id, line_number, line_type, item_id,
              site_location_id, demand_pool_id,
              bom_operation_line_id, quantity, need_date)
         VALUES (uuidv7(), $1, $2, $3, $4, $5, $6, $7, 5, $8) RETURNING id",
    )
    .bind(parent)
    .bind(number)
    .bind(if component.is_some() {
        "component"
    } else {
        "transfer_dispatch"
    })
    .bind(item)
    .bind(f.site.id)
    .bind(f.demand_pool)
    .bind(component)
    .bind(day(need))
    .fetch_one(&f.pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_firmed_orders_and_their_frozen_inputs_survive(pool: PgPool) -> TestResult {
    let (dest, src, part) = transfer_sites(&pool).await?;
    sqlx::query("UPDATE calendar SET workday_mask = 31 WHERE id = $1")
        .bind(dest.site.calendar)
        .execute(&pool)
        .await?;
    let assembly = dest.item("assembly").await?;
    let motor = dest.item("motor").await?;
    let buy = dest.buy(motor, 1).await?;
    let bom = dest.bom("bom", assembly).await?;
    let component = dest.component(bom, 1, motor, 99, 100).await?;
    let make = dest.make(assembly, bom, 12).await?;
    let transfer = sqlx::query_scalar(
        "SELECT id FROM item_source WHERE item_id = $1 AND site_location_id = $2",
    )
    .bind(part)
    .bind(dest.site.id)
    .fetch_one(&pool)
    .await?;

    let work = firm_planned_order(&dest, make, "firmed").await?;
    let purchase = firm_planned_order(&dest, buy, "firmed").await?;
    let movement = firm_planned_order(&dest, transfer, "firmed").await?;
    let mut expected = Vec::new();
    for n in [1, 2] {
        let input = frozen_line(&dest, work, n, motor, Some(component), 4).await?;
        expected.push((input, work, n, node(&dest, motor), Some(key(component))));
        let dispatch = frozen_line(&src, movement, n, part, None, 4).await?;
        expected.push((dispatch, movement, n, node(&src, part), None));
    }
    frozen_line(&dest, work, 3, motor, Some(component), 300).await?;
    for status in ["converted", "cancelled"] {
        let retired = firm_planned_order(&dest, make, status).await?;
        frozen_line(&dest, retired, 1, motor, Some(component), 4).await?;
    }

    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.supplies.len(), 3);
    for (id, item, order_type, days, origin) in [
        (work, assembly, OrderType::Work, Some(2), None),
        (
            movement,
            part,
            OrderType::Transfer,
            Some(4),
            Some(key(src.site.id)),
        ),
        (purchase, motor, OrderType::Purchase, None, None),
    ] {
        let row = s
            .supplies
            .iter()
            .find(|r| r.id == key(id))
            .ok_or("missing firm planned order")?;
        assert_eq!(row.supply_type, SupplyType::FirmPlannedOrder);
        assert_eq!(row.durable_key, format!("order:{id}"));
        assert_eq!(row.node, node(&dest, item));
        assert_eq!(row.firm_planned_order_type, Some(order_type));
        assert_eq!(row.src_site_location_id, origin);
        assert_eq!(row.remaining_qty, 10.into());
        assert_eq!(row.start_date, Some(day(4)));
        assert_eq!(row.fixed_receipt_date, Some(day(8)));
        assert_eq!(row.available_date, Some(day(9)));
        assert_eq!(row.gr_processing_days, 1);
        assert_eq!(row.remaining_run_days, days);
    }
    assert_eq!(s.demands.len(), expected.len());
    for (id, parent, n, node, lineage) in expected {
        let row = s
            .demands
            .iter()
            .find(|r| r.demand == DemandRef::FirmPlannedOrderLine(key(id)))
            .ok_or("missing frozen input")?;
        assert_eq!(row.durable_key, format!("order:{parent}/{n:010}"));
        assert_eq!(row.node, node);
        assert_eq!(row.need_date, day(4));
        assert_eq!(row.quantity, 5.into());
        assert_eq!(row.bom_operation_line_id, lineage);
        assert_eq!(
            row.enables_supply,
            Some(EnabledSupply::FirmPlannedOrder(key(parent)))
        );
    }
    plan(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn first_firm_planned_order_line_gets_the_motor_for_both_uuid_orders(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let assembly = f.item("assembly").await?;
    let motor = f.item("motor").await?;
    f.buy(motor, 1).await?;
    f.stock("motor", motor, 1).await?;
    let bom = f.bom("bom", assembly).await?;
    let component = f.component(bom, 1, motor, 1, 100).await?;
    let make = f.make(assembly, bom, 4).await?;
    let work = firm_planned_order(&f, make, "firmed").await?;
    let low = Uuid::from_u128(1);
    let high = Uuid::from_u128(2);
    for (first, second) in [(low, high), (high, low)] {
        sqlx::query(
            "INSERT INTO mrp_firm_planned_order_line
                 (id, firm_planned_order_id, line_number, line_type, item_id, site_location_id,
                  demand_pool_id, bom_operation_line_id, quantity, need_date)
             VALUES ($1, $3, 1, 'component', $4, $5, $6, $7, 1, $8),
                    ($2, $3, 2, 'component', $4, $5, $6, $7, 1, $8)",
        )
        .bind(first)
        .bind(second)
        .bind(work)
        .bind(motor)
        .bind(f.site.id)
        .bind(f.demand_pool)
        .bind(component)
        .bind(day(2))
        .execute(&pool)
        .await?;

        let result = plan(&extract(&pool, &options()).await?.snapshot)?;
        let stock = SupplyRef::AggregatedInventory(node(&f, motor));
        let peg = result
            .peggings
            .iter()
            .find(|p| p.supply == stock)
            .ok_or("missing stock peg")?;
        assert_eq!(peg.pegged_qty, Decimal::ONE);
        let requirement = result
            .requirements
            .iter()
            .find(|r| r.id == peg.requirement_id)
            .ok_or("missing pegged requirement")?;
        assert_eq!(
            requirement.demand,
            DemandRef::FirmPlannedOrderLine(key(first)),
            "line 1 must get the motor"
        );

        sqlx::query("DELETE FROM mrp_firm_planned_order_line WHERE firm_planned_order_id = $1")
            .bind(work)
            .execute(&pool)
            .await?;
    }
    Ok(())
}

// Daily calendar, calculation horizon D6 and a three-day lookback.
async fn forecast_window(pool: &PgPool) -> sqlx::Result<(Fixture, Uuid, ExtractOptions)> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 1).await?;
    sqlx::query(
        "UPDATE item_planning_policy SET forecast_consume_back_days = 3,
         forecast_consume_fwd_days = 2 WHERE item_id = $1",
    )
    .bind(item)
    .execute(pool)
    .await?;
    let mut opts = options();
    opts.display_horizon_days = 5;
    Ok((f, item, opts))
}

#[sqlx::test(migrations = "../../migrations")]
async fn unconsumed_forecast_before_the_lookback_creates_no_demand(pool: PgPool) -> TestResult {
    let (f, item, opts) = forecast_window(&pool).await?;
    let old = f.forecast(item, "baseline", 100, -4).await?;
    let first = f.forecast(item, "baseline", 1, -3).await?;

    let snapshot = extract(&pool, &opts).await?.snapshot;
    assert_eq!(snapshot.demands.len(), 2);
    let result = plan(&snapshot)?;
    let expired = result.requirement(&DemandRef::Forecast(key(old)));
    assert_eq!(expired.map(|r| r.required_qty), None);
    let residual = result
        .requirement(&DemandRef::Forecast(key(first)))
        .ok_or("missing forecast at the lookback boundary")?;
    assert_eq!(residual.need_date, day(-3));
    assert_eq!(residual.required_qty, Decimal::ONE);
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, Decimal::ONE);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fulfilled_sale_keeps_its_original_bucket_across_regeneration(pool: PgPool) -> TestResult {
    let (f, item, mut opts) = forecast_window(&pool).await?;
    let first = f.forecast(item, "baseline", 1, 0).await?;
    let later = f.forecast(item, "baseline", 1, 1).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 1, 1, 0)
        .await?;

    for today in [3, 4] {
        opts.snapshot_at = at(today);
        let result = plan(&extract(&pool, &opts).await?.snapshot)?;
        assert!(
            result
                .requirement(&DemandRef::Forecast(key(first)))
                .is_none()
        );
        let residual = result.requirement(&DemandRef::Forecast(key(later)));
        assert_eq!(
            residual.map(|r| r.required_qty),
            Some(Decimal::ONE),
            "Day {today}"
        );
        assert_eq!(result.requirements[0].need_date, day(1));
    }

    // Competition can extend further back than a single sale's window.
    // D0 takes D0, D1 takes D1 and D2 must therefore consume D4.
    f.forecast(item, "baseline", 1, 4).await?;
    let sales = f.sales_order("competing").await?;
    f.sales_line(sales, 1, item, 1, 1, 1).await?;
    f.sales_line(sales, 2, item, 1, 1, 2).await?;
    for today in [0, 7] {
        opts.snapshot_at = at(today);
        let result = plan(&extract(&pool, &opts).await?.snapshot)?;
        assert!(result.requirements.is_empty(), "Day {today}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fulfilled_sale_after_cutoff_consumes_the_same_bucket_as_a_long_run(
    pool: PgPool,
) -> TestResult {
    let (f, item, mut opts) = forecast_window(&pool).await?;
    let last = f.forecast(item, "baseline", 1, 6).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 1, 1, 7)
        .await?;

    for horizon in [10, 5] {
        opts.display_horizon_days = horizon;
        let s = extract(&pool, &opts).await?.snapshot;
        let result = plan(&s)?;
        let residual = result.requirement(&DemandRef::Forecast(key(last)));
        assert_eq!(
            residual.map(|r| r.required_qty),
            None,
            "cutoff {}",
            s.calc_horizon_date
        );
        assert!(result.requirements.is_empty());
        assert!(result.planned_orders.is_empty());
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shipped_sale_after_horizon_prefers_its_same_day_forecast(pool: PgPool) -> TestResult {
    let (f, item, opts) = forecast_window(&pool).await?;
    let last = f.forecast(item, "baseline", 5, 6).await?;
    f.forecast(item, "baseline", 6, 7).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 5, 5, 7)
        .await?;

    let s = extract(&pool, &opts).await?.snapshot;
    assert_eq!(s.calc_horizon_date, day(6));
    assert_eq!(s.demands.len(), 3);
    let result = plan(&s)?;
    assert_eq!(result.requirements.len(), 1);
    assert_eq!(
        result.requirements[0].demand,
        DemandRef::Forecast(key(last))
    );
    assert_eq!(result.requirements[0].need_date, day(6));
    assert_eq!(result.requirements[0].required_qty, 5.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn future_partial_sale_reserves_stock_and_consumes_forecast_once(pool: PgPool) -> TestResult {
    use common::allocation::{Demand, Supply};

    let (f, item, opts) = forecast_window(&pool).await?;
    let last = f.forecast(item, "baseline", 8, 6).await?;
    let stock = f.stock("bin", item, 3).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 5, 2, 9)
        .await?;
    f.lock(
        f.allocation("locks").await?,
        1,
        item,
        Supply::Inventory(&stock),
        Demand::Sales(sale, None),
        3,
    )
    .await?;

    let data = extract(&pool, &opts).await?;
    assert!(data.warnings.is_empty());
    let s = data.snapshot;
    assert_eq!(s.calc_horizon_date, day(6));
    assert_eq!(s.demands.len(), 2);
    assert!(s.hard_allocations.is_empty());
    assert!(s.opening_stock[0].free_qty.is_zero());
    assert_eq!(s.opening_stock[0].hard_inventory[&ExtKey(stock)], 3.into());
    let result = plan(&s)?;
    assert_eq!(result.requirements.len(), 1);
    assert_eq!(
        result.requirements[0].demand,
        DemandRef::Forecast(key(last))
    );
    assert_eq!(result.requirements[0].required_qty, 3.into());
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].quantity, 3.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn forecast_scenario_scope_pool_and_inclusive_consumption_bounds(pool: PgPool) -> TestResult {
    let (f, item, mut opts) = forecast_window(&pool).await?;
    opts.forecast_scenario = "growth".into();
    opts.scope_subsidiary_id = Some(f.site.subsidiary);
    let mut other = Fixture::named(pool.clone(), "other").await?;
    let foreign = other.item("gear").await?;
    other.forecast(foreign, "growth", 1, 0).await?;
    other.order_status = "closed";
    other
        .sales_line(other.sales_order("sale").await?, 1, foreign, 1, 1, 0)
        .await?;
    // Excluded rows must not even require compatible units.
    let mut project = f.clone();
    project.demand_pool = f.project_pool("project").await?;
    project.uom = other.uom;
    project.forecast(item, "growth", 3, 0).await?;
    f.forecast(item, "baseline", 6, 0).await?;
    f.forecast(item, "growth", 0, 0).await?;
    f.forecast(item, "growth", 1, -4).await?;
    f.forecast(item, "growth", 1, 7).await?;
    let first = f.forecast(item, "growth", 7, -3).await?;
    let last = f.forecast(item, "growth", 8, 6).await?;
    let so = f.sales_order("sale").await?;
    let early = f.sales_line(so, 1, item, 4, 4, -6).await?;
    let past = f.sales_line(so, 2, item, 3, 3, -5).await?;
    let at_horizon = f.sales_line(so, 3, item, 2, 2, 6).await?;
    let future = f.sales_line(so, 4, item, 1, 1, 7).await?;

    let s = extract(&pool, &opts).await?.snapshot;
    assert_eq!(s.calc_horizon_date, day(6));
    assert_eq!(s.demands.len(), 8);
    for (id, due, qty) in [
        (early, -6, 4),
        (past, -5, 3),
        (at_horizon, 6, 2),
        (future, 7, 1),
    ] {
        let sale = s
            .demands
            .iter()
            .find(|d| d.demand == DemandRef::SalesOrderLine(key(id)))
            .ok_or("missing fulfilled sale")?;
        assert_eq!(sale.need_date, day(due));
        assert!(sale.quantity.is_zero());
        assert_eq!(sale.fulfilled_qty, qty.into());
    }
    let result = plan(&s)?;
    assert_eq!(result.requirements.len(), 2);
    for (id, due, qty) in [(first, -3, 4), (last, 6, 6)] {
        let demand = DemandRef::Forecast(key(id));
        let bucket = s
            .demands
            .iter()
            .find(|d| d.demand == demand)
            .ok_or("missing bucket")?;
        assert_eq!(
            bucket.durable_key,
            format!("forecast:growth\0test-gear\0test-site\0{}", day(due))
        );
        let req = result.requirement(&demand).ok_or("missing forecast")?;
        assert_eq!(req.need_date, day(due));
        assert_eq!(req.required_qty, qty.into());
    }
    sqlx::query("UPDATE demand_forecast SET uom_id = $2 WHERE id = $1")
        .bind(first)
        .bind(other.uom)
        .execute(&pool)
        .await?;
    assert!(extract(&pool, &opts).await.is_err_and(|e| e.is_wrong_uom()));
    Ok(())
}

async fn undated_partial_sale(
    pool: &PgPool,
    status: &'static str,
) -> sqlx::Result<(Fixture, Uuid, Uuid)> {
    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 0).await?;
    sqlx::query(
        "UPDATE item_planning_policy SET forecast_consume_back_days = 0,
         forecast_consume_fwd_days = 0 WHERE item_id = $1",
    )
    .bind(item)
    .execute(pool)
    .await?;
    let bucket = f.forecast(item, "baseline", 10, 0).await?;
    let so = f.sales_order("sale").await?;
    f.order_status = status;
    let line = f.sales_line(so, 1, item, 10, 4, 0).await?;
    sqlx::query(
        "UPDATE sales_order_line SET promised_at = NULL, requested_at = NULL WHERE id = $1",
    )
    .bind(line)
    .execute(pool)
    .await?;
    Ok((f, line, bucket))
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_168_undated_open_sale_consumes_forecast_like_a_sale_due_today(
    pool: PgPool,
) -> TestResult {
    let (_, line, _) = undated_partial_sale(&pool, "open").await?;
    let undated = plan(&extract(&pool, &options()).await?.snapshot)?;
    sqlx::query("UPDATE sales_order_line SET promised_at = $2 WHERE id = $1")
        .bind(line)
        .bind(snapshot_at())
        .execute(&pool)
        .await?;
    let dated = plan(&extract(&pool, &options()).await?.snapshot)?;
    for (case, result) in [("undated", undated), ("dated", dated)] {
        assert_eq!(result.requirements.len(), 1, "{case}");
        let sale = &result.requirements[0];
        assert_eq!(sale.demand, DemandRef::SalesOrderLine(key(line)), "{case}");
        assert_eq!(sale.required_qty, 6.into(), "{case}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_169_undated_sale_with_a_closed_release_consumes_only_open_units_today(
    pool: PgPool,
) -> TestResult {
    let (mut f, line, bucket) = undated_partial_sale(&pool, "open").await?;
    f.order_status = "closed";
    f.sales_release(line, 1, 2, -1).await?;

    let result = plan(&extract(&pool, &options()).await?.snapshot)?;
    assert_eq!(result.requirements.len(), 2);
    let sale = result
        .requirement(&DemandRef::SalesOrderLine(key(line)))
        .ok_or("expected one sales line requirement")?;
    assert_eq!(sale.required_qty, 6.into());
    let forecast = result
        .requirement(&DemandRef::Forecast(key(bucket)))
        .ok_or("expected one forecast requirement")?;
    assert_eq!(forecast.required_qty, 4.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_170_undated_closed_sale_leaves_the_snapshot_forecast_intact(
    pool: PgPool,
) -> TestResult {
    let (_, _, bucket) = undated_partial_sale(&pool, "closed").await?;
    let result = plan(&extract(&pool, &options()).await?.snapshot)?;
    assert_eq!(result.requirements.len(), 1);
    let forecast = result
        .requirement(&DemandRef::Forecast(key(bucket)))
        .ok_or("missing forecast")?;
    assert_eq!(forecast.required_qty, 10.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_dated_fulfillment_consumes_forecast_on_closed_lines(pool: PgPool) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 0).await?;
    let bucket = f.forecast(item, "baseline", 10, 1).await?;
    let so = f.sales_order("sale").await?;
    f.order_status = "closed";
    let partial = f.sales_line(so, 1, item, 8, 3, 1).await?;
    let undated = f.sales_line(so, 2, item, 5, 5, 1).await?;
    sqlx::query(
        "UPDATE sales_order_line SET promised_at = NULL, requested_at = NULL WHERE id = $1",
    )
    .bind(undated)
    .execute(&pool)
    .await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.demands.len(), 2);
    let sale = s
        .demands
        .iter()
        .find(|d| d.demand == DemandRef::SalesOrderLine(key(partial)))
        .ok_or("missing partial shipment")?;
    assert_eq!(sale.fulfilled_qty, 3.into());
    assert!(sale.quantity.is_zero());
    let result = plan(&s)?;
    assert_eq!(result.requirements.len(), 1);
    let forecast = result
        .requirement(&DemandRef::Forecast(key(bucket)))
        .ok_or("missing forecast")?;
    assert_eq!(forecast.required_qty, 7.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn forecast_consumes_fulfilled_releases_and_residual_once_in_base_units(
    pool: PgPool,
) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 0).await?;
    let bucket = f.forecast(item, "baseline", 100, 1).await?;
    f.uom = f.case;
    let so = f.sales_order("sale").await?;
    let line = f.sales_line(so, 1, item, 6, 4, 1).await?;
    f.order_status = "closed";
    f.sales_release(line, 1, 1, -20).await?;
    let closed = f.sales_release(line, 2, 2, -1).await?;
    f.order_status = "open";
    let partial = f.sales_release(line, 3, 2, 0).await?;
    let residual = f.sales_line(so, 2, item, 2, 1, 2).await?;
    let old = f.sales_line(so, 3, item, 2, 1, -20).await?;
    let snapshot = extract(&pool, &options()).await?.snapshot;
    assert_eq!(snapshot.demands.len(), 6);
    for (demand, open, fulfilled) in [
        (DemandRef::SalesOrderLineRelease(key(closed)), 0, 24),
        (DemandRef::SalesOrderLineRelease(key(partial)), 12, 12),
        (DemandRef::SalesOrderLine(key(line)), 12, 0),
        (DemandRef::SalesOrderLine(key(residual)), 12, 12),
        (DemandRef::SalesOrderLine(key(old)), 12, 0),
    ] {
        let row = snapshot
            .demands
            .iter()
            .find(|d| d.demand == demand)
            .ok_or("missing sale")?;
        assert_eq!(row.quantity, open.into());
        assert_eq!(row.fulfilled_qty, fulfilled.into());
    }
    // Four cases shipped and three open within the bucket's window.
    let result = plan(&snapshot)?;
    let forecast = result
        .requirement(&DemandRef::Forecast(key(bucket)))
        .ok_or("missing forecast")?;
    assert_eq!(forecast.required_qty, 16.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inactive_source_stays_with_its_firm_order_only(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    let old = f.buy(item, 300).await?;
    let firm = firm_planned_order(&f, old, "firmed").await?;
    sqlx::query("UPDATE item_source SET active = false WHERE id = $1")
        .bind(old)
        .execute(&pool)
        .await?;
    let current = f.buy(item, 2).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 12, 0, 9)
        .await?;

    let s = extract(&pool, &options()).await?.snapshot;
    assert!(s.sources.iter().any(|r| r.id == key(old) && !r.active));
    assert_eq!(s.calc_horizon_date, day(182));
    assert_eq!(s.supplies[0].id, key(firm));
    assert_eq!(s.supplies[0].item_source_id, Some(key(old)));
    let result = plan(&s)?;
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].item_source_id, key(current));
    assert_eq!(result.planned_orders[0].quantity, 2.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inactive_firm_transfer_source_never_supplies_a_fallback_duration(
    pool: PgPool,
) -> TestResult {
    let (dest, src, item) = transfer_sites(&pool).await?;
    let old = sqlx::query_scalar(
        "UPDATE item_source SET active = false WHERE item_id = $1 AND site_location_id = $2 RETURNING id",
    )
    .bind(item)
    .bind(dest.site.id)
    .fetch_one(&pool)
    .await?;
    firm_planned_order(&dest, old, "firmed").await?;
    let order = dest.transfer_order("to", src.site.id, 1, 3).await?;
    let line = dest.transfer_line(order, 1, item, 5, 0, 0).await?;
    sqlx::query("UPDATE transfer_order SET delivery_at = NULL WHERE id = $1")
        .bind(order)
        .execute(&pool)
        .await?;

    let duration = async || -> Result<_, Box<dyn std::error::Error + Send + Sync>> {
        let s = extract(&pool, &options()).await?.snapshot;
        let leg = s
            .supplies
            .iter()
            .find(|r| r.id == key(line))
            .ok_or("missing dispatch")?;
        Ok(leg.remaining_run_days)
    };
    let alone = duration().await?;
    dest.transfer(item, src.site.id, 3).await?;
    let replaced = duration().await?;
    assert_eq!((alone, replaced), (None, Some(3)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn expired_firm_make_needs_no_current_shift_calendar(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let gear = f.item("gear").await?;
    let bom = f.bom("pump", pump).await?;
    let line = f.component(bom, 1, gear, 99, 100).await?;
    let old = f.make(pump, bom, 4).await?;
    let firm = firm_planned_order(&f, old, "firmed").await?;
    let input = frozen_line(&f, firm, 1, gear, Some(line), 4).await?;
    sqlx::query("UPDATE item_source SET expiration_at = $2 WHERE id = $1")
        .bind(old)
        .bind(at(-1))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE bom_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    f.buy(pump, 1).await?;
    f.buy(gear, 1).await?;
    f.sales_line(f.sales_order("sale").await?, 1, pump, 10, 0, 9)
        .await?;

    let s = extract(&pool, &options()).await?.snapshot;
    assert!(s.boms.is_empty());
    let receipt = &s.supplies[0];
    assert_eq!(receipt.item_source_id, Some(key(old)));
    assert_eq!(receipt.start_date, Some(day(4)));
    assert_eq!(receipt.fixed_receipt_date, Some(day(8)));
    assert_eq!(receipt.available_date, Some(day(9)));
    let result = plan(&s)?;
    let frozen = result
        .requirement(&DemandRef::FirmPlannedOrderLine(key(input)))
        .ok_or("missing frozen component")?;
    assert_eq!((frozen.required_qty, frozen.need_date), (5.into(), day(4)));
    assert_eq!(result.planned_orders.len(), 1);
    assert_eq!(result.planned_orders[0].node, node(&f, gear));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_30_undated_sale_warns_and_stays_due_today(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("bike").await?;
    f.buy(item, 1).await?;
    f.sales_line(f.sales_order("sale").await?, 7, item, 4, 0, 0)
        .await?;
    let dated = extract(&pool, &options()).await?;
    sqlx::query("UPDATE sales_order_line SET promised_at=NULL, requested_at=NULL")
        .execute(&pool)
        .await?;
    let today = extract(&pool, &options()).await?;
    assert_eq!(dated.snapshot.demands, today.snapshot.demands);
    assert_eq!(today.warnings.len(), dated.warnings.len() + 1);
    assert!(today.warnings.iter().any(|w| w.contains("test-sale")
        && w.contains("line 7")
        && w.contains("test-bike")
        && w.contains("MRP plans it for today")));
    Ok(())
}
