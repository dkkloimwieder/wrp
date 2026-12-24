use sqlx::PgPool;

const FOREIGN_KEY: &str = "23503";
const UNIQUE: &str = "23505";
const CHECK: &str = "23514";

async fn rejects(pool: &PgPool, state: &str, constraint: &str, sql: &'static str) {
    let result = sqlx::query(sql).execute(pool).await;
    let error = result
        .as_ref()
        .err()
        .and_then(sqlx::Error::as_database_error);
    assert_eq!(
        error.and_then(|e| e.code()).as_deref(),
        Some(state),
        "{sql} returned {result:?}"
    );
    assert_eq!(
        error.and_then(|e| e.constraint()),
        Some(constraint),
        "{sql} returned {result:?}"
    );
}

async fn allocation(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "INSERT INTO subsidiary (number, name, status_id)
         VALUES ('CO', 'Company', (SELECT id FROM subsidiary_status WHERE code = 'active'));
         INSERT INTO location (id, subsidiary_id, number, type_id, site, site_location_id, status_id)
         SELECT site_id, (SELECT id FROM subsidiary), n, (SELECT id FROM location_type WHERE code = 'site'),
                true, site_id, (SELECT id FROM location_status WHERE code = 'active')
         FROM (VALUES (uuidv7(), 'A'), (uuidv7(), 'B')) AS sites(site_id, n);

         INSERT INTO unit_of_measure_type (code, name) VALUES ('quantity', 'Quantity');
         INSERT INTO unit_of_measure (uom_type_id, code, name, base, conversion_rate)
         VALUES ((SELECT id FROM unit_of_measure_type WHERE code = 'quantity'), 'EA', 'Each', true, 1);
         INSERT INTO item (number, name, uom_type_id, stock_uom_id, type_id, status_id)
         SELECT n, n, (SELECT uom_type_id FROM unit_of_measure WHERE code = 'EA'),
                (SELECT id FROM unit_of_measure WHERE code = 'EA'),
                (SELECT id FROM item_type WHERE code = 'inventory'),
                (SELECT id FROM item_status WHERE code = 'active')
         FROM (VALUES ('PRODUCT'), ('PART')) AS items(n);
         INSERT INTO demand_pool (number, name, type_id, status_id)
         VALUES ('PRJ', 'Project', (SELECT id FROM demand_pool_type WHERE code = 'project'),
                 (SELECT id FROM demand_pool_status WHERE code = 'active'));

         INSERT INTO allocation (number, site_location_id, type_id, status_id)
         VALUES ('AL', (SELECT id FROM location WHERE number = 'A'),
                 (SELECT id FROM allocation_type WHERE code = 'order_commit'),
                 (SELECT id FROM allocation_status WHERE code = 'active'));",
    )
    .execute(pool)
    .await?;
    Ok(())
}

