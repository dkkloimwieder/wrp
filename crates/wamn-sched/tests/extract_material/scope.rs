use super::{Job, SchedFixture, TestResult, WorkOrder, at, check_lot, kit_schedule};
use chrono::{DateTime, Duration, Utc};
use sched_core::{
    EdgeLag, ExtKey, MaterialStatus, OpKey, OrderRef, PrecedenceEdge, SchedTime, schedule,
};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::{convert_firm_planned_order, firm_planned_order};
use wamn_sched::{
    ExtractOptions,
    MaterialScope::{self, Operation, Order},
    RunOptions, RunType, extract, run,
};

async fn work_step(job: &Job, line: i32) -> sqlx::Result<Uuid> {
    sqlx::query_scalar(
        "INSERT INTO work_order_operation (work_order_id, line_number, number, work_center_id,
             run_rate, type_id, status_id)
         SELECT work_order_id, $2, 'prep-' || $2::int, work_center_id, 1, type_id, status_id
         FROM work_order_operation WHERE id = $1 RETURNING id",
    )
    .bind(job.op)
    .bind(line)
    .fetch_one(&job.f.pool)
    .await
}

async fn two_steps(pool: &PgPool) -> TestResult<(Job, Uuid, Uuid)> {
    let mut job = Job::new(pool).await?;
    let finish = job.requirement(0).await?;
    let prep = work_step(&job, 5).await?;
    let stock = job.f.item("stock").await?;
    job.input = job
        .f
        .work_order_input(
            WorkOrder {
                id: job.work,
                operation: prep,
            },
            1,
            stock,
            2,
            0,
            100,
        )
        .await?;
    let first = job.requirement(0).await?;
    Ok((job, first, finish))
}

#[sqlx::test(migrations = "../../migrations")]
async fn operation_preserves_the_snapshot_for_random_receipts_and_suppliers(
    pool: PgPool,
) -> TestResult {
    let (job, first, finish) = two_steps(&pool).await?;
    let supply = job.f.work_order("supply", job.part, 1, 0, 0, 1).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    let options = ExtractOptions {
        material_scope: Operation,
        ..job.options()
    };
    // Start with the same work orders without MRP. Each draw specifies the
    // expected constraint on just one operation, then creates its source rows.
    let base = extract(
        &pool,
        &ExtractOptions {
            mrp_run_id: None,
            ..options.clone()
        },
    )
    .await?
    .snapshot;
    let mut seed = 0x92c2353_u32;
    let purchase = job.purchase_line().await?;
    for case in 0..48 {
        sqlx::raw_sql(
            "DELETE FROM mrp_pegging; DELETE FROM mrp_supply WHERE supply_type = 'inventory'",
        )
        .execute(&pool)
        .await?;
        let mut expected = base.clone();
        let assembly = expected
            .orders
            .iter_mut()
            .find(|o| o.durable_key == "work:test-assembly")
            .ok_or("no assembly")?;
        for (op, need) in assembly.operations.iter_mut().zip([first, finish]) {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let day = i32::try_from((seed >> 8) % 4)?;
            let (source, id, date) = match seed >> 30 {
                0 => ("inventory", None, None),
                1 => {
                    op.material_status = MaterialStatus::ReadyAt(SchedTime(i64::from(day) * 86400));
                    ("purchase_order_line", Some(purchase), Some(day))
                }
                2 => {
                    op.material_status = MaterialStatus::UnknownBlocked;
                    ("purchase_order_line", Some(purchase), None)
                }
                _ => {
                    expected.precedence_edges.push(PrecedenceEdge {
                        predecessor: OpKey {
                            order_ref: OrderRef::WorkOrder(ExtKey(supply.id.to_string())),
                            op_id: ExtKey(supply.operation.to_string()),
                        }
                        .into(),
                        successor: OpKey {
                            order_ref: assembly.order_ref.clone(),
                            op_id: op.op_id.clone(),
                        }
                        .into(),
                        lag: EdgeLag::WorkingDays {
                            site_day_table_id: ExtKey(job.f.site.id.to_string()),
                            days: 0,
                        },
                    });
                    ("work_order", Some(supply.id), Some(day))
                }
            };
            job.peg(need, source, id, date, false).await?;
        }
        sqlx::query("UPDATE mrp_pegging SET pegged_qty = 2")
            .execute(&pool)
            .await?;
        expected
            .precedence_edges
            .sort_by(|a, b| a.successor.cmp(&b.successor));
        let actual = extract(&pool, &options).await?.snapshot;
        assert_eq!(actual, expected, "case {case}");
    }
    Ok(())
}

