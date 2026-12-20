#[path = "../../wamn-mrp/tests/common/mod.rs"]
mod common;

use common::Fixture;
use sqlx::{AssertSqlSafe, PgPool, Result};

const CHECK: &str = "23514";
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
async fn control_starts_with_one_empty_row(pool: PgPool) -> Result<()> {
    let rows: Vec<bool> = sqlx::query_scalar(
        "SELECT singleton_key AND authoritative_run_id IS NULL AND applied_run_id IS NULL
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

#[sqlx::test(migrations = "../../migrations")]
async fn shifts_require_one_end_and_positive_intervals(pool: PgPool) -> Result<()> {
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
            "duration_minutes = 1",
            "end_time = NULL, duration_minutes = 0",
            "end_time = NULL, duration_minutes = 1441",
        ],
    )
    .await;
    sqlx::query(
        "UPDATE shift_calendar_window SET weekday = 6, end_time = NULL, duration_minutes = 1440",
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
async fn resources_require_sites_and_unique_business_keys(pool: PgPool) -> Result<()> {
    let f = resources(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO sched_site_policy (site_location_id) SELECT id FROM location WHERE site;
         INSERT INTO employee (number) VALUES ('O');
         INSERT INTO equipment (number, name, site_location_id) SELECT 'M', 'Mill', id FROM location WHERE site;
         INSERT INTO sched_resource_group_member SELECT g.id, r.id FROM sched_resource_group g CROSS JOIN sched_resource r;
         UPDATE sched_resource_group SET work_center_id = (SELECT id FROM work_center);"
    ).execute(&pool).await?;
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
    invalid_updates(&pool, "sched_site_policy", &["freeze_window_seconds = -1"]).await;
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
    for (kind, table) in [
        ("work_center", "work_center"),
        ("operator", "employee"),
        ("equipment", "equipment"),
    ] {
        let sql = format!(
            "INSERT INTO sched_resource (id, site_location_id, resource_type, {table}_id, code, name, shift_calendar_id)
             SELECT uuidv7(), site_location_id, '{kind}', (SELECT id FROM {table}), $1, name, shift_calendar_id
             FROM sched_resource WHERE code = 'R'"
        );
        sqlx::query(AssertSqlSafe(sql.as_str()))
            .bind(kind)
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
         INSERT INTO sched_setup_matrix (id, resource_id, from_type, to_setup_family_id, setup_seconds)
         SELECT uuidv7(), r.id, 'any', f.id, 0 FROM sched_resource r CROSS JOIN sched_setup_family f;"
    ).execute(&pool).await?;
    duplicate_rows(&pool, &["sched_resource_capability", "sched_setup_matrix"]).await;
    invalid_updates(
        &pool,
        "sched_resource_capability",
        &["expires_at = effective_from"],
    )
    .await;
    invalid_updates(
        &pool,
        "sched_setup_matrix",
        &[
            "setup_seconds = -1",
            "from_type = 'unknown'",
            "from_type = 'family'",
            "from_setup_family_id = to_setup_family_id",
            "resource_id = NULL",
            "group_id = (SELECT id FROM sched_resource_group)",
        ],
    )
    .await;
    rejects(&pool, UNIQUE, "INSERT INTO sched_setup_matrix (id, resource_id, from_type, to_setup_family_id, setup_seconds)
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
                "fixed_run_seconds = -1",
                "queue_seconds = -1",
                "move_seconds = -1",
                "wait_seconds = -1",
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
                "continuity = 'unknown'",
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
async fn run_options_and_outcomes_match_the_run_kind(pool: PgPool) -> Result<()> {
    for (simulation, status) in [
        (false, "completed"),
        (false, "unknown"),
        (true, "published"),
        (true, "applied"),
        (true, "stale"),
        (true, "superseded"),
    ] {
        rejects(&pool, CHECK, &format!(
            "INSERT INTO sched_run (id, simulation, status, engine_version, planning_timezone, capacity_mode,
                                    direction, material_mode, dispatch_policy, as_of_at, horizon_end_at)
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
            "lookahead_seconds = -1",
            "horizon_end_at = as_of_at",
        ],
    )
    .await;
    Ok(())
}

const INSERT_RUN: &str =
    "INSERT INTO sched_run (id, status, engine_version, planning_timezone, capacity_mode, direction,
                            material_mode, dispatch_policy, as_of_at, horizon_end_at)
     VALUES (uuidv7(), 'running', '1', 'UTC', 'finite', 'forward', 'on', 'due', now(), now() + interval '1 day')";

#[sqlx::test(migrations = "../../migrations")]
async fn results_require_valid_kinds_quantities_intervals_and_run_links(
    pool: PgPool,
) -> Result<()> {
    resources(&pool).await?;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO sched_operation_schedule (id, sched_run_id, order_type, order_id, operation_id, status)
         SELECT uuidv7(), id, 'work_order', uuidv7(), uuidv7(), 'scheduled' FROM sched_run;
         INSERT INTO sched_resource_booking (id, sched_run_id, operation_schedule_id, req_line_number, resource_id,
                                             phase, segment_start_at, segment_end_at)
         SELECT uuidv7(), sched_run_id, id, 1, (SELECT id FROM sched_resource), 'run', now(), now() + interval '1 hour'
         FROM sched_operation_schedule;
         INSERT INTO sched_capacity_load (id, sched_run_id, group_id, bucket_start_at, bucket_end_at, capacity_seconds, load_seconds)
         SELECT uuidv7(), id, (SELECT id FROM sched_resource_group), as_of_at, horizon_end_at, 0, 0 FROM sched_run;
         INSERT INTO sched_capacity_load_capability (capacity_load_id, capability_id)
         SELECT l.id, c.id FROM sched_capacity_load l CROSS JOIN sched_capability c;
         INSERT INTO sched_exception (id, sched_run_id, exception_type, reason, timestamp_at)
         SELECT uuidv7(), id, 'late_finish', 'Late', NULL FROM sched_run;
         UPDATE sched_exception SET timestamp_at = now();"
    ).execute(&pool).await?;
    invalid_updates(
        &pool,
        "sched_operation_schedule",
        &[
            "order_type = 'unknown'",
            "setup_seconds = -1",
            "run_seconds = -1",
            "tardiness_seconds = -1",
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
            "capacity_seconds = -1",
            "load_seconds = -1",
            "bucket_end_at = bucket_start_at",
            "group_id = NULL",
            "resource_id = (SELECT id FROM sched_resource)",
        ],
    )
    .await;
    invalid_updates(&pool, "sched_exception", &[
        "exception_type = 'unknown'",
        "resource_id = (SELECT id FROM sched_resource), group_id = (SELECT id FROM sched_resource_group)",
    ]).await;
    rejects(&pool, UNIQUE,
        "INSERT INTO sched_operation_schedule (id, sched_run_id, order_type, order_id, operation_id, status)
         SELECT uuidv7(), sched_run_id, order_type, order_id, operation_id, 'pinned' FROM sched_operation_schedule"
    ).await;
    duplicate_rows(
        &pool,
        &[
            "sched_run",
            "sched_operation_schedule",
            "sched_resource_booking",
            "sched_capacity_load",
            "sched_capacity_load_capability",
            "sched_exception",
        ],
    )
    .await;
    sqlx::query(INSERT_RUN).execute(&pool).await?;
    rejects(&pool, FOREIGN_KEY,
        "UPDATE sched_resource_booking b SET sched_run_id = (SELECT id FROM sched_run WHERE id <> b.sched_run_id)"
    ).await;
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT attname::text FROM pg_attribute
         WHERE attrelid = 'sched_capacity_load_capability'::regclass AND attnum > 0 AND NOT attisdropped
         ORDER BY attnum"
    ).fetch_all(&pool).await?;
    assert_eq!(columns, ["capacity_load_id", "capability_id"]);
    Ok(())
}
