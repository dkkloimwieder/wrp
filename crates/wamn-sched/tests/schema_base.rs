#[path = "../../wamn-mrp/tests/common/mod.rs"]
mod common;

use common::Fixture;
use sqlx::{AssertSqlSafe, PgPool, Result};

async fn rejects(pool: &PgPool, sql: &str, state: &str) {
    let result = sqlx::query(AssertSqlSafe(sql)).execute(pool).await;
    let code = result
        .as_ref()
        .err()
        .and_then(sqlx::Error::as_database_error)
        .and_then(|error| error.code());
    assert_eq!(code.as_deref(), Some(state), "{sql} returned {result:?}");
}

#[sqlx::test(migrations = "../../migrations")]
async fn production_requires_sites_and_equipment_references_an_existing_center(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let other = f.site("other", f.site.subsidiary, 127).await?;
    for sql in [
        "INSERT INTO equipment (number, name, site_location_id) VALUES ('M', 'Mill', $1)",
        "INSERT INTO production_assignment (number, site_location_id) VALUES ('A', $1)",
        "INSERT INTO production_execution (number, site_location_id) VALUES ('E', $1)",
    ] {
        sqlx::query(sql).bind(f.site.id).execute(&pool).await?;
    }
    for table in ["equipment", "production_assignment", "production_execution"] {
        rejects(
            &pool,
            &format!("UPDATE {table} SET site_location_id = '{}'", f.site.bin),
            "23503",
        )
        .await;
    }
    sqlx::query("UPDATE equipment SET work_center_id = $1")
        .bind(other.work_center)
        .execute(&pool)
        .await?;
    rejects(
        &pool,
        "UPDATE equipment SET work_center_id = uuidv7()",
        "23503",
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn production_operations_and_participants_have_unique_keys(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    f.work_order("WO", f.item("part").await?, 1, 0, 0, 1)
        .await?;
    sqlx::raw_sql(
        "INSERT INTO employee (number) VALUES ('O');
         INSERT INTO equipment (number, name, site_location_id, work_center_id)
         SELECT 'M', 'Mill', site_location_id, id FROM work_center;
         INSERT INTO production_assignment (number, site_location_id) SELECT 'A', id FROM location WHERE site;
         INSERT INTO production_execution (number, site_location_id) SELECT 'E', id FROM location WHERE site;
         INSERT INTO production_assignment_operation
             (production_assignment_id, line_number, number, work_order_operation_id, quantity, uom_id)
         SELECT a.id, 10, 'A-10', o.id, 0, o.uom_id FROM production_assignment a CROSS JOIN work_order_operation o;
         INSERT INTO production_execution_operation
             (production_execution_id, line_number, number, work_order_operation_id, work_center_id)
         SELECT e.id, 10, 'E-10', o.id, o.work_center_id FROM production_execution e CROSS JOIN work_order_operation o;"
    ).execute(&pool).await?;

    for sql in [
        "INSERT INTO employee (number) VALUES ('O')",
        "INSERT INTO equipment (number, name, site_location_id) SELECT 'M', 'Mill', id FROM location WHERE site",
        "INSERT INTO production_assignment (number, site_location_id) SELECT 'A', id FROM location WHERE site",
        "INSERT INTO production_execution (number, site_location_id) SELECT 'E', id FROM location WHERE site",
    ] {
        rejects(&pool, sql, "23505").await;
    }
    for (table, parent, quantity, fields) in [
        (
            "production_assignment_operation",
            "production_assignment_id",
            "quantity",
            "quantity, uom_id",
        ),
        (
            "production_execution_operation",
            "production_execution_id",
            "completed_quantity",
            "work_center_id",
        ),
    ] {
        for (line, number) in [(10, "'new'"), (20, "number")] {
            let sql = format!(
                "INSERT INTO {table} ({parent}, line_number, number, work_order_operation_id, {fields})
                 SELECT {parent}, {line}, {number}, work_order_operation_id, {fields} FROM {table}"
            );
            rejects(&pool, &sql, "23505").await;
        }
        for bad in ["-0.000001", "'NaN'"] {
            rejects(
                &pool,
                &format!("UPDATE {table} SET {quantity} = {bad}"),
                "23514",
            )
            .await;
        }
        for participant in ["employee", "equipment"] {
            let sql = format!(
                "INSERT INTO {table}_{participant} SELECT o.id, p.id FROM {table} o CROSS JOIN {participant} p"
            );
            sqlx::query(AssertSqlSafe(sql.as_str()))
                .execute(&pool)
                .await?;
            rejects(&pool, &sql, "23505").await;
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn setup_event_operation_belongs_to_its_execution(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    f.work_order("WO", f.item("part").await?, 1, 0, 0, 1)
        .await?;
    sqlx::raw_sql(
        "INSERT INTO production_execution (number, site_location_id)
         SELECT n, id FROM location CROSS JOIN (VALUES ('A'), ('B')) t(n) WHERE site ORDER BY n;
         INSERT INTO production_execution_operation
             (production_execution_id, line_number, number, work_order_operation_id, work_center_id)
         SELECT e.id, 10, 'A-10', o.id, o.work_center_id
         FROM production_execution e CROSS JOIN work_order_operation o WHERE e.number = 'A';",
    )
    .execute(&pool)
    .await?;
    let version: i16 = sqlx::query_scalar(
        "INSERT INTO production_execution_event (production_execution_id, type_id, occurred_at)
         VALUES ((SELECT id FROM production_execution WHERE number = 'A'),
                 (SELECT id FROM production_execution_event_type WHERE code = 'setup_completed'), now())
         RETURNING uuid_extract_version(id)"
    ).fetch_one(&pool).await?;
    assert_eq!(version, 7);
    sqlx::query(
        "UPDATE production_execution_event SET production_execution_operation_id =
                 (SELECT id FROM production_execution_operation)",
    )
    .execute(&pool)
    .await?;
    rejects(
        &pool,
        "UPDATE production_execution_event SET production_execution_id =
                    (SELECT id FROM production_execution WHERE number = 'B')",
        "23503",
    )
    .await;
    Ok(())
}
