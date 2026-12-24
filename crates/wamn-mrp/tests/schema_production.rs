use sqlx::{PgPool, postgres::PgQueryResult};

const FOREIGN_KEY: &str = "23503";
const UNIQUE: &str = "23505";
const CHECK: &str = "23514";

async fn rejects(pool: &PgPool, state: &str, constraint: &str, sql: &'static str) {
    let result = sqlx::query(sql).execute(pool).await;
    assert_rejection(result, state, constraint, sql);
}

#[track_caller]
fn assert_rejection(
    result: Result<PgQueryResult, sqlx::Error>,
    state: &str,
    constraint: &str,
    sql: &str,
) {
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

async fn assert_scrap_rate_range(pool: &PgPool, sql: &'static str) -> Result<(), sqlx::Error> {
    let rate: String = sqlx::query_scalar(sql)
        .bind("9.999999")
        .fetch_one(pool)
        .await?;
    assert_eq!(rate, "9.999999", "{sql}");

    // PostgreSQL reports numeric overflow before evaluating named constraints.
    let result = sqlx::query(sql).bind("10").execute(pool).await;
    let code = result
        .as_ref()
        .err()
        .and_then(sqlx::Error::as_database_error)
        .and_then(|error| error.code());
    assert_eq!(code.as_deref(), Some("22003"), "{sql} returned {result:?}");
    Ok(())
}

async fn sites_and_items(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "INSERT INTO subsidiary (number, name, status_id)
         VALUES ('CO', 'Company', (SELECT id FROM subsidiary_status WHERE code = 'active'));

         INSERT INTO location (id, subsidiary_id, number, type_id, site, site_location_id, status_id)
         SELECT site_id, (SELECT id FROM subsidiary), n, (SELECT id FROM location_type WHERE code = 'site'),
                true, site_id, (SELECT id FROM location_status WHERE code = 'active')
         FROM (VALUES (uuidv7(), 'A'), (uuidv7(), 'B'), (uuidv7(), 'C')) AS sites(site_id, n);

         INSERT INTO location (number, subsidiary_id, type_id, parent_location_id, site_location_id, status_id)
         SELECT 'BIN', subsidiary_id, (SELECT id FROM location_type WHERE code = 'bin'), id, id, status_id
         FROM location WHERE number = 'A';

         INSERT INTO unit_of_measure_type (code, name) VALUES ('quantity', 'Quantity');
         INSERT INTO unit_of_measure (uom_type_id, code, name, base, conversion_rate)
         VALUES ((SELECT id FROM unit_of_measure_type WHERE code = 'quantity'), 'EA', 'Each', true, 1);

         INSERT INTO item (number, name, uom_type_id, stock_uom_id, type_id, status_id)
         SELECT n, n, (SELECT uom_type_id FROM unit_of_measure WHERE code = 'EA'),
                (SELECT id FROM unit_of_measure WHERE code = 'EA'),
                (SELECT id FROM item_type WHERE code = 'inventory'),
                (SELECT id FROM item_status WHERE code = 'active')
         FROM (VALUES ('PRODUCT'), ('PART1'), ('PART2')) AS items(n);",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_centers_can_share_multiple_shift_calendars(pool: PgPool) -> Result<(), sqlx::Error> {
    sites_and_items(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO work_center (number, name, site_location_id, type_id, status_id)
         SELECT number, number, id, (SELECT id FROM work_center_type WHERE code = 'standard'),
                (SELECT id FROM work_center_status WHERE code = 'active')
         FROM location WHERE number IN ('A', 'B');
         INSERT INTO shift_calendar (id, code, name)
         VALUES (uuidv7(), 'D', 'Day'), (uuidv7(), 'N', 'Night');
         INSERT INTO work_center_shift_calendar (work_center_id, shift_calendar_id)
         SELECT w.id, c.id FROM work_center w CROSS JOIN shift_calendar c;",
    )
    .execute(&pool)
    .await?;
    rejects(
        &pool,
        UNIQUE,
        "work_center_shift_calendar_pkey",
        "INSERT INTO work_center_shift_calendar SELECT * FROM work_center_shift_calendar",
    )
    .await;
    rejects(
        &pool,
        FOREIGN_KEY,
        "work_center_shift_calendar_work_center_id_fkey",
        "UPDATE work_center_shift_calendar SET work_center_id = uuidv7()",
    )
    .await;
    rejects(
        &pool,
        FOREIGN_KEY,
        "work_center_shift_calendar_shift_calendar_id_fkey",
        "UPDATE work_center_shift_calendar SET shift_calendar_id = uuidv7()",
    )
    .await;
    Ok(())
}

async fn manufacturing_definition(pool: &PgPool) -> Result<(), sqlx::Error> {
    sites_and_items(pool).await?;
    sqlx::raw_sql(
        "INSERT INTO work_center (number, name, site_location_id, type_id, status_id)
         VALUES ('WC', 'Assembly', (SELECT id FROM location WHERE number = 'A'),
                 (SELECT id FROM work_center_type WHERE code = 'standard'),
                 (SELECT id FROM work_center_status WHERE code = 'active'));

         INSERT INTO bom (number, type_id, status_id)
         VALUES ('M', (SELECT id FROM bom_type WHERE code = 'standard'),
                 (SELECT id FROM bom_status WHERE code = 'active'));
         INSERT INTO bom_item (bom_id, item_id)
         VALUES ((SELECT id FROM bom), (SELECT id FROM item WHERE number = 'PRODUCT'));
         INSERT INTO bom_site (bom_id, site_location_id)
         SELECT (SELECT id FROM bom), id FROM location WHERE number IN ('A', 'B');

         INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id)
         SELECT (SELECT id FROM bom), id, '1', 'M-' || number || '-1',
                (SELECT id FROM bom_revision_status WHERE code = 'active')
         FROM location WHERE number IN ('A', 'B');

         INSERT INTO bom_operation (bom_revision_id, line_number, number, type_id, status_id, work_center_id)
         SELECT (SELECT id FROM bom_revision WHERE number = 'M-A-1'), n, 'M-A-1-' || n,
                (SELECT id FROM bom_operation_type WHERE code = 'standard'),
                (SELECT id FROM bom_operation_status WHERE code = 'active'),
                (SELECT id FROM work_center WHERE number = 'WC')
         FROM (VALUES (10), (20)) AS ops(n);

         INSERT INTO bom_operation_line (bom_operation_id, line_number, number, type_id, status_id,
                                         requirement_id, item_id, quantity_per_unit, scrap_allowance_rate, uom_id)
         SELECT (SELECT id FROM bom_operation WHERE line_number = 10), n, 'M-A-1-10-' || n,
                (SELECT id FROM bom_operation_line_type WHERE code = 'input'),
                (SELECT id FROM bom_operation_line_status WHERE code = 'active'),
                (SELECT id FROM operation_requirement WHERE code = 'material'),
                (SELECT id FROM item WHERE number = 'PART' || n), 2, 0.125,
                (SELECT id FROM unit_of_measure WHERE code = 'EA')
         FROM (VALUES (1), (2)) AS lines(n);",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn bom_revisions_require_site_membership(pool: PgPool) -> Result<(), sqlx::Error> {
    manufacturing_definition(&pool).await?;
    rejects(
        &pool,
        FOREIGN_KEY,
        "bom_site_location_fk",
        "INSERT INTO bom_site (bom_id, site_location_id)
         VALUES ((SELECT id FROM bom), (SELECT id FROM location WHERE number = 'BIN'))",
    )
    .await;
    rejects(
        &pool,
        FOREIGN_KEY,
        "bom_revision_site_fk",
        "INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id)
         SELECT bom_id, (SELECT id FROM location WHERE number = 'C'), '1', 'M-C-1', status_id
         FROM bom_revision WHERE number = 'M-A-1'",
    )
    .await;

    for (constraint, sql) in [
        ("bom_number_key", "INSERT INTO bom (number, type_id, status_id) SELECT number, type_id, status_id FROM bom"),
        ("bom_item_pkey", "INSERT INTO bom_item SELECT * FROM bom_item"),
        ("bom_site_pkey", "INSERT INTO bom_site SELECT * FROM bom_site"),
        ("bom_revision_number_key", "UPDATE bom_revision SET number = 'M-A-1' WHERE number = 'M-B-1'"),
        ("bom_revision_bom_id_site_location_id_revision_key",
         "INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id)
          SELECT bom_id, site_location_id, revision, 'OTHER', status_id FROM bom_revision WHERE number = 'M-A-1'"),
        ("bom_operation_number_key", "UPDATE bom_operation SET number = 'M-A-1-10' WHERE line_number = 20"),
        ("bom_operation_bom_revision_id_line_number_key", "UPDATE bom_operation SET line_number = 10 WHERE line_number = 20"),
        ("bom_operation_line_number_key", "UPDATE bom_operation_line SET number = 'M-A-1-10-1' WHERE line_number = 2"),
        ("bom_operation_line_bom_operation_id_line_number_key", "UPDATE bom_operation_line SET line_number = 1 WHERE line_number = 2"),
    ] {
        rejects(&pool, UNIQUE, constraint, sql).await;
    }

    rejects(
        &pool,
        CHECK,
        "bom_operation_line_quantity_per_unit_check",
        "UPDATE bom_operation_line SET quantity_per_unit = -1",
    )
    .await;
    rejects(
        &pool,
        CHECK,
        "bom_operation_line_scrap_allowance_rate_check",
        "UPDATE bom_operation_line SET scrap_allowance_rate = -0.000001",
    )
    .await;
    rejects(
        &pool,
        FOREIGN_KEY,
        "bom_operation_line_requirement_fk",
        "UPDATE bom_operation_line SET type_id =
            (SELECT id FROM bom_operation_line_type WHERE code = 'output')",
    )
    .await;

    // A new revision can reuse operation 10. A different operation can reuse line 1.
    sqlx::raw_sql(
        "INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id)
         SELECT bom_id, site_location_id, '2', 'M-A-2', status_id FROM bom_revision WHERE number = 'M-A-1';
         INSERT INTO bom_operation (bom_revision_id, line_number, number, type_id, status_id, work_center_id)
         SELECT (SELECT id FROM bom_revision WHERE number = 'M-A-2'), 10, 'M-A-2-10',
                type_id, status_id, work_center_id FROM bom_operation WHERE number = 'M-A-1-10';
         INSERT INTO bom_operation_line (bom_operation_id, line_number, number, type_id, status_id)
         VALUES ((SELECT id FROM bom_operation WHERE number = 'M-A-1-20'), 1, 'M-A-1-20-1',
                 (SELECT id FROM bom_operation_line_type WHERE code = 'output'),
                 (SELECT id FROM bom_operation_line_status WHERE code = 'active'));",
    )
    .execute(&pool)
    .await?;
    let zero: bool = sqlx::query_scalar(
        "SELECT scrap_allowance_rate = 0 FROM bom_operation_line WHERE number = 'M-A-1-20-1'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(zero, "BOM scrap allowance should default to zero");
    assert_scrap_rate_range(
        &pool,
        "UPDATE bom_operation_line SET scrap_allowance_rate = $1::text::numeric
         WHERE number = 'M-A-1-10-1' RETURNING scrap_allowance_rate::text",
    )
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_order_keeps_its_plan_and_optional_lineage(pool: PgPool) -> Result<(), sqlx::Error> {
    manufacturing_definition(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO work_order (number, subsidiary_id, type_id, status_id, site_location_id,
                                 item_id, bom_id, bom_revision_id, quantity, start_qty, uom_id, planned_start_at)
         SELECT 'WO', (SELECT id FROM subsidiary), (SELECT id FROM work_order_type WHERE code = 'standard'),
                (SELECT id FROM work_order_status WHERE code = 'open'), site_location_id,
                (SELECT id FROM item WHERE number = 'PRODUCT'), bom_id, id, 5, 5,
                (SELECT id FROM unit_of_measure WHERE code = 'EA'), '2026-12-20 00:00Z'
         FROM bom_revision WHERE number = 'M-A-1';

         INSERT INTO work_order_operation (work_order_id, line_number, number, type_id, status_id,
                                           work_center_id, planned_start_at, bom_operation_id)
         SELECT (SELECT id FROM work_order), line_number, 'WO-' || line_number,
                (SELECT id FROM work_order_operation_type WHERE code = 'standard'),
                (SELECT id FROM work_order_operation_status WHERE code = 'open'),
                work_center_id, '2026-12-21 00:00Z', id FROM bom_operation;

         INSERT INTO work_order_operation_line (work_order_operation_id, line_number, number, type_id,
             status_id, requirement_id, item_id, expected_quantity, scrap_allowance_rate, uom_id, bom_operation_line_id)
         SELECT (SELECT id FROM work_order_operation WHERE line_number = 10), line_number, 'WO-10-' || line_number,
                (SELECT id FROM work_order_operation_line_type WHERE code = 'input'),
                (SELECT id FROM work_order_operation_line_status WHERE code = 'open'),
                requirement_id, item_id, 10, scrap_allowance_rate, uom_id, id
         FROM bom_operation_line WHERE line_number = 1;

         INSERT INTO work_order_operation_line (work_order_operation_id, line_number, number, type_id,
             status_id, requirement_id, item_id, expected_quantity, uom_id)
         SELECT work_order_operation_id, 2, 'WO-10-2', type_id, status_id, requirement_id,
                (SELECT id FROM item WHERE number = 'PART2'), 4, uom_id FROM work_order_operation_line;

         UPDATE bom_site SET active = false;
         UPDATE work_order SET built_quantity = 6;
         UPDATE work_order_operation_line SET consumed_quantity = 11 WHERE line_number = 1;",
    )
    .execute(&pool)
    .await?;

    let inputs: Vec<(i32, bool)> = sqlx::query_as(
        "SELECT l.line_number, l.bom_operation_line_id IS NOT NULL
         FROM work_order_operation_line l
         JOIN work_order_operation op ON op.id = l.work_order_operation_id
         JOIN work_order wo ON wo.id = op.work_order_id
         JOIN work_order_status s ON s.id = wo.status_id
         WHERE s.open AND op.planned_start_at = '2026-12-21 00:00Z'
           AND l.demand_pool_id = wo.demand_pool_id
         ORDER BY l.line_number",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(inputs, [(1, true), (2, false)]);

    let defaults: (bool, bool) = sqlx::query_as(
        "SELECT scrap_allowance_rate = 0, consumed_quantity = 0
         FROM work_order_operation_line WHERE number = 'WO-10-2'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        defaults,
        (true, true),
        "scrap and consumption should default to zero"
    );
    assert_scrap_rate_range(
        &pool,
        "UPDATE work_order_operation_line SET scrap_allowance_rate = $1::text::numeric
         WHERE number = 'WO-10-2' RETURNING scrap_allowance_rate::text",
    )
    .await?;

    for (constraint, sql) in [
        ("work_order_site_fk", "UPDATE work_order SET subsidiary_id = uuidv7()"),
        ("work_order_site_fk", "UPDATE work_order SET bom_id = NULL, bom_revision_id = NULL,
                                site_location_id = (SELECT id FROM location WHERE number = 'BIN')"),
        ("work_order_bom_item_fk", "UPDATE work_order SET item_id = (SELECT id FROM item WHERE number = 'PART1')"),
        ("work_order_bom_site_fk", "UPDATE work_order SET bom_revision_id = NULL,
                                    site_location_id = (SELECT id FROM location WHERE number = 'C')"),
        ("work_order_revision_fk", "UPDATE work_order SET bom_revision_id = (SELECT id FROM bom_revision WHERE number = 'M-B-1')"),
        ("work_order_operation_bom_operation_id_fkey", "UPDATE work_order_operation SET bom_operation_id = uuidv7()"),
        ("work_order_operation_line_bom_operation_line_id_fkey", "UPDATE work_order_operation_line SET bom_operation_line_id = uuidv7()"),
        ("work_order_operation_line_requirement_fk",
         "UPDATE work_order_operation_line SET type_id = (SELECT id FROM work_order_operation_line_type WHERE code = 'output')"),
    ] {
        rejects(&pool, FOREIGN_KEY, constraint, sql).await;
    }
    for (constraint, sql) in [
        ("work_order_number_key",
         "INSERT INTO work_order (number, subsidiary_id, type_id, status_id, site_location_id, item_id, quantity, start_qty, uom_id)
          SELECT number, subsidiary_id, type_id, status_id, site_location_id, item_id, quantity, quantity, uom_id FROM work_order"),
        ("work_order_operation_number_key", "UPDATE work_order_operation SET number = 'WO-10' WHERE line_number = 20"),
        ("work_order_operation_work_order_id_line_number_key", "UPDATE work_order_operation SET line_number = 10 WHERE line_number = 20"),
        ("work_order_operation_line_number_key", "UPDATE work_order_operation_line SET number = 'WO-10-1' WHERE line_number = 2"),
        ("work_order_operation_line_number_per_operation", "UPDATE work_order_operation_line SET line_number = 1 WHERE line_number = 2"),
    ] {
        rejects(&pool, UNIQUE, constraint, sql).await;
    }
    for (constraint, sql) in [
        (
            "work_order_revision_requires_bom",
            "UPDATE work_order SET bom_id = NULL",
        ),
        (
            "work_order_quantity_check",
            "UPDATE work_order SET quantity = -1",
        ),
        (
            "work_order_built_quantity_check",
            "UPDATE work_order SET built_quantity = -1",
        ),
        (
            "work_order_operation_quantity_check",
            "UPDATE work_order_operation SET quantity = -1",
        ),
        (
            "work_order_operation_line_expected_quantity_check",
            "UPDATE work_order_operation_line SET expected_quantity = -1",
        ),
        (
            "work_order_operation_line_consumed_quantity_check",
            "UPDATE work_order_operation_line SET consumed_quantity = -1",
        ),
        (
            "work_order_operation_line_quantity_per_unit_check",
            "UPDATE work_order_operation_line SET quantity_per_unit = -1",
        ),
        (
            "work_order_operation_line_scrap_allowance_rate_check",
            "UPDATE work_order_operation_line SET scrap_allowance_rate = -0.000001",
        ),
    ] {
        rejects(&pool, CHECK, constraint, sql).await;
    }

    // Manual work can reuse local numbers without a BOM or operation lineage.
    sqlx::raw_sql(
        "INSERT INTO work_order (number, subsidiary_id, type_id, status_id, site_location_id, item_id, quantity, start_qty, uom_id)
         SELECT 'MANUAL', subsidiary_id, type_id, status_id, site_location_id, item_id, quantity, quantity, uom_id FROM work_order;
         INSERT INTO work_order_operation (work_order_id, line_number, number, type_id, status_id, work_center_id)
         SELECT (SELECT id FROM work_order WHERE number = 'MANUAL'), 10, 'MANUAL-10',
                type_id, status_id, work_center_id FROM work_order_operation WHERE number = 'WO-10';
         INSERT INTO work_order_operation_line (work_order_operation_id, line_number, number, type_id, status_id)
         VALUES ((SELECT id FROM work_order_operation WHERE number = 'MANUAL-10'), 1, 'MANUAL-10-1',
                 (SELECT id FROM work_order_operation_line_type WHERE code = 'output'),
                 (SELECT id FROM work_order_operation_line_status WHERE code = 'open'));",
    )
    .execute(&pool)
    .await?;
    Ok(())
}

async fn part_lot(pool: &PgPool) -> Result<String, sqlx::Error> {
    sites_and_items(pool).await?;
    sqlx::query_scalar(
        "INSERT INTO lot (item_id, status_id)
         VALUES ((SELECT id FROM item WHERE number = 'PART1'),
                 (SELECT id FROM lot_status WHERE code = 'active'))
         RETURNING id",
    )
    .fetch_one(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn lot_ids_are_generated_and_exclude_spaces_and_empty_text(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    let id = part_lot(&pool).await?;
    assert_eq!(id, "LOT1");
    let insert = "INSERT INTO lot (id, item_id, status_id) SELECT $1, item_id, status_id FROM lot";
    for invalid in ["A B", ""] {
        let result = sqlx::query(insert).bind(invalid).execute(&pool).await;
        assert_rejection(result, CHECK, "lot_id_format", invalid);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lot_ids_are_permanent(pool: PgPool) -> Result<(), sqlx::Error> {
    part_lot(&pool).await?;
    rejects(
        &pool,
        CHECK,
        "lot_id_immutable",
        "UPDATE lot SET id = 'RENUMBERED'",
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inventory_lot_must_match_the_item(pool: PgPool) -> Result<(), sqlx::Error> {
    let lot = part_lot(&pool).await?;
    let insert =
        "INSERT INTO inventory (lot_id, item_id, quantity, uom_id, location_id, type_id, status_id)
         SELECT $1, id, 1, stock_uom_id, (SELECT id FROM location WHERE number = 'BIN'),
                (SELECT id FROM inventory_type WHERE code = 'stock'),
                (SELECT id FROM inventory_status WHERE code = 'active')
         FROM item WHERE number = $2";
    let matching = sqlx::query(insert)
        .bind(&lot)
        .bind("PART1")
        .execute(&pool)
        .await?;
    assert_eq!(matching.rows_affected(), 1);
    let mismatch = sqlx::query(insert)
        .bind(&lot)
        .bind("PART2")
        .execute(&pool)
        .await;
    assert_rejection(mismatch, FOREIGN_KEY, "inventory_lot_fk", insert);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn composite_inventory_rejects_a_lot(pool: PgPool) -> Result<(), sqlx::Error> {
    part_lot(&pool).await?;
    rejects(
        &pool,
        CHECK,
        "inventory_composite_has_no_lot",
        "INSERT INTO inventory (lot_id, composite, location_id, type_id, status_id)
         VALUES ((SELECT id FROM lot), true, (SELECT id FROM location WHERE number = 'BIN'),
                 (SELECT id FROM inventory_type WHERE code = 'composite'),
                 (SELECT id FROM inventory_status WHERE code = 'active'))",
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lot_expiration_is_optional(pool: PgPool) -> Result<(), sqlx::Error> {
    part_lot(&pool).await?;
    let no_expiration: bool = sqlx::query_scalar("SELECT expiration_at IS NULL FROM lot")
        .fetch_one(&pool)
        .await?;
    assert!(no_expiration, "a lot may have no expiration");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lot_statuses_only_mark_active_lots_active(pool: PgPool) -> Result<(), sqlx::Error> {
    let rows: Vec<(String, String, bool)> =
        sqlx::query_as("SELECT code, name, active FROM lot_status ORDER BY code")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        rows,
        [
            ("active".into(), "Active".into(), true),
            ("closed".into(), "Closed".into(), false),
            ("hold".into(), "Hold".into(), false),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inventory_numbers_are_generated_unique_and_permanent(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    sites_and_items(&pool).await?;
    let ids: Vec<String> = sqlx::query_scalar(
        "INSERT INTO inventory (item_id, quantity, uom_id, location_id, type_id, status_id)
         SELECT id, 0, stock_uom_id, (SELECT id FROM location WHERE number = 'BIN'),
                (SELECT id FROM inventory_type WHERE code = 'stock'),
                (SELECT id FROM inventory_status WHERE code = 'active')
         FROM item WHERE number IN ('PART1', 'PART2') RETURNING id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    for id in &ids {
        assert!(
            id.is_ascii() && (1..=64).contains(&id.len()),
            "invalid generated ID {id:?}"
        );
    }
    rejects(
        &pool,
        CHECK,
        "inventory_id_immutable",
        "UPDATE inventory SET id = 'RENUMBERED'",
    )
    .await;

    let insert =
        "INSERT INTO inventory (id, composite, demand_pool_id, location_id, type_id, status_id)
                  VALUES ($1, true, NULL, (SELECT id FROM location WHERE number = 'BIN'),
                          (SELECT id FROM inventory_type WHERE code = 'composite'),
                          (SELECT id FROM inventory_status WHERE code = 'active'))";
    let longest = "X".repeat(64);
    sqlx::query(insert).bind(&longest).execute(&pool).await?;
    let duplicate = sqlx::query(insert).bind(&longest).execute(&pool).await;
    assert_rejection(duplicate, UNIQUE, "inventory_pkey", insert);
    for invalid in ["", "Å1", "A\nB", &"X".repeat(65)] {
        let result = sqlx::query(insert).bind(invalid).execute(&pool).await;
        assert_rejection(result, CHECK, "inventory_id_format", invalid);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inventory_containment_requires_a_composite_at_the_same_location(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    sites_and_items(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO inventory (id, composite, location_id, type_id, status_id)
         VALUES ('BOX', true, (SELECT id FROM location WHERE number = 'BIN'),
                 (SELECT id FROM inventory_type WHERE code = 'composite'),
                 (SELECT id FROM inventory_status WHERE code = 'active'));

         INSERT INTO inventory (id, parent_inventory_id, item_id, quantity, uom_id, location_id, type_id, status_id)
         SELECT stock_id, parent_id, (SELECT id FROM item WHERE number = 'PART1'), 3,
                (SELECT id FROM unit_of_measure WHERE code = 'EA'), (SELECT id FROM location WHERE number = 'BIN'),
                (SELECT id FROM inventory_type WHERE code = 'stock'),
                (SELECT id FROM inventory_status WHERE code = 'active')
         FROM (VALUES ('LOOSE', NULL), ('PACKED', 'BOX')) AS stock(stock_id, parent_id);

         INSERT INTO item (number, name, uom_type_id, type_id, status_id)
         SELECT 'SVC', 'Service', uom_type_id, (SELECT id FROM item_type WHERE code = 'non_inventory'), status_id
         FROM item WHERE number = 'PRODUCT';",
    )
    .execute(&pool)
    .await?;

    let no_pool: bool =
        sqlx::query_scalar("SELECT demand_pool_id IS NULL FROM inventory WHERE id = 'BOX'")
            .fetch_one(&pool)
            .await?;
    assert!(no_pool, "a composite should have no demand pool");

    let stock: Vec<String> = sqlx::query_scalar(
        "SELECT i.id FROM inventory i
         JOIN inventory_status s ON s.id = i.status_id
         JOIN location l ON l.id = i.location_id
         JOIN location_type t ON t.id = l.type_id
         JOIN demand_pool p ON p.id = i.demand_pool_id
         WHERE NOT i.composite AND s.active AND t.nettable AND p.is_default
         ORDER BY i.id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(stock, ["LOOSE", "PACKED"]);

    for (constraint, sql) in [
        ("inventory_type_fk", "UPDATE inventory SET type_id = (SELECT id FROM inventory_type WHERE code = 'composite')
                               WHERE id = 'LOOSE'"),
        ("inventory_type_fk", "UPDATE inventory SET type_id = (SELECT id FROM inventory_type WHERE code = 'stock')
                               WHERE id = 'BOX'"),
        ("inventory_parent_fk", "UPDATE inventory SET parent_inventory_id = 'LOOSE' WHERE id = 'PACKED'"),
        ("inventory_parent_fk", "UPDATE inventory SET location_id = (SELECT id FROM location WHERE number = 'A')
                                 WHERE id = 'PACKED'"),
        ("inventory_item_fk", "UPDATE inventory SET item_id = (SELECT id FROM item WHERE number = 'SVC')
                               WHERE id = 'LOOSE'"),
        ("inventory_bom_revision_id_fkey", "UPDATE inventory SET bom_revision_id = uuidv7() WHERE id = 'LOOSE'"),
        ("inventory_work_order_operation_id_fkey", "UPDATE inventory SET work_order_operation_id = uuidv7() WHERE id = 'LOOSE'"),
    ] {
        rejects(&pool, FOREIGN_KEY, constraint, sql).await;
    }
    rejects(
        &pool,
        CHECK,
        "inventory_not_own_parent",
        "UPDATE inventory SET parent_inventory_id = id WHERE id = 'BOX'",
    )
    .await;
    rejects(
        &pool,
        CHECK,
        "inventory_quantity_check",
        "UPDATE inventory SET quantity = -1 WHERE id = 'PACKED'",
    )
    .await;
    for sql in [
        "UPDATE inventory SET item_id = NULL WHERE id = 'LOOSE'",
        "UPDATE inventory SET demand_pool_id = NULL WHERE id = 'LOOSE'",
        "UPDATE inventory SET quantity = NULL WHERE id = 'LOOSE'",
        "UPDATE inventory SET uom_id = NULL WHERE id = 'LOOSE'",
        "UPDATE inventory SET item_id = (SELECT id FROM item WHERE number = 'PART1') WHERE id = 'BOX'",
        "UPDATE inventory SET demand_pool_id = default_demand_pool_id() WHERE id = 'BOX'",
        "UPDATE inventory SET quantity = 0 WHERE id = 'BOX'",
        "UPDATE inventory SET uom_id = (SELECT id FROM unit_of_measure WHERE code = 'EA') WHERE id = 'BOX'",
    ] {
        rejects(&pool, CHECK, "inventory_stock_fields", sql).await;
    }
    Ok(())
}
