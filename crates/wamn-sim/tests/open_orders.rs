//! Open work orders, transfers and firm planned orders at the start of a simulation.

#[path = "common/factory.rs"]
mod factory;

use factory::mrp::allocation::{Demand, Supply};
use factory::mrp::planning::Policy;
use factory::{Factory, TestResult, prepare, settings};
use mrp_core::{ExtKey, PoolNodeKey};
use rust_decimal::Decimal;
use sim_core::settings::RunSettings;
use sim_core::world::{Job, OperationStatus};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::{DataProblemCode, RunStatus, read_run, start_data, start_run};

fn short() -> RunSettings {
    let mut settings = settings(25, &["base"]);
    settings.warm_up_days = 2;
    settings
}

/// Plans the demand and returns the first planned orders of an item.
async fn planned(pool: &PgPool, item: Uuid, count: usize) -> TestResult<Vec<Uuid>> {
    let run = wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions::new(factory::mrp::snapshot_at()),
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    };
    let run = wamn_mrp::run(pool, &run).await?.run_id;
    let orders: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order
         WHERE mrp_run_id = $1 AND item_id = $2 AND order_type <> 'purchase'
           AND site_location_id = (SELECT id FROM location WHERE number = 'test-site')
         ORDER BY receipt_date, id LIMIT $3",
    )
    .bind(run)
    .bind(item)
    .bind(i64::try_from(count)?)
    .fetch_all(pool)
    .await?;
    assert_eq!(orders.len(), count);
    Ok(orders)
}

/// Makes a real work order with the operations and parts of the BOM, as a planner does.
async fn converted(pool: &PgPool, order: Uuid, number: &str) -> TestResult<Uuid> {
    let firm = wamn_mrp::firm_planned_order(pool, order).await?.id;
    let order = wamn_mrp::convert_firm_planned_order(pool, firm).await?;
    sqlx::query("UPDATE work_order SET number = $2 WHERE id = $1")
        .bind(order.order_id)
        .bind(number)
        .execute(pool)
        .await?;
    Ok(order.order_id)
}

fn units_of(rows: impl Iterator<Item = (PoolNodeKey, Decimal)>, item: Uuid) -> Vec<Decimal> {
    let rows = rows.filter(|(node, _)| node.item_id == ExtKey(item.to_string()));
    rows.map(|(_, units)| units).collect()
}

