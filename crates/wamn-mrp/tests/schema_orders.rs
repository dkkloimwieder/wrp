use sqlx::PgPool;
use uuid::Uuid;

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

async fn sites_and_item(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "INSERT INTO subsidiary (number, name, status_id)
         SELECT n, n, (SELECT id FROM subsidiary_status WHERE code = 'active')
         FROM (VALUES ('A'), ('B')) AS owners(n);

         INSERT INTO location (id, subsidiary_id, number, type_id, site, site_location_id, status_id)
         SELECT site_id, owner, n, (SELECT id FROM location_type WHERE code = 'site'), true,
                site_id, (SELECT id FROM location_status WHERE code = 'active')
         FROM (SELECT uuidv7() AS site_id, id AS owner, number AS n FROM subsidiary) AS sites;

         INSERT INTO location (number, subsidiary_id, type_id, parent_location_id, site_location_id, status_id)
         SELECT 'BIN', subsidiary_id, (SELECT id FROM location_type WHERE code = 'bin'), id, id, status_id
         FROM location WHERE number = 'A';

         INSERT INTO unit_of_measure_type (code, name) VALUES ('quantity', 'Quantity');
         INSERT INTO unit_of_measure (uom_type_id, code, name, base, conversion_rate)
         VALUES ((SELECT id FROM unit_of_measure_type WHERE code = 'quantity'), 'EA', 'Each', true, 1);

         INSERT INTO item (number, name, uom_type_id, stock_uom_id, type_id, status_id)
         SELECT 'PART', 'Part', uom_type_id, id, (SELECT id FROM item_type WHERE code = 'inventory'),
                (SELECT id FROM item_status WHERE code = 'active')
         FROM unit_of_measure WHERE code = 'EA';",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn purchase_order(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "INSERT INTO vendor (number, name, type_id, status_id)
         VALUES ('V', 'Vendor', (SELECT id FROM vendor_type WHERE code = 'standard'),
                 (SELECT id FROM vendor_status WHERE code = 'active'));

         INSERT INTO purchase_order (number, subsidiary_id, type_id, status_id, vendor_id, site_location_id)
         SELECT 'PO', subsidiary_id, (SELECT id FROM purchase_order_type WHERE code = 'standard'),
                (SELECT id FROM purchase_order_status WHERE code = 'open'),
                (SELECT id FROM vendor WHERE number = 'V'), id FROM location WHERE number = 'A';

         INSERT INTO purchase_order_line (purchase_order_id, line_number, number, status_id,
                                          item_id, ordered_quantity, uom_id)
         SELECT (SELECT id FROM purchase_order WHERE number = 'PO'), n, 'PO-' || n,
                (SELECT id FROM purchase_order_line_status WHERE code = 'open'),
                (SELECT id FROM item WHERE number = 'PART'), qty,
                (SELECT id FROM unit_of_measure WHERE code = 'EA')
         FROM (VALUES (10, 10), (20, NULL)) AS lines(n, qty);

         INSERT INTO purchase_order_line_release (purchase_order_line_id, release_number, number,
                                                  type_id, status_id, scheduled_at, quantity)
         SELECT (SELECT id FROM purchase_order_line WHERE number = line), n, line || '-' || n,
                (SELECT id FROM purchase_order_line_release_type WHERE code = 'standard'),
                (SELECT id FROM purchase_order_line_release_status WHERE code = 'open'),
                '2026-12-20 00:00Z', 5
         FROM (VALUES ('PO-10', 1), ('PO-10', 2), ('PO-20', 1)) AS releases(line, n);",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn purchase_lines_and_releases_belong_to_their_parents(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    sites_and_item(&pool).await?;
    purchase_order(&pool).await?;

    let inserted = sqlx::query(
        "WITH second_order AS (
             INSERT INTO purchase_order (number, subsidiary_id, type_id, status_id, vendor_id, site_location_id)
             SELECT 'PO2', subsidiary_id, type_id, status_id, vendor_id, site_location_id
             FROM purchase_order WHERE number = 'PO' RETURNING id
         )
         INSERT INTO purchase_order_line (purchase_order_id, line_number, number, status_id,
                                          item_id, ordered_quantity, received_quantity, uom_id)
         SELECT o.id, 10, 'PO2-10', l.status_id, l.item_id, 10, 11, l.uom_id
         FROM second_order o CROSS JOIN purchase_order_line l WHERE l.number = 'PO-10'",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        inserted.rows_affected(),
        1,
        "PO2 can reuse line 10 and receive more than ordered"
    );

    let common: Uuid = sqlx::query_scalar("SELECT id FROM demand_pool WHERE is_default")
        .fetch_one(&pool)
        .await?;
    let schedule: Vec<(i32, i32, Uuid)> = sqlx::query_as(
        "SELECT l.line_number, r.release_number, l.demand_pool_id
         FROM purchase_order_line l JOIN purchase_order_line_release r ON r.purchase_order_line_id = l.id
         ORDER BY l.line_number, r.release_number",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        schedule,
        [(10, 1, common), (10, 2, common), (20, 1, common)]
    );

    for sql in [
        "UPDATE purchase_order SET site_location_id = (SELECT id FROM location WHERE number = 'BIN')",
        "UPDATE purchase_order SET subsidiary_id = (SELECT id FROM subsidiary WHERE number = 'B')",
    ] {
        rejects(&pool, FOREIGN_KEY, "purchase_order_site_fk", sql).await;
    }
    for (constraint, sql) in [
        ("purchase_order_number_key",
         "INSERT INTO purchase_order (number, subsidiary_id, type_id, status_id, vendor_id, site_location_id)
          SELECT number, subsidiary_id, type_id, status_id, vendor_id, site_location_id FROM purchase_order"),
        ("purchase_order_line_number_key",
         "UPDATE purchase_order_line SET number = 'PO-10' WHERE line_number = 20"),
        ("purchase_order_line_number_per_order",
         "UPDATE purchase_order_line SET line_number = 10 WHERE line_number = 20"),
        ("purchase_order_line_release_number_key",
         "UPDATE purchase_order_line_release SET number = 'PO-10-1' WHERE release_number = 2"),
        ("purchase_release_number_per_line",
         "UPDATE purchase_order_line_release SET release_number = 1 WHERE release_number = 2"),
    ] {
        rejects(&pool, UNIQUE, constraint, sql).await;
    }
    rejects(
        &pool,
        FOREIGN_KEY,
        "purchase_order_line_release_purchase_order_line_id_fkey",
        "UPDATE purchase_order_line_release SET purchase_order_line_id = uuidv7()
         WHERE number = 'PO-10-2'",
    )
    .await;
    rejects(
        &pool,
        CHECK,
        "purchase_order_line_release_quantity_check",
        "UPDATE purchase_order_line_release SET quantity = -1",
    )
    .await;
    for sql in [
        "UPDATE purchase_order_line SET ordered_quantity = -1",
        "UPDATE purchase_order_line SET received_quantity = -1 WHERE line_number = 20",
        "UPDATE purchase_order_line SET ordered_quantity = 'NaN'",
    ] {
        rejects(&pool, CHECK, "purchase_order_line_quantities", sql).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn sales_lines_and_releases_belong_to_their_parents(pool: PgPool) -> Result<(), sqlx::Error> {
    sites_and_item(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO customer (number, name, type_id, status_id)
         VALUES ('C', 'Customer', (SELECT id FROM customer_type WHERE code = 'standard'),
                 (SELECT id FROM customer_status WHERE code = 'active'));

         INSERT INTO sales_order (number, subsidiary_id, type_id, status_id, customer_id, site_location_id)
         SELECT 'SO', subsidiary_id, (SELECT id FROM sales_order_type WHERE code = 'standard'),
                (SELECT id FROM sales_order_status WHERE code = 'open'),
                (SELECT id FROM customer WHERE number = 'C'), id FROM location WHERE number = 'A';

         INSERT INTO sales_order_line (sales_order_id, line_number, number, status_id,
                                       item_id, ordered_quantity, uom_id)
         SELECT (SELECT id FROM sales_order WHERE number = 'SO'), n, 'SO-' || n,
                (SELECT id FROM sales_order_line_status WHERE code = 'open'),
                (SELECT id FROM item WHERE number = 'PART'), qty,
                (SELECT id FROM unit_of_measure WHERE code = 'EA')
         FROM (VALUES (10, 10), (20, NULL)) AS lines(n, qty);

         INSERT INTO sales_order_line_release (sales_order_line_id, release_number, number,
                                               type_id, status_id, scheduled_at, quantity)
         SELECT (SELECT id FROM sales_order_line WHERE number = line), n, line || '-' || n,
                (SELECT id FROM sales_order_line_release_type WHERE code = 'standard'),
                (SELECT id FROM sales_order_line_release_status WHERE code = 'open'),
                '2026-12-20 00:00Z', 5
         FROM (VALUES ('SO-10', 1), ('SO-10', 2), ('SO-20', 1)) AS releases(line, n);",
    )
    .execute(&pool)
    .await?;

    let inserted = sqlx::query(
        "WITH second_order AS (
             INSERT INTO sales_order (number, subsidiary_id, type_id, status_id, customer_id, site_location_id)
             SELECT 'SO2', subsidiary_id, type_id, status_id, customer_id, site_location_id
             FROM sales_order WHERE number = 'SO' RETURNING id
         )
         INSERT INTO sales_order_line (sales_order_id, line_number, number, status_id,
                                       item_id, ordered_quantity, fulfilled_quantity, uom_id)
         SELECT o.id, 10, 'SO2-10', l.status_id, l.item_id, 10, 11, l.uom_id
         FROM second_order o CROSS JOIN sales_order_line l WHERE l.number = 'SO-10'",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        inserted.rows_affected(),
        1,
        "SO2 can reuse line 10 and fulfill more than ordered"
    );

    for sql in [
        "UPDATE sales_order SET site_location_id = (SELECT id FROM location WHERE number = 'BIN')",
        "UPDATE sales_order SET subsidiary_id = (SELECT id FROM subsidiary WHERE number = 'B')",
    ] {
        rejects(&pool, FOREIGN_KEY, "sales_order_site_fk", sql).await;
    }
    for (constraint, sql) in [
        ("sales_order_number_key",
         "INSERT INTO sales_order (number, subsidiary_id, type_id, status_id, customer_id, site_location_id)
          SELECT number, subsidiary_id, type_id, status_id, customer_id, site_location_id FROM sales_order"),
        ("sales_order_line_number_key",
         "UPDATE sales_order_line SET number = 'SO-10' WHERE line_number = 20"),
        ("sales_order_line_number_per_order",
         "UPDATE sales_order_line SET line_number = 10 WHERE line_number = 20"),
        ("sales_order_line_release_number_key",
         "UPDATE sales_order_line_release SET number = 'SO-10-1' WHERE release_number = 2"),
        ("sales_release_number_per_line",
         "UPDATE sales_order_line_release SET release_number = 1 WHERE release_number = 2"),
    ] {
        rejects(&pool, UNIQUE, constraint, sql).await;
    }
    rejects(
        &pool,
        FOREIGN_KEY,
        "sales_order_line_release_sales_order_line_id_fkey",
        "UPDATE sales_order_line_release SET sales_order_line_id = uuidv7()
         WHERE release_number = 2",
    )
    .await;
    rejects(
        &pool,
        CHECK,
        "sales_order_line_release_quantity_check",
        "UPDATE sales_order_line_release SET quantity = -1",
    )
    .await;
    for sql in [
        "UPDATE sales_order_line SET ordered_quantity = -1",
        "UPDATE sales_order_line SET fulfilled_quantity = -1 WHERE line_number = 20",
    ] {
        rejects(&pool, CHECK, "sales_order_line_quantities", sql).await;
    }
    Ok(())
}

async fn transfer_order(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "INSERT INTO transfer_order (number, src_site_location_id, dst_site_location_id, type_id, status_id)
         VALUES ('TO', (SELECT id FROM location WHERE number = 'B'),
                 (SELECT id FROM location WHERE number = 'A'),
                 (SELECT id FROM transfer_order_type WHERE code = 'standard'),
                 (SELECT id FROM transfer_order_status WHERE code = 'open'));

         INSERT INTO transfer_order_line (transfer_order_id, line_number, number, status_id,
                                          item_id, quantity, fulfilled_quantity, received_quantity, uom_id)
         SELECT (SELECT id FROM transfer_order WHERE number = 'TO'), n, 'TO-' || n,
                (SELECT id FROM transfer_order_line_status WHERE code = 'open'),
                (SELECT id FROM item WHERE number = 'PART'), 10, 6, 2,
                (SELECT id FROM unit_of_measure WHERE code = 'EA')
         FROM (VALUES (10), (20)) AS lines(n);",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn transfer_requires_distinct_sites_and_dispatched_stock(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    sites_and_item(&pool).await?;
    transfer_order(&pool).await?;
    let inserted = sqlx::query(
        "WITH second_order AS (
             INSERT INTO transfer_order (number, src_site_location_id, dst_site_location_id, type_id, status_id)
             SELECT 'TO2', src_site_location_id, dst_site_location_id, type_id, status_id
             FROM transfer_order WHERE number = 'TO' RETURNING id
         )
         INSERT INTO transfer_order_line (transfer_order_id, line_number, number, status_id,
                                          item_id, quantity, fulfilled_quantity, received_quantity, uom_id)
         SELECT o.id, 10, 'TO2-10', l.status_id, l.item_id, 10, 11, 11, l.uom_id
         FROM second_order o CROSS JOIN transfer_order_line l WHERE l.number = 'TO-10'",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        inserted.rows_affected(),
        1,
        "TO2 can reuse line 10 and dispatch more than planned"
    );

    rejects(
        &pool,
        CHECK,
        "transfer_order_distinct_sites",
        "UPDATE transfer_order SET src_site_location_id = dst_site_location_id",
    )
    .await;
    for (constraint, sql) in [
        (
            "transfer_order_src_site_fk",
            "UPDATE transfer_order SET src_site_location_id = (SELECT id FROM location WHERE number = 'BIN')",
        ),
        (
            "transfer_order_dst_site_fk",
            "UPDATE transfer_order SET dst_site_location_id = (SELECT id FROM location WHERE number = 'BIN')",
        ),
    ] {
        rejects(&pool, FOREIGN_KEY, constraint, sql).await;
    }
    for (constraint, sql) in [
        ("transfer_order_number_key",
         "INSERT INTO transfer_order (number, src_site_location_id, dst_site_location_id, type_id, status_id)
          SELECT number, src_site_location_id, dst_site_location_id, type_id, status_id FROM transfer_order"),
        ("transfer_order_line_number_key",
         "UPDATE transfer_order_line SET number = 'TO-10' WHERE line_number = 20"),
        ("transfer_order_line_number_per_order",
         "UPDATE transfer_order_line SET line_number = 10 WHERE line_number = 20"),
    ] {
        rejects(&pool, UNIQUE, constraint, sql).await;
    }
    for sql in [
        "UPDATE transfer_order_line SET quantity = -1",
        "UPDATE transfer_order_line SET received_quantity = -1",
        "UPDATE transfer_order_line SET fulfilled_quantity = -1",
        "UPDATE transfer_order_line SET received_quantity = 7 WHERE number = 'TO-10'",
        "UPDATE transfer_order_line SET fulfilled_quantity = 'NaN'",
        "UPDATE transfer_order_line SET quantity = 'NaN'",
    ] {
        rejects(&pool, CHECK, "transfer_order_line_quantities", sql).await;
    }

    sqlx::query(
        "INSERT INTO item (number, name, uom_type_id, type_id, status_id)
         SELECT 'SVC', 'Service', uom_type_id,
                (SELECT id FROM item_type WHERE code = 'non_inventory'), status_id
         FROM item WHERE number = 'PART'",
    )
    .execute(&pool)
    .await?;
    rejects(
        &pool,
        FOREIGN_KEY,
        "transfer_order_line_item_fk",
        "UPDATE transfer_order_line SET item_id = (SELECT id FROM item WHERE number = 'SVC')",
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn receipts_match_the_source_site_and_release(pool: PgPool) -> Result<(), sqlx::Error> {
    sites_and_item(&pool).await?;
    purchase_order(&pool).await?;
    transfer_order(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO receipt (number, purchase_order_id, site_location_id, type_id, status_id)
         SELECT 'RP', id, site_location_id, (SELECT id FROM receipt_type WHERE code = 'purchase'),
                (SELECT id FROM receipt_status WHERE code = 'posted') FROM purchase_order;

         INSERT INTO receipt (number, transfer_order_id, site_location_id, type_id, status_id)
         SELECT 'RT', id, dst_site_location_id, (SELECT id FROM receipt_type WHERE code = 'transfer'),
                (SELECT id FROM receipt_status WHERE code = 'posted') FROM transfer_order;

         INSERT INTO receipt_line (receipt_id, line_number, number, status_id, purchase_order_line_id,
                                   purchase_order_line_release_id, received_quantity, uom_id, location_id)
         SELECT (SELECT id FROM receipt WHERE number = 'RP'), line_number, 'RP-' || line_number,
                (SELECT id FROM receipt_line_status WHERE code = 'posted'), id,
                CASE WHEN line_number = 10 THEN
                    (SELECT id FROM purchase_order_line_release WHERE number = 'PO-10-1') END,
                2, uom_id, (SELECT id FROM location WHERE number = 'BIN') FROM purchase_order_line;

         INSERT INTO receipt_line (receipt_id, line_number, number, status_id, transfer_order_line_id,
                                   received_quantity, uom_id, location_id)
         SELECT (SELECT id FROM receipt WHERE number = 'RT'), 10, 'RT-10',
                (SELECT id FROM receipt_line_status WHERE code = 'posted'), id, 2, uom_id,
                (SELECT id FROM location WHERE number = 'BIN')
         FROM transfer_order_line WHERE number = 'TO-10';",
    )
    .execute(&pool)
    .await?;

    for sql in [
        "UPDATE receipt SET purchase_order_id = NULL WHERE number = 'RP'",
        "UPDATE receipt SET transfer_order_id = (SELECT id FROM transfer_order) WHERE number = 'RP'",
    ] {
        rejects(&pool, CHECK, "receipt_one_source", sql).await;
    }
    for (constraint, sql) in [
        (
            "receipt_purchase_site_fk",
            "UPDATE receipt SET site_location_id = (SELECT id FROM location WHERE number = 'B')
          WHERE number = 'RP'",
        ),
        (
            "receipt_transfer_site_fk",
            "UPDATE receipt SET site_location_id = (SELECT id FROM location WHERE number = 'B')
          WHERE number = 'RT'",
        ),
    ] {
        rejects(&pool, FOREIGN_KEY, constraint, sql).await;
    }
    for (constraint, sql) in [
        (
            "receipt_number_key",
            "UPDATE receipt SET number = 'RP' WHERE number = 'RT'",
        ),
        (
            "receipt_line_number_key",
            "UPDATE receipt_line SET number = 'RP-10' WHERE number = 'RP-20'",
        ),
        (
            "receipt_line_receipt_id_line_number_key",
            "UPDATE receipt_line SET line_number = 10 WHERE number = 'RP-20'",
        ),
    ] {
        rejects(&pool, UNIQUE, constraint, sql).await;
    }
    rejects(
        &pool,
        CHECK,
        "receipt_line_received_quantity_check",
        "UPDATE receipt_line SET received_quantity = -1 WHERE number = 'RP-10'",
    )
    .await;
    for sql in [
        "UPDATE receipt_line SET purchase_order_line_id = NULL WHERE number = 'RP-20'",
        "UPDATE receipt_line SET transfer_order_line_id = (SELECT id FROM transfer_order_line WHERE number = 'TO-10')
         WHERE number = 'RP-20'",
    ] {
        rejects(&pool, CHECK, "receipt_line_one_source", sql).await;
    }
    rejects(&pool, FOREIGN_KEY, "receipt_line_source_fk",
        "UPDATE receipt_line SET receipt_id = (SELECT id FROM receipt WHERE number = 'RT') WHERE number = 'RP-20'").await;
    rejects(&pool, CHECK, "receipt_line_release_requires_purchase",
        "UPDATE receipt_line SET purchase_order_line_release_id =
            (SELECT id FROM purchase_order_line_release WHERE number = 'PO-10-1') WHERE number = 'RT-10'").await;
    rejects(&pool, FOREIGN_KEY, "receipt_line_release_fk",
        "UPDATE receipt_line SET purchase_order_line_release_id =
            (SELECT id FROM purchase_order_line_release WHERE number = 'PO-20-1') WHERE number = 'RP-10'").await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn release_status_cannot_be_both_open_and_closed(pool: PgPool) {
    rejects(
        &pool,
        CHECK,
        "purchase_order_line_release_status_open_closed_check",
        "INSERT INTO purchase_order_line_release_status (code, name, open, closed)
         VALUES ('both', 'Both', true, true)",
    )
    .await;
    rejects(
        &pool,
        CHECK,
        "sales_order_line_release_status_open_closed_check",
        "UPDATE sales_order_line_release_status SET closed = true WHERE open",
    )
    .await;
}
