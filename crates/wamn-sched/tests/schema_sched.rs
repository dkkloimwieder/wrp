mod common;

use common::{Fixture, SchedFixture};
use sqlx::{AssertSqlSafe, PgPool, Result};

const CHECK: &str = "23514";
const NOT_NULL: &str = "23502";
const UNIQUE: &str = "23505";
const FOREIGN_KEY: &str = "23503";

async fn rejects(pool: &PgPool, state: &str, sql: &str) {
    let result = sqlx::query(AssertSqlSafe(sql)).execute(pool).await;
    let code = result
        .as_ref()
        .err()
        .and_then(sqlx::Error::as_database_error)
        .and_then(|error| error.code());
    assert_eq!(code.as_deref(), Some(state), "{sql} returned {result:?}");
}

async fn duplicate_rows(pool: &PgPool, tables: &[&str]) {
    for table in tables {
        let sql = format!("INSERT INTO {table} SELECT * FROM {table}");
        let result = sqlx::query(AssertSqlSafe(sql)).execute(pool).await;
        let constraint = result
            .as_ref()
            .err()
            .and_then(sqlx::Error::as_database_error)
            .and_then(|e| e.constraint());
        assert_eq!(
            constraint,
            Some(format!("{table}_pkey").as_str()),
            "{result:?}"
        );
    }
}

