use sqlx::PgPool;

const CHECK: &str = "23514";
const UNIQUE: &str = "23505";
const FOREIGN_KEY: &str = "23503";
const WRITE_GUARD: &str = "MR001";
const RUN_GUARD: &str = "MR002";

async fn rejects<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    state: &str,
    constraint: &str,
    sql: &str,
) {
    let result = sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(executor)
        .await;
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

async fn site(pool: &PgPool, number: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO location (id, subsidiary_id, number, type_id, site, site_location_id, status_id)
         SELECT site_id, (SELECT id FROM subsidiary), $1, (SELECT id FROM location_type WHERE code = 'site'),
                true, site_id, (SELECT id FROM location_status WHERE code = 'active')
         FROM (SELECT uuidv7() AS site_id) AS new_site",
    )
    .bind(number)
    .execute(pool)
    .await?;
    Ok(())
}

async fn planning_node(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "INSERT INTO subsidiary (number, name, status_id)
         VALUES ('CO', 'Company', (SELECT id FROM subsidiary_status WHERE code = 'active'));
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
    site(pool, "A").await
}

async fn buy_source(pool: &PgPool) -> Result<(), sqlx::Error> {
    planning_node(pool).await?;
    sqlx::raw_sql(
        "INSERT INTO vendor (number, name, type_id, status_id)
         VALUES ('V', 'Vendor', (SELECT id FROM vendor_type WHERE code = 'standard'),
                 (SELECT id FROM vendor_status WHERE code = 'active'));
         INSERT INTO item_source (id, item_id, site_location_id, source_type, vendor_id)
         VALUES (uuidv7(), (SELECT id FROM item), (SELECT id FROM location WHERE number = 'A'),
                 'buy', (SELECT id FROM vendor));
         INSERT INTO demand_forecast (id, item_id, site_location_id, demand_pool_id, bucket_date, quantity, uom_id)
         SELECT uuidv7(), id, (SELECT id FROM location), default_demand_pool_id(), '2026-12-20', 5,
                stock_uom_id FROM item;",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn planning_control_starts_with_one_row(pool: PgPool) -> Result<(), sqlx::Error> {
    let keys: Vec<bool> = sqlx::query_scalar("SELECT singleton_key FROM mrp_planning_control")
        .fetch_all(&pool)
        .await?;
    assert_eq!(keys, [true]);
    let has_timezone: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM information_schema.columns
         WHERE table_schema = current_schema() AND table_name = 'mrp_planning_control'
           AND column_name = 'planning_timezone')",
    )
    .fetch_one(&pool)
    .await?;
    assert!(
        !has_timezone,
        "MRP control still stores a separate timezone"
    );
    rejects(
        &pool,
        UNIQUE,
        "mrp_planning_control_pkey",
        "INSERT INTO mrp_planning_control DEFAULT VALUES",
    )
    .await;
    rejects(
        &pool,
        CHECK,
        "mrp_planning_control_singleton_key_check",
        "INSERT INTO mrp_planning_control (singleton_key) VALUES (false)",
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn calendar_requires_a_nonempty_seven_day_mask(pool: PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO calendar (id, code, name, workday_mask)
         VALUES (uuidv7(), 'MON', 'Monday', 1), (uuidv7(), 'ALL', 'Every day', 127)",
    )
    .execute(&pool)
    .await?;
    for sql in [
        "UPDATE calendar SET workday_mask = 0",
        "UPDATE calendar SET workday_mask = 128",
    ] {
        rejects(&pool, CHECK, "calendar_workday_mask_check", sql).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn planning_methods_require_compatible_lot_sizing(pool: PgPool) -> Result<(), sqlx::Error> {
    planning_node(&pool).await?;
    site(&pool, "B").await?;
    site(&pool, "C").await?;
    let policies = sqlx::query(
        "INSERT INTO item_planning_policy (item_id, site_location_id, planning_method,
                                           lot_sizing_rule, fixed_order_qty, reorder_point_qty)
         SELECT (SELECT id FROM item), l.id, p.method, p.rule, p.fixed, p.reorder
         FROM (VALUES ('A', 'none', 'l4l', NULL, NULL),
                      ('B', 'mrp', 'foq', 10, NULL),
                      ('C', 'rop', 'foq', 20, 5)) AS p(site, method, rule, fixed, reorder)
         JOIN location l ON l.number = p.site",
    )
    .execute(&pool)
    .await?;
    assert_eq!(policies.rows_affected(), 3);

    for (constraint, sql) in [
        (
            "item_planning_policy_check",
            "UPDATE item_planning_policy SET fixed_order_qty = NULL WHERE planning_method = 'mrp'",
        ),
        (
            "item_planning_policy_check4",
            "UPDATE item_planning_policy SET reorder_point_qty = NULL WHERE planning_method = 'rop'",
        ),
        (
            "item_planning_policy_check4",
            "UPDATE item_planning_policy SET lot_sizing_rule = 'l4l' WHERE planning_method = 'rop'",
        ),
        (
            "item_planning_policy_check6",
            "UPDATE item_planning_policy SET pool_isolated = true WHERE planning_method = 'rop'",
        ),
    ] {
        rejects(&pool, CHECK, constraint, sql).await;
    }
    sqlx::query(
        "UPDATE item_planning_policy SET lot_sizing_rule = 'min_max', fixed_order_qty = NULL,
                max_stock_qty = 30 WHERE planning_method = 'rop'",
    )
    .execute(&pool)
    .await?;
    rejects(
        &pool,
        CHECK,
        "item_planning_policy_check4",
        "UPDATE item_planning_policy SET reorder_point_qty = NULL WHERE planning_method = 'rop'",
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn sources_require_their_own_route_and_valid_dates(pool: PgPool) -> Result<(), sqlx::Error> {
    buy_source(&pool).await?;
    site(&pool, "B").await?;
    sqlx::raw_sql(
        "INSERT INTO bom (number, type_id, status_id)
         VALUES ('BOM', (SELECT id FROM bom_type WHERE code = 'standard'),
                 (SELECT id FROM bom_status WHERE code = 'active'));
         INSERT INTO item_source (id, item_id, site_location_id, source_type, bom_id)
         VALUES (uuidv7(), (SELECT id FROM item), (SELECT id FROM location WHERE number = 'A'),
                 'make', (SELECT id FROM bom));
         INSERT INTO item_source (id, item_id, site_location_id, source_type, src_site_location_id)
         VALUES (uuidv7(), (SELECT id FROM item), (SELECT id FROM location WHERE number = 'A'),
                 'transfer', (SELECT id FROM location WHERE number = 'B'));",
    )
    .execute(&pool)
    .await?;
    for (constraint, sql) in [
        (
            "item_source_check2",
            "UPDATE item_source SET vendor_id = NULL WHERE source_type = 'buy'",
        ),
        (
            "item_source_check4",
            "UPDATE item_source SET bom_id = NULL WHERE source_type = 'make'",
        ),
        (
            "item_source_check3",
            "UPDATE item_source SET src_site_location_id = site_location_id WHERE source_type = 'transfer'",
        ),
        (
            "item_source_check1",
            "UPDATE item_source SET effective_at = '2026-12-20 00:00Z', expiration_at = '2026-12-19 00:00Z'",
        ),
    ] {
        rejects(&pool, CHECK, constraint, sql).await;
    }
    Ok(())
}

const INSERT_RUN: &str = "INSERT INTO mrp_run
         (id, admission_seq, base_firming_seq, status, engine_version,
          snapshot_at, calc_horizon_date)
     VALUES (uuidv7(), 1, 0, 'running', 'test', '2026-12-18 00:00Z', '2027-06-30')";

const INSERT_SIMULATION: &str = "INSERT INTO mrp_run
         (id, admission_seq, base_firming_seq, status, engine_version,
          snapshot_at, calc_horizon_date, simulation)
     VALUES (uuidv7(), 0, 0, 'running', 'test', '2026-12-18 00:00Z', '2027-06-30', true)";

#[sqlx::test(migrations = "../../migrations")]
async fn run_type_cannot_change_during_planning_or_completion(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    sqlx::query(INSERT_SIMULATION).execute(&pool).await?;
    for sql in [
        "UPDATE mrp_run SET simulation = false, status = 'published' WHERE simulation",
        "UPDATE mrp_run SET simulation = true, status = 'completed' WHERE NOT simulation",
        "UPDATE mrp_run SET simulation = NOT simulation",
    ] {
        rejects(&pool, RUN_GUARD, "mrp_run_transition", sql).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulation_and_authoritative_outcomes_are_distinct(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    sqlx::query(INSERT_SIMULATION).execute(&pool).await?;
    for sql in [
        "UPDATE mrp_run SET status = 'completed' WHERE NOT simulation",
        "UPDATE mrp_run SET status = 'stale' WHERE simulation",
        "UPDATE mrp_run SET status = 'published' WHERE simulation",
    ] {
        rejects(&pool, CHECK, "mrp_run_status_check", sql).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn subsidiary_scope_requires_simulation(pool: PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO subsidiary (number, name, status_id)
         VALUES ('CO', 'Company', (SELECT id FROM subsidiary_status WHERE code = 'active'))",
    )
    .execute(&pool)
    .await?;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    rejects(
        &pool,
        CHECK,
        "mrp_run_check",
        "UPDATE mrp_run SET subsidiary_id = (SELECT id FROM subsidiary)",
    )
    .await;
    sqlx::query(INSERT_SIMULATION).execute(&pool).await?;
    sqlx::query("UPDATE mrp_run SET subsidiary_id = (SELECT id FROM subsidiary) WHERE simulation")
        .execute(&pool)
        .await?;
    Ok(())
}

// Use fresh IDs for the guard tests. After publication, try free stock
// so the supply key does not duplicate the planned order supply.
const INSERT_PLAN: &str =
    "INSERT INTO mrp_planned_order (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                                    item_source_id, order_type, vendor_id, quantity, start_qty, required_release_date,
                                    release_date, receipt_date, available_date, trigger_type)
     SELECT uuidv7(), runs.run_id, item_id, site_location_id, default_demand_pool_id(),
            id, 'purchase', vendor_id, 5, 5, '2026-12-18', '2026-12-18', '2026-12-20', '2026-12-20', 'mrp_shortage'
     FROM item_source CROSS JOIN (SELECT id AS run_id FROM mrp_run) runs";

async fn check_source_changes(
    pool: &PgPool,
    order: &'static str,
    constraint: &str,
) -> sqlx::Result<()> {
    buy_source(pool).await?;
    site(pool, "B").await?;
    sqlx::raw_sql(
        "INSERT INTO item (number, name, uom_type_id, stock_uom_id, type_id, status_id)
         SELECT 'OTHER', 'Other', uom_type_id, stock_uom_id, type_id, status_id FROM item;
         INSERT INTO vendor (number, name, type_id, status_id)
         SELECT 'V2', 'Other vendor', type_id, status_id FROM vendor;",
    )
    .execute(pool)
    .await?;

    let changed = sqlx::query(
        "UPDATE item_source SET item_id = (SELECT id FROM item WHERE number = 'OTHER')",
    )
    .execute(pool)
    .await?;
    assert_eq!(changed.rows_affected(), 1);
    let inserted = sqlx::query(order).execute(pool).await?;
    assert_eq!(inserted.rows_affected(), 1);

    let changed = sqlx::query(
        "UPDATE item_source SET vendor_id = (SELECT id FROM vendor WHERE number = 'V2'),
                effective_at = '2026-12-19 00:00Z', expiration_at = '2027-01-01 00:00Z',
                priority = 2, min_order_qty = 2, max_order_qty = 10, order_multiple = 2, active = false",
    )
    .execute(pool)
    .await?;
    assert_eq!(changed.rows_affected(), 1);
    for sql in [
        "UPDATE item_source SET site_location_id = (SELECT id FROM location WHERE number = 'B')",
        "UPDATE item_source SET item_id = (SELECT id FROM item WHERE number = 'PART')",
    ] {
        rejects(pool, FOREIGN_KEY, constraint, sql).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn planned_order_keeps_the_source_item_and_site(pool: PgPool) -> sqlx::Result<()> {
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    check_source_changes(&pool, INSERT_PLAN, "mrp_planned_order_source_fk").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn firm_planned_order_alone_keeps_the_source_item_and_site(pool: PgPool) -> sqlx::Result<()> {
    check_source_changes(
        &pool,
        "INSERT INTO mrp_firm_planned_order (
             id, origin_run_id, origin_planned_order_id, item_id, site_location_id,
             demand_pool_id, item_source_id, order_type, vendor_id, quantity, start_qty,
             release_date, receipt_date, available_date)
         SELECT uuidv7(), uuidv7(), uuidv7(), item_id, site_location_id, default_demand_pool_id(),
                id, 'purchase', vendor_id, 5, 5, '2026-12-18', '2026-12-20', '2026-12-20'
         FROM item_source",
        "mrp_firm_planned_order_source_fk",
    )
    .await
}

const INSERT_SUPPLY: &str = "INSERT INTO mrp_supply (id, mrp_run_id, supply_type, planned_order_id)
     SELECT uuidv7(), mrp_run_id, 'planned_order', id FROM mrp_planned_order";

const FREE_STOCK: &str =
    "INSERT INTO mrp_supply (id, mrp_run_id, supply_type, item_id, site_location_id, demand_pool_id)
     SELECT uuidv7(), mrp_run_id, 'inventory', item_id, site_location_id, demand_pool_id
     FROM mrp_planned_order";

const INSERT_REQUIREMENT: &str =
    "INSERT INTO mrp_requirement (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                                  demand_forecast_id, need_date, required_qty, covered_on_time_qty)
     SELECT uuidv7(), mrp_run_id, item_id, site_location_id, demand_pool_id,
            (SELECT id FROM demand_forecast), available_date, quantity, quantity FROM mrp_planned_order";

const INSERT_PEG: &str = "INSERT INTO mrp_pegging
         (id, mrp_run_id, requirement_id, pegging_type, supply_id, pegged_qty)
     SELECT uuidv7(), r.mrp_run_id, r.id, 'soft', s.id, r.required_qty
     FROM mrp_requirement r JOIN mrp_supply s ON s.mrp_run_id = r.mrp_run_id";

const INSERT_MESSAGE: &str =
    "INSERT INTO mrp_action_message (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                                     action_type, reason)
     SELECT uuidv7(), mrp_run_id, item_id, site_location_id, demand_pool_id, 'shortage', 'Test shortage'
     FROM mrp_requirement";

async fn running_outputs(pool: &PgPool) -> Result<(), sqlx::Error> {
    buy_source(pool).await?;
    for sql in [
        INSERT_RUN,
        INSERT_PLAN,
        INSERT_SUPPLY,
        INSERT_REQUIREMENT,
        INSERT_PEG,
        INSERT_MESSAGE,
    ] {
        let result = sqlx::query(sql).execute(pool).await?;
        assert_eq!(result.rows_affected(), 1, "{sql}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn requirements_balance_and_action_targets_match_their_type(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    running_outputs(&pool).await?;
    for (constraint, sql) in [
        (
            "mrp_requirement_check",
            "UPDATE mrp_requirement SET uncovered_qty = 1",
        ),
        (
            "mrp_requirement_demand_check",
            "UPDATE mrp_requirement SET demand_forecast_id = NULL",
        ),
        (
            "mrp_requirement_demand_check",
            "UPDATE mrp_requirement SET demand_planned_order_id = (SELECT id FROM mrp_planned_order)",
        ),
        (
            "mrp_action_message_check",
            "UPDATE mrp_action_message SET requirement_id = (SELECT id FROM mrp_requirement), supply_id = (SELECT id FROM mrp_supply)",
        ),
    ] {
        rejects(&pool, CHECK, constraint, sql).await;
    }

    sqlx::raw_sql(
        "UPDATE mrp_requirement SET covered_on_time_qty = 2, covered_late_qty = 1, uncovered_qty = 2,
                enables_supply_id = (SELECT id FROM mrp_supply);
         UPDATE mrp_action_message SET requirement_id = (SELECT id FROM mrp_requirement);",
    )
    .execute(&pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn hard_inventory_pegs_require_a_lock_and_stock_identity(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    running_outputs(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO inventory (id, item_id, quantity, uom_id, location_id, type_id, status_id)
         SELECT 'STOCK', id, 5, stock_uom_id, (SELECT id FROM location),
                (SELECT id FROM inventory_type WHERE code = 'stock'),
                (SELECT id FROM inventory_status WHERE code = 'active') FROM item;
         INSERT INTO customer (number, name, type_id, status_id)
         VALUES ('C', 'Customer', (SELECT id FROM customer_type WHERE code = 'standard'),
                 (SELECT id FROM customer_status WHERE code = 'active'));
         INSERT INTO sales_order (number, subsidiary_id, type_id, status_id, customer_id, site_location_id)
         SELECT 'SO', subsidiary_id, (SELECT id FROM sales_order_type WHERE code = 'standard'),
                (SELECT id FROM sales_order_status WHERE code = 'open'), (SELECT id FROM customer), id FROM location;
         INSERT INTO sales_order_line (sales_order_id, line_number, number, status_id, item_id, ordered_quantity, uom_id)
         SELECT (SELECT id FROM sales_order), 10, 'SO-10', (SELECT id FROM sales_order_line_status WHERE code = 'open'),
                id, 5, stock_uom_id FROM item;
         INSERT INTO allocation (number, site_location_id, type_id, status_id)
         VALUES ('AL', (SELECT id FROM location), (SELECT id FROM allocation_type WHERE code = 'order_commit'),
                 (SELECT id FROM allocation_status WHERE code = 'active'));
         INSERT INTO allocation_line (allocation_id, line_number, number, status_id, item_id, demand_pool_id,
                                      supply_inventory_id, demand_sales_order_line_id, quantity, uom_id)
         SELECT (SELECT id FROM allocation), 10, 'AL-10', (SELECT id FROM allocation_line_status WHERE code = 'active'),
                item_id, demand_pool_id, 'STOCK', id, 5, uom_id FROM sales_order_line;
         UPDATE mrp_requirement SET demand_forecast_id = NULL, demand_sales_order_line_id = (SELECT id FROM sales_order_line);",
    )
    .execute(&pool)
    .await?;

    for (constraint, sql) in [
        (
            "mrp_pegging_check",
            "UPDATE mrp_pegging SET pegging_type = 'hard'",
        ),
        (
            "mrp_pegging_check",
            "UPDATE mrp_pegging SET allocation_line_id = (SELECT id FROM allocation_line)",
        ),
        (
            "mrp_supply_source_check",
            "UPDATE mrp_supply SET supply_type = 'inventory'",
        ),
        (
            "mrp_supply_source_check",
            "UPDATE mrp_supply SET inventory_id = 'STOCK'",
        ),
    ] {
        rejects(&pool, CHECK, constraint, sql).await;
    }
    for sql in [
        "UPDATE mrp_pegging SET supply_id = NULL",
        "UPDATE mrp_supply SET supply_type = NULL",
        "UPDATE mrp_supply SET id = NULL",
        // A run ID change on UPDATE hits the write guard before the constraint.
        "INSERT INTO mrp_supply (id, mrp_run_id, supply_type, planned_order_id)
         SELECT uuidv7(), NULL, 'planned_order', id FROM mrp_planned_order",
    ] {
        let result = sqlx::query(sql).execute(&pool).await;
        let error = result
            .as_ref()
            .err()
            .and_then(sqlx::Error::as_database_error);
        assert_eq!(
            error.and_then(|e| e.code()).as_deref(),
            Some("23502"),
            "{sql} returned {result:?}"
        );
    }
    sqlx::query(FREE_STOCK).execute(&pool).await?;
    sqlx::query(
        "UPDATE mrp_pegging SET supply_id = (SELECT id FROM mrp_supply WHERE supply_type = 'inventory')",
    )
    .execute(&pool)
    .await?;
    // persist rejects a hard peg on free stock before it reaches these tables.
    sqlx::raw_sql(
        "UPDATE mrp_supply SET item_id = NULL, site_location_id = NULL, demand_pool_id = NULL,
                inventory_id = 'STOCK' WHERE supply_type = 'inventory';
         UPDATE mrp_pegging SET pegging_type = 'hard', allocation_line_id = (SELECT id FROM allocation_line)",
    ).execute(&pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firm_planned_order_claims_a_planned_order_once_and_records_conversion(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    buy_source(&pool).await?;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    sqlx::query(INSERT_PLAN).execute(&pool).await?;
    sqlx::query("UPDATE mrp_run SET status = 'published'")
        .execute(&pool)
        .await?;
    let claim = "INSERT INTO mrp_firm_planned_order (
                     id, origin_run_id, origin_planned_order_id, item_id, site_location_id,
                     demand_pool_id, item_source_id, order_type, vendor_id, quantity, start_qty,
                     release_date, receipt_date, available_date)
                 SELECT uuidv7(), mrp_run_id, id, item_id, site_location_id, demand_pool_id,
                        item_source_id, order_type, vendor_id, quantity, quantity, release_date,
                        receipt_date, available_date
                 FROM mrp_planned_order";
    sqlx::query(claim).execute(&pool).await?;
    rejects(
        &pool,
        UNIQUE,
        "mrp_firm_planned_order_origin_planned_order_id_key",
        claim,
    )
    .await;
    for sql in [
        "UPDATE mrp_firm_planned_order SET status = 'converted'",
        "UPDATE mrp_firm_planned_order SET converted_purchase_order_id = uuidv7()",
    ] {
        rejects(&pool, CHECK, "mrp_firm_planned_order_conversion_check", sql).await;
    }
    sqlx::raw_sql(
        "INSERT INTO purchase_order (number, subsidiary_id, site_location_id, vendor_id, type_id, status_id)
         SELECT 'PO', subsidiary_id, id, (SELECT id FROM vendor),
                (SELECT id FROM purchase_order_type WHERE code = 'standard'),
                (SELECT id FROM purchase_order_status WHERE code = 'open') FROM location;
         UPDATE mrp_firm_planned_order SET status = 'converted', converted_purchase_order_id = (SELECT id FROM purchase_order)",
    )
    .execute(&pool)
    .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn run_transitions_preserve_freshness_and_terminal_metadata(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    for sql in [
        "UPDATE mrp_run SET status = 'superseded'",
        "UPDATE mrp_run SET status = 'published', admission_seq = 2",
        "UPDATE mrp_run SET status = 'published', base_firming_seq = 1",
    ] {
        rejects(&pool, RUN_GUARD, "mrp_run_transition", sql).await;
    }
    sqlx::query("UPDATE mrp_run SET status = 'published', completed_at = now()")
        .execute(&pool)
        .await?;
    for sql in [
        "UPDATE mrp_run SET status = 'running'",
        "UPDATE mrp_run SET status = 'failed'",
        "UPDATE mrp_run SET status = 'stale'",
        "UPDATE mrp_run SET admission_seq = 2",
        "UPDATE mrp_run SET base_firming_seq = 1",
        "UPDATE mrp_run SET status = 'superseded', snapshot_at = snapshot_at + interval '1 day'",
        "UPDATE mrp_run SET status = 'superseded', completed_at = NULL",
    ] {
        rejects(&pool, RUN_GUARD, "mrp_run_transition", sql).await;
    }
    sqlx::query("UPDATE mrp_run SET status = 'superseded'")
        .execute(&pool)
        .await?;
    for sql in [
        "UPDATE mrp_run SET status = 'running'",
        "UPDATE mrp_run SET status = 'published'",
        "UPDATE mrp_run SET snapshot_uri = 'changed'",
    ] {
        rejects(&pool, RUN_GUARD, "mrp_run_transition", sql).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn published_outputs_are_write_once_but_the_run_can_be_superseded(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    running_outputs(&pool).await?;
    sqlx::query("UPDATE mrp_run SET status = 'published'")
        .execute(&pool)
        .await?;

    for sql in [
        INSERT_PLAN,
        "UPDATE mrp_planned_order SET quantity = 6",
        "DELETE FROM mrp_planned_order",
        FREE_STOCK,
        "UPDATE mrp_supply SET supply_type = supply_type",
        "DELETE FROM mrp_supply",
        INSERT_REQUIREMENT,
        "UPDATE mrp_requirement SET at_risk = true",
        "DELETE FROM mrp_requirement",
        INSERT_PEG,
        "UPDATE mrp_pegging SET late = true",
        "DELETE FROM mrp_pegging",
        INSERT_MESSAGE,
        "UPDATE mrp_action_message SET reason = 'Changed'",
        "DELETE FROM mrp_action_message",
    ] {
        rejects(&pool, WRITE_GUARD, "mrp_output_run_running", sql).await;
    }

    let status: String = sqlx::query_scalar(
        "UPDATE mrp_run SET status = 'superseded' WHERE status = 'published' RETURNING status",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(status, "superseded");
    rejects(&pool, WRITE_GUARD, "mrp_output_run_running", INSERT_PLAN).await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_closed_run_rejects_the_whole_output_insert(pool: PgPool) -> Result<(), sqlx::Error> {
    planning_node(&pool).await?;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    sqlx::query(INSERT_SIMULATION).execute(&pool).await?;
    sqlx::query("UPDATE mrp_run SET status = 'completed' WHERE simulation")
        .execute(&pool)
        .await?;
    rejects(
        &pool,
        WRITE_GUARD,
        "mrp_output_run_running",
        "INSERT INTO mrp_action_message (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                                         action_type, reason)
         SELECT uuidv7(), id, (SELECT id FROM item), (SELECT id FROM location),
                default_demand_pool_id(), 'shortage', 'Test shortage'
         FROM mrp_run ORDER BY simulation",
    )
    .await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM mrp_action_message")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0, "the running run's row must also roll back");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_run_fails_the_foreign_key_at_insert(pool: PgPool) -> Result<(), sqlx::Error> {
    running_outputs(&pool).await?;
    for sql in [
        "INSERT INTO mrp_planned_order (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                                        item_source_id, order_type, vendor_id, quantity, start_qty, required_release_date,
                                        release_date, receipt_date, available_date, trigger_type)
         SELECT uuidv7(), uuidv7(), item_id, site_location_id, demand_pool_id, item_source_id,
                order_type, vendor_id, quantity, quantity, required_release_date, release_date, receipt_date,
                available_date, trigger_type FROM mrp_planned_order",
        "INSERT INTO mrp_supply (id, mrp_run_id, supply_type, item_id, site_location_id, demand_pool_id)
         SELECT uuidv7(), uuidv7(), 'inventory', item_id, site_location_id, demand_pool_id FROM mrp_planned_order",
        "INSERT INTO mrp_requirement (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                                      demand_forecast_id, parent_requirement_id, need_date,
                                      required_qty, covered_on_time_qty)
         SELECT uuidv7(), uuidv7(), item_id, site_location_id, demand_pool_id, demand_forecast_id, id, need_date, required_qty, covered_on_time_qty FROM mrp_requirement",
        "INSERT INTO mrp_pegging
             (id, mrp_run_id, requirement_id, pegging_type, supply_id, pegged_qty)
         SELECT uuidv7(), uuidv7(), id, 'soft', (SELECT id FROM mrp_supply), required_qty FROM mrp_requirement",
        "INSERT INTO mrp_action_message (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                                         action_type, reason)
         SELECT uuidv7(), uuidv7(), item_id, site_location_id, demand_pool_id,
                action_type, reason FROM mrp_action_message",
    ] {
        let mut tx = pool.begin().await?;
        sqlx::query("SET CONSTRAINTS ALL DEFERRED").execute(&mut *tx).await?;
        // A missing run can also break the composite requirement reference.
        let result = sqlx::query(sql).execute(&mut *tx).await;
        assert_eq!(
            result.as_ref().err().and_then(sqlx::Error::as_database_error)
                .and_then(|e| e.code()).as_deref(),
            Some(FOREIGN_KEY),
            "{sql} returned {result:?}"
        );
        tx.rollback().await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn dangling_requirement_links_fail_before_commit(pool: PgPool) -> Result<(), sqlx::Error> {
    running_outputs(&pool).await?;
    for (constraint, sql) in [
        (
            "mrp_requirement_mrp_run_id_parent_requirement_id_fkey",
            "UPDATE mrp_requirement SET parent_requirement_id = uuidv7()",
        ),
        (
            "mrp_pegging_mrp_run_id_requirement_id_fkey",
            "UPDATE mrp_pegging SET requirement_id = uuidv7()",
        ),
    ] {
        let mut tx = pool.begin().await?;
        sqlx::query("SET CONSTRAINTS ALL DEFERRED")
            .execute(&mut *tx)
            .await?;
        rejects(&mut *tx, FOREIGN_KEY, constraint, sql).await;
        tx.rollback().await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn bulk_insert_accepts_a_requirement_before_its_parent(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    buy_source(&pool).await?;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    sqlx::query(INSERT_PLAN).execute(&pool).await?;
    let rows = sqlx::query(
        "WITH parent AS (SELECT uuidv7() AS id)
         INSERT INTO mrp_requirement (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                                      demand_forecast_id, parent_requirement_id, need_date,
                                      required_qty, covered_on_time_qty)
         SELECT CASE WHEN child THEN uuidv7() ELSE parent.id END,
                mrp_run_id, item_id, site_location_id, demand_pool_id, (SELECT id FROM demand_forecast),
                CASE WHEN child THEN parent.id END, available_date, quantity, quantity
         FROM mrp_planned_order CROSS JOIN parent CROSS JOIN (VALUES (true), (false)) AS rows(child)
         ORDER BY child DESC",
    )
    .execute(&pool)
    .await?;
    assert_eq!(rows.rows_affected(), 2);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn output_insert_holds_the_run_against_status_changes(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    buy_source(&pool).await?;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    let mut writer = pool.begin().await?;
    sqlx::query(INSERT_PLAN).execute(&mut *writer).await?;

    // A status update needs this lock. A foreign key's KEY SHARE alone permits it.
    let result = sqlx::query("SELECT id FROM mrp_run FOR NO KEY UPDATE NOWAIT")
        .execute(&pool)
        .await;
    assert_eq!(
        result
            .as_ref()
            .err()
            .and_then(sqlx::Error::as_database_error)
            .and_then(|e| e.code())
            .as_deref(),
        Some("55P03"),
        "expected the insert to block publication, got {result:?}"
    );
    writer.commit().await?;
    sqlx::query("UPDATE mrp_run SET status = 'published'")
        .execute(&pool)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_referenced_run_cannot_be_deleted_even_temporarily(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    buy_source(&pool).await?;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    sqlx::query(INSERT_PLAN).execute(&pool).await?;
    sqlx::query("UPDATE mrp_run SET status = 'published'")
        .execute(&pool)
        .await?;
    let mut tx = pool.begin().await?;
    rejects(
        &mut *tx,
        "23001", // PostgreSQL reports an immediate RESTRICT violation.
        "mrp_planned_order_mrp_run_id_fkey",
        "DELETE FROM mrp_run",
    )
    .await;
    tx.rollback().await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn deleting_a_run_cannot_unlock_its_output(pool: PgPool) -> Result<(), sqlx::Error> {
    buy_source(&pool).await?;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    sqlx::query(INSERT_PLAN).execute(&pool).await?;
    sqlx::query("UPDATE mrp_run SET status = 'published'")
        .execute(&pool)
        .await?;
    rejects(
        &pool,
        WRITE_GUARD,
        "mrp_output_run_running",
        "WITH removed AS (DELETE FROM mrp_run WHERE status = 'published' RETURNING id)
         DELETE FROM mrp_planned_order USING removed WHERE mrp_run_id = removed.id",
    )
    .await;

    // The destination exists, but the original run must also be locked.
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    rejects(
        &pool,
        WRITE_GUARD,
        "mrp_output_run_running",
        "WITH removed AS (DELETE FROM mrp_run WHERE status = 'published' RETURNING id)
         UPDATE mrp_planned_order SET mrp_run_id = (SELECT id FROM mrp_run WHERE status = 'running')
         FROM removed WHERE mrp_run_id = removed.id",
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn temporary_run_copy_cannot_unlock_published_output(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    running_outputs(&pool).await?;
    sqlx::query("UPDATE mrp_run SET status = 'published'")
        .execute(&pool)
        .await?;
    for sql in [
        INSERT_MESSAGE,
        "UPDATE mrp_action_message SET reason = 'Changed'",
    ] {
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(
            "CREATE TEMP TABLE mrp_run ON COMMIT DROP AS SELECT * FROM mrp_run;
             UPDATE pg_temp.mrp_run SET status = 'running';",
        )
        .execute(&mut *tx)
        .await?;
        rejects(&mut *tx, WRITE_GUARD, "mrp_output_run_running", sql).await;
        tx.rollback().await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn moving_output_checks_both_runs(pool: PgPool) -> Result<(), sqlx::Error> {
    running_outputs(&pool).await?;
    sqlx::raw_sql(
        "UPDATE mrp_run SET status = 'published';
         INSERT INTO mrp_run (id, admission_seq, base_firming_seq, status, engine_version,
                              snapshot_at, calc_horizon_date, simulation)
         SELECT uuidv7(), 0, 0, 'running', engine_version, snapshot_at, calc_horizon_date, true FROM mrp_run;
         INSERT INTO mrp_action_message (id, mrp_run_id, item_id, site_location_id, demand_pool_id,
                                         action_type, reason)
         SELECT uuidv7(), (SELECT id FROM mrp_run WHERE simulation), item_id, site_location_id,
                demand_pool_id, action_type, reason FROM mrp_action_message;",
    )
    .execute(&pool)
    .await?;

    for sql in [
        "UPDATE mrp_action_message SET mrp_run_id = (SELECT id FROM mrp_run WHERE simulation)
         WHERE mrp_run_id = (SELECT id FROM mrp_run WHERE NOT simulation)",
        "UPDATE mrp_action_message SET mrp_run_id = (SELECT id FROM mrp_run WHERE NOT simulation)
         WHERE mrp_run_id = (SELECT id FROM mrp_run WHERE simulation)",
    ] {
        rejects(&pool, WRITE_GUARD, "mrp_output_run_running", sql).await;
    }
    let deleted = sqlx::query(
        "DELETE FROM mrp_action_message WHERE mrp_run_id = (SELECT id FROM mrp_run WHERE simulation)",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        deleted.rows_affected(),
        1,
        "running output should be editable"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn completed_failed_and_stale_runs_cannot_receive_output(
    pool: PgPool,
) -> Result<(), sqlx::Error> {
    buy_source(&pool).await?;
    for (status, insert) in [
        ("failed", INSERT_RUN),
        ("stale", INSERT_RUN),
        ("completed", INSERT_SIMULATION),
    ] {
        sqlx::query(insert).execute(&pool).await?;
        sqlx::query("UPDATE mrp_run SET status = $1")
            .bind(status)
            .execute(&pool)
            .await?;
        rejects(&pool, WRITE_GUARD, "mrp_output_run_running", INSERT_PLAN).await;
        for sql in [
            "UPDATE mrp_run SET status = 'running'",
            "UPDATE mrp_run SET base_firming_seq = 1",
        ] {
            rejects(&pool, RUN_GUARD, "mrp_run_transition", sql).await;
        }
        sqlx::query("DELETE FROM mrp_run").execute(&pool).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lot_id_rejected_on_planned_supply(pool: PgPool) -> sqlx::Result<()> {
    running_outputs(&pool).await?;
    rejects(
        &pool,
        CHECK,
        "mrp_supply_source_check",
        "UPDATE mrp_supply SET lot_id = 'LOT-A'",
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lot_id_rejected_with_inventory_id(pool: PgPool) -> sqlx::Result<()> {
    running_outputs(&pool).await?;
    rejects(
        &pool,
        CHECK,
        "mrp_supply_source_check",
        "UPDATE mrp_supply SET supply_type = 'inventory', planned_order_id = NULL,
                inventory_id = 'STOCK', lot_id = 'LOT-A'",
    )
    .await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn supply_identity_and_source_keys(pool: PgPool) -> sqlx::Result<()> {
    running_outputs(&pool).await?;
    // The primary key also rules out duplicates of the run and ID pair.
    // Check the composite key separately because it backs same-run references.
    let run_key: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_constraint WHERE conrelid = 'mrp_supply'::regclass
            AND contype = 'u' AND pg_get_constraintdef(oid) = 'UNIQUE (mrp_run_id, id)')",
    )
    .fetch_one(&pool)
    .await?;
    assert!(run_key);
    rejects(&pool, UNIQUE, "mrp_supply_pkey",
        "INSERT INTO mrp_supply (id, mrp_run_id, supply_type, item_id, site_location_id, demand_pool_id)
         SELECT s.id, s.mrp_run_id, 'inventory', p.item_id, p.site_location_id, p.demand_pool_id
         FROM mrp_supply s JOIN mrp_planned_order p
           ON p.mrp_run_id = s.mrp_run_id AND p.id = s.planned_order_id").await;
    rejects(&pool, UNIQUE, "mrp_supply_identity", INSERT_SUPPLY).await;
    for change in [
        "supply_type = 'unknown'",
        "planned_order_id = NULL",
        "work_order_id = uuidv7()",
        "item_id = (SELECT id FROM item)",
        "site_location_id = (SELECT id FROM location)",
        "demand_pool_id = default_demand_pool_id()",
    ] {
        rejects(
            &pool,
            CHECK,
            "mrp_supply_source_check",
            &format!("UPDATE mrp_supply SET {change}"),
        )
        .await;
    }
    for (supply, column) in [
        ("inventory", "inventory_id"),
        ("purchase_order_line", "purchase_order_line_id"),
        (
            "purchase_order_line_release",
            "purchase_order_line_release_id",
        ),
        ("work_order", "work_order_id"),
        ("transfer_in_transit", "transfer_order_line_id"),
        ("transfer_awaiting_dispatch", "transfer_order_line_id"),
        ("firm_planned_order", "firm_planned_order_id"),
    ] {
        let set = format!("UPDATE mrp_supply SET supply_type = '{supply}'");
        rejects(&pool, CHECK, "mrp_supply_source_check", &set).await;
        rejects(
            &pool,
            FOREIGN_KEY,
            &format!("mrp_supply_{column}_fkey"),
            &format!("{set}, planned_order_id = NULL, {column} = uuidv7()"),
        )
        .await;
    }
    sqlx::query(FREE_STOCK).execute(&pool).await?;
    rejects(&pool, UNIQUE, "mrp_supply_identity", FREE_STOCK).await;
    for (column, fk) in [
        ("item_id", "mrp_supply_item_id_fkey"),
        ("site_location_id", "mrp_supply_site_fk"),
        ("demand_pool_id", "mrp_supply_demand_pool_id_fkey"),
    ] {
        let change = |value: &str| {
            format!("UPDATE mrp_supply SET {column} = {value} WHERE supply_type = 'inventory'")
        };
        rejects(&pool, CHECK, "mrp_supply_source_check", &change("NULL")).await;
        rejects(&pool, FOREIGN_KEY, fk, &change("uuidv7()")).await;
    }
    for source in [
        "sales_order_line",
        "sales_order_line_release",
        "forecast",
        "work_order_operation_line",
        "transfer_order_line",
        "firm_planned_order_line",
    ] {
        let clear = if source == "forecast" {
            ""
        } else {
            "demand_forecast_id = NULL,"
        };
        rejects(
            &pool,
            FOREIGN_KEY,
            &format!("mrp_requirement_demand_{source}_id_fkey"),
            &format!("UPDATE mrp_requirement SET {clear} demand_{source}_id = uuidv7()"),
        )
        .await;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn output_links_cannot_cross_runs(pool: PgPool) -> sqlx::Result<()> {
    buy_source(&pool).await?;
    for sql in [
        INSERT_RUN,
        INSERT_SIMULATION,
        INSERT_PLAN,
        INSERT_SUPPLY,
        INSERT_REQUIREMENT,
        INSERT_PEG,
        INSERT_MESSAGE,
    ] {
        sqlx::query(sql).execute(&pool).await?;
    }
    for (table, column, parent) in [
        ("mrp_supply", "planned_order_id", "mrp_planned_order"),
        (
            "mrp_requirement",
            "demand_planned_order_id",
            "mrp_planned_order",
        ),
        ("mrp_requirement", "enables_supply_id", "mrp_supply"),
        (
            "mrp_requirement",
            "parent_requirement_id",
            "mrp_requirement",
        ),
        ("mrp_pegging", "requirement_id", "mrp_requirement"),
        ("mrp_pegging", "supply_id", "mrp_supply"),
        ("mrp_action_message", "requirement_id", "mrp_requirement"),
        ("mrp_action_message", "supply_id", "mrp_supply"),
    ] {
        let clear = if column == "demand_planned_order_id" {
            "demand_forecast_id = NULL,"
        } else {
            ""
        };
        let sql = format!("UPDATE {table} SET {clear} {column} =
            (SELECT id FROM {parent} WHERE mrp_run_id = (SELECT id FROM mrp_run WHERE simulation) ORDER BY id LIMIT 1)
            WHERE mrp_run_id = (SELECT id FROM mrp_run WHERE NOT simulation)");
        let mut tx = pool.begin().await?;
        sqlx::query("SET CONSTRAINTS ALL DEFERRED")
            .execute(&mut *tx)
            .await?;
        rejects(
            &mut *tx,
            FOREIGN_KEY,
            &format!("{table}_mrp_run_id_{column}_fkey"),
            &sql,
        )
        .await;
        tx.rollback().await?;
    }
    // The same free stock belongs in both runs.
    assert_eq!(
        sqlx::query(FREE_STOCK)
            .execute(&pool)
            .await?
            .rows_affected(),
        2
    );
    Ok(())
}