// AL-10 reserves on-hand stock. AL-20 links two specific releases.
async fn sales_locks(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "INSERT INTO inventory (id, item_id, quantity, uom_id, location_id, type_id, status_id)
         SELECT 'STOCK', id, 10, stock_uom_id, (SELECT id FROM location WHERE number = 'A'),
                (SELECT id FROM inventory_type WHERE code = 'stock'),
                (SELECT id FROM inventory_status WHERE code = 'active')
         FROM item WHERE number = 'PRODUCT';

         INSERT INTO vendor (number, name, type_id, status_id)
         VALUES ('V', 'Vendor', (SELECT id FROM vendor_type WHERE code = 'standard'),
                 (SELECT id FROM vendor_status WHERE code = 'active'));
         INSERT INTO purchase_order (number, subsidiary_id, type_id, status_id, vendor_id, site_location_id)
         SELECT 'PO', subsidiary_id, (SELECT id FROM purchase_order_type WHERE code = 'standard'),
                (SELECT id FROM purchase_order_status WHERE code = 'open'), (SELECT id FROM vendor), id
         FROM location WHERE number = 'A';
         INSERT INTO purchase_order_line (purchase_order_id, line_number, number, status_id, item_id, ordered_quantity, uom_id)
         SELECT (SELECT id FROM purchase_order), n, 'PO-' || n,
                (SELECT id FROM purchase_order_line_status WHERE code = 'open'), item_id, 10, uom_id
         FROM inventory CROSS JOIN (VALUES (10), (20)) AS lines(n);
         INSERT INTO purchase_order_line_release (purchase_order_line_id, release_number, number,
                                                  type_id, status_id, scheduled_at, quantity)
         SELECT id, 1, number || '-1', (SELECT id FROM purchase_order_line_release_type WHERE code = 'standard'),
                (SELECT id FROM purchase_order_line_release_status WHERE code = 'open'), '2026-12-20 00:00Z', 10
         FROM purchase_order_line;

         INSERT INTO customer (number, name, type_id, status_id)
         VALUES ('C', 'Customer', (SELECT id FROM customer_type WHERE code = 'standard'),
                 (SELECT id FROM customer_status WHERE code = 'active'));
         INSERT INTO sales_order (number, subsidiary_id, type_id, status_id, customer_id, site_location_id)
         SELECT 'SO', subsidiary_id, (SELECT id FROM sales_order_type WHERE code = 'standard'),
                (SELECT id FROM sales_order_status WHERE code = 'open'), (SELECT id FROM customer), id
         FROM location WHERE number = 'A';
         INSERT INTO sales_order_line (sales_order_id, line_number, number, status_id, item_id, ordered_quantity, uom_id)
         SELECT (SELECT id FROM sales_order), n, 'SO-' || n,
                (SELECT id FROM sales_order_line_status WHERE code = 'open'), item_id, 10, uom_id
         FROM inventory CROSS JOIN (VALUES (10), (20)) AS lines(n);
         INSERT INTO sales_order_line_release (sales_order_line_id, release_number, number,
                                               type_id, status_id, scheduled_at, quantity)
         SELECT id, 1, number || '-1', (SELECT id FROM sales_order_line_release_type WHERE code = 'standard'),
                (SELECT id FROM sales_order_line_release_status WHERE code = 'open'), '2026-12-22 00:00Z', 10
         FROM sales_order_line;

         INSERT INTO allocation_line (allocation_id, line_number, number, status_id, item_id, demand_pool_id,
                                      supply_inventory_id, demand_sales_order_line_id, quantity, uom_id)
         SELECT (SELECT id FROM allocation), 10, 'AL-10',
                (SELECT id FROM allocation_line_status WHERE code = 'active'), item_id, demand_pool_id,
                'STOCK', id, 3, uom_id FROM sales_order_line WHERE number = 'SO-10';
         INSERT INTO allocation_line (allocation_id, line_number, number, status_id, item_id, demand_pool_id,
                                      supply_purchase_order_line_id, supply_purchase_order_line_release_id,
                                      demand_sales_order_line_id, demand_sales_order_line_release_id, quantity, uom_id)
         SELECT (SELECT id FROM allocation), 20, 'AL-20',
                (SELECT id FROM allocation_line_status WHERE code = 'active'), item_id, demand_pool_id,
                (SELECT id FROM purchase_order_line WHERE number = 'PO-10'),
                (SELECT id FROM purchase_order_line_release WHERE number = 'PO-10-1'),
                id, (SELECT id FROM sales_order_line_release WHERE number = 'SO-20-1'), 4, uom_id
         FROM sales_order_line WHERE number = 'SO-20';",
    )
    .execute(pool)
    .await?;
    Ok(())
}

