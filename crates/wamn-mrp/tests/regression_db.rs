//! Section 5 regressions across operational transactions and published plans.

mod common;

use std::fs::File;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::NaiveDate;
use common::allocation::{Demand, Supply};
use common::planning::{LotLimits, Policy};
use common::{Fixture, at, snapshot_at};
use mrp_core::fixture::{NormalizedResult, day, normalize};
use mrp_core::{
    ActionTarget, ActionType, DemandRef, EnabledSupply, ExtKey, PeggingType, PlanningResult,
    PlanningSnapshot, PoolNodeKey, ReqId, SupplyRef, SupplyType, TriggerType, qty,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wamn_mrp::ops::{Consumption, PostBuild, ReceivePoLine, post_build, receive_po_line};
use wamn_mrp::persist::load_run;
use wamn_mrp::test_util::{PublishOutcome, admit, extract_for_run, persist, publish};
use wamn_mrp::{
    ExtractOptions, RunOptions, RunStatus, RunType, convert_firm_planned_order, firm_planned_order,
    run, snapshot_file,
};

fn options() -> RunOptions {
    RunOptions {
        run_type: RunType::Authoritative,
        extract: ExtractOptions::new(snapshot_at()),
        snapshot_uri: None,
    }
}

struct Published {
    id: Uuid,
    snapshot: PlanningSnapshot,
    result: PlanningResult,
}

// Inspect the exact inputs of the published run alongside its durable output.
async fn published(pool: &PgPool) -> Result<Published> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("snapshot.json");
    let mut opts = options();
    opts.snapshot_uri = Some(path.to_str().context("non-UTF-8 snapshot path")?.to_owned());
    let outcome = run(pool, &opts).await?;
    assert_eq!(outcome.status, RunStatus::Published);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    Ok(Published {
        id: outcome.run_id,
        snapshot: snapshot_file::read(File::open(path)?)?.snapshot,
        result: load_run(pool, outcome.run_id).await?,
    })
}

async fn planned_order(pool: &PgPool, run_id: Uuid, item: Uuid) -> Result<Uuid> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND item_id = $2",
    )
    .bind(run_id)
    .bind(item)
    .fetch_all(pool)
    .await?;
    assert_eq!(ids.len(), 1);
    Ok(ids[0])
}

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

fn external(supply_type: SupplyType, id: Uuid) -> SupplyRef {
    SupplyRef::External {
        supply_type,
        id: key(id),
    }
}

type ExpectedPeg = (SupplyRef, i32, Option<Uuid>);

fn check_sale(result: &PlanningResult, sale: Uuid, expected: &[ExpectedPeg]) -> Result<()> {
    let req = result
        .requirement(&DemandRef::SalesOrderLine(key(sale)))
        .context("expected one sales requirement")?;
    check_pegs(result, req.id, expected);
    Ok(())
}

