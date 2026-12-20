#[path = "../../wamn-mrp/tests/common/mod.rs"]
mod common;

use common::Fixture;
use sqlx::{AssertSqlSafe, PgPool, Result};

const OUTPUT: &str = "SC001";
const TRANSITION: &str = "SC002";

async fn rejects(pool: &PgPool, state: &str, sql: &str) {
    let result = sqlx::query(AssertSqlSafe(sql)).execute(pool).await;
    let error = result
        .as_ref()
        .err()
        .and_then(sqlx::Error::as_database_error);
    assert_eq!(
        error.and_then(|e| e.code()).as_deref(),
        Some(state),
        "{sql} returned {result:?}"
    );
    let constraint = match state {
        OUTPUT => "sched_output_run_running",
        TRANSITION => "sched_run_transition",
        _ => return,
    };
    assert_eq!(
        error.and_then(|e| e.constraint()),
        Some(constraint),
        "{sql}"
    );
}

async fn run(pool: &PgPool, simulation: bool, status: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO sched_run (id, simulation, status, engine_version, planning_timezone, capacity_mode,
                                direction, material_mode, priority_policy, snapshot_at, horizon_end_at)
         VALUES (uuidv7(), $1, $2, '1', 'UTC', 'finite', 'forward', 'off', 'due', now(), now() + interval '1 day')"
    ).bind(simulation).bind(status).execute(pool).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_documented_status_changes_are_allowed(pool: PgPool) -> Result<()> {
    let states = [
        "running",
        "failed",
        "completed",
        "published",
        "applied",
        "superseded",
        "stale",
    ];
    for (simulation, from, allowed) in [
        (false, "running", &["failed", "published"][..]),
        (true, "running", &["failed", "completed"]),
        (false, "published", &["applied", "superseded"]),
        (false, "applied", &["superseded"]),
        (false, "stale", &[]),
        (false, "superseded", &[]),
        (false, "failed", &[]),
        (true, "failed", &[]),
        (true, "completed", &[]),
    ] {
        for to in states {
            run(&pool, simulation, from).await?;
            let sql = format!("UPDATE sched_run SET status = '{to}'");
            if from == to || allowed.contains(&to) {
                let status: String =
                    sqlx::query_scalar(AssertSqlSafe(format!("{sql} RETURNING status")))
                        .fetch_one(&pool)
                        .await?;
                assert_eq!(status, to, "from {from}, simulation {simulation}");
            } else if from == "running" && matches!(to, "published" | "completed") {
                rejects(&pool, "23514", &sql).await;
            } else {
                rejects(&pool, TRANSITION, &sql).await;
            }
            sqlx::query("DELETE FROM sched_run").execute(&pool).await?;
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn completion_preserves_inputs_and_publication_freezes_metadata(pool: PgPool) -> Result<()> {
    for (simulation, outcome) in [
        (false, "published"),
        (true, "completed"),
        (false, "failed"),
        (true, "failed"),
    ] {
        run(&pool, simulation, "running").await?;
        sqlx::query("UPDATE sched_run SET planning_timezone = 'Europe/Paris'")
            .execute(&pool)
            .await?;
        rejects(
            &pool,
            TRANSITION,
            "UPDATE sched_run SET simulation = NOT simulation",
        )
        .await;
        for change in [
            "simulation = NOT simulation",
            "admission_seq = 1",
            "id = uuidv7()",
            "mrp_run_id = uuidv7()",
            "engine_version = '2'",
            "capacity_mode = 'infinite'",
            "direction = 'backward'",
            "material_mode = 'on'",
            "priority_policy = 'other'",
            "lookahead_s = 1",
            "respect_frozen_time_fence = false",
            "snapshot_at = snapshot_at - interval '1 hour'",
            "horizon_end_at = horizon_end_at + interval '1 hour'",
            "snapshot_uri = 'new'",
            "started_at = started_at - interval '1 hour'",
        ] {
            rejects(
                &pool,
                TRANSITION,
                &format!("UPDATE sched_run SET status = '{outcome}', {change}"),
            )
            .await;
        }
        sqlx::query("UPDATE sched_run SET status = $1, planning_timezone = 'UTC', completed_at = now(), error_message = 'done'")
            .bind(outcome).execute(&pool).await?;
        rejects(
            &pool,
            TRANSITION,
            "UPDATE sched_run SET error_message = NULL",
        )
        .await;
        sqlx::query("DELETE FROM sched_run").execute(&pool).await?;
    }
    for (from, to) in [
        ("published", "applied"),
        ("published", "superseded"),
        ("applied", "superseded"),
    ] {
        run(&pool, false, from).await?;
        for change in [
            "planning_timezone = 'EST'",
            "completed_at = now()",
            "error_message = 'new'",
            "admission_seq = 1",
        ] {
            rejects(
                &pool,
                TRANSITION,
                &format!("UPDATE sched_run SET status = '{to}', {change}"),
            )
            .await;
        }
        sqlx::query("DELETE FROM sched_run").execute(&pool).await?;
    }
    Ok(())
}

// Parents come before children. A second order and capability keep repeat inserts distinct.
const OUTPUTS: [(&str, &str, &str); 6] = [
    ("sched_order", "sched_run_id",
     "INSERT INTO sched_order
        (id, sched_run_id, work_order_id, durable_key, item_id, site_location_id, qty, priority,
         due_at, captured_status_id, captured_quantity, captured_built_quantity, captured_ops_hash, captured_exec_count)
      SELECT uuidv7(), r.id, w.id, w.number, w.item_id, w.site_location_id, w.quantity, 0,
             r.horizon_end_at, w.status_id, w.quantity, w.built_quantity, 'hash', 0
      FROM sched_run r CROSS JOIN work_order w WHERE w.number = 'test-A'"),
    ("sched_operation_schedule", "sched_run_id",
     "INSERT INTO sched_operation_schedule (id, sched_run_id, sched_order_id, line_number, work_order_operation_id, status)
      SELECT uuidv7(), r.id, s.id, o.line_number + (SELECT count(*) FROM sched_operation_schedule), o.id, 'scheduled'
      FROM sched_run r CROSS JOIN sched_order s JOIN work_order_operation o USING (work_order_id)"),
    ("sched_resource_booking", "sched_run_id",
     "INSERT INTO sched_resource_booking (id, sched_run_id, operation_schedule_id, req_line_number, group_id,
                                           phase, segment_start_at, segment_end_at)
      SELECT uuidv7(), r.id, o.id, 1, g.id, 'setup', r.snapshot_at, r.horizon_end_at
      FROM sched_run r CROSS JOIN sched_operation_schedule o CROSS JOIN sched_resource_group g"),
    ("sched_capacity_load", "sched_run_id",
     "INSERT INTO sched_capacity_load (id, sched_run_id, group_id, bucket_start_at, bucket_end_at, capacity_s, load_s)
      SELECT uuidv7(), r.id, g.id, r.snapshot_at, r.horizon_end_at, 0, 0 FROM sched_run r CROSS JOIN sched_resource_group g"),
    ("sched_capacity_load_capability", "capacity_load_id",
     "INSERT INTO sched_capacity_load_capability (capacity_load_id, capability_id)
      SELECT r.id, c.id FROM sched_capacity_load r CROSS JOIN sched_capability c
      WHERE c.code = 'test-A'"),
    ("sched_exception_message", "sched_run_id",
     "INSERT INTO sched_exception_message (id, sched_run_id, exception_type, reason)
      SELECT uuidv7(), r.id, 'late_finish', 'Late' FROM sched_run r"),
];

async fn running_outputs(pool: &PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    for number in ["A", "B"] {
        f.work_order(number, item, 1, 0, 0, 1).await?;
    }
    sqlx::raw_sql(
        "INSERT INTO sched_capability VALUES (uuidv7(), 'test-A', 'Cut'), (uuidv7(), 'test-B', 'Fold');
         INSERT INTO sched_resource_group (id, site_location_id, code, name)
         SELECT uuidv7(), id, 'G', 'Benches' FROM location WHERE site;"
    ).execute(pool).await?;
    run(pool, false, "running").await?;
    for (table, _, insert) in OUTPUTS {
        let result = sqlx::query(insert).execute(pool).await?;
        assert_eq!(result.rows_affected(), 1, "{table}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn running_outputs_are_editable_and_inserts_hold_the_run(pool: PgPool) -> Result<()> {
    running_outputs(&pool).await?;
    rejects(&pool, "23505", OUTPUTS[0].2).await;
    for (table, key, _) in OUTPUTS.into_iter().rev() {
        for sql in [
            format!("UPDATE {table} SET {key} = {key}"),
            format!("DELETE FROM {table}"),
        ] {
            let result = sqlx::query(AssertSqlSafe(sql.as_str()))
                .execute(&pool)
                .await?;
            assert_eq!(result.rows_affected(), 1, "{sql}");
        }
    }
    for (_, key, insert) in OUTPUTS {
        let mut tx = pool.begin().await?;
        sqlx::query(insert).execute(&mut *tx).await?;
        // A foreign key alone would allow this publication lock.
        rejects(
            &pool,
            "55P03",
            "SELECT id FROM sched_run FOR NO KEY UPDATE NOWAIT",
        )
        .await;
        if key == "capacity_load_id" {
            // Moving the load must wait for the capability write.
            rejects(
                &pool,
                "55P03",
                "SELECT id FROM sched_capacity_load FOR NO KEY UPDATE NOWAIT",
            )
            .await;
        }
        tx.commit().await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn finished_outputs_are_write_once(pool: PgPool) -> Result<()> {
    running_outputs(&pool).await?;
    sqlx::query("UPDATE sched_run SET status = 'published'")
        .execute(&pool)
        .await?;
    for (table, key, insert) in OUTPUTS {
        rejects(&pool, OUTPUT, &insert.replace("test-A", "test-B")).await;
        rejects(&pool, OUTPUT, &format!("UPDATE {table} SET {key} = {key}")).await;
        rejects(&pool, OUTPUT, &format!("DELETE FROM {table}")).await;
    }
    run(&pool, true, "running").await?;
    for (table, key, _) in OUTPUTS {
        if key == "capacity_load_id" {
            continue; // The move test covers both loads.
        }
        rejects(
            &pool,
            OUTPUT,
            &format!(
                "UPDATE {table} SET sched_run_id = (SELECT id FROM sched_run WHERE simulation)"
            ),
        )
        .await;
    }
    // A mixed insert must roll back the running run's row too.
    rejects(&pool, OUTPUT, &format!("{} ORDER BY r.id", OUTPUTS[5].2)).await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM sched_exception_message")
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_runs_fail_immediately_on_all_writes(pool: PgPool) -> Result<()> {
    running_outputs(&pool).await?;
    for (table, key, insert) in OUTPUTS {
        // Immediate foreign keys fire before AFTER STATEMENT, as in MRP migration 0002.
        rejects(
            &pool,
            "23503",
            &insert
                .replace("r.id", "uuidv7()")
                .replace("test-A", "test-B"),
        )
        .await;
        rejects(
            &pool,
            OUTPUT,
            &format!("UPDATE {table} SET {key} = uuidv7()"),
        )
        .await;
        // A CTE can remove the original run before the row guard fires.
        for change in [
            format!("DELETE FROM {table} USING removed"),
            format!("UPDATE {table} SET {key} = {key} FROM removed"),
        ] {
            rejects(&pool, OUTPUT, &format!(
                "WITH removed AS (DELETE FROM sched_run RETURNING id) {change} WHERE removed.id IS NOT NULL"
            )).await;
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn result_references_are_immediate_and_restrict_parent_changes(pool: PgPool) -> Result<()> {
    let violations: Vec<String> = sqlx::query_scalar(
        "SELECT conname::text FROM pg_constraint
         WHERE contype = 'f' AND conrelid IN (
             'sched_order'::regclass, 'sched_operation_schedule'::regclass,
             'sched_resource_booking'::regclass, 'sched_capacity_load'::regclass,
             'sched_capacity_load_capability'::regclass, 'sched_exception_message'::regclass, 'sched_assignment_record'::regclass)
         AND (condeferrable OR (confrelid IN ('sched_run'::regclass, 'sched_order'::regclass, 'sched_operation_schedule'::regclass,
                                               'sched_capacity_load'::regclass, 'mrp_planned_order'::regclass,
                                               'mrp_firm_planned_order'::regclass)
                                AND (confdeltype <> 'r' OR confupdtype <> 'r')))
         ORDER BY conname"
    ).fetch_all(&pool).await?;
    assert_eq!(violations, Vec::<String>::new());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn assignment_can_record_an_applied_operation_once(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    f.work_order("WO", f.item("part").await?, 1, 0, 0, 1)
        .await?;
    run(&pool, false, "applied").await?;
    sqlx::raw_sql(
        "INSERT INTO production_assignment (number, site_location_id) SELECT 'A', id FROM location WHERE site;
         INSERT INTO production_assignment_operation
             (production_assignment_id, line_number, number, work_order_operation_id, quantity, uom_id)
         SELECT a.id, 1, 'A-1', o.id, 1, o.uom_id FROM production_assignment a CROSS JOIN work_order_operation o;"
    ).execute(&pool).await?;
    let insert = "INSERT INTO sched_assignment_record
                  SELECT r.id, a.work_order_operation_id, a.production_assignment_id, a.id
                  FROM sched_run r CROSS JOIN production_assignment_operation a";
    assert_eq!(sqlx::query(insert).execute(&pool).await?.rows_affected(), 1);
    rejects(&pool, "23505", insert).await;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn moving_a_capability_checks_both_load_runs(pool: PgPool) -> Result<()> {
    running_outputs(&pool).await?;
    run(&pool, true, "running").await?;
    sqlx::query(
        "INSERT INTO sched_capacity_load (id, sched_run_id, group_id, bucket_start_at, bucket_end_at, capacity_s, load_s)
         SELECT uuidv7(), r.id, g.id, r.snapshot_at, r.horizon_end_at, 0, 0
         FROM sched_run r CROSS JOIN sched_resource_group g WHERE r.simulation"
    ).execute(&pool).await?;
    let move_to_simulation =
        "UPDATE sched_capacity_load_capability SET capacity_load_id =
             (SELECT l.id FROM sched_capacity_load l JOIN sched_run r ON l.sched_run_id = r.id WHERE r.simulation)";
    assert_eq!(
        sqlx::query(move_to_simulation)
            .execute(&pool)
            .await?
            .rows_affected(),
        1
    );
    sqlx::raw_sql(
        "INSERT INTO sched_capacity_load_capability (capacity_load_id, capability_id)
         SELECT l.id, c.id FROM sched_capacity_load l JOIN sched_run r ON l.sched_run_id = r.id
         CROSS JOIN sched_capability c WHERE NOT r.simulation AND c.code = 'test-B';
         UPDATE sched_run SET status = 'completed' WHERE simulation;",
    )
    .execute(&pool)
    .await?;
    for (source, target) in [("test-A", false), ("test-B", true)] {
        rejects(&pool, OUTPUT, &format!(
            "UPDATE sched_capacity_load_capability SET capacity_load_id =
                 (SELECT l.id FROM sched_capacity_load l JOIN sched_run r ON l.sched_run_id = r.id WHERE r.simulation = {target})
             WHERE capability_id = (SELECT id FROM sched_capability WHERE code = '{source}')"
        )).await;
    }
    // Each load lacks one capability. The completed run blocks the entire insert.
    rejects(
        &pool,
        OUTPUT,
        "INSERT INTO sched_capacity_load_capability (capacity_load_id, capability_id)
         SELECT l.id, c.id FROM sched_capacity_load l CROSS JOIN sched_capability c
         WHERE NOT EXISTS (SELECT 1 FROM sched_capacity_load_capability a
                           WHERE a.capacity_load_id = l.id AND a.capability_id = c.id)
         ORDER BY l.id, c.id",
    )
    .await;
    Ok(())
}