// At site A, an inbound transfer supplies a component and the finished work
// order supplies an outbound transfer.
async fn transfer_locks(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "INSERT INTO work_center (site_location_id, number, name, type_id, status_id)
         VALUES ((SELECT id FROM location WHERE number = 'A'), 'WC', 'Assembly',
                 (SELECT id FROM work_center_type WHERE code = 'standard'),
                 (SELECT id FROM work_center_status WHERE code = 'active'));
         INSERT INTO work_order (number, subsidiary_id, type_id, status_id, site_location_id, item_id, quantity, start_qty, uom_id)
         SELECT 'WO', (SELECT id FROM subsidiary), (SELECT id FROM work_order_type WHERE code = 'standard'),
                (SELECT id FROM work_order_status WHERE code = 'open'),
                (SELECT site_location_id FROM work_center), id, 10, 10, stock_uom_id FROM item WHERE number = 'PRODUCT';
         INSERT INTO work_order_operation (work_order_id, line_number, number, type_id, status_id, work_center_id)
         VALUES ((SELECT id FROM work_order), 10, 'WO-10',
                 (SELECT id FROM work_order_operation_type WHERE code = 'standard'),
                 (SELECT id FROM work_order_operation_status WHERE code = 'open'), (SELECT id FROM work_center));
         INSERT INTO work_order_operation_line (work_order_operation_id, line_number, number, type_id, status_id,
                                                requirement_id, item_id, expected_quantity, uom_id)
         SELECT (SELECT id FROM work_order_operation), 1, 'WO-10-1',
                (SELECT id FROM work_order_operation_line_type WHERE code = 'input'),
                (SELECT id FROM work_order_operation_line_status WHERE code = 'open'),
                (SELECT id FROM operation_requirement WHERE code = 'material'), id, 10, stock_uom_id
         FROM item WHERE number = 'PART';

         INSERT INTO transfer_order (number, src_site_location_id, dst_site_location_id, type_id, status_id)
         SELECT n, (SELECT id FROM location WHERE number = src), (SELECT id FROM location WHERE number = dst),
                (SELECT id FROM transfer_order_type WHERE code = 'standard'),
                (SELECT id FROM transfer_order_status WHERE code = 'open')
         FROM (VALUES ('IN', 'B', 'A'), ('OUT', 'A', 'B')) AS orders(n, src, dst);
         INSERT INTO transfer_order_line (transfer_order_id, line_number, number, status_id, item_id, quantity, uom_id)
         SELECT t.id, 10, t.number || '-10', (SELECT id FROM transfer_order_line_status WHERE code = 'open'),
                i.id, 10, i.stock_uom_id
         FROM transfer_order t JOIN item i ON i.number = CASE t.number WHEN 'IN' THEN 'PART' ELSE 'PRODUCT' END;

         INSERT INTO allocation_line (allocation_id, line_number, number, status_id, item_id, demand_pool_id,
                                      supply_work_order_id, demand_transfer_order_line_id, quantity, uom_id)
         SELECT (SELECT id FROM allocation), 30, 'AL-30',
                (SELECT id FROM allocation_line_status WHERE code = 'active'), item_id, demand_pool_id,
                (SELECT id FROM work_order), id, 5, uom_id FROM transfer_order_line WHERE number = 'OUT-10';
         INSERT INTO allocation_line (allocation_id, line_number, number, status_id, item_id, demand_pool_id,
                                      supply_transfer_order_line_id, demand_work_order_operation_line_id, quantity, uom_id)
         SELECT (SELECT id FROM allocation), 40, 'AL-40',
                (SELECT id FROM allocation_line_status WHERE code = 'active'), item_id, demand_pool_id,
                id, (SELECT id FROM work_order_operation_line), 6, uom_id FROM transfer_order_line WHERE number = 'IN-10';",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn each_lock_has_one_supply_one_demand_and_matching_releases(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    allocation(&pool).await?;
    sales_locks(&pool).await?;
    transfer_locks(&pool).await?;

    let lines: Vec<(i32, bool)> = sqlx::query_as(
        "SELECT l.line_number, l.consumed_quantity = 0 AND l.created_at IS NOT NULL AND a.created_at IS NOT NULL
         FROM allocation_line l JOIN allocation a ON a.id = l.allocation_id ORDER BY l.line_number",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(lines, [(10, true), (20, true), (30, true), (40, true)]);

    for (constraint, sql) in [
        ("allocation_line_one_supply",
         "UPDATE allocation_line SET supply_work_order_id = (SELECT id FROM work_order) WHERE number = 'AL-10'"),
        ("allocation_line_one_supply",
         "UPDATE allocation_line SET supply_inventory_id = NULL WHERE number = 'AL-10'"),
        ("allocation_line_one_demand",
         "UPDATE allocation_line SET demand_transfer_order_line_id =
            (SELECT id FROM transfer_order_line WHERE number = 'OUT-10') WHERE number = 'AL-10'"),
        ("allocation_line_one_demand",
         "UPDATE allocation_line SET demand_sales_order_line_id = NULL WHERE number = 'AL-10'"),
        ("allocation_line_distinct_transfers",
         "UPDATE allocation_line SET supply_work_order_id = NULL,
            supply_transfer_order_line_id = demand_transfer_order_line_id WHERE number = 'AL-30'"),
        ("allocation_line_supply_release_requires_line",
         "UPDATE allocation_line SET supply_purchase_order_line_release_id =
            (SELECT id FROM purchase_order_line_release WHERE number = 'PO-10-1') WHERE number = 'AL-10'"),
        ("allocation_line_demand_release_requires_line",
         "UPDATE allocation_line SET demand_sales_order_line_release_id =
            (SELECT id FROM sales_order_line_release WHERE number = 'SO-10-1') WHERE number = 'AL-30'"),
    ] {
        rejects(&pool, CHECK, constraint, sql).await;
    }
    for (constraint, sql) in [
        ("allocation_line_supply_release_fk",
         "UPDATE allocation_line SET supply_purchase_order_line_release_id =
            (SELECT id FROM purchase_order_line_release WHERE number = 'PO-20-1') WHERE number = 'AL-20'"),
        ("allocation_line_demand_release_fk",
         "UPDATE allocation_line SET demand_sales_order_line_release_id =
            (SELECT id FROM sales_order_line_release WHERE number = 'SO-10-1') WHERE number = 'AL-20'"),
        ("allocation_line_origin_receipt_line_id_fkey",
         "UPDATE allocation_line SET origin_receipt_line_id = uuidv7() WHERE number = 'AL-10'"),
    ] {
        rejects(&pool, FOREIGN_KEY, constraint, sql).await;
    }

    let retired = sqlx::query(
        "UPDATE allocation_line SET status_id = (SELECT id FROM allocation_line_status WHERE code = 'rolled_over')
         WHERE number = 'AL-20'",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        retired.rows_affected(),
        1,
        "the inbound lock should accept retirement"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_inventory_locks_can_have_an_origin_receipt_line(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    allocation(&pool).await?;
    sales_locks(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO receipt (number, purchase_order_id, site_location_id, type_id, status_id)
         SELECT 'RC', id, site_location_id, (SELECT id FROM receipt_type WHERE code = 'purchase'),
                (SELECT id FROM receipt_status WHERE code = 'posted') FROM purchase_order WHERE number = 'PO';
         INSERT INTO receipt_line (receipt_id, line_number, number, status_id, purchase_order_line_id,
                                   received_quantity, uom_id, location_id)
         SELECT (SELECT id FROM receipt WHERE number = 'RC'), 10, 'RC-10',
                (SELECT id FROM receipt_line_status WHERE code = 'posted'), id, 3, uom_id,
                (SELECT id FROM location WHERE number = 'A')
         FROM purchase_order_line WHERE number = 'PO-10';",
    )
    .execute(&pool)
    .await?;

    let has_origin: bool = sqlx::query_scalar(
        "UPDATE allocation_line SET origin_receipt_line_id = (SELECT id FROM receipt_line WHERE number = 'RC-10')
         WHERE number = 'AL-10' RETURNING origin_receipt_line_id IS NOT NULL",
    )
    .fetch_one(&pool)
    .await?;
    assert!(
        has_origin,
        "the inventory lock should retain the receipt line"
    );
    rejects(
        &pool,
        CHECK,
        "allocation_line_origin_requires_inventory",
        "UPDATE allocation_line SET origin_receipt_line_id = (SELECT id FROM receipt_line WHERE number = 'RC-10')
         WHERE number = 'AL-20'",
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn allocation_site_line_numbers_and_balances(pool: PgPool) -> Result<(), sqlx::Error> {
    allocation(&pool).await?;
    sales_locks(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO location (number, subsidiary_id, type_id, parent_location_id, site_location_id, status_id)
         SELECT 'BIN', subsidiary_id, (SELECT id FROM location_type WHERE code = 'bin'), id, id, status_id
         FROM location WHERE number = 'A';

         INSERT INTO allocation (number, site_location_id, type_id, status_id, expires_at)
         SELECT 'AL2', site_location_id, type_id, status_id, '2026-12-21 09:30:00-05'
         FROM allocation WHERE number = 'AL';
         INSERT INTO allocation_line (allocation_id, line_number, number, status_id, item_id, demand_pool_id,
                                      supply_inventory_id, demand_sales_order_line_id, quantity, consumed_quantity, uom_id)
         SELECT (SELECT id FROM allocation WHERE number = 'AL2'), 10, 'AL2-10', status_id, item_id, demand_pool_id,
                supply_inventory_id, demand_sales_order_line_id, 1, 1, uom_id FROM allocation_line WHERE number = 'AL-10';",
    )
    .execute(&pool)
    .await?;

    let expirations: Vec<Option<bool>> = sqlx::query_scalar(
        "SELECT expires_at = TIMESTAMPTZ '2026-12-21 14:30:00Z' FROM allocation ORDER BY number",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        expirations,
        [None, Some(true)],
        "only AL2 should expire at the supplied instant"
    );

    rejects(
        &pool,
        FOREIGN_KEY,
        "allocation_site_fk",
        "UPDATE allocation SET site_location_id = (SELECT id FROM location WHERE number = 'BIN')",
    )
    .await;
    for (constraint, sql) in [
        (
            "allocation_number_key",
            "UPDATE allocation SET number = 'AL' WHERE number = 'AL2'",
        ),
        (
            "allocation_line_number_key",
            "UPDATE allocation_line SET number = 'AL-10' WHERE number = 'AL2-10'",
        ),
        (
            "allocation_line_allocation_id_line_number_key",
            "UPDATE allocation_line SET line_number = 10 WHERE number = 'AL-20'",
        ),
    ] {
        rejects(&pool, UNIQUE, constraint, sql).await;
    }
    for (constraint, sql) in [
        (
            "allocation_line_quantity_check",
            "UPDATE allocation_line SET quantity = 0 WHERE number = 'AL-10'",
        ),
        (
            "allocation_line_quantity_check",
            "UPDATE allocation_line SET quantity = 'NaN' WHERE number = 'AL-10'",
        ),
        (
            "allocation_line_consumed_quantity_check",
            "UPDATE allocation_line SET consumed_quantity = -1 WHERE number = 'AL-10'",
        ),
        (
            "allocation_line_consumed_quantity_check",
            "UPDATE allocation_line SET consumed_quantity = 4 WHERE number = 'AL-10'",
        ),
    ] {
        rejects(&pool, CHECK, constraint, sql).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stock_and_order_locks_require_matching_items_and_pools(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    allocation(&pool).await?;
    sales_locks(&pool).await?;

    // A second inventory identity differs only in item. The alternate sales
    // line differs only in pool. Both IDs are valid on their own.
    sqlx::raw_sql(
        "INSERT INTO inventory (id, item_id, quantity, uom_id, location_id, type_id, status_id)
         SELECT 'OTHER', (SELECT id FROM item WHERE number = 'PART'), quantity, uom_id, location_id, type_id, status_id
         FROM inventory WHERE id = 'STOCK';
         INSERT INTO sales_order_line (sales_order_id, line_number, number, status_id, item_id,
                                       demand_pool_id, ordered_quantity, uom_id)
         SELECT sales_order_id, 30, 'SO-30', status_id, item_id,
                (SELECT id FROM demand_pool WHERE number = 'PRJ'), ordered_quantity, uom_id
         FROM sales_order_line WHERE number = 'SO-10';",
    )
    .execute(&pool)
    .await?;
    for (constraint, sql) in [
        ("allocation_line_inventory_item_fk",
         "UPDATE allocation_line SET supply_inventory_id = 'OTHER' WHERE number = 'AL-10'"),
        ("allocation_line_inventory_pool_fk",
         "UPDATE inventory SET demand_pool_id = (SELECT id FROM demand_pool WHERE number = 'PRJ') WHERE id = 'STOCK'"),
        ("allocation_line_purchase_item_fk",
         "UPDATE purchase_order_line SET item_id = (SELECT id FROM item WHERE number = 'PART') WHERE number = 'PO-10'"),
        ("allocation_line_purchase_pool_fk",
         "UPDATE purchase_order_line SET demand_pool_id = (SELECT id FROM demand_pool WHERE number = 'PRJ')
          WHERE number = 'PO-10'"),
        ("allocation_line_sales_item_fk",
         "UPDATE sales_order_line SET item_id = (SELECT id FROM item WHERE number = 'PART') WHERE number = 'SO-10'"),
        ("allocation_line_sales_pool_fk",
         "UPDATE allocation_line SET demand_sales_order_line_id =
            (SELECT id FROM sales_order_line WHERE number = 'SO-30') WHERE number = 'AL-10'"),
    ] {
        rejects(&pool, FOREIGN_KEY, constraint, sql).await;
    }

    // Matching service lines still cannot reserve a non-inventory item.
    sqlx::raw_sql(
        "INSERT INTO item (number, name, uom_type_id, type_id, status_id)
         SELECT 'SVC', 'Service', uom_type_id,
                (SELECT id FROM item_type WHERE code = 'non_inventory'), status_id
         FROM item WHERE number = 'PRODUCT';
         UPDATE purchase_order_line SET item_id = (SELECT id FROM item WHERE number = 'SVC'),
                demand_pool_id = (SELECT id FROM demand_pool WHERE number = 'PRJ') WHERE number = 'PO-20';
         UPDATE sales_order_line SET item_id = (SELECT id FROM item WHERE number = 'SVC') WHERE number = 'SO-30';",
    )
    .execute(&pool)
    .await?;
    rejects(
        &pool,
        FOREIGN_KEY,
        "allocation_line_item_fk",
        "INSERT INTO allocation_line (allocation_id, line_number, number, status_id, item_id, demand_pool_id,
                                      supply_purchase_order_line_id, demand_sales_order_line_id, quantity, uom_id)
         SELECT (SELECT id FROM allocation), 30, 'AL-30',
                (SELECT id FROM allocation_line_status WHERE code = 'active'), item_id, demand_pool_id,
                (SELECT id FROM purchase_order_line WHERE number = 'PO-20'), id, 1, uom_id
         FROM sales_order_line WHERE number = 'SO-30'",
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_and_transfer_locks_require_matching_items_and_pools(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    allocation(&pool).await?;
    transfer_locks(&pool).await?;
    for (constraint, sql) in [
        ("allocation_line_work_supply_item_fk",
         "UPDATE work_order SET item_id = (SELECT id FROM item WHERE number = 'PART')"),
        ("allocation_line_work_supply_pool_fk",
         "UPDATE work_order SET demand_pool_id = (SELECT id FROM demand_pool WHERE number = 'PRJ')"),
        ("allocation_line_work_demand_item_fk",
         "UPDATE work_order_operation_line SET item_id = (SELECT id FROM item WHERE number = 'PRODUCT')"),
        ("allocation_line_work_demand_pool_fk",
         "UPDATE work_order_operation_line SET demand_pool_id = (SELECT id FROM demand_pool WHERE number = 'PRJ')"),
        ("allocation_line_transfer_supply_item_fk",
         "UPDATE transfer_order_line SET item_id = (SELECT id FROM item WHERE number = 'PRODUCT') WHERE number = 'IN-10'"),
        ("allocation_line_transfer_supply_pool_fk",
         "UPDATE transfer_order_line SET demand_pool_id = (SELECT id FROM demand_pool WHERE number = 'PRJ')
          WHERE number = 'IN-10'"),
        ("allocation_line_transfer_demand_item_fk",
         "UPDATE transfer_order_line SET item_id = (SELECT id FROM item WHERE number = 'PART') WHERE number = 'OUT-10'"),
        ("allocation_line_transfer_demand_pool_fk",
         "UPDATE transfer_order_line SET demand_pool_id = (SELECT id FROM demand_pool WHERE number = 'PRJ')
          WHERE number = 'OUT-10'"),
    ] {
        rejects(&pool, FOREIGN_KEY, constraint, sql).await;
    }
    Ok(())
}
