mod common;

use anyhow::Result;
use chrono::{DateTime, Utc};
use common::at;
use sched_core::{CapacityMode, Direction, MaterialConstraintMode, PriorityPolicy};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{ExtractOptions, RunOptions, RunType};

async fn second_catalog(pool: &PgPool) -> Result<PgPool> {
    sqlx::query("CREATE SCHEMA replay").execute(pool).await?;
    let options = pool
        .connect_options()
        .as_ref()
        .clone()
        .options([("search_path", "replay")]);
    let replay = PgPool::connect_with(options).await?;
    wamn_mrp::migrate(&replay).await?;
    Ok(replay)
}

async fn seed(pool: &PgPool) -> Result<Uuid> {
    sqlx::raw_sql(
        "CREATE FUNCTION fixture_id(n integer) RETURNS uuid LANGUAGE sql STABLE AS $$
             SELECT lpad(to_hex(CASE WHEN current_schema = 'replay' THEN 1000 - n ELSE n END), 32, '0')::uuid
         $$;
         INSERT INTO subsidiary (id, number, name, status_id)
         VALUES (fixture_id(1), 'S', 'S', (SELECT id FROM subsidiary_status WHERE code = 'active'));
         INSERT INTO location (id, subsidiary_id, number, type_id, site, site_location_id, status_id)
         VALUES (fixture_id(2), fixture_id(1), 'PLANT', (SELECT id FROM location_type WHERE code = 'site'),
                 true, fixture_id(2), (SELECT id FROM location_status WHERE code = 'active'));
         INSERT INTO calendar (id, code, name) VALUES (fixture_id(3), 'week', 'Week');
         INSERT INTO location_calendar VALUES (fixture_id(2), fixture_id(3));
         INSERT INTO unit_of_measure_type VALUES (fixture_id(4), 'count', 'Count');
         INSERT INTO unit_of_measure (id, uom_type_id, code, name, base, conversion_rate)
         VALUES (fixture_id(5), fixture_id(4), 'ea', 'Each', true, 1);
         INSERT INTO work_center (id, site_location_id, number, name, type_id, status_id)
         SELECT fixture_id(n), fixture_id(2), code, code,
                (SELECT id FROM work_center_type WHERE code = 'standard'),
                (SELECT id FROM work_center_status WHERE code = 'active')
         FROM (VALUES (6, 'CUT'), (7, 'TURN')) c(n, code) ORDER BY 1;
         INSERT INTO shift_calendar (id, code, name)
         SELECT fixture_id(n), code, code FROM (VALUES (8, 'shift'), (26, 'closed')) c(n, code) ORDER BY 1;
         INSERT INTO shift_calendar_window (id, shift_calendar_id, weekday, start_time, duration_s)
         SELECT fixture_id(n), fixture_id(8), day_no, start_time, 3600
         FROM (VALUES (9, 6, time '23:00'), (10, 0, time '00:00'), (11, 1, time '00:00'))
              w(n, day_no, start_time) ORDER BY 1;
         INSERT INTO sched_resource
            (id, site_location_id, resource_type, work_center_id, code, name, shift_calendar_id)
         SELECT fixture_id(n), fixture_id(2), CASE WHEN n = 12 THEN 'work_center' ELSE 'other' END,
                CASE WHEN n = 12 THEN fixture_id(6) END, code, code,
                CASE WHEN code = 'B' THEN fixture_id(26) ELSE fixture_id(8) END
         FROM (VALUES (12, 'Saw'), (13, 'A'), (14, 'B'), (15, 'C')) r(n, code) ORDER BY 1;
         INSERT INTO sched_resource_group (id, site_location_id, work_center_id, code, name)
         VALUES (fixture_id(16), fixture_id(2), fixture_id(7), 'Lathes', 'Lathes');
         INSERT INTO sched_resource_group_member
         SELECT fixture_id(16), id FROM sched_resource WHERE resource_type = 'other' ORDER BY id;
         INSERT INTO sched_capability
         SELECT fixture_id(n), code, code FROM (VALUES (17, 'fine'), (18, 'rough')) c(n, code) ORDER BY 1;
         INSERT INTO sched_resource_capability (id, resource_id, capability_id)
         SELECT fixture_id(n), fixture_id(r), fixture_id(c)
         FROM (VALUES (19, 13, 17), (20, 14, 18), (21, 15, 17)) a(n, r, c) ORDER BY 1;
         INSERT INTO sched_setup_family
         SELECT fixture_id(n), code, code FROM (VALUES (22, 'dark'), (23, 'light')) f(n, code) ORDER BY 1;
         INSERT INTO sched_setup_matrix (id, group_id, from_type, to_setup_family_id, setup_s)
         SELECT fixture_id(n), fixture_id(16), 'any', fixture_id(f), seconds
         FROM (VALUES (24, 22, 30), (25, 23, 60)) m(n, f, seconds) ORDER BY 1;

         INSERT INTO item (id, number, name, uom_type_id, stock_uom_id, type_id, status_id)
         SELECT fixture_id(n), code, code, fixture_id(4), fixture_id(5),
                (SELECT id FROM item_type WHERE code = 'inventory'),
                (SELECT id FROM item_status WHERE code = 'active')
         FROM (VALUES (30, 'Kit'), (31, 'Part')) i(n, code) ORDER BY 1;
         INSERT INTO work_order (id, number, subsidiary_id, site_location_id, item_id, uom_id,
                                 quantity, required_completion_at, type_id, status_id)
         SELECT fixture_id(n), code, fixture_id(1), fixture_id(2), fixture_id(31), fixture_id(5),
                1, '2026-01-07 00:00Z', (SELECT id FROM work_order_type WHERE code = 'standard'),
                (SELECT id FROM work_order_status WHERE code = 'open')
         FROM (VALUES (32, 'WO-A'), (33, 'WO-B'), (55, 'WO-C'), (56, 'WO-D')) w(n, code) ORDER BY 1;
         INSERT INTO work_order_operation
            (id, work_order_id, line_number, number, work_center_id, run_rate, type_id, status_id)
         SELECT fixture_id(n), fixture_id(w), 10, code, fixture_id(wc), 1,
                (SELECT id FROM work_order_operation_type WHERE code = 'standard'),
                (SELECT id FROM work_order_operation_status WHERE code = 'open')
         FROM (VALUES (34, 32, 'WO-A-10', 6), (35, 33, 'WO-B-10', 6),
                      (57, 55, 'WO-C-10', 7), (58, 56, 'WO-D-10', 7)) o(n, w, code, wc) ORDER BY 1;
         INSERT INTO sched_work_order_operation_resource_req
            (id, work_order_operation_id, line_number, resource_id, is_primary)
         SELECT fixture_id(n), fixture_id(op), 1, fixture_id(12), true
         FROM (VALUES (36, 34), (37, 35)) r(n, op) ORDER BY 1;
         INSERT INTO production_execution (id, number, site_location_id, started_at)
         VALUES (fixture_id(38), 'EX', fixture_id(2), '2026-01-04 23:50Z');
         INSERT INTO production_execution_operation
            (id, production_execution_id, line_number, number, work_order_operation_id, work_center_id, started_at)
         VALUES (fixture_id(39), fixture_id(38), 10, 'EX-10', fixture_id(34), fixture_id(6), '2026-01-04 23:50Z');

         INSERT INTO mrp_run
            (id, admission_seq, base_firming_seq, status, engine_version,
             snapshot_at, calc_horizon_date)
         VALUES (fixture_id(40), 1, 0, 'running', 'test', '2026-01-05 00:00Z', '2026-01-07');
         INSERT INTO bom (id, number, type_id, status_id)
         SELECT fixture_id(n), code, (SELECT id FROM bom_type WHERE code = 'standard'),
                (SELECT id FROM bom_status WHERE code = 'active')
         FROM (VALUES (41, 'Kit'), (42, 'Part')) b(n, code) ORDER BY 1;
         INSERT INTO bom_item SELECT b.id, i.id FROM bom b JOIN item i USING (number) ORDER BY b.id;
         INSERT INTO bom_site (bom_id, site_location_id) SELECT id, fixture_id(2) FROM bom ORDER BY id;
         INSERT INTO bom_revision (id, bom_id, site_location_id, revision, number, status_id)
         SELECT fixture_id(n), fixture_id(b), fixture_id(2), 'A', code,
                (SELECT id FROM bom_revision_status WHERE code = 'active')
         FROM (VALUES (43, 41, 'Kit-A'), (44, 42, 'Part-A')) r(n, b, code) ORDER BY 1;
         INSERT INTO bom_operation
            (id, bom_revision_id, line_number, number, work_center_id, run_rate, type_id, status_id)
         SELECT fixture_id(n), fixture_id(rev), 10, code, fixture_id(wc), 1,
                (SELECT id FROM bom_operation_type WHERE code = 'standard'),
                (SELECT id FROM bom_operation_status WHERE code = 'active')
         FROM (VALUES (45, 43, 'Kit-A-10', 6), (46, 44, 'Part-A-10', 7)) o(n, rev, code, wc) ORDER BY 1;
         INSERT INTO sched_bom_operation_policy (bom_operation_id, setup_family_id)
         VALUES (fixture_id(46), fixture_id(22));
         INSERT INTO sched_bom_operation_resource_req (id, bom_operation_id, line_number, group_id, is_primary)
         VALUES (fixture_id(47), fixture_id(46), 1, fixture_id(16), true);
         INSERT INTO bom_operation_line
            (id, bom_operation_id, line_number, number, item_id, quantity_per_unit, uom_id,
             type_id, status_id, requirement_id)
         VALUES (fixture_id(48), fixture_id(45), 1, 'Kit-A-10-1', fixture_id(31), 1, fixture_id(5),
                 (SELECT id FROM bom_operation_line_type WHERE code = 'input'),
                 (SELECT id FROM bom_operation_line_status WHERE code = 'active'),
                 (SELECT id FROM operation_requirement WHERE code = 'material'));
         INSERT INTO item_source (id, item_id, site_location_id, source_type, bom_id, bom_revision_id)
         SELECT fixture_id(n), fixture_id(i), fixture_id(2), 'make', fixture_id(b), fixture_id(rev)
         FROM (VALUES (49, 30, 41, 43), (50, 31, 42, 44)) s(n, i, b, rev) ORDER BY 1;
         INSERT INTO mrp_planned_order
            (id, mrp_run_id, item_id, site_location_id, demand_pool_id, item_source_id,
             order_type, bom_id, bom_revision_id, quantity, required_release_date,
             release_date, receipt_date, available_date, trigger_type)
         SELECT fixture_id(n), fixture_id(40), s.item_id, s.site_location_id, default_demand_pool_id(),
                s.id, 'work', s.bom_id, s.bom_revision_id, 1, '2026-01-05', '2026-01-05',
                '2026-01-07', '2026-01-07', 'mrp_shortage'
         FROM (VALUES (51, 49), (52, 50)) p(n, source) JOIN item_source s ON s.id = fixture_id(source)
         ORDER BY 1;
         INSERT INTO mrp_supply (id, mrp_run_id, supply_type, planned_order_id)
         VALUES (fixture_id(55), fixture_id(40), 'planned_order', fixture_id(51)),
                (fixture_id(56), fixture_id(40), 'planned_order', fixture_id(52));
         INSERT INTO mrp_requirement
            (id, mrp_run_id, item_id, site_location_id, demand_pool_id, demand_planned_order_id,
             bom_operation_line_id, enables_supply_id, need_date,
             required_qty, covered_late_qty, projected_coverage_date)
         VALUES (fixture_id(53), fixture_id(40), fixture_id(31), fixture_id(2), default_demand_pool_id(),
                 fixture_id(51), fixture_id(48), fixture_id(55),
                 '2026-01-05', 1, 1, '2026-01-07');
         INSERT INTO mrp_pegging
            (id, mrp_run_id, requirement_id, pegging_type, supply_id,
             effective_avail_date, pegged_qty, late)
         VALUES (fixture_id(54), fixture_id(40), fixture_id(53), 'soft', fixture_id(56), '2026-01-07', 1, true);",
    )
    .execute(pool)
    .await?;
    Ok(
        sqlx::query_scalar("UPDATE mrp_run SET status = 'published' RETURNING id")
            .fetch_one(pool)
            .await?,
    )
}

