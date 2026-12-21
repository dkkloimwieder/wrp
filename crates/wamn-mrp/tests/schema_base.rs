use sqlx::PgPool;
use uuid::Uuid;

const FOREIGN_KEY: &str = "23503";
const UNIQUE: &str = "23505";
const CHECK: &str = "23514";

async fn rejects(pool: &PgPool, sql: &'static str, state: &str) {
    let result = sqlx::query(sql).execute(pool).await;
    let code = result
        .as_ref()
        .err()
        .and_then(sqlx::Error::as_database_error)
        .and_then(|error| error.code());
    assert_eq!(code.as_deref(), Some(state), "{sql} returned {result:?}");
}

#[sqlx::test(migrations = "../../migrations")]
async fn system_setting_starts_with_one_utc_row(pool: PgPool) -> Result<(), sqlx::Error> {
    let rows: Vec<(bool, String)> =
        sqlx::query_as("SELECT singleton_key, timezone FROM system_setting")
            .fetch_all(&pool)
            .await?;
    assert_eq!(rows, [(true, "UTC".into())]);
    rejects(&pool, "INSERT INTO system_setting DEFAULT VALUES", UNIQUE).await;
    rejects(
        &pool,
        "UPDATE system_setting SET singleton_key = false",
        CHECK,
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lookup_codes_select_the_expected_flags(pool: PgPool) -> Result<(), sqlx::Error> {
    for (sql, expected) in [
        ("SELECT site FROM location_type WHERE code = 'site'", true),
        (
            "SELECT stockable AND nettable FROM location_type WHERE code = 'bin'",
            true,
        ),
        (
            "SELECT inventory FROM item_type WHERE code = 'inventory'",
            true,
        ),
        (
            "SELECT composite FROM inventory_type WHERE code = 'composite'",
            true,
        ),
        (
            "SELECT active FROM inventory_status WHERE code = 'in_transit'",
            false,
        ),
        (
            "SELECT active FROM allocation_line_status WHERE code = 'rolled_over'",
            false,
        ),
    ] {
        let flag: bool = sqlx::query_scalar(sql).fetch_one(&pool).await?;
        assert_eq!(flag, expected, "{sql}");
    }

    for sql in [
        "SELECT open FROM purchase_order_status WHERE code = $1",
        "SELECT open FROM purchase_order_line_status WHERE code = $1",
        "SELECT open FROM sales_order_status WHERE code = $1",
        "SELECT open FROM sales_order_line_status WHERE code = $1",
        "SELECT open FROM work_order_status WHERE code = $1",
        "SELECT open FROM transfer_order_status WHERE code = $1",
        "SELECT open FROM transfer_order_line_status WHERE code = $1",
    ] {
        for (code, expected) in [("open", true), ("closed", false)] {
            let open: bool = sqlx::query_scalar(sql).bind(code).fetch_one(&pool).await?;
            assert_eq!(open, expected, "{sql} for {code}");
        }
    }

    for sql in [
        "UPDATE inventory_status SET active = true WHERE code = 'in_transit'",
        "UPDATE allocation_line_status SET active = true WHERE code = 'rolled_over'",
    ] {
        rejects(&pool, sql, CHECK).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn common_pool_is_the_only_default(pool: PgPool) -> Result<(), sqlx::Error> {
    let defaults: Vec<(Uuid, String, String, bool, Option<Uuid>)> = sqlx::query_as(
        "SELECT p.id, p.number, t.code, s.active, p.subsidiary_id
         FROM demand_pool p
         JOIN demand_pool_type t ON t.id = p.type_id
         JOIN demand_pool_status s ON s.id = p.status_id
         WHERE p.is_default",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(defaults.len(), 1);
    let (id, number, pool_type, active, owner) = &defaults[0];
    assert_eq!(id.get_version_num(), 7, "pool ID should default to UUIDv7");
    assert_eq!(number, "COMMON");
    assert_eq!(pool_type, "common");
    assert!(*active, "common pool should be active");
    assert_eq!(*owner, None);

    let inserted = sqlx::query(
        "INSERT INTO demand_pool (number, name, type_id, status_id, is_default)
         SELECT n, n, (SELECT id FROM demand_pool_type WHERE code = 'project'),
                (SELECT id FROM demand_pool_status WHERE code = 'active'), false
         FROM (VALUES ('PRJ1'), ('PRJ2')) AS projects(n)",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        inserted.rows_affected(),
        2,
        "both non-default pools should be accepted"
    );
    rejects(
        &pool,
        "UPDATE demand_pool SET is_default = true WHERE number = 'PRJ1'",
        UNIQUE,
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn locations_inherit_their_site_and_subsidiary(pool: PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "INSERT INTO subsidiary (number, name, status_id)
         SELECT n, n, (SELECT id FROM subsidiary_status WHERE code = 'active')
         FROM (VALUES ('A'), ('B')) AS owners(n);

         INSERT INTO location (id, subsidiary_id, number, type_id, site, site_location_id, status_id)
         SELECT site_id, (SELECT id FROM subsidiary WHERE number = 'A'), n,
                (SELECT id FROM location_type WHERE code = 'site'), true, site_id,
                (SELECT id FROM location_status WHERE code = 'active')
         FROM (VALUES (uuidv7(), 'S1'), (uuidv7(), 'S2')) AS sites(site_id, n);

         INSERT INTO location (subsidiary_id, number, type_id, parent_location_id, site_location_id, status_id)
         SELECT subsidiary_id, 'BIN', (SELECT id FROM location_type WHERE code = 'bin'), id, id, status_id
         FROM location WHERE site;",
    )
    .execute(&pool)
    .await?;

    let bins: i64 = sqlx::query_scalar("SELECT count(*) FROM location WHERE NOT site")
        .fetch_one(&pool)
        .await?;
    assert_eq!(bins, 2, "each site can have its own BIN");

    // A bin may be a parent, but the site must still be the root.
    sqlx::query(
        "INSERT INTO location (subsidiary_id, number, type_id, parent_location_id, site_location_id, status_id)
         SELECT subsidiary_id, 'CHILD', type_id, id, site_location_id, status_id FROM location
         WHERE NOT site AND site_location_id = (SELECT id FROM location WHERE number = 'S1')",
    )
    .execute(&pool)
    .await?;

    for sql in [
        "UPDATE location SET parent_location_id = NULL WHERE NOT site",
        "UPDATE location SET parent_location_id = id WHERE NOT site",
        "UPDATE location SET parent_location_id = (SELECT id FROM location WHERE number = 'S1')
         WHERE number = 'S2'",
        "UPDATE location SET site_location_id = (SELECT id FROM location WHERE number = 'S1')
         WHERE number = 'S2'",
        "UPDATE location SET site_location_id = id WHERE NOT site",
    ] {
        rejects(&pool, sql, CHECK).await;
    }
    for sql in [
        "UPDATE location SET type_id = (SELECT id FROM location_type WHERE code = 'bin') WHERE site",
        "UPDATE location SET type_id = (SELECT id FROM location_type WHERE code = 'site') WHERE NOT site",
        "UPDATE location SET subsidiary_id = (SELECT id FROM subsidiary WHERE number = 'B') WHERE NOT site",
        "UPDATE location SET parent_location_id = (SELECT id FROM location WHERE number = 'S2')
         WHERE NOT site AND site_location_id = (SELECT id FROM location WHERE number = 'S1')",
        "UPDATE subsidiary SET transactional = false WHERE number = 'A'",
        "UPDATE subsidiary SET elimination = true WHERE number = 'A'",
    ] {
        rejects(&pool, sql, FOREIGN_KEY).await;
    }

    // This update also violates parent inheritance, so check the specific FK.
    let result = sqlx::query(
        "UPDATE location SET site_location_id = parent_location_id WHERE number = 'CHILD'",
    )
    .execute(&pool)
    .await;
    let constraint = result
        .as_ref()
        .err()
        .and_then(sqlx::Error::as_database_error)
        .and_then(|error| error.constraint());
    assert_eq!(constraint, Some("location_site_only_fk"), "{result:?}");

    rejects(
        &pool,
        "UPDATE location SET number = 'S1' WHERE number = 'S2'",
        UNIQUE,
    )
    .await;
    rejects(
        &pool,
        "UPDATE location SET number = 'S1' WHERE NOT site",
        UNIQUE,
    )
    .await;
    Ok(())
}

async fn base_units(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "INSERT INTO unit_of_measure_type (code, name) VALUES ('quantity', 'Quantity'), ('weight', 'Weight');
         INSERT INTO unit_of_measure (uom_type_id, code, name, base, conversion_rate)
         VALUES ((SELECT id FROM unit_of_measure_type WHERE code = 'quantity'), 'EA', 'Each', true, 1),
                ((SELECT id FROM unit_of_measure_type WHERE code = 'weight'), 'KG', 'Kilogram', true, 1);",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn base_units_are_unique_per_family_and_rates_are_positive(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    base_units(&pool).await?;
    sqlx::query(
        "INSERT INTO unit_of_measure (uom_type_id, code, name, conversion_rate)
         VALUES ((SELECT id FROM unit_of_measure_type WHERE code = 'quantity'), 'DOZ', 'Dozen', 12)",
    )
    .execute(&pool)
    .await?;

    rejects(
        &pool,
        "UPDATE unit_of_measure SET base = true, conversion_rate = 1 WHERE code = 'DOZ'",
        UNIQUE,
    )
    .await;
    for sql in [
        "UPDATE unit_of_measure SET conversion_rate = 2 WHERE code = 'EA'",
        "UPDATE unit_of_measure SET conversion_rate = 0 WHERE code = 'DOZ'",
        "UPDATE unit_of_measure SET conversion_rate = -1 WHERE code = 'DOZ'",
        "UPDATE unit_of_measure SET conversion_rate = 'NaN' WHERE code = 'DOZ'",
    ] {
        rejects(&pool, sql, CHECK).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn item_type_controls_stock_unit_and_quantity_units_share_a_family(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    base_units(&pool).await?;
    sqlx::query(
        "INSERT INTO item (number, name, uom_type_id, stock_uom_id, weight_uom_id, type_id, status_id)
         VALUES ('PART', 'Part', (SELECT id FROM unit_of_measure_type WHERE code = 'quantity'),
                 (SELECT id FROM unit_of_measure WHERE code = 'EA'),
                 (SELECT id FROM unit_of_measure WHERE code = 'KG'),
                 (SELECT id FROM item_type WHERE code = 'inventory'),
                 (SELECT id FROM item_status WHERE code = 'active')),
                ('SVC', 'Service', (SELECT id FROM unit_of_measure_type WHERE code = 'quantity'),
                 NULL, NULL, (SELECT id FROM item_type WHERE code = 'non_inventory'),
                 (SELECT id FROM item_status WHERE code = 'active'));",
    )
    .execute(&pool)
    .await?;

    for sql in [
        "UPDATE item SET stock_uom_id = NULL WHERE number = 'PART'",
        "UPDATE item SET stock_uom_id = (SELECT id FROM unit_of_measure WHERE code = 'EA') WHERE number = 'SVC'",
        "UPDATE item SET stock_uom_id = weight_uom_id WHERE number = 'PART'",
        "UPDATE item SET purchase_uom_id = weight_uom_id WHERE number = 'PART'",
        "UPDATE item SET sales_uom_id = weight_uom_id WHERE number = 'PART'",
        "UPDATE item SET consumption_uom_id = weight_uom_id WHERE number = 'PART'",
    ] {
        rejects(&pool, sql, FOREIGN_KEY).await;
    }
    Ok(())
}