async fn planned(pool: &PgPool) -> TestResult<(Job, Uuid, Uuid)> {
    let job = Job::new(pool).await?;
    let planned = job.planned_order().await?;
    sqlx::raw_sql(
        "UPDATE work_order SET status_id = (SELECT id FROM work_order_status WHERE code = 'closed');
         UPDATE shift_calendar_exception SET end_at = '2026-01-13';
         UPDATE mrp_planned_order SET release_date = '2026-01-08';
         INSERT INTO bom_operation (bom_revision_id, line_number, number, work_center_id, run_rate, type_id, status_id)
         SELECT bom_revision_id, 20, 'finish', work_center_id, 2, type_id, status_id FROM bom_operation;"
    ).execute(pool).await?;
    let stock = job.f.item("stock").await?;
    let raw = job.f.item("raw").await?;
    let first = job.planned_input(planned, stock).await?;
    let second = job.planned_input(planned, raw).await?;
    for (line, item, need) in [(10, stock, first), (20, raw, second)] {
        sqlx::query(
            "WITH component AS (
                INSERT INTO bom_operation_line (bom_operation_id, line_number, number, item_id,
                    quantity_per_unit, uom_id, type_id, status_id)
                SELECT id, 1, number || '-1', $2, 1, $3,
                       (SELECT id FROM bom_operation_line_type WHERE code = 'input'),
                       (SELECT id FROM bom_operation_line_status WHERE code = 'active')
                FROM bom_operation WHERE line_number = $1 RETURNING id
             )
             UPDATE mrp_requirement SET bom_operation_line_id = component.id FROM component WHERE mrp_requirement.id = $4"
        ).bind(line).bind(item).bind(job.f.uom).bind(need).execute(pool).await?;
    }
    job.peg(first, "inventory", None, None, false).await?;
    Ok((Job { part: raw, ..job }, planned, second))
}

fn options(job: &Job, scope: MaterialScope, days: i32) -> RunOptions {
    RunOptions {
        run_type: RunType::Simulation,
        extract: ExtractOptions {
            horizon_end_at: at(8),
            max_days_early: days,
            material_scope: scope,
            ..job.options()
        },
    }
}

