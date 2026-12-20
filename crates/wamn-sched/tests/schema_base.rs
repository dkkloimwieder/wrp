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
        "INSERT INTO production_execution (number, site_location_id) VALUES ('E', $1)",
    ] {
        sqlx::query(sql).bind(f.site.id).execute(&pool).await?;
    }
    for table in ["equipment", "production_execution"] {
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
async fn employees_equipment_and_executions_have_unique_keys(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    f.work_order("WO", f.item("part").await?, 1, 0, 0, 1)
        .await?;
    sqlx::raw_sql(
        "INSERT INTO employee (number) VALUES ('O');
         INSERT INTO equipment (number, name, site_location_id, work_center_id)
         SELECT 'M', 'Mill', site_location_id, id FROM work_center;
         INSERT INTO production_execution (number, site_location_id) SELECT 'E', id FROM location WHERE site;
         INSERT INTO production_execution_operation
             (production_execution_id, line_number, number, work_order_operation_id, work_center_id)
         SELECT e.id, 10, 'E-10', o.id, o.work_center_id FROM production_execution e CROSS JOIN work_order_operation o;"
    ).execute(&pool).await?;

    for sql in [
        "INSERT INTO employee (number) VALUES ('O')",
        "INSERT INTO equipment (number, name, site_location_id) SELECT 'M', 'Mill', id FROM location WHERE site",
        "INSERT INTO production_execution (number, site_location_id) SELECT 'E', id FROM location WHERE site",
    ] {
        rejects(&pool, sql, "23505").await;
    }
    for (line, number) in [(10, "'new'"), (20, "number")] {
        let sql = format!(
            "INSERT INTO production_execution_operation
                 (production_execution_id, line_number, number, work_order_operation_id, work_center_id)
             SELECT production_execution_id, {line}, {number}, work_order_operation_id, work_center_id
             FROM production_execution_operation"
        );
        rejects(&pool, &sql, "23505").await;
    }
    for bad in ["-0.000001", "'NaN'"] {
        rejects(
            &pool,
            &format!("UPDATE production_execution_operation SET completed_quantity = {bad}"),
            "23514",
        )
        .await;
    }
    Ok(())
}
