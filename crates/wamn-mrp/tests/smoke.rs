use sqlx::PgPool;

#[sqlx::test(migrations = false)]
async fn migrate_on_postgres_19(pool: PgPool) -> Result<(), sqlx::Error> {
    wamn_mrp::migrate(&pool).await?;

    let migrated: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&pool)
        .await?;
    assert!(
        migrated,
        "the migrator did not create its bookkeeping table"
    );

    let version: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(&pool)
        .await?;
    assert!(version >= 190000, "expected PostgreSQL 19+, got {version}");
    Ok(())
}
