mod common;

use chrono::{DateTime, TimeDelta, Utc};
use common::{Fixture, SchedFixture, at};
use rust_decimal::Decimal;
use sched_core::{ExtKey, MaterialConstraintMode, OrderRef, RunDuration, SchedTime, schedule};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::{ExtractOptions, RunOptions, RunType, extract, run};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[sqlx::test(migrations = "../../migrations")]
async fn mrp_operations_wait_for_local_midnight_on_release_date(pool: PgPool) -> TestResult {
    check_starts(pool, at(0)).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn past_releases_keep_local_midnight_but_operations_wait_for_snapshot(
    pool: PgPool,
) -> TestResult {
    check_starts(pool, at(3)).await
}

async fn check_starts(pool: PgPool, snapshot_at: DateTime<Utc>) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    sqlx::query("UPDATE system_setting SET timezone = 'Asia/Tokyo'")
        .execute(&pool)
        .await?;
    let mut options = s.options();
    options.snapshot_at = snapshot_at;
    options.mrp_run_id = Some(s.advisory_run().await?);
    f.work_order("A", f.item("part").await?, 1, 0, 0, 1).await?;
    let calendar = s.calendar("always").await?;
    s.exception(calendar, at(0), at(4), true).await?;
    s.resource("R", calendar, "work_center", Some(f.site.work_center))
        .await?;
    sqlx::raw_sql(
        "UPDATE work_order_operation SET run_rate = 1; UPDATE bom_operation SET run_rate = 1;",
    )
    .execute(&pool)
    .await?;

    let outcome = run(
        &pool,
        &RunOptions {
            run_type: RunType::Simulation,
            extract: options,
        },
    )
    .await?;
    let starts: Vec<(Option<DateTime<Utc>>, DateTime<Utc>)> = sqlx::query_as(
        "SELECT o.earliest_start_at, op.scheduled_start_at
         FROM sched_order o JOIN sched_operation_schedule op
           ON op.sched_run_id = o.sched_run_id AND op.sched_order_id = o.id
         WHERE o.sched_run_id = $1
         ORDER BY o.work_order_id IS NULL, o.firm_planned_order_id IS NULL",
    )
    .bind(outcome.run_id)
    .fetch_all(&pool)
    .await?;
    let [work, firm, planned] = starts.as_slice() else {
        return Err("expected one scheduled operation per order source".into());
    };
    assert_eq!(work.0, None);
    for ((earliest_start_at, start_at), day) in [(firm, 1), (planned, 2)] {
        let release_at = at(day) - TimeDelta::hours(9);
        assert_eq!(*earliest_start_at, Some(release_at));
        assert!(*start_at >= snapshot_at.max(release_at));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firmed_and_unclaimed_work_use_their_frozen_routes(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let item = f.item("part").await?;
    let old = f.bom("old", item).await?;
    let new = f.bom("new", item).await?;
    let source = f.make(item, new, 1).await?;
    s.group("crew", Some(f.site.work_center)).await?;
    sqlx::query("UPDATE bom_operation SET optional = true, run_rate = 5 WHERE id = $1")
        .bind(new.operation)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO sched_bom_operation_policy (bom_operation_id, fixed_run_s)
                 VALUES ($1, 45)",
    )
    .bind(old.operation)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO bom_operation
                (bom_revision_id, line_number, number, type_id, status_id, work_center_id)
                SELECT bom_revision_id, 20, 'retired', type_id,
                       (SELECT id FROM bom_operation_status WHERE code = 'inactive'), work_center_id
                FROM bom_operation WHERE id = $1 ORDER BY id",
    )
    .bind(new.operation)
    .execute(&pool)
    .await?;
    let run: Uuid = sqlx::query_scalar("INSERT INTO mrp_run
        (id, admission_seq, base_firming_seq, status, engine_version, snapshot_at, calc_horizon_date)
        VALUES (uuidv7(), 1, 0, 'running', 'test', '2026-01-05 00:00Z', '2026-02-01') RETURNING id")
        .fetch_one(&pool).await?;
    let claimed = Uuid::now_v7();
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    for (id, bom) in [(claimed, old), (second, new), (first, new)] {
        sqlx::query(
            "INSERT INTO mrp_planned_order
            (id, mrp_run_id, item_id, site_location_id, demand_pool_id, item_source_id,
             order_type, bom_id, bom_revision_id, quantity, start_qty, required_release_date,
             release_date, receipt_date, available_date, trigger_type)
            VALUES ($1, $2, $3, $4, $5, $6, 'work', $7, $8, 2.500, 2.500,
                    '2026-01-04', '2026-01-05', '2026-01-06', '2026-01-07', 'mrp_shortage')",
        )
        .bind(id)
        .bind(run)
        .bind(item)
        .bind(f.site.id)
        .bind(f.demand_pool)
        .bind(source)
        .bind(bom.id)
        .bind(bom.revision)
        .execute(&pool)
        .await?;
    }
    sqlx::query(
        "INSERT INTO mrp_planned_order
        (id, mrp_run_id, item_id, site_location_id, demand_pool_id, item_source_id,
         order_type, vendor_id, quantity, start_qty, required_release_date, release_date, receipt_date,
         available_date, trigger_type)
        SELECT uuidv7(), mrp_run_id, item_id, site_location_id, demand_pool_id, item_source_id,
               'purchase', $1, quantity, quantity, required_release_date, release_date, receipt_date,
               available_date, trigger_type FROM mrp_planned_order WHERE id = $2 ORDER BY id",
    )
    .bind(f.vendor)
    .bind(claimed)
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        "UPDATE mrp_run SET status = 'published';
         UPDATE system_setting SET timezone = 'America/Chicago';",
    )
    .execute(&pool)
    .await?;
    let firm_planned_order: Uuid = sqlx::query_scalar("INSERT INTO mrp_firm_planned_order
        (id, origin_run_id, origin_planned_order_id, item_id, site_location_id, demand_pool_id,
         item_source_id, order_type, bom_id, bom_revision_id, quantity, start_qty, release_date, receipt_date, available_date)
        SELECT uuidv7(), mrp_run_id, id, item_id, site_location_id, demand_pool_id, item_source_id,
               order_type, bom_id, bom_revision_id, quantity, quantity, release_date, receipt_date, available_date
        FROM mrp_planned_order WHERE id = $1 ORDER BY id RETURNING id")
        .bind(claimed).fetch_one(&pool).await?;

    let mut opts = s.options();
    assert!(extract(&pool, &opts).await?.snapshot.orders.is_empty());
    opts.mrp_run_id = Some(run);
    let data = extract(&pool, &opts).await?;
    let orders = &data.snapshot.orders;
    assert_eq!(orders.len(), 3);
    for order in orders {
        // Chicago midnight on Jan 6 is 30 hours from Jan 5 midnight UTC.
        assert_eq!(order.due_at, SchedTime(108_000));
        assert_eq!(order.operations.len(), 1);
        let op = &order.operations[0];
        assert_eq!(op.prior_planned_start_at, None);
        assert_eq!(op.remaining_qty, Decimal::new(25, 1));
        if order.order_ref == OrderRef::FirmPlannedOrder(ExtKey(firm_planned_order.to_string())) {
            assert_eq!(
                order.durable_key,
                "firm_planned_order:test-part/test-site/COMMON/2026-01-05/2026-01-06/2.5"
            );
            assert_eq!(op.op_id.0, old.operation.to_string());
            assert_eq!(op.durable_key, "test-old-test-site-A-10");
            assert_eq!(op.run_duration, RunDuration::FixedSeconds(45));
        } else {
            let suffix = if order.order_ref == OrderRef::PlannedOrder(ExtKey(first.to_string())) {
                ""
            } else {
                assert_eq!(
                    order.order_ref,
                    OrderRef::PlannedOrder(ExtKey(second.to_string()))
                );
                "#2"
            };
            assert_eq!(
                order.durable_key,
                format!("planned:test-part/test-site/COMMON/2026-01-05/2026-01-06/2.5{suffix}")
            );
            assert_eq!(op.op_id.0, new.operation.to_string());
            assert_eq!(op.run_duration, RunDuration::RatePerHour(Decimal::from(5)));
        }
    }
    Ok(())
}

async fn splits(f: &Fixture) -> sqlx::Result<Uuid> {
    let s = SchedFixture { base: f };
    s.group("crew", Some(f.site.work_center)).await?;
    let item = f.item("part").await?;
    let source = f.make(item, f.bom("route", item).await?, 1).await?;
    sqlx::query("UPDATE bom_operation SET run_rate = 1")
        .execute(&f.pool)
        .await?;
    let run: Uuid = sqlx::query_scalar("INSERT INTO mrp_run
        (id, admission_seq, base_firming_seq, status, engine_version, snapshot_at, calc_horizon_date)
        VALUES (uuidv7(), 1, 0, 'running', 'test', '2026-01-05 00:00Z', '2026-02-01') RETURNING id")
        .fetch_one(&f.pool).await?;
    sqlx::query(
        "INSERT INTO mrp_planned_order
            (id, mrp_run_id, item_id, site_location_id, demand_pool_id, item_source_id,
             order_type, bom_id, bom_revision_id, split_index, quantity, start_qty, required_release_date,
             release_date, receipt_date, available_date, trigger_type)
         SELECT v.id, $1, s.item_id, s.site_location_id, $2, s.id, 'work', s.bom_id, s.bom_revision_id,
                v.split_index, 2, 2, '2026-01-05', '2026-01-05', '2026-01-06', '2026-01-07', 'mrp_shortage'
         FROM item_source s CROSS JOIN (VALUES ($4::uuid, 1), ($5::uuid, 2)) v(id, split_index)
         WHERE s.id = $3",
    )
    .bind(run).bind(f.demand_pool).bind(source)
    .bind(Uuid::from_u128(1)).bind(Uuid::from_u128(2))
    .execute(&f.pool).await?;
    Ok(run)
}

async fn firm_splits(pool: &PgPool, count: i32) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO mrp_firm_planned_order
        (id, origin_run_id, origin_planned_order_id, item_id, site_location_id, demand_pool_id,
         item_source_id, order_type, bom_id, bom_revision_id, quantity, start_qty, release_date, receipt_date, available_date, origin_split_index)
        SELECT uuidv7(), mrp_run_id, id, item_id, site_location_id, demand_pool_id, item_source_id,
               order_type, bom_id, bom_revision_id, quantity, quantity, release_date, receipt_date, available_date, split_index
        FROM mrp_planned_order ORDER BY id LIMIT $1")
        .bind(count).execute(pool).await?;
    Ok(())
}

async fn assert_header_error(pool: &PgPool, options: &ExtractOptions, column: &str) -> TestResult {
    let mut options = options.clone();
    options.fail_fast = true;
    let err = extract(pool, &options)
        .await
        .err()
        .ok_or("expected a header error")?;
    assert!(
        err.is_database() && err.to_string().contains(column),
        "{err}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn split_keys_follow_split_index_after_swapping_ids(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut options = SchedFixture { base: &f }.options();
    options.mrp_run_id = Some(splits(&f).await?);
    for firm in [false, true] {
        if firm {
            firm_splits(&pool, 2).await?;
        }
        let mut saved = None;
        for pass in 0..if firm { 3 } else { 2 } {
            let ids: Vec<Uuid> = sqlx::query_scalar(
                "SELECT coalesce(f.id, p.id) FROM mrp_planned_order p
                 LEFT JOIN mrp_firm_planned_order f ON f.origin_planned_order_id = p.id
                 ORDER BY coalesce(f.origin_split_index,p.split_index)",
            )
            .fetch_all(&pool)
            .await?;
            if firm {
                match pass {
                    0 => saved = Some(ids.clone()),
                    1 => assert_eq!(saved.as_ref(), Some(&ids)),
                    _ => assert_ne!(saved.as_ref(), Some(&ids)),
                }
            }
            let data = extract(&pool, &options).await?;
            assert_eq!(data.snapshot.orders.len(), 2);
            for order in data.snapshot.orders {
                let (source, id) = match order.order_ref {
                    OrderRef::PlannedOrder(id) => ("planned", id),
                    OrderRef::FirmPlannedOrder(id) => ("firm_planned_order", id),
                    _ => return Err("unexpected order".into()),
                };
                let suffix = if id.0 == ids[0].to_string() { "" } else { "#2" };
                assert_eq!(
                    order.durable_key,
                    format!("{source}:test-part/test-site/COMMON/2026-01-05/2026-01-06/2{suffix}")
                );
            }
            let swap = if firm && pass == 1 {
                "UPDATE mrp_firm_planned_order SET origin_split_index = 3 - origin_split_index"
            } else {
                "UPDATE mrp_planned_order SET split_index = 3 - split_index"
            };
            sqlx::query(swap).execute(&pool).await?;
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn swapping_firm_ids_keeps_each_assembly_and_its_component_on_schedule(
    pool: PgPool,
) -> TestResult {
    swap_orders(pool, false).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn swapping_split_firm_ids_keeps_each_assembly_and_its_component_on_schedule(
    pool: PgPool,
) -> TestResult {
    swap_orders(pool, true).await
}

async fn swap_orders(pool: PgPool, split: bool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let calendar = s.calendar("shift").await?;
    s.exception(calendar, at(0), at(4), true).await?;
    s.resource("machine", calendar, "work_center", Some(f.site.work_center))
        .await?;
    let part = f.item("part").await?;
    f.make(part, f.bom("route", part).await?, 1).await?;
    let product = f.item("product").await?;
    f.make(product, f.bom("assembly", product).await?, 1)
        .await?;
    for name in ["A", "B"] {
        let assembly = f.work_order(name, product, 1, 0, 1, 2).await?;
        f.work_order_input(assembly, 1, part, 1, 0, 100).await?;
    }
    // Build the two unit supplies with their own pegs, then publish either
    // two independent first lots or the two halves of one shortage.
    sqlx::query("UPDATE item_source SET max_order_qty = 1 WHERE item_id = $1")
        .bind(part)
        .execute(&pool)
        .await?;
    use wamn_mrp::test_util::{admit, extract_for_run, persist, publish};
    let options = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(at(0)),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let mut run = admit(&pool, &options).await?;
    let mut result = mrp_core::plan(&extract_for_run(&pool, &run).await?.snapshot)?;
    assert_eq!(result.planned_orders.len(), 2);
    if !split {
        for lot in &mut result.planned_orders {
            lot.split_index = 1;
        }
    }
    persist(&pool, &run, &result).await?;
    publish(&pool, &mut run).await?;
    let orders: Vec<(Uuid, i32)> = sqlx::query_as(
        "SELECT id, split_index FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2
         AND quantity = 1 ORDER BY split_index, id",
    )
    .bind(run.run_id())
    .bind(part)
    .fetch_all(&pool)
    .await?;
    let [(first, 1), (second, index)] = orders.as_slice() else {
        return Err("expected two identical component orders".into());
    };
    assert_eq!(*index, if split { 2 } else { 1 });
    sqlx::raw_sql(
        "UPDATE bom_operation SET run_rate = 1; UPDATE work_order_operation SET run_rate = 1",
    )
    .execute(&pool)
    .await?;
    let options = ExtractOptions {
        mrp_run_id: Some(run.run_id()),
        supply_links: Some(sched_core::shared::SupplyLinks::Fixed),
        material_mode: MaterialConstraintMode::On,
        ..s.options()
    };
    let placements = async || -> anyhow::Result<_> {
        let snap = extract(&pool, &options).await?.snapshot;
        assert_eq!(snap.precedence_edges.len(), 2);
        let result = schedule(&snap)?;
        let mut times = std::collections::BTreeMap::new();
        for edge in &snap.precedence_edges {
            let pair = [&edge.predecessor, &edge.successor].map(|key| {
                result
                    .operations
                    .iter()
                    .find(|op| Some(&op.op_key) == key.as_operation())
                    .and_then(|op| op.scheduled_start_at.zip(op.scheduled_end_at))
            });
            assert!(pair.iter().all(Option::is_some));
            times.insert(edge.successor.clone(), pair);
        }
        Ok(times)
    };
    let before_firming = placements().await?;
    let a = wamn_mrp::firm_planned_order(&pool, *first).await?.id;
    let b = wamn_mrp::firm_planned_order(&pool, *second).await?.id;
    assert_eq!(placements().await?, before_firming);

    for (old, new) in [(a, Uuid::nil()), (b, a), (Uuid::nil(), b)] {
        sqlx::query("UPDATE mrp_firm_planned_order SET id = $2 WHERE id = $1")
            .bind(old)
            .bind(new)
            .execute(&pool)
            .await?;
    }
    assert_eq!(placements().await?, before_firming);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn slashes_in_item_and_pool_numbers_start_separate_occurrences(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut options = SchedFixture { base: &f }.options();
    options.mrp_run_id = Some(splits(&f).await?);
    sqlx::query("UPDATE mrp_planned_order SET demand_pool_id = $1 WHERE split_index = 1")
        .bind(f.project_pool("site/COMMON").await?)
        .execute(&pool)
        .await?;
    sqlx::query(
        "WITH new_source AS (
             INSERT INTO item_source (id, item_id, site_location_id, source_type, bom_id, bom_revision_id)
             SELECT uuidv7(), $1, site_location_id, 'make', bom_id, bom_revision_id
             FROM mrp_planned_order WHERE split_index = 2
             RETURNING id, item_id
         )
         UPDATE mrp_planned_order SET item_id = s.item_id, item_source_id = s.id
         FROM new_source s WHERE split_index = 2",
    )
    .bind(f.item("part/test-site").await?)
    .execute(&pool)
    .await?;
    let orders = extract(&pool, &options).await?.snapshot.orders;
    let keys: Vec<_> = orders.iter().map(|o| o.durable_key.as_str()).collect();
    assert_eq!(
        keys,
        [
            r"planned:test-part/test-site/test-site\/COMMON/2026-01-05/2026-01-06/2",
            r"planned:test-part\/test-site/test-site/COMMON/2026-01-05/2026-01-06/2",
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn bad_advisory_headers_report_each_column_on_the_order(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut options = SchedFixture { base: &f }.options();
    options.mrp_run_id = Some(splits(&f).await?);
    sqlx::raw_sql(
        "UPDATE mrp_planned_order SET release_date = '-infinity', receipt_date = 'infinity',
             available_date = 'infinity', quantity = 'NaN', start_qty = 'NaN';
         UPDATE mrp_run SET status = 'published';
         INSERT INTO bom_operation
             (bom_revision_id, line_number, number, type_id, status_id, work_center_id, run_rate)
         SELECT bom_revision_id, 20, 'later', type_id, status_id, work_center_id, 1 FROM bom_operation;",
    ).execute(&pool).await?;
    firm_splits(&pool, 1).await?;
    assert_header_error(&pool, &options, "release_date").await?;
    let outcome = run(
        &pool,
        &RunOptions {
            run_type: RunType::Simulation,
            extract: options,
        },
    )
    .await?;
    assert_eq!(outcome.counts.exceptions, 6);
    assert_eq!(outcome.counts.operations, 4);
    let rows: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT o.durable_key, array_agg(m.reason ORDER BY m.reason)
         FROM sched_order o JOIN sched_exception_message m
           ON (m.sched_run_id, m.sched_order_id) = (o.sched_run_id, o.id)
         WHERE o.sched_run_id = $1 AND o.earliest_start_at IS NULL AND o.due_at = $2 AND o.qty = 0
           AND m.operation_schedule_id IS NULL AND m.exception_type = 'invalid_data'
         GROUP BY o.durable_key ORDER BY o.durable_key",
    )
    .bind(outcome.run_id)
    .bind(at(4))
    .fetch_all(&pool)
    .await?;
    assert_eq!(rows.len(), 2);
    for ((key, reasons), (source, table)) in rows.into_iter().zip([
        ("firm_planned_order", "mrp_firm_planned_order"),
        ("planned", "mrp_planned_order"),
    ]) {
        assert_eq!(
            key,
            format!("{source}:test-part/test-site/COMMON/-infinity/infinity/NaN")
        );
        assert_eq!(
            reasons,
            [
                format!("{table}.quantity is NaN. It must be a finite quantity."),
                format!("{table}.receipt_date is infinity. It must be a finite date."),
                format!("{table}.release_date is -infinity. It must be a finite date."),
            ]
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn operations_process_the_units_started_before_and_after_conversion(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut options = SchedFixture { base: &f }.options();
    let run_id = splits(&f).await?;
    options.mrp_run_id = Some(run_id);
    sqlx::raw_sql(
        "UPDATE mrp_planned_order SET quantity = 80, start_qty = 100;
         UPDATE bom_operation SET run_rate = 10;
         UPDATE mrp_run SET status = 'published';
         UPDATE mrp_planning_control
         SET authoritative_run_id = (SELECT id FROM mrp_run);",
    )
    .execute(&pool)
    .await?;
    let planned = extract(&pool, &options).await?.snapshot.orders;
    assert_eq!(planned.len(), 2);
    let id: Uuid = sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE split_index = 1")
        .fetch_one(&pool)
        .await?;
    let firm = wamn_mrp::firm_planned_order(&pool, id).await?.id;
    let firmed = extract(&pool, &options).await?.snapshot.orders;
    wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
    let converted = extract(&pool, &options).await?.snapshot.orders;
    for orders in [&planned, &firmed, &converted] {
        assert_eq!(orders.len(), 2);
        for order in orders {
            // The header and its key keep the good units.
            assert_eq!(order.quantity, Decimal::from(80));
            assert_eq!(order.operations[0].remaining_qty, Decimal::from(100));
        }
    }
    let key = "planned:test-part/test-site/COMMON/2026-01-05/2026-01-06/80";
    assert_eq!(planned[0].durable_key, key);

    // 40 good units are 50 processed units, with and without an operation quantity.
    for sql in [
        "UPDATE work_order SET built_quantity = 40",
        "UPDATE work_order_operation SET quantity = NULL",
    ] {
        sqlx::query(sql).execute(&pool).await?;
        let orders = extract(&pool, &options).await?.snapshot.orders;
        let job = orders
            .iter()
            .find(|o| matches!(o.order_ref, OrderRef::WorkOrder(_)))
            .ok_or("expected the converted job")?;
        assert_eq!(job.operations[0].remaining_qty, Decimal::from(50));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_invalid_start_quantity_ejects_only_its_own_order(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut options = SchedFixture { base: &f }.options();
    options.mrp_run_id = Some(splits(&f).await?);
    sqlx::query("UPDATE mrp_planned_order SET start_qty = 'NaN' WHERE split_index = 2")
        .execute(&pool)
        .await?;
    let data = extract(&pool, &options).await?;
    assert_eq!(data.snapshot.orders.len(), 1);
    let [ejected] = data.ejected_orders.as_slice() else {
        return Err("expected one ejected order".into());
    };
    assert_eq!(ejected.order.quantity, Decimal::TWO);
    assert_header_error(&pool, &options, "start_qty").await?;
    sqlx::query("UPDATE mrp_run SET status = 'published'")
        .execute(&pool)
        .await?;
    let outcome = run(
        &pool,
        &RunOptions {
            run_type: RunType::Simulation,
            extract: options,
        },
    )
    .await?;
    let reasons: Vec<String> = sqlx::query_scalar(
        "SELECT reason FROM sched_exception_message
         WHERE sched_run_id = $1 AND operation_schedule_id IS NULL",
    )
    .bind(outcome.run_id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        reasons,
        ["mrp_planned_order.start_qty is NaN. It must be a finite quantity."]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn no_active_bom_operation_ejects_firm_and_planned_orders(pool: PgPool) -> TestResult {
    check_missing_operations(pool, false).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn bad_quantity_without_an_operation_is_reported_on_the_ejected_order(
    pool: PgPool,
) -> TestResult {
    check_missing_operations(pool, true).await
}

async fn check_missing_operations(pool: PgPool, bad_quantity: bool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let mut options = s.options();
    options.mrp_run_id = Some(s.advisory_run().await?);
    sqlx::query(
        "UPDATE bom_operation SET status_id =
            (SELECT id FROM bom_operation_status WHERE code = 'inactive')",
    )
    .execute(&pool)
    .await?;
    let reason = "BOM test-route has no active operation.";
    let mut firm_reasons = vec![reason];
    if bad_quantity {
        sqlx::query("UPDATE mrp_firm_planned_order SET quantity = 'NaN', start_qty = 'NaN'")
            .execute(&pool)
            .await?;
        assert_header_error(&pool, &options, "quantity").await?;
        firm_reasons.push("mrp_firm_planned_order.quantity is NaN. It must be a finite quantity.");
    }
    let data = extract(&pool, &options).await?;
    assert!(data.snapshot.orders.is_empty());
    assert!(data.warnings.is_empty());
    let [firm, planned] = data.ejected_orders.as_slice() else {
        return Err("expected both MRP orders to be ejected".into());
    };
    assert!(firm.operations.is_empty() && planned.operations.is_empty());
    if bad_quantity {
        assert_eq!(firm.order.quantity, Decimal::ZERO);
    }
    let opts = RunOptions {
        run_type: RunType::Simulation,
        extract: options,
    };
    let mut results = Vec::new();
    for _ in 0..2 {
        let outcome = run(&pool, &opts).await?;
        assert!(outcome.warnings.is_empty());
        assert_eq!(outcome.counts.orders, 2);
        assert_eq!(outcome.counts.operations, 0);
        assert_eq!(outcome.counts.exceptions, if bad_quantity { 3 } else { 2 });
        let rows: Vec<(String, Vec<String>, String)> = sqlx::query_as(
            "SELECT o.durable_key, array_agg(m.reason ORDER BY m.reason),
                    jsonb_build_array(to_jsonb(o) - 'id' - 'sched_run_id',
                        jsonb_agg(to_jsonb(m) - 'id' - 'sched_run_id' - 'sched_order_id' ORDER BY m.reason))::text
             FROM sched_order o
             JOIN sched_exception_message m ON (m.sched_run_id, m.sched_order_id) = (o.sched_run_id, o.id)
             WHERE o.sched_run_id = $1
               AND ((o.firm_planned_order_id IS NOT NULL AND o.qty = $2) OR o.planned_order_id IS NOT NULL)
               AND m.operation_schedule_id IS NULL AND m.exception_type = 'invalid_data'
             GROUP BY o.id ORDER BY o.firm_planned_order_id IS NULL",
        )
        .bind(outcome.run_id)
        .bind(firm.order.quantity)
        .fetch_all(&pool)
        .await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, firm.order.durable_key);
        assert_eq!(rows[0].1, firm_reasons);
        assert_eq!(rows[1].0, planned.order.durable_key);
        assert_eq!(rows[1].1, [reason]);
        results.push(rows);
    }
    assert_eq!(results[0], results[1]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fail_fast_names_the_firm_order_without_active_operations(pool: PgPool) -> TestResult {
    check_missing_operations_error(pool, true).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn fail_fast_names_the_planned_order_without_active_operations(pool: PgPool) -> TestResult {
    check_missing_operations_error(pool, false).await
}

async fn check_missing_operations_error(pool: PgPool, firm: bool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut options = SchedFixture { base: &f }.options();
    options.mrp_run_id = Some(splits(&f).await?);
    options.fail_fast = true;
    sqlx::raw_sql("UPDATE mrp_run SET status = 'published'; DELETE FROM bom_operation;")
        .execute(&pool)
        .await?;
    let source = if firm {
        firm_splits(&pool, 1).await?;
        "firm_planned_order"
    } else {
        "planned"
    };
    let opts = RunOptions {
        run_type: RunType::Simulation,
        extract: options,
    };
    let err = run(&pool, &opts)
        .await
        .err()
        .ok_or("accepted an empty BOM")?;
    assert!(err.is_missing_bom_operation(), "{err}");
    let key = format!("{source}:test-part/test-site/COMMON/2026-01-05/2026-01-06/2");
    assert!(err.to_string().contains(&key), "{err}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fail_fast_decodes_advisory_headers_before_routes(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut options = SchedFixture { base: &f }.options();
    options.mrp_run_id = Some(splits(&f).await?);
    sqlx::raw_sql(
        "UPDATE bom_operation SET run_rate = NULL;
         UPDATE mrp_planned_order SET receipt_date = 'infinity', available_date = 'infinity'
         WHERE split_index = 2;",
    )
    .execute(&pool)
    .await?;
    assert_header_error(&pool, &options, "receipt_date").await?;
    sqlx::query(
        "UPDATE mrp_planned_order SET split_index = 3 - split_index,
                quantity = CASE WHEN split_index = 1 THEN 'NaN' ELSE quantity END,
                start_qty = CASE WHEN split_index = 1 THEN 'NaN' ELSE start_qty END",
    )
    .execute(&pool)
    .await?;
    assert_header_error(&pool, &options, "quantity").await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn early_start_uses_local_dates_across_the_spring_clock_change(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut options = SchedFixture { base: &f }.options();
    options.mrp_run_id = Some(splits(&f).await?);
    sqlx::raw_sql(
        "UPDATE system_setting SET timezone = 'America/New_York';
         UPDATE mrp_planned_order SET release_date = '2026-03-09', receipt_date = '2026-03-10',
                available_date = '2026-03-10'",
    )
    .execute(&pool)
    .await?;
    options.snapshot_at = "2026-03-07T00:00:00Z".parse()?;
    options.horizon_end_at = "2026-03-11T00:00:00Z".parse()?;
    options.material_mode = MaterialConstraintMode::On;
    options.max_days_early = 2;
    let data = extract(&pool, &options).await?;
    let order = &data.snapshot.orders[0];
    assert_eq!(order.earliest_start_at, Some(SchedTime(5 * 3600)));
    assert_eq!(order.due_at, SchedTime(76 * 3600));
    options.max_days_early = i32::MAX;
    assert!(
        extract(&pool, &options)
            .await
            .is_err_and(|err| err.is_invalid_max_days_early())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn first_midnight_before_and_after_conversion(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let mut options = SchedFixture { base: &f }.options();
    wamn_mrp::set_planning_timezone(&pool, "Atlantic/Azores").await?;
    options.mrp_run_id = Some(splits(&f).await?);
    sqlx::raw_sql("UPDATE mrp_planned_order SET release_date='2026-10-25',receipt_date='2026-10-26',available_date='2026-10-26';
         UPDATE bom_operation SET run_rate=10;
         UPDATE mrp_run SET status='published';
         UPDATE mrp_planning_control SET authoritative_run_id=(SELECT id FROM mrp_run);")
        .execute(&pool).await?;
    options.snapshot_at = at(292);
    options.horizon_end_at = at(296);
    let planned = extract(&pool, &options).await?.snapshot.orders;
    let id = sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE split_index=1")
        .fetch_one(&pool)
        .await?;
    let firm = wamn_mrp::firm_planned_order(&pool, id).await?.id;
    let job = wamn_mrp::convert_firm_planned_order(&pool, firm).await?;
    let start: DateTime<Utc> =
        sqlx::query_scalar("SELECT planned_start_at FROM work_order WHERE id=$1")
            .bind(job.order_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        (planned[0].earliest_start_at, start),
        (Some(SchedTime(86400)), at(293))
    );
    Ok(())
}