async fn invalid_updates(pool: &PgPool, table: &str, changes: &[&str]) {
    for change in changes {
        rejects(pool, CHECK, &format!("UPDATE {table} SET {change}")).await;
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn write_back_and_operation_locks_are_absent(pool: PgPool) -> Result<()> {
    let remaining: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables
         WHERE table_schema = current_schema() AND table_name IN (
             'sched_assignment_record', 'production_assignment', 'production_assignment_operation',
             'production_assignment_operation_employee', 'production_assignment_operation_equipment',
             'production_execution_event_type', 'production_execution_event',
             'production_execution_operation_employee', 'production_execution_operation_equipment')
         UNION ALL
         SELECT table_name || '.' || column_name FROM information_schema.columns
         WHERE table_schema = current_schema() AND (table_name, column_name) IN (
             ('sched_planning_control', 'applied_run_id'),
             ('sched_run', 'respect_frozen_time_fence'),
             ('sched_site_policy', 'frozen_time_fence_s'),
             ('sched_work_order_operation_policy', 'locked'),
             ('sched_order', 'captured_updated_at'), ('sched_order', 'captured_status_id'),
             ('sched_order', 'captured_quantity'), ('sched_order', 'captured_built_quantity'),
             ('sched_order', 'captured_ops_hash'), ('sched_order', 'captured_exec_count'))
         UNION ALL
         SELECT conname::text FROM pg_constraint
         WHERE (conrelid = 'sched_order'::regclass AND conname = 'sched_order_capture')
            OR (conrelid = 'sched_planning_control'::regclass AND conname = 'sched_control_applied_run_fk')",
    )
    .fetch_all(&pool)
    .await?;
    assert!(
        remaining.is_empty(),
        "unexpected schema objects: {remaining:?}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn control_starts_with_one_empty_row(pool: PgPool) -> Result<()> {
    let rows: Vec<bool> = sqlx::query_scalar(
        "SELECT singleton_key AND authoritative_run_id IS NULL
                AND next_admission_seq = 0 AND published_admission_seq = 0
         FROM sched_planning_control ORDER BY singleton_key",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(rows, [true]);
    rejects(
        &pool,
        UNIQUE,
        "INSERT INTO sched_planning_control DEFAULT VALUES",
    )
    .await;
    invalid_updates(&pool, "sched_planning_control", &["singleton_key = false"]).await;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn shifts_require_one_end_and_positive_intervals(pool: PgPool) -> Result<()> {
    sqlx::raw_sql(include_str!(
        "../../../migrations/0001_wamn_base_standin.sql"
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar (id, code, name) VALUES (uuidv7(), 'C', 'Day');
         INSERT INTO shift_calendar_window (id, shift_calendar_id, weekday, start_time, end_time)
         SELECT uuidv7(), id, 0, '08:00', '16:00' FROM shift_calendar;
         INSERT INTO shift_calendar_exception (id, shift_calendar_id, start_at, end_at, available)
         SELECT uuidv7(), id, now(), now() + interval '1 hour', false FROM shift_calendar;",
    )
    .execute(&pool)
    .await?;
    duplicate_rows(
        &pool,
        &[
            "shift_calendar",
            "shift_calendar_window",
            "shift_calendar_exception",
        ],
    )
    .await;
    rejects(
        &pool,
        UNIQUE,
        "INSERT INTO shift_calendar (id, code, name) VALUES (uuidv7(), 'C', 'Other')",
    )
    .await;
    invalid_updates(
        &pool,
        "shift_calendar_window",
        &[
            "weekday = -1",
            "weekday = 7",
            "end_time = NULL",
            "duration_s = 1",
            "end_time = NULL, duration_s = 0",
            "end_time = NULL, duration_s = 86401",
        ],
    )
    .await;
    sqlx::query(
        "UPDATE shift_calendar_window SET weekday = 6, end_time = NULL, duration_s = 86400",
    )
    .execute(&pool)
    .await?;
    invalid_updates(&pool, "shift_calendar_exception", &["end_at = start_at"]).await;
    Ok(())
}

async fn resources(pool: &PgPool) -> Result<Fixture> {
    let f = Fixture::new(pool.clone()).await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar (id, code, name) VALUES (uuidv7(), 'C', 'Day');
         INSERT INTO sched_resource (id, site_location_id, resource_type, code, name, shift_calendar_id)
         SELECT uuidv7(), id, 'other', 'R', 'Bench', (SELECT id FROM shift_calendar) FROM location WHERE site;
         INSERT INTO sched_resource_group (id, site_location_id, code, name)
         SELECT uuidv7(), id, 'G', 'Benches' FROM location WHERE site;
         INSERT INTO sched_capability VALUES (uuidv7(), 'C', 'Cut');
         INSERT INTO sched_setup_family VALUES (uuidv7(), 'F', 'Flat');"
    ).execute(pool).await?;
    Ok(f)
}

#[sqlx::test(migrations = "../../migrations")]
async fn resource_group_rejects_a_member_from_another_site(pool: PgPool) -> Result<()> {
    let a = Fixture::named(pool.clone(), "a").await?;
    let b = Fixture::named(pool, "b").await?;
    let site_a = SchedFixture { base: &a };
    let site_b = SchedFixture { base: &b };
    let group = site_a.group("Benches", None).await?;
    let calendar = site_b.calendar("Day").await?;
    let resource = site_b.resource("Bench", calendar, "other", None).await?;

    for site in [site_a, site_b] {
        let error = site
            .member(group, resource)
            .await
            .expect_err("different sites");
        assert!(
            error
                .as_database_error()
                .is_some_and(|e| e.is_foreign_key_violation()),
            "{error}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn resources_require_sites_and_unique_business_keys(pool: PgPool) -> Result<()> {
    let f = resources(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO sched_site_policy (site_location_id) SELECT id FROM location WHERE site;
         INSERT INTO employee (number) VALUES ('O');
         INSERT INTO equipment (number, name, site_location_id) SELECT 'M', 'Mill', id FROM location WHERE site;
         UPDATE sched_resource_group SET work_center_id = (SELECT id FROM work_center);"
    ).execute(&pool).await?;
    // Check the location constraints before the membership foreign keys can reject these updates.
    for table in [
        "sched_site_policy",
        "sched_resource",
        "sched_resource_group",
    ] {
        rejects(
            &pool,
            FOREIGN_KEY,
            &format!("UPDATE {table} SET site_location_id = '{}'", f.site.bin),
        )
        .await;
    }
    sqlx::query(
        "INSERT INTO sched_resource_group_member (group_id, resource_id, site_location_id)
         SELECT g.id, r.id, g.site_location_id FROM sched_resource_group g CROSS JOIN sched_resource r",
    )
    .execute(&pool)
    .await?;
    duplicate_rows(
        &pool,
        &[
            "sched_site_policy",
            "sched_resource",
            "sched_resource_group",
            "sched_resource_group_member",
            "sched_capability",
            "sched_setup_family",
        ],
    )
    .await;
    invalid_updates(
        &pool,
        "sched_resource",
        &[
            "efficiency_factor = 0",
            "resource_type = 'unknown'",
            "resource_type = 'operator'",
            "resource_type = 'equipment'",
            "resource_type = 'work_center'",
            "employee_id = (SELECT id FROM employee)",
        ],
    )
    .await;
    for sql in [
        "INSERT INTO sched_resource (id, site_location_id, resource_type, code, name, shift_calendar_id)
         SELECT uuidv7(), site_location_id, 'tooling', code, name, shift_calendar_id FROM sched_resource",
        "INSERT INTO sched_resource_group SELECT uuidv7(), site_location_id, NULL, code, name FROM sched_resource_group",
        "INSERT INTO sched_resource_group SELECT uuidv7(), site_location_id, work_center_id, 'G2', name FROM sched_resource_group",
        "INSERT INTO sched_capability VALUES (uuidv7(), 'C', 'Other')",
        "INSERT INTO sched_setup_family VALUES (uuidv7(), 'F', 'Other')",
    ] {
        rejects(&pool, UNIQUE, sql).await;
    }
    for (resource_type, table) in [
        ("work_center", "work_center"),
        ("operator", "employee"),
        ("equipment", "equipment"),
    ] {
        let sql = format!(
            "INSERT INTO sched_resource (id, site_location_id, resource_type, {table}_id, code, name, shift_calendar_id)
             SELECT uuidv7(), site_location_id, '{resource_type}', (SELECT id FROM {table}), $1, name, shift_calendar_id
             FROM sched_resource WHERE code = 'R'"
        );
        sqlx::query(AssertSqlSafe(sql.as_str()))
            .bind(resource_type)
            .execute(&pool)
            .await?;
        rejects(&pool, UNIQUE, &sql.replace("$1", "'duplicate'")).await;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn capability_dates_and_setup_keys_are_unambiguous(pool: PgPool) -> Result<()> {
    resources(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO sched_resource_capability
         SELECT uuidv7(), r.id, c.id, now(), NULL FROM sched_resource r CROSS JOIN sched_capability c;
         INSERT INTO sched_setup_matrix (id, resource_id, from_type, to_setup_family_id, setup_s)
         SELECT uuidv7(), r.id, 'any', f.id, 0 FROM sched_resource r CROSS JOIN sched_setup_family f;"
    ).execute(&pool).await?;
    duplicate_rows(&pool, &["sched_resource_capability", "sched_setup_matrix"]).await;
    invalid_updates(
        &pool,
        "sched_resource_capability",
        &["expiration_at = effective_at"],
    )
    .await;
    invalid_updates(
        &pool,
        "sched_setup_matrix",
        &[
            "setup_s = -1",
            "from_type = 'unknown'",
            "from_type = 'family'",
            "from_setup_family_id = to_setup_family_id",
            "resource_id = NULL",
            "group_id = (SELECT id FROM sched_resource_group)",
        ],
    )
    .await;
    rejects(&pool, UNIQUE, "INSERT INTO sched_setup_matrix (id, resource_id, from_type, to_setup_family_id, setup_s)
             SELECT uuidv7(), resource_id, from_type, to_setup_family_id, 1 FROM sched_setup_matrix").await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn operation_policies_and_requirements_obey_the_same_limits(pool: PgPool) -> Result<()> {
    let f = resources(&pool).await?;
    let item = f.item("part").await?;
    f.bom("B", item).await?;
    f.work_order("WO", item, 1, 0, 0, 1).await?;
    for op in ["bom_operation", "work_order_operation"] {
        let policy = format!("sched_{op}_policy");
        let req = format!("sched_{op}_resource_req");
        let cap = format!("sched_{op}_req_capability");
        sqlx::raw_sql(AssertSqlSafe(format!(
            "INSERT INTO {policy} ({op}_id) SELECT id FROM {op};
             INSERT INTO {req} (id, {op}_id, line_number, resource_id, is_primary)
             SELECT uuidv7(), o.id, 1, r.id, true FROM {op} o CROSS JOIN sched_resource r;
             INSERT INTO {cap} SELECT q.id, c.id FROM {req} q CROSS JOIN sched_capability c;"
        )))
        .execute(&pool)
        .await?;
        invalid_updates(
            &pool,
            &policy,
            &[
                "fixed_run_s = -1",
                "queue_s = -1",
                "move_s = -1",
                "wait_s = -1",
            ],
        )
        .await;
        invalid_updates(
            &pool,
            &req,
            &[
                "quantity = 0, is_primary = false",
                "quantity = 2",
                "phase = 'unknown'",
                "assignment_policy = 'unknown'",
                "resource_id = NULL",
                "group_id = (SELECT id FROM sched_resource_group)",
            ],
        )
        .await;
        duplicate_rows(&pool, &[&policy, &cap, &req]).await;
        for (line, primary) in [(1, false), (2, true)] {
            rejects(
                &pool,
                UNIQUE,
                &format!(
                    "INSERT INTO {req} (id, {op}_id, line_number, resource_id, is_primary)
                 SELECT uuidv7(), {op}_id, {line}, resource_id, {primary} FROM {req}"
                ),
            )
            .await;
        }
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {req} (id, {op}_id, line_number, group_id, quantity)
             SELECT uuidv7(), o.id, n, g.id, 2 FROM {op} o CROSS JOIN sched_resource_group g
             CROSS JOIN (VALUES (2), (3)) t(n) ORDER BY n"
        )))
        .execute(&pool)
        .await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn run_options_and_outcomes_match_the_run_type(pool: PgPool) -> Result<()> {
    for (simulation, status) in [
        (false, "completed"),
        (false, "applied"),
        (false, "unknown"),
        (true, "published"),
        (true, "applied"),
        (true, "stale"),
        (true, "superseded"),
    ] {
        rejects(&pool, CHECK, &format!(
            "INSERT INTO sched_run (id, simulation, status, engine_version, planning_timezone, capacity_mode,
                                    direction, material_mode, priority_policy, snapshot_at, horizon_end_at)
             VALUES (uuidv7(), {simulation}, '{status}', '1', 'UTC', 'finite', 'forward', 'on', 'due',
                     now(), now() + interval '1 day')"
        )).await;
    }
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    invalid_updates(
        &pool,
        "sched_run",
        &[
            "capacity_mode = 'unknown'",
            "capacity_mode = 'infinite'",
            "direction = 'unknown'",
            "material_mode = 'unknown'",
            "material_scope = 'other'",
            "material_mode = 'off', material_scope = 'order'",
            "max_days_early = -2",
            "material_mode = 'off', max_days_early = -1",
            "material_mode = 'off', max_days_early = 2",
            "lookahead_s = -1",
            "horizon_end_at = snapshot_at",
        ],
    )
    .await;
    Ok(())
}

const INSERT_RUN: &str =
    "INSERT INTO sched_run (id, status, engine_version, planning_timezone, capacity_mode, direction,
                            material_mode, priority_policy, snapshot_at, horizon_end_at)
     VALUES (uuidv7(), 'running', '1', 'UTC', 'finite', 'forward', 'on', 'due', now(), now() + interval '1 day')";

const INSERT_WORK: &str =
    "INSERT INTO sched_order (id, sched_run_id, work_order_id, durable_key, item_id, site_location_id,
         qty, priority, due_at)
     SELECT uuidv7(), r.id, w.id, w.number, w.item_id, w.site_location_id, 0, 1, r.horizon_end_at FROM work_order w CROSS JOIN sched_run r";

#[sqlx::test(migrations = "../../migrations")]
async fn order_sources_are_exclusive(pool: PgPool) -> anyhow::Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    SchedFixture { base: &f }.advisory_run().await?;
    f.work_order("A", f.item("part").await?, 1, 0, 0, 1).await?;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    sqlx::query(INSERT_WORK).execute(&pool).await?;
    rejects(&pool, UNIQUE, INSERT_WORK).await;
    // The primary key also rejects a duplicate id. Check the run key directly.
    let run_key: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_constraint WHERE conrelid = 'sched_order'::regclass
             AND contype = 'u' AND pg_get_constraintdef(oid) = 'UNIQUE (sched_run_id, id)')",
    )
    .fetch_one(&pool)
    .await?;
    assert!(run_key);
    for column in [
        "id",
        "sched_run_id",
        "durable_key",
        "item_id",
        "site_location_id",
        "qty",
        "priority",
        "due_at",
    ] {
        rejects(
            &pool,
            NOT_NULL,
            &format!("UPDATE sched_order SET {column} = NULL"),
        )
        .await;
    }
    invalid_updates(
        &pool,
        "sched_order",
        &["qty = -0.000001", "planned_order_id = uuidv7()"],
    )
    .await;
    for change in [
        "work_order_id = uuidv7()",
        "item_id = uuidv7()",
        "site_location_id = uuidv7()",
    ] {
        rejects(
            &pool,
            FOREIGN_KEY,
            &format!("UPDATE sched_order SET {change}"),
        )
        .await;
    }
    rejects(
        &pool,
        FOREIGN_KEY,
        &format!("UPDATE sched_order SET site_location_id = '{}'", f.site.bin),
    )
    .await;
    for (column, table) in [
        ("firm_planned_order_id", "mrp_firm_planned_order"),
        ("planned_order_id", "mrp_planned_order"),
    ] {
        let insert = format!(
            "INSERT INTO sched_order (id, sched_run_id, {column}, durable_key, item_id, site_location_id, qty, priority, due_at)
             SELECT uuidv7(), r.id, p.id, 'route', p.item_id, p.site_location_id, p.quantity, 0, r.horizon_end_at
             FROM sched_run r CROSS JOIN {table} p ORDER BY p.id LIMIT 1"
        );
        sqlx::query(AssertSqlSafe(insert.as_str()))
            .execute(&pool)
            .await?;
        rejects(&pool, UNIQUE, &insert).await;
        let update =
            |change: &str| format!("UPDATE sched_order SET {change} WHERE {column} IS NOT NULL");
        rejects(&pool, FOREIGN_KEY, &update(&format!("{column} = uuidv7()"))).await;
        rejects(&pool, CHECK, &update(&format!("{column} = NULL"))).await;
    }
    rejects(&pool, CHECK, "UPDATE sched_order SET planned_order_id = uuidv7() WHERE firm_planned_order_id IS NOT NULL").await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn results_require_valid_types_quantities_intervals_and_run_links(
    pool: PgPool,
) -> Result<()> {
    let f = resources(&pool).await?;
    let item = f.item("part").await?;
    f.work_order("A", item, 1, 0, 0, 1).await?;
    f.bom("route", item).await?;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    sqlx::query(INSERT_WORK).execute(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO sched_operation_schedule (id, sched_run_id, sched_order_id, line_number, work_order_operation_id, status)
         SELECT uuidv7(), s.sched_run_id, s.id, o.line_number, o.id, 'scheduled'
         FROM sched_order s JOIN work_order_operation o USING (work_order_id);
         INSERT INTO sched_resource_booking (id, sched_run_id, operation_schedule_id, req_line_number, resource_id,
                                             phase, segment_start_at, segment_end_at)
         SELECT uuidv7(), sched_run_id, id, 1, (SELECT id FROM sched_resource), 'run', now(), now() + interval '1 hour'
         FROM sched_operation_schedule;
         INSERT INTO sched_capacity_load (id, sched_run_id, group_id, bucket_start_at, bucket_end_at, capacity_s, load_s)
         SELECT uuidv7(), id, (SELECT id FROM sched_resource_group), snapshot_at, horizon_end_at, 0, 0 FROM sched_run;
         INSERT INTO sched_capacity_load_capability (capacity_load_id, capability_id)
         SELECT l.id, c.id FROM sched_capacity_load l CROSS JOIN sched_capability c;
         INSERT INTO sched_exception_message (id, sched_run_id, exception_type, reason, occur_at)
         SELECT uuidv7(), id, 'late_finish', 'Late', NULL FROM sched_run;
         UPDATE sched_exception_message SET occur_at = now();"
    ).execute(&pool).await?;
    for sql in [
        "UPDATE sched_operation_schedule SET sched_order_id = NULL",
        "UPDATE sched_operation_schedule SET line_number = NULL",
    ] {
        rejects(&pool, NOT_NULL, sql).await;
    }
    invalid_updates(
        &pool,
        "sched_operation_schedule",
        &[
            "work_order_operation_id = NULL",
            "bom_operation_id = (SELECT id FROM bom_operation)",
            "setup_s = -1",
            "run_s = -1",
            "late_s = -1",
            "status = 'locked'",
            "status = 'unknown'",
        ],
    )
    .await;
    invalid_updates(
        &pool,
        "sched_resource_booking",
        &[
            "quantity = 0",
            "phase = 'unknown'",
            "segment_end_at = segment_start_at",
            "resource_id = NULL",
            "group_id = (SELECT id FROM sched_resource_group)",
        ],
    )
    .await;
    invalid_updates(
        &pool,
        "sched_capacity_load",
        &[
            "capacity_s = -1",
            "load_s = -1",
            "bucket_end_at = bucket_start_at",
            "group_id = NULL",
            "resource_id = (SELECT id FROM sched_resource)",
        ],
    )
    .await;
    invalid_updates(&pool, "sched_exception_message", &[
        "exception_type = 'unknown'",
        "exception_type = 'locked_overlap'",
        "exception_type = 'locked_precedence_violation'",
        "exception_type = 'locked_material_violation'",
        "exception_type = 'locked_capability_violation'",
        "exception_type = 'locked_late'",
        "resource_id = (SELECT id FROM sched_resource), group_id = (SELECT id FROM sched_resource_group)",
    ]).await;
    rejects(&pool, UNIQUE,
        "INSERT INTO sched_operation_schedule (id, sched_run_id, sched_order_id, line_number, bom_operation_id, status)
         SELECT uuidv7(), sched_run_id, sched_order_id, line_number, (SELECT id FROM bom_operation), 'scheduled'
         FROM sched_operation_schedule"
    ).await;
    duplicate_rows(
        &pool,
        &[
            "sched_run",
            "sched_order",
            "sched_operation_schedule",
            "sched_resource_booking",
            "sched_capacity_load",
            "sched_capacity_load_capability",
            "sched_exception_message",
        ],
    )
    .await;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    rejects(&pool, FOREIGN_KEY,
        "UPDATE sched_resource_booking b SET sched_run_id = (SELECT id FROM sched_run WHERE id <> b.sched_run_id)"
    ).await;
    for change in [
        "work_order_operation_id = uuidv7()",
        "work_order_operation_id = NULL, bom_operation_id = uuidv7()",
        "sched_order_id = uuidv7()",
    ] {
        rejects(
            &pool,
            FOREIGN_KEY,
            &format!("UPDATE sched_operation_schedule SET {change}"),
        )
        .await;
    }
    rejects(
        &pool,
        CHECK,
        "UPDATE sched_exception_message SET operation_schedule_id = (SELECT id FROM sched_operation_schedule)",
    ).await;
    sqlx::query("UPDATE sched_exception_message SET sched_order_id = (SELECT id FROM sched_order)")
        .execute(&pool)
        .await?;
    rejects(&pool, FOREIGN_KEY, "UPDATE sched_exception_message e SET sched_run_id = (SELECT id FROM sched_run WHERE id <> e.sched_run_id)").await;
    rejects(
        &pool,
        FOREIGN_KEY,
        "UPDATE sched_exception_message SET operation_schedule_id = uuidv7()",
    )
    .await;
    sqlx::query("UPDATE sched_exception_message SET operation_schedule_id = (SELECT id FROM sched_operation_schedule)").execute(&pool).await?;
    rejects(&pool, FOREIGN_KEY, "UPDATE sched_exception_message e SET sched_run_id = (SELECT id FROM sched_run WHERE id <> e.sched_run_id)").await;
    // Insert a new child so no booking or message can cause this rejection.
    rejects(
        &pool,
        FOREIGN_KEY,
        "INSERT INTO sched_operation_schedule
        (id, sched_run_id, sched_order_id, line_number, work_order_operation_id, status)
        SELECT uuidv7(), r.id, o.sched_order_id, 20, o.work_order_operation_id, 'scheduled'
        FROM sched_operation_schedule o JOIN sched_run r ON r.id <> o.sched_run_id",
    )
    .await;
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT attname::text FROM pg_attribute
         WHERE attrelid = 'sched_capacity_load_capability'::regclass AND attnum > 0 AND NOT attisdropped
         ORDER BY attnum"
    ).fetch_all(&pool).await?;
    assert_eq!(columns, ["capacity_load_id", "capability_id"]);
    Ok(())
}