fn check_pegs(result: &PlanningResult, requirement: ReqId, expected: &[ExpectedPeg]) {
    let pegs: Vec<_> = result.pegs(requirement).collect();
    assert_eq!(pegs.len(), expected.len(), "peg count for {requirement:?}");
    for (supply, qty, lock) in expected {
        let pegging_type = if lock.is_some() {
            PeggingType::Hard
        } else {
            PeggingType::Soft
        };
        assert!(
            pegs.iter().any(|p| &p.supply == supply
                && p.pegged_qty == Decimal::from(*qty)
                && p.pegging_type == pegging_type
                && p.allocation_line_id == lock.map(key)),
            "expected {supply:?} x {qty} with lock {lock:?}, got {pegs:?}"
        );
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn f9_retained_jobs_load_each_level_but_skip_later_and_unrelated_jobs(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let (motor, input) = retained_motor(&f).await?;
    let gear = f.item("gear").await?;
    let steel = f.item("steel").await?;
    for item in [motor, gear, steel] {
        f.buy(item, 0).await?;
    }
    let job = f.work_order("motor", motor, 1, 0, 2, 2).await?;
    let gear_input = f.work_order_input(job, 1, gear, 1, 0, 0).await?;
    let upstream = f.work_order("gear", gear, 1, 0, 2, 2).await?;
    let steel_input = f.work_order_input(upstream, 1, steel, 1, 0, 0).await?;
    let po = f
        .purchase_line(f.purchase_order("steel").await?, 1, steel, 1, 0, 2)
        .await?;
    let other = f.item("other").await?;
    f.buy(other, 0).await?;
    for (label, item, date) in [("late", motor, 3), ("unrelated", other, 2)] {
        let skipped = f.work_order(label, item, 1, 0, 2, date).await?;
        f.work_order_input(skipped, 1, steel, 1, 0, 0).await?;
    }
    let plan = load_run(&pool, motor_run(&pool, 1).await?).await?;
    assert!(plan.planned_orders.is_empty());
    assert_eq!(plan.requirements.len(), 4);
    for (need, supply) in [
        (input, external(SupplyType::WorkOrder, job.id)),
        (
            DemandRef::WorkOrderOperationLine(key(gear_input)),
            external(SupplyType::WorkOrder, upstream.id),
        ),
        (
            DemandRef::WorkOrderOperationLine(key(steel_input)),
            external(SupplyType::PurchaseOrderLine, po),
        ),
    ] {
        let row = plan.requirement(&need).context("missing retained input")?;
        check_pegs(&plan, row.id, &[(supply, 1, None)]);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn f9_planned_descendant_cannot_use_a_job_with_omitted_inputs(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let (motor, _) = retained_motor(&f).await?;
    let gear = f.item("gear").await?;
    let steel = f.item("steel").await?;
    let bom = f.bom("motor", motor).await?;
    f.component(bom, 1, gear, 1, 0).await?;
    f.make(motor, bom, 0).await?;
    f.buy(gear, 0).await?;
    f.buy(steel, 0).await?;
    let job = f.work_order("gear", gear, 1, 0, 2, 2).await?;
    let omitted = f.work_order_input(job, 1, steel, 1, 0, 0).await?;
    let plan = load_run(&pool, motor_run(&pool, 1).await?).await?;
    assert!(
        plan.requirement(&DemandRef::WorkOrderOperationLine(key(omitted)))
            .is_none()
    );
    assert_eq!(plan.planned_orders_for_item(&key(gear)).count(), 1);
    assert!(
        !plan
            .peggings
            .iter()
            .any(|p| p.supply == external(SupplyType::WorkOrder, job.id))
    );
    Ok(())
}

// A D1 sale reserves the pump. Its D2 motor input survives the D1 cutoff.
async fn retained_motor(f: &Fixture) -> Result<(Uuid, DemandRef)> {
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    f.buy(pump, 0).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, pump, 1, 0, 1)
        .await?;
    let job = f.work_order("pump", pump, 1, 0, 2, 3).await?;
    let input = f.work_order_input(job, 1, motor, 1, 0, 0).await?;
    f.lock(
        f.allocation("lock").await?,
        1,
        pump,
        Supply::Work(job.id),
        Demand::Sales(sale, None),
        1,
    )
    .await?;
    Ok((motor, DemandRef::WorkOrderOperationLine(key(input))))
}

async fn motor_run(pool: &PgPool, days: u32) -> Result<Uuid> {
    let mut opts = options();
    opts.extract.display_horizon_days = days;
    let outcome = run(pool, &opts).await?;
    assert_eq!(outcome.status, RunStatus::Published);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    let cutoff: NaiveDate =
        sqlx::query_scalar("SELECT calc_horizon_date FROM mrp_run WHERE id = $1")
            .bind(outcome.run_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(cutoff, day(i32::try_from(days)?));
    Ok(outcome.run_id)
}

// R4. Compare every stage with a horizon that includes the D3 pump completion.
async fn motor_plans(pool: &PgPool) -> Result<[PlanningResult; 2]> {
    let short = load_run(pool, motor_run(pool, 1).await?).await?;
    let long = load_run(pool, motor_run(pool, 5).await?).await?;
    Ok([short, long])
}

fn check_motor_plans(
    plans: &[PlanningResult; 2],
    input: &DemandRef,
    supply: SupplyRef,
    date: Option<NaiveDate>,
) -> Result<()> {
    assert_eq!(
        plans.each_ref().map(|p| p.planned_orders.len()),
        [0, 0],
        "planned orders at D1 and D5 cutoffs for {supply:?}"
    );
    for plan in plans {
        let row = plan.requirement(input).context("missing motor input")?;
        check_pegs(plan, row.id, &[(supply.clone(), 1, None)]);
        assert_eq!(row.projected_coverage_date, date);
        assert_eq!(
            row.covered_on_time_qty,
            if date.is_some() {
                Decimal::ONE
            } else {
                Decimal::ZERO
            }
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn f9_r1_retained_motor_uses_frozen_and_converted_make(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let (motor, input) = retained_motor(&f).await?;
    let gear = f.item("gear").await?;
    let bom = f.bom("motor", motor).await?;
    f.component(bom, 1, gear, 1, 0).await?;
    f.make(motor, bom, 0).await?;
    f.buy(gear, 0).await?;
    let po = f
        .purchase_line(f.purchase_order("gear").await?, 1, gear, 1, 0, 2)
        .await?;
    let lot = planned_order(&pool, motor_run(&pool, 1).await?, motor).await?;
    let firm = firm_planned_order(&pool, lot).await?;
    assert_eq!(firm.receipt_date, day(2));
    let firmed = motor_plans(&pool).await?;
    let job = convert_firm_planned_order(&pool, firm.id).await?;
    let converted = motor_plans(&pool).await?;
    for (plans, supply, parent) in [
        (
            firmed,
            external(SupplyType::FirmPlannedOrder, firm.id),
            EnabledSupply::FirmPlannedOrder(key(firm.id)),
        ),
        (
            converted,
            external(SupplyType::WorkOrder, job.order_id),
            EnabledSupply::WorkOrder(key(job.order_id)),
        ),
    ] {
        check_motor_plans(&plans, &input, supply, Some(day(2)))?;
        for plan in plans {
            let line = plan
                .requirements
                .iter()
                .find(|r| r.enables_supply.as_ref() == Some(&parent))
                .context("missing gear input")?;
            assert_eq!(line.node.item_id, key(gear));
            assert_eq!(line.need_date, day(2));
            check_pegs(
                &plan,
                line.id,
                &[(external(SupplyType::PurchaseOrderLine, po), 1, None)],
            );
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn f9_r2_retained_motor_uses_open_job_and_propagates_missing_gear(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let (motor, input) = retained_motor(&f).await?;
    f.buy(motor, 0).await?;
    let job = f.work_order("motor", motor, 1, 0, 1, 2).await?;
    let ready = motor_plans(&pool).await?;
    let gear = f.item("gear").await?;
    sqlx::query("UPDATE item_planning_policy SET planning_method = 'none' WHERE item_id = $1")
        .bind(gear)
        .execute(&pool)
        .await?;
    f.work_order_input(job, 1, gear, 1, 0, 0).await?;
    let blocked = motor_plans(&pool).await?;
    let supply = external(SupplyType::WorkOrder, job.id);
    check_motor_plans(&ready, &input, supply.clone(), Some(day(2)))?;
    check_motor_plans(&blocked, &input, supply, None)
}

async fn firm_motor_transfer(pool: &PgPool) -> Result<(DemandRef, Uuid, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let (motor, input) = retained_motor(&f).await?;
    let mut origin = f.clone();
    origin.site = f.site("origin", f.site.subsidiary, 127).await?;
    origin.policy(motor, Policy::default()).await?;
    origin.buy(motor, 0).await?;
    origin.stock("motor", motor, 1).await?;
    f.transfer(motor, origin.site.id, 0).await?;
    let lot = planned_order(pool, motor_run(pool, 1).await?, motor).await?;
    let firm = firm_planned_order(pool, lot).await?;
    Ok((input, firm.id, origin.site.id))
}

#[sqlx::test(migrations = "../../migrations")]
async fn f9_firm_planned_transfer_order_without_dispatch_cannot_cover_retained_need(
    pool: PgPool,
) -> Result<()> {
    let (input, firm, _) = firm_motor_transfer(&pool).await?;
    sqlx::query("DELETE FROM mrp_firm_planned_order_line WHERE firm_planned_order_id = $1")
        .bind(firm)
        .execute(&pool)
        .await?;
    let plan = load_run(&pool, motor_run(&pool, 1).await?).await?;
    let row = plan.requirement(&input).context("missing motor input")?;
    assert_eq!(plan.planned_orders.len(), 1);
    check_pegs(
        &plan,
        row.id,
        &[(SupplyRef::Planned(plan.planned_orders[0].id), 1, None)],
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn f9_r3_retained_motor_uses_transfer_and_its_dispatch(pool: PgPool) -> Result<()> {
    let (input, firm, origin) = firm_motor_transfer(&pool).await?;
    let firmed = motor_plans(&pool).await?;
    let transfer = convert_firm_planned_order(&pool, firm).await?;
    let line =
        sqlx::query_scalar("SELECT id FROM transfer_order_line WHERE transfer_order_id = $1")
            .bind(transfer.order_id)
            .fetch_one(&pool)
            .await?;
    let existing = motor_plans(&pool).await?;
    for (plans, supply, parent) in [
        (
            firmed,
            external(SupplyType::FirmPlannedOrder, firm),
            EnabledSupply::FirmPlannedOrder(key(firm)),
        ),
        (
            existing,
            external(SupplyType::TransferAwaitingDispatch, line),
            EnabledSupply::TransferAwaitingDispatch(key(line)),
        ),
    ] {
        check_motor_plans(&plans, &input, supply, Some(day(2)))?;
        for plan in plans {
            let dispatch = plan
                .requirements
                .iter()
                .find(|r| r.enables_supply.as_ref() == Some(&parent))
                .context("missing origin demand")?;
            assert_eq!(dispatch.node.site_location_id, key(origin));
            assert_eq!(dispatch.need_date, day(2));
            check_pegs(
                &plan,
                dispatch.id,
                &[(
                    SupplyRef::AggregatedInventory(dispatch.node.clone()),
                    1,
                    None,
                )],
            );
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn f9_r5_only_the_pool_with_retained_needs_loads_future_inputs(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let made = f.item("made").await?;
    let part = f.item("part").await?;
    let bom = f.bom("made", made).await?;
    f.component(bom, 1, part, 1, 0).await?;
    f.make(made, bom, 0).await?;
    f.buy(part, 0).await?;
    let moved = f.item("moved").await?;
    let mut origin = f.clone();
    origin.site = f.site("origin", f.site.subsidiary, 127).await?;
    origin.policy(moved, Policy::default()).await?;
    origin.buy(moved, 0).await?;
    origin.stock("moved", moved, 1).await?;
    f.transfer(moved, origin.site.id, 0).await?;

    // Firm two D2 orders for the common pool while both sales are in scope.
    let sales = f.sales_order("common").await?;
    f.sales_line(sales, 1, made, 1, 0, 2).await?;
    f.sales_line(sales, 2, moved, 1, 0, 2).await?;
    let run_id = motor_run(&pool, 5).await?;
    let work = firm_planned_order(&pool, planned_order(&pool, run_id, made).await?).await?;
    let transfer = firm_planned_order(&pool, planned_order(&pool, run_id, moved).await?).await?;

    // The same items and dates have retained needs only in the project pool.
    let mut project = f.clone();
    project.demand_pool = f.project_pool("project").await?;
    let pump = project.item("pump").await?;
    project.buy(pump, 0).await?;
    let sale = project
        .sales_line(project.sales_order("sale").await?, 1, pump, 1, 0, 1)
        .await?;
    let job = project.work_order("pump", pump, 1, 0, 2, 3).await?;
    project.work_order_input(job, 1, made, 1, 0, 0).await?;
    project.work_order_input(job, 2, moved, 1, 0, 0).await?;
    project
        .lock(
            project.allocation("lock").await?,
            1,
            pump,
            Supply::Work(job.id),
            Demand::Sales(sale, None),
            1,
        )
        .await?;

    let project_job = EnabledSupply::WorkOrder(key(job.id));
    check_unretained_orders(
        &pool,
        &project_job,
        [
            EnabledSupply::FirmPlannedOrder(key(work.id)),
            EnabledSupply::FirmPlannedOrder(key(transfer.id)),
        ],
    )
    .await?;

    let job = convert_firm_planned_order(&pool, work.id).await?;
    let order = convert_firm_planned_order(&pool, transfer.id).await?;
    let line =
        sqlx::query_scalar("SELECT id FROM transfer_order_line WHERE transfer_order_id = $1")
            .bind(order.order_id)
            .fetch_one(&pool)
            .await?;
    check_unretained_orders(
        &pool,
        &project_job,
        [
            EnabledSupply::WorkOrder(key(job.order_id)),
            EnabledSupply::TransferAwaitingDispatch(key(line)),
        ],
    )
    .await
}

async fn check_unretained_orders(
    pool: &PgPool,
    project_job: &EnabledSupply,
    expected: [EnabledSupply; 2],
) -> Result<()> {
    let mut opts = options().extract;
    opts.display_horizon_days = 1;
    let short = wamn_mrp::extract(pool, &opts).await?.snapshot;
    assert_eq!(short.calc_horizon_date, day(1));
    assert!(short.retained_orders.contains(project_job));
    assert_eq!(
        short
            .demands
            .iter()
            .filter(|d| d.enables_supply.as_ref() == Some(project_job) && d.need_date == day(2))
            .count(),
        2
    );
    opts.display_horizon_days = 5;
    let long = wamn_mrp::extract(pool, &opts).await?.snapshot;
    for order in expected {
        let receipt = short
            .supplies
            .iter()
            .find(|s| s.dependent_order().as_ref() == Some(&order))
            .context("missing future receipt")?;
        assert_eq!(receipt.available_date, Some(day(2)));
        assert_eq!(receipt.node.demand_pool_id, short.common_pool_id);
        assert!(!short.retained_orders.contains(&order), "{order:?}");
        let inputs = |s: &PlanningSnapshot| {
            s.demands
                .iter()
                .filter(|d| d.enables_supply.as_ref() == Some(&order))
                .map(|d| d.need_date)
                .collect::<Vec<_>>()
        };
        assert_eq!(inputs(&long), [day(2)], "{order:?}");
        assert!(inputs(&short).is_empty(), "{order:?}");
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn future_job_reserved_for_a_current_sale_exposes_its_missing_input(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    f.buy(pump, 0).await?;
    let motor = f.item("motor").await?;
    sqlx::query("UPDATE item_planning_policy SET planning_method = 'none' WHERE item_id = $1")
        .bind(motor)
        .execute(&pool)
        .await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, pump, 1, 0, 1)
        .await?;
    let job = f.work_order("job", pump, 1, 0, 2, 3).await?;
    let input = f.work_order_input(job, 1, motor, 1, 0, 0).await?;
    let lock = f
        .lock(
            f.allocation("lock").await?,
            1,
            pump,
            Supply::Work(job.id),
            Demand::Sales(sale, None),
            1,
        )
        .await?;

    let mut opts = options();
    opts.extract.display_horizon_days = 1;
    let outcome = run(&pool, &opts).await?;
    assert_eq!(outcome.status, RunStatus::Published);
    let cutoff: NaiveDate =
        sqlx::query_scalar("SELECT calc_horizon_date FROM mrp_run WHERE id = $1")
            .bind(outcome.run_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(cutoff, day(1));
    let result = load_run(&pool, outcome.run_id).await?;
    check_sale(
        &result,
        sale,
        &[(external(SupplyType::WorkOrder, job.id), 1, Some(lock))],
    )?;
    let customer = result
        .requirement(&DemandRef::SalesOrderLine(key(sale)))
        .context("missing sale")?;
    let component = result.requirement(&DemandRef::WorkOrderOperationLine(key(input)));
    assert_eq!(
        (
            component.map(|r| r.uncovered_qty),
            customer.projected_coverage_date
        ),
        (Some(Decimal::ONE), None)
    );
    let component = component.context("missing motor requirement")?;
    assert_eq!(component.need_date, day(2));
    assert_eq!(component.required_qty, Decimal::ONE);
    assert_eq!(customer.uncovered_qty, Decimal::ONE);
    assert!(customer.at_risk);

    // With automatic buying enabled, firm the D2 motor purchase and regenerate.
    sqlx::query("UPDATE item_planning_policy SET planning_method = 'mrp' WHERE item_id = $1")
        .bind(motor)
        .execute(&pool)
        .await?;
    f.buy(motor, 0).await?;
    let first = run(&pool, &opts).await?;
    let lot = planned_order(&pool, first.run_id, motor).await?;
    let firm = firm_planned_order(&pool, lot).await?;
    assert_eq!(firm.quantity, Decimal::ONE);
    assert_eq!(firm.receipt_date, day(2));
    let firmed = load_run(&pool, run(&pool, &opts).await?.run_id).await?;

    // The same D2 receipt on an open PO must also cover the job at either cutoff.
    let po = convert_firm_planned_order(&pool, firm.id).await?;
    let line =
        sqlx::query_scalar("SELECT id FROM purchase_order_line WHERE purchase_order_id = $1")
            .bind(po.order_id)
            .fetch_one(&pool)
            .await?;
    let existing = load_run(&pool, run(&pool, &opts).await?.run_id).await?;
    let mut longer = options();
    longer.extract.display_horizon_days = 3;
    let control = load_run(&pool, run(&pool, &longer).await?.run_id).await?;
    assert_eq!(
        [&firmed, &existing, &control].map(|plan| plan.planned_orders.len()),
        [0, 0, 0],
        "additional purchases at cutoff D1 (firm planned order), D1 (open PO) and D3 (control)"
    );
    let purchase = external(SupplyType::PurchaseOrderLine, line);
    for (plan, supply) in [
        (firmed, external(SupplyType::FirmPlannedOrder, firm.id)),
        (existing, purchase.clone()),
        (control, purchase),
    ] {
        let component = plan
            .requirement(&DemandRef::WorkOrderOperationLine(key(input)))
            .context("missing D2 motor requirement")?;
        check_pegs(&plan, component.id, &[(supply, 1, None)]);
        assert_eq!(component.projected_coverage_date, Some(day(2)));
        check_sale(
            &plan,
            sale,
            &[(external(SupplyType::WorkOrder, job.id), 1, Some(lock))],
        )?;
    }

    // A lock on the future input itself must also reach the plan.
    let stock = f.stock("motor", motor, 1).await?;
    let motor_lock = f
        .lock(
            f.allocation("input").await?,
            1,
            motor,
            Supply::Inventory(&stock),
            Demand::WorkInput(input),
            1,
        )
        .await?;
    let covered = load_run(&pool, run(&pool, &opts).await?.run_id).await?;
    let component = covered
        .requirement(&DemandRef::WorkOrderOperationLine(key(input)))
        .context("missing reserved motor")?;
    check_pegs(
        &covered,
        component.id,
        &[(
            SupplyRef::HardInventory {
                inventory_id: ExtKey(stock),
            },
            1,
            Some(motor_lock),
        )],
    );
    let customer = covered
        .requirement(&DemandRef::SalesOrderLine(key(sale)))
        .context("missing sale")?;
    assert_eq!(customer.projected_coverage_date, Some(day(3)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn future_jobs_propagate_a_component_shortage_through_each_hard_allocation(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let a = f.item("A").await?;
    let b = f.item("B").await?;
    let c = f.item("C").await?;
    f.buy(a, 0).await?;
    f.buy(b, 0).await?;
    sqlx::query("UPDATE item_planning_policy SET planning_method = 'none' WHERE item_id = $1")
        .bind(c)
        .execute(&pool)
        .await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, a, 1, 0, 1)
        .await?;
    let wo_a = f.work_order("WO-A", a, 1, 0, 3, 4).await?;
    let input_b = f.work_order_input(wo_a, 1, b, 1, 0, 0).await?;
    let wo_b = f.work_order("WO-B", b, 1, 0, 2, 3).await?;
    let input_c = f.work_order_input(wo_b, 1, c, 1, 0, 0).await?;
    let header = f.allocation("locks").await?;
    let lock_b = f
        .lock(
            header,
            1,
            b,
            Supply::Work(wo_b.id),
            Demand::WorkInput(input_b),
            1,
        )
        .await?;
    let lock_a = f
        .lock(
            header,
            2,
            a,
            Supply::Work(wo_a.id),
            Demand::Sales(sale, None),
            1,
        )
        .await?;

    let mut opts = options();
    opts.extract.display_horizon_days = 1;
    let outcome = run(&pool, &opts).await?;
    assert_eq!(outcome.status, RunStatus::Published);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    let cutoff: NaiveDate =
        sqlx::query_scalar("SELECT calc_horizon_date FROM mrp_run WHERE id = $1")
            .bind(outcome.run_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(cutoff, day(1));
    let result = load_run(&pool, outcome.run_id).await?;
    let customer = result
        .requirement(&DemandRef::SalesOrderLine(key(sale)))
        .context("missing sale")?;
    let part = result
        .requirement(&DemandRef::WorkOrderOperationLine(key(input_b)))
        .context("missing B")?;
    let material = result.requirement(&DemandRef::WorkOrderOperationLine(key(input_c)));
    assert_eq!(
        (
            material.map(|r| r.uncovered_qty),
            customer.projected_coverage_date
        ),
        (Some(Decimal::ONE), None),
        "C shortage and customer promise"
    );
    let material = material.context("missing C")?;
    assert_eq!(material.need_date, day(2));
    assert_eq!(material.required_qty, Decimal::ONE);
    assert_eq!(part.need_date, day(3));
    for (req, job, lock) in [(customer, wo_a, lock_a), (part, wo_b, lock_b)] {
        check_pegs(
            &result,
            req.id,
            &[(external(SupplyType::WorkOrder, job.id), 1, Some(lock))],
        );
        assert_eq!(req.projected_coverage_date, None);
        assert_eq!(req.uncovered_qty, Decimal::ONE);
        assert!(
            result
                .pegs(req.id)
                .all(|p| p.supply_uncertain && p.effective_avail_date.is_none())
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scoped_simulation_stops_at_the_inbound_transfer(pool: PgPool) -> Result<()> {
    let a = Fixture::new(pool.clone()).await?;
    let mut b = a.clone();
    b.site = a.site("B", a.subsidiary("B").await?, 127).await?;
    let item = a.item("part").await?;
    a.buy(item, 0).await?;
    let sale = a
        .sales_line(a.sales_order("sale").await?, 1, item, 1, 0, 1)
        .await?;
    let inbound = a.transfer_order("BA", b.site.id, 5, 6).await?;
    let ba = a.transfer_line(inbound, 1, item, 1, 0, 0).await?;
    let outbound = b.transfer_order("AB", a.site.id, 3, 4).await?;
    let ab = b.transfer_line(outbound, 1, item, 1, 0, 0).await?;
    let lock = a
        .lock(
            a.allocation("sale-lock").await?,
            1,
            item,
            Supply::Transfer(ba),
            Demand::Sales(sale, None),
            1,
        )
        .await?;
    b.lock(
        b.allocation("dispatch-lock").await?,
        1,
        item,
        Supply::Transfer(ab),
        Demand::Transfer(ba),
        1,
    )
    .await?;

    let mut opts = options();
    opts.run_type = RunType::Simulation;
    opts.extract.scope_subsidiary_id = Some(a.site.subsidiary);
    opts.extract.display_horizon_days = 1;
    let outcome = run(&pool, &opts).await?;
    assert_eq!(outcome.status, RunStatus::Completed);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    let cutoff: NaiveDate =
        sqlx::query_scalar("SELECT calc_horizon_date FROM mrp_run WHERE id = $1")
            .bind(outcome.run_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(cutoff, day(1));
    let result = load_run(&pool, outcome.run_id).await?;
    check_sale(
        &result,
        sale,
        &[(
            external(SupplyType::TransferAwaitingDispatch, ba),
            1,
            Some(lock),
        )],
    )?;
    assert_eq!(
        result.planned_orders.len(),
        0,
        "the D3 dispatch must not trigger a purchase in A"
    );
    assert!(
        result
            .requirement(&DemandRef::TransferOrderLine(key(ab)))
            .is_none()
    );
    Ok(())
}

fn check_unstarted_production_day(plan: &Published, sale: Uuid, supply: SupplyRef) -> Result<()> {
    let receipt = &plan.snapshot.supplies[0];
    assert_eq!(receipt.start_date, Some(day(-1)));
    assert_eq!(receipt.fixed_receipt_date, Some(day(0)));
    assert_eq!(receipt.remaining_run_days, Some(1));
    assert_eq!(receipt.remaining_qty, Decimal::ONE);
    let customer = plan
        .result
        .requirement(&DemandRef::SalesOrderLine(key(sale)))
        .context("missing pump sale")?;
    check_pegs(&plan.result, customer.id, &[(supply, 1, None)]);
    let peg = plan
        .result
        .pegs(customer.id)
        .next()
        .context("missing pump peg")?;
    assert_eq!(peg.effective_avail_date, Some(day(1)));
    assert_eq!(customer.projected_coverage_date, Some(day(1)));
    assert_eq!(customer.covered_on_time_qty, Decimal::ZERO);
    assert_eq!(customer.covered_late_qty, Decimal::ONE);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unstarted_manual_job_keeps_its_day_with_or_without_material_inputs(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    f.buy(pump, 1).await?;
    let job = f.work_order("pump-job", pump, 1, 0, -1, 0).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, pump, 1, 0, 0)
        .await?;
    let supply = external(SupplyType::WorkOrder, job.id);
    let without = published(&pool).await?;
    assert_eq!(without.result.requirements.len(), 1);
    check_unstarted_production_day(&without, sale, supply.clone())?;

    let motor = f.item("motor").await?;
    f.stock("motor", motor, 1).await?;
    f.buy(motor, 1).await?;
    f.work_order_input(job, 1, motor, 1, 0, 0).await?;
    let with = published(&pool).await?;
    assert_eq!(with.result.requirements.len(), 2);
    check_unstarted_production_day(&with, sale, supply)
}

#[sqlx::test(migrations = "../../migrations")]
async fn partial_progress_keeps_only_the_remaining_production_time(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    f.buy(pump, 1).await?;
    let job = f.work_order("pump-job", pump, 2, 1, -1, 0).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, pump, 1, 0, 0)
        .await?;
    let today = published(&pool).await?;
    let receipt = &today.snapshot.supplies[0];
    assert_eq!(receipt.remaining_qty, Decimal::ONE);
    assert_eq!(receipt.remaining_run_days, Some(0));
    check_sale(
        &today.result,
        sale,
        &[(external(SupplyType::WorkOrder, job.id), 1, None)],
    )?;
    let customer = today
        .result
        .requirement(&DemandRef::SalesOrderLine(key(sale)))
        .context("missing pump sale")?;
    assert_eq!(customer.projected_coverage_date, Some(day(0)));
    assert_eq!(customer.covered_on_time_qty, Decimal::ONE);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn displaced_receipt_stays_under_review_after_firming_the_delayed_make(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let gear = f.item("gear").await?;
    let bom = f.bom("pump-bom", pump).await?;
    f.component(bom, 1, gear, 1, 0).await?;
    f.make(pump, bom, 1).await?;
    f.buy(gear, 2).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, pump, 1, 0, 1)
        .await?;

    let first = published(&pool).await?;
    let make = &first.result.planned_orders[0];
    assert_eq!(make.release_date, day(0));
    assert_eq!(make.available_date, day(1));
    let planned = SupplyRef::Planned(make.id);
    check_sale(&first.result, sale, &[(planned, 1, None)])?;
    assert_eq!(
        first.result.requirements[0].projected_coverage_date,
        Some(day(3))
    );
    let lot = planned_order(&pool, first.id, pump).await?;
    let firm_planned_order = firm_planned_order(&pool, lot).await?;
    let po = f
        .purchase_line(f.purchase_order("po").await?, 1, pump, 1, 0, 2)
        .await?;
    let firm = published(&pool).await?;
    let job = convert_firm_planned_order(&pool, firm_planned_order.id).await?;
    let converted = published(&pool).await?;
    for (plan, supply) in [
        (
            firm,
            external(SupplyType::FirmPlannedOrder, firm_planned_order.id),
        ),
        (converted, external(SupplyType::WorkOrder, job.order_id)),
    ] {
        let result = plan.result;
        let customer = result
            .requirement(&DemandRef::SalesOrderLine(key(sale)))
            .context("missing pump sale")?;
        check_pegs(&result, customer.id, &[(supply, 1, None)]);
        assert_eq!(customer.projected_coverage_date, Some(day(3)));
        assert_eq!(customer.covered_late_qty, Decimal::ONE);
        let messages: Vec<_> = result
            .actions
            .iter()
            .filter(|a| a.target == ActionTarget::PurchaseOrderLine(key(po)))
            .collect();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].action_type, ActionType::ReviewDisplacedReceipt);
        assert_eq!(messages[0].scheduled_date, Some(day(2)));
        assert_eq!(messages[0].scheduled_qty, Some(Decimal::ONE));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn converting_an_unstarted_job_keeps_the_full_production_duration(
    pool: PgPool,
) -> Result<()> {
    check_unstarted_conversion(pool, true).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn converted_job_without_material_inputs_keeps_its_production_day(
    pool: PgPool,
) -> Result<()> {
    check_unstarted_conversion(pool, false).await
}

async fn check_unstarted_conversion(pool: PgPool, with_input: bool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let bom = f.bom("pump-bom", pump).await?;
    if with_input {
        let motor = f.item("motor").await?;
        f.stock("motor", motor, 1).await?;
        f.buy(motor, 1).await?;
        f.component(bom, 1, motor, 1, 0).await?;
    }
    f.make(pump, bom, 1).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, pump, 1, 0, 0)
        .await?;

    let mut yesterday = options();
    yesterday.extract.snapshot_at = at(-1);
    let first = run(&pool, &yesterday).await?;
    let lot = planned_order(&pool, first.run_id, pump).await?;
    let firm_planned_order = firm_planned_order(&pool, lot).await?;
    let before = published(&pool).await?;
    let job = convert_firm_planned_order(&pool, firm_planned_order.id).await?;
    let after = published(&pool).await?;

    for (plan, supply) in [
        (
            before,
            external(SupplyType::FirmPlannedOrder, firm_planned_order.id),
        ),
        (after, external(SupplyType::WorkOrder, job.order_id)),
    ] {
        assert_eq!(
            plan.result.requirements.len(),
            if with_input { 2 } else { 1 }
        );
        check_unstarted_production_day(&plan, sale, supply)?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_shows_changed_receiving_time_in_customer_coverage(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let bom = f.bom("pump-bom", pump).await?;
    f.make(pump, bom, 1).await?;
    let policy = |gr_processing_days| Policy {
        gr_processing_days,
        ..Policy::default()
    };
    f.policy(pump, policy(1)).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, pump, 1, 0, 2)
        .await?;
    let first = published(&pool).await?;
    let lot = planned_order(&pool, first.id, pump).await?;
    let firm_planned_order = firm_planned_order(&pool, lot).await?;
    assert_eq!(firm_planned_order.receipt_date, day(1));
    assert_eq!(firm_planned_order.available_date, day(2));

    f.policy(pump, policy(2)).await?;
    let before = published(&pool).await?;
    let job = convert_firm_planned_order(&pool, firm_planned_order.id).await?;
    let change = job
        .availability_change
        .context("missing availability change")?;
    assert_eq!(
        (change.frozen_date, change.operational_date),
        (day(2), day(3))
    );
    let after = published(&pool).await?;
    for (plan, supply, days, available) in [
        (
            before,
            external(SupplyType::FirmPlannedOrder, firm_planned_order.id),
            1,
            day(2),
        ),
        (
            after,
            external(SupplyType::WorkOrder, job.order_id),
            2,
            day(3),
        ),
    ] {
        let receipt = &plan.snapshot.supplies[0];
        assert_eq!(receipt.fixed_receipt_date, Some(day(1)));
        assert_eq!(receipt.gr_processing_days, days);
        check_sale(&plan.result, sale, &[(supply, 1, None)])?;
        let customer = plan
            .result
            .requirement(&DemandRef::SalesOrderLine(key(sale)))
            .context("missing pump sale")?;
        assert_eq!(customer.projected_coverage_date, Some(available));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_09_partial_build_retains_only_open_receipts_and_inputs(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    let stock = f.stock("motors", motor, 20).await?;
    f.buy(motor, 1).await?;
    let bom = f.bom("pump-bom", pump).await?;
    f.component(bom, 1, motor, 2, 0).await?;
    f.make(pump, bom, 3).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, pump, 10, 0, 3)
        .await?;
    let first = published(&pool).await?;
    let lot = planned_order(&pool, first.id, pump).await?;
    let firm_planned_order = firm_planned_order(&pool, lot).await?;
    assert_eq!(firm_planned_order.quantity, Decimal::TEN);
    let job = convert_firm_planned_order(&pool, firm_planned_order.id).await?;
    assert!(job.created);
    let input: Uuid = sqlx::query_scalar(
        "SELECT l.id FROM work_order_operation_line l
         JOIN work_order_operation o ON o.id = l.work_order_operation_id
         WHERE o.work_order_id = $1",
    )
    .bind(job.order_id)
    .fetch_one(&pool)
    .await?;
    post_build(
        &pool,
        PostBuild {
            work_order_id: job.order_id,
            completed_quantity: 3.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            completed_at: at(0),
            consumptions: vec![Consumption {
                input_line_id: input,
                inventory_id: stock,
                quantity: 6.into(),
                uom_id: f.uom,
            }],
        },
    )
    .await?;
    let retry = convert_firm_planned_order(&pool, firm_planned_order.id).await?;
    assert!(!retry.created);
    assert_eq!(retry.order_id, job.order_id);

    let mut previous = None;
    for _ in 0..2 {
        let Published {
            snapshot, result, ..
        } = published(&pool).await?;
        assert_eq!(snapshot.supplies.len(), 1);
        let receipt = &snapshot.supplies[0];
        assert_eq!(receipt.supply_type, SupplyType::WorkOrder);
        assert_eq!(receipt.id, key(job.order_id));
        assert_eq!(receipt.node.item_id, key(pump));
        assert_eq!(receipt.remaining_qty, 7.into());
        assert!(result.planned_orders.is_empty());
        assert_eq!(result.requirements.len(), 2);
        let need = result
            .requirement(&DemandRef::WorkOrderOperationLine(key(input)))
            .context("remaining motor requirement")?;
        assert_eq!(need.node.item_id, key(motor));
        assert_eq!(need.required_qty, 14.into());
        assert_eq!(need.covered_on_time_qty, 14.into());
        check_sale(
            &result,
            sale,
            &[
                (
                    SupplyRef::AggregatedInventory(receipt.node.clone()),
                    3,
                    None,
                ),
                (external(SupplyType::WorkOrder, job.order_id), 7, None),
            ],
        )?;
        if let Some(before) = previous {
            assert_eq!(before, result);
        }
        previous = Some(result);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_13_unnamed_receipt_rolls_the_earliest_release_reservation(pool: PgPool) -> Result<()> {
    check_unnamed_receipt(pool, false).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_13_unnamed_receipt_rolls_the_release_trimmed_by_the_line_cap(
    pool: PgPool,
) -> Result<()> {
    check_unnamed_receipt(pool, true).await
}

async fn check_unnamed_receipt(pool: PgPool, with_closed_release: bool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 5).await?;
    let line = f
        .purchase_line(f.purchase_order("po").await?, 1, item, 10, 0, 25)
        .await?;
    let early = f.purchase_release(line, 1, 5, 2).await?;
    let late = f.purchase_release(line, 2, 5, 20).await?;
    let (reserved, remaining) = if with_closed_release {
        // The closed release absorbs the receipt. The parent cap then removes D20.
        let mut closed = f.clone();
        closed.order_status = "closed";
        closed.purchase_release(line, 3, 5, 1).await?;
        (late, early)
    } else {
        (early, late)
    };
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 5, 0, 2)
        .await?;
    let lock = f
        .lock(
            f.allocation("reserved").await?,
            1,
            item,
            Supply::Purchase(line, Some(reserved)),
            Demand::Sales(sale, None),
            5,
        )
        .await?;
    let receipt = receive_po_line(
        &pool,
        ReceivePoLine {
            line_id: line,
            release_id: None,
            quantity: 5.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            inspection: false,
            receipt_at: snapshot_at(),
        },
    )
    .await?;

    let after = published(&pool).await?;
    assert!(after.result.planned_orders.is_empty());
    assert_eq!(after.snapshot.supplies.len(), 1);
    assert_eq!(after.snapshot.supplies[0].id, key(remaining));
    assert_eq!(after.snapshot.supplies[0].remaining_qty, 5.into());
    assert_eq!(receipt.rolled.len(), 1);
    let moved = &receipt.rolled[0];
    assert_eq!(moved.inbound_id, lock);
    assert_eq!(moved.quantity, 5.into());
    check_sale(
        &after.result,
        sale,
        &[(
            SupplyRef::HardInventory {
                inventory_id: ExtKey(receipt.inventory_id),
            },
            5,
            Some(moved.on_hand_id),
        )],
    )
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_13_receipt_rolls_reserved_pieces_before_free_stock(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let po = f.purchase_order("po").await?;
    let so = f.sales_order("sale").await?;
    let locks = f.allocation("locks").await?;
    // Use all unreserved stock and inbound supply on a separate sale.
    for (num, ordered, reserved, received, unit, free, inbound) in
        [(1, 100, 30, 40, f.uom, 10, 60), (2, 12, 8, 1, f.case, 4, 0)]
    {
        let item = f.item(&format!("part-{num}")).await?;
        f.buy(item, 1).await?;
        let line = f.purchase_line(po, num, item, ordered, 0, 2).await?;
        let sale = f.sales_line(so, num, item, reserved, 0, 4).await?;
        let other = f
            .sales_line(so, num + 2, item, free + inbound, 0, 3)
            .await?;
        let old = f
            .lock(
                locks,
                num * 10,
                item,
                Supply::Purchase(line, None),
                Demand::Sales(sale, None),
                reserved,
            )
            .await?;
        let receipt = receive_po_line(
            &pool,
            ReceivePoLine {
                line_id: line,
                release_id: None,
                quantity: received.into(),
                uom_id: unit,
                location_id: f.site.bin,
                inspection: false,
                receipt_at: at(0),
            },
        )
        .await?;
        assert_eq!(receipt.rolled.len(), 1);
        let moved = &receipt.rolled[0];
        assert_eq!(moved.inbound_id, old);
        assert_eq!(moved.uom_id, f.uom);
        assert_eq!(moved.quantity, Decimal::from(reserved));
        let status: String = sqlx::query_scalar(
            "SELECT s.code FROM allocation_line l JOIN allocation_line_status s ON s.id = l.status_id
             WHERE l.id = $1",
        ).bind(old).fetch_one(&pool).await?;
        assert_eq!(status, "rolled_over");

        let Published {
            snapshot, result, ..
        } = published(&pool).await?;
        let stock = snapshot
            .opening_stock
            .iter()
            .find(|s| s.node.item_id == key(item))
            .context("received stock")?;
        assert_eq!(stock.free_qty, Decimal::from(free));
        let inventory_id = ExtKey(receipt.inventory_id);
        assert_eq!(stock.hard_inventory.len(), 1);
        assert_eq!(stock.hard_inventory[&inventory_id], Decimal::from(reserved));
        assert!(
            snapshot
                .hard_allocations
                .iter()
                .all(|a| matches!(a.supply, SupplyRef::HardInventory { .. }))
        );
        let remaining: Vec<_> = snapshot
            .supplies
            .iter()
            .filter(|s| s.node.item_id == key(item))
            .map(|s| (s.id.clone(), s.remaining_qty))
            .collect();
        check_sale(
            &result,
            sale,
            &[(
                SupplyRef::HardInventory { inventory_id },
                reserved,
                Some(moved.on_hand_id),
            )],
        )?;
        let mut expected = vec![(
            SupplyRef::AggregatedInventory(stock.node.clone()),
            free,
            None,
        )];
        if inbound > 0 {
            assert_eq!(remaining, [(key(line), Decimal::from(inbound))]);
            expected.push((external(SupplyType::PurchaseOrderLine, line), inbound, None));
        } else {
            assert!(remaining.is_empty());
        }
        check_sale(&result, other, &expected)?;
        assert!(result.planned_orders.is_empty());
    }
    Ok(())
}

// Compare free stock, reserved stock, open orders, firm planned orders and planned orders.
// The hard peg designates part of this supply and adds nothing to the total.
fn check_supply(run: &Published, item: Uuid, expected: [i32; 5], total: i32) -> Result<()> {
    let item = key(item);
    let mut free = Decimal::ZERO;
    let mut reserved = Decimal::ZERO;
    for stock in run
        .snapshot
        .opening_stock
        .iter()
        .filter(|s| s.node.item_id == item)
    {
        free = qty::checked_add(free, stock.free_qty)?;
        for &locked in stock.hard_inventory.values() {
            reserved = qty::checked_add(reserved, locked)?;
        }
    }
    let mut open = Decimal::ZERO;
    let mut firm = Decimal::ZERO;
    for receipt in run
        .snapshot
        .supplies
        .iter()
        .filter(|s| s.node.item_id == item)
    {
        match receipt.supply_type {
            SupplyType::FirmPlannedOrder => firm = qty::checked_add(firm, receipt.remaining_qty)?,
            SupplyType::PurchaseOrderLine
            | SupplyType::PurchaseOrderLineRelease
            | SupplyType::WorkOrder => {
                open = qty::checked_add(open, receipt.remaining_qty)?;
            }
            other => anyhow::bail!("unexpected supply {other:?} for {item:?}"),
        }
    }
    let planned = run
        .result
        .planned_orders_for_item(&item)
        .map(|p| p.quantity)
        .try_fold(Decimal::ZERO, qty::checked_add)?;
    let balances = [free, reserved, open, firm, planned];
    assert_eq!(balances, expected.map(Decimal::from), "{item:?}");
    assert_eq!(
        balances
            .into_iter()
            .try_fold(Decimal::ZERO, qty::checked_add)?,
        Decimal::from(total)
    );
    Ok(())
}

/// Rows 9 and 13 share one purchase of 24 motors for 10 pumps and 4 spare motors.
///
/// Both sales lines stay open. The four reserved motors are part of motor supply.
///
/// | Published after | Pump supply | Motor supply | Motors for pumps | Spare motor lock |
/// | --- | --- | --- | --- | --- |
/// | Initial demand | 10 planned | 24 planned | 20 | 0 |
/// | Firming | 10 firm | 24 firm | 20 | 0 |
/// | Conversion | 10 WO | 24 PO line | 20 | 0 |
/// | Release and reservation | 10 WO | 24 PO release | 20 | 4 on release |
/// | Receive 12 motors | 10 WO | 8 free + 4 reserved + 12 PO | 20 | 4 on hand |
/// | Build 3 pumps with 6 motors | 3 free + 7 WO | 2 free + 4 reserved + 12 PO | 14 | 4 on hand |
#[sqlx::test(migrations = "../../migrations")]
async fn row_09_and_13_regenerate_through_receipt_reservation_and_build(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    // A single minimum lot covers both the assembly inputs and the spare parts.
    f.buy_with_limits(
        motor,
        1,
        LotLimits {
            min: 24.into(),
            ..LotLimits::default()
        },
    )
    .await?;
    let bom = f.bom("pump-bom", pump).await?;
    let component = f.component(bom, 1, motor, 2, 0).await?;
    f.make(pump, bom, 3).await?;
    let sale = f.sales_order("sale").await?;
    let pumps = f.sales_line(sale, 1, pump, 10, 0, 4).await?;
    let spares = f.sales_line(sale, 2, motor, 4, 0, 1).await?;

    let check_needs = |run: &Published,
                       input: DemandRef,
                       parent: EnabledSupply,
                       motors: i32,
                       pump_pegs: &[ExpectedPeg],
                       spare_peg: ExpectedPeg,
                       input_pegs: &[ExpectedPeg]|
     -> Result<()> {
        let result = &run.result;
        assert_eq!(result.requirements.len(), 3);
        assert_eq!(run.snapshot.supplies.len() + result.planned_orders.len(), 2);
        if let Some(id) = spare_peg.2 {
            assert_eq!(run.snapshot.hard_allocations.len(), 1);
            let lock = &run.snapshot.hard_allocations[0];
            assert_eq!(lock.allocation_line_id, key(id));
            assert_eq!(lock.supply, spare_peg.0);
            assert_eq!(lock.demand, DemandRef::SalesOrderLine(key(spares)));
            assert_eq!(lock.open_qty, Decimal::from(4));
        } else {
            assert!(run.snapshot.hard_allocations.is_empty());
        }
        for (demand, item, amount, pegs) in [
            (DemandRef::SalesOrderLine(key(pumps)), pump, 10, pump_pegs),
            (
                DemandRef::SalesOrderLine(key(spares)),
                motor,
                4,
                std::slice::from_ref(&spare_peg),
            ),
            (input.clone(), motor, motors, input_pegs),
        ] {
            let need = result
                .requirement(&demand)
                .with_context(|| format!("missing or duplicate {demand:?}"))?;
            assert_eq!(need.node.item_id, key(item));
            assert_eq!(need.required_qty, Decimal::from(amount));
            assert_eq!(need.covered_on_time_qty, need.required_qty);
            check_pegs(result, need.id, pegs);
            if demand == input {
                assert_eq!(need.bom_operation_line_id, Some(key(component)));
                assert_eq!(need.enables_supply.as_ref(), Some(&parent));
            }
        }
        Ok(())
    };

    let initial = published(&pool).await?;
    assert_eq!(initial.result.planned_orders.len(), 2);
    check_supply(&initial, pump, [0, 0, 0, 0, 10], 10)?;
    check_supply(&initial, motor, [0, 0, 0, 0, 24], 24)?;
    let make = initial
        .result
        .planned_orders_for_item(&key(pump))
        .next()
        .context("planned order for pumps")?
        .id;
    let buy = initial
        .result
        .planned_orders_for_item(&key(motor))
        .next()
        .context("planned order for motors")?
        .id;
    check_needs(
        &initial,
        DemandRef::PlannedWorkOrder(make),
        EnabledSupply::PlannedOrder(make),
        20,
        &[(SupplyRef::Planned(make), 10, None)],
        (SupplyRef::Planned(buy), 4, None),
        &[(SupplyRef::Planned(buy), 20, None)],
    )?;

    let buy = firm_planned_order(&pool, planned_order(&pool, initial.id, motor).await?).await?;
    let make = firm_planned_order(&pool, planned_order(&pool, initial.id, pump).await?).await?;
    assert!(buy.created && make.created);
    let frozen: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_firm_planned_order_line WHERE firm_planned_order_id = $1",
    )
    .bind(make.id)
    .fetch_one(&pool)
    .await?;
    let firmed = published(&pool).await?;
    assert!(firmed.result.planned_orders.is_empty());
    check_supply(&firmed, pump, [0, 0, 0, 10, 0], 10)?;
    check_supply(&firmed, motor, [0, 0, 0, 24, 0], 24)?;
    check_needs(
        &firmed,
        DemandRef::FirmPlannedOrderLine(key(frozen)),
        EnabledSupply::FirmPlannedOrder(key(make.id)),
        20,
        &[(external(SupplyType::FirmPlannedOrder, make.id), 10, None)],
        (external(SupplyType::FirmPlannedOrder, buy.id), 4, None),
        &[(external(SupplyType::FirmPlannedOrder, buy.id), 20, None)],
    )?;

    let po = convert_firm_planned_order(&pool, buy.id).await?;
    let job = convert_firm_planned_order(&pool, make.id).await?;
    assert!(po.created && job.created);
    let line: Uuid =
        sqlx::query_scalar("SELECT id FROM purchase_order_line WHERE purchase_order_id = $1")
            .bind(po.order_id)
            .fetch_one(&pool)
            .await?;
    let input: Uuid = sqlx::query_scalar(
        "SELECT l.id FROM work_order_operation_line l
         JOIN work_order_operation o ON o.id = l.work_order_operation_id
         WHERE o.work_order_id = $1",
    )
    .bind(job.order_id)
    .fetch_one(&pool)
    .await?;
    let check_job = |run: &Published,
                     motors,
                     pump_pegs: &[ExpectedPeg],
                     spare_peg,
                     input_pegs: &[ExpectedPeg]| {
        assert!(run.result.planned_orders.is_empty());
        check_needs(
            run,
            DemandRef::WorkOrderOperationLine(key(input)),
            EnabledSupply::WorkOrder(key(job.order_id)),
            motors,
            pump_pegs,
            spare_peg,
            input_pegs,
        )
    };
    let work = external(SupplyType::WorkOrder, job.order_id);
    let purchase = external(SupplyType::PurchaseOrderLine, line);
    let converted = published(&pool).await?;
    check_supply(&converted, pump, [0, 0, 10, 0, 0], 10)?;
    check_supply(&converted, motor, [0, 0, 24, 0, 0], 24)?;
    check_job(
        &converted,
        20,
        &[(work.clone(), 10, None)],
        (purchase.clone(), 4, None),
        &[(purchase, 20, None)],
    )?;

    let release = f.purchase_release(line, 1, 24, 1).await?;
    let inbound = f
        .lock(
            f.allocation("spares").await?,
            1,
            motor,
            Supply::Purchase(line, Some(release)),
            Demand::Sales(spares, None),
            4,
        )
        .await?;
    let scheduled = external(SupplyType::PurchaseOrderLineRelease, release);
    let reserved = published(&pool).await?;
    check_supply(&reserved, pump, [0, 0, 10, 0, 0], 10)?;
    check_supply(&reserved, motor, [0, 0, 24, 0, 0], 24)?;
    check_job(
        &reserved,
        20,
        &[(work.clone(), 10, None)],
        (scheduled.clone(), 4, Some(inbound)),
        &[(scheduled.clone(), 20, None)],
    )?;

    let receipt = receive_po_line(
        &pool,
        ReceivePoLine {
            line_id: line,
            release_id: Some(release),
            quantity: 12.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            inspection: false,
            receipt_at: at(0),
        },
    )
    .await?;
    assert_eq!(receipt.rolled.len(), 1);
    let moved = &receipt.rolled[0];
    assert_eq!(moved.inbound_id, inbound);
    assert_eq!(moved.quantity, Decimal::from(4));
    let stock = SupplyRef::HardInventory {
        inventory_id: ExtKey(receipt.inventory_id.clone()),
    };
    let received = published(&pool).await?;
    check_supply(&received, pump, [0, 0, 10, 0, 0], 10)?;
    check_supply(&received, motor, [8, 4, 12, 0, 0], 24)?;
    let free = |item| {
        SupplyRef::AggregatedInventory(PoolNodeKey {
            item_id: key(item),
            site_location_id: key(f.site.id),
            demand_pool_id: key(f.demand_pool),
        })
    };
    check_job(
        &received,
        20,
        &[(work.clone(), 10, None)],
        (stock.clone(), 4, Some(moved.on_hand_id)),
        &[(free(motor), 8, None), (scheduled.clone(), 12, None)],
    )?;

    post_build(
        &pool,
        PostBuild {
            work_order_id: job.order_id,
            completed_quantity: 3.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            completed_at: at(0),
            consumptions: vec![Consumption {
                input_line_id: input,
                inventory_id: receipt.inventory_id,
                quantity: 6.into(),
                uom_id: f.uom,
            }],
        },
    )
    .await?;
    let built = published(&pool).await?;
    check_supply(&built, pump, [3, 0, 7, 0, 0], 10)?;
    check_supply(&built, motor, [2, 4, 12, 0, 0], 18)?;
    check_job(
        &built,
        14,
        &[(free(pump), 3, None), (work, 7, None)],
        (stock, 4, Some(moved.on_hand_id)),
        &[(free(motor), 2, None), (scheduled, 12, None)],
    )?;
    Ok(())
}

// A second copy of the catalog gives every row a fresh identity while preserving
// the same business numbers, including the unique reference and order numbers.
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

async fn business_view(pool: &PgPool, result: &PlanningResult) -> Result<NormalizedResult> {
    // Each fixture has one source per item and site and at most one job per
    // assembly. Match generated work orders by assembly and input lineage.
    let keys: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, number FROM item
         UNION ALL SELECT id, number FROM location
         UNION ALL SELECT id, number FROM demand_pool
         UNION ALL SELECT id, number FROM vendor
         UNION ALL SELECT id, number FROM bom
         UNION ALL SELECT id, number FROM bom_revision
         UNION ALL SELECT id, number FROM bom_operation_line
         UNION ALL SELECT w.id, 'work/' || i.number FROM work_order w JOIN item i ON i.id = w.item_id
         UNION ALL SELECT l.id, 'input/' || b.number FROM work_order_operation_line l
             JOIN bom_operation_line b ON b.id = l.bom_operation_line_id
         UNION ALL SELECT id, number FROM allocation_line
         UNION ALL SELECT id, number FROM purchase_order_line
         UNION ALL SELECT id, number FROM purchase_order_line_release
         UNION ALL SELECT l.id, c.number || '/' || l.number FROM sales_order_line l
             JOIN sales_order o ON o.id = l.sales_order_id JOIN customer c ON c.id = o.customer_id
         UNION ALL SELECT s.id, i.number || '/' || l.number || '/' || s.source_type
             FROM item_source s JOIN item i ON i.id = s.item_id JOIN location l ON l.id = s.site_location_id",
    ).fetch_all(pool).await?;
    // External keys also occur inside action reasons. Substitute the fixture's
    // ASCII business numbers there too, then normalize the run-local references.
    let mut rows = serde_json::to_string(result)?;
    for (id, number) in keys {
        rows = rows.replace(&id.to_string(), &number);
    }
    Ok(normalize(&serde_json::from_str(&rows)?))
}

async fn scrap_plans(pool: &PgPool, converted: bool) -> Result<[NormalizedResult; 3]> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    let stock = f.stock("motors", motor, 50).await?;
    f.buy(motor, 1).await?;
    let bom = f.bom("pump-bom", pump).await?;
    let rate = Decimal::new(1, 1);
    let component = f.component(bom, 1, motor, 10, rate).await?;
    f.make(pump, bom, 3).await?;
    f.sales_line(f.sales_order("sale").await?, 1, pump, 10, 0, 5)
        .await?;

    let (job, input) = if converted {
        let first = published(pool).await?;
        let lot = planned_order(pool, first.id, pump).await?;
        let firm_planned_order = firm_planned_order(pool, lot).await?;
        let job = convert_firm_planned_order(pool, firm_planned_order.id).await?;
        let (input, gross, scrap): (Uuid, Decimal, Decimal) = sqlx::query_as(
            "SELECT id, expected_quantity, scrap_allowance_rate FROM work_order_operation_line
             WHERE bom_operation_line_id = $1",
        )
        .bind(component)
        .fetch_one(pool)
        .await?;
        assert_eq!((gross, scrap), (110.into(), Decimal::ZERO));
        (job.order_id, input)
    } else {
        let job = f.work_order("pump-job", pump, 10, 0, 2, 5).await?;
        sqlx::query("UPDATE work_order SET bom_id = $2, bom_revision_id = $3 WHERE id = $1")
            .bind(job.id)
            .bind(bom.id)
            .bind(bom.revision)
            .execute(pool)
            .await?;
        let input = f.work_order_input(job, 1, motor, 100, 0, rate).await?;
        sqlx::query(
            "UPDATE work_order_operation_line SET bom_operation_line_id = $2 WHERE id = $1",
        )
        .bind(input)
        .bind(component)
        .execute(pool)
        .await?;
        (job.id, input)
    };

    let lineage: (Option<Uuid>, Option<Uuid>) =
        sqlx::query_as("SELECT bom_id, bom_revision_id FROM work_order WHERE id = $1")
            .bind(job)
            .fetch_one(pool)
            .await?;
    assert_eq!(lineage, (Some(bom.id), Some(bom.revision)));

    let plan = async |expected: i32| -> Result<NormalizedResult> {
        let result = published(pool).await?.result;
        let need = result
            .requirement(&DemandRef::WorkOrderOperationLine(key(input)))
            .context("missing motor requirement")?;
        assert_eq!(need.required_qty, Decimal::from(expected));
        business_view(pool, &result).await
    };
    let before = plan(110).await?;
    post_build(
        pool,
        PostBuild {
            work_order_id: job,
            completed_quantity: 5.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            completed_at: at(0),
            consumptions: vec![Consumption {
                input_line_id: input,
                inventory_id: stock,
                quantity: 50.into(),
                uom_id: f.uom,
            }],
        },
    )
    .await?;
    let after = plan(60).await?;
    let repeated = plan(60).await?;
    assert_eq!(after, repeated);
    Ok([before, after, repeated])
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_09_external_and_converted_inputs_agree_through_partial_build(
    pool: PgPool,
) -> Result<()> {
    let replay = second_catalog(&pool).await?;
    let converted = scrap_plans(&pool, true).await?;
    let external = scrap_plans(&replay, false).await?;
    assert_eq!(external, converted);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn issuing_the_rounded_gross_input_exhausts_demand_with_output_still_open(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let (job, build) = f.rounded_gross_build().await?;
    let input = build.consumptions[0].input_line_id;
    let gross = Decimal::new(1_100_001, 6);
    let demand = DemandRef::WorkOrderOperationLine(key(input));
    let first = published(&pool).await?;
    let need = first.result.requirement(&demand).context("missing input")?;
    assert_eq!(need.required_qty, gross);

    post_build(&pool, build).await?;

    // The raw balance of 0.0000001 rounds to zero in the base unit.
    let after = published(&pool)
        .await
        .context("regenerate after issuing 1.100001")?;
    assert!(after.snapshot.demands.is_empty());
    assert!(after.result.requirement(&demand).is_none());
    assert_eq!(after.snapshot.supplies[0].id, key(job.id));
    assert_eq!(after.snapshot.supplies[0].remaining_qty, Decimal::ONE);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn ratio_without_expected_quantity_fails_the_run_and_names_the_input(
    pool: PgPool,
) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    f.buy(pump, 0).await?;
    f.buy(motor, 0).await?;
    let job = f.work_order("job", pump, 2, 0, 0, 2).await?;
    let input = f.work_order_input(job, 1, motor, 1, 0, 0).await?;
    let number: String = sqlx::query_scalar(
        "UPDATE work_order_operation_line SET expected_quantity = NULL, quantity_per_unit = 1
         WHERE id = $1 RETURNING number",
    )
    .bind(input)
    .fetch_one(&pool)
    .await?;
    let err = run(&pool, &options())
        .await
        .err()
        .context("MRP accepted a ratio without a quantity")?;
    assert!(
        err.is_invalid_quantity() && err.to_string().contains(&number),
        "{err}"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM mrp_run")
        .fetch_one(&pool)
        .await?;
    assert_eq!(status, "failed");
    Ok(())
}

async fn release_plan(pool: &PgPool, explicit_first: bool) -> Result<NormalizedResult> {
    let f = Fixture::new(pool.clone()).await?;
    let part = f.item("part").await?;
    f.buy(part, 1).await?;
    let line = f
        .purchase_line(f.purchase_order("po").await?, 1, part, 10, 0, 6)
        .await?;
    let late = f.purchase_release(line, 2, 5, 4).await?;
    let early = f.purchase_release(line, 1, 5, 2).await?;
    let so = f.sales_order("sale").await?;
    let generic = f.sales_line(so, 1, part, 5, 0, 5).await?;
    let named = f.sales_line(so, 2, part, 3, 0, 3).await?;
    let locks = f.allocation("locks").await?;
    let parent = || {
        f.lock(
            locks,
            1,
            part,
            Supply::Purchase(line, None),
            Demand::Sales(generic, None),
            5,
        )
    };
    let explicit = || {
        f.lock(
            locks,
            2,
            part,
            Supply::Purchase(line, Some(early)),
            Demand::Sales(named, None),
            3,
        )
    };
    let (a, b) = if explicit_first {
        let b = explicit().await?;
        (parent().await?, b)
    } else {
        (parent().await?, explicit().await?)
    };

    let result = published(pool).await?.result;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.peggings.len(), 3);
    let release = |id| external(SupplyType::PurchaseOrderLineRelease, id);
    check_sale(&result, named, &[(release(early), 3, Some(b))])?;
    check_sale(
        &result,
        generic,
        &[(release(early), 2, Some(a)), (release(late), 3, Some(a))],
    )?;
    business_view(pool, &result).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_14_explicit_release_wins_then_parent_uses_residual_fifo(pool: PgPool) -> Result<()> {
    let replay = second_catalog(&pool).await?;
    let forward = release_plan(&pool, false).await?;
    let reversed = release_plan(&replay, true).await?;
    assert_eq!(forward, reversed);
    Ok(())
}

async fn tied_orders(pool: &PgPool, reverse: bool) -> Result<NormalizedResult> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let kit = f.item("kit").await?;
    let seal = f.item("seal").await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    let assembly = f.bom("assembly", pump).await?;
    f.component(assembly, 1, kit, 1, 0).await?;
    let source = f.make(pump, assembly, 4).await?;
    sqlx::query("UPDATE item_source SET max_order_qty = 5 WHERE id = $1")
        .bind(source)
        .execute(pool)
        .await?;
    let seals = f.bom("seals", kit).await?;
    f.component(seals, 1, seal, 2, 0).await?;
    f.make(kit, seals, 1).await?;
    f.buy(seal, 1).await?;

    // Equal dates and priorities make the assignment of the three early
    // pumps observable. The remaining ten must be made in lots of at most five.
    let mut other = f.clone();
    other.customer = f.customer("second").await?;
    let mut sales = [(&f, "small", 2), (&other, "large", 11)];
    let mut purchases = [("po-a", 1), ("po-b", 2)];
    if reverse {
        sales.reverse();
        purchases.reverse();
    }
    for (customer, label, qty) in sales {
        let order = customer.sales_order(label).await?;
        customer.sales_line(order, 1, pump, qty, 0, 2).await?;
    }
    for (label, qty) in purchases {
        let order = f.purchase_order(label).await?;
        f.purchase_line(order, 1, pump, qty, 0, 1).await?;
    }

    let result = published(pool).await?.result;
    assert!(
        result
            .planned_orders_for_item(&key(pump))
            .any(|p| p.split_index == 2)
    );
    assert!(result.requirements.iter().any(|parent| {
        parent.node.item_id == key(kit)
            && result.requirements.iter().any(|leaf| {
                leaf.parent_requirement_id == Some(parent.id) && leaf.node.item_id == key(seal)
            })
    }));
    assert!(!result.actions.is_empty());
    business_view(pool, &result).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_16_shuffled_inserts_and_fresh_uuids_preserve_business_results(
    pool: PgPool,
) -> Result<()> {
    let replay = second_catalog(&pool).await?;
    let forward = tied_orders(&pool, false).await?;
    let reversed = tied_orders(&replay, true).await?;
    assert_eq!(forward, reversed);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_16_rop_transfers_compete_for_origin_stock_by_lot_sequence(pool: PgPool) -> Result<()> {
    let replay = second_catalog(&pool).await?;
    for (db, sites) in [(&pool, ["A", "B"]), (&replay, ["B", "A"])] {
        let origin = Fixture::new(db.clone()).await?;
        let item = origin.item("part").await?;
        origin.stock("only-unit", item, 1).await?;
        sqlx::query("UPDATE item_planning_policy SET planning_method = 'none' WHERE item_id = $1")
            .bind(item)
            .execute(db)
            .await?;
        for label in sites {
            let site = origin.site(label, origin.site.subsidiary, 127).await?;
            sqlx::query(
                "INSERT INTO item_planning_policy (item_id, site_location_id, planning_method,
                 lot_sizing_rule, reorder_point_qty, fixed_order_qty)
                 VALUES ($1, $2, 'rop', 'foq', 0, 1)",
            )
            .bind(item)
            .bind(site.id)
            .execute(db)
            .await?;
            let mut dest = origin.clone();
            dest.site = site;
            dest.transfer(item, origin.site.id, 0).await?;
        }
        let run = published(db).await?;
        assert_eq!(run.result.planned_orders.len(), 2);
        assert_eq!(run.result.peggings.len(), 1);
        let winner: String = sqlx::query_scalar(
            "SELECT l.number FROM mrp_pegging p
             JOIN mrp_requirement r ON r.mrp_run_id = p.mrp_run_id AND r.id = p.requirement_id
             JOIN mrp_planned_order o ON o.mrp_run_id = r.mrp_run_id AND o.id = r.demand_planned_order_id
             JOIN location l ON l.id = o.site_location_id WHERE p.mrp_run_id = $1",
        )
        .bind(run.id)
        .fetch_one(db)
        .await?;
        // Both destinations are ready together, so the earlier site UUID gets the first lot.
        assert_eq!(winner, format!("test-{}", sites[0]));
    }
    Ok(())
}

async fn simultaneous_firming_calls(pool: &PgPool, planned_order: Uuid) -> Result<Uuid> {
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT * FROM mrp_planning_control FOR UPDATE")
        .execute(&mut *lock)
        .await?;
    let firm = || {
        let pool = pool.clone();
        tokio::spawn(async move { firm_planned_order(&pool, planned_order).await })
    };
    let first = firm();
    let second = firm();
    // Hold the gate until both callers are in Postgres waiting to claim this lot.
    let limit = Duration::from_secs(10);
    timeout(limit, async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT pid) FROM pg_locks
                 WHERE relation = 'mrp_planning_control'::regclass
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                   AND cardinality(pg_blocking_pids(pid)) > 0",
            )
            .fetch_one(&mut *lock)
            .await?;
            if waiting == 2 {
                return Ok::<(), sqlx::Error>(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    lock.commit().await?;
    let a = timeout(limit, first).await???;
    let b = timeout(limit, second).await???;
    assert_eq!(a.id, b.id);
    assert_ne!(a.created, b.created);
    Ok(a.id)
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_17_concurrent_claim_and_admissions_preserve_authority(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("motor").await?;
    f.buy(item, 1).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 5)
        .await?;
    let first = published(&pool).await?;
    let lot = planned_order(&pool, first.id, item).await?;

    let mut calls = JoinSet::new();
    for _ in 0..4 {
        let pool = pool.clone();
        calls.spawn(async move { admit(&pool, &options()).await });
    }
    // Keep the winning session alive until every contender has answered.
    let mut winner = None;
    while let Some(call) = timeout(Duration::from_secs(10), calls.join_next()).await? {
        match call? {
            Ok(handle) => assert!(winner.replace(handle).is_none(), "overlapping admissions"),
            Err(e) => assert!(e.is_run_in_progress(), "{e}"),
        }
    }
    let mut candidate = winner.context("expected one admission")?;
    assert_eq!(candidate.admission_seq(), 2);
    let extracted = extract_for_run(&pool, &candidate).await?;
    let firm_planned_order = simultaneous_firming_calls(&pool, lot).await?;
    persist(&pool, &candidate, &mrp_core::plan(&extracted.snapshot)?).await?;
    assert_eq!(publish(&pool, &mut candidate).await?, PublishOutcome::Stale);
    let state: (Uuid, i64, i64, i64) = sqlx::query_as(
        "SELECT authoritative_run_id, published_admission_seq, last_firming_seq,
                (SELECT count(*) FROM mrp_firm_planned_order) FROM mrp_planning_control",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(state, (first.id, 1, 1, 1));

    let next = published(&pool).await?;
    let ledger: Vec<(Uuid, i64, String)> =
        sqlx::query_as("SELECT id, admission_seq, status FROM mrp_run ORDER BY admission_seq")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        ledger,
        [
            (first.id, 1, "superseded".into()),
            (candidate.run_id(), 2, "stale".into()),
            (next.id, 3, "published".into()),
        ]
    );
    assert_eq!(next.snapshot.supplies.len(), 1);
    let supply = &next.snapshot.supplies[0];
    assert_eq!(supply.supply_type, SupplyType::FirmPlannedOrder);
    assert_eq!(supply.id, key(firm_planned_order));
    assert_eq!(supply.remaining_qty, Decimal::TEN);
    assert!(next.result.planned_orders.is_empty());
    check_sale(
        &next.result,
        sale,
        &[(
            external(SupplyType::FirmPlannedOrder, firm_planned_order),
            10,
            None,
        )],
    )?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_17_newer_admission_wins_even_with_matching_firming_counters(
    pool: PgPool,
) -> Result<()> {
    let mut candidate = admit(&pool, &options()).await?;
    let data = extract_for_run(&pool, &candidate).await?;
    persist(&pool, &candidate, &mrp_core::plan(&data.snapshot)?).await?;
    let earlier_id = candidate.run_id();
    assert_eq!(candidate.admission_seq(), 1);
    let later = common::seed_later_publication(&pool, earlier_id).await?;
    let authority = || {
        sqlx::query_as::<_, (Uuid, i64, i64, i64, String)>(
            "SELECT c.authoritative_run_id, c.published_admission_seq, c.last_firming_seq,
                earlier.base_firming_seq, later.status
         FROM mrp_planning_control c JOIN mrp_run later ON later.id = c.authoritative_run_id
         JOIN mrp_run earlier ON earlier.id = $1",
        )
        .bind(earlier_id)
        .fetch_one(&pool)
    };
    let before = authority().await?;
    assert_eq!(before, (later, 2, 0, 0, "published".into()));
    assert_eq!(publish(&pool, &mut candidate).await?, PublishOutcome::Stale);
    assert_eq!(authority().await?, before);
    let status: String = sqlx::query_scalar("SELECT status FROM mrp_run WHERE id = $1")
        .bind(earlier_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(status, "stale");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_20_sale_consumes_forecast_backward_then_forward(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 0).await?;
    sqlx::query(
        "UPDATE item_planning_policy SET forecast_consume_back_days = 3,
         forecast_consume_fwd_days = 1 WHERE item_id = $1",
    )
    .bind(item)
    .execute(&pool)
    .await?;
    let later = f.forecast(item, "baseline", 6, 6).await?;
    f.forecast(item, "baseline", 5, 2).await?;
    f.forecast(item, "baseline", 4, 4).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 5)
        .await?;

    let result = published(&pool).await?.result;
    assert_eq!(result.requirements.len(), 2);
    assert_eq!(result.planned_orders.len(), 2);
    for (demand, due, qty) in [
        (DemandRef::SalesOrderLine(key(sale)), 5, 10),
        (DemandRef::Forecast(key(later)), 6, 5),
    ] {
        let row = result.requirement(&demand).context("missing demand")?;
        assert_eq!(row.need_date, day(due));
        assert_eq!(row.required_qty, qty.into());
        assert_eq!(row.covered_on_time_qty, qty.into());
        let order = result
            .planned_orders
            .iter()
            .find(|o| o.available_date == row.need_date)
            .context("missing planned order")?;
        assert_eq!(order.quantity, qty.into());
        check_pegs(
            &result,
            row.id,
            &[(SupplyRef::Planned(order.id), qty, None)],
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_21_fulfilled_sale_consumes_only_common_forecast(pool: PgPool) -> Result<()> {
    let mut f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 0).await?;
    sqlx::query("UPDATE item_planning_policy SET forecast_consume_fwd_days = 2 WHERE item_id = $1")
        .bind(item)
        .execute(&pool)
        .await?;
    let common = f.demand_pool;
    let forecast = f.forecast(item, "baseline", 10, 1).await?;
    f.order_status = "closed";
    let shipped = f
        .sales_line(f.sales_order("shipped").await?, 1, item, 4, 4, -1)
        .await?;
    f.order_status = "open";
    f.demand_pool = f.project_pool("project").await?;
    let sale = f
        .sales_line(f.sales_order("project").await?, 1, item, 3, 0, 1)
        .await?;

    let Published {
        snapshot, result, ..
    } = published(&pool).await?;
    let actual = snapshot
        .demands
        .iter()
        .find(|d| d.demand == DemandRef::SalesOrderLine(key(shipped)))
        .context("missing shipment")?;
    assert_eq!(actual.fulfilled_qty, 4.into());
    assert!(actual.quantity.is_zero());
    assert_eq!(result.requirements.len(), 2);
    assert_eq!(result.planned_orders.len(), 2);
    for (demand, pool_id, qty) in [
        (DemandRef::Forecast(key(forecast)), common, 6),
        (DemandRef::SalesOrderLine(key(sale)), f.demand_pool, 3),
    ] {
        let row = result.requirement(&demand).context("missing demand")?;
        assert_eq!(row.node.demand_pool_id, key(pool_id));
        assert_eq!(row.need_date, day(1));
        assert_eq!(row.required_qty, qty.into());
        assert_eq!(row.covered_on_time_qty, qty.into());
        let order = result
            .planned_orders_for_node(&row.node)
            .next()
            .context("missing planned order")?;
        assert_eq!(order.quantity, qty.into());
        check_pegs(
            &result,
            row.id,
            &[(SupplyRef::Planned(order.id), qty, None)],
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_22_rop_at_the_point_orders_one_fixed_lot_once(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 2).await?;
    sqlx::query(
        "UPDATE item_planning_policy SET planning_method = 'rop', lot_sizing_rule = 'foq',
         reorder_point_qty = 10, fixed_order_qty = 6 WHERE item_id = $1",
    )
    .bind(item)
    .execute(&pool)
    .await?;
    let bin = f.stock("bin", item, 9).await?;
    let po = f.purchase_order("receipts").await?;
    f.purchase_line(po, 1, item, 1, 0, 1).await?;
    f.purchase_line(po, 2, item, 3, 0, 3).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 2, 0, 0)
        .await?;

    // IP 11 is above the point. Removing one free unit brings IP to 10.
    let above = published(&pool).await?;
    check_supply(&above, item, [9, 0, 4, 0, 0], 13)?;
    assert!(above.result.planned_orders.is_empty());
    sqlx::query("UPDATE inventory SET quantity = 8 WHERE id = $1")
        .bind(bin)
        .execute(&pool)
        .await?;
    let at_point = published(&pool).await?;
    check_supply(&at_point, item, [8, 0, 4, 0, 6], 18)?;
    let result = &at_point.result;
    assert_eq!(result.requirements.len(), 1);
    let due = &result.requirements[0];
    assert_eq!(due.need_date, day(0));
    assert_eq!(due.covered_on_time_qty, 2.into());
    check_sale(
        result,
        sale,
        &[(SupplyRef::AggregatedInventory(due.node.clone()), 2, None)],
    )?;
    assert_eq!(result.planned_orders.len(), 1);
    let order = &result.planned_orders[0];
    assert_eq!(order.trigger_type, TriggerType::RopTrigger);
    assert_eq!(order.quantity, 6.into());
    assert_eq!(order.available_date, day(2));

    firm_planned_order(&pool, planned_order(&pool, at_point.id, item).await?).await?;
    let rerun = published(&pool).await?;
    check_supply(&rerun, item, [8, 0, 4, 6, 0], 18)?;
    assert!(rerun.result.planned_orders.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_25_hard_safety_stock_protects_five_units(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 2).await?;
    f.stock("bin", item, 10).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 8, 0, 0)
        .await?;
    sqlx::query(
        "UPDATE item_planning_policy SET safety_stock_qty = 5, safety_stock_policy = 'hard'
         WHERE item_id = $1",
    )
    .bind(item)
    .execute(&pool)
    .await?;

    let result = published(&pool).await?.result;
    assert_eq!(result.requirements.len(), 1);
    let customer = &result.requirements[0];
    assert_eq!(customer.need_date, day(0));
    assert_eq!(customer.required_qty, 8.into());
    assert_eq!(customer.covered_on_time_qty, 5.into());
    assert!(customer.at_risk);
    assert_eq!(result.planned_orders.len(), 1);
    let refill = &result.planned_orders[0];
    check_sale(
        &result,
        sale,
        &[
            (
                SupplyRef::AggregatedInventory(customer.node.clone()),
                5,
                None,
            ),
            (SupplyRef::Planned(refill.id), 3, None),
        ],
    )?;
    assert_eq!(refill.trigger_type, TriggerType::MrpShortage);
    assert_eq!(refill.quantity, 3.into());
    assert_eq!(refill.available_date, day(2));
    assert_eq!(result.actions.len(), 1);
    let release = &result.actions[0];
    assert_eq!(release.target, ActionTarget::PlannedOrder(refill.id));
    assert_eq!(release.node, customer.node);
    assert_eq!(release.action_type, ActionType::PastDueRelease);
    assert_eq!(release.scheduled_qty, Some(3.into()));
    assert_eq!(release.scheduled_date, Some(day(-2)));
    assert_eq!(release.suggested_date, Some(day(0)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_29_fence_preserves_firm_supply_and_waits_for_the_po(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let buy = f.buy(pump, 1).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, pump, 1, 0, 2)
        .await?;
    let first = published(&pool).await?;
    let firm = firm_planned_order(&pool, planned_order(&pool, first.id, pump).await?).await?;
    assert_eq!(firm.release_date, day(1));
    assert_eq!(firm.available_date, day(2));

    // Move the sale to D3 and switch new supply to a fenced make route.
    sqlx::query("UPDATE sales_order_line SET promised_at = $2 WHERE id = $1")
        .bind(sale)
        .bind(at(3))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE item_source SET active = false WHERE id = $1")
        .bind(buy)
        .execute(&pool)
        .await?;
    let part = f.item("gear").await?;
    f.buy(part, 1).await?;
    f.stock("bin", part, 1).await?;
    let bom = f.bom("pump-bom", pump).await?;
    f.component(bom, 1, part, 1, 0).await?;
    f.make(pump, bom, 2).await?;
    sqlx::query("UPDATE item_planning_policy SET planning_time_fence_days = 3 WHERE item_id = $1")
        .bind(pump)
        .execute(&pool)
        .await?;

    let rerun = published(&pool).await?;
    let stored: (NaiveDate, NaiveDate, NaiveDate, Decimal, String) = sqlx::query_as(
        "SELECT release_date, receipt_date, available_date, quantity, status
         FROM mrp_firm_planned_order WHERE id = $1",
    )
    .bind(firm.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored,
        (
            firm.release_date,
            firm.receipt_date,
            firm.available_date,
            firm.quantity,
            firm.status,
        )
    );
    let receipt = rerun
        .snapshot
        .supplies
        .iter()
        .find(|s| s.id == key(firm.id))
        .context("missing firm purchase")?;
    assert_eq!(receipt.start_date, Some(day(1)));
    assert_eq!(receipt.available_date, Some(day(2)));
    assert!(rerun.result.planned_orders.is_empty());
    assert_eq!(rerun.result.requirements.len(), 1);
    check_sale(
        &rerun.result,
        sale,
        &[(external(SupplyType::FirmPlannedOrder, firm.id), 1, None)],
    )?;
    assert_eq!(rerun.result.peggings.len(), 1);
    assert_eq!(rerun.result.peggings[0].effective_avail_date, Some(day(2)));

    // The supplier now promises D4, one day before a new make order can arrive.
    let po = convert_firm_planned_order(&pool, firm.id).await?;
    let line: Uuid = sqlx::query_scalar(
        "UPDATE purchase_order_line SET promised_at = $2 WHERE purchase_order_id = $1 RETURNING id",
    )
    .bind(po.order_id)
    .bind(at(4))
    .fetch_one(&pool)
    .await?;
    let result = published(&pool).await?.result;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements.len(), 1);
    let customer = &result.requirements[0];
    assert_eq!(customer.need_date, day(3));
    assert_eq!(customer.required_qty, 1.into());
    assert_eq!(customer.covered_late_qty, 1.into());
    assert_eq!(customer.projected_coverage_date, Some(day(4)));
    assert!(customer.at_risk);
    check_sale(
        &result,
        sale,
        &[(external(SupplyType::PurchaseOrderLine, line), 1, None)],
    )?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_181_same_day_sales_share_one_purchase_by_default(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let gear = f.item("gear").await?;
    f.buy(gear, 1).await?;
    let sale = f.sales_order("sale").await?;
    let first = f.sales_line(sale, 1, gear, 2, 0, 3).await?;
    let second = f.sales_line(sale, 2, gear, 3, 0, 3).await?;
    let run = published(&pool).await?;
    assert_eq!(run.snapshot.policies[0].combine_days, 1);
    let orders = &run.result.planned_orders;
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].quantity, 5.into());
    let lot = SupplyRef::Planned(orders[0].id);
    check_sale(&run.result, first, &[(lot.clone(), 2, None)])?;
    check_sale(&run.result, second, &[(lot, 3, None)])?;
    let days: i32 =
        sqlx::query_scalar("SELECT combine_days FROM item_planning_policy WHERE item_id = $1")
            .bind(gear)
            .fetch_one(&pool)
            .await?;
    assert_eq!(days, 1);
    let update = "UPDATE item_planning_policy SET combine_days = $1 WHERE item_id = $2";
    let error = sqlx::query(update)
        .bind(-1)
        .bind(gear)
        .execute(&pool)
        .await
        .err()
        .context("A negative window must fail")?;
    assert_eq!(
        error.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("23514")
    );
    sqlx::query(update)
        .bind(0)
        .bind(gear)
        .execute(&pool)
        .await?;
    let next = published(&pool).await?;
    assert_eq!(next.result.planned_orders.len(), 1);
    assert_eq!(next.result.planned_orders[0].quantity, 5.into());
    assert_eq!(next.snapshot.policies[0].combine_days, 0);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_184_combined_job_covers_sales_beyond_the_horizon(pool: PgPool) -> Result<()> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    let bom = f.bom("gear", item).await?;
    f.make(item, bom, 1).await?;
    sqlx::raw_sql(
        "UPDATE bom_operation SET run_rate = 1;
         INSERT INTO shift_calendar VALUES (uuidv7(), 'daily', 'Daily', true);
         INSERT INTO work_center_shift_calendar
         SELECT c.id, s.id FROM work_center c CROSS JOIN shift_calendar s;
         INSERT INTO shift_calendar_window
         SELECT uuidv7(), id, d, '08:00', '09:00', NULL
         FROM shift_calendar CROSS JOIN generate_series(0, 6) d;",
    )
    .execute(&pool)
    .await?;
    let sale = f.sales_order("sale").await?;
    let first = f.sales_line(sale, 1, item, 6, 0, 0).await?;
    let second = f.sales_line(sale, 2, item, 6, 0, 0).await?;
    let mut opts = options();
    opts.extract.display_horizon_days = 10;
    let initial = run(&pool, &opts).await?;
    let lot = planned_order(&pool, initial.run_id, item).await?;
    let firm = firm_planned_order(&pool, lot).await?;
    assert_eq!(firm.available_date, day(12));
    let frozen = run(&pool, &opts).await?;
    let work = convert_firm_planned_order(&pool, firm.id).await?;
    let converted = run(&pool, &opts).await?;
    for (outcome, receipt) in [
        (frozen, external(SupplyType::FirmPlannedOrder, firm.id)),
        (converted, external(SupplyType::WorkOrder, work.order_id)),
    ] {
        assert_eq!(outcome.status, RunStatus::Published);
        let horizon: NaiveDate =
            sqlx::query_scalar("SELECT calc_horizon_date FROM mrp_run WHERE id = $1")
                .bind(outcome.run_id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(horizon, day(11));
        let result = load_run(&pool, outcome.run_id).await?;
        assert!(
            result.planned_orders.is_empty(),
            "{receipt:?} was ordered again"
        );
        check_sale(&result, first, &[(receipt.clone(), 6, None)])?;
        check_sale(&result, second, &[(receipt, 6, None)])?;
    }
    Ok(())
}