async fn business_view(
    pool: &PgPool,
    mrp_run_id: Uuid,
    capacity_mode: CapacityMode,
) -> Result<Vec<String>> {
    let options = RunOptions {
        run_type: RunType::Simulation,
        extract: ExtractOptions {
            snapshot_at: at(0),
            horizon_end_at: at(2),
            capacity_mode,
            direction: Direction::Forward,
            material_mode: MaterialConstraintMode::On,
            priority_policy: PriorityPolicy::DueDate,
            fail_fast: false,
            respect_frozen_time_fence: true,
            mrp_run_id: Some(mrp_run_id),
        },
    };
    let result = wamn_sched::run(pool, &options).await?;
    assert_eq!(result.counts.orders, 6);
    let captured: i64 =
        sqlx::query_scalar("SELECT count(work_order_id) FROM sched_order WHERE sched_run_id = $1")
            .bind(result.run_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(captured, 4);
    assert_eq!(result.counts.operations, 6);
    if capacity_mode == CapacityMode::Finite {
        assert_eq!(result.counts.bookings, 5);
        let bookings: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT coalesce(w.number, i.number), r.code, b.segment_start_at
             FROM sched_resource_booking b
             JOIN sched_operation_schedule o ON o.id = b.operation_schedule_id
             JOIN sched_resource r ON r.id = b.resource_id
             JOIN sched_resource_group_member m ON m.resource_id = r.id
             JOIN sched_order s ON s.id = o.sched_order_id
             LEFT JOIN work_order w ON w.id = s.work_order_id
             LEFT JOIN mrp_planned_order p ON p.id = s.planned_order_id
             LEFT JOIN item i ON i.id = p.item_id
             WHERE b.sched_run_id = $1 ORDER BY b.segment_start_at, r.code",
        )
        .bind(result.run_id)
        .fetch_all(pool)
        .await?;
        assert_eq!(
            bookings,
            [
                ("Part".into(), "A".into(), at(0)),
                ("WO-C".into(), "C".into(), at(0)),
                ("WO-D".into(), "A".into(), at(1)),
            ]
        );
    } else {
        assert_eq!(result.counts.bookings, 6);
    }
    if let Some(reason) = sqlx::query_scalar::<_, String>(
        "SELECT reason FROM sched_exception_message WHERE sched_run_id = $1
         AND reason ~* '[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}'",
    )
    .bind(result.run_id)
    .fetch_optional(pool)
    .await?
    {
        anyhow::bail!("UUID in stored reason: {reason}");
    }
    let keys: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, number FROM work_order
         UNION ALL SELECT id, number FROM item
         UNION ALL SELECT id, number FROM location
         UNION ALL SELECT id, number FROM work_order_operation
         UNION ALL SELECT id, number FROM bom_operation
         UNION ALL SELECT id, code FROM sched_resource
         UNION ALL SELECT id, code FROM sched_resource_group
         UNION ALL SELECT id, code FROM sched_capability
         UNION ALL SELECT p.id, 'planned/' || i.number
             FROM mrp_planned_order p JOIN item i ON i.id = p.item_id
         ORDER BY 1",
    )
    .fetch_all(pool)
    .await?;
    let mut rows: Vec<String> = sqlx::query_scalar(
        "WITH operations AS (
             SELECT o.*, jsonb_build_object('order', s.durable_key, 'line', o.line_number) AS op_key
             FROM sched_operation_schedule o JOIN sched_order s ON s.id = o.sched_order_id
             WHERE o.sched_run_id = $1
         ), outputs(sequence_id, data) AS (
         SELECT o.id, 'operation ' || (to_jsonb(o) - 'id' - 'sched_run_id' - 'sched_order_id')::text
         FROM operations o
         UNION ALL
         SELECT b.id, 'booking ' || (to_jsonb(b) - 'id' - 'sched_run_id' - 'operation_schedule_id'
             || o.op_key)::text
         FROM sched_resource_booking b JOIN operations o ON o.id = b.operation_schedule_id
         WHERE b.sched_run_id = $1
         UNION ALL
         SELECT l.id, 'load ' || (to_jsonb(l) - 'id' - 'sched_run_id' || jsonb_build_object('capabilities',
             ARRAY(SELECT c.code FROM sched_capacity_load_capability lc
                   JOIN sched_capability c ON c.id = lc.capability_id
                   WHERE lc.capacity_load_id = l.id ORDER BY c.code)))::text
         FROM sched_capacity_load l WHERE l.sched_run_id = $1
         UNION ALL
         SELECT e.id, 'exception ' || (to_jsonb(e) - 'id' - 'sched_run_id' - 'operation_schedule_id'
             || jsonb_build_object('op_key', o.op_key))::text
         FROM sched_exception_message e LEFT JOIN operations o ON o.id = e.operation_schedule_id
         WHERE e.sched_run_id = $1
         UNION ALL
         SELECT NULL, 'order ' || i.durable_key || (to_jsonb(i) - 'id' - 'sched_run_id' - 'captured_ops_hash')::text
         FROM sched_order i
         WHERE i.sched_run_id = $1
         ) SELECT data FROM outputs ORDER BY sequence_id, data",
    )
    .bind(result.run_id)
    .fetch_all(pool)
    .await?;
    for (id, code) in keys {
        let id = id.to_string();
        for row in &mut rows {
            *row = row.replace(&id, &code);
        }
    }
    Ok(rows)
}

#[sqlx::test(migrations = "../../migrations")]
async fn reversed_uuids_and_insert_order_preserve_stored_schedules(pool: PgPool) -> Result<()> {
    let replay = second_catalog(&pool).await?;
    let original = seed(&pool).await?;
    let reversed = seed(&replay).await?;
    for mode in [CapacityMode::Infinite, CapacityMode::Finite] {
        if mode == CapacityMode::Finite {
            for db in [&pool, &replay] {
                sqlx::query("DELETE FROM sched_setup_matrix")
                    .execute(db)
                    .await?;
            }
        }
        let original_rows = business_view(&pool, original, mode).await?;
        let replayed_rows = business_view(&replay, reversed, mode).await?;
        assert_eq!(original_rows, replayed_rows, "{mode:?}");
    }
    Ok(())
}
