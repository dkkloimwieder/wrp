mod common;

use common::allocation::{Demand, Supply};
use common::planning::{LotLimits, Policy};
use common::{Fixture, snapshot_at};
use mrp_core::fixture::day;
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[sqlx::test(migrations = "../../migrations")]
async fn draft_work_order_and_operation_are_created_atomically(pool: PgPool) -> sqlx::Result<()> {
    let mut f = Fixture::new(pool.clone()).await?;
    f.order_status = "draft";
    let item = f.item("pump").await?;

    // Only the operation references the work center. A failed insert must free the order number.
    let mut invalid = f.clone();
    invalid.site.work_center = Uuid::nil();
    let failed = invalid.work_order("WO", item, 10, 0, 1, 3).await;
    assert_eq!(
        failed
            .as_ref()
            .err()
            .and_then(sqlx::Error::as_database_error)
            .and_then(|e| e.code())
            .as_deref(),
        Some("23503"),
        "missing work center returned {failed:?}"
    );

    let order = f.work_order("WO", item, 10, 0, 1, 3).await?;
    let statuses: (String, String) = sqlx::query_as(
        "SELECT ws.code, os.code FROM work_order w
         JOIN work_order_status ws ON ws.id = w.status_id
         JOIN work_order_operation o ON o.work_order_id = w.id
         JOIN work_order_operation_status os ON os.id = o.status_id
         WHERE w.id = $1 AND o.id = $2",
    )
    .bind(order.id)
    .bind(order.operation)
    .fetch_one(&pool)
    .await?;
    assert_eq!(statuses, ("draft".into(), "open".into()));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn draft_purchase_and_sales_orders_are_unissued(pool: PgPool) -> sqlx::Result<()> {
    type IssuedAt = Option<chrono::DateTime<chrono::Utc>>;
    let mut f = Fixture::new(pool.clone()).await?;
    for (status, issued_at) in [("draft", None), ("open", Some(snapshot_at()))] {
        f.order_status = status;
        let po = f.purchase_order(status).await?;
        let so = f.sales_order(status).await?;
        let dates: (IssuedAt, IssuedAt) = sqlx::query_as(
            "SELECT p.issued_at, s.issued_at FROM purchase_order p CROSS JOIN sales_order s
             WHERE p.id = $1 AND s.id = $2",
        )
        .bind(po)
        .bind(so)
        .fetch_one(&pool)
        .await?;
        assert_eq!(dates, (issued_at, issued_at), "{status} order issuance");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_level_bom_with_scheduled_supply_and_reserved_stock(pool: PgPool) -> sqlx::Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    let seal = f.item("seal").await?;
    let wire = f.item("wire").await?;

    let assembly = f.bom("pump", pump).await?;
    f.component(assembly, 10, motor, 1, 100).await?;
    f.component(assembly, 20, seal, 2, 100).await?;
    f.make(pump, assembly, 2).await?;
    let winding = f.bom("motor", motor).await?;
    f.component(
        winding,
        10,
        wire,
        Decimal::new(125, 1),
        Decimal::new(95_238_095, 6),
    )
    .await?;
    f.make(motor, winding, 1).await?;
    f.buy(seal, 2).await?;
    f.buy(wire, 3).await?;

    let po = f.purchase_order("PO").await?;
    let purchase = f.purchase_line(po, 10, wire, 100, 20, 5).await?;
    let release = f.purchase_release(purchase, 1, 60, 3).await?;
    let so = f.sales_order("SO").await?;
    let sale = f.sales_line(so, 10, pump, 10, 0, 9).await?;
    let stock = f.stock("on-hand", pump, 4).await?;
    let allocation = f.allocation("reserved").await?;
    let lock = f
        .lock(
            allocation,
            10,
            pump,
            Supply::Inventory(&stock),
            Demand::Sales(sale, None),
            3,
        )
        .await?;

    let counts: (i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM item), (SELECT count(*) FROM item_planning_policy),
                (SELECT count(*) FROM item_source), (SELECT count(*) FROM bom),
                (SELECT count(*) FROM bom_revision), (SELECT count(*) FROM bom_operation),
                (SELECT count(*) FROM bom_operation_line)",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(counts, (4, 4, 4, 2, 2, 2, 3));

    let numbers: (String, String, String) = sqlx::query_as(
        "SELECT r.number, o.number, l.number FROM bom_revision r
         JOIN bom_operation o ON o.bom_revision_id = r.id
         JOIN bom_operation_line l ON l.bom_operation_id = o.id
         WHERE r.id = $1 AND l.line_number = 20",
    )
    .bind(assembly.revision)
    .fetch_one(&pool)
    .await?;
    assert_eq!(numbers.0, "test-pump-test-site-A");
    assert_eq!(numbers.1, "test-pump-test-site-A-10");
    assert_eq!(numbers.2, "test-pump-test-site-A-10-20");

    let inputs: Vec<(Uuid, Uuid, Decimal, Decimal)> = sqlx::query_as(
        "SELECT s.item_id, l.item_id, l.quantity_per_unit, l.component_yield_pct
         FROM item_source s JOIN bom_item i USING (bom_id, item_id)
         JOIN bom_site b USING (bom_id, site_location_id)
         JOIN bom_revision r ON r.id = s.bom_revision_id AND r.bom_id = b.bom_id
         JOIN bom_operation o ON o.bom_revision_id = r.id
         JOIN bom_operation_line l ON l.bom_operation_id = o.id
         JOIN bom_operation_line_type t ON t.id = l.type_id
         WHERE s.source_type = 'make' AND t.code = 'input'
         ORDER BY r.number, l.line_number",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        inputs,
        vec![
            (
                motor,
                wire,
                Decimal::new(125, 1),
                Decimal::new(95_238_095, 6)
            ),
            (pump, motor, 1.into(), 100.into()),
            (pump, seal, 2.into(), 100.into())
        ]
    );

    let line = sqlx::query(
        "SELECT p.ordered_quantity, p.received_quantity, r.quantity, r.number,
                p.promised_at, r.scheduled_at, s.code, rs.code AS release_status
         FROM purchase_order_line p
         JOIN purchase_order_line_release r ON r.purchase_order_line_id = p.id
         JOIN purchase_order_line_status s ON s.id = p.status_id
         JOIN purchase_order_line_release_status rs ON rs.id = r.status_id
         WHERE r.id = $1 AND p.id = $2 AND p.item_id = $3",
    )
    .bind(release)
    .bind(purchase)
    .bind(wire)
    .fetch_one(&pool)
    .await?;
    assert_eq!(line.get::<&str, _>("number"), "test-PO-10-1");
    assert_eq!(line.get::<&str, _>("code"), "open");
    assert_eq!(line.get::<&str, _>("release_status"), "open");
    assert_eq!(
        line.get::<Decimal, _>("ordered_quantity"),
        Decimal::from(100)
    );
    assert_eq!(
        line.get::<Decimal, _>("received_quantity"),
        Decimal::from(20)
    );
    assert_eq!(line.get::<Decimal, _>("quantity"), Decimal::from(60));
    assert_eq!(
        line.get::<chrono::DateTime<chrono::Utc>, _>("promised_at")
            .date_naive(),
        day(5)
    );
    assert_eq!(
        line.get::<chrono::DateTime<chrono::Utc>, _>("scheduled_at")
            .date_naive(),
        day(3)
    );

    let reserved: (Uuid, Uuid, Decimal, Decimal, String, chrono::NaiveDate) = sqlx::query_as(
        "SELECT a.item_id, a.demand_pool_id, i.quantity, a.quantity, st.code,
                (s.requested_at AT TIME ZONE 'UTC')::date
         FROM allocation_line a
         JOIN inventory i ON (i.id, i.item_id, i.demand_pool_id) =
                             (a.supply_inventory_id, a.item_id, a.demand_pool_id)
         JOIN sales_order_line s ON (s.id, s.item_id, s.demand_pool_id) =
                                    (a.demand_sales_order_line_id, a.item_id, a.demand_pool_id)
         JOIN allocation_line_status st ON st.id = a.status_id
         WHERE a.id = $1 AND i.id = $2 AND s.id = $3",
    )
    .bind(lock)
    .bind(&stock)
    .bind(sale)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        reserved,
        (
            pump,
            f.demand_pool,
            4.into(),
            3.into(),
            "active".into(),
            day(9)
        )
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn partial_transfer_supplies_a_work_order_at_a_second_site(pool: PgPool) -> sqlx::Result<()> {
    let origin = Fixture::new(pool.clone()).await?;
    let mut dest = origin.clone();
    dest.site = origin.site("assembly", origin.site.subsidiary, 31).await?;
    let part = origin.item("motor").await?;
    origin.buy(part, 1).await?;
    let batch = origin.work_order("motors", part, 20, 8, -3, 0).await?;
    dest.policy(part, Policy::default()).await?;
    dest.transfer(part, origin.site.id, 2).await?;
    let order = dest.transfer_order("TO", origin.site.id, -1, 1).await?;
    let line = dest.transfer_line(order, 10, part, 20, 8, 3).await?;
    let dispatch = origin.allocation("dispatch").await?;
    origin
        .lock(
            dispatch,
            10,
            part,
            Supply::Work(batch.id),
            Demand::Transfer(line),
            12,
        )
        .await?;

    let pump = dest.item("pump").await?;
    dest.policy(
        pump,
        Policy {
            requires_engineering_def: true,
            ..Policy::default()
        },
    )
    .await?;
    let job = dest.work_order("WO", pump, 10, 3, 2, 6).await?;
    let input = dest.work_order_input(job, 10, part, 20, 6, 100).await?;
    let inspection = dest.inspection_stock("quarantine", part, 3).await?;
    let allocation = dest.allocation("input").await?;
    dest.lock(
        allocation,
        10,
        part,
        Supply::Transfer(line),
        Demand::WorkInput(input),
        5,
    )
    .await?;
    dest.lock(
        allocation,
        20,
        part,
        Supply::Inventory(&inspection),
        Demand::WorkInput(input),
        3,
    )
    .await?;

    let transfer: (
        Uuid,
        Uuid,
        chrono::NaiveDate,
        chrono::NaiveDate,
        Decimal,
        Decimal,
    ) = sqlx::query_as(
        "SELECT t.src_site_location_id, t.dst_site_location_id,
                (t.dispatch_at AT TIME ZONE 'UTC')::date, (t.delivery_at AT TIME ZONE 'UTC')::date,
                l.quantity - l.fulfilled_quantity, l.fulfilled_quantity - l.received_quantity
         FROM transfer_order t JOIN transfer_order_line l ON l.transfer_order_id = t.id
         JOIN item_source s ON s.item_id = l.item_id AND s.site_location_id = t.dst_site_location_id
                           AND s.src_site_location_id = t.src_site_location_id
         JOIN allocation_line a ON a.demand_transfer_order_line_id = l.id
         WHERE l.id = $1 AND s.source_type = 'transfer' AND s.lead_time_days = 2
           AND a.supply_work_order_id = $2 AND a.quantity = 12",
    )
    .bind(line)
    .bind(batch.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        transfer,
        (
            origin.site.id,
            dest.site.id,
            day(-1),
            day(1),
            12.into(),
            5.into()
        )
    );

    let remaining: (Decimal, Decimal, chrono::NaiveDate, bool) = sqlx::query_as(
        "SELECT w.quantity - w.built_quantity, l.expected_quantity - l.consumed_quantity,
                (o.planned_start_at AT TIME ZONE 'UTC')::date, p.requires_engineering_def
         FROM work_order w JOIN work_order_operation o ON o.work_order_id = w.id
         JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
         JOIN item_planning_policy p ON p.item_id = w.item_id
                                    AND p.site_location_id = w.site_location_id
         WHERE w.id = $1 AND l.id = $2 AND w.site_location_id = $3",
    )
    .bind(job.id)
    .bind(input)
    .bind(dest.site.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(remaining, (7.into(), 14.into(), day(2), true));

    let blocked: (bool, String, Decimal) = sqlx::query_as(
        "SELECT t.nettable, s.code, i.quantity FROM inventory i
         JOIN inventory_status s ON s.id = i.status_id
         JOIN location l ON l.id = i.location_id JOIN location_type t ON t.id = l.type_id
         WHERE i.id = $1 AND l.site_location_id = $2",
    )
    .bind(inspection)
    .bind(dest.site.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(blocked, (false, "inspection".into(), 3.into()));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn named_fixtures_can_reuse_business_labels_in_one_database(
    pool: PgPool,
) -> sqlx::Result<()> {
    for prefix in ["north", "south"] {
        let f = Fixture::named(pool.clone(), prefix).await?;
        let item = f.item("kit").await?;
        f.policy(
            item,
            Policy {
                phantom: true,
                ..Policy::default()
            },
        )
        .await?;
        let bom = f.bom("kit", item).await?;
        f.make(item, bom, 0).await?;
        let part = f.item("bolt").await?;
        f.component(bom, 10, part, 2, 100).await?;
        f.buy(part, 1).await?;
        f.stock("bin-stock", part, 4).await?;
        let so = f.sales_order("SO").await?;
        f.sales_line(so, 10, item, 2, 0, 5).await?;
    }
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT l.number, i.number, stock.id
         FROM sales_order_line l JOIN item i ON i.id = l.item_id
         JOIN sales_order s ON s.id = l.sales_order_id
         JOIN item_planning_policy p ON p.item_id = i.id AND p.site_location_id = s.site_location_id
         JOIN location_calendar lc ON lc.site_location_id = s.site_location_id
         JOIN calendar c ON c.id = lc.calendar_id
         JOIN location loc ON loc.site_location_id = s.site_location_id
         JOIN inventory stock ON stock.location_id = loc.id
         WHERE p.phantom AND c.workday_mask = 127 ORDER BY l.number",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        rows,
        vec![
            (
                "north-SO-10".into(),
                "north-kit".into(),
                "north-bin-stock".into()
            ),
            (
                "south-SO-10".into(),
                "south-kit".into(),
                "south-bin-stock".into()
            ),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn project_reservations_can_use_different_units_and_releases(
    pool: PgPool,
) -> sqlx::Result<()> {
    let mut f = Fixture::new(pool.clone()).await?;
    let subsidiary = f.subsidiary("project-owner").await?;
    f.site = f.site("project-site", subsidiary, 127).await?;
    f.demand_pool = f.project_pool("project").await?;
    let calendar = f.calendar("weekdays", 31).await?;
    f.vendor = f.vendor("weekday-vendor", Some(calendar)).await?;
    f.customer = f.customer("project-customer").await?;
    (f.uom, f.case) = f.units("pieces").await?;
    let item = f.item("bolt").await?;
    f.buy_with_limits(
        item,
        4,
        LotLimits {
            min: 12.into(),
            max: Some(120.into()),
            multiple: Some(6.into()),
        },
    )
    .await?;
    let mut cases = f.clone();
    cases.uom = f.case;
    let po = cases.purchase_order("PO").await?;
    let purchase = cases.purchase_line(po, 10, item, 3, 1, 4).await?;
    let receipt = cases.purchase_release(purchase, 1, 2, 2).await?;
    let sale = f.sales_order("SO").await?;
    let line = f.sales_line(sale, 10, item, 16, 2, 6).await?;
    let delivery = f.sales_release(line, 1, 10, 5).await?;
    let allocation = f.allocation("orders").await?;
    let lock = f
        .lock(
            allocation,
            10,
            item,
            Supply::Purchase(purchase, Some(receipt)),
            Demand::Sales(line, Some(delivery)),
            8,
        )
        .await?;
    let stock = f.stock("project-stock", item, 3).await?;
    f.lock(
        allocation,
        20,
        item,
        Supply::Inventory(&stock),
        Demand::Sales(line, None),
        3,
    )
    .await?;

    let amounts: (Decimal, Decimal, Decimal, Uuid, Uuid) = sqlx::query_as(
        "SELECT pr.quantity * u.conversion_rate, sr.quantity, a.quantity,
                a.uom_id, a.demand_pool_id
         FROM allocation_line a
         JOIN purchase_order_line_release pr ON pr.id = a.supply_purchase_order_line_release_id
         JOIN purchase_order_line pl ON pl.id = pr.purchase_order_line_id
         JOIN unit_of_measure u ON u.id = pl.uom_id
         JOIN sales_order_line_release sr ON sr.id = a.demand_sales_order_line_release_id
         WHERE a.id = $1 AND pr.id = $2 AND sr.id = $3 AND a.created_at = $4",
    )
    .bind(lock)
    .bind(receipt)
    .bind(delivery)
    .bind(snapshot_at())
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        amounts,
        (24.into(), 10.into(), 8.into(), f.uom, f.demand_pool)
    );

    let terms: (i16, i32, Decimal, Decimal, Decimal) = sqlx::query_as(
        "SELECT c.workday_mask, s.lead_time_days, s.min_order_qty,
                s.max_order_qty, s.order_multiple
         FROM item_source s JOIN vendor_calendar vc ON vc.vendor_id = s.vendor_id
         JOIN calendar c ON c.id = vc.calendar_id
         JOIN purchase_order p ON p.vendor_id = s.vendor_id
                              AND p.site_location_id = s.site_location_id
         WHERE p.id = $1 AND s.item_id = $2 AND s.source_type = 'buy'",
    )
    .bind(po)
    .bind(item)
    .fetch_one(&pool)
    .await?;
    assert_eq!(terms, (31, 4, 12.into(), 120.into(), 6.into()));
    assert_eq!(snapshot_at().date_naive(), day(0));
    Ok(())
}