async fn dates(pool: &PgPool, arrival: i32, days: i32, release: i32) -> TestResult {
    let (job, id, need) = planned(pool).await?;
    job.peg(
        need,
        "purchase_order_line",
        Some(job.purchase_line().await?),
        Some(arrival),
        false,
    )
    .await?;
    job.publish_mrp().await?;
    let check = async |stage: &str, earliest| -> TestResult {
        for scope in [Operation, Order] {
            let outcome = run(pool, &options(&job, scope, days)).await?;
            assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
            let starts: Vec<DateTime<Utc>> = sqlx::query_scalar(
                "SELECT scheduled_start_at FROM sched_operation_schedule
                 WHERE sched_run_id = $1 ORDER BY line_number",
            )
            .bind(outcome.run_id)
            .fetch_all(pool)
            .await?;
            let first = match scope {
                Order => at(arrival),
                Operation => at(earliest),
            };
            assert_eq!(
                starts,
                [first, at(arrival).max(first + Duration::hours(1))],
                "{stage}, {scope:?}"
            );
        }
        Ok(())
    };
    check("planned", release).await?;
    let firm = firm_planned_order(pool, id).await?;
    check("firm", release).await?;
    convert_firm_planned_order(pool, firm.id).await?;
    // Work orders have no release limit.
    check("converted", 0).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn before_release_the_first_step_can_wait_for_the_second_receipt(pool: PgPool) -> TestResult {
    dates(&pool, 2, -1, 0).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn after_release_the_first_step_can_wait_for_the_second_receipt(pool: PgPool) -> TestResult {
    dates(&pool, 5, 0, 3).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn all_parts_in_stock_give_the_same_schedule(pool: PgPool) -> TestResult {
    let (job, _, need) = planned(&pool).await?;
    job.peg(need, "inventory", None, None, false).await?;
    let a = extract(&pool, &options(&job, Operation, -1).extract).await?;
    let b = extract(&pool, &options(&job, Order, -1).extract).await?;
    assert_eq!(a, b);
    assert_eq!(
        schedule(&a.snapshot)?.operations[0].scheduled_start_at,
        Some(SchedTime(0))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn both_steps_wait_for_production_even_with_spare_capacity(pool: PgPool) -> TestResult {
    let (job, _, need) = planned(&pool).await?;
    let supplier = job.f.work_order("supply", job.part, 34, 0, 0, 2).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate=1 WHERE id=$1")
        .bind(supplier.operation)
        .execute(&pool)
        .await?;
    job.peg(need, "work_order", Some(supplier.id), Some(5), false)
        .await?;
    let mut opts = options(&job, Order, -1).extract;
    opts.capacity_mode = sched_core::CapacityMode::Infinite;
    let data = extract(&pool, &opts).await?;
    assert_eq!(data.snapshot.precedence_edges.len(), 2);
    let result = schedule(&data.snapshot)?;
    let mut starts: Vec<_> = result
        .operations
        .iter()
        .filter(|o| matches!(o.op_key.order_ref, OrderRef::PlannedOrder(_)))
        .map(|o| o.scheduled_start_at)
        .collect();
    starts.sort();
    assert_eq!(
        starts,
        [Some(SchedTime(34 * 3600)), Some(SchedTime(35 * 3600))]
    );
    Ok(())
}

async fn blocked(job: &Job, name: Option<&str>) -> TestResult {
    let pool = &job.f.pool;
    for scope in [Operation, Order] {
        let id = run(pool, &options(job, scope, -1)).await?.run_id;
        let rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT s.status_reason, m.reason FROM sched_operation_schedule s
             JOIN sched_order o ON (o.sched_run_id, o.id) = (s.sched_run_id, s.sched_order_id)
             LEFT JOIN sched_exception_message m
               ON (m.sched_run_id, m.sched_order_id, m.operation_schedule_id, m.exception_type)
                = (s.sched_run_id, s.sched_order_id, s.id, s.status_reason)
             WHERE s.sched_run_id = $1 AND o.planned_order_id IS NOT NULL ORDER BY s.line_number",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        assert_eq!(rows.len(), 2);
        let reason = if name.is_some() {
            "material_unavailable"
        } else {
            "predecessor_unscheduled"
        };
        let waiting = if scope == Order {
            assert_eq!(rows[1].0.as_deref(), Some("predecessor_unscheduled"));
            &rows[0]
        } else {
            assert_eq!(rows[0].0, None);
            &rows[1]
        };
        assert_eq!(waiting.0.as_deref(), Some(reason));
        let message = waiting
            .1
            .as_deref()
            .ok_or("no message on the waiting step")?;
        if scope == Order
            && let Some(name) = name
        {
            assert_eq!(message.matches(name).count(), 1, "{message}");
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ejected_or_unscheduled_supplier_blocks_the_job(pool: PgPool) -> TestResult {
    let (job, _, need) = planned(&pool).await?;
    let supply = job.f.work_order("supply", job.part, 500, 0, 0, 1).await?;
    sqlx::query(
        "UPDATE mrp_requirement SET required_qty = 2, covered_on_time_qty = 2 WHERE id = $1",
    )
    .bind(need)
    .execute(&pool)
    .await?;
    for _ in 0..2 {
        job.peg(need, "work_order", Some(supply.id), None, true)
            .await?;
    }
    job.publish_mrp().await?;
    blocked(&job, Some("work:test-supply")).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate=1 WHERE id=$1")
        .bind(supply.operation)
        .execute(&pool)
        .await?;
    blocked(&job, None).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn undated_receipt_names_the_later_part_on_the_first_step(pool: PgPool) -> TestResult {
    let (job, _, need) = planned(&pool).await?;
    job.peg(
        need,
        "purchase_order_line",
        Some(job.purchase_line().await?),
        None,
        false,
    )
    .await?;
    job.publish_mrp().await?;
    blocked(&job, Some("test-raw")).await
}

async fn work_with_later_receipt(pool: &PgPool) -> TestResult<Job> {
    let (job, first, finish) = two_steps(pool).await?;
    job.peg(first, "inventory", None, None, false).await?;
    job.peg(
        finish,
        "purchase_order_line",
        Some(job.purchase_line().await?),
        Some(2),
        false,
    )
    .await?;
    sqlx::query("UPDATE mrp_pegging SET pegged_qty = 2")
        .execute(pool)
        .await?;
    Ok(job)
}

async fn first_start(job: &Job) -> TestResult<Option<SchedTime>> {
    let data = extract(&job.f.pool, &options(job, Order, -1).extract).await?;
    let result = schedule(&data.snapshot)?;
    assert_eq!(result.operations.len(), 2);
    Ok(result.operations[0].scheduled_start_at)
}

#[sqlx::test(migrations = "../../migrations")]
async fn consumed_input_on_a_skipped_step_preserves_operation_scope(pool: PgPool) -> TestResult {
    let job = work_with_later_receipt(&pool).await?;
    let earlier = work_step(&job, 1).await?;
    sqlx::query(
        "UPDATE work_order_operation SET status_id =
             (SELECT id FROM work_order_operation_status WHERE code = 'bypassed')
         WHERE id = $1",
    )
    .bind(earlier)
    .execute(&pool)
    .await?;
    let input = job
        .f
        .work_order_input(
            WorkOrder {
                id: job.work,
                operation: earlier,
            },
            1,
            job.part,
            1,
            0,
            100,
        )
        .await?;
    assert_eq!(first_start(&job).await?, Some(SchedTime(172_800)));
    sqlx::query("UPDATE work_order_operation_line SET consumed_quantity = 1 WHERE id = $1")
        .bind(input)
        .execute(&pool)
        .await?;
    assert_eq!(first_start(&job).await?, Some(SchedTime(0)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn operation_status_can_show_progress_without_an_execution(pool: PgPool) -> TestResult {
    let job = work_with_later_receipt(&pool).await?;
    for (code, start) in [("ready", 172_800), ("started", 0), ("in_progress", 0)] {
        sqlx::query(
            "WITH status AS (
                INSERT INTO work_order_operation_status (code, name, open)
                VALUES ($1, $1, true) RETURNING id
             )
             UPDATE work_order_operation SET status_id = status.id FROM status
             WHERE work_order_id = $2 AND line_number = 5",
        )
        .bind(code)
        .bind(job.work)
        .execute(&pool)
        .await?;
        assert_eq!(first_start(&job).await?, Some(SchedTime(start)), "{code}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_loss_shows_progress_without_an_execution(pool: PgPool) -> TestResult {
    let job = work_with_later_receipt(&pool).await?;
    assert_eq!(first_start(&job).await?, Some(SchedTime(172_800)));
    sqlx::raw_sql(
        "UPDATE work_order SET start_qty = 2, scrapped_quantity = 1;
         UPDATE work_order_operation SET quantity = 2;
         UPDATE work_order_operation SET scrapped_quantity = 1 WHERE line_number = 5",
    )
    .execute(&pool)
    .await?;
    assert_eq!(first_start(&job).await?, Some(SchedTime(0)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_in_progress_keeps_the_remaining_steps_independent(pool: PgPool) -> TestResult {
    let job = work_with_later_receipt(&pool).await?;
    let earlier = work_step(&job, 1).await?;
    let per_step = options(&job, Operation, -1).extract;
    let upfront = options(&job, Order, -1).extract;
    let unchanged = async || -> TestResult {
        let old = extract(&pool, &per_step).await?;
        let new = extract(&pool, &upfront).await?;
        assert_eq!(old, new);
        assert_eq!(
            old.snapshot.orders[0].operations[0].material_status,
            MaterialStatus::NotRequired
        );
        Ok(())
    };
    for status in ["closed", "bypassed", "open"] {
        sqlx::query(
            "UPDATE work_order_operation
             SET status_id = (SELECT id FROM work_order_operation_status WHERE code = $1)
             WHERE id = $2",
        )
        .bind(status)
        .bind(earlier)
        .execute(&pool)
        .await?;
        if status == "closed" {
            unchanged().await?;
        } else if status == "bypassed" {
            assert_eq!(
                extract(&pool, &upfront).await?.snapshot.orders[0].operations[0].material_status,
                MaterialStatus::ReadyAt(SchedTime(172800))
            );
        }
    }
    SchedFixture { base: &job.f }
        .execution(earlier, "started", at(1))
        .await?;
    assert_eq!(
        extract(&pool, &upfront).await?.snapshot.orders[0].operations[0].material_status,
        MaterialStatus::ReadyAt(SchedTime(172800))
    );
    sqlx::query("UPDATE production_execution_operation SET started_at=$1")
        .bind(at(-1))
        .execute(&pool)
        .await?;
    unchanged().await?;
    sqlx::query("UPDATE production_execution_operation SET ended_at=$1,completed_quantity=0.5")
        .bind(at(0))
        .execute(&pool)
        .await?;
    unchanged().await?;
    sqlx::query(
        "UPDATE production_execution_operation
         SET completed_quantity = 1, started_at = NULL, ended_at = NULL",
    )
    .execute(&pool)
    .await?;
    unchanged().await?;
    sqlx::raw_sql(
        "DELETE FROM production_execution_operation; UPDATE work_order SET built_quantity=0.5",
    )
    .execute(&pool)
    .await?;
    unchanged().await
}

#[sqlx::test(migrations = "../../migrations")]
async fn order_scope_checks_expiry_only_at_consumption(pool: PgPool) -> TestResult {
    let (mut opts, assembly) = kit_schedule(&pool, true).await?;
    opts.extract.material_scope = Order;
    sqlx::query("DELETE FROM shift_calendar_exception WHERE start_at=$1")
        .bind(at(5))
        .execute(&pool)
        .await?;
    let id = run(&pool, &opts).await?.run_id;
    check_lot(
        &pool,
        id,
        assembly,
        at(6) + Duration::hours(1),
        Some("test-bolt"),
    )
    .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_and_increased_inputs_warn_once_at_the_consumer(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    let opts = options(&job, Order, -1);
    let single = extract(&pool, &opts.extract).await?;
    assert_eq!(single.warnings.len(), 1);
    work_step(&job, 5).await?;
    for increased in [false, true] {
        if increased {
            let need = job.requirement(0).await?;
            for _ in 0..2 {
                job.peg(
                    need,
                    "purchase_order_line",
                    Some(job.purchase_line().await?),
                    Some(2),
                    false,
                )
                .await?;
            }
            sqlx::query("UPDATE work_order_operation_line SET expected_quantity=3")
                .execute(&pool)
                .await?;
        }
        let data = extract(&pool, &opts.extract).await?;
        assert_eq!(data.warnings.len(), 1);
        assert!(data.warnings[0].contains("test-assembly-10"));
        assert!(
            data.snapshot.orders[0]
                .operations
                .iter()
                .all(|o| o.material_status == MaterialStatus::UnknownBlocked)
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_20_the_first_slot_firms_work_with_an_undated_second_part(pool: PgPool) -> TestResult {
    let (job, planned_id, need) = planned(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO work_center_shift_calendar SELECT w.id,c.id FROM work_center w CROSS JOIN shift_calendar c;
         INSERT INTO shift_calendar_window SELECT uuidv7(),id,d,'08:00','16:00',NULL
         FROM shift_calendar CROSS JOIN generate_series(0,6) d;"
    ).execute(&pool).await?;
    let due = at(4).date_naive();
    sqlx::query("UPDATE mrp_planned_order SET mrp_due_date = $2 WHERE id = $1")
        .bind(planned_id)
        .bind(due)
        .execute(&pool)
        .await?;
    job.peg(
        need,
        "purchase_order_line",
        Some(job.purchase_line().await?),
        None,
        false,
    )
    .await?;
    job.publish_mrp().await?;
    let mut opts = options(&job, Operation, 0);
    opts.run_type = RunType::Authoritative;
    let result = run(&pool, &opts).await?;
    assert_eq!(result.firmed_orders, 1);
    let slots: Vec<(i32, bool, bool)> = sqlx::query_as(
        "SELECT line_number, scheduled_start_at IS NOT NULL, scheduled_end_at IS NOT NULL
         FROM sched_operation_schedule WHERE sched_run_id = $1 ORDER BY line_number",
    )
    .bind(result.run_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(slots, [(10, true, true), (20, false, false)]);
    let firm: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_firm_planned_order WHERE origin_planned_order_id = $1",
    )
    .bind(planned_id)
    .fetch_one(&pool)
    .await?;
    let input = wamn_mrp::extract(&pool, &wamn_mrp::ExtractOptions::new(at(1)))
        .await?
        .snapshot;
    let supply = input
        .supplies
        .iter()
        .find(|s| s.id.0 == firm.to_string())
        .ok_or("missing firm supply")?;
    assert_eq!(supply.mrp_dates.map(|d| d.due), Some(due));
    assert_eq!(supply.revised_eta_date, None);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_30_inactive_operation_warns_in_both_modes(pool: PgPool) -> TestResult {
    use sched_core::shared::SupplyLinks::{Fixed, Shared};
    let (job, _, need) = planned(&pool).await?;
    job.peg(need, "inventory", None, None, false).await?;
    sqlx::query("UPDATE bom_operation SET status_id=(SELECT id FROM bom_operation_status WHERE code='inactive') WHERE line_number=20").execute(&pool).await?;
    let mut opts = options(&job, Operation, 0).extract;
    opts.capacity_mode = sched_core::CapacityMode::Finite;
    for mode in [Fixed, Shared] {
        opts.supply_links = Some(mode);
        let missing = extract(&pool, &opts).await?;
        sqlx::query("UPDATE bom_operation_line SET bom_operation_id=(SELECT id FROM bom_operation WHERE line_number=10), line_number=2 WHERE number='finish-1'").execute(&pool).await?;
        let first = extract(&pool, &opts).await?;
        assert_eq!(first.snapshot, missing.snapshot);
        assert_eq!(missing.warnings.len(), first.warnings.len() + 1);
        assert!(
            missing.warnings.iter().any(|w| [
                "test-part",
                "test-raw",
                "finish-1",
                "operation finish (20)",
                "first step"
            ]
            .iter()
            .all(|s| w.contains(s))),
            "{:?}",
            missing.warnings
        );
        sqlx::query("UPDATE bom_operation_line SET bom_operation_id=(SELECT id FROM bom_operation WHERE line_number=20), line_number=1 WHERE number='finish-1'").execute(&pool).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_30_finished_operation_needs_no_warning(pool: PgPool) -> TestResult {
    let job = Job::new(&pool).await?;
    work_step(&job, 20).await?;
    sqlx::query("UPDATE work_order_operation SET status_id=(SELECT id FROM work_order_operation_status WHERE code='closed') WHERE id=$1").bind(job.op).execute(&pool).await?;
    assert!(job.read().await?.warnings.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_30_phantom_uses_the_kit_operation(pool: PgPool) -> TestResult {
    let (mut opts, assembly) = kit_schedule(&pool, false).await?;
    opts.extract.supply_links = Some(sched_core::shared::SupplyLinks::Shared);
    let data = extract(&pool, &opts.extract).await?;
    assert!(
        data.snapshot
            .pools
            .iter()
            .filter(|p| p.item == "test-bolt")
            .flat_map(|p| &p.needs)
            .any(|(node, _)| node
                .as_operation()
                .is_some_and(|o| o.op_id.0 == assembly.to_string()))
    );
    assert!(data.warnings.is_empty(), "{:?}", data.warnings);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_30_deleted_bom_line_warns_in_both_modes(pool: PgPool) -> TestResult {
    use sched_core::shared::SupplyLinks::{Fixed, Shared};
    let (job, _, need) = planned(&pool).await?;
    job.peg(need, "inventory", None, None, false).await?;
    sqlx::query("DELETE FROM bom_operation_line WHERE number='finish-1'")
        .execute(&pool)
        .await?;
    for mode in [Fixed, Shared] {
        let mut opts = options(&job, Operation, 0).extract;
        opts.supply_links = Some(mode);
        let data = extract(&pool, &opts).await?;
        assert!(
            data.warnings.iter().any(|w| [
                "test-part",
                "test-raw",
                "missing BOM line",
                "first step"
            ]
            .iter()
            .all(|s| w.contains(s))),
            "{:?}",
            data.warnings
        );
    }
    Ok(())
}
