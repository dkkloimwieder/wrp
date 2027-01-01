//! The two stages of a stored job and its independent factory run.
use super::*;
use sim_core::{
    engine::{Loss, RandomEvents},
    random::Trial,
    settings::Events,
};
use wamn_mrp::ops::{PostBuild, PostScrap, post_build, post_scrap};

struct Case {
    name: &'static str,
    yields: [i32; 2],
    lost: [i32; 2],
    // Bench work, bolts, promise, delivery and free units.
    expected: [i32; 5],
}
macro_rules! example {
    ($id:ident,$y:expr,$lost:expr,$want:expr) => {
        #[sqlx::test(migrations = "../../migrations")]
        async fn $id(pool: PgPool) -> TestResult {
            run(
                pool,
                Case {
                    name: stringify!($id),
                    yields: $y,
                    lost: $lost,
                    expected: $want,
                },
            )
            .await
        }
    };
}
example!(a, [80, 100], [1, 0], [9, 18, 8, 9, 1]);
example!(b, [80, 100], [2, 0], [8, 16, 8, 8, 0]);
example!(c, [80, 100], [4, 0], [6, 12, 6, 6, 0]);
example!(d, [80, 100], [0, 1], [9, 20, 8, 9, 1]);
example!(e, [80, 100], [10, 0], [0, 0, 0, 0, 0]);
example!(f, [100, 80], [0, 2], [10, 20, 8, 8, 0]);
example!(g, [100, 80], [1, 1], [9, 18, 7, 8, 0]);
// The intact ten starts require twenty bolts.
example!(h, [100, 80], [0, 3], [10, 20, 8, 7, 0]);
example!(i, [90, 90], [1, 1], [9, 18, 8, 8, 0]);
example!(j, [90, 90], [2, 1], [8, 16, 7, 7, 0]);
example!(k, [90, 90], [0, 1], [10, 20, 8, 9, 1]);
example!(l, [100, 80], [1, 0], [1, 18, 8, 8, 0]);
example!(m, [80, 100], [0, 0], [9, 18, 8, 9, 1]);
example!(f4, [90, 100], [0, 0], [100, 200, 90, 100, 10]);

async fn scrap(pool: &PgPool, factory: &Factory, id: Uuid, line: i32, n: i32) -> TestResult {
    if n > 0 {
        let operation_id = sqlx::query_scalar(
            "SELECT id FROM work_order_operation WHERE work_order_id=$1 AND line_number=$2",
        )
        .bind(id)
        .bind(line)
        .fetch_one(pool)
        .await?;
        post_scrap(
            pool,
            PostScrap {
                work_order_id: id,
                operation_id,
                quantity: n.into(),
                uom_id: factory.west.uom,
                scrapped_at: factory::mrp::snapshot_at(),
                consumptions: vec![],
            },
        )
        .await?;
    }
    Ok(())
}
async fn close(pool: &PgPool, id: Uuid, line: i32) -> TestResult {
    sqlx::query("UPDATE work_order_operation SET status_id=(SELECT id FROM work_order_operation_status WHERE code='closed') WHERE work_order_id=$1 AND line_number=$2").bind(id).bind(line).execute(pool).await?;
    Ok(())
}
fn receipt(plan: &mrp_core::PlanningSnapshot, id: &str) -> Decimal {
    plan.supplies
        .iter()
        .filter(|s| s.id.0 == id)
        .map(|s| s.remaining_qty)
        .sum()
}
fn make(plan: &mrp_core::PlanningSnapshot, item: &str) -> TestResult<Decimal> {
    Ok(mrp_core::plan(plan)?
        .planned_orders
        .iter()
        .filter(|o| o.node.item_id.0 == item)
        .map(|o| o.quantity)
        .sum())
}

