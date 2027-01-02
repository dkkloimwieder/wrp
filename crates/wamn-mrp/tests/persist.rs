mod common;

use std::collections::BTreeSet;

use common::allocation::{Demand, Supply};
use common::planning::{LotLimits, Policy};
use common::{Fixture, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::{
    ActionType, DemandRef, EnabledSupply, ExtKey, OrderType, PlanningResult, SupplyRef, SupplyType,
    plan,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::persist::load_run;
use wamn_mrp::test_util::{
    RunHandle, admit, extract_for_run, fail, persist, persist_one_row_batches, update_after_extract,
};
use wamn_mrp::{ExtractOptions, PersistSummary, RunOptions, RunType, extract};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn simulate(pool: &PgPool) -> TestResult<(RunHandle, PlanningResult)> {
    let run = admit(
        pool,
        &RunOptions {
            extract: ExtractOptions::new(snapshot_at()),
            run_type: RunType::Simulation,
            snapshot_uri: None,
        },
    )
    .await?;
    let extracted = extract_for_run(pool, &run).await?;
    let result = plan(&extracted.snapshot)?;
    Ok((run, result))
}

async fn round_trip(pool: &PgPool) -> TestResult<(Uuid, PlanningResult)> {
    let (run, result) = simulate(pool).await?;
    let summary = persist(pool, &run, &result).await?;
    assert_eq!(
        summary,
        PersistSummary {
            planned_orders: result.planned_orders.len().try_into()?,
            planned_order_loads: result.planned_order_loads.len().try_into()?,
            capacity_loads: result.capacity_loads.len().try_into()?,
            supplies: sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM mrp_supply WHERE mrp_run_id = $1"
            )
            .bind(run.run_id())
            .fetch_one(pool)
            .await?
            .try_into()?,
            requirements: result.requirements.len().try_into()?,
            peggings: result.peggings.len().try_into()?,
            actions: result.actions.len().try_into()?,
        }
    );
    let loaded = load_run(pool, run.run_id()).await?;
    assert_eq!(loaded, result);
    Ok((run.run_id(), loaded))
}

async fn output_ids(pool: &PgPool, run_id: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1
         UNION ALL SELECT id FROM mrp_supply WHERE mrp_run_id = $1
         UNION ALL SELECT id FROM mrp_requirement WHERE mrp_run_id = $1
         UNION ALL SELECT id FROM mrp_pegging WHERE mrp_run_id = $1
         UNION ALL SELECT id FROM mrp_action_message WHERE mrp_run_id = $1",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await
}

async fn two_sites(pool: &PgPool) -> TestResult<Fixture> {
    let factory = Fixture::new(pool.clone()).await?;
    let part = factory.item("motor").await?;
    let product = factory.item("pump").await?;
    factory.buy(part, 4).await?;
    let bom = factory.bom("pump-bom", product).await?;
    factory.component(bom, 1, part, 2, 100).await?;
    factory.make(product, bom, 3).await?;
    let mut dest = factory.clone();
    dest.site = factory.site("dest", factory.site.subsidiary, 127).await?;
    dest.policy(product, Policy::default()).await?;
    dest.transfer(product, factory.site.id, 2).await?;
    dest.stock("on-hand", product, 2).await?;
    let sale = dest.sales_order("sale").await?;
    dest.sales_line(sale, 1, product, Decimal::new(6_123_456, 6), 0, 1)
        .await?;
    Ok(factory)
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_row_batches_preserve_links_when_children_come_first(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, mut result) = simulate(&pool).await?;
    // Exercise a chain whose parents have higher IDs than their children.
    assert!(result.requirements.len() >= 3);
    let mut parent = None;
    for row in result.requirements.iter_mut().rev() {
        row.parent_requirement_id = parent;
        parent = Some(row.id);
    }

    let summary = persist_one_row_batches(&pool, &run, &result).await?;
    // PostgreSQL records the inserting transaction and command on each row.
    let (transactions, statements, rows): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(DISTINCT xmin::text), count(DISTINCT cmin::text), count(*)
         FROM (
             SELECT xmin, cmin FROM mrp_planned_order WHERE mrp_run_id = $1
             UNION ALL SELECT xmin, cmin FROM mrp_supply WHERE mrp_run_id = $1
             UNION ALL SELECT xmin, cmin FROM mrp_requirement WHERE mrp_run_id = $1
             UNION ALL SELECT xmin, cmin FROM mrp_pegging WHERE mrp_run_id = $1
             UNION ALL SELECT xmin, cmin FROM mrp_action_message WHERE mrp_run_id = $1
         ) AS output",
    )
    .bind(run.run_id())
    .fetch_one(&pool)
    .await?;
    assert_eq!(transactions, 1);
    assert_eq!(statements, rows);
    assert_eq!(
        u64::try_from(rows)?,
        summary.planned_orders
            + summary.supplies
            + summary.requirements
            + summary.peggings
            + summary.actions
    );
    assert_eq!(load_run(&pool, run.run_id()).await?, result);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cyclic_requirements_are_rejected_before_writing(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, mut result) = simulate(&pool).await?;
    result.requirements[0].parent_requirement_id = Some(result.requirements[1].id);
    result.requirements[1].parent_requirement_id = Some(result.requirements[0].id);
    let error = persist_one_row_batches(&pool, &run, &result)
        .await
        .err()
        .ok_or("accepted a parent cycle")?;
    assert!(error.is_invalid_result(), "{error}");
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn second_requirement_batch_failure_rolls_back_and_allows_retry(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, result) = simulate(&pool).await?;
    sqlx::raw_sql(
        "CREATE FUNCTION reject_second_requirement() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF (SELECT count(*) FROM mrp_requirement) = 1 THEN
             RAISE EXCEPTION 'rejected second requirement batch';
           END IF;
           RETURN NULL;
         END;
         $$;
         CREATE TRIGGER reject_second_requirement BEFORE INSERT ON mrp_requirement
         FOR EACH STATEMENT EXECUTE FUNCTION reject_second_requirement();",
    )
    .execute(&pool)
    .await?;
    let error = persist_one_row_batches(&pool, &run, &result)
        .await
        .err()
        .ok_or("expected failure in the second requirement batch")?;
    assert!(
        error.is_database()
            && error
                .to_string()
                .contains("rejected second requirement batch"),
        "{error}"
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    let loads: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM mrp_planned_order_load WHERE mrp_run_id = $1)
             OR EXISTS (SELECT FROM mrp_capacity_load WHERE mrp_run_id = $1)",
    )
    .bind(run.run_id())
    .fetch_one(&pool)
    .await?;
    assert!(!loads);

    sqlx::query("DROP TRIGGER reject_second_requirement ON mrp_requirement")
        .execute(&pool)
        .await?;
    persist_one_row_batches(&pool, &run, &result).await?;
    assert_eq!(load_run(&pool, run.run_id()).await?, result);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn sparse_local_ids_preserve_links_and_reject_duplicates(pool: PgPool) -> TestResult {
    use mrp_core::{PlannedOrderId, ReqId};

    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 0).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 3, 0, 2)
        .await?;
    let (run, mut result) = simulate(&pool).await?;
    let original = result.clone();
    result.planned_orders[0].id = PlannedOrderId(u64::MAX);
    result.requirements[0].id = ReqId(0);
    result.peggings[0].requirement_id = ReqId(0);
    result.peggings[0].supply = SupplyRef::Planned(PlannedOrderId(u64::MAX));
    result.requirements.push(result.requirements[0].clone());
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    result.requirements.pop();
    persist(&pool, &run, &result).await?;
    assert_eq!(load_run(&pool, run.run_id()).await?, original);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn stored_order_ids_increase_with_planned_order_id(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, mut result) = simulate(&pool).await?;
    // Each lot has a distinct source. Write them in reverse sequence.
    result.planned_orders.sort_unstable_by_key(|o| o.id);
    let expected = result
        .planned_orders
        .iter()
        .map(|o| o.item_source_id.0.clone())
        .collect::<Vec<_>>();
    assert_eq!(expected.iter().collect::<BTreeSet<_>>().len(), 3);
    result.planned_orders.reverse();
    persist(&pool, &run, &result).await?;
    let stored = sqlx::query_scalar::<_, String>(
        "SELECT item_source_id::text FROM mrp_planned_order WHERE mrp_run_id = $1 ORDER BY id",
    )
    .bind(run.run_id())
    .fetch_all(&pool)
    .await?;
    assert_eq!(stored, expected);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn residual_forecast_and_its_peg_round_trip(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 0).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 3, 0, 2)
        .await?;
    let id = f.forecast(item, "baseline", 8, 3).await?;
    let forecast = DemandRef::Forecast(ExtKey(id.to_string()));
    let (_, loaded) = round_trip(&pool).await?;
    let row = loaded.requirement(&forecast).ok_or("missing forecast")?;
    assert_eq!(row.required_qty, Decimal::from(5));
    let peg = loaded.pegs(row.id).next().ok_or("missing forecast peg")?;
    assert_eq!(peg.pegged_qty, Decimal::from(5));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_sites_preserve_coverage_planned_orders_and_every_link(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (id, result) = round_trip(&pool).await?;
    for order_type in [OrderType::Purchase, OrderType::Work, OrderType::Transfer] {
        assert!(
            result
                .planned_orders
                .iter()
                .any(|o| o.order_type == order_type)
        );
    }
    assert!(
        result
            .actions
            .iter()
            .any(|a| a.action_type == ActionType::PastDueRelease)
    );
    assert!(result.peggings.iter().any(|p| p.late));
    assert!(result.peggings.iter().any(|p| !p.late));
    let sale = result
        .requirements
        .iter()
        .find(|r| matches!(r.demand, DemandRef::SalesOrderLine(_)))
        .ok_or("missing sale")?;
    assert_eq!(sale.need_date, day(1));
    assert_eq!(sale.covered_on_time_qty, 2.into());
    assert_eq!(sale.covered_late_qty, Decimal::new(4_123_456, 6));
    assert_eq!(sale.uncovered_qty, 0.into());
    assert_eq!(sale.projected_coverage_date, Some(day(9)));

    // Independently check the database discriminators and referenced UUIDs.
    let links: Vec<(String, String)> = sqlx::query_as(
        "SELECT 'planned_' || o.order_type || '_order', o.order_type
         FROM mrp_requirement r JOIN mrp_planned_order o
           ON o.mrp_run_id = r.mrp_run_id AND o.id = r.demand_planned_order_id
         JOIN mrp_supply s ON s.mrp_run_id = r.mrp_run_id AND s.id = r.enables_supply_id
         WHERE r.mrp_run_id = $1 AND s.planned_order_id = o.id ORDER BY o.order_type",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        links,
        [
            ("planned_transfer_order".into(), "transfer".into()),
            ("planned_work_order".into(), "work".into()),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulations_reproduce_the_same_plan_with_disjoint_v7_ids(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (a, first) = round_trip(&pool).await?;
    // Exercise the production compact writer against the owned test path.
    let b = wamn_mrp::run(
        &pool,
        &RunOptions {
            extract: ExtractOptions::new(snapshot_at()),
            run_type: RunType::Simulation,
            snapshot_uri: None,
        },
    )
    .await?
    .run_id;
    let second = load_run(&pool, b).await?;
    assert_eq!(first, second);
    let mut ids = BTreeSet::new();
    for run in [a, b] {
        let rows = output_ids(&pool, run).await?;
        assert_eq!(
            rows.len(),
            first.planned_orders.len()
                + 4 // Three planned orders and free stock.
                + first.requirements.len()
                + first.peggings.len()
                + first.actions.len()
        );
        for id in rows {
            assert_eq!(id.get_version_num(), 7);
            assert!(ids.insert(id), "reused output ID {id}");
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn phantom_leaves_retain_parent_while_hold_and_shortage_stay_distinct(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let kit = f.item("kit").await?;
    let hold = f.item("held").await?;
    let missing = f.item("no-source").await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    f.policy(
        hold,
        Policy {
            requires_engineering_def: true,
            ..Policy::default()
        },
    )
    .await?;
    sqlx::query("UPDATE item_planning_policy SET planning_method = 'none' WHERE item_id = $1")
        .bind(missing)
        .execute(&pool)
        .await?;
    let bom = f.bom("kit-bom", kit).await?;
    f.component(bom, 1, hold, 2, 100).await?;
    f.component(bom, 2, missing, 1, 100).await?;
    f.make(kit, bom, 1).await?;
    f.sales_line(f.sales_order("sale").await?, 1, kit, 5, 0, 7)
        .await?;
    let (_, result) = round_trip(&pool).await?;
    let parent = result
        .requirements
        .iter()
        .find(|r| r.node.item_id.0 == kit.to_string())
        .ok_or("missing phantom")?;
    assert_eq!(
        result
            .requirements
            .iter()
            .filter(|r| r.parent_requirement_id == Some(parent.id))
            .count(),
        2
    );
    for (item, action_type) in [
        (hold, ActionType::EngineeringHold),
        (missing, ActionType::Shortage),
    ] {
        assert!(
            result
                .actions
                .iter()
                .any(|a| a.node.item_id.0 == item.to_string() && a.action_type == action_type)
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn hard_inventory_blocked_stock_and_undated_receipts_remain_distinct(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 3).await?;
    let bin = f.stock("bin", item, 2).await?;
    let hold = f.inspection_stock("hold", item, 3).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, item, 5, 0, 2).await?;
    // Without a date, nobody knows when the units arrive.
    sqlx::query("UPDATE purchase_order_line SET requested_at = NULL, promised_at = NULL")
        .execute(&pool)
        .await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 4)
        .await?;
    let header = f.allocation("locks").await?;
    for (n, supply, qty) in [
        (1, Supply::Inventory(&bin), 2),
        (2, Supply::Inventory(&hold), 3),
        (3, Supply::Purchase(line, None), 5),
    ] {
        f.lock(header, n, item, supply, Demand::Sales(sale, None), qty)
            .await?;
    }
    let (_, result) = round_trip(&pool).await?;
    assert!(
        result
            .actions
            .iter()
            .any(|a| a.action_type == ActionType::BlockedAllocation)
    );
    for (id, uncertain) in [(bin, false), (hold, true)] {
        let expected = SupplyRef::HardInventory {
            inventory_id: ExtKey(id),
        };
        assert!(
            result
                .peggings
                .iter()
                .any(|p| p.supply == expected && p.supply_uncertain == uncertain)
        );
    }
    assert!(result.peggings.iter().any(|p| p.supply_uncertain
        && p.supply
            == SupplyRef::External {
                supply_type: SupplyType::PurchaseOrderLine,
                id: ExtKey(line.to_string()),
            }));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_orders_and_firm_planned_orders_keep_their_inputs_and_external_pegs(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let assembly = f.item("pump").await?;
    let motor = f.item("motor").await?;
    let bom = f.bom("pump-bom", assembly).await?;
    let component = f.component(bom, 1, motor, 2, 100).await?;
    let source = f.make(assembly, bom, 3).await?;
    f.buy(motor, 1).await?;
    let job = f.work_order("job", assembly, 4, 0, 2, 5).await?;
    let input = f.work_order_input(job, 1, motor, 8, 0, 100).await?;
    let firm_planned_order: Uuid = sqlx::query_scalar(
        "INSERT INTO mrp_firm_planned_order
            (id, origin_run_id, origin_planned_order_id, item_id, site_location_id, demand_pool_id,
             item_source_id, order_type, bom_id, bom_revision_id, quantity, start_qty, release_date,
             receipt_date, available_date)
         SELECT uuidv7(), uuidv7(), uuidv7(), item_id, site_location_id, $2,
                id, 'work', bom_id, bom_revision_id, 6, 6, $3, $4, $4
         FROM item_source WHERE id = $1 RETURNING id",
    )
    .bind(source)
    .bind(f.demand_pool)
    .bind(day(3))
    .bind(day(6))
    .fetch_one(&pool)
    .await?;
    let frozen: Uuid = sqlx::query_scalar(
        "INSERT INTO mrp_firm_planned_order_line
            (id, firm_planned_order_id, line_number, line_type, item_id,
             site_location_id, demand_pool_id,
             bom_operation_line_id, quantity, need_date)
         VALUES (uuidv7(), $1, 1, 'component', $2, $3, $4, $5, 12, $6) RETURNING id",
    )
    .bind(firm_planned_order)
    .bind(motor)
    .bind(f.site.id)
    .bind(f.demand_pool)
    .bind(component)
    .bind(day(3))
    .fetch_one(&pool)
    .await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, motor, 20, 0, 1).await?;
    let release = f.purchase_release(line, 1, 20, 1).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, assembly, 10, 0, 9)
        .await?;
    f.sales_release(sale, 1, 10, 9).await?;
    let (_, result) = round_trip(&pool).await?;
    let key = |id: Uuid| ExtKey(id.to_string());
    for (demand, enabled) in [
        (
            DemandRef::WorkOrderOperationLine(key(input)),
            EnabledSupply::WorkOrder(key(job.id)),
        ),
        (
            DemandRef::FirmPlannedOrderLine(key(frozen)),
            EnabledSupply::FirmPlannedOrder(key(firm_planned_order)),
        ),
    ] {
        assert!(
            result
                .requirements
                .iter()
                .any(|r| r.demand == demand && r.enables_supply.as_ref() == Some(&enabled))
        );
    }
    for (supply_type, id) in [
        (SupplyType::WorkOrder, job.id),
        (SupplyType::FirmPlannedOrder, firm_planned_order),
        (SupplyType::PurchaseOrderLineRelease, release),
    ] {
        let supply = SupplyRef::External {
            supply_type,
            id: key(id),
        };
        assert!(result.peggings.iter().any(|p| p.supply == supply));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn transfer_legs_keep_distinct_types_for_the_same_line(pool: PgPool) -> TestResult {
    let dest = Fixture::new(pool.clone()).await?;
    let item = dest.item("part").await?;
    let mut origin = dest.clone();
    origin.site = dest.site("origin", dest.site.subsidiary, 127).await?;
    origin.policy(item, Policy::default()).await?;
    origin.buy(item, 1).await?;
    dest.transfer(item, origin.site.id, 2).await?;
    let transfer = dest
        .transfer_order("transfer", origin.site.id, 2, 4)
        .await?;
    let line = dest.transfer_line(transfer, 1, item, 10, 3, 0).await?;
    dest.sales_line(dest.sales_order("sale").await?, 1, item, 10, 0, 6)
        .await?;
    let (_, result) = round_trip(&pool).await?;
    for supply_type in [
        SupplyType::TransferInTransit,
        SupplyType::TransferAwaitingDispatch,
    ] {
        let supply = SupplyRef::External {
            supply_type,
            id: ExtKey(line.to_string()),
        };
        assert!(result.peggings.iter().any(|p| p.supply == supply));
    }
    assert!(result.requirements.iter().any(|r| r.enables_supply
        == Some(EnabledSupply::TransferAwaitingDispatch(ExtKey(
            line.to_string()
        )))));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fractional_stock_conversion_cannot_round_two_pegs_up(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    // A minimum lot of one makes the order and coverage totals exact. Only
    // the split between inventory and the planned order needs seven places.
    f.buy_with_limits(
        item,
        1,
        LotLimits {
            min: Decimal::ONE,
            ..LotLimits::default()
        },
    )
    .await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 1, 0, 2)
        .await?;
    sqlx::query("UPDATE unit_of_measure SET conversion_rate = 0.5 WHERE id = $1")
        .bind(f.case)
        .execute(&pool)
        .await?;
    let mut halves = f.clone();
    halves.uom = f.case;
    halves
        .stock("halves", item, Decimal::new(1_000_001, 6))
        .await?;

    let (run, result) = simulate(&pool).await?;
    assert_eq!(result.peggings.len(), 2);
    assert_eq!(result.peggings[0].pegged_qty, Decimal::new(5_000_005, 7));
    assert_eq!(result.peggings[1].pegged_qty, Decimal::new(4_999_995, 7));
    let err = persist(&pool, &run, &result)
        .await
        .err()
        .ok_or("inexact pegs accepted")?;
    assert!(err.is_invalid_result(), "{err}");
    assert!(err.to_string().contains("mrp_pegging.pegged_qty"), "{err}");
    assert!(err.to_string().contains("0.5000005"), "{err}");
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn quantity_limits_apply_to_optional_action_fields_without_rounding(
    pool: PgPool,
) -> TestResult {
    two_sites(&pool).await?;
    let (run, mut result) = simulate(&pool).await?;
    let limit = Decimal::from(1_000_000_000_000_i64);
    for qty in [limit, -limit, Decimal::new(1, 7)] {
        result.actions[0].suggested_qty = Some(qty);
        let err = persist(&pool, &run, &result)
            .await
            .err()
            .ok_or("invalid quantity accepted")?;
        assert!(err.is_invalid_result(), "{err}");
        assert!(
            err.to_string().contains("mrp_action_message.suggested_qty"),
            "{err}"
        );
        assert!(err.to_string().contains(&qty.to_string()), "{err}");
        assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    }
    result.actions[0].scheduled_qty = Some(Decimal::new(12_345_670, 7));
    result.actions[0].suggested_qty = Some(Decimal::new(999_999_999_999_999_999, 6));
    persist(&pool, &run, &result).await?;
    assert_eq!(load_run(&pool, run.run_id()).await?, result);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn persistence_requires_recorded_snapshot_metadata(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let options = RunOptions {
        extract: ExtractOptions::new(snapshot_at()),
        run_type: RunType::Simulation,
        snapshot_uri: None,
    };
    let run = admit(&pool, &options).await?;
    let extracted = extract(&pool, &options.extract).await?;
    let result = plan(&extracted.snapshot)?;
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    update_after_extract(&pool, &run, &extracted).await?;
    persist(&pool, &run, &result).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_commit_rejects_both_empty_and_nonempty_retries(pool: PgPool) -> TestResult {
    let (run, empty) = simulate(&pool).await?;
    assert_eq!(
        persist(&pool, &run, &empty).await?,
        PersistSummary::default()
    );
    assert!(
        persist(&pool, &run, &empty)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );

    two_sites(&pool).await?;
    let (_, nonempty) = simulate(&pool).await?;
    assert!(!nonempty.requirements.is_empty());
    assert!(
        persist(&pool, &run, &nonempty)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

async fn lot_peg(pool: &PgPool) -> TestResult<(RunHandle, PlanningResult)> {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    f.lot_stock("LOT-A", item, 1, 6).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 1, 0, 2)
        .await?;
    let (run, result) = simulate(pool).await?;
    assert!(matches!(
        result.peggings[0].supply,
        SupplyRef::LotInventory { .. }
    ));
    Ok((run, result))
}

#[sqlx::test(migrations = "../../migrations")]
async fn load_run_rejects_a_lot_message_from_another_pool(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    f.lot_stock("LOT-A", item, 1, 6).await?;
    let (run, _) = round_trip(&pool).await?;
    let changed = sqlx::query(
        "UPDATE mrp_action_message SET demand_pool_id = $2
         WHERE mrp_run_id = $1 AND action_type = 'expiring_stock'",
    )
    .bind(run)
    .bind(f.project_pool("other").await?)
    .execute(&pool)
    .await?;
    assert_eq!(changed.rows_affected(), 1);
    assert!(
        load_run(&pool, run)
            .await
            .is_err_and(|e| e.is_invalid_result()),
        "expected an invalid result for a lot message in a different pool"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lot_inventory_rejects_a_hard_peg(pool: PgPool) -> TestResult {
    let (run, mut result) = lot_peg(&pool).await?;
    result.peggings[0].pegging_type = mrp_core::PeggingType::Hard;
    let error = persist(&pool, &run, &result)
        .await
        .err()
        .ok_or("accepted a hard peg on lot inventory")?;
    assert!(error.is_invalid_result());
    assert!(
        error
            .to_string()
            .contains("hard stock peg requires an inventory row"),
        "{error}"
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn lot_inventory_must_match_the_requirement_node(pool: PgPool) -> TestResult {
    let (run, mut result) = lot_peg(&pool).await?;
    result.requirements[0].node.demand_pool_id = ExtKey(Uuid::nil().to_string());
    let error = persist(&pool, &run, &result)
        .await
        .err()
        .ok_or("accepted lot inventory from another node")?;
    assert!(error.is_invalid_result());
    assert!(
        error
            .to_string()
            .contains("inventory node differs from requirement"),
        "{error}"
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn aggregated_inventory_must_match_the_requirement_node(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, mut result) = simulate(&pool).await?;
    let node = result
        .peggings
        .iter_mut()
        .find_map(|peg| match &mut peg.supply {
            SupplyRef::AggregatedInventory(node) => Some(node),
            _ => None,
        })
        .ok_or("missing aggregated inventory peg")?;
    node.demand_pool_id = ExtKey(Uuid::nil().to_string());
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_run_rejects_persistence_before_inserting(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (mut run, result) = simulate(&pool).await?;
    fail(&pool, &mut run, "cancelled").await?;
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_wrong_run_status())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn retry_cannot_duplicate_committed_output(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, result) = simulate(&pool).await?;
    persist(&pool, &run, &result).await?;
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    assert_eq!(load_run(&pool, run.run_id()).await?, result);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn last_insert_failure_rolls_back_every_ledger(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, result) = simulate(&pool).await?;
    assert!(!result.actions.is_empty());
    sqlx::raw_sql(
        "CREATE FUNCTION reject_action() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF current_setting('transaction_isolation') = 'read committed'
              AND EXISTS (SELECT FROM mrp_planned_order WHERE mrp_run_id = NEW.mrp_run_id)
              AND EXISTS (SELECT FROM mrp_supply WHERE mrp_run_id = NEW.mrp_run_id)
              AND EXISTS (SELECT FROM mrp_requirement WHERE mrp_run_id = NEW.mrp_run_id)
              AND EXISTS (SELECT FROM mrp_pegging WHERE mrp_run_id = NEW.mrp_run_id) THEN
             RAISE EXCEPTION 'forced failure in final batch';
           END IF;
           RETURN NEW;
         END;
         $$;
         CREATE TRIGGER reject_action BEFORE INSERT ON mrp_action_message
         FOR EACH ROW EXECUTE FUNCTION reject_action();",
    )
    .execute(&pool)
    .await?;
    let error = persist(&pool, &run, &result)
        .await
        .err()
        .ok_or("trigger must reject actions")?;
    assert!(
        error.is_database() && error.to_string().contains("forced failure in final batch"),
        "{error}"
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn malformed_external_key_or_dangling_link_is_a_structured_error(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, mut result) = simulate(&pool).await?;
    // A rollback would also leave empty ledgers. Reject even an attempted write.
    sqlx::raw_sql(
        "CREATE FUNCTION reject_order() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'insert before validation'; END;
         $$;
         CREATE TRIGGER reject_order BEFORE INSERT ON mrp_planned_order
         FOR EACH STATEMENT EXECUTE FUNCTION reject_order();",
    )
    .execute(&pool)
    .await?;
    let reference = &mut result.peggings[0].requirement_id;
    let original = *reference;
    *reference = mrp_core::ReqId(u64::MAX);
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    result.peggings[0].requirement_id = original;
    result.actions[0].node.item_id = ExtKey("not-a-uuid".into());
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_result_has_zero_counts_and_an_empty_view(pool: PgPool) -> TestResult {
    let (run, result) = simulate(&pool).await?;
    assert_eq!(
        persist(&pool, &run, &result).await?,
        PersistSummary::default()
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    assert_eq!(load_run(&pool, run.run_id()).await?, result);
    assert!(
        load_run(&pool, Uuid::nil())
            .await
            .is_err_and(|e| e.is_unknown_run())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rescheduling_advice_round_trips_physical_dates_for_lines_and_releases(
    pool: PgPool,
) -> TestResult {
    use mrp_core::ActionTarget;

    let f = Fixture::new(pool.clone()).await?;
    let late = f.item("late").await?;
    let early = f.item("early").await?;
    f.buy(late, 8).await?;
    f.buy(early, 8).await?;
    f.policy(
        early,
        Policy {
            gr_processing_days: 1,
            ..Policy::default()
        },
    )
    .await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, late, 5, 0, 3).await?;
    f.sales_line(sale, 2, early, 10, 0, 6).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, late, 5, 0, 6).await?;
    let parent = f.purchase_line(po, 2, early, 10, 0, 2).await?;
    let release = f.purchase_release(parent, 1, 10, 2).await?;

    let (_, result) = round_trip(&pool).await?;
    assert_eq!(result.actions.len(), 2);
    for (action_type, target, qty, from, to) in [
        (
            ActionType::RescheduleIn,
            ActionTarget::PurchaseOrderLine(ExtKey(line.to_string())),
            5,
            6,
            3,
        ),
        (
            ActionType::RescheduleOut,
            ActionTarget::PurchaseOrderLineRelease(ExtKey(release.to_string())),
            10,
            2,
            5,
        ),
    ] {
        let message = result
            .actions_by_type(action_type)
            .next()
            .ok_or("missing recommendation")?;
        assert_eq!(message.target, target);
        assert_eq!(message.scheduled_date, Some(day(from)));
        assert_eq!(message.suggested_date, Some(day(to)));
        assert_eq!(message.scheduled_qty, Some(qty.into()));
        assert_eq!(message.suggested_qty, None);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn late_purchase_persists_the_quantity_and_date_for_review(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let gear = f.item("gear").await?;
    let bom = f.bom("pump-bom", pump).await?;
    f.component(bom, 1, gear, 1, 100).await?;
    f.make(pump, bom, 2).await?;
    f.buy(gear, 8).await?;
    f.sales_line(f.sales_order("sale").await?, 1, pump, 6, 0, 2)
        .await?;
    let po = f
        .purchase_line(f.purchase_order("po").await?, 1, pump, 10, 0, 4)
        .await?;

    let (run, result) = round_trip(&pool).await?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements[0].projected_coverage_date, Some(day(4)));
    assert_eq!(result.requirements[0].covered_late_qty, 6.into());
    let messages: Vec<(String, chrono::NaiveDate, Decimal)> = sqlx::query_as(
        "SELECT action_type, scheduled_date, scheduled_qty FROM mrp_action_message a
         JOIN mrp_supply s ON s.mrp_run_id = a.mrp_run_id AND s.id = a.supply_id
         WHERE a.mrp_run_id = $1 AND s.purchase_order_line_id = $2 ORDER BY a.action_type",
    )
    .bind(run)
    .bind(po)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        messages,
        [
            ("decrease_qty".into(), day(4), 10.into()),
            ("reschedule_in".into(), day(4), 10.into())
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn hard_stock_requires_an_inventory_row(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    let stock = f.stock("stock", item, 1).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 1, 0, 2)
        .await?;
    f.lock(
        f.allocation("lock").await?,
        1,
        item,
        Supply::Inventory(&stock),
        Demand::Sales(sale, None),
        1,
    )
    .await?;
    let (run, mut result) = simulate(&pool).await?;
    assert_eq!(result.peggings[0].pegging_type, mrp_core::PeggingType::Hard);
    result.peggings[0].supply = SupplyRef::AggregatedInventory(result.requirements[0].node.clone());
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn planned_demand_must_match_the_order_type(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, mut result) = simulate(&pool).await?;
    for order in &result.planned_orders {
        for (expected, demand) in [
            (OrderType::Work, DemandRef::PlannedWorkOrder(order.id)),
            (
                OrderType::Transfer,
                DemandRef::PlannedTransferOrder(order.id),
            ),
        ] {
            if order.order_type != expected {
                result.requirements[0].demand = demand;
                assert!(
                    persist(&pool, &run, &result)
                        .await
                        .is_err_and(|e| e.is_invalid_result())
                );
            }
        }
    }
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn all_output_references_round_trip(pool: PgPool) -> TestResult {
    use mrp_core::{ActionTarget, ReqId};
    let f = two_sites(&pool).await?;
    let (run, mut result) = simulate(&pool).await?;
    let (single, _) = simulate(&pool).await?;
    let order = |ty| {
        result
            .planned_orders
            .iter()
            .find(|o| o.order_type == ty)
            .map(|o| o.id)
            .ok_or("missing planned order")
    };
    let work = order(OrderType::Work)?;
    let transfer = order(OrderType::Transfer)?;

    let published = wamn_mrp::run(
        &pool,
        &RunOptions {
            extract: ExtractOptions::new(snapshot_at()),
            run_type: RunType::Authoritative,
            snapshot_uri: None,
        },
    )
    .await?;
    let planned = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 AND order_type = 'work'",
    )
    .bind(published.run_id)
    .fetch_one(&pool)
    .await?;
    let firm = wamn_mrp::firm_planned_order(&pool, planned).await?;
    let frozen: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_firm_planned_order_line WHERE firm_planned_order_id = $1",
    )
    .bind(firm.id)
    .fetch_one(&pool)
    .await?;
    let item = firm.item_id;
    let job = f.work_order("job", item, 1, 0, 1, 2).await?;
    let input = f.work_order_input(job, 1, item, 1, 0, 100).await?;
    let origin = f.site("origin", f.site.subsidiary, 127).await?;
    let movement = f.transfer_order("movement", origin.id, 1, 2).await?;
    let line = f.transfer_line(movement, 1, item, 2, 1, 0).await?;
    let po = f
        .purchase_line(f.purchase_order("po").await?, 1, item, 2, 0, 2)
        .await?;
    let release = f.purchase_release(po, 1, 1, 2).await?;
    let sale = f
        .sales_line(f.sales_order("extra").await?, 1, item, 2, 0, 2)
        .await?;
    let sales_release = f.sales_release(sale, 1, 1, 2).await?;
    let forecast = f.forecast(item, "baseline", 1, 2).await?;
    let stock = f.stock("stock", item, 1).await?;
    let allocation = f
        .lock(
            f.allocation("lock").await?,
            1,
            item,
            Supply::Inventory(&stock),
            Demand::Sales(sale, None),
            1,
        )
        .await?;
    let key = |id: Uuid| ExtKey(id.to_string());
    let need = result.requirements[0].clone();
    result.requirements = (1..)
        .zip([
            (DemandRef::SalesOrderLine(key(sale)), None),
            (DemandRef::SalesOrderLineRelease(key(sales_release)), None),
            (DemandRef::Forecast(key(forecast)), None),
            (
                DemandRef::WorkOrderOperationLine(key(input)),
                Some(EnabledSupply::WorkOrder(key(job.id))),
            ),
            (
                DemandRef::TransferOrderLine(key(line)),
                Some(EnabledSupply::TransferAwaitingDispatch(key(line))),
            ),
            (
                DemandRef::FirmPlannedOrderLine(key(frozen)),
                Some(EnabledSupply::FirmPlannedOrder(key(firm.id))),
            ),
            (
                DemandRef::PlannedWorkOrder(work),
                Some(EnabledSupply::PlannedOrder(work)),
            ),
            (
                DemandRef::PlannedTransferOrder(transfer),
                Some(EnabledSupply::PlannedOrder(transfer)),
            ),
        ])
        .map(|(n, (demand, enables_supply))| mrp_core::Requirement {
            id: ReqId(n),
            demand,
            enables_supply,
            ..need.clone()
        })
        .collect();
    let external = |supply_type, id| SupplyRef::External {
        supply_type,
        id: key(id),
    };
    let peg = result.peggings[0].clone();
    result.peggings = [
        SupplyRef::AggregatedInventory(need.node.clone()),
        SupplyRef::HardInventory {
            inventory_id: ExtKey(stock.clone()),
        },
        external(SupplyType::PurchaseOrderLine, po),
        external(SupplyType::PurchaseOrderLineRelease, release),
        external(SupplyType::WorkOrder, job.id),
        external(SupplyType::TransferInTransit, line),
        external(SupplyType::TransferAwaitingDispatch, line),
        external(SupplyType::FirmPlannedOrder, firm.id),
        SupplyRef::Planned(work),
    ]
    .into_iter()
    .map(|supply| mrp_core::Pegging {
        requirement_id: ReqId(1),
        supply,
        ..peg.clone()
    })
    .collect();
    result.peggings[1].pegging_type = mrp_core::PeggingType::Hard;
    result.peggings[1].allocation_line_id = Some(key(allocation));
    let action = result.actions[0].clone();
    result.actions = [
        ActionTarget::ItemSitePool,
        ActionTarget::Requirement(ReqId(1)),
        ActionTarget::PurchaseOrderLine(key(po)),
        ActionTarget::PurchaseOrderLineRelease(key(release)),
        ActionTarget::WorkOrder(key(job.id)),
        ActionTarget::TransferInTransit(key(line)),
        ActionTarget::TransferAwaitingDispatch(key(line)),
        ActionTarget::FirmPlannedOrder(key(firm.id)),
        ActionTarget::PlannedOrder(order(OrderType::Purchase)?),
    ]
    .into_iter()
    .map(|target| mrp_core::ActionMessage {
        target,
        ..action.clone()
    })
    .collect();
    // Test 15. Nine pegged supplies, one enabled only and one message target only.
    let summary = persist(&pool, &run, &result).await?;
    assert_eq!(summary.supplies, 11);
    assert_eq!(load_run(&pool, run.run_id()).await?, result);
    assert_eq!(
        persist_one_row_batches(&pool, &single, &result).await?,
        summary
    );
    assert_eq!(load_run(&pool, single.run_id()).await?, result);
    for id in [run.run_id(), single.run_id()] {
        // The fixture has one planned order of each type. Each run gets fresh IDs.
        let planned = sqlx::query_as::<_, (String, Uuid)>(
            "SELECT order_type, id FROM mrp_planned_order WHERE mrp_run_id = $1",
        )
        .bind(id)
        .fetch_all(&pool)
        .await?
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
        let sources = sqlx::query_as::<_, (String, String)>(
            "SELECT supply_type,
                    coalesce(work_order_id::text, transfer_order_line_id::text,
                             firm_planned_order_id::text, planned_order_id::text,
                             inventory_id, purchase_order_line_id::text,
                             purchase_order_line_release_id::text,
                             concat_ws('/', item_id, site_location_id, demand_pool_id))
             FROM mrp_supply WHERE mrp_run_id = $1 ORDER BY id",
        )
        .bind(id)
        .fetch_all(&pool)
        .await?;
        // UUIDs follow first reference in requirements, pegs, then actions.
        assert_eq!(
            sources,
            [
                ("work_order", job.id.to_string()),
                ("transfer_awaiting_dispatch", line.to_string()),
                ("firm_planned_order", firm.id.to_string()),
                ("planned_order", planned["work"].to_string()),
                ("planned_order", planned["transfer"].to_string()),
                (
                    "inventory",
                    format!(
                        "{}/{}/{}",
                        need.node.item_id.0,
                        need.node.site_location_id.0,
                        need.node.demand_pool_id.0
                    )
                ),
                ("inventory", stock.clone()),
                ("purchase_order_line", po.to_string()),
                ("purchase_order_line_release", release.to_string()),
                ("transfer_in_transit", line.to_string()),
                ("planned_order", planned["purchase"].to_string()),
            ]
            .map(|(ty, source)| (ty.to_owned(), source))
        );
    }
    for ty in [
        "inventory",
        "transfer_in_transit",
        "purchase_order_line",
        "purchase_order_line_release",
    ] {
        sqlx::query("UPDATE mrp_requirement SET enables_supply_id =
            (SELECT id FROM mrp_supply WHERE mrp_run_id = $1 AND supply_type = $2 ORDER BY id LIMIT 1)
            WHERE mrp_run_id = $1").bind(run.run_id()).bind(ty).execute(&pool).await?;
        assert!(
            load_run(&pool, run.run_id())
                .await
                .is_err_and(|e| e.is_invalid_result())
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn deleting_a_source_after_extraction_rolls_back_the_plan(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 1).await?;
    let forecast = f.forecast(item, "baseline", 5, 2).await?;
    let (run, result) = simulate(&pool).await?;
    assert_eq!(result.planned_orders.len(), 1);
    sqlx::query("DELETE FROM demand_forecast WHERE id = $1")
        .bind(forecast)
        .execute(&pool)
        .await?;
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_database())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}
