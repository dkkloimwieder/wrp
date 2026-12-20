mod common;

use common::Fixture;
use common::planning::Policy;
use sqlx::PgPool;
use uuid::Uuid;

fn rejects_bin<T: std::fmt::Debug>(result: sqlx::Result<T>, constraint: &str) {
    let error = result
        .as_ref()
        .err()
        .and_then(sqlx::Error::as_database_error);
    assert_eq!(
        error.and_then(|e| e.code()).as_deref(),
        Some("23503"),
        "{constraint} returned {result:?}"
    );
    assert_eq!(error.and_then(|e| e.constraint()), Some(constraint));
}

#[sqlx::test(migrations = "../../migrations")]
async fn calendar_rejects_bin(pool: PgPool) -> sqlx::Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    rejects_bin(
        sqlx::query(
            "INSERT INTO location_calendar (site_location_id, calendar_id) VALUES ($1, $2)",
        )
        .bind(f.site.bin)
        .bind(f.site.calendar)
        .execute(&pool)
        .await,
        "location_calendar_site_fk",
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn policy_rejects_bin(pool: PgPool) -> sqlx::Result<()> {
    let mut f = Fixture::new(pool).await?;
    let item = f.item("part").await?;
    f.site.id = f.site.bin;
    rejects_bin(
        f.policy(item, Policy::default()).await,
        "item_planning_policy_site_fk",
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn forecast_rejects_bin(pool: PgPool) -> sqlx::Result<()> {
    let mut f = Fixture::new(pool).await?;
    let item = f.item("part").await?;
    f.site.id = f.site.bin;
    rejects_bin(
        f.forecast(item, "baseline", 1, 1).await,
        "demand_forecast_site_fk",
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn source_rejects_bin_destination(pool: PgPool) -> sqlx::Result<()> {
    let mut f = Fixture::new(pool).await?;
    let item = f.item("part").await?;
    let origin = f.site.id;
    f.site.id = f.site.bin;
    rejects_bin(f.transfer(item, origin, 1).await, "item_source_site_fk");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn source_rejects_bin_origin(pool: PgPool) -> sqlx::Result<()> {
    let f = Fixture::new(pool).await?;
    let item = f.item("part").await?;
    rejects_bin(
        f.transfer(item, f.site.bin, 1).await,
        "item_source_src_site_fk",
    );
    Ok(())
}

// One valid transfer route and a running ledger entry for the output write guard.
async fn transfer_run(pool: &PgPool) -> sqlx::Result<(common::Site, common::Site)> {
    let f = Fixture::new(pool.clone()).await?;
    let origin = f.site("origin", f.site.subsidiary, 127).await?;
    f.transfer(f.item("part").await?, origin.id, 1).await?;
    sqlx::query(
        "INSERT INTO mrp_run (id, admission_seq, base_firming_seq, status, engine_version,
                              snapshot_at, calc_horizon_date)
         VALUES (uuidv7(), 1, 0, 'running', 'test', '2026-01-05 00:00Z', '2026-01-06')",
    )
    .execute(pool)
    .await?;
    Ok((f.site, origin))
}

async fn planned_order(pool: &PgPool, destination: Uuid, origin: Uuid) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO mrp_planned_order
             (id, mrp_run_id, item_id, site_location_id, demand_pool_id, item_source_id,
              order_type, src_site_location_id, quantity, required_release_date, release_date,
              receipt_date, available_date, trigger_type)
         SELECT uuidv7(), (SELECT id FROM mrp_run), item_id, $1, default_demand_pool_id(), id,
                'transfer', $2, 1, '2026-01-05', '2026-01-05', '2026-01-06', '2026-01-06', 'mrp_shortage'
         FROM item_source RETURNING id",
    )
    .bind(destination)
    .bind(origin)
    .fetch_one(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn planned_order_rejects_bin_destination(pool: PgPool) -> sqlx::Result<()> {
    let (destination, origin) = transfer_run(&pool).await?;
    rejects_bin(
        planned_order(&pool, destination.bin, origin.id).await,
        "mrp_planned_order_site_fk",
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn planned_order_rejects_bin_origin(pool: PgPool) -> sqlx::Result<()> {
    let (destination, origin) = transfer_run(&pool).await?;
    rejects_bin(
        planned_order(&pool, destination.id, origin.bin).await,
        "mrp_planned_order_src_site_fk",
    );
    Ok(())
}

async fn firm_planned_order(pool: &PgPool, destination: Uuid, origin: Uuid) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO mrp_firm_planned_order
             (id, origin_run_id, origin_planned_order_id, item_id, site_location_id, demand_pool_id,
              item_source_id, order_type, src_site_location_id, quantity, release_date, receipt_date, available_date)
         SELECT uuidv7(), mrp_run_id, id, item_id, $1, demand_pool_id, item_source_id,
                order_type, $2, quantity, release_date, receipt_date, available_date
         FROM mrp_planned_order RETURNING id",
    )
    .bind(destination)
    .bind(origin)
    .fetch_one(pool)
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn firm_planned_order_rejects_bin_destination(pool: PgPool) -> sqlx::Result<()> {
    let (destination, origin) = transfer_run(&pool).await?;
    planned_order(&pool, destination.id, origin.id).await?;
    rejects_bin(
        firm_planned_order(&pool, destination.bin, origin.id).await,
        "mrp_firm_planned_order_site_fk",
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firm_planned_order_rejects_bin_origin(pool: PgPool) -> sqlx::Result<()> {
    let (destination, origin) = transfer_run(&pool).await?;
    planned_order(&pool, destination.id, origin.id).await?;
    rejects_bin(
        firm_planned_order(&pool, destination.id, origin.bin).await,
        "mrp_firm_planned_order_src_site_fk",
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firm_planned_order_line_rejects_bin(pool: PgPool) -> sqlx::Result<()> {
    let (destination, origin) = transfer_run(&pool).await?;
    planned_order(&pool, destination.id, origin.id).await?;
    firm_planned_order(&pool, destination.id, origin.id).await?;
    rejects_bin(
        sqlx::query(
            "INSERT INTO mrp_firm_planned_order_line
                 (id, firm_planned_order_id, line_number, line_type, item_id,
                  site_location_id, demand_pool_id, quantity, need_date)
             SELECT uuidv7(), id, 1, 'transfer_dispatch', item_id, $1, demand_pool_id, quantity, release_date
             FROM mrp_firm_planned_order",
        )
        .bind(origin.bin)
        .execute(&pool)
        .await,
        "mrp_firm_planned_order_line_site_fk",
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn requirement_rejects_bin(pool: PgPool) -> sqlx::Result<()> {
    let (destination, origin) = transfer_run(&pool).await?;
    planned_order(&pool, destination.id, origin.id).await?;
    rejects_bin(
        sqlx::query(
            "INSERT INTO mrp_requirement
                 (id, mrp_run_id, item_id, site_location_id, demand_pool_id, demand_type, demand_id,
                  need_date, required_qty, uncovered_qty)
             SELECT uuidv7(), mrp_run_id, item_id, $1, demand_pool_id, 'planned_transfer_order', id,
                    release_date, quantity, quantity FROM mrp_planned_order",
        )
        .bind(origin.bin)
        .execute(&pool)
        .await,
        "mrp_requirement_site_fk",
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn action_rejects_bin(pool: PgPool) -> sqlx::Result<()> {
    let (destination, _) = transfer_run(&pool).await?;
    rejects_bin(
        sqlx::query(
            "INSERT INTO mrp_action_message
                 (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                  target_type, action_type, reason)
             SELECT uuidv7(), (SELECT id FROM mrp_run), item_id, $1, default_demand_pool_id(),
                    'node', 'shortage', 'Test shortage' FROM item_source",
        )
        .bind(destination.bin)
        .execute(&pool)
        .await,
        "mrp_action_message_site_fk",
    );
    Ok(())
}