pub(super) async fn schedule(
    pool: &PgPool,
    id: Uuid,
    extract: wamn_mrp::ExtractOptions,
) -> TestResult<[i32; 2]> {
    let at = extract.snapshot_at;
    let run = wamn_mrp::run(
        pool,
        &wamn_mrp::RunOptions {
            extract,
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?
    .run_id;
    let policy = &short().policies[0];
    let options = wamn_sched::ExtractOptions {
        snapshot_at: at,
        horizon_end_at: at + chrono::Duration::days(40),
        capacity_mode: sched_core::CapacityMode::Finite,
        direction: sched_core::Direction::Forward,
        material_mode: sched_core::MaterialConstraintMode::On,
        supply_links: Some(policy.supply_links),
        material_scope: policy.material_scope,
        max_days_early: policy.max_days_early,
        priority_policy: sched_core::PriorityPolicy::DueDate,
        fail_fast: true,
        mrp_run_id: Some(run),
    };
    let sid = wamn_sched::run(
        pool,
        &wamn_sched::RunOptions {
            extract: options,
            run_type: wamn_sched::RunType::Simulation,
        },
    )
    .await?
    .run_id;
    let rows=sqlx::query_as::<_,(i32,i32)>("SELECT o.line_number,o.run_s FROM sched_operation_schedule o JOIN sched_order j ON j.id=o.sched_order_id WHERE o.sched_run_id=$1 AND j.work_order_id=$2").bind(sid).bind(id).fetch_all(pool).await?;
    Ok([10, 20].map(|n| rows.iter().find(|r| r.0 == n).map_or(0, |r| r.1)))
}

pub(super) async fn progress(pool: &PgPool, id: Uuid, line: i32, qty: Decimal) -> TestResult {
    sqlx::query("WITH h AS (INSERT INTO production_execution(number,site_location_id,started_at,ended_at)
        SELECT number,site_location_id,$2::timestamptz-interval '1 hour',$2 FROM work_order WHERE id=$1 RETURNING id,started_at,ended_at)
        INSERT INTO production_execution_operation(production_execution_id,line_number,number,work_order_operation_id,work_center_id,started_at,ended_at,completed_quantity,uom_id)
        SELECT h.id,1,o.number,o.id,o.work_center_id,h.started_at,h.ended_at,$4,w.uom_id FROM h CROSS JOIN work_order_operation o JOIN work_order w ON w.id=o.work_order_id WHERE w.id=$1 AND o.line_number=$3")
        .bind(id).bind(factory::mrp::snapshot_at()).bind(line).bind(qty).execute(pool).await?;
    Ok(())
}

async fn run(pool: PgPool, case: Case) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let ordered = if case.name == "f4" { 90 } else { 8 };
    let forced = case.lost[1] > 0 && case.name != "d";
    let [work, bolts, count, stock, free] = case.expected.map(Decimal::from);
    let item = f.pump.to_string();
    sqlx::raw_sql(
        "UPDATE unit_of_measure_type SET whole_units=true;
        UPDATE item_source SET max_order_qty=NULL WHERE source_type='make';
        UPDATE sched_resource SET efficiency_factor=1;
        UPDATE bom_operation_line SET quantity_per_unit=1,component_yield_pct=100",
    )
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE bom_operation_line SET quantity_per_unit=2 WHERE item_id=$1")
        .bind(f.bolt)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE bom_operation SET setup_time=0,run_rate=3600,operation_yield_pct=CASE WHEN id=$1 THEN $2::int WHEN id=$3 THEN $4::int ELSE 100 END").bind(f.pump_bom.operation).bind(case.yields[0]).bind(f.second_operation).bind(case.yields[1]).execute(&pool).await?;
    let sale = f.west.sales_order("first").await?;
    f.west.sales_line(sale, 1, f.pump, ordered, 0, 10).await?;
    let id = converted(&pool, planned(&pool, f.pump, 1).await?[0], case.name).await?;
    let totals: (Decimal, Decimal) =
        sqlx::query_as("SELECT start_qty,quantity FROM work_order WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        totals,
        (
            if ordered == 8 {
                Decimal::TEN
            } else {
                Decimal::ONE_HUNDRED
            },
            ordered.into()
        )
    );
    for (label, part) in [("shell", f.shell), ("bolt", f.bolt), ("motor", f.motor)] {
        f.west.stock(label, part, 300).await?;
    }
    scrap(&pool, &f, id, 10, case.lost[0]).await?;
    let press = if case.name == "m" { 1 } else { 0 };
    if press == 0 {
        close(&pool, id, 10).await?;
    }
    if case.name == "d" {
        let opts = wamn_mrp::ExtractOptions::new(factory::mrp::snapshot_at());
        let db = wamn_mrp::extract(&pool, &opts).await?.snapshot;
        assert_eq!(receipt(&db, &id.to_string()), 8.into());
        assert_eq!(schedule(&pool, id, opts).await?, [0, 10]);
        let before = start_data(&pool, &prepare(&pool, short()).await?).await?;
        let (w, s, _) = replan(&before)?;
        let (num, j) = w.jobs().first_key_value().ok_or("job")?;
        assert_eq!(receipt(&s, &num.key().0), 8.into());
        assert_eq!(j.operations[1].open_units(j.expected_units(1)), 10.into());
        assert_eq!(
            j.lines
                .iter()
                .find(|l| l.node.item_id.0 == f.bolt.to_string())
                .ok_or("bolts")?
                .needed,
            20.into()
        );
    }
    if matches!(case.name, "l" | "m") {
        progress(
            &pool,
            id,
            if press == 1 { 10 } else { 20 },
            if press == 1 { 9.into() } else { 8.into() },
        )
        .await?;
    }
    if !forced {
        scrap(&pool, &f, id, 20, case.lost[1]).await?;
    }
    let mut opts = wamn_mrp::ExtractOptions::new(factory::mrp::snapshot_at());
    opts.plan_capacity = Some(true);
    let db = wamn_mrp::extract(&pool, &opts).await?.snapshot;
    let supply = receipt(&db, &id.to_string());
    let need:Decimal=db.demands.iter().filter(|d| {
        d.node.item_id.0==f.bolt.to_string() &&
        matches!(&d.enables_supply,Some(mrp_core::EnabledSupply::WorkOrder(key)) if key.0==id.to_string())
    }).map(|d|d.quantity).sum();
    let load: Vec<_> = db
        .capacity
        .as_ref()
        .ok_or("capacity")?
        .existing_orders
        .iter()
        .filter(|o| o.id.0.ends_with(&id.to_string()))
        .flat_map(|o| o.operations.iter().map(|r| r.remaining_s))
        .collect();
    let scheduled = schedule(&pool, id, opts.clone()).await?;
    println!(
        "{} db {load:?} need {need} count {supply} scheduled {scheduled:?}",
        case.name
    );
    if free > Decimal::ZERO {
        f.west.sales_line(sale, 2, f.pump, free, 0, 15).await?;
    }
    let data = start_data(&pool, &prepare(&pool, short()).await?).await?;
    let (world, first, _) = replan(&data)?;
    if case.name == "e" {
        assert!(world.jobs().is_empty());
        let sale = &world.sales()[0].order;
        assert_eq!(world.stock().balance(&sale.node).usable(), stock);
        assert_eq!(sale.quantity, Decimal::from(8));
        assert!(first.supplies.iter().all(|s| s.node.item_id.0 != item));
        assert!(
            first
                .demands
                .iter()
                .all(|d| d.node.item_id.0 != f.bolt.to_string())
        );
        assert_eq!(
            (make(&db, &item)?, make(&first, &item)?),
            (8.into(), 8.into())
        );
        assert_eq!((supply, need, scheduled), (count, bolts, [0, 0]));
        assert!(load.is_empty());
        return Ok(());
    }
    let (num, job) = world.jobs().first_key_value().ok_or("job")?;
    let forecast = receipt(&first, &num.key().0);
    let units: Vec<_> = job
        .operations
        .iter()
        .enumerate()
        .map(|(n, o)| o.open_units(job.expected_units(n)))
        .collect();
    let inputs = data.inputs(&data.cases[0])?;
    let factory = data.factory_of(&data.cases[0]);
    let policy = &data.settings.policies[0];
    let watch = Watch::default();
    let mut planner = PolicyPlanner::new(
        factory,
        &inputs,
        &data.cases[0].horizons,
        Some(11),
        policy,
        &watch,
    )?;
    let events =
        RandomEvents::new(Trial { seed: 1, number: 1 }, &Events::default())?.with_losses(vec![
            Loss {
                item: factory.names.items[&job.node.item_id].clone(),
                site: factory.names.sites[&job.node.site_location_id].clone(),
                job: job.count,
                operation: 1,
                units: case.lost[1].into(),
            },
        ]);
    let start = data.settings.start_date;
    let end = start + chrono::Duration::days(7);
    let trial = TrialPlan {
        scope: policy.material_scope,
        release: &ReleaseRule::new(policy, &inputs.snapshot),
        replan_dates: &[start],
        schedule_dates: &[],
        counted_from: start,
        end_date: end,
        last_date: end,
        events: forced.then_some(&events),
        short_production: policy.effective_short_production(),
    };
    let mut log = Receipts::default();
    let ended = simulate(
        &factory.factory(),
        &trial,
        World::new(inputs.opening.clone())?,
        &mut planner,
        &mut log,
    )?;
    let (delivered, done) = log.jobs.get(num).ok_or("unfinished")?;
    let loss = done.operations[1].scrapped;
    println!("{} press loss {}", case.name, done.operations[0].scrapped);
    let used = log.parts[num][&f.bolt.to_string()];
    let balance = ended.world.stock().balance(&job.node).usable();
    println!(
        "{} factory {units:?} bolts {used} count {forecast} lost {loss} delivery {delivered} balance {balance}",
        case.name
    );
    assert_eq!((balance - Decimal::from(ordered)).max(Decimal::ZERO), free);
    let mut final_count = None;
    if forced {
        scrap(&pool, &f, id, 20, case.lost[1]).await?;
        close(&pool, id, 20).await?;
        let after = wamn_mrp::extract(&pool, &opts).await?.snapshot;
        let n = receipt(&after, &id.to_string());
        final_count = Some(n);
        post_build(
            &pool,
            PostBuild {
                work_order_id: id,
                completed_quantity: stock,
                uom_id: f.west.uom,
                location_id: f.west.site.bin,
                completed_at: factory::mrp::snapshot_at(),
                consumptions: vec![],
            },
        )
        .await?;
        let inventory: Decimal =
            sqlx::query_scalar("SELECT sum(quantity) FROM inventory WHERE item_id=$1")
                .bind(f.pump)
                .fetch_one(&pool)
                .await?;
        println!("{} before receipt {n} inventory {inventory}", case.name);
        assert_eq!(inventory, stock);
    }
    if free > Decimal::ZERO {
        let next = planner.plan(end, SchedTime(7 * 86400), &ended.world)?;
        let demand: Decimal = next
            .needs
            .iter()
            .filter(|r| r.node.item_id.0 == item)
            .map(|r| r.quantity)
            .sum();
        assert_eq!(demand, Decimal::from(ordered) + free);
        let second = next
            .needs
            .iter()
            .find(|r| r.node.item_id.0 == item && r.need_date == start + chrono::Duration::days(15))
            .ok_or("second sale")?;
        let assigned: Decimal = next
            .pegs
            .iter()
            .filter(|p| p.need == second.key && p.supply == sim_core::ids::PegSupply::Stock)
            .map(|p| p.quantity)
            .sum();
        assert_eq!(assigned, free);
        assert!(!next.lots.iter().any(|o| o.node.item_id.0 == item));
    }
    assert_eq!((supply, forecast, need, used), (count, count, bolts, bolts));
    assert_eq!(
        (*delivered, balance, loss),
        (
            stock,
            stock,
            if case.name == "l" {
                Decimal::ONE
            } else if forced {
                case.lost[1].into()
            } else {
                Decimal::ZERO
            }
        )
    );
    assert_eq!(
        (load, scheduled, units),
        (
            [i64::from(press), i64::try_from(work)?]
                .into_iter()
                .filter(|x| *x > 0)
                .collect(),
            [press, i32::try_from(work)?],
            vec![Decimal::from(press), work]
        ),
        "MRP seconds, schedule seconds and factory units"
    );
    assert_eq!(done.operations[0].scrapped, Decimal::from(press));
    if let Some(n) = final_count {
        assert_eq!(n, if case.name == "k" { 8.into() } else { stock });
    }
    Ok(())
}

pub(crate) async fn part_case(pool: &PgPool, n: i32, expected: i32) -> TestResult {
    let f = Factory::new(pool, "UTC").await?;
    sqlx::raw_sql(
        "UPDATE item_source SET max_order_qty=NULL WHERE source_type='make';
       UPDATE bom_operation_line SET quantity_per_unit=1,component_yield_pct=100;
       UPDATE bom_operation SET setup_time=0,run_rate=3600,operation_yield_pct=100;
       UPDATE unit_of_measure_type SET whole_units=true;
       UPDATE sched_resource SET efficiency_factor=1",
    )
    .execute(pool)
    .await?;
    let sale = f.west.sales_order("one").await?;
    f.west.sales_line(sale, 1, f.pump, n, 0, 10).await?;
    let id = converted(pool, planned(pool, f.pump, 1).await?[0], "job").await?;
    for (label, item) in [("shell", f.shell), ("motor", f.motor), ("bolt", f.bolt)] {
        f.west.stock(label, item, 200).await?;
    }
    let work = match n {
        4 => {
            sqlx::query("UPDATE work_order_operation_line SET expected_quantity=2,quantity_per_unit=0.3,ratio_numerator=NULL,ratio_denominator=NULL WHERE item_id=$1").bind(f.motor).execute(pool).await?;
            scrap(pool, &f, id, 10, 1).await?;
            close(pool, id, 10).await?;
            [0, 3]
        }
        100 => {
            sqlx::query("UPDATE work_order_operation SET quantity=80")
                .execute(pool)
                .await?;
            [80, 80]
        }
        10 => {
            sqlx::query(
                "UPDATE work_order_operation_line SET expected_quantity=0 WHERE item_id=$1",
            )
            .bind(f.motor)
            .execute(pool)
            .await?;
            [10, 10]
        }
        _ => unreachable!(),
    };
    let mut extract = wamn_mrp::ExtractOptions::new(factory::mrp::snapshot_at());
    extract.plan_capacity = Some(true);
    let db = wamn_mrp::extract(pool, &extract).await?.snapshot;
    let load: Vec<_> = db
        .capacity
        .as_ref()
        .ok_or("capacity")?
        .existing_orders
        .iter()
        .filter(|o| o.id.0.ends_with(&id.to_string()))
        .flat_map(|o| o.operations.iter().map(|r| r.remaining_s))
        .collect();
    let need: Decimal = db
        .demands
        .iter()
        .filter(|d| d.node.item_id.0 == f.motor.to_string())
        .map(|d| d.quantity)
        .sum();
    let scheduled = schedule(pool, id, extract).await?;
    let data = start_data(pool, &prepare(pool, short()).await?).await?;
    let (world, first, _) = replan(&data)?;
    let (num, job) = world.jobs().first_key_value().ok_or("job")?;
    let log = finish(&data)?;
    let used = log.parts[num]
        .get(&f.motor.to_string())
        .copied()
        .unwrap_or_default();
    let units: Vec<_> = job
        .operations
        .iter()
        .enumerate()
        .map(|(i, o)| o.open_units(job.expected_units(i)))
        .collect();
    let good = if n == 4 { 3 } else { n };
    assert_eq!(receipt(&db, &id.to_string()), Decimal::from(good));
    assert_eq!(receipt(&first, &num.key().0), Decimal::from(good));
    assert_eq!(log.jobs[num].0, Decimal::from(good));
    assert_eq!(
        load,
        work.into_iter()
            .filter(|n| *n > 0)
            .map(i64::from)
            .collect::<Vec<_>>()
    );
    assert_eq!(scheduled, work);
    assert_eq!(units, work.map(Decimal::from));
    assert_eq!((need, used), (expected.into(), expected.into()));
    Ok(())
}

// Reuse the same converted order for independent snapshots. At each press
// loss take one reading before work and three with partial execution.
// Only the report interprets the ambiguous states.
#[sqlx::test(migrations = "../../migrations")]
async fn running_balances(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    sqlx::raw_sql(
        "UPDATE unit_of_measure_type SET whole_units=true;
        UPDATE item_source SET max_order_qty=NULL WHERE source_type='make';
        UPDATE bom_operation_line SET component_yield_pct=100,quantity_per_unit=1;
        UPDATE bom_operation SET operation_yield_pct=CASE WHEN line_number=10 AND bom_revision_id IN (SELECT s.bom_revision_id FROM item_source s JOIN item i ON i.id=s.item_id WHERE i.number='test-pump') THEN 80 ELSE 100 END",
    )
    .execute(&pool)
    .await?;
    let sale = f.west.sales_order("matrix").await?;
    f.west.sales_line(sale, 1, f.pump, 8, 0, 10).await?;
    let id = converted(&pool, planned(&pool, f.pump, 1).await?[0], "matrix").await?;
    close(&pool, id, 10).await?;
    let at = factory::mrp::snapshot_at();
    let opts = wamn_mrp::ExtractOptions::new(at);
    let status: i32 = sqlx::query_scalar("SELECT status_id FROM work_order WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    sqlx::query("WITH h AS (INSERT INTO production_execution(number,site_location_id,started_at)
        SELECT 'bench',site_location_id,$2 FROM work_order WHERE id=$1 RETURNING id,started_at)
        INSERT INTO production_execution_operation(production_execution_id,line_number,number,work_order_operation_id,work_center_id,started_at,completed_quantity,uom_id)
        SELECT h.id,1,'bench',o.id,o.work_center_id,h.started_at,0,w.uom_id FROM h CROSS JOIN work_order_operation o JOIN work_order w ON w.id=o.work_order_id WHERE w.id=$1 AND o.line_number=20")
        .bind(id).bind(at).execute(&pool).await?;
    for (press, bench) in [(80, 100), (100, 80), (90, 90)] {
        for p in 0..=10 {
            let left = 10 - p;
            let mut readings = Vec::new();
            for (done, b) in [(0, 0), (left / 2, 0), (left / 2, 1), (left / 2, 2)] {
                if b > left {
                    continue;
                }
                sqlx::query("UPDATE work_order SET quantity=least(8,10-$2::int),scrapped_quantity=$2::int,
                    status_id=CASE WHEN $2=10 THEN (SELECT id FROM work_order_status WHERE code='closed') ELSE $3 END WHERE id=$1")
                    .bind(id).bind(p+b).bind(status).execute(&pool).await?;
                sqlx::query("UPDATE work_order_operation SET operation_yield_pct=CASE WHEN line_number=10 THEN $2::int ELSE $3::int END,
                    scrapped_quantity=CASE WHEN line_number=10 THEN $4::int ELSE $5::int END WHERE work_order_id=$1")
                    .bind(id).bind(press).bind(bench).bind(p).bind(b).execute(&pool).await?;
                sqlx::query("UPDATE production_execution_operation SET completed_quantity=$1::int")
                    .bind(done)
                    .execute(&pool)
                    .await?;
                let plan = wamn_mrp::extract(&pool, &opts).await?.snapshot;
                let n = receipt(&plan, &id.to_string());
                readings.push(i32::try_from(n)?);
            }
            println!("matrix {press} {bench} {p} {readings:?}");
            assert_eq!(readings[0], 8.min(left * bench / 100));
        }
    }
    Ok(())
}

// Matched whole component and case conversions from the baseline comparison.
#[sqlx::test(migrations = "../../migrations")]
async fn ordinary_conversions(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    sqlx::raw_sql(
        "UPDATE item_source SET max_order_qty=NULL WHERE source_type='make';
        UPDATE bom_operation_line SET quantity_per_unit=1,component_yield_pct=100;
        UPDATE unit_of_measure_type SET whole_units=true;
        UPDATE bom_operation SET operation_yield_pct=100,run_rate=1,setup_time=0",
    )
    .execute(&pool)
    .await?;
    let sale = f.west.sales_order("first").await?;
    f.west.sales_line(sale, 1, f.pump, 4, 0, 10).await?;
    let id = converted(&pool, planned(&pool, f.pump, 1).await?[0], "base").await?;
    let motor = f.motor;
    let case_unit = f.west.case;
    sqlx::query("UPDATE work_order_operation_line SET ratio_numerator=NULL,ratio_denominator=NULL WHERE item_id=$1").bind(motor).execute(&pool).await?;
    use rand::{RngExt, SeedableRng, rngs::StdRng};
    let mut rng = StdRng::seed_from_u64(4107);
    let at = factory::mrp::snapshot_at();
    let policy = &short().policies[0];
    let opts = wamn_sched::ExtractOptions {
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
    for k in 0..40 {
        let n: i32 = rng.random_range(4..=100);
        let lost: i32 = rng.random_range(0..n);
        let rate: i32 = rng.random_range(1..=10);
        let total = if k % 2 == 0 {
            (n * rate + 9) / 10
        } else {
            n + 2
        };
        sqlx::query("UPDATE work_order SET start_qty=$1::int,quantity=$1::int-$2::int,scrapped_quantity=$2::int").bind(n).bind(lost).execute(&pool).await?;
        sqlx::query("UPDATE work_order_operation SET quantity=NULL,run_rate=1,uom_id=$1,scrapped_quantity=CASE WHEN line_number=10 THEN $2::int ELSE 0 END").bind(case_unit).bind(lost).execute(&pool).await?;
        sqlx::query("UPDATE work_order_operation_line SET expected_quantity=$1::int,quantity_per_unit=$2::int*0.1 WHERE item_id=$3").bind(total).bind(rate).bind(motor).execute(&pool).await?;
        let db = wamn_mrp::extract(&pool, &wamn_mrp::ExtractOptions::new(at))
            .await?
            .snapshot;
        let need: Decimal = db
            .demands
            .iter()
            .filter(|d| d.node.item_id.0 == motor.to_string())
            .map(|d| d.quantity)
            .sum();
        let good: Decimal = db
            .supplies
            .iter()
            .filter(|s| s.id.0 == id.to_string())
            .map(|s| s.remaining_qty)
            .sum();
        let sch = wamn_sched::extract(&pool, &opts).await?.snapshot;
        let time = sched_core::run_s("test", &sch.orders[0].operations[1], Decimal::ONE)?;
        println!("probe {k} {n} {lost} {rate} {need} {good} {time}");
        let want = if k % 2 == 0 {
            ((n - lost) * rate + 9) / 10
        } else {
            ((n - lost) * total + n - 1) / n
        };
        assert_eq!(good, Decimal::from(n - lost));
        assert_eq!(need, Decimal::from(want));
        assert_eq!(time, u64::try_from((n - lost) * 300)?);
    }
    Ok(())
}