// Four work orders in different states, transfers in different states, two firm orders and
// a reservation. The test reads the state of the factory and then runs it. In a debug build,
// the run compares the books with the units at each step.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_continues_the_open_orders(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let orders = planned(&pool, f.pump, 5).await?;
    let mut work = Vec::new();
    for (order, number) in orders[..4].iter().zip(["W1", "W2", "W3", "W4"]) {
        work.push(converted(&pool, *order, number).await?);
    }
    let motor = planned(&pool, f.motor, 1).await?;
    wamn_mrp::firm_planned_order(&pool, motor[0]).await?;
    let pump = planned(&pool, f.pump, 1).await?;
    wamn_mrp::firm_planned_order(&pool, pump[0]).await?;
    sqlx::query(
        "UPDATE work_order SET quantity = 4, start_qty = 5, required_completion_at = '2026-01-02',
                planned_start_at = '2025-12-29', planned_end_at = '2026-01-02'",
    )
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        "UPDATE work_order_operation SET quantity = 5;
         UPDATE work_order_operation_line l SET expected_quantity =
                 5 * b.quantity_per_unit
             FROM bom_operation_line b WHERE b.id = l.bom_operation_line_id;
         UPDATE work_order_operation_line SET expected_quantity = 20
             WHERE bom_operation_line_id IS NULL;
         -- The second order finished its first operation.
         UPDATE work_order_operation o SET status_id = s.id
             FROM work_order_operation_status s, work_order w
             WHERE s.code = 'closed' AND w.id = o.work_order_id AND w.number = 'W2'
               AND o.line_number = 10;
         UPDATE work_order_operation_line l SET consumed_quantity = 6
             FROM work_order_operation o JOIN work_order w ON w.id = o.work_order_id
             WHERE l.work_order_operation_id = o.id AND w.number = 'W2' AND o.line_number = 10;
         -- The third one works on its first operation and has two of five units.
         INSERT INTO production_execution (number, site_location_id, started_at)
             SELECT 'E', id, '2026-01-02' FROM location WHERE number = 'test-site';
         INSERT INTO production_execution_operation (production_execution_id, line_number, number,
                 work_order_operation_id, work_center_id, started_at, completed_quantity, uom_id)
             SELECT e.id, 1, 'E-1', o.id, o.work_center_id, e.started_at, 2, w.uom_id
             FROM production_execution e, work_order_operation o
             JOIN work_order w ON w.id = o.work_order_id
             WHERE w.number = 'W3' AND o.line_number = 10;
         -- The fourth one has only one of four good units left.
         UPDATE work_order SET built_quantity = 3 WHERE number = 'W4';",
    )
    .execute(&pool)
    .await?;
    let trip = f
        .west
        .transfer_order("late", f.east.site.id, -6, -2)
        .await?;
    f.west.transfer_line(trip, 1, f.motor, 4, 3, 1).await?;
    let trip = f.west.transfer_order("sent", f.east.site.id, -1, 2).await?;
    f.west.transfer_line(trip, 1, f.motor, 2, 2, 0).await?;
    let sale: Uuid = sqlx::query_scalar(
        "SELECT id FROM sales_order_line WHERE item_id = $1 ORDER BY line_number LIMIT 1",
    )
    .bind(f.bolt)
    .fetch_one(&pool)
    .await?;
    let lock = f.west.allocation("lock").await?;
    let (supply, demand) = (Supply::Inventory("test-bolts"), Demand::Sales(sale, None));
    f.west.lock(lock, 1, f.bolt, supply, demand, 2).await?;

    let data = start_data(&pool, &prepare(&pool, short()).await?).await?;
    let base = &data.bases[0];
    let job = |id: Uuid| -> &Job {
        let key = format!("order:{id}");
        let found = base.opening.jobs.iter().find(|(known, _)| *known == key);
        &found.expect("the job").1
    };
    assert_eq!(base.opening.jobs.len(), 5);
    let states = |job: &Job| -> Vec<(bool, Decimal)> {
        let rows = job.operations.iter();
        rows.map(|row| (row.status == OperationStatus::Waiting, row.done_qty))
            .collect()
    };
    let [first, second, third, fourth] = [work[0], work[1], work[2], work[3]].map(job);
    for (job, good, units) in [
        (first, 4, Decimal::from(5)),
        (second, 4, 5.into()),
        (third, 4, 5.into()),
        (fourth, 1, Decimal::new(125, 2)),
    ] {
        assert_eq!((job.quantity, job.start_qty), (good.into(), units));
        assert_eq!(job.lines.len(), 3);
    }
    let zero = Decimal::ZERO;
    assert_eq!(states(first), [(true, zero), (true, zero)]);
    assert_eq!(states(second), [(false, 5.into()), (true, zero)]);
    assert_eq!(states(third), [(true, 2.into()), (true, zero)]);
    // The second operation consumes the kit and its bolts.
    let bolts = |job: &Job| {
        let line = job
            .lines
            .iter()
            .find(|line| line.node.item_id == ExtKey(f.bolt.to_string()));
        line.map(|line| (line.operation, line.needed))
    };
    assert_eq!(bolts(first), Some((1, 20.into())));
    assert!(first.lines.iter().all(|line| !line.taken));
    let taken: Vec<_> = second.lines.iter().map(|line| line.taken).collect();
    assert_eq!(taken, [true, false, false]);
    // The first step took six shells and needs only 5.1. The bolts still wait.
    let before: Vec<_> = second.lines.iter().map(|line| line.before).collect();
    assert_eq!(before, [Decimal::new(51, 1), zero, zero]);
    assert_eq!(bolts(second), Some((1, 20.into())));

    let nodes = base.opening.transfers.iter();
    let mut moving: Vec<_> = nodes
        .map(|(_, row)| (row.quantity, row.arrival_at.0 / 86_400))
        .collect();
    assert_eq!(moving.len(), 2);
    // The late goods come on the start date.
    // Time zero is the midnight of the start date.
    moving.sort();
    assert_eq!(moving, [(2.into(), 0), (2.into(), 2)]);
    let waiting = base.opening.ordered.iter();
    let waiting = waiting.map(|(_, row)| ((*row.node).clone(), row.quantity));
    let waiting = units_of(waiting, f.motor);
    assert_eq!(waiting.len(), 2, "{waiting:?}");
    assert!(waiting.contains(&Decimal::ONE));

    let run = start_run(&pool, short().into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    let record = read_run(&pool, id).await?.record;
    assert_eq!(record.status, RunStatus::Completed);
    let warnings = record.warnings.ok_or("no warnings")?;
    let expected = "The simulation starts 2 firm planned orders as released orders and does not \
                    keep 1 reservation.";
    assert!(warnings.iter().any(|text| text == expected), "{warnings:?}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_order_that_cannot_start_has_a_name_and_a_reason(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let orders = planned(&pool, f.pump, 4).await?;
    for (order, number) in orders.iter().zip(["W1", "W2", "W3", "W4"]) {
        converted(&pool, *order, number).await?;
    }
    sqlx::raw_sql(
        "UPDATE work_order SET planned_end_at = NULL, required_completion_at = NULL
             WHERE number = 'W1';
         UPDATE work_order_operation o SET bom_operation_id = NULL
             FROM work_order w WHERE w.id = o.work_order_id AND w.number = 'W2'
               AND o.line_number = 20;
         UPDATE work_order_operation o SET status_id = s.id
             FROM work_order_operation_status s, work_order w
             WHERE s.code = 'closed' AND w.id = o.work_order_id AND w.number = 'W3';
         UPDATE work_order SET built_quantity = quantity WHERE number = 'W4';",
    )
    .execute(&pool)
    .await?;
    // The bolt has a source at both sites, but no transfer source.
    f.east.policy(f.bolt, Policy::default()).await?;
    f.east.buy(f.bolt, 1).await?;
    let trip = f.west.transfer_order("trip", f.east.site.id, 0, 2).await?;
    f.west.transfer_line(trip, 1, f.bolt, 3, 0, 0).await?;
    f.west.transfer_line(trip, 2, f.motor, 3, 0, 0).await?;

    let complete = prepare(&pool, short()).await?;
    let error = start_data(&pool, &complete)
        .await
        .err()
        .ok_or("it starts")?;
    assert!(error.is_unsupported_data(), "{error}");
    let found: Vec<_> = error
        .data_problems()
        .iter()
        .map(|row| (row.code, row.count, row.message.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            (
                DataProblemCode::OpenWorkOrders,
                3,
                "3 open work orders cannot start the simulation: W1 (it has no completion date), \
                 W2 (its operation 20 is not the one of the BOM), W3 (no operation is \
                 open. Post the units or close the order)."
            ),
            (
                DataProblemCode::OpenTransferOrders,
                1,
                "1 open transfer order line cannot start the simulation: test-trip-1 (the item \
                 has no transfer source from there)."
            ),
        ]
    );
    // W4 has all its units, so only a warning names it.
    sqlx::raw_sql(
        "UPDATE work_order SET status_id = (SELECT id FROM work_order_status WHERE code = 'closed')
             WHERE number IN ('W1', 'W2', 'W3');
         UPDATE transfer_order_line SET status_id =
             (SELECT id FROM transfer_order_line_status WHERE code = 'closed') WHERE line_number = 1;",
    )
    .execute(&pool)
    .await?;
    let data = start_data(&pool, &complete).await?;
    assert!(data.bases[0].opening.jobs.is_empty());
    let run = start_run(&pool, short().into()).await?;
    let mut warnings = Vec::new();
    run.complete(|found| warnings = found.to_vec()).await?;
    assert!(
        warnings.iter().any(|text| text.contains("W4")),
        "{warnings:?}"
    );
    Ok(())
}

// The simulation makes a job with the values of the BOM, so it must see each other value.
#[sqlx::test(migrations = "../../migrations")]
async fn an_order_with_its_own_values_has_a_name_and_a_reason(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let orders = planned(&pool, f.pump, 6).await?;
    for (order, number) in orders.iter().zip(["W1", "W2", "W3", "W4", "W5", "W6"]) {
        converted(&pool, *order, number).await?;
    }
    sqlx::raw_sql(
        "CREATE TEMPORARY TABLE steps AS
             SELECT o.id, w.number, o.line_number FROM work_order_operation o
             JOIN work_order w ON w.id = o.work_order_id;
         UPDATE work_order_operation o SET run_rate = run_rate / 4 FROM steps s
             WHERE s.id = o.id AND s.number = 'W1' AND s.line_number = 20;
         UPDATE work_order_operation o SET setup_time = NULL FROM steps s
             WHERE s.id = o.id AND s.number = 'W2' AND s.line_number = 10;
         UPDATE work_order_operation o SET work_center_id =
                 (SELECT id FROM work_center WHERE number = 'test-press')
             FROM steps s WHERE s.id = o.id AND s.number = 'W3' AND s.line_number = 10;
         DELETE FROM work_order_operation_line l USING steps s, item i WHERE s.id = l.work_order_operation_id AND i.id = l.item_id
               AND s.number = 'W4' AND i.number = 'test-motor';
         DELETE FROM work_order_operation_line l USING steps s
             WHERE s.id = l.work_order_operation_id AND s.number = 'W5';
         DELETE FROM work_order_operation o USING steps s WHERE s.id = o.id AND s.number = 'W5';
         -- This order can start. Its last operation is bypassed.
         UPDATE work_order_operation o SET status_id = c.id
             FROM steps s, work_order_operation_status c
             WHERE s.id = o.id AND s.number = 'W6' AND s.line_number = 20 AND c.code = 'bypassed';
         DROP TABLE steps;",
    )
    .execute(&pool)
    .await?;
    let complete = prepare(&pool, short()).await?;
    let error = start_data(&pool, &complete).await;
    let error = error.err().ok_or("it starts")?;
    let messages: Vec<_> = error
        .data_problems()
        .iter()
        .map(|row| &*row.message)
        .collect();
    assert_eq!(
        messages,
        [
            "4 open work orders cannot start the simulation: W1 (its operation 20 has another run \
             rate than the BOM), W2 (its operation 10 has another setup time than the BOM), W3 \
             (its operation 10 has another work center than the BOM), W5 (it has no operations)."
        ]
    );
    sqlx::query(
        "UPDATE work_order SET status_id = (SELECT id FROM work_order_status WHERE code = 'closed')
         WHERE number <> 'W6'",
    )
    .execute(&pool)
    .await?;
    let data = start_data(&pool, &complete).await?;
    let jobs = &data.bases[0].opening.jobs;
    let [(_, job)] = &jobs[..] else {
        return Err("not one job".into());
    };
    assert!(job.operations.iter().all(|row| row.before_s == (0, 0)));
    assert_eq!(job.step(1).open, Decimal::ZERO);
    start_run(&pool, short().into())
        .await?
        .complete(|_| {})
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_imported_partial_operation_counts_as_started(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let lot = planned(&pool, f.pump, 1).await?[0];
    let id = converted(&pool, lot, "partial").await?;
    sqlx::query(
        "WITH execution AS (
            INSERT INTO production_execution (number, site_location_id, started_at)
            SELECT 'E', site_location_id, '2026-01-02' FROM work_order WHERE id = $1
            RETURNING id, started_at
         )
         INSERT INTO production_execution_operation (production_execution_id, line_number, number,
             work_order_operation_id, work_center_id, started_at, completed_quantity, uom_id)
         SELECT e.id, 1, 'E-1', o.id, o.work_center_id, e.started_at, 1, w.uom_id
         FROM execution e, work_order_operation o JOIN work_order w ON w.id = o.work_order_id
         WHERE w.id = $1 AND o.line_number = 10",
    )
    .bind(id)
    .execute(&pool)
    .await?;
    let data = start_data(&pool, &prepare(&pool, short()).await?).await?;
    let job = &data.bases[0].opening.jobs[0].1;
    assert_eq!(job.operations[0].done_qty, Decimal::ONE);
    assert_eq!(job.operations[0].status, OperationStatus::Waiting);
    assert!(job.started_before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn converted_kit_keeps_its_ratio(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    sqlx::query("UPDATE bom_operation_line SET quantity_per_unit=1,component_yield_pct=CASE WHEN item_id=$1 THEN 80 ELSE 100 END WHERE item_id IN ($1,$2)").bind(f.kit).bind(f.bolt).execute(&pool).await?;
    let id = planned(&pool, f.pump, 1).await?[0];
    converted(&pool, id, "kit").await?;
    sqlx::raw_sql("UPDATE bom_operation_line SET component_yield_pct=100;
 UPDATE work_order SET start_qty=100,quantity=90;
 UPDATE work_order_operation SET quantity=100;
 UPDATE work_order_operation_line SET expected_quantity=CASE WHEN bom_operation_line_id IS NULL THEN 125 ELSE 100 END").execute(&pool).await?;
    let data = start_data(&pool, &prepare(&pool, short()).await?).await?;
    let job = &data.bases[0].opening.jobs[0].1;
    let leaf = job
        .lines
        .iter()
        .find(|line| line.node.item_id.0 == f.bolt.to_string())
        .ok_or("missing bolt")?;
    assert_eq!(leaf.needed, Decimal::from(125));
    Ok(())
}

// Compare two groups of ten real orders with the SQL used by the schedulers.
async fn compare_jobs(pool: &PgPool, whole: bool) -> TestResult {
    use factory::decimal;
    use mrp_core::qty;
    let f = Factory::new(pool, "UTC").await?;
    let sale = f.west.sales_order("route").await?;
    f.west.sales_line(sale, 1, f.pump, 60, 0, 10).await?;
    sqlx::query("UPDATE bom_operation_line SET quantity_per_unit=1,component_yield_pct=CASE WHEN item_id=$1 THEN 80 ELSE 100 END WHERE item_id IN ($1,$2)").bind(f.kit).bind(f.bolt).execute(pool).await?;
    let partial = if whole { 4 } else { 5 };
    // Starts, press yield, bench yield, press loss, built units and press state.
    let rows = [
        ("100", "90", "100", partial, 45, "open"),
        ("100", "90", "100", 0, 0, "running"),
        ("100", "90", "100", 10, 0, "open"),
        ("100", "90", "90", 15, 0, "open"),
        ("200", "95", "90", 20, 81, "closed"),
        ("200", "95", "90", 8, 0, "closed"),
        ("100", "90", "33.333333", 0, 0, "open"),
        ("12", "95", "90", 0, 0, "open"),
        ("100", "100", "100", 0, 50, "open"),
        (
            if whole { "20" } else { "10.526316" },
            "95",
            "100",
            0,
            0,
            "open",
        ),
    ];
    let ids = planned(pool, f.pump, rows.len()).await?;
    let mut jobs = Vec::new();
    for (index, (id, (starts, press, bench, loss, built, state))) in
        ids.into_iter().zip(rows).enumerate()
    {
        let job = converted(pool, id, &format!("J{index}")).await?;
        let (starts, press, bench, loss, built) = (
            decimal(starts),
            decimal(press),
            decimal(bench),
            Decimal::from(loss),
            Decimal::from(built),
        );
        sqlx::query("UPDATE work_order SET start_qty=$2,quantity=$2-$3,scrapped_quantity=$3,built_quantity=$4 WHERE id=$1")
     .bind(job).bind(starts).bind(loss).bind(built).execute(pool).await?;
        sqlx::query("UPDATE work_order_operation SET quantity=$2,operation_yield_pct=CASE WHEN line_number=10 THEN $3 ELSE $4 END,
      scrapped_quantity=CASE WHEN line_number=10 THEN $5 ELSE 0 END,
      status_id=CASE WHEN line_number=10 AND $6 THEN (SELECT id FROM work_order_operation_status WHERE code='closed') ELSE status_id END
      WHERE work_order_id=$1").bind(job).bind(starts).bind(press).bind(bench).bind(loss).bind(state=="closed").execute(pool).await?;
        resize_inputs(pool, job, starts, whole, None).await?;
        jobs.push((job, starts, press, bench, loss, built, state));
    }
    sqlx::query("UPDATE unit_of_measure_type SET whole_units=$1")
        .bind(whole)
        .execute(pool)
        .await?;
    sqlx::raw_sql("UPDATE bom_operation_line SET component_yield_pct=100;
 UPDATE bom_operation SET operation_yield_pct=100;
 INSERT INTO production_execution(number,site_location_id,started_at)
 SELECT 'exec',site_location_id,'2026-01-02' FROM work_order WHERE number='J1';
 INSERT INTO production_execution_operation(production_execution_id,line_number,number,work_order_operation_id,work_center_id,started_at,completed_quantity,uom_id)
 SELECT e.id,1,'press',o.id,o.work_center_id,e.started_at,2,w.uom_id FROM production_execution e CROSS JOIN work_order w
 JOIN work_order_operation o ON o.work_order_id=w.id WHERE w.number='J1' AND o.line_number=10").execute(pool).await?;
    let data = start_data(pool, &prepare(pool, short()).await?).await?;
    let progress = wamn_mrp::progress::Progress::read(&mut *pool.acquire().await?).await?;
    use sqlx::Row as _;
    let mut balances = std::collections::BTreeMap::<Uuid, _>::new();
    for line in progress
        .parts(
            &mut *pool.acquire().await?,
            "UTC",
            chrono::NaiveDate::default(),
        )
        .await?
    {
        if line.row.try_get::<Uuid, _>("item_id")? == f.bolt {
            balances.insert(
                line.row.try_get("work_order_id")?,
                line.quantity.ok_or("missing balance")?,
            );
        }
    }
    for (id, starts, press, bench, loss, built, state) in jobs {
        let job = &data.bases[0]
            .opening
            .jobs
            .iter()
            .find(|(key, _)| *key == format!("order:{id}"))
            .ok_or("missing job")?
            .1;
        let press = if state == "closed" {
            Decimal::ONE_HUNDRED
        } else {
            press
        };
        let net = qty::in_work(starts, loss);
        let input = qty::expected_units(net, [(press, loss)].into_iter());
        let output = qty::good_output(
            qty::expected_units(net, [(press, loss), (bench, Decimal::ZERO)].into_iter()),
            Decimal::ONE,
            Decimal::ONE,
            whole,
        )?;
        let left = output - built;
        let work = qty::remaining_work(net, left, output)?;
        let waiting = qty::remaining_work(input, left, output)?;
        let need = qty::part_need(input, Decimal::ONE, decimal("0.8"), Decimal::ONE, whole)?;
        let observed = &progress.jobs[&id].work;
        assert_eq!(
            (
                observed.good,
                observed.steps[1].input,
                observed.steps[1].open
            ),
            (left, input, waiting)
        );
        assert_eq!(job.step(0).open, observed.steps[0].open);
        let step = observed.steps[1];
        assert_eq!(
            (
                step.material_input,
                step.units,
                balances[&id],
                step.receipt.ok_or("missing receipt")? + built
            ),
            (input, waiting, need, output)
        );
        let bolts = job
            .lines
            .iter()
            .find(|l| l.node.item_id.0 == f.bolt.to_string())
            .ok_or("missing bolts")?;
        assert_eq!(
            (job.start_qty, job.step(1).units, job.quantity, bolts.needed),
            (work, waiting, left, need),
            "{id}"
        );
        assert_eq!(job.operations[1].done_qty, Decimal::ZERO);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fractional_open_jobs_match_extraction(pool: PgPool) -> TestResult {
    compare_jobs(&pool, false).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn whole_open_jobs_match_extraction(pool: PgPool) -> TestResult {
    compare_jobs(&pool, true).await
}

#[path = "open_orders/random.rs"]
mod random;

#[sqlx::test(migrations = "../../migrations")]
async fn exact_per_unit(pool: PgPool) -> TestResult {
    random::owner::part_case(&pool, 4, 1).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn exact_target(pool: PgPool) -> TestResult {
    random::owner::part_case(&pool, 100, 100).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn exact_zero(pool: PgPool) -> TestResult {
    random::owner::part_case(&pool, 10, 0).await
}
#[sqlx::test(migrations = "../../migrations")]
async fn exact_product_fault(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let id = planned(&pool, f.pump, 1).await?[0];
    converted(&pool, id, "tiny").await?;
    sqlx::query("UPDATE work_order_operation SET operation_yield_pct=0.001")
        .execute(&pool)
        .await?;
    let e = wamn_mrp::extract(
        &pool,
        &wamn_mrp::ExtractOptions::new(factory::mrp::snapshot_at()),
    )
    .await
    .err()
    .ok_or("accepted zero yield")?;
    assert!(
        e.to_string().contains("tiny") && e.to_string().contains("yield"),
        "{e}"
    );
    let at = factory::mrp::snapshot_at();
    let settings = prepare(&pool, short()).await?;
    let policy = &short().policies[0];
    let options = wamn_sched::ExtractOptions {
        snapshot_at: at,
        horizon_end_at: at + chrono::Duration::days(40),
        capacity_mode: sched_core::CapacityMode::Finite,
        direction: sched_core::Direction::Forward,
        material_mode: sched_core::MaterialConstraintMode::Off,
        supply_links: Some(policy.supply_links),
        material_scope: policy.material_scope,
        max_days_early: 0,
        priority_policy: sched_core::PriorityPolicy::DueDate,
        fail_fast: true,
        mrp_run_id: None,
    };
    for message in [
        wamn_sched::run(
            &pool,
            &wamn_sched::RunOptions {
                extract: options,
                run_type: wamn_sched::RunType::Simulation,
            },
        )
        .await
        .err()
        .ok_or("schedule accepted zero yield")?
        .to_string(),
        start_data(&pool, &settings)
            .await
            .err()
            .ok_or("factory accepted zero yield")?
            .to_string(),
    ] {
        assert!(
            message.contains("tiny") && message.contains("yield"),
            "{message}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn firm_parts_keep_their_quantity(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let line: Uuid = sqlx::query_scalar(
        "UPDATE bom_operation_line SET item_id=$1, quantity_per_unit=2 WHERE item_id=$2 RETURNING id",
    )
    .bind(f.bolt)
    .bind(f.slow)
    .fetch_one(&pool)
    .await?;
    let sale = f.west.sales_order("valves").await?;
    f.west.sales_line(sale, 1, f.valve, 10, 0, 9).await?;
    let first = planned(&pool, f.valve, 1).await?[0];
    wamn_mrp::firm_planned_order(&pool, first).await?;

    sqlx::query("UPDATE bom_operation_line SET quantity_per_unit=3 WHERE id=$1")
        .bind(line)
        .execute(&pool)
        .await?;
    f.west.sales_line(sale, 2, f.valve, 10, 0, 18).await?;
    let next = planned(&pool, f.valve, 1).await?[0];
    let needs: Vec<(bool, Decimal)> = sqlx::query_as(
        "SELECT demand_firm_planned_order_line_id IS NOT NULL AS firm, required_qty
         FROM mrp_requirement WHERE item_id=$1 AND mrp_run_id =
             (SELECT mrp_run_id FROM mrp_planned_order WHERE id=$2)
         ORDER BY firm DESC",
    )
    .bind(f.bolt)
    .bind(next)
    .fetch_all(&pool)
    .await?;
    assert_eq!(needs, [(true, 20.into()), (false, 30.into())]);

    let data = start_data(&pool, &prepare(&pool, short()).await?).await?;
    let job = &data.bases[0].opening.jobs[0].1;
    assert_eq!(job.quantity, 10.into());
    assert_eq!(job.lines[0].node.item_id, ExtKey(f.bolt.to_string()));
    assert_eq!(job.lines[0].needed, 20.into());
    Ok(())
}

async fn resize_inputs(
    pool: &PgPool,
    job: Uuid,
    start: Decimal,
    whole: bool,
    extra: Option<Uuid>,
) -> TestResult {
    let rows:Vec<(Uuid,Uuid,Decimal,Decimal)>=sqlx::query_as("SELECT l.id,l.item_id,trim_scale(coalesce(l.ratio_numerator,1)),trim_scale(coalesce(l.ratio_denominator,1))
        FROM work_order_operation_line l JOIN work_order_operation o ON o.id=l.work_order_operation_id WHERE o.work_order_id=$1").bind(job).fetch_all(pool).await?;
    for (id, item, n, d) in rows {
        let total = mrp_core::qty::part_need(start, n, d, Decimal::ONE, whole)?;
        let extra = if Some(item) == extra {
            Decimal::TWO
        } else {
            Decimal::ZERO
        };
        sqlx::query("UPDATE work_order_operation_line SET expected_quantity=$2 WHERE id=$1")
            .bind(id)
            .bind(total + extra)
            .execute(pool)
            .await?;
    }
    Ok(())
}

async fn press_and_bench(
    pool: &PgPool,
    bolts_last: bool,
) -> TestResult<(Factory, Uuid, Uuid, Uuid)> {
    let f = Factory::new(pool, "UTC").await?;
    let bench = f.second_operation;
    let cover = f.slow;
    sqlx::query("UPDATE item_source SET max_order_qty=NULL WHERE item_id=$1")
        .bind(f.pump)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE bom_operation SET operation_yield_pct=100 WHERE id=$1")
        .bind(bench)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM bom_operation_line WHERE id=ANY($1)")
        .bind(f.pump_lines.as_slice())
        .execute(pool)
        .await?;
    let (first, second) = if bolts_last {
        ((cover, 1), (f.bolt, 2))
    } else {
        ((f.bolt, 2), (cover, 1))
    };
    f.west
        .component(f.pump_bom, 1, first.0, first.1, 100)
        .await?;
    let line = f
        .west
        .component(
            factory::mrp::manufacturing::Bom {
                operation: bench,
                ..f.pump_bom
            },
            1,
            second.0,
            second.1,
            100,
        )
        .await?;
    f.west.stock("bolts", f.bolt, 100).await?;
    f.west.stock("covers", cover, 100).await?;
    let sale = f.west.sales_order("pumps").await?;
    f.west.sales_line(sale, 1, f.pump, 10, 0, 9).await?;
    let order = planned(pool, f.pump, 1).await?[0];
    Ok((f, sale, order, line))
}

type Input = (Uuid, Option<Uuid>, Decimal);

async fn scheduled_inputs(pool: &PgPool) -> TestResult<Vec<Input>> {
    let run: Uuid = sqlx::query_scalar("SELECT authoritative_run_id FROM mrp_planning_control")
        .fetch_one(pool)
        .await?;
    let at = factory::mrp::snapshot_at();
    let policy = &short().policies[0];
    let options = wamn_sched::ExtractOptions {
        snapshot_at: at,
        horizon_end_at: at + chrono::Duration::days(40),
        capacity_mode: sched_core::CapacityMode::Finite,
        direction: sched_core::Direction::Forward,
        material_mode: sched_core::MaterialConstraintMode::On,
        supply_links: Some(sched_core::shared::SupplyLinks::Shared),
        material_scope: policy.material_scope,
        max_days_early: policy.max_days_early,
        priority_policy: sched_core::PriorityPolicy::DueDate,
        fail_fast: true,
        mrp_run_id: Some(run),
    };
    let mut scheduled = Vec::new();
    for p in wamn_sched::extract(pool, &options).await?.snapshot.pools {
        for (node, n) in p.needs {
            if let sched_core::NodeKey::Operation(op) = node {
                scheduled.push((p.item_id.0.parse()?, Some(op.op_id.0.parse()?), n));
            }
        }
    }
    Ok(scheduled)
}

#[sqlx::test(migrations = "../../migrations")]
async fn cover_deleted_before_firming_stays_at_the_bench(pool: PgPool) -> TestResult {
    let (f, _, order, line) = press_and_bench(&pool, false).await?;
    let (press, bench, cover) = (f.pump_bom.operation, f.second_operation, f.slow);
    sqlx::query("DELETE FROM bom_operation_line WHERE id=$1")
        .bind(line)
        .execute(&pool)
        .await?;
    let firm = wamn_mrp::firm_planned_order(&pool, order).await?;
    let frozen: Vec<Input> = sqlx::query_as(
        "SELECT item_id,consuming_operation_id,quantity
         FROM mrp_firm_planned_order_line WHERE firm_planned_order_id=$1",
    )
    .bind(firm.id)
    .fetch_all(&pool)
    .await?;
    planned(&pool, f.pump, 0).await?;
    let scheduled = scheduled_inputs(&pool).await?;
    let data = start_data(&pool, &prepare(&pool, short()).await?).await?;
    let mut simulated = Vec::new();
    for l in &data.bases[0].opening.jobs[0].1.lines {
        simulated.push((
            l.node.item_id.0.parse()?,
            Some([press, bench][l.operation]),
            l.needed,
        ));
    }
    let job = wamn_mrp::convert_firm_planned_order(&pool, firm.id).await?;
    let work: Vec<Input> = sqlx::query_as(
        "SELECT l.item_id,o.bom_operation_id,l.expected_quantity
         FROM work_order_operation o JOIN work_order_operation_line l ON l.work_order_operation_id=o.id
         WHERE o.work_order_id=$1",
    ).bind(job.order_id).fetch_all(&pool).await?;
    let mut expected = vec![
        (f.bolt, Some(press), Decimal::from(20)),
        (cover, Some(bench), Decimal::from(10)),
    ];
    expected.sort();
    let mut actual = [frozen, scheduled, simulated, work];
    for rows in &mut actual {
        rows.sort();
    }
    assert_eq!(
        actual,
        std::array::from_fn(|_| expected.clone()),
        "press {press}, bench {bench}, fallbacks {:?}",
        job.fallback_assignments
    );
    assert!(job.fallback_assignments.is_empty());
    Ok(())
}

async fn remove_bench_input(pool: &PgPool, line: Uuid) -> TestResult {
    // The optional reference must be clear before the catalog line can go.
    sqlx::query(
        "UPDATE work_order_operation_line SET bom_operation_line_id=NULL
         WHERE bom_operation_line_id=$1",
    )
    .bind(line)
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM bom_operation_line WHERE id=$1")
        .bind(line)
        .execute(pool)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn own_parts_after_conversion(pool: PgPool) -> TestResult {
    let (f, sale, first, line) = press_and_bench(&pool, false).await?;
    let work = converted(&pool, first, "first").await?;
    remove_bench_input(&pool, line).await?;
    let washer = f.shell;
    sqlx::query("UPDATE item SET unit_cost=8 WHERE id=$1")
        .bind(f.slow)
        .execute(&pool)
        .await?;
    f.west
        .component(
            factory::mrp::manufacturing::Bom {
                operation: f.second_operation,
                ..f.pump_bom
            },
            1,
            washer,
            1,
            100,
        )
        .await?;
    f.west.stock("washers", washer, 100).await?;
    f.west.sales_line(sale, 2, f.pump, 10, 0, 18).await?;
    let next = planned(&pool, f.pump, 1).await?[0];
    let needs: Vec<(bool, Uuid, Decimal)> = sqlx::query_as(
        "SELECT demand_work_order_operation_line_id IS NOT NULL,item_id,required_qty
         FROM mrp_requirement WHERE item_id=ANY($1) AND mrp_run_id =
             (SELECT mrp_run_id FROM mrp_planned_order WHERE id=$2)",
    )
    .bind(&[f.bolt, f.slow, washer][..])
    .bind(next)
    .fetch_all(&pool)
    .await?;
    let items = [f.bolt, f.slow, washer];
    let expected = [[20, 10, 0], [20, 0, 10]].map(|row| row.map(Decimal::from));
    assert_eq!(
        [true, false].map(|old| items.map(|id| needs
            .iter()
            .filter(|r| r.0 == old && r.1 == id)
            .map(|r| r.2)
            .sum::<Decimal>())),
        expected
    );
    wamn_mrp::firm_planned_order(&pool, next).await?;
    let data = start_data(&pool, &prepare(&pool, short()).await?).await?;
    let mut jobs = data.bases[0].opening.jobs.iter().collect::<Vec<_>>();
    jobs.sort_by_key(|(key, _)| *key != format!("order:{work}"));
    assert_eq!(jobs.len(), 2);
    for ((_, job), row) in jobs.into_iter().zip(expected) {
        assert_eq!(job.quantity, 10.into());
        assert_eq!(
            items.map(|id| job
                .lines
                .iter()
                .filter(|l| l.node.item_id.0 == id.to_string())
                .map(|l| l.needed)
                .sum::<Decimal>()),
            row
        );
    }
    let mut settings = short();
    settings.warm_up_days = 0;
    let run = start_run(&pool, settings.into()).await?;
    let id = run.run_id();
    run.complete(|_| {}).await?;
    // Ten covers cost 8 each. The current BOM allows 4 each for washers.
    let cost: (Decimal, Decimal, Decimal) = sqlx::query_as(
        "SELECT units, cause_material, cause_parts_cost FROM sim_item_cost
         WHERE sim_run_id=$1 AND item_id=$2",
    )
    .bind(id)
    .bind(f.pump)
    .fetch_one(&pool)
    .await?;
    assert_eq!(cost, (20.into(), 40.into(), Decimal::ZERO));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn own_parts_after_press_loss(pool: PgPool) -> TestResult {
    let (f, _, first, line) = press_and_bench(&pool, true).await?;
    let work = converted(&pool, first, "press").await?;
    // The finished press used all 10 covers and lost 2 units.
    // The bench needs 8 times 2 bolts. With 5 issued, 11 are open.
    sqlx::query("UPDATE work_order SET quantity=8,scrapped_quantity=2 WHERE id=$1")
        .bind(work)
        .execute(&pool)
        .await?;
    sqlx::query(
        "UPDATE work_order_operation SET scrapped_quantity=2,
             status_id=(SELECT id FROM work_order_operation_status WHERE code='closed')
         WHERE work_order_id=$1 AND line_number=10",
    )
    .bind(work)
    .execute(&pool)
    .await?;
    sqlx::query(
        "UPDATE work_order_operation_line
         SET consumed_quantity=CASE WHEN item_id=$1 THEN 5 ELSE 10 END",
    )
    .bind(f.bolt)
    .execute(&pool)
    .await?;
    remove_bench_input(&pool, line).await?;
    sqlx::query("UPDATE sales_order_line SET ordered_quantity=8")
        .execute(&pool)
        .await?;
    planned(&pool, f.pump, 0).await?;
    let mrp: Vec<(Uuid, Decimal)> = sqlx::query_as(
        "SELECT item_id, required_qty FROM mrp_requirement
         WHERE demand_work_order_operation_line_id IS NOT NULL
           AND mrp_run_id=(SELECT authoritative_run_id FROM mrp_planning_control)",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(mrp, [(f.bolt, 11.into())]);
    let scheduled = scheduled_inputs(&pool).await?;
    assert_eq!(
        scheduled.iter().map(|r| (r.0, r.2)).collect::<Vec<_>>(),
        mrp
    );
    let data = start_data(&pool, &prepare(&pool, short()).await?).await?;
    let job = &data.bases[0].opening.jobs[0].1;
    assert_eq!(job.step(0).open, Decimal::ZERO);
    assert_eq!(job.step(1).open, 8.into());
    assert_eq!(
        job.lines
            .iter()
            .filter(|l| !l.needed.is_zero())
            .map(|l| (l.node.item_id.0.clone(), l.operation, l.needed, l.before))
            .collect::<Vec<_>>(),
        [(f.bolt.to_string(), 1, 11.into(), 5.into())]
    );
    Ok(())
}
